use crate::config::Config;
use crate::hub::delivery::{
    DeliveryResult, DeliveryStatus, SendRequest, resolve_target_block, send_message,
};
use crate::hub::discovery::{
    ConversationState, Engine, discover_blocks, tail_non_empty_lines, truncate_chars,
};
use crate::hub::layout::{
    CloseRequest, SpawnRequest, build_spawn_command, close_conversation, ensure_agy_trusted,
    ensure_codex_trusted, spawn_conversation,
};
use crate::hub::store::HubStore;
use crate::hub::worktree::{WorktreeCreateRequest, normalize_path_key, wt_create};
use crate::rex_client::RexClient;
use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrchRun {
    pub id: String,
    pub objective: String,
    pub status: String,
    #[serde(default)]
    pub coordinator_block_id: Option<String>,
    #[serde(default)]
    pub coordinator_session_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSummary {
    pub id: String,
    pub objective: String,
    pub status: String,
    pub total_tasks: usize,
    pub ready_tasks: usize,
    pub dispatched_tasks: usize,
    pub completed_tasks: usize,
    pub failed_tasks: usize,
    pub open_gates: usize,
    pub unread_messages: usize,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunDetail {
    pub run: OrchRun,
    pub tasks: Vec<OrchTask>,
    pub dispatches: Vec<OrchDispatch>,
    pub open_gates: Vec<OrchGate>,
    pub recent_messages: Vec<OrchMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrchTask {
    pub id: String,
    pub run_id: String,
    pub title: String,
    pub spec: String,
    /// `pending` | `ready` | `dispatched` | `completed` | `failed` | `blocked`
    pub status: String,
    pub depends_on: Vec<String>,
    pub note: Option<String>,
    pub result: Option<Value>,
    pub active_dispatch_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrchDispatch {
    pub id: String,
    pub run_id: String,
    pub task_id: String,
    pub agent: String,
    pub model: Option<String>,
    pub label: String,
    pub session_id: Option<String>,
    pub block_id: Option<String>,
    pub worktree_path: Option<String>,
    pub branch: Option<String>,
    /// `running` | `completed` | `failed` | `released` | `stopped`
    pub status: String,
    pub preamble: String,
    pub outcome: Option<String>,
    pub result_body: Option<String>,
    pub files_modified: Vec<String>,
    pub archive_output: Option<String>,
    pub created_at: String,
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrchMessage {
    pub id: i64,
    pub run_id: Option<String>,
    /// `dispatch` | `worker_done` | `status` | `question` | `answer` | `escalation` | `heartbeat`
    pub msg_type: String,
    pub from_addr: String,
    pub to_addr: String,
    pub subject: String,
    pub body: String,
    pub task_id: Option<String>,
    pub dispatch_id: Option<String>,
    pub created_at: String,
    pub acked_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrchGate {
    pub id: String,
    pub run_id: Option<String>,
    pub task_id: Option<String>,
    pub dispatch_id: Option<String>,
    pub question: String,
    pub options: Vec<String>,
    /// `open` | `resolved`
    pub status: String,
    pub resolution: Option<String>,
    pub resolved_by: Option<String>,
    pub created_at: String,
    pub resolved_at: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Compact token-efficient receipt returned by orchestration commands.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrchestrationReceipt {
    pub ok: bool,
    pub id: String,
    pub status: String,
    pub summary: String,
    pub next_command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator_wake: Option<DeliveryResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunCreateRequest {
    pub objective: String,
    #[serde(default)]
    pub coordinator_block_id: Option<String>,
    #[serde(default)]
    pub coordinator_session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskCreateRequest {
    pub run_id: String,
    pub title: String,
    pub spec: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskUpdateRequest {
    pub task_id: String,
    pub note: Option<String>,
    pub status: Option<String>,
    pub result: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerStartRequest {
    pub task_id: String,
    pub agent: String,
    /// `"new"` (create isolated git worktree), `"current"` (reuse repo/cwd), or an explicit path.
    pub worktree_mode: Option<String>,
    pub repo: Option<PathBuf>,
    pub branch_from: Option<String>,
    pub model: Option<String>,
    pub label: Option<String>,
    pub session: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerDoneRequest {
    pub task_id: String,
    pub dispatch_id: String,
    /// `"succeeded"` | `"failed"`
    pub outcome: String,
    pub body: String,
    #[serde(default)]
    pub files_modified: Vec<String>,
    #[serde(default = "default_true")]
    pub wake: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerReadResponse {
    pub dispatch_id: String,
    pub task_id: String,
    /// `"live_screen"` | `"archive"` | `"result"`
    pub source: String,
    pub status: String,
    pub output: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailSendRequest {
    pub to: String,
    pub subject: String,
    pub body: String,
    pub msg_type: Option<String>,
    pub run_id: Option<String>,
    pub from_addr: Option<String>,
    pub task_id: Option<String>,
    pub dispatch_id: Option<String>,
    #[serde(default)]
    pub wake: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailSendResult {
    pub delivered_ids: Vec<i64>,
    pub resolved_recipients: Vec<String>,
    pub woken_blocks: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailCheckRequest {
    pub run_id: Option<String>,
    pub to_addr: Option<String>,
    #[serde(default)]
    pub peek: bool,
    #[serde(default)]
    pub all: bool,
    #[serde(default)]
    pub wait_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailCheckResponse {
    pub count: usize,
    pub peek: bool,
    pub messages: Vec<OrchMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskRequest {
    pub run_id: Option<String>,
    pub task_id: Option<String>,
    pub dispatch_id: Option<String>,
    pub question: String,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub wait_secs: u64,
    #[serde(default = "default_true")]
    pub wake: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskResponse {
    pub gate: OrchGate,
    pub resolved: bool,
    pub resolution: Option<String>,
    pub next_command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator_wake: Option<DeliveryResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateCreateRequest {
    pub run_id: Option<String>,
    pub task_id: Option<String>,
    pub dispatch_id: Option<String>,
    pub question: String,
    #[serde(default)]
    pub options: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateResolveRequest {
    pub gate_id: String,
    pub resolution: String,
    pub resolved_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateResolveResponse {
    /// `"resolved"` | `"already_resolved"` | `"answer_conflict"`
    pub status: String,
    pub gate: OrchGate,
    pub unlocked_tasks: Vec<String>,
    pub conflict: bool,
}

/// Snapshot metadata attached to live conversations during discovery / dashboard enrichment.
#[derive(Debug, Clone, Default)]
pub(crate) struct ActiveBlockOrchContext {
    pub task_id: Option<String>,
    pub task_title: Option<String>,
    pub task_note: Option<String>,
    pub open_gates_count: usize,
    pub unread_mail_count: usize,
}

fn new_short_id(prefix: &str) -> String {
    let raw = uuid::Uuid::new_v4().simple().to_string();
    format!("{prefix}_{}", &raw[..8])
}

// ---------------------------------------------------------------------------
// Runs
// ---------------------------------------------------------------------------

pub fn run_create(
    rex: &RexClient,
    store: &HubStore,
    req: &RunCreateRequest,
) -> Result<OrchestrationReceipt> {
    let objective = req.objective.trim();
    if objective.is_empty() {
        return Err(anyhow!("run objective cannot be empty"));
    }

    let (coord_block, coord_session) = resolve_run_coordinator(
        rex,
        req.coordinator_block_id.as_deref(),
        req.coordinator_session_id.as_deref(),
    );

    let id = new_short_id("run");
    let now = Utc::now().to_rfc3339();
    store.conn().execute(
        "INSERT INTO orch_runs (id, objective, status, coordinator_block_id, coordinator_session_id, created_at, updated_at)
         VALUES (?1, ?2, 'active', ?3, ?4, ?5, ?6)",
        params![id, objective, coord_block, coord_session, now, now],
    )?;

    Ok(OrchestrationReceipt {
        ok: true,
        id: id.clone(),
        status: "active".to_string(),
        summary: format!("created run `{id}`: {}", truncate_chars(objective, 120)),
        next_command: Some(format!(
            "rexkit hub task create --run {id} --title \"<title>\" --spec \"<spec>\""
        )),
        coordinator_wake: None,
        data: Some(json!({
            "run_id": id,
            "inbox": format!("run:{id}"),
            "objective": objective,
            "coordinator_block_id": coord_block,
            "coordinator_session_id": coord_session,
            "created_at": now,
        })),
    })
}

fn resolve_run_coordinator(
    rex: &RexClient,
    explicit_block: Option<&str>,
    explicit_session: Option<&str>,
) -> (Option<String>, Option<String>) {
    if let Some(target) = explicit_block.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(Some(blk)) = resolve_target_block(rex, target, explicit_session) {
            return (
                Some(blk.block_id),
                explicit_session
                    .map(ToString::to_string)
                    .or(Some(blk.session_id)),
            );
        }
        return (
            Some(target.to_string()),
            explicit_session.map(ToString::to_string),
        );
    }

    let who = rex.whoami().ok();
    let block_id = who
        .as_ref()
        .and_then(|w| w.block_id.clone())
        .or_else(|| {
            std::env::var("REX_BLOCK")
                .ok()
                .filter(|s| !s.trim().is_empty())
        });
    let session_id = explicit_session
        .map(ToString::to_string)
        .or_else(|| who.and_then(|w| w.session_id))
        .or_else(|| {
            std::env::var("REX_SESSION")
                .ok()
                .filter(|s| !s.trim().is_empty())
        });
    (block_id, session_id)
}

pub fn run_list(store: &HubStore) -> Result<Vec<RunSummary>> {
    let mut stmt = store.conn().prepare(
        "SELECT id, objective, status, updated_at FROM orch_runs ORDER BY updated_at DESC",
    )?;
    let runs: Vec<(String, String, String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut out = Vec::with_capacity(runs.len());
    for (id, objective, status, updated_at) in runs {
        let tasks = task_list(store, Some(&id))?;
        let total_tasks = tasks.len();
        let ready_tasks = tasks.iter().filter(|t| t.status == "ready").count();
        let dispatched_tasks = tasks.iter().filter(|t| t.status == "dispatched").count();
        let completed_tasks = tasks.iter().filter(|t| t.status == "completed").count();
        let failed_tasks = tasks.iter().filter(|t| t.status == "failed").count();
        let open_gates: usize = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM orch_gates WHERE run_id = ?1 AND status = 'open'",
                params![id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0) as usize;
        let unread_messages: usize = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM orch_messages WHERE (run_id = ?1 OR to_addr = ?2) AND acked_at IS NULL",
                params![id, format!("run:{id}")],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0) as usize;
        out.push(RunSummary {
            id,
            objective,
            status,
            total_tasks,
            ready_tasks,
            dispatched_tasks,
            completed_tasks,
            failed_tasks,
            open_gates,
            unread_messages,
            updated_at,
        });
    }
    Ok(out)
}

pub fn run_show(store: &HubStore, run_id: &str) -> Result<RunDetail> {
    let run = store
        .conn()
        .query_row(
            "SELECT id, objective, status, coordinator_block_id, coordinator_session_id, created_at, updated_at
             FROM orch_runs WHERE id = ?1",
            params![run_id],
            |r| {
                Ok(OrchRun {
                    id: r.get(0)?,
                    objective: r.get(1)?,
                    status: r.get(2)?,
                    coordinator_block_id: r.get(3)?,
                    coordinator_session_id: r.get(4)?,
                    created_at: r.get(5)?,
                    updated_at: r.get(6)?,
                })
            },
        )
        .optional()?
        .ok_or_else(|| anyhow!("run not found: `{run_id}`"))?;

    let tasks = task_list(store, Some(run_id))?;
    let dispatches = list_dispatches_for_run(store, run_id)?;
    let open_gates = gate_list(store, Some(run_id), true)?;
    let recent_messages = list_recent_messages_for_run(store, run_id, 30)?;

    Ok(RunDetail {
        run,
        tasks,
        dispatches,
        open_gates,
        recent_messages,
    })
}

// ---------------------------------------------------------------------------
// Tasks & DAG
// ---------------------------------------------------------------------------

pub fn task_create(store: &HubStore, req: &TaskCreateRequest) -> Result<OrchestrationReceipt> {
    if req.title.trim().is_empty() {
        return Err(anyhow!("task title cannot be empty"));
    }
    let run_exists: bool = store
        .conn()
        .query_row(
            "SELECT 1 FROM orch_runs WHERE id = ?1",
            params![req.run_id],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if !run_exists {
        return Err(anyhow!("run not found: `{}`", req.run_id));
    }

    let mut all_deps_completed = true;
    for dep in &req.depends_on {
        let dep_status: Option<String> = store
            .conn()
            .query_row(
                "SELECT status FROM orch_tasks WHERE id = ?1",
                params![dep],
                |r| r.get(0),
            )
            .optional()?;
        match dep_status.as_deref() {
            Some("completed") => {}
            Some(_) => all_deps_completed = false,
            None => return Err(anyhow!("dependency task not found: `{dep}`")),
        }
    }

    let status = if all_deps_completed {
        "ready"
    } else {
        "pending"
    };
    let id = new_short_id("task");
    let now = Utc::now().to_rfc3339();
    let deps_json = serde_json::to_string(&req.depends_on)?;

    store.conn().execute(
        "INSERT INTO orch_tasks (id, run_id, title, spec, status, depends_on_json, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            id,
            req.run_id,
            req.title.trim(),
            req.spec.trim(),
            status,
            deps_json,
            now,
            now,
        ],
    )?;
    touch_run(store, &req.run_id, &now);

    let next_command = if status == "ready" {
        Some(format!(
            "rexkit hub worker start --task {id} --agent claude --worktree new"
        ))
    } else {
        Some(format!(
            "rexkit hub task ls --run {} # waiting on dependencies: {}",
            req.run_id,
            req.depends_on.join(",")
        ))
    };

    Ok(OrchestrationReceipt {
        ok: true,
        id: id.clone(),
        status: status.to_string(),
        summary: format!("created task `{id}` ({status}): {}", req.title.trim()),
        next_command,
        coordinator_wake: None,
        data: Some(json!({
            "task_id": id,
            "run_id": req.run_id,
            "status": status,
            "depends_on": req.depends_on,
        })),
    })
}

pub fn task_list(store: &HubStore, run_id: Option<&str>) -> Result<Vec<OrchTask>> {
    let mut out = Vec::new();
    if let Some(rid) = run_id {
        let mut stmt = store.conn().prepare(
            "SELECT id, run_id, title, spec, status, depends_on_json, note, result_json,
                    active_dispatch_id, created_at, updated_at
             FROM orch_tasks WHERE run_id = ?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map(params![rid], parse_task_row)?;
        for r in rows {
            out.push(r?);
        }
    } else {
        let mut stmt = store.conn().prepare(
            "SELECT id, run_id, title, spec, status, depends_on_json, note, result_json,
                    active_dispatch_id, created_at, updated_at
             FROM orch_tasks ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([], parse_task_row)?;
        for r in rows {
            out.push(r?);
        }
    }
    Ok(out)
}

pub fn get_task(store: &HubStore, task_id: &str) -> Result<OrchTask> {
    store
        .conn()
        .query_row(
            "SELECT id, run_id, title, spec, status, depends_on_json, note, result_json,
                    active_dispatch_id, created_at, updated_at
             FROM orch_tasks WHERE id = ?1",
            params![task_id],
            parse_task_row,
        )
        .optional()?
        .ok_or_else(|| anyhow!("task not found: `{task_id}`"))
}

pub fn task_update(store: &HubStore, req: &TaskUpdateRequest) -> Result<OrchTask> {
    let mut task = get_task(store, &req.task_id)?;
    let now = Utc::now().to_rfc3339();

    if let Some(ref st) = req.status {
        let norm = st.trim().to_ascii_lowercase();
        if !matches!(
            norm.as_str(),
            "pending" | "ready" | "dispatched" | "completed" | "failed" | "blocked"
        ) {
            return Err(anyhow!("invalid task status: `{st}`"));
        }
        task.status = norm;
    }
    if let Some(ref note) = req.note {
        task.note = Some(note.trim().to_string());
    }
    if let Some(ref res) = req.result {
        task.result = Some(res.clone());
    }
    task.updated_at = now.clone();

    let result_json = task
        .result
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;

    store.conn().execute(
        "UPDATE orch_tasks SET status = ?1, note = ?2, result_json = ?3, updated_at = ?4 WHERE id = ?5",
        params![task.status, task.note, result_json, task.updated_at, task.id],
    )?;
    touch_run(store, &task.run_id, &now);

    if task.status == "completed" {
        let _ = unlock_downstream_tasks(store, &task.run_id)?;
        refresh_run_completion_status(store, &task.run_id, &now);
    }

    Ok(task)
}

/// Automatically unlock any `pending` tasks in `run_id` whose dependencies are all `completed`
/// and that have 0 open gates.
pub fn unlock_downstream_tasks(store: &HubStore, run_id: &str) -> Result<Vec<String>> {
    let tasks = task_list(store, Some(run_id))?;
    let status_by_id: HashMap<&str, &str> = tasks
        .iter()
        .map(|t| (t.id.as_str(), t.status.as_str()))
        .collect();

    let mut unlocked = Vec::new();
    let now = Utc::now().to_rfc3339();

    for task in &tasks {
        if task.status != "pending" {
            continue;
        }
        let deps_ok = task
            .depends_on
            .iter()
            .all(|dep| status_by_id.get(dep.as_str()) == Some(&"completed"));
        if !deps_ok {
            continue;
        }
        let open_gates: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM orch_gates WHERE task_id = ?1 AND status = 'open'",
                params![task.id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if open_gates > 0 {
            continue;
        }
        store.conn().execute(
            "UPDATE orch_tasks SET status = 'ready', updated_at = ?1 WHERE id = ?2",
            params![now, task.id],
        )?;
        unlocked.push(task.id.clone());
    }
    Ok(unlocked)
}

fn refresh_run_completion_status(store: &HubStore, run_id: &str, now: &str) {
    if let Ok(tasks) = task_list(store, Some(run_id))
        && !tasks.is_empty()
        && tasks.iter().all(|t| t.status == "completed")
    {
        let _ = store.conn().execute(
            "UPDATE orch_runs SET status = 'completed', updated_at = ?1 WHERE id = ?2",
            params![now, run_id],
        );
    }
}

fn touch_run(store: &HubStore, run_id: &str, now: &str) {
    let _ = store.conn().execute(
        "UPDATE orch_runs SET updated_at = ?1 WHERE id = ?2",
        params![now, run_id],
    );
}

// ---------------------------------------------------------------------------
// Workers & Completion Authority
// ---------------------------------------------------------------------------

pub fn build_worker_preamble(
    task: &OrchTask,
    dispatch_id: &str,
    worktree_path: Option<&Path>,
) -> String {
    let wt_line = worktree_path
        .map(|p| format!("- Worktree: `{}`\n", p.display()))
        .unwrap_or_default();
    format!(
        "## Orca Worker Dispatch Contract\n\
         - Run ID: `{run_id}`\n\
         - Task ID: `{task_id}`\n\
         - Dispatch ID: `{dispatch_id}`\n\
         {wt_line}\
         - Title: {title}\n\n\
         ### Specification\n\
         {spec}\n\n\
         ### Mandatory Reporting Commands\n\
         1. Progress note: `rexkit hub task update {task_id} --note \"<progress>\"`\n\
         2. Worktree checkpoint: `rexkit hub checkpoint --comment \"<what changed / next>\" --status in-progress`\n\
         3. Blocking question (pauses task until coordinator resolves): `rexkit hub ask --run {run_id} --task {task_id} --dispatch {dispatch_id} --question \"<question>\" --options \"opt1,opt2\"`\n\
         4. Authoritative completion (REQUIRED when finished): `rexkit hub worker done --task {task_id} --dispatch {dispatch_id} --outcome succeeded --body \"<summary>\" --files <changed_files>`\n",
        run_id = task.run_id,
        task_id = task.id,
        title = task.title,
        spec = task.spec,
    )
}

pub fn worker_start(
    rex: &RexClient,
    store: &HubStore,
    req: &WorkerStartRequest,
) -> Result<OrchestrationReceipt> {
    let task = get_task(store, &req.task_id)?;
    if task.status == "completed" {
        return Err(anyhow!("task `{}` is already completed", task.id));
    }
    if task.status == "pending" {
        return Err(anyhow!(
            "task `{}` is still pending unmet dependencies: {:?}",
            task.id,
            task.depends_on
        ));
    }

    let open_gates = gate_list(store, Some(&task.run_id), true)?
        .into_iter()
        .filter(|g| g.task_id.as_deref() == Some(task.id.as_str()))
        .collect::<Vec<_>>();
    if !open_gates.is_empty() {
        let ids: Vec<String> = open_gates.into_iter().map(|g| g.id).collect();
        return Err(anyhow!(
            "task `{}` is blocked by open gate(s): {}",
            task.id,
            ids.join(", ")
        ));
    }

    let engine = Engine::from_str(&req.agent)?;
    let dispatch_id = new_short_id("disp");
    let now = Utc::now().to_rfc3339();

    let (worktree_path, branch) = match req.worktree_mode.as_deref().map(str::trim) {
        Some("new") => {
            let repo = req
                .repo
                .clone()
                .or_else(|| std::env::current_dir().ok())
                .ok_or_else(|| anyhow!("--repo is required for worktree_mode=new"))?;
            let wt_name = req
                .label
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("{}-{}", task.id, slug_short(&task.title)));
            let res = wt_create(
                rex,
                &WorktreeCreateRequest {
                    repo: Some(repo),
                    name: wt_name,
                    from_ref: req.branch_from.clone(),
                    agent: None,
                    spawn_in_rex: false,
                    session: None,
                    prompt: None,
                },
            )?;
            (Some(res.worktree_path), Some(res.branch))
        }
        Some("current") | Some("") | None => {
            let dir = req
                .repo
                .clone()
                .or_else(|| std::env::current_dir().ok());
            (dir.map(|p| PathBuf::from(normalize_path_key(&p))), None)
        }
        Some(explicit) => {
            let p = PathBuf::from(explicit);
            if !p.is_dir() {
                return Err(anyhow!("worktree path does not exist: {explicit}"));
            }
            (Some(PathBuf::from(normalize_path_key(&p))), None)
        }
    };

    let label = req
        .label
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("{}-{}", task.id, engine.as_str()));
    let preamble = build_worker_preamble(&task, &dispatch_id, worktree_path.as_deref());

    let (session_id, block_id) = if req.dry_run {
        (None, None)
    } else {
        let cwd = worktree_path
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .ok_or_else(|| anyhow!("cannot determine worker cwd"))?;
        let spawned = spawn_worker_with_model(
            rex,
            engine,
            &label,
            &cwd,
            &preamble,
            req.model.as_deref(),
            req.session.as_deref(),
        )?;
        (Some(spawned.session_id), spawned.block_id)
    };

    let wt_str = worktree_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());

    store.conn().execute(
        "INSERT INTO orch_dispatches (
            id, run_id, task_id, agent, model, label, session_id, block_id,
            worktree_path, branch, status, preamble, files_modified_json, created_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'running', ?11, '[]', ?12)",
        params![
            dispatch_id,
            task.run_id,
            task.id,
            engine.as_str(),
            req.model,
            label,
            session_id,
            block_id,
            wt_str,
            branch,
            preamble,
            now,
        ],
    )?;

    store.conn().execute(
        "UPDATE orch_tasks SET status = 'dispatched', active_dispatch_id = ?1, updated_at = ?2 WHERE id = ?3",
        params![dispatch_id, now, task.id],
    )?;
    touch_run(store, &task.run_id, &now);

    // Record dispatch mail in mailbox
    store.conn().execute(
        "INSERT INTO orch_messages (run_id, msg_type, from_addr, to_addr, subject, body, task_id, dispatch_id, created_at)
         VALUES (?1, 'dispatch', ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            task.run_id,
            format!("run:{}", task.run_id),
            format!("dispatch:{dispatch_id}"),
            format!("Dispatch {}: {}", task.id, task.title),
            preamble,
            task.id,
            dispatch_id,
            now,
        ],
    )?;

    Ok(OrchestrationReceipt {
        ok: true,
        id: dispatch_id.clone(),
        status: "running".to_string(),
        summary: format!(
            "started {} worker `{label}` for `{}` (dispatch `{dispatch_id}`)",
            engine.as_str(),
            task.id
        ),
        next_command: Some(format!(
            "rexkit hub mail check --run {} --wait 60",
            task.run_id
        )),
        coordinator_wake: None,
        data: Some(json!({
            "dispatch_id": dispatch_id,
            "task_id": task.id,
            "run_id": task.run_id,
            "label": label,
            "session_id": session_id,
            "block_id": block_id,
            "worktree_path": wt_str,
            "branch": branch,
            "dry_run": req.dry_run,
        })),
    })
}

fn spawn_worker_with_model(
    rex: &RexClient,
    engine: Engine,
    label: &str,
    cwd: &Path,
    prompt: &str,
    model: Option<&str>,
    session: Option<&str>,
) -> Result<crate::hub::layout::LayoutResult> {
    if model.is_none() {
        return spawn_conversation(
            rex,
            &SpawnRequest {
                label: label.to_string(),
                cwd: cwd.to_path_buf(),
                engine: engine.as_str().to_string(),
                session: session.map(ToString::to_string),
                prompt: Some(prompt.to_string()),
                task_file: None,
                focus: false,
            },
        );
    }

    match engine {
        Engine::Agy => {
            let _ = ensure_agy_trusted(cwd);
        }
        Engine::Codex => {
            let _ = ensure_codex_trusted(cwd);
        }
        _ => {}
    }

    let extra_args = match (engine, model) {
        (Engine::Claude | Engine::Codex | Engine::Agy, Some(m)) if !m.trim().is_empty() => {
            vec!["--model".to_string(), m.trim().to_string()]
        }
        _ => Vec::new(),
    };
    let cmd = build_spawn_command(engine, label, cwd, Some(prompt), true, &extra_args);
    let sid = if let Some(s) = session {
        s.to_string()
    } else {
        rex.whoami()?
            .session_id
            .ok_or_else(|| anyhow!("no active rex session; pass --session"))?
    };

    let mut args = vec![
        "window".to_string(),
        "new".to_string(),
        "-s".to_string(),
        sid.clone(),
        label.to_string(),
        "-c".to_string(),
        cwd.to_string_lossy().into_owned(),
        "--focus=false".to_string(),
        "--json".to_string(),
    ];
    if !cmd.is_empty() {
        args.push("--".to_string());
        args.extend(cmd);
    }
    let out = Command::new(rex.rex_bin())
        .args(&args)
        .stdin(Stdio::null())
        .output()
        .context("failed to spawn worker window")?;
    if !out.status.success() {
        return Err(anyhow!(
            "rex window new failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let val = serde_json::from_str::<Value>(&stdout).ok();
    let window_id = val
        .as_ref()
        .and_then(|v| v.get("window_id"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let block_id = val
        .as_ref()
        .and_then(|v| {
            v.get("block_ids")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_str)
                .or_else(|| v.get("block_id").and_then(Value::as_str))
        })
        .map(ToString::to_string);

    if let Some(ref bid) = block_id {
        let _ = Command::new(rex.rex_bin())
            .args(["block", "rename", "-s", &sid, bid, label])
            .stdin(Stdio::null())
            .output();
    }

    Ok(crate::hub::layout::LayoutResult {
        ok: true,
        session_id: sid,
        window_id,
        block_id,
        label: label.to_string(),
        message: format!("spawned {} worker `{label}`", engine.as_str()),
    })
}

/// Authoritative worker completion: strictly validates `dispatch_id` matches the task's current
/// active dispatch, delivers `worker_done` mail to `run:<run_id>`, updates task status,
/// automatically unlocks downstream DAG tasks, and wakes the bound run coordinator (when `req.wake == true`).
pub fn worker_done(
    rex: &RexClient,
    cfg: &Config,
    store: &HubStore,
    req: &WorkerDoneRequest,
) -> Result<OrchestrationReceipt> {
    let task = get_task(store, &req.task_id)?;
    let dispatch = worker_show(store, &req.dispatch_id)?;

    if dispatch.task_id != task.id {
        return Err(anyhow!(
            "dispatch `{}` belongs to task `{}`, not `{}`",
            dispatch.id,
            dispatch.task_id,
            task.id
        ));
    }
    if task.active_dispatch_id.as_deref() != Some(dispatch.id.as_str()) {
        return Err(anyhow!(
            "completion authority rejected: dispatch `{}` is not the active dispatch for task `{}` (active={:?})",
            dispatch.id,
            task.id,
            task.active_dispatch_id
        ));
    }
    if dispatch.status != "running" {
        return Err(anyhow!(
            "completion authority rejected: dispatch `{}` is already `{}`",
            dispatch.id,
            dispatch.status
        ));
    }

    let outcome_norm = req.outcome.trim().to_ascii_lowercase();
    let (task_status, disp_status) = match outcome_norm.as_str() {
        "succeeded" | "success" | "completed" | "ok" => ("completed", "completed"),
        "failed" | "fail" | "error" => ("failed", "failed"),
        other => {
            return Err(anyhow!(
                "invalid outcome `{other}`; expected `succeeded` or `failed`"
            ));
        }
    };

    let now = Utc::now().to_rfc3339();
    let files_json = serde_json::to_string(&req.files_modified)?;
    let result_val = json!({
        "dispatch_id": dispatch.id,
        "outcome": outcome_norm,
        "body": req.body,
        "files_modified": req.files_modified,
        "finished_at": now,
    });
    let result_json = serde_json::to_string(&result_val)?;

    store.conn().execute(
        "UPDATE orch_dispatches
         SET status = ?1, outcome = ?2, result_body = ?3, files_modified_json = ?4, finished_at = ?5
         WHERE id = ?6",
        params![
            disp_status,
            outcome_norm,
            req.body,
            files_json,
            now,
            dispatch.id
        ],
    )?;

    store.conn().execute(
        "UPDATE orch_tasks SET status = ?1, result_json = ?2, updated_at = ?3 WHERE id = ?4",
        params![task_status, result_json, now, task.id],
    )?;

    // Deliver worker_done mail to coordinator run inbox
    store.conn().execute(
        "INSERT INTO orch_messages (run_id, msg_type, from_addr, to_addr, subject, body, task_id, dispatch_id, created_at)
         VALUES (?1, 'worker_done', ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            task.run_id,
            format!("dispatch:{}", dispatch.id),
            format!("run:{}", task.run_id),
            format!("Worker {} {}: {}", dispatch.id, outcome_norm, task.title),
            req.body,
            task.id,
            dispatch.id,
            now,
        ],
    )?;

    let unlocked = if task_status == "completed" {
        unlock_downstream_tasks(store, &task.run_id)?
    } else {
        Vec::new()
    };
    touch_run(store, &task.run_id, &now);
    refresh_run_completion_status(store, &task.run_id, &now);

    let coordinator_wake = if req.wake {
        let wake_msg = format!(
            "[rexkit worker_done] task={} outcome={}: {} — 运行 rexkit hub mail check --run {}",
            task.id,
            outcome_norm,
            truncate_chars(req.body.trim(), 140),
            task.run_id
        );
        wake_run_coordinator(rex, cfg, store, &task.run_id, &wake_msg)
    } else {
        None
    };

    let next_command = if let Some(next_task) = unlocked.first() {
        Some(format!(
            "rexkit hub worker start --task {next_task} --agent claude --worktree new"
        ))
    } else {
        Some(format!("rexkit hub worker release {}", dispatch.id))
    };

    Ok(OrchestrationReceipt {
        ok: true,
        id: dispatch.id.clone(),
        status: task_status.to_string(),
        summary: format!(
            "task `{}` marked `{task_status}` by `{}`; unlocked {} downstream task(s)",
            task.id,
            dispatch.id,
            unlocked.len()
        ),
        next_command,
        coordinator_wake: coordinator_wake.clone(),
        data: Some(json!({
            "task_id": task.id,
            "dispatch_id": dispatch.id,
            "run_id": task.run_id,
            "outcome": outcome_norm,
            "unlocked_tasks": unlocked,
            "files_modified": req.files_modified,
            "coordinator_wake": coordinator_wake,
        })),
    })
}

pub fn worker_show(store: &HubStore, dispatch_id: &str) -> Result<OrchDispatch> {
    store
        .conn()
        .query_row(
            "SELECT id, run_id, task_id, agent, model, label, session_id, block_id,
                    worktree_path, branch, status, preamble, outcome, result_body,
                    files_modified_json, archive_output, created_at, finished_at
             FROM orch_dispatches WHERE id = ?1",
            params![dispatch_id],
            parse_dispatch_row,
        )
        .optional()?
        .ok_or_else(|| anyhow!("dispatch not found: `{dispatch_id}`"))
}

pub fn worker_read(
    rex: &RexClient,
    store: &HubStore,
    dispatch_id: &str,
    limit: Option<usize>,
) -> Result<WorkerReadResponse> {
    let disp = worker_show(store, dispatch_id)?;
    let max_lines = limit.unwrap_or(120).max(1);

    // If archived (released or stopped with captured screen), serve archive cleanly even after block close
    if let Some(ref archived) = disp.archive_output
        && !archived.trim().is_empty()
        && matches!(disp.status.as_str(), "released" | "stopped")
    {
        return Ok(WorkerReadResponse {
            dispatch_id: disp.id,
            task_id: disp.task_id,
            source: "archive".to_string(),
            status: disp.status,
            output: tail_non_empty_lines(archived, max_lines),
        });
    }

    // If still live in Rex, capture current screen
    if let (Some(sid), Some(bid)) = (&disp.session_id, &disp.block_id)
        && let Ok(screen) = rex.terminal_format(sid, bid, true, true, false)
        && !screen.trim().is_empty()
    {
        return Ok(WorkerReadResponse {
            dispatch_id: disp.id,
            task_id: disp.task_id,
            source: "live_screen".to_string(),
            status: disp.status,
            output: tail_non_empty_lines(&screen, max_lines),
        });
    }

    if let Some(ref archived) = disp.archive_output {
        return Ok(WorkerReadResponse {
            dispatch_id: disp.id,
            task_id: disp.task_id,
            source: "archive".to_string(),
            status: disp.status,
            output: tail_non_empty_lines(archived, max_lines),
        });
    }

    Ok(WorkerReadResponse {
        dispatch_id: disp.id,
        task_id: disp.task_id,
        source: "result".to_string(),
        status: disp.status,
        output: disp.result_body.unwrap_or_default(),
    })
}

/// Archive a worker's terminal output into SQLite and close its Rex pane so it remains readable via `worker_read`.
pub fn worker_release(
    rex: &RexClient,
    store: &HubStore,
    dispatch_id: &str,
) -> Result<OrchestrationReceipt> {
    let disp = worker_show(store, dispatch_id)?;
    let now = Utc::now().to_rfc3339();

    let mut archive = disp.archive_output.clone().unwrap_or_default();
    if let (Some(sid), Some(bid)) = (&disp.session_id, &disp.block_id) {
        if let Ok(screen) = rex.terminal_format(sid, bid, true, true, false)
            && !screen.trim().is_empty()
        {
            archive = screen;
        }
        let _ = close_conversation(
            rex,
            &CloseRequest {
                target: bid.clone(),
                session: Some(sid.clone()),
                force: true,
            },
        );
    }
    if archive.trim().is_empty()
        && let Some(ref body) = disp.result_body
    {
        archive = body.clone();
    }

    store.conn().execute(
        "UPDATE orch_dispatches
         SET status = 'released', archive_output = ?1, finished_at = COALESCE(finished_at, ?2)
         WHERE id = ?3",
        params![archive, now, disp.id],
    )?;

    Ok(OrchestrationReceipt {
        ok: true,
        id: disp.id.clone(),
        status: "released".to_string(),
        summary: format!(
            "archived {} bytes for `{}` and closed Rex pane",
            archive.len(),
            disp.id
        ),
        next_command: Some(format!("rexkit hub worker read {}", disp.id)),
        coordinator_wake: None,
        data: Some(json!({
            "dispatch_id": disp.id,
            "task_id": disp.task_id,
            "archived_bytes": archive.len(),
        })),
    })
}

pub fn worker_stop(
    rex: &RexClient,
    store: &HubStore,
    dispatch_id: &str,
) -> Result<OrchestrationReceipt> {
    let disp = worker_show(store, dispatch_id)?;
    let now = Utc::now().to_rfc3339();

    let mut archive = disp.archive_output.clone().unwrap_or_default();
    if let (Some(sid), Some(bid)) = (&disp.session_id, &disp.block_id) {
        if let Ok(screen) = rex.terminal_format(sid, bid, true, true, false)
            && !screen.trim().is_empty()
        {
            archive = screen;
        }
        let _ = close_conversation(
            rex,
            &CloseRequest {
                target: bid.clone(),
                session: Some(sid.clone()),
                force: true,
            },
        );
    }

    store.conn().execute(
        "UPDATE orch_dispatches SET status = 'stopped', archive_output = ?1, finished_at = ?2 WHERE id = ?3",
        params![archive, now, disp.id],
    )?;

    // Reset task back to `ready` if it was dispatched on this dispatch
    let _ = store.conn().execute(
        "UPDATE orch_tasks SET status = 'ready', updated_at = ?1 WHERE id = ?2 AND status = 'dispatched' AND active_dispatch_id = ?3",
        params![now, disp.task_id, disp.id],
    );

    Ok(OrchestrationReceipt {
        ok: true,
        id: disp.id.clone(),
        status: "stopped".to_string(),
        summary: format!("stopped dispatch `{}` and returned task `{}` to ready", disp.id, disp.task_id),
        next_command: Some(format!("rexkit hub worker retry {}", disp.id)),
        coordinator_wake: None,
        data: Some(json!({
            "dispatch_id": disp.id,
            "task_id": disp.task_id,
        })),
    })
}

pub fn worker_retry(
    rex: &RexClient,
    store: &HubStore,
    dispatch_id: &str,
    agent_override: Option<String>,
) -> Result<OrchestrationReceipt> {
    let old = worker_show(store, dispatch_id)?;
    if old.status == "running" {
        let _ = worker_stop(rex, store, dispatch_id);
    } else {
        // Ensure task can be re-dispatched if previously failed
        let now = Utc::now().to_rfc3339();
        let _ = store.conn().execute(
            "UPDATE orch_tasks SET status = 'ready', updated_at = ?1 WHERE id = ?2 AND status IN ('failed', 'dispatched')",
            params![now, old.task_id],
        );
    }

    let agent = agent_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(old.agent);
    let wt_mode = old
        .worktree_path
        .as_deref()
        .filter(|p| Path::new(p).is_dir())
        .map(ToString::to_string)
        .or_else(|| Some("current".to_string()));

    worker_start(
        rex,
        store,
        &WorkerStartRequest {
            task_id: old.task_id,
            agent,
            worktree_mode: wt_mode,
            repo: old.worktree_path.map(PathBuf::from),
            branch_from: None,
            model: old.model,
            label: Some(old.label),
            session: old.session_id,
            dry_run: old.block_id.is_none(),
        },
    )
}

// ---------------------------------------------------------------------------
// Mailbox (Broadcast & Targeted)
// ---------------------------------------------------------------------------

pub fn mail_send(
    rex: &RexClient,
    cfg: &Config,
    store: &HubStore,
    req: &MailSendRequest,
) -> Result<MailSendResult> {
    let to = req.to.trim();
    if to.is_empty() {
        return Err(anyhow!("mail recipient `to` cannot be empty"));
    }
    let msg_type = req
        .msg_type
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "status".to_string());
    if !matches!(
        msg_type.as_str(),
        "dispatch" | "worker_done" | "status" | "question" | "answer" | "escalation" | "heartbeat"
    ) {
        return Err(anyhow!("invalid mail msg_type `{msg_type}`"));
    }

    let from_addr = req
        .from_addr
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "coordinator".to_string());

    let recipients = resolve_mail_recipients(rex, to)?;
    let now = Utc::now().to_rfc3339();
    let mut delivered_ids = Vec::with_capacity(recipients.len());
    let mut woken_blocks = Vec::new();

    for recip in &recipients {
        store.conn().execute(
            "INSERT INTO orch_messages (run_id, msg_type, from_addr, to_addr, subject, body, task_id, dispatch_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                req.run_id,
                msg_type,
                from_addr,
                recip,
                req.subject.trim(),
                req.body,
                req.task_id,
                req.dispatch_id,
                now,
            ],
        )?;
        let mid = store.conn().last_insert_rowid();
        delivered_ids.push(mid);

        if req.wake
            && let Some((wake_session, target_block)) = resolve_wake_block(rex, store, recip)
        {
            let wake_text = format!(
                "[rexkit mail #{mid}] {} — 运行 `rexkit hub mail check --to {}` 查看完整消息。",
                truncate_chars(req.subject.trim(), 120),
                recip
            );
            if let Ok(dr) = send_message(
                rex,
                cfg,
                &SendRequest {
                    target: target_block.clone(),
                    message: wake_text,
                    session: wake_session,
                    wait_approval_secs: 0,
                    force: false,
                    timeout_secs: Some(10),
                },
            ) && matches!(
                dr.status,
                DeliveryStatus::Delivered | DeliveryStatus::Queued
            ) {
                woken_blocks.push(target_block);
            }
        }
    }

    Ok(MailSendResult {
        delivered_ids,
        resolved_recipients: recipients,
        woken_blocks,
    })
}

pub fn resolve_mail_recipients(rex: &RexClient, to: &str) -> Result<Vec<String>> {
    if !to.starts_with('@') {
        return Ok(vec![to.to_string()]);
    }
    let blocks = discover_blocks(rex, None, &crate::config::ApprovalConfig::default()).unwrap_or_default();
    let mut out = Vec::new();
    let lower = to.to_ascii_lowercase();

    if lower == "@all" {
        for b in blocks.into_iter().filter(|b| b.engine.is_ai_agent()) {
            out.push(b.block_id);
        }
    } else if lower == "@idle" {
        for b in blocks
            .into_iter()
            .filter(|b| b.engine.is_ai_agent() && b.state == ConversationState::Idle)
        {
            out.push(b.block_id);
        }
    } else if matches!(lower.as_str(), "@claude" | "@codex" | "@agy" | "@opencode") {
        let eng = Engine::from_str(&lower[1..])?;
        for b in blocks.into_iter().filter(|b| b.engine == eng) {
            out.push(b.block_id);
        }
    } else if let Some(raw_wt) = to.strip_prefix("@worktree:") {
        let norm_wt = normalize_path_key(Path::new(raw_wt.trim()));
        for b in blocks {
            if let Some(ref cwd) = b.cwd {
                let norm_cwd = normalize_path_key(Path::new(cwd));
                if norm_cwd == norm_wt || norm_cwd.starts_with(&format!("{norm_wt}/")) {
                    out.push(b.block_id);
                }
            }
        }
    } else {
        return Err(anyhow!(
            "unsupported broadcast address `{to}`; supported: @all, @idle, @claude, @codex, @agy, @worktree:<path>"
        ));
    }

    if out.is_empty() {
        // Persist at the group address itself so consumers polling that group don't lose the message
        out.push(to.to_string());
    }
    Ok(out)
}

/// Resolve a mailbox address (`block:<id>`, `dispatch:<id>`, `run:<id>`, or exact `block_label`)
/// to `(Option<session_id>, block_id)` for waking the target terminal.
pub fn resolve_wake_block(
    rex: &RexClient,
    store: &HubStore,
    recip: &str,
) -> Option<(Option<String>, String)> {
    let r = recip.trim();
    if r.is_empty() {
        return None;
    }
    if r.starts_with("block:") {
        return Some((None, r.to_string()));
    }
    if let Some(disp_id) = r.strip_prefix("dispatch:") {
        let disp = worker_show(store, disp_id).ok()?;
        let bid = disp.block_id?;
        return Some((disp.session_id, bid));
    }
    if let Some(run_id) = r.strip_prefix("run:") {
        let pair: Option<(Option<String>, Option<String>)> = store
            .conn()
            .query_row(
                "SELECT coordinator_session_id, coordinator_block_id FROM orch_runs WHERE id = ?1",
                params![run_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        if let Some((sid, Some(bid))) = pair
            && !bid.trim().is_empty()
        {
            return Some((sid, bid));
        }
        return None;
    }
    if let Ok(Some(blk)) = resolve_target_block(rex, r, None) {
        return Some((Some(blk.session_id), blk.block_id));
    }
    None
}

fn wake_run_coordinator(
    rex: &RexClient,
    cfg: &Config,
    store: &HubStore,
    run_id: &str,
    wake_message: &str,
) -> Option<DeliveryResult> {
    let (session_id, block_id) = resolve_wake_block(rex, store, &format!("run:{run_id}"))?;
    match send_message(
        rex,
        cfg,
        &SendRequest {
            target: block_id.clone(),
            message: wake_message.to_string(),
            session: session_id.clone(),
            wait_approval_secs: 0,
            force: false,
            timeout_secs: Some(12),
        },
    ) {
        Ok(res) => Some(res),
        Err(err) => Some(DeliveryResult {
            status: DeliveryStatus::Timeout,
            target: block_id,
            session_id,
            block_id: None,
            label: None,
            attempts: 0,
            message: format!("coordinator wake failed (non-fatal): {err}"),
            delivered_text: Some(wake_message.to_string()),
        }),
    }
}

pub fn mail_check(store: &HubStore, req: &MailCheckRequest) -> Result<MailCheckResponse> {
    let deadline = Instant::now() + Duration::from_secs(req.wait_secs);

    loop {
        let messages = query_mailbox(store, req.run_id.as_deref(), req.to_addr.as_deref(), req.all)?;
        if !messages.is_empty() || req.wait_secs == 0 || Instant::now() >= deadline {
            if !req.peek && !messages.is_empty() {
                let now = Utc::now().to_rfc3339();
                for m in &messages {
                    if m.acked_at.is_none() {
                        let _ = store.conn().execute(
                            "UPDATE orch_messages SET acked_at = ?1 WHERE id = ?2",
                            params![now, m.id],
                        );
                    }
                }
            }
            return Ok(MailCheckResponse {
                count: messages.len(),
                peek: req.peek,
                messages,
            });
        }
        thread::sleep(Duration::from_millis(400));
    }
}

fn query_mailbox(
    store: &HubStore,
    run_id: Option<&str>,
    to_addr: Option<&str>,
    include_acked: bool,
) -> Result<Vec<OrchMessage>> {
    let ack_clause = if include_acked {
        ""
    } else {
        " AND acked_at IS NULL"
    };

    let mut out = Vec::new();
    match (run_id, to_addr) {
        (Some(rid), Some(to)) => {
            let sql = format!(
                "SELECT id, run_id, msg_type, from_addr, to_addr, subject, body, task_id, dispatch_id, created_at, acked_at
                 FROM orch_messages WHERE run_id = ?1 AND to_addr = ?2{ack_clause} ORDER BY id ASC"
            );
            let mut stmt = store.conn().prepare(&sql)?;
            for r in stmt.query_map(params![rid, to], parse_message_row)? {
                out.push(r?);
            }
        }
        (Some(rid), None) => {
            let sql = format!(
                "SELECT id, run_id, msg_type, from_addr, to_addr, subject, body, task_id, dispatch_id, created_at, acked_at
                 FROM orch_messages WHERE (run_id = ?1 OR to_addr = ?2){ack_clause} ORDER BY id ASC"
            );
            let mut stmt = store.conn().prepare(&sql)?;
            for r in stmt.query_map(params![rid, format!("run:{rid}")], parse_message_row)? {
                out.push(r?);
            }
        }
        (None, Some(to)) => {
            let sql = format!(
                "SELECT id, run_id, msg_type, from_addr, to_addr, subject, body, task_id, dispatch_id, created_at, acked_at
                 FROM orch_messages WHERE to_addr = ?1{ack_clause} ORDER BY id ASC"
            );
            let mut stmt = store.conn().prepare(&sql)?;
            for r in stmt.query_map(params![to], parse_message_row)? {
                out.push(r?);
            }
        }
        (None, None) => {
            let sql = format!(
                "SELECT id, run_id, msg_type, from_addr, to_addr, subject, body, task_id, dispatch_id, created_at, acked_at
                 FROM orch_messages WHERE 1=1{ack_clause} ORDER BY id ASC LIMIT 100"
            );
            let mut stmt = store.conn().prepare(&sql)?;
            for r in stmt.query_map([], parse_message_row)? {
                out.push(r?);
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Ask & Decision Gates (First-Resolution Lock)
// ---------------------------------------------------------------------------

pub fn gate_create(store: &HubStore, req: &GateCreateRequest) -> Result<OrchGate> {
    if req.question.trim().is_empty() {
        return Err(anyhow!("gate question cannot be empty"));
    }
    let id = new_short_id("gate");
    let now = Utc::now().to_rfc3339();
    let opts_json = serde_json::to_string(&req.options)?;

    // Infer run_id from task if omitted
    let run_id = match (&req.run_id, &req.task_id) {
        (Some(r), _) => Some(r.clone()),
        (None, Some(tid)) => get_task(store, tid).ok().map(|t| t.run_id),
        (None, None) => None,
    };

    store.conn().execute(
        "INSERT INTO orch_gates (id, run_id, task_id, dispatch_id, question, options_json, status, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'open', ?7)",
        params![
            id,
            run_id,
            req.task_id,
            req.dispatch_id,
            req.question.trim(),
            opts_json,
            now,
        ],
    )?;

    if let Some(ref tid) = req.task_id {
        let _ = store.conn().execute(
            "UPDATE orch_tasks SET status = 'blocked', updated_at = ?1 WHERE id = ?2 AND status IN ('ready', 'dispatched')",
            params![now, tid],
        );
    }

    Ok(OrchGate {
        id,
        run_id,
        task_id: req.task_id.clone(),
        dispatch_id: req.dispatch_id.clone(),
        question: req.question.trim().to_string(),
        options: req.options.clone(),
        status: "open".to_string(),
        resolution: None,
        resolved_by: None,
        created_at: now,
        resolved_at: None,
    })
}

pub fn ask(
    rex: &RexClient,
    cfg: &Config,
    store: &HubStore,
    req: &AskRequest,
) -> Result<AskResponse> {
    let gate = gate_create(
        store,
        &GateCreateRequest {
            run_id: req.run_id.clone(),
            task_id: req.task_id.clone(),
            dispatch_id: req.dispatch_id.clone(),
            question: req.question.clone(),
            options: req.options.clone(),
        },
    )?;

    let to_addr = gate
        .run_id
        .as_deref()
        .map(|r| format!("run:{r}"))
        .unwrap_or_else(|| "coordinator".to_string());
    let from_addr = req
        .dispatch_id
        .as_deref()
        .map(|d| format!("dispatch:{d}"))
        .or_else(|| req.task_id.as_deref().map(|t| format!("task:{t}")))
        .unwrap_or_else(|| "worker".to_string());
    let body = if req.options.is_empty() {
        format!("[gate:{}] {}", gate.id, req.question.trim())
    } else {
        format!(
            "[gate:{}] {}\nOptions: {}",
            gate.id,
            req.question.trim(),
            req.options.join(" | ")
        )
    };
    let now = Utc::now().to_rfc3339();
    store.conn().execute(
        "INSERT INTO orch_messages (run_id, msg_type, from_addr, to_addr, subject, body, task_id, dispatch_id, created_at)
         VALUES (?1, 'question', ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            gate.run_id,
            from_addr,
            to_addr,
            format!("Question ({}): {}", gate.id, truncate_chars(req.question.trim(), 80)),
            body,
            req.task_id,
            req.dispatch_id,
            now,
        ],
    )?;

    let coordinator_wake = if req.wake
        && let Some(ref rid) = gate.run_id
    {
        let task_part = req
            .task_id
            .as_deref()
            .map(|t| format!(" task={t}"))
            .unwrap_or_default();
        let wake_msg = format!(
            "[rexkit ask] gate={}{task_part}: {} — 运行 rexkit hub gate resolve {} \"<答案>\"",
            gate.id,
            truncate_chars(req.question.trim(), 120),
            gate.id
        );
        wake_run_coordinator(rex, cfg, store, rid, &wake_msg)
    } else {
        None
    };

    let deadline = Instant::now() + Duration::from_secs(req.wait_secs);
    let mut current = gate;
    while req.wait_secs > 0 && current.status == "open" && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(400));
        if let Ok(fresh) = get_gate(store, &current.id) {
            current = fresh;
        }
    }

    let resolved = current.status == "resolved";
    let resolution = current.resolution.clone();
    let next_command = format!(
        "rexkit hub gate resolve {} --resolution \"<answer>\"",
        current.id
    );
    Ok(AskResponse {
        gate: current,
        resolved,
        resolution,
        next_command,
        coordinator_wake,
    })
}

/// Resolve an open decision gate. Enforces first-resolution lock:
/// - Same resolution again -> `already_resolved` (`conflict = false`)
/// - Different resolution -> `answer_conflict` (`conflict = true`, preserves original decision)
pub fn gate_resolve(store: &HubStore, req: &GateResolveRequest) -> Result<GateResolveResponse> {
    let resolution = req.resolution.trim();
    if resolution.is_empty() {
        return Err(anyhow!("gate resolution cannot be empty"));
    }
    let existing = get_gate(store, &req.gate_id)?;

    if existing.status == "resolved" {
        let same = existing.resolution.as_deref() == Some(resolution);
        return Ok(GateResolveResponse {
            status: if same {
                "already_resolved".to_string()
            } else {
                "answer_conflict".to_string()
            },
            gate: existing,
            unlocked_tasks: Vec::new(),
            conflict: !same,
        });
    }

    let now = Utc::now().to_rfc3339();
    let resolved_by = req
        .resolved_by
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "coordinator".to_string());

    store.conn().execute(
        "UPDATE orch_gates SET status = 'resolved', resolution = ?1, resolved_by = ?2, resolved_at = ?3 WHERE id = ?4",
        params![resolution, resolved_by, now, existing.id],
    )?;

    // Post answer mail to waiting dispatch or run
    let to_addr = existing
        .dispatch_id
        .as_deref()
        .map(|d| format!("dispatch:{d}"))
        .or_else(|| existing.run_id.as_deref().map(|r| format!("run:{r}")))
        .unwrap_or_else(|| "coordinator".to_string());
    store.conn().execute(
        "INSERT INTO orch_messages (run_id, msg_type, from_addr, to_addr, subject, body, task_id, dispatch_id, created_at)
         VALUES (?1, 'answer', ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            existing.run_id,
            resolved_by,
            to_addr,
            format!("Gate {} resolved", existing.id),
            resolution,
            existing.task_id,
            existing.dispatch_id,
            now,
        ],
    )?;

    let mut unlocked_tasks = Vec::new();
    if let Some(ref tid) = existing.task_id {
        let remaining_open: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM orch_gates WHERE task_id = ?1 AND status = 'open'",
                params![tid],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if remaining_open == 0
            && let Ok(task) = get_task(store, tid)
            && task.status == "blocked"
        {
            let restored_status = if task.active_dispatch_id.is_some() {
                "dispatched"
            } else {
                "ready"
            };
            store.conn().execute(
                "UPDATE orch_tasks SET status = ?1, updated_at = ?2 WHERE id = ?3",
                params![restored_status, now, tid],
            )?;
            unlocked_tasks.push(tid.clone());
        }
    }
    if let Some(ref rid) = existing.run_id {
        for u in unlock_downstream_tasks(store, rid)? {
            if !unlocked_tasks.contains(&u) {
                unlocked_tasks.push(u);
            }
        }
    }

    let updated = get_gate(store, &existing.id)?;
    Ok(GateResolveResponse {
        status: "resolved".to_string(),
        gate: updated,
        unlocked_tasks,
        conflict: false,
    })
}

pub fn gate_list(store: &HubStore, run_id: Option<&str>, open_only: bool) -> Result<Vec<OrchGate>> {
    let status_clause = if open_only {
        " AND status = 'open'"
    } else {
        ""
    };
    let mut out = Vec::new();
    if let Some(rid) = run_id {
        let sql = format!(
            "SELECT id, run_id, task_id, dispatch_id, question, options_json, status, resolution, resolved_by, created_at, resolved_at
             FROM orch_gates WHERE run_id = ?1{status_clause} ORDER BY created_at DESC"
        );
        let mut stmt = store.conn().prepare(&sql)?;
        for r in stmt.query_map(params![rid], parse_gate_row)? {
            out.push(r?);
        }
    } else {
        let sql = format!(
            "SELECT id, run_id, task_id, dispatch_id, question, options_json, status, resolution, resolved_by, created_at, resolved_at
             FROM orch_gates WHERE 1=1{status_clause} ORDER BY created_at DESC"
        );
        let mut stmt = store.conn().prepare(&sql)?;
        for r in stmt.query_map([], parse_gate_row)? {
            out.push(r?);
        }
    }
    Ok(out)
}

fn get_gate(store: &HubStore, gate_id: &str) -> Result<OrchGate> {
    store
        .conn()
        .query_row(
            "SELECT id, run_id, task_id, dispatch_id, question, options_json, status, resolution, resolved_by, created_at, resolved_at
             FROM orch_gates WHERE id = ?1",
            params![gate_id],
            parse_gate_row,
        )
        .optional()?
        .ok_or_else(|| anyhow!("gate not found: `{gate_id}`"))
}

// ---------------------------------------------------------------------------
// Dashboard / Discovery Enrichment Helper
// ---------------------------------------------------------------------------

pub(crate) fn load_active_block_orch_contexts(
    store: &HubStore,
) -> HashMap<String, ActiveBlockOrchContext> {
    let mut map: HashMap<String, ActiveBlockOrchContext> = HashMap::new();

    // Active dispatches mapped by block_id
    if let Ok(mut stmt) = store.conn().prepare(
        "SELECT d.block_id, d.id, t.id, t.title, t.note
         FROM orch_dispatches d
         JOIN orch_tasks t ON t.id = d.task_id
         WHERE d.block_id IS NOT NULL AND d.status = 'running'",
    ) && let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, Option<String>>(4)?,
        ))
    }) {
        for row in rows.flatten() {
            let (block_id, disp_id, task_id, task_title, task_note) = row;
            let open_gates: usize = store
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM orch_gates WHERE (task_id = ?1 OR dispatch_id = ?2) AND status = 'open'",
                    params![task_id, disp_id],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0) as usize;
            let unread_mail: usize = store
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM orch_messages WHERE (to_addr = ?1 OR to_addr = ?2) AND acked_at IS NULL",
                    params![block_id, format!("dispatch:{disp_id}")],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0) as usize;
            map.insert(
                block_id,
                ActiveBlockOrchContext {
                    task_id: Some(task_id),
                    task_title: Some(task_title),
                    task_note,
                    open_gates_count: open_gates,
                    unread_mail_count: unread_mail,
                },
            );
        }
    }

    // Also count direct unread messages addressed to any `block:<id>` even without an active dispatch
    if let Ok(mut stmt) = store.conn().prepare(
        "SELECT to_addr, COUNT(*) FROM orch_messages
         WHERE to_addr LIKE 'block:%' AND acked_at IS NULL
         GROUP BY to_addr",
    ) && let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) {
        let mut seen = HashSet::new();
        for (bid, cnt) in rows.flatten() {
            if seen.insert(bid.clone()) {
                let entry = map.entry(bid).or_default();
                entry.unread_mail_count = entry.unread_mail_count.max(cnt as usize);
            }
        }
    }

    map
}

// ---------------------------------------------------------------------------
// Internal row parsers
// ---------------------------------------------------------------------------

fn list_dispatches_for_run(store: &HubStore, run_id: &str) -> Result<Vec<OrchDispatch>> {
    let mut stmt = store.conn().prepare(
        "SELECT id, run_id, task_id, agent, model, label, session_id, block_id,
                worktree_path, branch, status, preamble, outcome, result_body,
                files_modified_json, archive_output, created_at, finished_at
         FROM orch_dispatches WHERE run_id = ?1 ORDER BY created_at DESC",
    )?;
    let rows = stmt.query_map(params![run_id], parse_dispatch_row)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn list_recent_messages_for_run(
    store: &HubStore,
    run_id: &str,
    limit: usize,
) -> Result<Vec<OrchMessage>> {
    let mut stmt = store.conn().prepare(
        "SELECT id, run_id, msg_type, from_addr, to_addr, subject, body, task_id, dispatch_id, created_at, acked_at
         FROM orch_messages WHERE run_id = ?1 OR to_addr = ?2 ORDER BY id DESC LIMIT ?3",
    )?;
    let rows = stmt.query_map(
        params![run_id, format!("run:{run_id}"), limit as i64],
        parse_message_row,
    )?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    out.reverse();
    Ok(out)
}

fn parse_task_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<OrchTask> {
    let deps_str: String = row.get(5)?;
    let depends_on: Vec<String> = serde_json::from_str(&deps_str).unwrap_or_default();
    let result_str: Option<String> = row.get(7)?;
    let result = result_str.and_then(|s| serde_json::from_str(&s).ok());
    Ok(OrchTask {
        id: row.get(0)?,
        run_id: row.get(1)?,
        title: row.get(2)?,
        spec: row.get(3)?,
        status: row.get(4)?,
        depends_on,
        note: row.get(6)?,
        result,
        active_dispatch_id: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

fn parse_dispatch_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<OrchDispatch> {
    let files_str: String = row.get(14)?;
    let files_modified: Vec<String> = serde_json::from_str(&files_str).unwrap_or_default();
    Ok(OrchDispatch {
        id: row.get(0)?,
        run_id: row.get(1)?,
        task_id: row.get(2)?,
        agent: row.get(3)?,
        model: row.get(4)?,
        label: row.get(5)?,
        session_id: row.get(6)?,
        block_id: row.get(7)?,
        worktree_path: row.get(8)?,
        branch: row.get(9)?,
        status: row.get(10)?,
        preamble: row.get(11)?,
        outcome: row.get(12)?,
        result_body: row.get(13)?,
        files_modified,
        archive_output: row.get(15)?,
        created_at: row.get(16)?,
        finished_at: row.get(17)?,
    })
}

fn parse_message_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<OrchMessage> {
    Ok(OrchMessage {
        id: row.get(0)?,
        run_id: row.get(1)?,
        msg_type: row.get(2)?,
        from_addr: row.get(3)?,
        to_addr: row.get(4)?,
        subject: row.get(5)?,
        body: row.get(6)?,
        task_id: row.get(7)?,
        dispatch_id: row.get(8)?,
        created_at: row.get(9)?,
        acked_at: row.get(10)?,
    })
}

fn parse_gate_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<OrchGate> {
    let opts_str: String = row.get(5)?;
    let options: Vec<String> = serde_json::from_str(&opts_str).unwrap_or_default();
    Ok(OrchGate {
        id: row.get(0)?,
        run_id: row.get(1)?,
        task_id: row.get(2)?,
        dispatch_id: row.get(3)?,
        question: row.get(4)?,
        options,
        status: row.get(6)?,
        resolution: row.get(7)?,
        resolved_by: row.get(8)?,
        created_at: row.get(9)?,
        resolved_at: row.get(10)?,
    })
}

fn slug_short(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if ch.is_whitespace() || ch == '-' || ch == '_' {
            if !out.ends_with('-') && !out.is_empty() {
                out.push('-');
            }
        }
        if out.len() >= 16 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "work".to_string()
    } else {
        trimmed
    }
}
