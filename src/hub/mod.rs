pub mod daemon;
pub mod delivery;
pub mod discovery;
pub mod layout;
pub mod sessions;
pub mod store;

use crate::config::Config;
use crate::rex_client::RexClient;
use anyhow::{Result, anyhow};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub use daemon::{DaemonOptions, WaitEventsRequest, WaitEventsResult};
pub use delivery::{
    DeliveryResult, DeliveryStatus, DispatchRequest, DispatchResult, SendRequest,
    build_dispatch_prompt, derive_reply_path,
};
pub use discovery::{
    ConversationState, ConversationSummary, Engine, GitMetadata, OscStatus, classify_state,
    collect_git_metadata,
};
pub use layout::{
    CloseRequest, FocusRequest, GroupRequest, GroupSpec, LayoutResult, RegroupRequest,
    RestartRequest, SortTabsRequest, SortTabsResult, SortedTabEntry, SpawnRequest, UngroupRequest,
};
pub use sessions::{
    ConversationTurn, EngineLogRoots, InspectDepth, InspectResponse, ParsedSession, TokenUsage,
    UserIntervention,
};
pub use store::{HubEvent, HubStore};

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
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatrolReport {
    pub generated_at: String,
    pub total_watched: usize,
    pub counts: StateCounts,
    pub awaiting_approval: Vec<ConversationSummary>,
    pub errors: Vec<ConversationSummary>,
    pub idle: Vec<ConversationSummary>,
    pub working: Vec<ConversationSummary>,
    pub unknown: Vec<ConversationSummary>,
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
    pub by_engine: BTreeMap<String, usize>,
    pub conversations: Vec<ConversationSummary>,
    pub awaiting_approval: Vec<ConversationSummary>,
    pub errors: Vec<ConversationSummary>,
    pub recent_interventions: Vec<UserIntervention>,
    pub recent_events: Vec<HubEvent>,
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
        // Ensure SQLite database initializes cleanly up front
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
        let discovered = discovery::discover_blocks(&self.rex, session_filter)?;

        let open_files_by_pid = if enrich_sessions {
            let pids: Vec<u32> = discovered
                .iter()
                .filter(|d| d.engine.is_ai_agent())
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

        let mut summaries = Vec::with_capacity(discovered.len());
        let mut with_parsed = Vec::with_capacity(discovered.len());

        for mut summary in discovered {
            let parsed = if enrich_sessions && summary.engine.is_ai_agent() {
                sessions::resolve_and_parse_session(
                    &summary,
                    &self.log_roots,
                    &open_files_by_pid,
                    exclude_prefixes,
                )
            } else {
                None
            };

            if let Some(ref p) = parsed {
                summary.session_file = Some(p.session_file.to_string_lossy().into_owned());
                if summary.model.is_none() {
                    summary.model = p.model.clone();
                }
                if let Some(last_u) = p.user_messages.last() {
                    summary.last_user_message = Some(discovery::truncate_chars(&last_u.text, 160));
                }
                if let Some(last_a) = p.turns.iter().rev().find(|t| t.role == "assistant") {
                    summary.last_assistant_summary =
                        Some(discovery::truncate_chars(&last_a.text, 200));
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
            b.state
                .priority_rank()
                .cmp(&a.state.priority_rank())
                .then_with(|| a.engine.sort_rank().cmp(&b.engine.sort_rank()))
                .then_with(|| a.label.cmp(&b.label))
        });

        let counts = StateCounts::from_conversations(&conversations);
        let mut by_engine: BTreeMap<String, usize> = BTreeMap::new();
        for c in &conversations {
            *by_engine.entry(c.engine.as_str().to_string()).or_insert(0) += 1;
        }

        Ok(ListResponse {
            generated_at: Utc::now().to_rfc3339(),
            total: conversations.len(),
            counts,
            by_engine,
            conversations,
        })
    }

    pub fn inspect(&self, req: InspectRequest) -> Result<InspectResponse> {
        let block = delivery::resolve_target_block(&self.rex, &req.target, req.session.as_deref())?
            .ok_or_else(|| anyhow!("conversation not found: `{}`", req.target))?;

        let (_, with_parsed) = self.discover_enriched(Some(&block.session_id), true, &[])?;
        let (conv, parsed) = with_parsed
            .into_iter()
            .find(|(c, _)| c.block_id == block.block_id)
            .ok_or_else(|| anyhow!("failed to inspect block `{}`", block.block_id))?;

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

        let counts = StateCounts::from_conversations(&watched_all);

        Ok(PatrolReport {
            generated_at: Utc::now().to_rfc3339(),
            total_watched: watched_all.len(),
            counts,
            awaiting_approval,
            errors,
            idle,
            working,
            unknown,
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

    /// Snapshot specifically designed for the native `preview` Hub Dashboard view.
    /// Does NOT advance the coordinator's intervention cursor.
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
            b.state
                .priority_rank()
                .cmp(&a.state.priority_rank())
                .then_with(|| a.engine.sort_rank().cmp(&b.engine.sort_rank()))
                .then_with(|| a.label.cmp(&b.label))
        });

        let counts = StateCounts::from_conversations(&conversations);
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

        let recent_events = self
            .open_store()
            .and_then(|s| s.recent_events(30, None))
            .unwrap_or_default();

        Ok(DashboardSnapshot {
            generated_at: Utc::now().to_rfc3339(),
            total: conversations.len(),
            counts,
            by_engine,
            conversations,
            awaiting_approval,
            errors,
            recent_interventions: all_interventions,
            recent_events,
        })
    }
}

fn is_same_block(a: &str, b: &str) -> bool {
    fn norm(s: &str) -> &str {
        s.strip_prefix("block:").unwrap_or(s)
    }
    norm(a) == norm(b)
}
