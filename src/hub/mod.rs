pub mod approval;
pub mod daemon;
pub mod delivery;
pub mod desk;
pub mod diff;
pub mod discovery;
pub mod history;
pub mod layout;
pub mod orchestration;
pub mod remote_client;
pub mod scope;
pub mod scope_file;
pub mod server;
pub mod trust;
pub mod sessions;
pub mod store;
pub mod worktree;

use crate::config::Config;
use crate::rex_client::{RexClient, RexHost};
use anyhow::{Result, anyhow};
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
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
pub use remote_client::RemoteHubClient;
pub use server::{HubServerHandle, HubServerOptions, run_hub_server, start_hub_server};
pub use sessions::{
    ConversationTurn, EngineLogRoots, InspectDepth, InspectResponse, ParsedSession, TokenUsage,
    UserIntervention,
};
pub use store::{HostCapabilityRecord, HubEvent, HubStore};
pub use worktree::{
    CheckpointSetRequest, WorktreeCheckpoint, WorktreeCleanRequest, WorktreeCleanResult,
    WorktreeCreateRequest, WorktreeCreateResult, WorktreeInfo,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostInfo {
    pub label: String,
    pub is_local: bool,
    #[serde(default)]
    pub endpoints: Vec<String>,
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListFilter {
    pub session: Option<String>,
    pub engine: Option<String>,
    pub state: Option<String>,
    #[serde(default = "default_true")]
    pub include_shell: bool,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub all_hosts: bool,
}

impl Default for ListFilter {
    fn default() -> Self {
        Self {
            session: None,
            engine: None,
            state: None,
            include_shell: true,
            host: None,
            all_hosts: false,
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
    pub host: Option<String>,
    #[serde(default)]
    pub depth: InspectDepth,
    pub turns: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatrolRequest {
    pub session: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub all_hosts: bool,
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
            host: None,
            all_hosts: false,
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
    #[serde(default)]
    pub gaps: Vec<String>,
    #[serde(default)]
    pub has_more: bool,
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
    remote: Option<RemoteHubClient>,
}

impl HubService {
    pub fn new(config: Config) -> Result<Self> {
        let db_path = Config::hub_db_path();
        Ok(Self {
            rex: RexClient::new(),
            config,
            db_path,
            log_roots: EngineLogRoots::default(),
            remote: RemoteHubClient::from_env(),
        })
    }

    /// Always runs locally against SQLite, ignoring `REXKIT_HUB_URL` (used by `hub serve`).
    pub fn new_local(config: Config) -> Result<Self> {
        let db_path = Config::hub_db_path();
        Ok(Self {
            rex: RexClient::new(),
            config,
            db_path,
            log_roots: EngineLogRoots::default(),
            remote: None,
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
            remote: None,
        })
    }

    pub fn with_remote_client(mut self, client: RemoteHubClient) -> Self {
        self.remote = Some(client);
        self
    }

    pub fn without_remote(mut self) -> Self {
        self.remote = None;
        self
    }

    pub(crate) fn remote_client(&self) -> Option<&RemoteHubClient> {
        self.remote.as_ref()
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn rex_client(&self) -> &RexClient {
        &self.rex
    }

    pub fn rex_for_host(&self, host: Option<&str>) -> RexClient {
        self.rex.for_host(host)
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
        if let Some((_, Some(ov_block))) = desk::current_actor_override()
            && !ov_block.trim().is_empty()
        {
            return Some(ov_block);
        }
        std::env::var("REX_BLOCK")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.rex.whoami().ok().and_then(|w| w.block_id))
    }

    pub fn list_hosts(&self) -> Result<Vec<HostInfo>> {
        if let Some(ref remote) = self.remote {
            return remote.get("/api/v1/hosts");
        }
        let stored_caps: std::collections::HashMap<String, HostCapabilityRecord> = self
            .open_store()
            .ok()
            .and_then(|db| db.list_host_capabilities().ok())
            .unwrap_or_default()
            .into_iter()
            .map(|r| (r.host.clone(), r))
            .collect();

        let merge_caps = |label: &str| -> (Vec<String>, Option<String>) {
            let mut caps: Vec<String> = self
                .config
                .hub
                .host_capabilities
                .get(label)
                .cloned()
                .unwrap_or_default();
            let mut notes = None;
            if let Some(rec) = stored_caps.get(label) {
                for c in &rec.capabilities {
                    if !caps.contains(c) {
                        caps.push(c.clone());
                    }
                }
                notes = rec.notes.clone();
            }
            (caps, notes)
        };

        let mut out = Vec::new();
        let local_whoami = self.rex.whoami().ok();
        let (local_caps, local_notes) = merge_caps("local");
        out.push(HostInfo {
            label: "local".to_string(),
            is_local: true,
            endpoints: Vec::new(),
            host_id: local_whoami.and_then(|w| w.host_id),
            capabilities: local_caps,
            notes: local_notes,
        });

        let rex_hosts: Vec<RexHost> = self.rex.list_hosts().unwrap_or_default();
        let mut seen: std::collections::HashSet<String> =
            std::collections::HashSet::from(["local".to_string()]);
        for h in rex_hosts {
            if !seen.insert(h.label.clone()) {
                continue;
            }
            let (caps, notes) = merge_caps(&h.label);
            out.push(HostInfo {
                label: h.label,
                is_local: false,
                endpoints: h.endpoints,
                host_id: h.host_id,
                capabilities: caps,
                notes,
            });
        }
        // Include any hosts configured only in host_capabilities / config
        for host_name in stored_caps
            .keys()
            .chain(self.config.hub.host_capabilities.keys())
        {
            if seen.insert(host_name.clone()) {
                let (caps, notes) = merge_caps(host_name);
                out.push(HostInfo {
                    label: host_name.clone(),
                    is_local: false,
                    endpoints: Vec::new(),
                    host_id: None,
                    capabilities: caps,
                    notes,
                });
            }
        }
        Ok(out)
    }

    pub fn set_host_capabilities(
        &self,
        host: &str,
        capabilities: &[String],
        notes: Option<&str>,
    ) -> Result<HostCapabilityRecord> {
        if let Some(ref remote) = self.remote {
            return remote.post(
                "/api/v1/hosts/capabilities",
                &json!({
                    "host": host,
                    "capabilities": capabilities,
                    "notes": notes,
                }),
            );
        }
        let store = self.open_store()?;
        store.set_host_capabilities(host, capabilities, notes)
    }

    fn resolve_target_host(&self, explicit_host: Option<&str>, target: &str) -> Option<String> {
        if let Some(h) = crate::rex_client::normalize_host(explicit_host) {
            return Some(h);
        }
        if let Ok(store) = HubStore::read_only(&self.db_path) {
            if let Ok(Some((h, _))) = desk::route_with_host(store.conn(), target)
                && let Some(norm) = crate::rex_client::normalize_host(Some(&h))
            {
                return Some(norm);
            }
            if let Ok(Some((h, _))) = store.find_cached_conversation_host(target)
                && let Some(norm) = crate::rex_client::normalize_host(Some(&h))
            {
                return Some(norm);
            }
        }
        None
    }

    fn discover_enriched_for_host(
        &self,
        host: Option<&str>,
        session_filter: Option<&str>,
        enrich_sessions: bool,
        exclude_prefixes: &[String],
    ) -> Result<(
        Vec<ConversationSummary>,
        Vec<(ConversationSummary, Option<ParsedSession>)>,
    )> {
        let rex = self.rex.for_host(host);
        let is_remote = rex.is_remote();
        let discovered = discovery::discover_blocks(&rex, session_filter, &self.config.hub.approval)?;

        let policy = scope::Scope::load()?;
        let restricted = policy.is_restricted();
        let effective_enrich = enrich_sessions && !is_remote;
        let open_files_by_pid = if effective_enrich && !restricted {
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

        let store = if restricted {
            HubStore::read_only(&self.db_path).ok()
        } else {
            self.open_store().ok()
        };
        let (checkpoints, orch_contexts) = store
            .as_ref()
            .filter(|_| !restricted)
            .map(|db| {
                (
                    worktree::list_all_checkpoints(db).unwrap_or_default(),
                    orchestration::load_active_block_orch_contexts(db),
                )
            })
            .unwrap_or_default();
        let patrol_since = (Utc::now() - Duration::minutes(30)).to_rfc3339();

        // Parse session logs concurrently (skipped for remote hosts whose JSONL lives remotely)
        let parsed_list: Vec<Option<ParsedSession>> = if effective_enrich {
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
            if !is_remote
                && let Some(db) = &store
            {
                db.apply_patrol_progress(
                    &policy,
                    &mut summary,
                    parsed.as_ref().and_then(|p| p.user_messages.last()),
                );
            }
            summaries.push(summary.clone());
            with_parsed.push((summary, parsed));
        }

        if !restricted && let Some(mut store) = store {
            let prune = session_filter.is_none();
            let _ = store.upsert_conversations_for_hosts(&summaries, prune, Some(rex.host_name()));
        }

        Ok((summaries, with_parsed))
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
        self.discover_enriched_for_host(None, session_filter, enrich_sessions, exclude_prefixes)
    }

    fn discover_enriched_multi(
        &self,
        host: Option<&str>,
        all_hosts: bool,
        session_filter: Option<&str>,
        enrich_sessions: bool,
        exclude_prefixes: &[String],
    ) -> Result<(
        Vec<ConversationSummary>,
        Vec<(ConversationSummary, Option<ParsedSession>)>,
    )> {
        if !all_hosts {
            return self.discover_enriched_for_host(
                host,
                session_filter,
                enrich_sessions,
                exclude_prefixes,
            );
        }

        let mut target_hosts: Vec<Option<String>> = vec![None]; // local first
        if let Ok(hosts) = self.rex.list_hosts() {
            for h in hosts {
                if !h.label.is_empty() && h.label != "local" {
                    target_hosts.push(Some(h.label));
                }
            }
        }

        let results: Vec<
            Result<(
                Vec<ConversationSummary>,
                Vec<(ConversationSummary, Option<ParsedSession>)>,
            )>,
        > = std::thread::scope(|s| {
            let handles: Vec<_> = target_hosts
                .iter()
                .map(|h| {
                    let h_ref = h.as_deref();
                    s.spawn(move || {
                        self.discover_enriched_for_host(
                            h_ref,
                            session_filter,
                            enrich_sessions,
                            exclude_prefixes,
                        )
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(anyhow!("host discovery thread panicked")))
                })
                .collect()
        });

        let mut all_summaries = Vec::new();
        let mut all_with_parsed = Vec::new();
        let mut first_local_err: Option<anyhow::Error> = None;

        for (idx, res) in results.into_iter().enumerate() {
            match res {
                Ok((mut sums, mut wp)) => {
                    all_summaries.append(&mut sums);
                    all_with_parsed.append(&mut wp);
                }
                Err(e) => {
                    if idx == 0 {
                        first_local_err = Some(e);
                    }
                    // Remote hosts may be offline/unreachable; skip gracefully.
                }
            }
        }
        if all_summaries.is_empty()
            && let Some(err) = first_local_err
        {
            return Err(err);
        }
        Ok((all_summaries, all_with_parsed))
    }

    pub fn list(&self, filter: ListFilter) -> Result<ListResponse> {
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/list", &filter);
        }
        let (mut conversations, _) = self.discover_enriched_multi(
            filter.host.as_deref(),
            filter.all_hosts,
            filter.session.as_deref(),
            true,
            &[],
        )?;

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
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/inspect", &req);
        }
        let target_host = self.resolve_target_host(req.host.as_deref(), &req.target);
        let rex = self.rex.for_host(target_host.as_deref());
        let is_remote = rex.is_remote();

        // Resolve ONLY the single target block (never probe unrelated blocks in the session!)
        let mut all_blocks = rex.list_all_blocks()?;
        if let Some(sf) = req.session.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            all_blocks.retain(|b| b.session_id == sf || b.session_label == sf);
        }
        let block = delivery::resolve_target_from_list(&all_blocks, &req.target)?
            .ok_or_else(|| anyhow!("conversation not found: `{}`", req.target))?;
        let policy = scope::Scope::load()?;
        policy.verify(&rex, &block.session_id, &block.block_id)?;
        let is_grouped = all_blocks
            .iter()
            .filter(|b| b.window_id == block.window_id)
            .count()
            > 1;

        let mut conv = discovery::probe_single_conversation(
            &rex,
            &block,
            is_grouped,
            &self.config.hub.approval,
        );

        // Skip local lsof and local JSONL when inspecting a remote host
        let open_files_by_pid =
            if !is_remote && !policy.is_restricted() && needs_lsof_for_session(&conv) {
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
        let parsed = if !is_remote && conv.engine.is_ai_agent() {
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

        let store = HubStore::read_only(&self.db_path).ok();
        let (checkpoints, orch_contexts) = store
            .as_ref()
            .filter(|_| !policy.is_restricted())
            .map(|db| {
                (
                    worktree::list_all_checkpoints(db).unwrap_or_default(),
                    orchestration::load_active_block_orch_contexts(db),
                )
            })
            .unwrap_or_default();
        let patrol_since = (Utc::now() - Duration::minutes(30)).to_rfc3339();
        apply_enrichment(
            &mut conv,
            parsed.as_ref(),
            &checkpoints,
            &orch_contexts,
            &patrol_since,
        );
        if !is_remote
            && let Some(db) = &store
        {
            db.apply_patrol_progress(
                &policy,
                &mut conv,
                parsed.as_ref().and_then(|p| p.user_messages.last()),
            );
        }

        let raw_screen = match req.depth {
            InspectDepth::RawScreen | InspectDepth::Errors => {
                let full = rex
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

    pub fn user_interventions(&self, mut req: InterventionsRequest) -> Result<InterventionsResponse> {
        let policy = scope::Scope::load()?;
        let (conversations, _) = self.discover_enriched(req.session.as_deref(), !policy.is_restricted(), &[])?;
        if req.consumer.trim().is_empty() {
            req.consumer = default_consumer();
        }
        self.open_store()?.intervention_page(
            req,
            &conversations,
            self.self_block_id().as_deref(),
            &self.log_roots,
        )
    }

    pub fn patrol(&self, req: PatrolRequest) -> Result<PatrolReport> {
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/patrol", &req);
        }
        let restricted = scope::Scope::load()?.is_restricted();
        let (conversations, _) = self.discover_enriched_multi(
            req.host.as_deref(),
            req.all_hosts,
            req.session.as_deref(),
            true,
            &[],
        )?;
        let self_bid = self.self_block_id();
        let mut store = self.open_store()?;
        // Only scan local JSONL interventions for local conversations
        let local_convs: Vec<ConversationSummary> = conversations
            .iter()
            .filter(|c| c.host == "local" || c.host.is_empty())
            .cloned()
            .collect();
        let user_interventions = store.intervention_page(
            InterventionsRequest {
                session: req.session.clone(),
                consumer: if req.consumer.trim().is_empty() { default_patrol_consumer() } else { req.consumer },
                advance_cursor: req.advance_cursor,
                ..Default::default()
            },
            &local_convs,
            self_bid.as_deref(),
            &self.log_roots,
        )?;
        let mut auto_approved = Vec::new();
        if !desk::active(store.conn())?
            && user_interventions.gaps.is_empty()
            && user_interventions.interventions.is_empty()
            && (req.auto_approve || self.config.hub.approval.auto_approve_safe)
            && let Ok(proc_res) = self.list_or_process_approvals(ApprovalsRequest {
                session: req.session,
                auto_approve: true,
                wake_coordinator: None,
            })
        {
            auto_approved = proc_res
                .items
                .into_iter()
                .filter(|i| i.action_taken.as_deref() == Some("auto_approved"))
                .collect();
        }

        let mut awaiting_approval = Vec::new();
        let mut errors = Vec::new();
        let mut idle = Vec::new();
        let mut working = Vec::new();
        let mut unknown = Vec::new();
        let mut watched_all = Vec::new();

        for conv in conversations {
            if self_bid.as_deref().is_some_and(|sb| is_same_block(&conv.block_id, sb))
                || !conv.engine.is_ai_agent()
            {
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

        let open_gates = if restricted {
            Vec::new()
        } else {
            orchestration::gate_list(&store, None, true).unwrap_or_default()
        };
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
            user_interventions,
        })
    }

    pub fn send(&self, mut req: SendRequest) -> Result<DeliveryResult> {
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/send", &req);
        }
        let mut store = match self.authorized(false) {
            Ok(s) => s,
            Err(err) => {
                // Allow only genuinely unbound Rex panes (not seated/spoofed/frozen/candidate)
                // to report directly to the active lead (`调度台`).
                let s = self.open_store()?;
                if desk::active(s.conn())?
                    && let Ok(actor) = desk::who_identity()
                    && desk::is_lead_target(s.conn(), &req.target)?
                    && desk::is_genuinely_unbound(s.conn(), &actor.block_id)?
                {
                    s
                } else {
                    return Err(err);
                }
            }
        };
        self.follow_recipient(&req.target)?;
        let (lease, unbound_provenance) = desk::outgoing(
            &mut store,
            &mut req.target,
            &mut req.session,
            &mut req.host,
            false,
            req.force,
        )?;
        if let Some(ref actor) = unbound_provenance {
            let tag = format!(
                "[from unbound host={} block={}] ",
                actor.host, actor.block_id
            );
            if !req.message.starts_with(&tag) {
                req.message = format!("{tag}{}", req.message);
            }
        }
        let resolved_host = self.resolve_target_host(req.host.as_deref(), &req.target);
        let target_rex = self.rex.for_host(resolved_host.as_deref());
        let res = delivery::send_leased(&target_rex, &self.config, &req, lease)?;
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
                    "host": res.host,
                    "target": req.target,
                    "attempts": res.attempts,
                    "message": res.message,
                    "caller_provenance": unbound_provenance.as_ref().map(|a| serde_json::json!({
                        "host": a.host,
                        "block_id": a.block_id,
                        "status": "unbound",
                    })),
                }),
            });
        }
        Ok(res)
    }

    pub fn dispatch(&self, mut req: DispatchRequest) -> Result<DispatchResult> {
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/dispatch", &req);
        }
        let mut store = self.authorized(true)?;
        self.follow_recipient(&req.target)?;
        let (lease, _) = desk::outgoing(
            &mut store,
            &mut req.target,
            &mut req.session,
            &mut req.host,
            true,
            false,
        )?;
        let resolved_host = self.resolve_target_host(req.host.as_deref(), &req.target);
        let target_rex = self.rex.for_host(resolved_host.as_deref());
        let res = delivery::dispatch_leased(&target_rex, &self.config, &req, &self.tasks_dir(), lease)?;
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
                    "host": res.delivery.host,
                    "task_file": res.task_file,
                    "reply_file": res.reply_file,
                    "swarm": res.swarm,
                }),
            });
        }
        Ok(res)
    }

    pub fn spawn(&self, req: SpawnRequest) -> Result<LayoutResult> {
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/spawn", &req);
        }
        self.authorized(true)?;
        let rex = self.rex.for_host(req.host.as_deref());
        layout::spawn_conversation(&rex, &req)
    }

    pub fn restart(&self, req: RestartRequest) -> Result<LayoutResult> {
        let store=self.authorized(true)?;
        anyhow::ensure!(!desk::active(store.conn())?,"已纳管实例必须使用受限候选和 prepare、ready、switch 交接");
        layout::restart_conversation(&self.rex, &req)
    }

    pub fn close(&self, req: CloseRequest) -> Result<LayoutResult> {
        let store=self.authorized(true)?;
        if desk::active(store.conn())? {
            let block=delivery::resolve_target_block(&self.rex,&req.target,req.session.as_deref())?.ok_or_else(||anyhow!("未找到目标"))?;
            anyhow::ensure!(desk::route(store.conn(),&block.block_id)?.is_none(),"已纳管的窗口应先核实签收和在途动作，再 retire");
        }
        layout::close_conversation(&self.rex, &req)
    }

    pub fn group(&self, req: GroupRequest) -> Result<LayoutResult> {
        self.authorized(true)?;
        layout::group_conversations(&self.rex, &req)
    }

    pub fn ungroup(&self, req: UngroupRequest) -> Result<LayoutResult> {
        self.authorized(true)?;
        layout::ungroup_window(&self.rex, &req)
    }

    pub fn regroup(&self, req: RegroupRequest) -> Result<LayoutResult> {
        self.authorized(true)?;
        layout::regroup_conversations(&self.rex, &req)
    }

    pub fn sort_tabs(&self, req: SortTabsRequest) -> Result<SortTabsResult> {
        self.authorized(true)?;
        layout::sort_tabs(&self.rex, &req)
    }

    pub fn focus(&self, req: FocusRequest) -> Result<LayoutResult> {
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/focus", &req);
        }
        self.authorized(false)?;
        let resolved_host = self.resolve_target_host(req.host.as_deref(), &req.target);
        let rex = self.rex.for_host(resolved_host.as_deref());
        layout::focus_conversation(&rex, &req)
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
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/run/create", &req);
        }
        let store = self.authorized(true)?;
        orchestration::run_create(&self.rex, &store, &req)
    }

    pub fn run_list(&self) -> Result<Vec<RunSummary>> {
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/run/list", &json!({}));
        }
        let store = self.authorized(true)?;
        orchestration::run_list(&store)
    }

    pub fn run_show(&self, run_id: &str) -> Result<RunDetail> {
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/run/show", &json!({ "run_id": run_id }));
        }
        let store = self.authorized(true)?;
        orchestration::run_show(&store, run_id)
    }

    pub fn task_create(&self, req: TaskCreateRequest) -> Result<OrchestrationReceipt> {
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/task/create", &req);
        }
        let store = self.authorized(true)?;
        orchestration::task_create(&store, &req)
    }

    pub fn task_list(&self, run_id: Option<&str>) -> Result<Vec<OrchTask>> {
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/task/list", &json!({ "run_id": run_id }));
        }
        let store = self.authorized(true)?;
        orchestration::task_list(&store, run_id)
    }

    pub fn task_update(&self, req: TaskUpdateRequest) -> Result<OrchTask> {
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/task/update", &req);
        }
        let store = self.authorized(false)?;
        orchestration::task_update(&store, &req)
    }

    pub fn worker_start(&self, req: WorkerStartRequest) -> Result<OrchestrationReceipt> {
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/worker/start", &req);
        }
        let store = if req.dry_run {
            HubStore::read_only(self.db_path())?
        } else {
            self.authorized(true)?
        };
        let rex = self.rex.for_host(req.host.as_deref());
        orchestration::worker_start(&rex, &store, &req)
    }

    pub fn worker_done(&self, req: WorkerDoneRequest) -> Result<OrchestrationReceipt> {
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/worker/done", &req);
        }
        let store = self.authorized(false)?;
        orchestration::worker_done(&self.rex, &self.config, &store, &req)
    }

    pub fn worker_show(&self, dispatch_id: &str) -> Result<OrchDispatch> {
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/worker/show", &json!({ "dispatch_id": dispatch_id }));
        }
        let store = self.authorized(true)?;
        orchestration::worker_show(&store, dispatch_id)
    }

    pub fn worker_read(&self, dispatch_id: &str, limit: Option<usize>) -> Result<WorkerReadResponse> {
        if let Some(ref remote) = self.remote {
            return remote.post(
                "/api/v1/worker/read",
                &json!({ "dispatch_id": dispatch_id, "limit": limit }),
            );
        }
        let store = self.authorized(true)?;
        let disp = orchestration::worker_show(&store, dispatch_id)?;
        let rex = self.rex.for_host(Some(&disp.host));
        orchestration::worker_read(&rex, &store, dispatch_id, limit)
    }

    pub fn worker_release(&self, dispatch_id: &str) -> Result<OrchestrationReceipt> {
        if let Some(ref remote) = self.remote {
            return remote.post(
                "/api/v1/worker/release",
                &json!({ "dispatch_id": dispatch_id }),
            );
        }
        let store = self.authorized(true)?;
        let disp = orchestration::worker_show(&store, dispatch_id)?;
        let rex = self.rex.for_host(Some(&disp.host));
        orchestration::worker_release(&rex, &store, dispatch_id)
    }

    pub fn worker_retry(
        &self,
        dispatch_id: &str,
        agent: Option<String>,
    ) -> Result<OrchestrationReceipt> {
        if let Some(ref remote) = self.remote {
            return remote.post(
                "/api/v1/worker/retry",
                &json!({ "dispatch_id": dispatch_id, "agent": agent }),
            );
        }
        let store = self.authorized(true)?;
        let disp = orchestration::worker_show(&store, dispatch_id)?;
        let rex = self.rex.for_host(Some(&disp.host));
        orchestration::worker_retry(&rex, &store, dispatch_id, agent)
    }

    pub fn worker_stop(&self, dispatch_id: &str) -> Result<OrchestrationReceipt> {
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/worker/stop", &json!({ "dispatch_id": dispatch_id }));
        }
        let store = self.authorized(true)?;
        let disp = orchestration::worker_show(&store, dispatch_id)?;
        let rex = self.rex.for_host(Some(&disp.host));
        orchestration::worker_stop(&rex, &store, dispatch_id)
    }

    pub fn mail_send(&self, mut req: MailSendRequest) -> Result<MailSendResult> {
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/mail/send", &req);
        }
        let store = self.authorized(false)?;
        let mut wake_host: Option<String> = None;
        if desk::active(store.conn())? {
            req.from_addr = self.self_block_id();
            if let Some((h, bid)) = desk::route_with_host(store.conn(), &req.to)? {
                req.to = bid;
                wake_host = crate::rex_client::normalize_host(Some(&h));
            }
        }
        let rex = self.rex.for_host(wake_host.as_deref());
        orchestration::mail_send(&rex, &self.config, &store, &req)
    }

    pub fn mail_check(&self, mut req: MailCheckRequest) -> Result<MailCheckResponse> {
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/mail/check", &req);
        }
        let store = self.authorized(false)?;
        if desk::active(store.conn())? {
            req.peek = true;
            if let Some(addr) = &req.to_addr && let Some(bid)=desk::route(store.conn(),addr)? {
                req.to_addr=Some(bid);
            }
            let current=self.self_block_id();
            if req.to_addr.is_none() && req.run_id.is_none() { req.to_addr=current.clone(); }
            let address = req.to_addr.clone().or_else(|| req.run_id.as_ref().map(|id|format!("run:{id}")));
            let mine = match (&current, &address) {
                (Some(actor), Some(addr)) => orchestration::owns_address(store.conn(), actor, addr)?,
                _ => false,
            };
            if !mine {desk::guard(store.conn(),true)?;}
        }
        orchestration::mail_check(&store, &req)
    }

    pub fn ask(&self, req: AskRequest) -> Result<AskResponse> {
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/ask", &req);
        }
        let store = self.authorized(false)?;
        orchestration::ask(&self.rex, &self.config, &store, &req)
    }

    pub fn gate_create(&self, req: GateCreateRequest) -> Result<OrchGate> {
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/gate/create", &req);
        }
        let store = self.authorized(false)?;
        orchestration::gate_create(&store, &req)
    }

    pub fn gate_resolve(&self, mut req: GateResolveRequest) -> Result<GateResolveResponse> {
        if let Some(ref remote) = self.remote {
            return remote.post("/api/v1/gate/resolve", &req);
        }
        let store = self.authorized(true)?;
        if desk::active(store.conn())? {req.resolved_by = self.self_block_id();}
        orchestration::gate_resolve(&store, &req)
    }

    pub fn gate_list(&self, run_id: Option<&str>, open_only: bool) -> Result<Vec<OrchGate>> {
        if let Some(ref remote) = self.remote {
            return remote.post(
                "/api/v1/gate/list",
                &json!({ "run_id": run_id, "open_only": open_only }),
            );
        }
        let store = self.authorized(true)?;
        orchestration::gate_list(&store, run_id, open_only)
    }

    // -----------------------------------------------------------------------
    // Phase 2: Worktree Isolation + Checkpoints
    // -----------------------------------------------------------------------

    pub fn wt_create(&self, req: WorktreeCreateRequest) -> Result<WorktreeCreateResult> {
        self.authorized(true)?;
        worktree::wt_create(&self.rex, &req)
    }

    pub fn wt_list(&self, repo: Option<&Path>) -> Result<Vec<WorktreeInfo>> {
        let store = self.authorized(false)?;
        worktree::wt_list(&self.rex, &store, repo)
    }

    pub fn wt_clean(&self, req: WorktreeCleanRequest) -> Result<WorktreeCleanResult> {
        let store = self.authorized(true)?;
        worktree::wt_clean(&store, &req)
    }

    pub fn checkpoint_set(&self, req: CheckpointSetRequest) -> Result<WorktreeCheckpoint> {
        let store = self.authorized(false)?;
        worktree::checkpoint_set(&store, &req)
    }

    pub fn checkpoint_get(&self, path: &Path) -> Result<Option<WorktreeCheckpoint>> {
        let store = self.authorized(false)?;
        worktree::checkpoint_get(&store, path)
    }

    // -----------------------------------------------------------------------
    // Phase 2: Cross-Engine History FTS5 Search & One-Click Resume
    // -----------------------------------------------------------------------

    pub fn history_search(&self, req: HistorySearchRequest) -> Result<HistorySearchResponse> {
        let policy = scope::Scope::load()?;
        if policy.is_restricted() {
            return history::scoped_search(&self.rex, &policy, &self.log_roots, &req);
        }
        let mut store = self.open_store()?;
        history::history_search(&mut store, &self.log_roots, &req)
    }

    pub fn history_resume(&self, req: HistoryResumeRequest) -> Result<LayoutResult> {
        anyhow::ensure!(!scope::Scope::load()?.is_restricted(), "纳管模式禁止通过旧历史索引启动会话");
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
        let store = self.authorized(true)?;
        diff::diff_send_batch(&self.rex, &self.config, &store, &req)
    }

    // -----------------------------------------------------------------------
    // Layered Approval Engine (Approvals / Approve / Deny / Audit Log)
    // -----------------------------------------------------------------------

    pub fn list_or_process_approvals(&self, mut req: ApprovalsRequest) -> Result<ApprovalsResponse> {
        let store = self.open_store()?;
        if req.auto_approve || req.wake_coordinator.is_some() {
            desk::guard(store.conn(),true)?;
        }
        let mut cfg = self.config.clone();
        if desk::active(store.conn())? {
            cfg.hub.approval.auto_approve_safe = false;
            req.auto_approve = false;
        }
        approval::list_or_process_approvals(&self.rex, &cfg, &store, &req)
    }

    pub fn approve_conversation(&self, req: ApproveRequest) -> Result<ApproveResult> {
        let store = self.authorized(true)?;
        anyhow::ensure!(!desk::active(store.conn())? || !req.force, "调度台不得强行确认");
        approval::approve_conversation(&self.rex, &self.config, &store, &req)
    }

    pub fn deny_conversation(&self, req: DenyRequest) -> Result<DenyResult> {
        let store = self.authorized(true)?;
        approval::deny_conversation(&self.rex, &self.config, &store, &req)
    }

    pub fn approval_log(&self, limit: usize) -> Result<Vec<ApprovalAuditEntry>> {
        if scope::Scope::load()?.is_restricted(){return Ok(Vec::new());}
        let store = self.open_store()?;
        approval::approval_log(&store, limit)
    }

    // -----------------------------------------------------------------------
    // Native Dashboard Snapshot (TUI & WKWebView)
    // -----------------------------------------------------------------------

    /// Instant (<5ms) SQLite-only cached dashboard snapshot for zero-latency first-frame rendering.
    pub fn cached_dashboard_snapshot(&self, session: Option<&str>) -> Result<DashboardSnapshot> {
        let store = if scope::Scope::load()?.is_restricted() {
            None
        } else {
            Some(self.open_store()?)
        };
        let mut conversations = match &store {
            Some(db) => db.list_cached_conversations()?,
            None => Vec::new(),
        };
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
        let (recent_events, runs_summary, open_gates) = if let Some(db) = &store {
            (
                db.recent_events(30, None).unwrap_or_default(),
                orchestration::run_list(db).unwrap_or_default(),
                orchestration::gate_list(db, None, true).unwrap_or_default(),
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

        all_interventions.sort_by(|a, b| sessions::compare_timestamp(&b.timestamp, &a.timestamp));
        all_interventions.truncate(20);

        let (recent_events, runs_summary, open_gates) = if !scope::Scope::load()?.is_restricted() && let Ok(store) = self.open_store() {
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
            if !last_u.timestamp.is_empty() && sessions::compare_timestamp(&last_u.timestamp, patrol_since).is_ge() {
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
                .map(|cur| sessions::compare_timestamp(ts, cur).is_gt())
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
