pub mod approval;
pub mod daemon;
pub mod delivery;
pub mod diff;
pub mod discovery;
pub mod history;
pub mod layout;
pub mod orchestration;
pub mod sessions;
pub mod store;
pub mod worktree;

use crate::config::Config;
use crate::rex_client::RexClient;
use anyhow::{Result, anyhow};
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub use approval::{
    ApprovalAuditEntry, ApprovalPrompt, ApprovalsRequest, ApprovalsResponse, ApproveRequest,
    ApproveResult, DenyRequest, DenyResult, PendingApprovalItem, SafetyVerdict,
    compute_fingerprint, evaluate_command_safety, extract_approval_prompt,
};

pub use daemon::{DaemonOptions, WaitEventsRequest, WaitEventsResult};
pub use delivery::{
    DeliveryResult, DeliveryStatus, DispatchRequest, DispatchResult, SendRequest,
    build_dispatch_prompt, default_wait_typing_secs, derive_reply_path,
};
pub use diff::{
    DiffAgentTarget, DiffAnnotateAddRequest, DiffAnnotation, DiffFile, DiffHunk, DiffLine,
    DiffSendBatchRequest, DiffSendBatchResult, DiffSnapshot, format_batch_annotations_prompt,
    parse_unified_diff,
};
pub use discovery::{
    ConversationState, ConversationSummary, Engine, GitMetadata, OscStatus, TriageBucket,
    TriageCounts, classify_state, classify_triage, collect_git_metadata, detect_prompt_draft,
};
pub use history::{
    HistoryEntry, HistoryResumeRequest, HistorySearchRequest, HistorySearchResponse,
};
pub use layout::{
    CloseRequest, FocusRequest, GroupRequest, GroupSpec, LayoutResult, RegroupRequest,
    RestartRequest, SortTabsRequest, SortTabsResult, SortedTabEntry, SpawnRequest, UngroupRequest,
};
pub use orchestration::{
    AskRequest, AskResponse, GateCreateRequest, GateResolveRequest, GateResolveResponse,
    MailCheckRequest, MailCheckResponse, MailSendRequest, MailSendResult, OrchDispatch, OrchGate,
    OrchMessage, OrchRun, OrchTask, OrchestrationReceipt, RunCreateRequest, RunDetail, RunSummary,
    TaskCreateRequest, TaskUpdateRequest, WorkerDoneRequest, WorkerReadResponse,
    WorkerStartRequest,
};
pub use sessions::{
    ConversationTurn, EngineLogRoots, InspectDepth, InspectResponse, ParsedSession, TokenUsage,
    UserIntervention,
};
pub use store::{HubEvent, HubStore};
pub use worktree::{
    CheckpointSetRequest, WorktreeCheckpoint, WorktreeCleanRequest, WorktreeCleanResult,
    WorktreeCreateRequest, WorktreeCreateResult, WorktreeInfo,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListFilter {
    pub session: Option<String>,
    pub engine: Option<String>,
    pub state: Option<String>,
    #[serde(default = "default_true")]
    pub include_shell: bool,
}

impl Default for ListFilter {
    fn default() -> Self {
        Self {
            session: None,
            engine: None,
            state: None,
            include_shell: true,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StateCounts {
    pub awaiting_approval: usize,
    pub error: usize,
    pub working: usize,
    pub idle: usize,
    pub unknown: usize,
}

impl StateCounts {
    pub fn from_conversations(convs: &[ConversationSummary]) -> Self {
        let mut c = Self::default();
        for item in convs {
            match item.state {
                ConversationState::AwaitingApproval => c.awaiting_approval += 1,
                ConversationState::Error => c.error += 1,
                ConversationState::Working => c.working += 1,
                ConversationState::Idle => c.idle += 1,
                ConversationState::Unknown => c.unknown += 1,
            }
        }
        c
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListResponse {
    pub generated_at: String,
    pub total: usize,
    pub counts: StateCounts,
    pub triage_counts: TriageCounts,
    pub by_engine: BTreeMap<String, usize>,
    pub conversations: Vec<ConversationSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InspectRequest {
    pub target: String,
    pub session: Option<String>,
    #[serde(default)]
    pub depth: InspectDepth,
    pub turns: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatrolRequest {
    pub session: Option<String>,
    #[serde(default = "default_patrol_consumer")]
    pub consumer: String,
    #[serde(default)]
    pub advance_cursor: bool,
    #[serde(default)]
    pub auto_approve: bool,
}

fn default_patrol_consumer() -> String {
    "patrol".to_string()
}

impl Default for PatrolRequest {
    fn default() -> Self {
        Self {
            session: None,
            consumer: default_patrol_consumer(),
            advance_cursor: false,
            auto_approve: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatrolReport {
    pub generated_at: String,
    pub total_watched: usize,
    pub counts: StateCounts,
    pub triage_counts: TriageCounts,
    pub awaiting_approval: Vec<ConversationSummary>,
    pub errors: Vec<ConversationSummary>,
    pub idle: Vec<ConversationSummary>,
    pub working: Vec<ConversationSummary>,
    pub unknown: Vec<ConversationSummary>,
    pub open_gates: Vec<OrchGate>,
    #[serde(default)]
    pub auto_approved: Vec<PendingApprovalItem>,
    pub user_interventions: InterventionsResponse,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InterventionsRequest {
    #[serde(default = "default_consumer")]
    pub consumer: String,
    pub session: Option<String>,
    pub since: Option<String>,
    pub limit: Option<usize>,
    #[serde(default)]
    pub advance_cursor: bool,
}

fn default_consumer() -> String {
    "default".to_string()
}

impl Default for InterventionsRequest {
    fn default() -> Self {
        Self {
            consumer: default_consumer(),
            session: None,
            since: None,
            limit: None,
            advance_cursor: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InterventionsResponse {
    pub consumer: String,
    pub since: String,
    pub cursor_advanced_to: Option<String>,
    pub count: usize,
    pub interventions: Vec<UserIntervention>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DashboardSnapshot {
    pub generated_at: String,
    pub total: usize,
    pub counts: StateCounts,
    #[serde(default)]
    pub triage_counts: TriageCounts,
    pub by_engine: BTreeMap<String, usize>,
    pub conversations: Vec<ConversationSummary>,
    pub awaiting_approval: Vec<ConversationSummary>,
    pub errors: Vec<ConversationSummary>,
    pub recent_interventions: Vec<UserIntervention>,
    pub recent_events: Vec<HubEvent>,
    #[serde(default)]
    pub runs_summary: Vec<RunSummary>,
    #[serde(default)]
    pub open_gates: Vec<OrchGate>,
}

#[derive(Debug, Clone)]
pub struct HubService {
    rex: RexClient,
    config: Config,
    db_path: PathBuf,
    log_roots: EngineLogRoots,
}

impl HubService {
    pub fn new(config: Config) -> Result<Self> {
        let db_path = Config::hub_db_path();
        let _ = HubStore::open(&db_path)?;
        Ok(Self {
            rex: RexClient::new(),
            config,
            db_path,
            log_roots: EngineLogRoots::default(),
        })
    }

    pub fn with_overrides(
        rex: RexClient,
        config: Config,
        db_path: PathBuf,
        log_roots: EngineLogRoots,
    ) -> Result<Self> {
        let _ = HubStore::open(&db_path)?;
        Ok(Self {
            rex,
            config,
            db_path,
            log_roots,
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn rex_client(&self) -> &RexClient {
        &self.rex
    }

    pub fn db_path(&self) -> &PathBuf {
        &self.db_path
    }

    pub fn open_store(&self) -> Result<HubStore> {
        HubStore::open(&self.db_path)
    }

    fn tasks_dir(&self) -> PathBuf {
        self.db_path
            .parent()
            .map(|p| p.join("tasks"))
            .unwrap_or_else(|| Config::data_dir().join("tasks"))
    }

    fn self_block_id(&self) -> Option<String> {
        std::env::var("REX_BLOCK")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.rex.whoami().ok().and_then(|w| w.block_id))
    }

    fn discover_enriched(
        &self,
        session_filter: Option<&str>,
        enrich_sessions: bool,
        exclude_prefixes: &[String],
    ) -> Result<(
        Vec<ConversationSummary>,
        Vec<(ConversationSummary, Option<ParsedSession>)>,
    )> {
        let discovered = discovery::discover_blocks(&self.rex, session_filter, &self.config.hub.approval)?;

        let open_files_by_pid = if enrich_sessions {
            // Skip `lsof` for Claude blocks that already have a direct `--resume <uuid>` session ID!
            let pids: Vec<u32> = discovered
                .iter()
                .filter(|d| needs_lsof_for_session(d))
                .flat_map(|d| {
                    let mut p = d.candidate_pids.clone();
                    if let Some(main_pid) = d.pid
                        && !p.contains(&main_pid)
                    {
                        p.push(main_pid);
                    }
                    p
                })
                .collect();
            sessions::collect_open_files_for_pids(&pids)
        } else {
            std::collections::HashMap::new()
        };

        // Load checkpoints, active orchestration contexts, and patrol cursor once per discovery
        let (checkpoints, orch_contexts, patrol_since) = if let Ok(store) = self.open_store() {
            let cps = worktree::list_all_checkpoints(&store).unwrap_or_default();
            let octx = orchestration::load_active_block_orch_contexts(&store);
            let cursor = store
                .get_cursor("patrol")
                .ok()
                .flatten()
                .unwrap_or_else(|| (Utc::now() - Duration::minutes(30)).to_rfc3339());
            (cps, octx, cursor)
        } else {
            (
                std::collections::HashMap::new(),
                std::collections::HashMap::new(),
                (Utc::now() - Duration::minutes(30)).to_rfc3339(),
            )
        };

        // Parse session logs concurrently (fast Head+Tail window + in-process cache)
        let parsed_list: Vec<Option<ParsedSession>> = if enrich_sessions {
            let log_roots = &self.log_roots;
            let open_ref = &open_files_by_pid;
            std::thread::scope(|scope| {
                let handles: Vec<_> = discovered
                    .iter()
                    .map(|summary| {
                        scope.spawn(move || {
                            if summary.engine.is_ai_agent() {
                                sessions::resolve_and_parse_session(
                                    summary,
                                    log_roots,
                                    open_ref,
                                    exclude_prefixes,
                                )
                            } else {
                                None
                            }
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().ok().flatten())
                    .collect()
            })
        } else {
            vec![None; discovered.len()]
        };

        let mut summaries = Vec::with_capacity(discovered.len());
        let mut with_parsed = Vec::with_capacity(discovered.len());

        for (mut summary, parsed) in discovered.into_iter().zip(parsed_list.into_iter()) {
            apply_enrichment(
                &mut summary,
                parsed.as_ref(),
                &checkpoints,
                &orch_contexts,
                &patrol_since,
            );
            summaries.push(summary.clone());
            with_parsed.push((summary, parsed));
        }

        if let Ok(mut store) = self.open_store() {
            let prune = session_filter.is_none();
            let _ = store.upsert_conversations(&summaries, prune);
        }

        Ok((summaries, with_parsed))
    }

    pub fn list(&self, filter: ListFilter) -> Result<ListResponse> {
        let (mut conversations, _) =
            self.discover_enriched(filter.session.as_deref(), true, &[])?;

        if !filter.include_shell {
            conversations.retain(|c| c.engine.is_ai_agent());
        }
        if let Some(ref eng_str) = filter.engine
            && !eng_str.trim().is_empty()
        {
            let target_eng = Engine::from_str(eng_str)?;
            conversations.retain(|c| c.engine == target_eng);
        }
        if let Some(ref st_str) = filter.state
            && !st_str.trim().is_empty()
        {
            let target_st = ConversationState::from_str(st_str)?;
            conversations.retain(|c| c.state == target_st);
        }

        conversations.sort_by(|a, b| {
            b.triage
                .priority_rank()
                .cmp(&a.triage.priority_rank())
                .then_with(|| b.state.priority_rank().cmp(&a.state.priority_rank()))
                .then_with(|| a.engine.sort_rank().cmp(&b.engine.sort_rank()))
                .then_with(|| a.label.cmp(&b.label))
        });

        let counts = StateCounts::from_conversations(&conversations);
        let triage_counts = TriageCounts::from_conversations(&conversations);
        let mut by_engine: BTreeMap<String, usize> = BTreeMap::new();
        for c in &conversations {
            *by_engine.entry(c.engine.as_str().to_string()).or_insert(0) += 1;
        }

        Ok(ListResponse {
            generated_at: Utc::now().to_rfc3339(),
            total: conversations.len(),
            counts,
            triage_counts,
            by_engine,
            conversations,
        })
    }

    pub fn inspect(&self, req: InspectRequest) -> Result<InspectResponse> {
        // Resolve ONLY the single target block (never probe unrelated blocks in the session!)
        let mut all_blocks = self.rex.list_all_blocks()?;
        if let Some(sf) = req.session.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            all_blocks.retain(|b| b.session_id == sf || b.session_label == sf);
        }
        let block = delivery::resolve_target_from_list(&all_blocks, &req.target)?
            .ok_or_else(|| anyhow!("conversation not found: `{}`", req.target))?;
        let is_grouped = all_blocks
            .iter()
            .filter(|b| b.window_id == block.window_id)
            .count()
            > 1;

        let mut conv = discovery::probe_single_conversation(
            &self.rex,
            &block,
            is_grouped,
            &self.config.hub.approval,
        );

        let open_files_by_pid = if needs_lsof_for_session(&conv) {
            let mut pids = conv.candidate_pids.clone();
            if let Some(main_pid) = conv.pid
                && !pids.contains(&main_pid)
            {
                pids.push(main_pid);
            }
            sessions::collect_open_files_for_pids(&pids)
        } else {
            std::collections::HashMap::new()
        };

        let full_scan = req.depth == InspectDepth::Errors;
        let parsed = if conv.engine.is_ai_agent() {
            sessions::resolve_and_parse_session_with_mode(
                &conv,
                &self.log_roots,
                &open_files_by_pid,
                &[],
                full_scan,
            )
        } else {
            None
        };

        let (checkpoints, orch_contexts, patrol_since) = if let Ok(store) = self.open_store() {
            let cps = worktree::list_all_checkpoints(&store).unwrap_or_default();
            let octx = orchestration::load_active_block_orch_contexts(&store);
            let cursor = store
                .get_cursor("patrol")
                .ok()
                .flatten()
                .unwrap_or_else(|| (Utc::now() - Duration::minutes(30)).to_rfc3339());
            (cps, octx, cursor)
        } else {
            (
                std::collections::HashMap::new(),
                std::collections::HashMap::new(),
                (Utc::now() - Duration::minutes(30)).to_rfc3339(),
            )
        };
        apply_enrichment(
            &mut conv,
            parsed.as_ref(),
            &checkpoints,
            &orch_contexts,
            &patrol_since,
        );

        let raw_screen = match req.depth {
            InspectDepth::RawScreen | InspectDepth::Errors => {
                let full = self
                    .rex
                    .terminal_format(&conv.session_id, &conv.block_id, true, true, false)
                    .ok();
                full.map(|s| discovery::tail_non_empty_lines(&s, 120))
            }
            _ => None,
        };

        let user_turns = req.turns.unwrap_or(self.config.hub.summary_user_turns);
        let recent_turns = req.turns.unwrap_or(10);

        Ok(sessions::build_inspect_response(
            conv,
            parsed,
            req.depth,
            user_turns,
            recent_turns,
            raw_screen,
        ))
    }

    pub fn user_interventions(&self, req: InterventionsRequest) -> Result<InterventionsResponse> {
        let (_, with_parsed) = self.discover_enriched(req.session.as_deref(), true, &[])?;
        let self_bid = self.self_block_id();

        let mut all_messages = Vec::new();
        for (conv, parsed) in with_parsed {
            if let Some(ref sb) = self_bid
                && is_same_block(&conv.block_id, sb)
            {
                continue;
            }
            if let Some(p) = parsed {
                all_messages.extend(p.user_messages);
            }
        }

        let consumer = if req.consumer.trim().is_empty() {
            "default".to_string()
        } else {
            req.consumer
        };
        let mut store = self.open_store()?;
        let (since, advanced_to, mut filtered) = store.consume_interventions(
            &consumer,
            req.since.as_deref(),
            all_messages,
            req.advance_cursor,
        )?;
        if let Some(limit) = req.limit
            && filtered.len() > limit
        {
            let start = filtered.len() - limit;
            filtered = filtered.split_off(start);
        }

        Ok(InterventionsResponse {
            consumer,
            since,
            cursor_advanced_to: advanced_to,
            count: filtered.len(),
            interventions: filtered,
        })
    }

    pub fn patrol(&self, req: PatrolRequest) -> Result<PatrolReport> {
        let mut auto_approved = Vec::new();
        if req.auto_approve || self.config.hub.approval.auto_approve_safe {
            if let Ok(proc_res) = self.list_or_process_approvals(ApprovalsRequest {
                session: req.session.clone(),
                auto_approve: true,
                wake_coordinator: None,
            }) {
                auto_approved = proc_res
                    .items
                    .into_iter()
                    .filter(|i| i.action_taken.as_deref() == Some("auto_approved"))
                    .collect();
            }
        }

        let (_, with_parsed) = self.discover_enriched(req.session.as_deref(), true, &[])?;
        let self_bid = self.self_block_id();

        let mut awaiting_approval = Vec::new();
        let mut errors = Vec::new();
        let mut idle = Vec::new();
        let mut working = Vec::new();
        let mut unknown = Vec::new();
        let mut all_messages = Vec::new();
        let mut watched_all = Vec::new();

        for (conv, parsed) in with_parsed {
            if let Some(ref sb) = self_bid
                && is_same_block(&conv.block_id, sb)
            {
                continue;
            }
            if let Some(p) = parsed {
                all_messages.extend(p.user_messages);
            }
            if !conv.engine.is_ai_agent() {
                continue;
            }
            watched_all.push(conv.clone());
            match conv.state {
                ConversationState::AwaitingApproval => awaiting_approval.push(conv),
                ConversationState::Error => errors.push(conv),
                ConversationState::Idle => idle.push(conv),
                ConversationState::Working => working.push(conv),
                ConversationState::Unknown => unknown.push(conv),
            }
        }

        let consumer = if req.consumer.trim().is_empty() {
            "patrol".to_string()
        } else {
            req.consumer
        };
        let mut store = self.open_store()?;
        let (since, advanced_to, filtered) = store.consume_interventions(
            &consumer,
            None,
            all_messages,
            req.advance_cursor,
        )?;
        let open_gates = orchestration::gate_list(&store, None, true).unwrap_or_default();

        let counts = StateCounts::from_conversations(&watched_all);
        let triage_counts = TriageCounts::from_conversations(&watched_all);

        Ok(PatrolReport {
            generated_at: Utc::now().to_rfc3339(),
            total_watched: watched_all.len(),
            counts,
            triage_counts,
            awaiting_approval,
            errors,
            idle,
            working,
            unknown,
            open_gates,
            auto_approved,
            user_interventions: InterventionsResponse {
                consumer,
                since,
                cursor_advanced_to: advanced_to,
                count: filtered.len(),
                interventions: filtered,
            },
        })
    }

    pub fn send(&self, req: SendRequest) -> Result<DeliveryResult> {
        let res = delivery::send_message(&self.rex, &self.config, &req)?;
        if let Ok(store) = self.open_store() {
            let _ = store.record_event(&HubEvent {
                id: 0,
                timestamp: Utc::now().to_rfc3339(),
                event_type: "delivery".to_string(),
                session_id: res.session_id.clone(),
                block_id: res.block_id.clone(),
                label: res.label.clone(),
                old_state: None,
                new_state: Some(format!("{:?}", res.status)),
                payload: serde_json::json!({
                    "target": req.target,
                    "attempts": res.attempts,
                    "message": res.message,
                }),
            });
        }
        Ok(res)
    }

    pub fn dispatch(&self, req: DispatchRequest) -> Result<DispatchResult> {
        let res = delivery::dispatch_task(&self.rex, &self.config, &req, &self.tasks_dir())?;
        if let Ok(store) = self.open_store() {
            let _ = store.record_event(&HubEvent {
                id: 0,
                timestamp: Utc::now().to_rfc3339(),
                event_type: "dispatch".to_string(),
                session_id: res.delivery.session_id.clone(),
                block_id: res.delivery.block_id.clone(),
                label: res.delivery.label.clone(),
                old_state: None,
                new_state: Some(format!("{:?}", res.delivery.status)),
                payload: serde_json::json!({
                    "task_file": res.task_file,
                    "reply_file": res.reply_file,
                    "swarm": res.swarm,
                }),
            });
        }
        Ok(res)
    }

    pub fn spawn(&self, req: SpawnRequest) -> Result<LayoutResult> {
        layout::spawn_conversation(&self.rex, &req)
    }

    pub fn restart(&self, req: RestartRequest) -> Result<LayoutResult> {
        layout::restart_conversation(&self.rex, &req)
    }

    pub fn close(&self, req: CloseRequest) -> Result<LayoutResult> {
        layout::close_conversation(&self.rex, &req)
    }

    pub fn group(&self, req: GroupRequest) -> Result<LayoutResult> {
        layout::group_conversations(&self.rex, &req)
    }

    pub fn ungroup(&self, req: UngroupRequest) -> Result<LayoutResult> {
        layout::ungroup_window(&self.rex, &req)
    }

    pub fn regroup(&self, req: RegroupRequest) -> Result<LayoutResult> {
        layout::regroup_conversations(&self.rex, &req)
    }

    pub fn sort_tabs(&self, req: SortTabsRequest) -> Result<SortTabsResult> {
        layout::sort_tabs(&self.rex, &req)
    }

    pub fn focus(&self, req: FocusRequest) -> Result<LayoutResult> {
        layout::focus_conversation(&self.rex, &req)
    }

    pub fn wait_events(&self, req: WaitEventsRequest) -> Result<WaitEventsResult> {
        daemon::wait_for_events(self, &req)
    }

    pub fn run_daemon(&self) -> Result<()> {
        daemon::run_daemon(self, DaemonOptions::default(), None)
    }

    pub fn run_daemon_with(
        &self,
        opts: DaemonOptions,
        shutdown: Option<Arc<AtomicBool>>,
    ) -> Result<()> {
        daemon::run_daemon(self, opts, shutdown)
    }

    // -----------------------------------------------------------------------
    // Phase 1: Orca Orchestration (Run / Task DAG / Worker / Mailbox / Ask / Gate)
    // -----------------------------------------------------------------------

    pub fn run_create(&self, req: RunCreateRequest) -> Result<OrchestrationReceipt> {
        let store = self.open_store()?;
        orchestration::run_create(&self.rex, &store, &req)
    }

    pub fn run_list(&self) -> Result<Vec<RunSummary>> {
        let store = self.open_store()?;
        orchestration::run_list(&store)
    }

    pub fn run_show(&self, run_id: &str) -> Result<RunDetail> {
        let store = self.open_store()?;
        orchestration::run_show(&store, run_id)
    }

    pub fn task_create(&self, req: TaskCreateRequest) -> Result<OrchestrationReceipt> {
        let store = self.open_store()?;
        orchestration::task_create(&store, &req)
    }

    pub fn task_list(&self, run_id: Option<&str>) -> Result<Vec<OrchTask>> {
        let store = self.open_store()?;
        orchestration::task_list(&store, run_id)
    }

    pub fn task_update(&self, req: TaskUpdateRequest) -> Result<OrchTask> {
        let store = self.open_store()?;
        orchestration::task_update(&store, &req)
    }

    pub fn worker_start(&self, req: WorkerStartRequest) -> Result<OrchestrationReceipt> {
        let store = self.open_store()?;
        orchestration::worker_start(&self.rex, &store, &req)
    }

    pub fn worker_done(&self, req: WorkerDoneRequest) -> Result<OrchestrationReceipt> {
        let store = self.open_store()?;
        orchestration::worker_done(&self.rex, &self.config, &store, &req)
    }

    pub fn worker_show(&self, dispatch_id: &str) -> Result<OrchDispatch> {
        let store = self.open_store()?;
        orchestration::worker_show(&store, dispatch_id)
    }

    pub fn worker_read(&self, dispatch_id: &str, limit: Option<usize>) -> Result<WorkerReadResponse> {
        let store = self.open_store()?;
        orchestration::worker_read(&self.rex, &store, dispatch_id, limit)
    }

    pub fn worker_release(&self, dispatch_id: &str) -> Result<OrchestrationReceipt> {
        let store = self.open_store()?;
        orchestration::worker_release(&self.rex, &store, dispatch_id)
    }

    pub fn worker_retry(
        &self,
        dispatch_id: &str,
        agent: Option<String>,
    ) -> Result<OrchestrationReceipt> {
        let store = self.open_store()?;
        orchestration::worker_retry(&self.rex, &store, dispatch_id, agent)
    }

    pub fn worker_stop(&self, dispatch_id: &str) -> Result<OrchestrationReceipt> {
        let store = self.open_store()?;
        orchestration::worker_stop(&self.rex, &store, dispatch_id)
    }

    pub fn mail_send(&self, req: MailSendRequest) -> Result<MailSendResult> {
        let store = self.open_store()?;
        orchestration::mail_send(&self.rex, &self.config, &store, &req)
    }

    pub fn mail_check(&self, req: MailCheckRequest) -> Result<MailCheckResponse> {
        let store = self.open_store()?;
        orchestration::mail_check(&store, &req)
    }

    pub fn ask(&self, req: AskRequest) -> Result<AskResponse> {
        let store = self.open_store()?;
        orchestration::ask(&self.rex, &self.config, &store, &req)
    }

    pub fn gate_create(&self, req: GateCreateRequest) -> Result<OrchGate> {
        let store = self.open_store()?;
        orchestration::gate_create(&store, &req)
    }

    pub fn gate_resolve(&self, req: GateResolveRequest) -> Result<GateResolveResponse> {
        let store = self.open_store()?;
        orchestration::gate_resolve(&store, &req)
    }

    pub fn gate_list(&self, run_id: Option<&str>, open_only: bool) -> Result<Vec<OrchGate>> {
        let store = self.open_store()?;
        orchestration::gate_list(&store, run_id, open_only)
    }

    // -----------------------------------------------------------------------
    // Phase 2: Worktree Isolation + Checkpoints
    // -----------------------------------------------------------------------

    pub fn wt_create(&self, req: WorktreeCreateRequest) -> Result<WorktreeCreateResult> {
        worktree::wt_create(&self.rex, &req)
    }

    pub fn wt_list(&self, repo: Option<&Path>) -> Result<Vec<WorktreeInfo>> {
        let store = self.open_store()?;
        worktree::wt_list(&self.rex, &store, repo)
    }

    pub fn wt_clean(&self, req: WorktreeCleanRequest) -> Result<WorktreeCleanResult> {
        let store = self.open_store()?;
        worktree::wt_clean(&store, &req)
    }

    pub fn checkpoint_set(&self, req: CheckpointSetRequest) -> Result<WorktreeCheckpoint> {
        let store = self.open_store()?;
        worktree::checkpoint_set(&store, &req)
    }

    pub fn checkpoint_get(&self, path: &Path) -> Result<Option<WorktreeCheckpoint>> {
        let store = self.open_store()?;
        worktree::checkpoint_get(&store, path)
    }

    // -----------------------------------------------------------------------
    // Phase 2: Cross-Engine History FTS5 Search & One-Click Resume
    // -----------------------------------------------------------------------

    pub fn history_search(&self, req: HistorySearchRequest) -> Result<HistorySearchResponse> {
        let mut store = self.open_store()?;
        history::history_search(&mut store, &self.log_roots, &req)
    }

    pub fn history_resume(&self, req: HistoryResumeRequest) -> Result<LayoutResult> {
        let mut store = self.open_store()?;
        history::history_resume(&self.rex, &mut store, &self.log_roots, &req)
    }

    // -----------------------------------------------------------------------
    // Phase 3: AI Diff & Batch Line-Level Annotations
    // -----------------------------------------------------------------------

    pub fn diff_collect(&self, target_or_path: &str, base_ref: Option<&str>) -> Result<DiffSnapshot> {
        let store = self.open_store()?;
        diff::diff_collect(&self.rex, &store, target_or_path, base_ref)
    }

    pub fn diff_annotate_add(&self, req: DiffAnnotateAddRequest) -> Result<DiffAnnotation> {
        let store = self.open_store()?;
        diff::diff_annotate_add(&store, &req)
    }

    pub fn diff_annotate_resolve(&self, id: i64, resolved: bool) -> Result<DiffAnnotation> {
        let store = self.open_store()?;
        diff::diff_annotate_resolve(&store, id, resolved)
    }

    pub fn diff_annotate_clear(&self, repo_root: &Path, resolved_only: bool) -> Result<usize> {
        let store = self.open_store()?;
        diff::diff_annotate_clear(&store, repo_root, resolved_only)
    }

    pub fn diff_send_batch(&self, req: DiffSendBatchRequest) -> Result<DiffSendBatchResult> {
        let store = self.open_store()?;
        diff::diff_send_batch(&self.rex, &self.config, &store, &req)
    }

    // -----------------------------------------------------------------------
    // Layered Approval Engine (Approvals / Approve / Deny / Audit Log)
    // -----------------------------------------------------------------------

    pub fn list_or_process_approvals(&self, req: ApprovalsRequest) -> Result<ApprovalsResponse> {
        let store = self.open_store()?;
        approval::list_or_process_approvals(&self.rex, &self.config, &store, &req)
    }

    pub fn approve_conversation(&self, req: ApproveRequest) -> Result<ApproveResult> {
        let store = self.open_store()?;
        approval::approve_conversation(&self.rex, &self.config, &store, &req)
    }

    pub fn deny_conversation(&self, req: DenyRequest) -> Result<DenyResult> {
        let store = self.open_store()?;
        approval::deny_conversation(&self.rex, &self.config, &store, &req)
    }

    pub fn approval_log(&self, limit: usize) -> Result<Vec<ApprovalAuditEntry>> {
        let store = self.open_store()?;
        approval::approval_log(&store, limit)
    }

    // -----------------------------------------------------------------------
    // Native Dashboard Snapshot (TUI & WKWebView)
    // -----------------------------------------------------------------------

    /// Instant (<5ms) SQLite-only cached dashboard snapshot for zero-latency first-frame rendering.
    pub fn cached_dashboard_snapshot(&self, session: Option<&str>) -> Result<DashboardSnapshot> {
        let store = self.open_store()?;
        let mut conversations = store.list_cached_conversations()?;
        if let Some(sf) = session.map(str::trim).filter(|s| !s.is_empty()) {
            conversations.retain(|c| c.session_id == sf || c.session_label == sf);
        }
        conversations.sort_by(|a, b| {
            b.triage
                .priority_rank()
                .cmp(&a.triage.priority_rank())
                .then_with(|| b.state.priority_rank().cmp(&a.state.priority_rank()))
                .then_with(|| a.engine.sort_rank().cmp(&b.engine.sort_rank()))
                .then_with(|| a.label.cmp(&b.label))
        });

        let counts = StateCounts::from_conversations(&conversations);
        let triage_counts = TriageCounts::from_conversations(&conversations);
        let mut by_engine: BTreeMap<String, usize> = BTreeMap::new();
        for c in &conversations {
            *by_engine.entry(c.engine.as_str().to_string()).or_insert(0) += 1;
        }
        let awaiting_approval = conversations
            .iter()
            .filter(|c| c.state == ConversationState::AwaitingApproval)
            .cloned()
            .collect();
        let errors = conversations
            .iter()
            .filter(|c| c.state == ConversationState::Error)
            .cloned()
            .collect();
        let recent_events = store.recent_events(30, None).unwrap_or_default();
        let runs_summary = orchestration::run_list(&store).unwrap_or_default();
        let open_gates = orchestration::gate_list(&store, None, true).unwrap_or_default();

        Ok(DashboardSnapshot {
            generated_at: Utc::now().to_rfc3339(),
            total: conversations.len(),
            counts,
            triage_counts,
            by_engine,
            conversations,
            awaiting_approval,
            errors,
            recent_interventions: Vec::new(),
            recent_events,
            runs_summary,
            open_gates,
        })
    }

    pub fn dashboard_snapshot(&self) -> Result<DashboardSnapshot> {
        self.dashboard_snapshot_for_session(None)
    }

    pub fn dashboard_snapshot_for_session(
        &self,
        session: Option<&str>,
    ) -> Result<DashboardSnapshot> {
        let (_, with_parsed) = self.discover_enriched(session, true, &[])?;

        let mut conversations = Vec::with_capacity(with_parsed.len());
        let mut all_interventions = Vec::new();
        for (c, p) in with_parsed {
            if let Some(parsed) = p {
                all_interventions.extend(parsed.user_messages);
            }
            conversations.push(c);
        }

        conversations.sort_by(|a, b| {
            b.triage
                .priority_rank()
                .cmp(&a.triage.priority_rank())
                .then_with(|| b.state.priority_rank().cmp(&a.state.priority_rank()))
                .then_with(|| a.engine.sort_rank().cmp(&b.engine.sort_rank()))
                .then_with(|| a.label.cmp(&b.label))
        });

        let counts = StateCounts::from_conversations(&conversations);
        let triage_counts = TriageCounts::from_conversations(&conversations);
        let mut by_engine: BTreeMap<String, usize> = BTreeMap::new();
        for c in &conversations {
            *by_engine.entry(c.engine.as_str().to_string()).or_insert(0) += 1;
        }

        let awaiting_approval = conversations
            .iter()
            .filter(|c| c.state == ConversationState::AwaitingApproval)
            .cloned()
            .collect();
        let errors = conversations
            .iter()
            .filter(|c| c.state == ConversationState::Error)
            .cloned()
            .collect();

        all_interventions.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
        all_interventions.truncate(20);

        let (recent_events, runs_summary, open_gates) = if let Ok(store) = self.open_store() {
            (
                store.recent_events(30, None).unwrap_or_default(),
                orchestration::run_list(&store).unwrap_or_default(),
                orchestration::gate_list(&store, None, true).unwrap_or_default(),
            )
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };

        Ok(DashboardSnapshot {
            generated_at: Utc::now().to_rfc3339(),
            total: conversations.len(),
            counts,
            triage_counts,
            by_engine,
            conversations,
            awaiting_approval,
            errors,
            recent_interventions: all_interventions,
            recent_events,
            runs_summary,
            open_gates,
        })
    }
}

fn needs_lsof_for_session(conv: &ConversationSummary) -> bool {
    match conv.engine {
        Engine::Agy | Engine::Codex => true,
        Engine::Claude => conv.resume_session_id.is_none(),
        _ => false,
    }
}

fn apply_enrichment(
    summary: &mut ConversationSummary,
    parsed: Option<&ParsedSession>,
    checkpoints: &std::collections::HashMap<String, WorktreeCheckpoint>,
    orch_contexts: &std::collections::HashMap<String, orchestration::ActiveBlockOrchContext>,
    patrol_since: &str,
) {
    if let Some(p) = parsed {
        summary.session_file = Some(p.session_file.to_string_lossy().into_owned());
        if summary.model.is_none() {
            summary.model = p.model.clone();
        }
        if let Some(last_u) = p.user_messages.last() {
            summary.last_user_message = Some(discovery::truncate_chars(&last_u.text, 160));
            if !last_u.timestamp.is_empty() && last_u.timestamp.as_str() >= patrol_since {
                summary.has_new_intervention = true;
            }
        }
        if let Some(last_a) = p.turns.iter().rev().find(|t| t.role == "assistant") {
            summary.last_assistant_summary = Some(discovery::truncate_chars(&last_a.text, 200));
        }
        if let Some(ref ts) = p.last_activity_at {
            let replace = summary
                .last_activity_at
                .as_deref()
                .map(|cur| ts.as_str() > cur)
                .unwrap_or(true);
            if replace {
                summary.last_activity_at = Some(ts.clone());
            }
        }
    }

    if let Some(ref cwd) = summary.cwd {
        let norm_cwd = worktree::normalize_path_key(Path::new(cwd));
        if let Some(cp) = checkpoints.get(&norm_cwd) {
            summary.checkpoint = Some(cp.clone());
        } else if let Some(ref g) = summary.git {
            let norm_root = worktree::normalize_path_key(Path::new(&g.repo_root));
            if let Some(cp) = checkpoints.get(&norm_root) {
                summary.checkpoint = Some(cp.clone());
            }
        }
    }

    if let Some(octx) = orch_contexts.get(&summary.block_id) {
        summary.active_task_id = octx.task_id.clone();
        summary.active_task_title = octx.task_title.clone();
        summary.task_note = octx.task_note.clone();
        summary.open_gates_count = octx.open_gates_count;
        summary.unread_mail_count = octx.unread_mail_count;
    }

    summary.triage = classify_triage(summary);
}

fn is_same_block(a: &str, b: &str) -> bool {
    fn norm(s: &str) -> &str {
        s.strip_prefix("block:").unwrap_or(s)
    }
    norm(a) == norm(b)
}
