use crate::config::Config;
use crate::hub::delivery::{
    DeliveryResult, DeliveryStatus, SendRequest, resolve_target_block, send_leased,
};
use crate::hub::discovery::{
    ConversationState, ConversationSummary, Engine, detect_prompt_draft, discover_blocks,
    is_screen_busy, is_screen_confirming, is_screen_queued, probe_single_conversation,
    tail_non_empty_lines, truncate_chars,
};
use crate::hub::layout::build_spawn_command;
use crate::hub::scope::Scope;
use crate::hub::sessions::{EngineLogRoots, SourceSnapshot, scan_interventions};
use crate::hub::store::HubStore;
use crate::hub::worktree::{WorktreeCreateRequest, normalize_path_key, wt_create};
use crate::rex_client::RexClient;
use anyhow::{Context, Result, anyhow, ensure};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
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
    #[serde(default = "crate::rex_client::default_local_host")]
    pub host: String,
    pub agent: String,
    pub model: Option<String>,
    pub label: String,
    pub session_id: Option<String>,
    pub block_id: Option<String>,
    pub worktree_path: Option<String>,
    pub branch: Option<String>,
    /// `starting` | `running` | `completed` | `failed` | `released` | `stopped`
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
    /// Optional target Rex host (`None` or `"local"` = local host; e.g. `"devbox-nl"`).
    #[serde(default)]
    pub host: Option<String>,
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

fn current_actor_block() -> Result<String> {
    if let Some((_, Some(block))) = super::desk::current_actor_override()
        && !block.trim().is_empty()
    {
        return Ok(block);
    }
    std::env::var("REX_BLOCK").context("REX_BLOCK is not set")
}

fn write_tx(store: &HubStore, coordinator: bool) -> Result<Transaction<'_>> {
    let tx = Transaction::new_unchecked(store.conn(), TransactionBehavior::Immediate)?;
    super::desk::guard(&tx, coordinator)?;
    Ok(tx)
}

fn require_active_run(store: &HubStore, run_id: &str) -> Result<()> {
    ensure!(
        !run_id.starts_with("desk:"),
        "use the desk workflow for managed tasks"
    );
    let active: bool = store.conn().query_row(
        "SELECT EXISTS(SELECT 1 FROM orch_runs WHERE id = ?1 AND status = 'active')",
        [run_id],
        |row| row.get(0),
    )?;
    ensure!(active, "run is missing or inactive: `{run_id}`");
    Ok(())
}

fn active_worker(
    db: &Connection,
    dispatch: Option<&str>,
    block: Option<&str>,
) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT d.block_id FROM orch_dispatches d
           JOIN orch_tasks t ON t.id=d.task_id AND t.active_dispatch_id=d.id AND t.run_id=d.run_id
           JOIN orch_runs r ON r.id=t.run_id
           WHERE (?1 IS NULL OR d.id=?1) AND (?2 IS NULL OR d.block_id=?2)
             AND d.block_id IS NOT NULL AND d.status='running'
             AND t.status IN ('dispatched','blocked') AND r.status='active'",
            params![dispatch, block],
            |r| r.get(0),
        )
        .optional()?)
}

pub(crate) fn owns_address(db: &Connection, actor: &str, address: &str) -> Result<bool> {
    if actor.trim().is_empty() || address.trim().is_empty() {
        return Ok(false);
    }
    if let Some(dispatch) = address.strip_prefix("dispatch:") {
        return Ok(active_worker(db, Some(dispatch), Some(actor))?.is_some());
    }
    let target = if let Some(run) = address.strip_prefix("run:") {
        let block = db
            .query_row(
                "SELECT coordinator_block_id FROM orch_runs WHERE id=?1",
                [run],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        let Some(block) = block else { return Ok(false) };
        block
    } else {
        address.to_string()
    };
    Ok(super::desk::route(db, &target)?
        .as_deref()
        .unwrap_or(&target)
        == actor)
}

pub(crate) fn rebind_coordinator(
    tx: &Transaction<'_>,
    old_block: &str,
    new_block: &str,
    new_session: &str,
) -> Result<usize> {
    ensure!(
        [old_block, new_block, new_session]
            .iter()
            .all(|s| !s.trim().is_empty() && s.trim() == *s),
        "coordinator transfer requires exact block and session IDs"
    );
    tx.execute(
        "UPDATE orch_messages SET to_addr = ?2
         WHERE to_addr = ?1 AND acked_at IS NULL
           AND (run_id IS NULL OR run_id IN (
               SELECT id FROM orch_runs WHERE status = 'active' AND coordinator_block_id = ?1
           ))",
        params![old_block, new_block],
    )?;
    Ok(tx.execute(
        "UPDATE orch_runs SET coordinator_block_id = ?2, coordinator_session_id = ?3, updated_at = ?4
         WHERE status = 'active' AND coordinator_block_id = ?1",
        params![old_block, new_block, new_session, Utc::now().to_rfc3339()],
    )?)
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Acceptance {
    version: String,
    checks: Vec<String>,
    #[serde(default)]
    authorization_required: bool,
}

fn acceptance(spec: &str) -> Result<Option<Acceptance>> {
    let parsed = match serde_json::from_str::<Value>(spec) {
        Ok(v) => v,
        Err(err) if spec.trim_start().starts_with('{') && spec.contains("\"acceptance\"") => {
            return Err(err).context("invalid task acceptance JSON");
        }
        Err(_) => return Ok(None),
    };
    let Some(value) = parsed.get("acceptance") else {
        return Ok(None);
    };
    let rule: Acceptance = serde_json::from_value(value.clone()).context("invalid acceptance")?;
    let mut names = HashSet::new();
    ensure!(
        !rule.version.trim().is_empty()
            && !rule.checks.is_empty()
            && rule
                .checks
                .iter()
                .all(|c| !c.trim().is_empty() && names.insert(c.trim())),
        "acceptance requires version and distinct, non-empty checks"
    );
    Ok(Some(rule))
}

fn has_open_gate(store: &HubStore, task_id: &str) -> Result<bool> {
    Ok(store.conn().query_row(
        "SELECT EXISTS(SELECT 1 FROM orch_gates WHERE task_id = ?1 AND status = 'open')",
        [task_id],
        |row| row.get(0),
    )?)
}

fn is_complete(store: &HubStore, task: &OrchTask) -> Result<bool> {
    if task.status != "completed" || has_open_gate(store, &task.id)? {
        return Ok(false);
    }
    if acceptance(&task.spec)?.is_none() {
        return Ok(true);
    }
    let Some(gate_id) = task
        .result
        .as_ref()
        .and_then(|r| r["acceptance_gate_id"].as_str())
    else {
        return Ok(false);
    };
    let gate = get_gate(store, gate_id)?;
    let Some(id) = task.active_dispatch_id.as_deref() else {
        return Ok(false);
    };
    if !gate_id.starts_with("accept_")
        || gate.status != "resolved"
        || gate.task_id.as_ref() != Some(&task.id)
        || gate.run_id.as_ref() != Some(&task.run_id)
        || gate.dispatch_id.as_deref() != Some(id)
    {
        return Ok(false);
    }
    let dispatch = worker_show(store, id)?;
    let recorded = GateResolveRequest {
        gate_id: gate.id,
        resolution: gate.resolution.unwrap_or_default(),
        resolved_by: gate.resolved_by,
    };
    Ok(matches!(dispatch.status.as_str(), "completed" | "released")
        && matches!(
            acceptance_decision(task, &dispatch, &recorded),
            Ok("completed")
        ))
}

fn dependencies_passed(store: &HubStore, run: &str, deps: &[String]) -> Result<bool> {
    let mut ready = true;
    for id in deps {
        let task = get_task(store, id)?;
        ensure!(
            task.run_id == run,
            "dependency `{id}` belongs to another run"
        );
        ready &= is_complete(store, &task)?;
    }
    Ok(ready)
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

    let tx = write_tx(store, true)?;
    let (coord_block, coord_session) = if super::desk::active(&tx)? {
        let target = match req.coordinator_block_id.clone() {
            Some(id) => id,
            None => current_actor_block()?,
        };
        let block =
            super::desk::route(&tx, target.trim())?.context("coordinator has no current role")?;
        let session: String = tx.query_row(
            "SELECT session_id FROM desk_roles WHERE block_id = ?1",
            [&block],
            |r| r.get(0),
        )?;
        ensure!(
            req.coordinator_session_id
                .as_ref()
                .is_none_or(|sid| sid == &session),
            "coordinator session changed"
        );
        (Some(block), Some(session))
    } else {
        resolve_run_coordinator(
            rex,
            req.coordinator_block_id.as_deref(),
            req.coordinator_session_id.as_deref(),
        )
    };

    let id = new_short_id("run");
    let now = Utc::now().to_rfc3339();
    store.conn().execute(
        "INSERT INTO orch_runs (id, objective, status, coordinator_block_id, coordinator_session_id, created_at, updated_at)
         VALUES (?1, ?2, 'active', ?3, ?4, ?5, ?6)",
        params![id, objective, coord_block, coord_session, now, now],
    )?;
    tx.commit()?;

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
    let block_id = super::desk::current_actor_override()
        .and_then(|(_, b)| b)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| who.as_ref().and_then(|w| w.block_id.clone()))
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
        let open_gates: usize = store.conn().query_row(
            "SELECT COUNT(*) FROM orch_gates WHERE run_id = ?1 AND status = 'open'",
            params![id],
            |r| r.get::<_, i64>(0),
        )? as usize;
        let unread_messages: usize = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM orch_messages WHERE (run_id = ?1 OR to_addr = ?2) AND acked_at IS NULL",
                params![id, format!("run:{id}")],
                |r| r.get::<_, i64>(0),
            )? as usize;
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
    let tx = write_tx(store, true)?;
    require_active_run(store, &req.run_id)?;
    let acceptance = acceptance(&req.spec)?;
    let all_deps_completed = dependencies_passed(store, &req.run_id, &req.depends_on)?;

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
    touch_run(store, &req.run_id, &now)?;
    tx.commit()?;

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
            "acceptance": acceptance,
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
    let metadata_only = req.status.is_none() && req.result.is_none();
    let tx = write_tx(store, !metadata_only)?;
    let mut task = get_task(store, &req.task_id)?;
    super::desk::ensure_unmanaged(&tx, &task.id)?;
    let now = Utc::now().to_rfc3339();
    if metadata_only && super::desk::active(&tx)? && super::desk::guard(&tx, true).is_err() {
        let id = task
            .active_dispatch_id
            .as_deref()
            .context("no active worker")?;
        let dispatch = worker_show(store, id)?;
        check_worker(store, &task, &dispatch, "running")?;
        check_worker_sender(store, &dispatch)?;
    }
    if !metadata_only {
        require_active_run(store, &task.run_id)?;
        ensure!(
            task.active_dispatch_id.is_none(),
            "use the current dispatch to report or retry work"
        );
        ensure!(
            task.status != "completed",
            "completed task cannot be rewritten"
        );
    }
    if let Some(ref st) = req.status {
        let norm = st.trim().to_ascii_lowercase();
        ensure!(
            matches!(
                norm.as_str(),
                "pending" | "ready" | "completed" | "failed" | "blocked"
            ),
            "invalid manual task status: `{st}`"
        );
        ensure!(
            !has_open_gate(store, &task.id)?,
            "resolve open task gates first"
        );
        if matches!(norm.as_str(), "ready" | "completed") {
            ensure!(
                dependencies_passed(store, &task.run_id, &task.depends_on)?,
                "unmet dependencies"
            );
        }
        if norm == "completed" {
            ensure!(
                acceptance(&task.spec)?.is_none(),
                "task requires an independent acceptance gate"
            );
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
    touch_run(store, &task.run_id, &now)?;
    if task.status == "completed" && !metadata_only {
        unlock_downstream_tasks(store, &task.run_id)?;
        refresh_run_completion_status(store, &task.run_id, &now)?;
    }
    tx.commit()?;
    Ok(task)
}

pub fn unlock_downstream_tasks(store: &HubStore, run_id: &str) -> Result<Vec<String>> {
    require_active_run(store, run_id)?;
    let mut unlocked = Vec::new();
    let now = Utc::now().to_rfc3339();
    for task in task_list(store, Some(run_id))? {
        if task.status == "pending"
            && !has_open_gate(store, &task.id)?
            && dependencies_passed(store, run_id, &task.depends_on)?
            && store.conn().execute(
                "UPDATE orch_tasks SET status = 'ready', updated_at = ?1
                 WHERE id = ?2 AND status = 'pending' AND active_dispatch_id IS NULL",
                params![now, task.id],
            )? == 1
        {
            unlocked.push(task.id);
        }
    }
    Ok(unlocked)
}

fn refresh_run_completion_status(store: &HubStore, run_id: &str, now: &str) -> Result<()> {
    let tasks = task_list(store, Some(run_id))?;
    if tasks.is_empty() || !gate_list(store, Some(run_id), true)?.is_empty() {
        return Ok(());
    }
    for task in &tasks {
        if !is_complete(store, task)? {
            return Ok(());
        }
    }
    store.conn().execute(
        "UPDATE orch_runs SET status = 'completed', updated_at = ?1 WHERE id = ?2 AND status = 'active'",
        params![now, run_id],
    )?;
    Ok(())
}

fn touch_run(store: &HubStore, run_id: &str, now: &str) -> Result<()> {
    store.conn().execute(
        "UPDATE orch_runs SET updated_at = ?1 WHERE id = ?2 AND status = 'active'",
        params![now, run_id],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Workers & Completion Authority
// ---------------------------------------------------------------------------

pub fn build_worker_preamble(
    task: &OrchTask,
    dispatch_id: &str,
    worktree_path: Option<&Path>,
) -> String {
    let wt_part = worktree_path
        .map(|p| format!("，目录 `{}`", p.display()))
        .unwrap_or_default();
    format!(
        "请协助处理以下开发任务：{title}（运行 `{run_id}`，任务 `{task_id}`，派发 `{dispatch_id}`{wt_part}）。\n\n\
         任务内容：\n\
         {spec}\n\n\
         本地协作工具说明（用于同步进度与结果）：\n\
         - 记录阶段进展：rexkit hub task update {task_id} --note \"<简短进度>\"\n\
         - 更新工作目录检查点：rexkit hub checkpoint --comment \"<改了什么/下一步>\" --status in-progress\n\
         - 遇到需要确认的问题：rexkit hub ask --run {run_id} --task {task_id} --dispatch {dispatch_id} --question \"<问题>\" --options \"选项1,选项2\"\n\
         - 完成后回报结果：rexkit hub worker done --task {task_id} --dispatch {dispatch_id} --outcome succeeded --body \"<简短总结>\" --files <变更文件>\n",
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
    start_worker(rex, store, req, None)
}

fn check_worker(
    store: &HubStore,
    task: &OrchTask,
    dispatch: &OrchDispatch,
    status: &str,
) -> Result<()> {
    super::desk::ensure_unmanaged(store.conn(), &task.id)?;
    ensure!(
        dispatch.task_id == task.id
            && dispatch.run_id == task.run_id
            && task.active_dispatch_id.as_deref() == Some(&dispatch.id)
            && dispatch.status == status,
        "dispatch `{}` is not the current {status} dispatch for task `{}`",
        dispatch.id,
        task.id
    );
    Ok(())
}

fn check_worker_sender(store: &HubStore, dispatch: &OrchDispatch) -> Result<()> {
    if super::desk::active(store.conn())? {
        let block = current_actor_block().context("worker identity is missing")?;
        ensure!(
            !block.is_empty() && dispatch.block_id.as_ref() == Some(&block),
            "only the assigned worker may report for this dispatch"
        );
    }
    Ok(())
}

fn start_worker(
    rex: &RexClient,
    store: &HubStore,
    req: &WorkerStartRequest,
    retry: Option<&str>,
) -> Result<OrchestrationReceipt> {
    let engine = Engine::from_str(&req.agent)?;
    ensure!(engine.is_ai_agent(), "worker requires an AI agent");
    let mode = req
        .worktree_mode
        .as_deref()
        .map(str::trim)
        .unwrap_or("current");
    let base = match mode {
        "new" | "current" | "" => req.repo.clone().unwrap_or(std::env::current_dir()?),
        explicit => PathBuf::from(explicit),
    };
    ensure!(
        base.is_dir(),
        "worker directory does not exist: {}",
        base.display()
    );
    let tx = if req.dry_run {
        let read = store.conn().unchecked_transaction()?;
        super::desk::guard(&read, true)?;
        read
    } else {
        write_tx(store, true)?
    };
    let task = get_task(store, &req.task_id)?;
    super::desk::ensure_unmanaged(&tx, &task.id)?;
    require_active_run(store, &task.run_id)?;
    ensure!(
        !has_open_gate(store, &task.id)?,
        "task is blocked by an open gate"
    );
    ensure!(
        dependencies_passed(store, &task.run_id, &task.depends_on)?,
        "unmet dependencies"
    );
    let _ = acceptance(&task.spec)?;
    if let Some(id) = retry {
        let old = worker_show(store, id)?;
        ensure!(
            task.active_dispatch_id.as_deref() == Some(id)
                && old.task_id == task.id
                && old.run_id == task.run_id
                && matches!(
                    (task.status.as_str(), old.status.as_str()),
                    ("ready", "stopped") | ("failed", "failed" | "completed" | "released")
                ),
            "stale or ineligible retry for `{id}`"
        );
    } else {
        ensure!(
            task.status == "ready" && task.active_dispatch_id.is_none(),
            "task `{}` is not ready for a new dispatch (status={}, active={:?})",
            task.id,
            task.status,
            task.active_dispatch_id
        );
    }
    let label = req
        .label
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("{}-{}", task.id, engine.as_str()));
    let wt_name = req
        .label
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("{}-{}", task.id, slug_short(&task.title)));
    if req.dry_run {
        let cwd = (mode != "new").then(|| normalize_path_key(&base));
        return Ok(OrchestrationReceipt {
            ok: true,
            id: task.id.clone(),
            status: "dry_run".to_string(),
            summary: format!(
                "would start {} worker `{label}` for `{}`",
                engine.as_str(),
                task.id
            ),
            next_command: None,
            coordinator_wake: None,
            data: Some(json!({
                "dry_run": true, "task_id": task.id, "run_id": task.run_id, "agent": engine.as_str(),
                "label": label, "session_id": req.session, "model": req.model, "repo": base,
                "worktree_mode": mode, "worktree_path": cwd, "branch_from": req.branch_from,
                "worktree_name": (mode == "new").then_some(&wt_name),
            })),
        });
    }
    let session_id = match req.session.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(session) => session.to_string(),
        None => rex
            .whoami()?
            .session_id
            .context("no active rex session, pass --session")?,
    };
    let (cwd, branch) = if mode == "new" {
        let created = wt_create(
            rex,
            &WorktreeCreateRequest {
                repo: Some(base),
                name: wt_name,
                from_ref: req.branch_from.clone(),
                agent: None,
                spawn_in_rex: false,
                session: None,
                prompt: None,
            },
        )?;
        (created.worktree_path, Some(created.branch))
    } else {
        (PathBuf::from(normalize_path_key(&base)), None)
    };
    let dispatch_id = new_short_id("disp");
    let now = Utc::now().to_rfc3339();
    let mut preamble = build_worker_preamble(&task, &dispatch_id, Some(&cwd));
    if super::desk::active(&tx)? {
        preamble.push_str(&format!(
            "回报前请用 `rexkit hub mail check` 和 `rexkit hub mail check --to dispatch:{dispatch_id}` 核对本人派发邮件。通过 hub desk receive 签收、hub desk process 记录处理结果。结束派发后原邮箱将停用。\n"
        ));
    }
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS orch_worker_bindings (
        dispatch_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, block_id TEXT NOT NULL,
        window_id TEXT NOT NULL, pid INTEGER NOT NULL
    )",
    )?;
    tx.execute(
        "INSERT INTO orch_dispatches (id, run_id, task_id, host, agent, model, label, session_id,
         worktree_path, branch, status, preamble, files_modified_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'starting', ?11, '[]', ?12)",
        params![
            dispatch_id,
            task.run_id,
            task.id,
            rex.host_name(),
            engine.as_str(),
            req.model,
            label,
            session_id,
            cwd.to_string_lossy(),
            branch,
            preamble,
            now
        ],
    )?;
    ensure!(tx.execute(
        "UPDATE orch_tasks SET status = 'blocked', active_dispatch_id = ?1, updated_at = ?2, result_json = NULL
         WHERE id = ?3 AND status = ?4 AND active_dispatch_id IS ?5",
        params![dispatch_id, now, task.id, task.status, retry],
    )? == 1, "dispatch ownership changed");
    touch_run(store, &task.run_id, &now)?;
    tx.commit()?;

    let tx = write_tx(store, true)?;
    let current = get_task(store, &task.id)?;
    check_worker(
        store,
        &current,
        &worker_show(store, &dispatch_id)?,
        "starting",
    )?;
    require_active_run(store, &task.run_id)?;
    ensure!(
        current.status == "blocked" && !has_open_gate(store, &task.id)?,
        "dispatch suspended"
    );
    let (window_id, block_id, pid) = spawn_worker_with_model(
        rex,
        engine,
        &label,
        &cwd,
        &preamble,
        req.model.as_deref(),
        &session_id,
    )
    .with_context(|| format!("UNKNOWN: verify Rex before resuming dispatch `{dispatch_id}`"))?;
    tx.execute(
        "INSERT INTO orch_worker_bindings (dispatch_id,session_id,block_id,window_id,pid)
         VALUES (?1,?2,?3,?4,?5)",
        params![dispatch_id, session_id, block_id, window_id, pid],
    )?;
    ensure!(tx.execute(
        "UPDATE orch_dispatches SET status = 'running', block_id = ?1 WHERE id = ?2 AND status = 'starting'",
        params![block_id, dispatch_id],
    )? == 1, "dispatch is no longer starting");
    ensure!(
        tx.execute(
            "UPDATE orch_tasks SET status = 'dispatched', updated_at = ?1
         WHERE id = ?2 AND status = 'blocked' AND active_dispatch_id = ?3",
            params![now, task.id, dispatch_id],
        )? == 1,
        "dispatch ownership changed"
    );
    tx.execute(
        "INSERT INTO orch_messages (run_id, msg_type, from_addr, to_addr, subject, body, task_id, dispatch_id, created_at)
         VALUES (?1, 'dispatch', ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![task.run_id, format!("run:{}", task.run_id), format!("dispatch:{dispatch_id}"),
            format!("Dispatch {}: {}", task.id, task.title), preamble, task.id, dispatch_id, now],
    )?;
    if super::desk::active(&tx)? {
        super::desk::attach_worker(rex, &session_id, &block_id)?;
    }
    tx.commit()?;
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
            "dispatch_id": dispatch_id, "task_id": task.id, "run_id": task.run_id, "label": label,
            "session_id": session_id, "block_id": block_id, "worktree_path": cwd,
            "branch": branch, "dry_run": false,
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
    sid: &str,
) -> Result<(String, String, u32)> {
    let extra_args = match (engine, model) {
        (Engine::Claude | Engine::Codex | Engine::Agy, Some(m)) if !m.trim().is_empty() => {
            vec!["--model".to_string(), m.trim().to_string()]
        }
        _ => Vec::new(),
    };
    let cmd = build_spawn_command(engine, label, cwd, Some(prompt), Config::load()?.hub.skip_permission_prompts, &extra_args);
    super::trust::before_launch(engine, cwd);
    let mut args = vec![
        "window".to_string(),
        "new".to_string(),
        "-s".to_string(),
        sid.to_string(),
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
    let val: Value = serde_json::from_slice(&out.stdout).context("invalid Rex window receipt")?;
    let window_id = val
        .get("window_id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .context("missing Rex window ID")?;
    let bid = val
        .get("block_ids")
        .and_then(Value::as_array)
        .and_then(|ids| ids.first())
        .and_then(Value::as_str)
        .or_else(|| val.get("block_id").and_then(Value::as_str))
        .filter(|id| !id.trim().is_empty())
        .context("missing Rex block ID")?;
    ensure!(
        rex.find_window_for_block(sid, bid)?.as_deref() == Some(window_id),
        "worker block does not belong to the new window"
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    let pid = loop {
        if let Ok(process) = rex.terminal_process(sid, bid)
            && let Some((agent, pid)) = super::scope::process_identity(&process)
            && agent == engine
            && pid > 0
        {
            break pid;
        }
        ensure!(
            Instant::now() < deadline,
            "unable to confirm worker process identity"
        );
        thread::sleep(Duration::from_millis(100));
    };
    let _ = Command::new(rex.rex_bin())
        .args(["block", "rename", "-s", sid, bid, label])
        .stdin(Stdio::null())
        .output();
    Ok((window_id.to_string(), bid.to_string(), pid))
}

pub fn worker_done(
    rex: &RexClient,
    cfg: &Config,
    store: &HubStore,
    req: &WorkerDoneRequest,
) -> Result<OrchestrationReceipt> {
    let tx = write_tx(store, false)?;
    let task = get_task(store, &req.task_id)?;
    let dispatch = worker_show(store, &req.dispatch_id)?;
    check_worker_sender(store, &dispatch)?;
    if let Err(err) = check_worker(store, &task, &dispatch, "running") {
        if task.id == dispatch.task_id && task.run_id == dispatch.run_id {
            tx.execute(
                "INSERT INTO events(timestamp,event_type,payload_json) VALUES (?1, 'stale_worker_done', ?2)",
                params![Utc::now().to_rfc3339(), serde_json::to_string(req)?],
            )?;
            tx.commit()?;
        }
        return Err(err);
    }
    require_active_run(store, &task.run_id)?;
    ensure!(
        task.status == "dispatched" && !has_open_gate(store, &task.id)?,
        "worker cannot complete a blocked task"
    );
    ensure!(
        dependencies_passed(store, &task.run_id, &task.depends_on)?,
        "unmet dependencies"
    );

    let outcome_norm = req.outcome.trim().to_ascii_lowercase();
    let disp_status = match outcome_norm.as_str() {
        "succeeded" | "success" | "completed" | "ok" => "completed",
        "failed" | "fail" | "error" => "failed",
        other => {
            return Err(anyhow!(
                "invalid outcome `{other}`, expected `succeeded` or `failed`"
            ));
        }
    };
    let desk_active = super::desk::active(&tx)?;
    if desk_active {
        let address = format!("dispatch:{}", dispatch.id);
        let pending: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM orch_messages WHERE acked_at IS NULL AND to_addr IN (?1,?2))",
            params![address, dispatch.block_id],
            |r| r.get(0),
        )?;
        ensure!(
            !pending,
            "本人还有未处理邮件，先用 hub mail check 和 hub mail check --to {address} 核对，通过 hub desk receive 和 process 处理后再回报"
        );
    }
    let tail = desk_active
        .then(|| report_tail(rex, &dispatch))
        .and_then(Result::ok);
    if let Some((source, snapshot, count)) = &tail {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS orch_worker_tails (
                dispatch_id TEXT PRIMARY KEY, source TEXT NOT NULL,
                snapshot TEXT NOT NULL, message_count INTEGER NOT NULL
            )",
        )?;
        tx.execute(
            "INSERT INTO orch_worker_tails (dispatch_id, source, snapshot, message_count)
             VALUES (?1, ?2, ?3, ?4)",
            params![dispatch.id, source, serde_json::to_string(snapshot)?, count],
        )?;
    }
    let now = Utc::now().to_rfc3339();
    let mut task_status = disp_status;
    let mut acceptance_gate_id = None;
    if disp_status == "completed"
        && let Some(rule) = acceptance(&task.spec)?
    {
        ensure!(
            !req.body.trim().is_empty(),
            "acceptance requires a worker report"
        );
        let gate_id = new_short_id("accept");
        let question = format!(
            "请核对任务「{}」的交付证据。验收条件为 {}",
            task.title,
            serde_json::to_string(&rule)?
        );
        tx.execute(
            "INSERT INTO orch_gates (id,run_id,task_id,dispatch_id,question,options_json,status,created_at)
             VALUES (?1,?2,?3,?4,?5,'[]','open',?6)",
            params![gate_id, task.run_id, task.id, dispatch.id, question, now],
        )?;
        acceptance_gate_id = Some(gate_id);
        task_status = "blocked";
    }
    let files_json = serde_json::to_string(&req.files_modified)?;
    let result_val = json!({
        "dispatch_id": dispatch.id,
        "outcome": outcome_norm,
        "body": req.body,
        "files_modified": req.files_modified,
        "finished_at": now,
        "acceptance_gate_id": acceptance_gate_id,
    });
    let result_json = serde_json::to_string(&result_val)?;

    ensure!(
        tx.execute(
            "UPDATE orch_dispatches
         SET status = ?1, outcome = ?2, result_body = ?3, files_modified_json = ?4, finished_at = ?5
         WHERE id = ?6 AND task_id = ?7 AND status = 'running'",
            params![
                disp_status,
                outcome_norm,
                req.body,
                files_json,
                now,
                dispatch.id,
                task.id
            ],
        )? == 1,
        "dispatch is no longer running"
    );
    ensure!(
        tx.execute(
            "UPDATE orch_tasks SET status = ?1, result_json = ?2, updated_at = ?3
         WHERE id = ?4 AND active_dispatch_id = ?5 AND status = 'dispatched'",
            params![task_status, result_json, now, task.id, dispatch.id],
        )? == 1,
        "dispatch ownership changed"
    );

    // Deliver worker_done mail to coordinator run inbox
    store.conn().execute(
        "INSERT INTO orch_messages (run_id, msg_type, from_addr, to_addr, subject, body, task_id, dispatch_id, created_at)
         VALUES (?1, 'worker_done', ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            task.run_id,
            format!("dispatch:{}", dispatch.id),
            format!("run:{}", task.run_id),
            format!("Worker {} {} (task {}): {}", dispatch.id, outcome_norm, task_status, task.title),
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
    touch_run(store, &task.run_id, &now)?;
    refresh_run_completion_status(store, &task.run_id, &now)?;
    tx.commit()?;

    let coordinator_wake = if req.wake {
        let wake_msg = format!(
            "[rexkit worker_done] task={} status={task_status} outcome={}: {} — 运行 rexkit hub mail check --run {}",
            task.id,
            outcome_norm,
            truncate_chars(req.body.trim(), 140),
            task.run_id
        );
        wake_run_coordinator(rex, cfg, store, &task.run_id, &wake_msg)
    } else {
        None
    };

    let next_command = if desk_active {
        Some(format!("rexkit hub mail check --run {}", task.run_id))
    } else if acceptance_gate_id.is_some() {
        Some(format!("rexkit hub gate ls --run {}", task.run_id))
    } else if task_status == "failed" {
        Some(format!("rexkit hub worker show {}", dispatch.id))
    } else if let Some(next_task) = unlocked.first() {
        Some(format!(
            "rexkit hub worker start --task {next_task} --agent claude --worktree new"
        ))
    } else {
        Some(format!("rexkit hub worker release {}", dispatch.id))
    };

    Ok(OrchestrationReceipt {
        ok: disp_status != "failed",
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
            "acceptance_gate_id": acceptance_gate_id,
            "files_modified": req.files_modified,
            "report_tail_recorded": desk_active.then_some(tail.is_some()),
            "coordinator_wake": coordinator_wake,
        })),
    })
}

pub fn worker_show(store: &HubStore, dispatch_id: &str) -> Result<OrchDispatch> {
    store
        .conn()
        .query_row(
            "SELECT id, run_id, task_id, host, agent, model, label, session_id, block_id,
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
    if let Ok((sid, bid)) = owned_worker(rex, store, &disp)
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

fn owned_worker<'a>(
    rex: &RexClient,
    store: &HubStore,
    dispatch: &'a OrchDispatch,
) -> Result<(&'a str, &'a str)> {
    let sid = dispatch
        .session_id
        .as_deref()
        .context("unverified worker session")?;
    let bid = dispatch
        .block_id
        .as_deref()
        .context("unverified worker block")?;
    let (window, pid): (String, u32) = store
        .conn()
        .query_row(
            "SELECT window_id, pid FROM orch_worker_bindings
         WHERE dispatch_id = ?1 AND session_id = ?2 AND block_id = ?3",
            params![dispatch.id, sid, bid],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .context("worker ownership is unverified")?;
    ensure!(
        rex.find_window_for_block(sid, bid)?.as_deref() == Some(&window),
        "worker window changed or is missing"
    );
    let process = rex.terminal_process(sid, bid)?;
    ensure!(
        super::scope::process_identity(&process) == Some((Engine::from_str(&dispatch.agent)?, pid)),
        "worker process identity changed"
    );
    Ok((sid, bid))
}

fn worker_source(
    rex: &RexClient,
    policy: &Scope,
    sid: &str,
    bid: &str,
) -> Result<ConversationSummary> {
    ensure!(policy.is_restricted(), "缺少已核实的纳管范围");
    policy.verify(rex, sid, bid)?;
    let block = rex
        .list_layout_blocks()?
        .into_iter()
        .find(|b| b.session_id == sid && b.block_id == bid)
        .context("找不到派发窗格")?;
    Ok(probe_single_conversation(
        rex,
        &block,
        false,
        &crate::config::ApprovalConfig::default(),
    ))
}

fn report_tail(
    rex: &RexClient,
    dispatch: &OrchDispatch,
) -> Result<(String, SourceSnapshot, usize)> {
    let policy = Scope::load()?;
    let conv = worker_source(
        rex,
        &policy,
        dispatch.session_id.as_deref().context("缺少派发会话")?,
        dispatch.block_id.as_deref().context("缺少派发窗格")?,
    )?;
    let (snapshot, inputs) =
        scan_interventions(&conv, &policy, &EngineLogRoots::default(), None, true)?;
    Ok((policy.source_key("default", &conv), snapshot, inputs.len()))
}

fn verify_release(
    rex: &RexClient,
    db: &Connection,
    dispatch: &OrchDispatch,
    sid: &str,
    bid: &str,
    policy: &Scope,
) -> Result<(PathBuf, std::fs::Metadata)> {
    ensure!(
        super::desk::active(db)? && policy.is_restricted(),
        "缺少已核实的纳管范围或签收记录"
    );
    let run = format!("run:{}", dispatch.run_id);
    ensure!(
        owns_address(db, &current_actor_block()?, &run)?,
        "须由本次运行的现任协调者回收"
    );
    let occupied: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM desk_roles WHERE block_id=?1
             UNION ALL SELECT 1 FROM desk_transfer WHERE target=?1
             UNION ALL SELECT 1 FROM desk_config WHERE installer=?1
             UNION ALL SELECT 1 FROM orch_dispatches WHERE block_id=?1 AND id<>?2 AND status='running')",
        params![bid, dispatch.id],
        |r| r.get(0),
    )?;
    ensure!(!occupied, "该窗格仍承担其他职责");
    let finished = dispatch.finished_at.as_deref().context("尚无最终回报")?;
    let address = format!("dispatch:{}", dispatch.id);
    let report: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM orch_messages m JOIN desk_mail a ON a.id=m.id
          WHERE m.dispatch_id=?1 AND m.task_id=?2 AND m.run_id=?3 AND m.msg_type='worker_done'
            AND m.from_addr=?4 AND m.to_addr=?5 AND m.created_at=?6 AND m.body=?7 AND trim(m.body)<>''
            AND m.acked_at IS NOT NULL AND a.received IS NOT NULL AND a.processed IS NOT NULL)",
        params![
            dispatch.id, dispatch.task_id, dispatch.run_id, address, run, finished, dispatch.result_body
        ],
        |r| r.get(0),
    )?;
    ensure!(report, "最终回报未签收或未处理");
    let pending: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM orch_messages WHERE acked_at IS NULL
            AND (dispatch_id=?1 OR to_addr IN (?2, ?3) OR from_addr IN (?2, ?3)))",
        params![dispatch.id, address, bid],
        |r| r.get(0),
    )?;
    ensure!(!pending, "派发仍有未处理的邮件");
    let conv = worker_source(rex, policy, sid, bid)?;
    ensure!(
        conv.state == ConversationState::Idle
            && conv.git.as_ref().is_none_or(|git| git.dirty_count == 0),
        "工作进程状态或工作区尚待核实"
    );
    let roots = EngineLogRoots::default();
    let path = policy
        .session_path(&conv, &roots)
        .context("缺少已核实的工作会话文件")?;
    let before = std::fs::metadata(&path)?;
    ensure!(before.len() > 0, "工作会话记录为空");
    let (at_report, count): (String, usize) = db
        .query_row(
            "SELECT snapshot, message_count FROM orch_worker_tails WHERE dispatch_id=?1 AND source=?2",
            params![dispatch.id, policy.source_key("default", &conv)],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .context("缺少本次最终回报对应的会话尾部记录")?;
    let at_report: SourceSnapshot = serde_json::from_str(&at_report)?;
    let (snapshot, messages) = scan_interventions(&conv, policy, &roots, Some(&at_report), true)?;
    ensure!(messages.len() == count, "最终回报后会话尾部出现新插话");
    let mut matching_key = None;
    for consumer in ["patrol", "default"] {
        let key = policy.source_key(consumer, &conv);
        let saved = db
            .query_row(
                "SELECT snapshot FROM intervention_sources WHERE source=?1",
                [&key],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        if let Some(raw) = saved
            && serde_json::from_str::<SourceSnapshot>(&raw)? == snapshot
        {
            matching_key = Some(key);
            break;
        }
    }
    let key = matching_key
        .context("插话读取进度与会话尾部不一致，请先核对 hub interventions --advance 的结果")?;
    let end = chrono::DateTime::parse_from_rfc3339(finished)?;
    for message in messages {
        let acknowledged: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM seen_interventions WHERE consumer=?1 AND intervention_id=?2)",
            params![key, message.id],
            |r| r.get(0),
        )?;
        ensure!(
            acknowledged && chrono::DateTime::parse_from_rfc3339(&message.timestamp)? <= end,
            "最终回报后出现新插话或有未核实的消息"
        );
    }
    Ok((path, before))
}

fn check_tail_unchanged(path: &Path, before: &std::fs::Metadata) -> Result<()> {
    let after = std::fs::symlink_metadata(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            before.dev() == after.dev() && before.ino() == after.ino(),
            "核验时会话文件已轮换"
        );
    }
    ensure!(
        after.is_file() && before.len() == after.len() && before.modified()? == after.modified()?,
        "核验时会话尾部发生变化，保留原窗格"
    );
    Ok(())
}

pub fn worker_release(
    rex: &RexClient,
    store: &HubStore,
    dispatch_id: &str,
) -> Result<OrchestrationReceipt> {
    close_worker(rex, store, dispatch_id, false)
}

pub fn worker_stop(
    rex: &RexClient,
    store: &HubStore,
    dispatch_id: &str,
) -> Result<OrchestrationReceipt> {
    close_worker(rex, store, dispatch_id, true)
}

fn close_worker(
    rex: &RexClient,
    store: &HubStore,
    dispatch_id: &str,
    stop: bool,
) -> Result<OrchestrationReceipt> {
    let tx = write_tx(store, true)?;
    let disp = worker_show(store, dispatch_id)?;
    let task = get_task(store, &disp.task_id)?;
    check_worker(store, &task, &disp, &disp.status)?;
    ensure!(
        !has_open_gate(store, &task.id)?,
        "resolve open gates before closing the worker"
    );
    let status = if stop {
        require_active_run(store, &task.run_id)?;
        ensure!(
            disp.status == "running" && task.status == "dispatched",
            "worker is not running"
        );
        "stopped"
    } else {
        ensure!(
            matches!(disp.status.as_str(), "completed" | "failed")
                && matches!(task.status.as_str(), "completed" | "failed"),
            "worker result is not final"
        );
        "released"
    };
    let (sid, bid) = owned_worker(rex, store, &disp)?;
    let policy = Scope::load()?;
    let managed = super::desk::active(&tx)? || policy.is_restricted();
    ensure!(
        !(managed && stop),
        "保留正在运行的工作，等待本人最终回报后再核验回收"
    );
    let checked_tail = if managed {
        Some(verify_release(rex, &tx, &disp, sid, bid, &policy).map_err(|err| {
            anyhow!("保留原窗格。{err}。请由调度台核验尾部消息和未确认操作，人工关闭后再用 hub desk detach")
        })?)
    } else {
        None
    };
    let screen = rex.terminal_format(sid, bid, true, true, false)?;
    ensure!(
        detect_prompt_draft(&screen).is_none()
            && !is_screen_confirming(&screen)
            && (!managed || (!is_screen_busy(&screen) && !is_screen_queued(&screen))),
        "worker has a draft, queued input, active work or an approval in progress"
    );
    let archive = if screen.trim().is_empty() {
        disp.result_body.as_deref().unwrap_or_default()
    } else {
        &screen
    };
    let now = Utc::now().to_rfc3339();
    ensure!(tx.execute(
        "UPDATE orch_dispatches SET status = ?1, archive_output = ?2, finished_at = COALESCE(finished_at, ?3)
         WHERE id = ?4 AND status = ?5",
        params![status, archive, now, disp.id, disp.status],
    )? == 1, "dispatch state changed");
    if stop {
        ensure!(
            tx.execute(
                "UPDATE orch_tasks SET status = 'ready', updated_at = ?1
             WHERE id = ?2 AND status = 'dispatched' AND active_dispatch_id = ?3",
                params![now, task.id, disp.id],
            )? == 1,
            "dispatch ownership changed"
        );
    }
    touch_run(store, &disp.run_id, &now)?;
    owned_worker(rex, store, &disp)?;
    if let Some((path, before)) = checked_tail {
        check_tail_unchanged(&path, &before)?;
    }
    let result = rex.close_block(sid, bid)?;
    ensure!(
        result.get("ok") != Some(&Value::Bool(false))
            && result.get("error").is_none_or(Value::is_null)
            && rex.find_window_for_block(sid, bid)?.is_none(),
        "Rex did not confirm worker closure"
    );
    tx.commit()?;
    if managed {
        super::desk::detach_worker(rex, sid, bid)
            .context("已确认关闭并归档，未能安全解绑。请由调度台核验后用 hub desk detach")?;
    }
    Ok(OrchestrationReceipt {
        ok: true,
        id: disp.id.clone(),
        status: status.to_string(),
        summary: format!(
            "{status} dispatch `{}`, archived {} bytes",
            disp.id,
            archive.len()
        ),
        next_command: Some(format!(
            "rexkit hub worker {} {}",
            if stop { "retry" } else { "read" },
            disp.id
        )),
        coordinator_wake: None,
        data: Some(
            json!({"dispatch_id": disp.id, "task_id": disp.task_id, "archived_bytes": archive.len()}),
        ),
    })
}

pub fn worker_retry(
    rex: &RexClient,
    store: &HubStore,
    dispatch_id: &str,
    agent_override: Option<String>,
) -> Result<OrchestrationReceipt> {
    let old = worker_show(store, dispatch_id)?;
    if super::desk::active(store.conn())? || Scope::load()?.is_restricted() {
        ensure!(
            old.status == "released",
            "请先核对并回收原派发，保留尚在运行的工作"
        );
    }
    let agent = agent_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(old.agent);
    ensure!(
        Engine::from_str(&agent)?.is_ai_agent(),
        "invalid worker engine"
    );
    let cwd = old
        .worktree_path
        .context("retry requires a known worker directory")?;
    ensure!(
        Path::new(&cwd).is_dir(),
        "worker directory is missing: {cwd}"
    );
    ensure!(
        old.block_id.is_some() && old.session_id.is_some(),
        "cannot retry an unverified legacy dispatch"
    );
    if old.status == "running" {
        worker_stop(rex, store, dispatch_id)?;
    }
    start_worker(
        rex,
        store,
        &WorkerStartRequest {
            task_id: old.task_id,
            agent,
            worktree_mode: Some(cwd),
            repo: None,
            branch_from: None,
            model: old.model,
            label: Some(old.label),
            session: old.session_id,
            host: Some(old.host),
            dry_run: false,
        },
        Some(dispatch_id),
    )
}

// ---------------------------------------------------------------------------
// Mailbox (Broadcast & Targeted)
// ---------------------------------------------------------------------------

fn desk_recipient(rex: &RexClient, db: &Connection, target: &str) -> Result<Option<String>> {
    if let Some(id) = target.strip_prefix("dispatch:") {
        return Ok(active_worker(db, Some(id), None)?.map(|_| target.to_string()));
    }
    if let Some(id) = target.strip_prefix("run:") {
        let original = db
            .query_row(
                "SELECT coordinator_block_id FROM orch_runs WHERE id=?1",
                [id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        let Some(bid) = original else { return Ok(None) };
        return Ok(super::desk::route(db, &bid)?.map(|_| target.to_string()));
    }
    if let Some(current) = super::desk::route(db, target)? {
        return Ok(Some(current));
    }
    let block_id = if target.starts_with("block:") {
        target.to_string()
    } else {
        if let Some(current) = super::desk::route(db, &format!("block:{target}"))? {
            return Ok(Some(current));
        }
        let Some(block) = resolve_target_block(rex, target, None)? else {
            return Ok(None);
        };
        if block.block_label != target
            && block.window_label != target
            && block.block_id.strip_prefix("block:") != Some(target)
        {
            return Ok(None);
        }
        block.block_id
    };
    if let Some(current) = super::desk::route(db, &block_id)? {
        return Ok(Some(current));
    }
    let candidate: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM desk_transfer WHERE target=?1)",
        [&block_id],
        |r| r.get(0),
    )?;
    if candidate {
        return Ok(None);
    }
    active_worker(db, None, Some(&block_id))
}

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

    let targets = resolve_mail_recipients(rex, to)?;
    let tx = write_tx(store, false)?;
    let managed = super::desk::active(&tx)?;
    if let Some(dispatch) = req.dispatch_id.as_deref() {
        ensure!(
            active_worker(&tx, Some(dispatch), None)?.is_some(),
            "未知或已结束的派发，不能追加邮件"
        );
    }
    let mut recipients = Vec::new();
    for target in targets {
        if let Some(id) = target.strip_prefix("dispatch:") {
            ensure!(
                req.dispatch_id.as_deref().is_none_or(|d| d == id)
                    && active_worker(&tx, Some(id), None)?.is_some(),
                "派发不匹配、未知或已结束，不能追加邮件"
            );
        }
        let current = if managed {
            let Some(current) = desk_recipient(rex, &tx, &target)? else {
                ensure!(
                    to.starts_with('@'),
                    "未找到可接收该邮件的当前角色或有效派发"
                );
                continue;
            };
            current
        } else {
            target
        };
        if !recipients.contains(&current) {
            recipients.push(current);
        }
    }
    ensure!(!recipients.is_empty(), "没有可接收邮件的在岗目标");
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
    }
    tx.commit()?;

    if req.wake {
        for (recip, mid) in recipients.iter().zip(&delivered_ids) {
            let Ok(lease) = wake_guard(store) else {
                continue;
            };
            let Some((wake_session, target_block)) = resolve_wake_block(rex, store, recip) else {
                continue;
            };
            let wake_text = format!(
                "[rexkit mail #{mid}] {} — 运行 `rexkit hub mail check --to {}` 查看完整消息。",
                truncate_chars(req.subject.trim(), 120),
                recip
            );
            if let Ok(dr) = send_leased(
                rex,
                cfg,
                &SendRequest {
                    target: target_block.clone(),
                    message: wake_text,
                    session: wake_session,
                    host: rex.server().map(ToString::to_string),
                    wait_approval_secs: 0,
                    wait_typing_secs: 2,
                    force: false,
                    timeout_secs: Some(10),
                },
                lease,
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
    let blocks = discover_blocks(rex, None, &crate::config::ApprovalConfig::default())?;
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
    } else if matches!(lower.as_str(), "@claude" | "@codex" | "@agy" | "@opencode" | "@grok") {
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
    let db = store.conn();
    let mut target = wake_recipient(rex, store, recip)?;
    if super::desk::active(db).ok()? {
        let current = desk_recipient(rex, db, &target.1).ok()??;
        let unavailable = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM desk_transfer t JOIN desk_roles r USING(name)
              WHERE r.block_id=?1 OR t.target=?1)",
                [&current],
                |r| r.get::<_, bool>(0),
            )
            .ok()?;
        if unavailable {
            return None;
        }
        let block = resolve_target_block(rex, &current, None).ok()??;
        if block.block_id != current {
            return None;
        }
        target = (Some(block.session_id), current);
    }
    Some(target)
}

fn wake_recipient(
    rex: &RexClient,
    store: &HubStore,
    recip: &str,
) -> Option<(Option<String>, String)> {
    let r = recip.trim();
    if r.is_empty() {
        return None;
    }
    if let Some(current) = super::desk::route(store.conn(), r).ok()? {
        return Some((None, current));
    }
    if r.starts_with("block:") {
        return Some((None, r.to_string()));
    }
    if let Some(disp_id) = r.strip_prefix("dispatch:") {
        let disp = worker_show(store, disp_id).ok()?;
        let task = get_task(store, &disp.task_id).ok()?;
        check_worker(store, &task, &disp, "running").ok()?;
        owned_worker(rex, store, &disp).ok()?;
        return Some((disp.session_id, disp.block_id?));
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
            if let Some(current) = super::desk::route(store.conn(), &bid).ok()?
                && current != bid
            {
                return Some((None, current));
            }
            return Some((sid, bid));
        }
        return None;
    }
    if let Ok(Some(blk)) = resolve_target_block(rex, r, None) {
        return Some((Some(blk.session_id), blk.block_id));
    }
    None
}

fn wake_guard(store: &HubStore) -> Result<Option<Transaction<'_>>> {
    if super::desk::active(store.conn())? {
        Ok(Some(Transaction::new_unchecked(
            store.conn(),
            TransactionBehavior::Immediate,
        )?))
    } else {
        Ok(None)
    }
}

fn wake_run_coordinator(
    rex: &RexClient,
    cfg: &Config,
    store: &HubStore,
    run_id: &str,
    wake_message: &str,
) -> Option<DeliveryResult> {
    let lease = wake_guard(store).ok()?;
    let (session_id, block_id) = resolve_wake_block(rex, store, &format!("run:{run_id}"))?;
    match send_leased(
        rex,
        cfg,
        &SendRequest {
            target: block_id.clone(),
            message: wake_message.to_string(),
            session: session_id.clone(),
            host: rex.server().map(ToString::to_string),
            wait_approval_secs: 0,
            wait_typing_secs: 2,
            force: false,
            timeout_secs: Some(12),
        },
        lease,
    ) {
        Ok(res) => Some(res),
        Err(err) => Some(DeliveryResult {
            status: DeliveryStatus::Timeout,
            target: block_id,
            host: rex.host_name().to_string(),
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
    let started = Instant::now();
    loop {
        let tx = if req.peek {
            store.conn().unchecked_transaction()?
        } else {
            write_tx(store, false)?
        };
        let peek = req.peek || super::desk::active(&tx)?;
        let mut to = req.to_addr.clone();
        if let Some(addr) = to.as_deref()
            && let Some(current) = super::desk::route(&tx, addr)?
        {
            to = Some(current);
        }
        if super::desk::active(&tx)? {
            let actor = current_actor_block()?;
            if to.is_none() && req.run_id.is_none() {
                to = Some(actor.clone());
            }
            super::desk::guard(&tx, false)?;
            let address = to
                .clone()
                .or_else(|| req.run_id.as_ref().map(|id| format!("run:{id}")))
                .context("缺少收件地址")?;
            ensure!(
                owns_address(&tx, &actor, &address)?,
                "只能查看本人当前负责的邮箱"
            );
        }
        let mut messages = query_mailbox(store, req.run_id.as_deref(), to.as_deref(), req.all)?;
        if !messages.is_empty() || started.elapsed() >= Duration::from_secs(req.wait_secs) {
            if !peek {
                let now = Utc::now().to_rfc3339();
                for m in &mut messages {
                    if m.acked_at.is_none() {
                        ensure!(tx.execute(
                            "UPDATE orch_messages SET acked_at = ?1 WHERE id = ?2 AND to_addr = ?3 AND acked_at IS NULL",
                            params![now, m.id, m.to_addr],
                        )? == 1, "mail recipient changed");
                        m.acked_at = Some(now.clone());
                    }
                }
            }
            tx.commit()?;
            return Ok(MailCheckResponse {
                count: messages.len(),
                peek,
                messages,
            });
        }
        drop(tx);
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
                 FROM orch_messages WHERE (run_id = ?1 OR (run_id IS NULL AND to_addr = 'run:' || ?1))
                 AND to_addr = ?2{ack_clause} ORDER BY id ASC"
            );
            let mut stmt = store.conn().prepare(&sql)?;
            for r in stmt.query_map(params![rid, to], parse_message_row)? {
                out.push(r?);
            }
        }
        (Some(rid), None) => {
            let sql = format!(
                "SELECT id, run_id, msg_type, from_addr, to_addr, subject, body, task_id, dispatch_id, created_at, acked_at
                 FROM orch_messages WHERE to_addr = ?1{ack_clause} ORDER BY id ASC"
            );
            let mut stmt = store.conn().prepare(&sql)?;
            for r in stmt.query_map(params![format!("run:{rid}")], parse_message_row)? {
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
    let tx = write_tx(store, true)?;
    let gate = insert_gate(store, req, false)?;
    tx.commit()?;
    Ok(gate)
}

fn insert_gate(store: &HubStore, req: &GateCreateRequest, worker: bool) -> Result<OrchGate> {
    ensure!(
        !req.question.trim().is_empty(),
        "gate question cannot be empty"
    );
    let mut run_id = req.run_id.clone();
    let mut task_id = req.task_id.clone();
    let mut dispatch_id = req.dispatch_id.clone();
    if let Some(ref id) = dispatch_id {
        let dispatch = worker_show(store, id)?;
        ensure!(
            task_id.as_ref().is_none_or(|t| t == &dispatch.task_id),
            "dispatch belongs to another task"
        );
        task_id = Some(dispatch.task_id);
    }
    let now = Utc::now().to_rfc3339();
    if let Some(ref id) = task_id {
        let task = get_task(store, id)?;
        super::desk::ensure_unmanaged(store.conn(), id)?;
        ensure!(
            run_id.as_ref().is_none_or(|r| r == &task.run_id),
            "task belongs to another run"
        );
        ensure!(
            matches!(
                task.status.as_str(),
                "ready" | "pending" | "dispatched" | "blocked"
            ),
            "cannot add a gate to a finished task"
        );
        run_id = Some(task.run_id.clone());
        if !worker
            && dispatch_id.is_none()
            && matches!(task.status.as_str(), "dispatched" | "blocked")
        {
            dispatch_id = task.active_dispatch_id.clone();
        }
        if let Some(ref did) = dispatch_id {
            let dispatch = worker_show(store, did)?;
            check_worker(store, &task, &dispatch, "running")?;
            ensure!(
                matches!(task.status.as_str(), "dispatched" | "blocked"),
                "task has no active worker"
            );
            if worker {
                check_worker_sender(store, &dispatch)?;
            }
        } else {
            ensure!(
                task.active_dispatch_id.is_none(),
                "current dispatch ID is required"
            );
            if worker {
                super::desk::guard(store.conn(), true)?;
            }
        }
        if matches!(task.status.as_str(), "ready" | "dispatched") {
            ensure!(
                store.conn().execute(
                    "UPDATE orch_tasks SET status = 'blocked', updated_at = ?1
                 WHERE id = ?2 AND status = ?3 AND active_dispatch_id IS ?4",
                    params![now, id, task.status, dispatch_id],
                )? == 1,
                "dispatch ownership changed"
            );
        }
    } else if worker && run_id.is_some() {
        super::desk::guard(store.conn(), true)?;
    }
    if let Some(ref rid) = run_id {
        require_active_run(store, rid)?;
        touch_run(store, rid, &now)?;
    }
    let id = new_short_id("gate");
    store.conn().execute(
        "INSERT INTO orch_gates (id, run_id, task_id, dispatch_id, question, options_json, status, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'open', ?7)",
        params![id, run_id, task_id, dispatch_id, req.question.trim(), serde_json::to_string(&req.options)?, now],
    )?;
    get_gate(store, &id)
}

pub fn ask(
    rex: &RexClient,
    cfg: &Config,
    store: &HubStore,
    req: &AskRequest,
) -> Result<AskResponse> {
    let tx = write_tx(store, false)?;
    let gate = insert_gate(
        store,
        &GateCreateRequest {
            run_id: req.run_id.clone(),
            task_id: req.task_id.clone(),
            dispatch_id: req.dispatch_id.clone(),
            question: req.question.clone(),
            options: req.options.clone(),
        },
        true,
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
            gate.task_id,
            gate.dispatch_id,
            now,
        ],
    )?;

    tx.commit()?;

    let coordinator_wake = if req.wake
        && let Some(ref rid) = gate.run_id
    {
        let task_part = req
            .task_id
            .as_deref()
            .map(|t| format!(" task={t}"))
            .unwrap_or_default();
        let wake_msg = format!(
            "[rexkit ask] gate={}{task_part}: {} — 运行 rexkit hub gate resolve {} --resolution \"<答案>\"",
            gate.id,
            truncate_chars(req.question.trim(), 120),
            gate.id
        );
        wake_run_coordinator(rex, cfg, store, rid, &wake_msg)
    } else {
        None
    };

    let started = Instant::now();
    let mut current = gate;
    while current.status == "open" && started.elapsed() < Duration::from_secs(req.wait_secs) {
        thread::sleep(Duration::from_millis(400));
        current = get_gate(store, &current.id)?;
    }

    let resolved = current.status == "resolved";
    let resolution = current.resolution.clone();
    let next_command = if let Some(id) = &current.dispatch_id {
        format!("rexkit hub mail check --to dispatch:{id}")
    } else {
        format!(
            "rexkit hub gate resolve {} --resolution \"<answer>\"",
            current.id
        )
    };
    Ok(AskResponse {
        gate: current,
        resolved,
        resolution,
        next_command,
        coordinator_wake,
    })
}

fn acceptance_decision(
    task: &OrchTask,
    dispatch: &OrchDispatch,
    req: &GateResolveRequest,
) -> Result<&'static str> {
    let rule = acceptance(&task.spec)?.context("no acceptance rules for this task")?;
    let reviewer = req
        .resolved_by
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("acceptance requires a named reviewer")?;
    ensure!(
        reviewer != dispatch.id
            && reviewer != format!("dispatch:{}", dispatch.id)
            && reviewer != dispatch.label
            && Some(reviewer) != dispatch.block_id.as_deref(),
        "the worker cannot review its own delivery"
    );
    let answer: Value =
        serde_json::from_str(&req.resolution).context("acceptance requires a JSON decision")?;
    let present = |v: &Value| v.as_str().is_some_and(|v| !v.trim().is_empty());
    match answer.get("decision").and_then(Value::as_str) {
        Some("reject") => {
            ensure!(present(&answer["reason"]), "rejection requires a reason");
            Ok("failed")
        }
        Some("accept") => {
            ensure!(
                answer["version"].as_str() == Some(&rule.version),
                "wrong candidate version"
            );
            for check in &rule.checks {
                ensure!(
                    present(&answer["evidence"][check]),
                    "missing acceptance evidence: {check}"
                );
            }
            ensure!(
                !rule.authorization_required || present(&answer["authorization"]),
                "missing authorization reference"
            );
            Ok("completed")
        }
        _ => Err(anyhow!("expected decision accept or reject")),
    }
}

/// Resolve an open decision gate. Enforces first-resolution lock:
/// - Same resolution again -> `already_resolved` (`conflict = false`)
/// - Different resolution -> `answer_conflict` (`conflict = true`, preserves original decision)
pub fn gate_resolve(store: &HubStore, req: &GateResolveRequest) -> Result<GateResolveResponse> {
    let resolution = req.resolution.trim();
    if resolution.is_empty() {
        return Err(anyhow!("gate resolution cannot be empty"));
    }
    let tx = write_tx(store, true)?;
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

    ensure!(existing.status == "open", "gate is no longer open");
    if let Some(ref rid) = existing.run_id {
        require_active_run(store, rid)?;
    }
    let accepting = existing.id.starts_with("accept_");
    let mut final_status = None;
    if let Some(ref tid) = existing.task_id {
        let task = get_task(store, tid)?;
        super::desk::ensure_unmanaged(&tx, tid)?;
        ensure!(
            Some(&task.run_id) == existing.run_id.as_ref()
                && matches!(task.status.as_str(), "pending" | "blocked")
                && existing.dispatch_id == task.active_dispatch_id,
            "gate does not belong to current task state"
        );
        if let Some(ref did) = existing.dispatch_id {
            let dispatch = worker_show(store, did)?;
            check_worker(
                store,
                &task,
                &dispatch,
                if accepting { "completed" } else { "running" },
            )?;
            if accepting {
                ensure!(
                    task.result
                        .as_ref()
                        .and_then(|r| r["acceptance_gate_id"].as_str())
                        == Some(&existing.id),
                    "gate is not for the current delivery"
                );
                final_status = Some(acceptance_decision(&task, &dispatch, req)?);
            }
        }
    } else {
        ensure!(
            existing.dispatch_id.is_none(),
            "unbound legacy worker gate requires reconciliation"
        );
    }
    ensure!(
        !accepting || final_status.is_some(),
        "invalid acceptance gate"
    );
    let now = Utc::now().to_rfc3339();
    let resolved_by = req
        .resolved_by
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("coordinator");
    ensure!(tx.execute(
        "UPDATE orch_gates SET status = 'resolved', resolution = ?1, resolved_by = ?2, resolved_at = ?3
         WHERE id = ?4 AND status = 'open'",
        params![resolution, resolved_by, now, existing.id],
    )? == 1, "gate is no longer open");

    // Post answer mail to waiting dispatch or run
    let to_addr = existing
        .dispatch_id
        .as_deref()
        .filter(|_| !accepting)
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
        let remaining = has_open_gate(store, tid)?;
        ensure!(!accepting || !remaining, "resolve remaining gates first");
        let task = get_task(store, tid)?;
        if !remaining && task.status == "blocked" {
            let restored = match final_status {
                Some(status) => status,
                None if task.active_dispatch_id.is_some() => "dispatched",
                None if dependencies_passed(store, &task.run_id, &task.depends_on)? => "ready",
                None => "pending",
            };
            ensure!(
                tx.execute(
                    "UPDATE orch_tasks SET status = ?1, updated_at = ?2
                 WHERE id = ?3 AND status = 'blocked' AND active_dispatch_id IS ?4",
                    params![restored, now, tid, existing.dispatch_id],
                )? == 1,
                "dispatch ownership changed"
            );
            if matches!(restored, "ready" | "dispatched") {
                unlocked_tasks.push(tid.clone());
            }
        }
    }
    if let Some(ref rid) = existing.run_id {
        touch_run(store, rid, &now)?;
        unlocked_tasks.extend(unlock_downstream_tasks(store, rid)?);
        refresh_run_completion_status(store, rid, &now)?;
    }
    let updated = get_gate(store, &existing.id)?;
    tx.commit()?;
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
         JOIN orch_tasks t ON t.id = d.task_id AND t.active_dispatch_id = d.id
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
    ) && let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
    {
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
        "SELECT id, run_id, task_id, host, agent, model, label, session_id, block_id,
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
    let depends_on: Vec<String> = serde_json::from_str(&deps_str).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(err))
    })?;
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
    let files_str: String = row.get(15)?;
    let files_modified: Vec<String> = serde_json::from_str(&files_str).unwrap_or_default();
    Ok(OrchDispatch {
        id: row.get(0)?,
        run_id: row.get(1)?,
        task_id: row.get(2)?,
        host: row.get(3)?,
        agent: row.get(4)?,
        model: row.get(5)?,
        label: row.get(6)?,
        session_id: row.get(7)?,
        block_id: row.get(8)?,
        worktree_path: row.get(9)?,
        branch: row.get(10)?,
        status: row.get(11)?,
        preamble: row.get(12)?,
        outcome: row.get(13)?,
        result_body: row.get(14)?,
        files_modified,
        archive_output: row.get(16)?,
        created_at: row.get(17)?,
        finished_at: row.get(18)?,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfer_only_moves_active_runs_and_their_unread_direct_mail() {
        let mut store = HubStore::open_in_memory().unwrap();
        store.conn().execute_batch(
            "INSERT INTO orch_runs VALUES
              ('live','active work','active','block:old','session:before','t','t'),
              ('past','old work','completed','block:old','session:before','t','t'),
              ('other','other work','active','block:other','session:before','t','t');
             INSERT INTO orch_messages(id,run_id,msg_type,from_addr,to_addr,subject,body,created_at,acked_at) VALUES
              (1,'live','status','sender','block:old','','one','t',NULL),
              (2,'past','status','sender','block:old','','two','t',NULL),
              (3,'other','status','sender','block:old','','three','t',NULL),
              (4,'live','status','sender','block:old','','four','t','t'),
              (5,NULL,'status','sender','block:old','','five','t',NULL),
              (6,'live','status','sender','run:live','','six','t',NULL);
             INSERT INTO orch_gates(id,run_id,question,status,created_at) VALUES ('gate','live','review','open','t');"
        ).unwrap();
        for commit in [false, true] {
            let tx = store.conn_mut().transaction().unwrap();
            assert_eq!(
                rebind_coordinator(&tx, "block:old", "block:new", "session:after").unwrap(),
                1
            );
            if commit {
                tx.commit().unwrap();
            } else {
                tx.rollback().unwrap();
            }
        }
        let detail = run_show(&store, "live").unwrap();
        assert_eq!(detail.open_gates[0].id, "gate");
        let rex = RexClient::with_binary("unused".into());
        assert_eq!(
            resolve_wake_block(&rex, &store, "run:live"),
            Some((Some("session:after".into()), "block:new".into()))
        );
        assert_eq!(
            resolve_wake_block(&rex, &store, "run:past"),
            Some((Some("session:before".into()), "block:old".into()))
        );
        let moved = query_mailbox(&store, None, Some("block:new"), true).unwrap();
        assert_eq!(moved.iter().map(|m| m.id).collect::<Vec<_>>(), vec![1, 5]);
        assert_eq!(moved[0].from_addr, "sender");
        assert_eq!(moved[0].body, "one");
        let old = query_mailbox(&store, None, Some("block:old"), true).unwrap();
        assert_eq!(old.iter().map(|m| m.id).collect::<Vec<_>>(), vec![2, 3, 4]);
        assert_eq!(
            query_mailbox(&store, Some("live"), None, false).unwrap()[0].id,
            6
        );
    }
}
