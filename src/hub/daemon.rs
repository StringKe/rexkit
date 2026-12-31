use crate::hub::approval::ApprovalsRequest;
use crate::hub::discovery::{ConversationState, ConversationSummary};
use crate::hub::sessions::UserIntervention;
use crate::hub::store::HubEvent;
use crate::hub::{HubService, InterventionsRequest, ListFilter};
use anyhow::Result;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonOptions {
    pub session: Option<String>,
    /// Periodic fallback refresh interval in seconds (defaults to `config.hub.poll_interval_secs`).
    pub poll_interval_secs: Option<u64>,
    /// Debounce duration in milliseconds when `rex events --json` emits rapid bursts.
    pub debounce_ms: Option<u64>,
    /// Optional cap on refresh cycles (useful for testing or bounded runs).
    pub max_cycles: Option<usize>,
}

impl Default for DaemonOptions {
    fn default() -> Self {
        Self {
            session: None,
            poll_interval_secs: None,
            debounce_ms: Some(700),
            max_cycles: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitEventsRequest {
    /// Target conversation labels or block IDs to watch (empty = watch all).
    #[serde(default)]
    pub targets: Vec<String>,
    /// Target states to trigger wakeup (e.g. `["idle", "awaiting_approval", "error"]`).
    #[serde(default)]
    pub states: Vec<String>,
    /// Also wake up on new user interventions for `consumer`.
    #[serde(default)]
    pub include_interventions: bool,
    #[serde(default = "default_consumer")]
    pub consumer: String,
    /// Maximum wait duration in seconds (default 120).
    #[serde(default = "default_wait_timeout")]
    pub timeout_secs: u64,
}

fn default_consumer() -> String {
    "default".to_string()
}

fn default_wait_timeout() -> u64 {
    120
}

impl Default for WaitEventsRequest {
    fn default() -> Self {
        Self {
            targets: Vec::new(),
            states: vec![
                "idle".to_string(),
                "awaiting_approval".to_string(),
                "error".to_string(),
            ],
            include_interventions: false,
            consumer: default_consumer(),
            timeout_secs: default_wait_timeout(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitEventsResult {
    #[serde(default)]
    pub gaps: Vec<String>,
    #[serde(default)]
    pub has_more: bool,
    pub timed_out: bool,
    pub elapsed_ms: u64,
    pub matched_conversations: Vec<ConversationSummary>,
    pub state_changes: Vec<HubEvent>,
    pub new_interventions: Vec<UserIntervention>,
}

/// Subscribe to `rex events --json` and continuously keep SQLite cache & event log fresh.
pub fn run_daemon(
    service: &HubService,
    opts: DaemonOptions,
    shutdown: Option<Arc<AtomicBool>>,
) -> Result<()> {
    let poll_secs = opts
        .poll_interval_secs
        .unwrap_or(service.config().hub.poll_interval_secs)
        .max(2);
    let debounce = Duration::from_millis(opts.debounce_ms.unwrap_or(700).max(100));
    let stop_flag = shutdown.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));

    let _ = service.list(ListFilter {
        session: opts.session.clone(),
        engine: None,
        state: None,
        include_shell: true,
        ..Default::default()
    });
    let _ = service.list_or_process_approvals(ApprovalsRequest {
        session: opts.session.clone(),
        auto_approve: service.config().hub.approval.auto_approve_safe,
        wake_coordinator: None,
    });

    if opts.max_cycles == Some(1) {
        return Ok(());
    }

    let (tx, rx) = mpsc::channel::<String>();
    let rex_bin = service.rex_client().rex_bin().clone();
    let session_arg = opts.session.clone();
    let reader_stop = Arc::clone(&stop_flag);
    let restricted=super::scope::Scope::load()?.is_restricted();

    let event_thread = thread::spawn(move || {
        while !reader_stop.load(Ordering::Relaxed) {
            if restricted {
                thread::sleep(Duration::from_millis(250));
                continue;
            }
            let mut cmd = Command::new(&rex_bin);
            cmd.args(["events", "--json"]);
            if let Some(ref s) = session_arg {
                cmd.args(["-s", s]);
            }
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());

            let Ok(mut child) = cmd.spawn() else {
                thread::sleep(Duration::from_secs(3));
                continue;
            };
            if let Some(stdout) = child.stdout.take() {
                let reader = BufReader::new(stdout);
                for line in reader.lines() {
                    if reader_stop.load(Ordering::Relaxed) {
                        let _ = child.kill();
                        break;
                    }
                    match line {
                        Ok(l) if !l.trim().is_empty() => {
                            if tx.send(l).is_err() {
                                let _ = child.kill();
                                return;
                            }
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            }
            let _ = child.wait();
            if !reader_stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_secs(2));
            }
        }
    });

    let mut cycles = 1usize;
    let mut last_refresh = Instant::now();
    let poll_interval = Duration::from_secs(poll_secs);

    while !stop_flag.load(Ordering::Relaxed) {
        if let Some(max) = opts.max_cycles
            && cycles >= max
        {
            break;
        }

        let remaining = poll_interval.saturating_sub(last_refresh.elapsed());
        match rx.recv_timeout(remaining.max(Duration::from_millis(200))) {
            Ok(first_line) => {
                let mut raw_events = vec![first_line];
                let drain_until = Instant::now() + debounce;
                while let Ok(more) =
                    rx.recv_timeout(drain_until.saturating_duration_since(Instant::now()))
                {
                    raw_events.push(more);
                    if raw_events.len() >= 64 {
                        break;
                    }
                }
                if let Ok(store) = service.open_store() {
                    for line in raw_events.iter().take(4) {
                        if let Ok(val) = serde_json::from_str::<Value>(line) {
                            let ev = HubEvent {
                                id: 0,
                                timestamp: Utc::now().to_rfc3339(),
                                event_type: "rex_event".to_string(),
                                session_id: val
                                    .get("session_id")
                                    .and_then(Value::as_str)
                                    .map(ToString::to_string),
                                block_id: val
                                    .get("block_id")
                                    .and_then(Value::as_str)
                                    .map(ToString::to_string),
                                label: None,
                                old_state: None,
                                new_state: None,
                                payload: val,
                            };
                            let _ = store.record_event(&ev);
                        }
                    }
                }
                let _ = service.list(ListFilter {
                    session: opts.session.clone(),
                    engine: None,
                    state: None,
                    include_shell: true,
                    ..Default::default()
                });
                let _ = service.list_or_process_approvals(ApprovalsRequest {
                    session: opts.session.clone(),
                    auto_approve: service.config().hub.approval.auto_approve_safe,
                    wake_coordinator: None,
                });
                last_refresh = Instant::now();
                cycles += 1;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if last_refresh.elapsed() >= poll_interval {
                    let _ = service.list(ListFilter {
                        session: opts.session.clone(),
                        engine: None,
                        state: None,
                        include_shell: true,
                        ..Default::default()
                    });
                    let _ = service.list_or_process_approvals(ApprovalsRequest {
                        session: opts.session.clone(),
                        auto_approve: service.config().hub.approval.auto_approve_safe,
                        wake_coordinator: None,
                    });
                    last_refresh = Instant::now();
                    cycles += 1;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    stop_flag.store(true, Ordering::Relaxed);
    let _ = event_thread.join();
    Ok(())
}

/// Wait until any target conversation reaches a desired state (`idle` / `awaiting_approval` / `error`)
/// or a new user intervention arrives, using `rex events --json` wakeup + fallback polling.
pub fn wait_for_events(service: &HubService, req: &WaitEventsRequest) -> Result<WaitEventsResult> {
    let start = Instant::now();
    let timeout = Duration::from_secs(req.timeout_secs.max(1));
    let poll_interval = Duration::from_millis(1500);
    let deadline = start + timeout;

    let mut desired_states: HashSet<ConversationState> = HashSet::new();
    for s in &req.states {
        if let Ok(st) = ConversationState::from_str(s) {
            desired_states.insert(st);
        }
    }
    if desired_states.is_empty() {
        desired_states.insert(ConversationState::Idle);
        desired_states.insert(ConversationState::AwaitingApproval);
        desired_states.insert(ConversationState::Error);
    }

    let consumer = if req.consumer.trim().is_empty() {
        "wait_events".to_string()
    } else {
        req.consumer.clone()
    };

    let stop = Arc::new(AtomicBool::new(false));
    let (wake_tx, wake_rx) = mpsc::channel::<()>();
    let rex_bin = service.rex_client().rex_bin().clone();
    let stop_clone = Arc::clone(&stop);
    let restricted=super::scope::Scope::load()?.is_restricted();
    let _listener = thread::spawn(move || {
        if restricted {
            while !stop_clone.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(250));
            }
            return;
        }
        let mut cmd = Command::new(&rex_bin);
        cmd.args(["events", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Ok(mut child) = cmd.spawn() {
            if let Some(stdout) = child.stdout.take() {
                let reader = BufReader::new(stdout);
                for line in reader.lines() {
                    if stop_clone.load(Ordering::Relaxed) {
                        let _ = child.kill();
                        break;
                    }
                    if line.is_err() {
                        break;
                    }
                    let _ = wake_tx.send(());
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    });

    let mut prev_states: HashMap<String, ConversationState> = HashMap::new();
    let mut first_pass = true;

    let result = loop {
        let list_resp = service.list(ListFilter {
            session: None,
            engine: None,
            state: None,
            include_shell: false,
            ..Default::default()
        })?;

        let watched: Vec<ConversationSummary> = list_resp
            .conversations
            .into_iter()
            .filter(|c| matches_target_filter(c, &req.targets))
            .collect();

        let mut state_changes = Vec::new();
        let mut matched = Vec::new();

        for conv in &watched {
            let prev = prev_states.get(&conv.block_id).copied();
            let transitioned = prev.map(|p| p != conv.state).unwrap_or(false);
            if transitioned {
                state_changes.push(HubEvent {
                    id: 0,
                    timestamp: Utc::now().to_rfc3339(),
                    event_type: "state_changed".to_string(),
                    session_id: Some(conv.session_id.clone()),
                    block_id: Some(conv.block_id.clone()),
                    label: Some(conv.label.clone()),
                    old_state: prev.map(|p| p.as_str().to_string()),
                    new_state: Some(conv.state.as_str().to_string()),
                    payload: serde_json::json!({ "reason": conv.state_reason }),
                });
            }

            if desired_states.contains(&conv.state) {
                let immediate_match = if !req.targets.is_empty() {
                    true
                } else {
                    !first_pass && transitioned
                        || matches!(
                            conv.state,
                            ConversationState::AwaitingApproval | ConversationState::Error
                        )
                };
                if immediate_match {
                    matched.push(conv.clone());
                }
            }
            prev_states.insert(conv.block_id.clone(), conv.state);
        }

        let mut new_interventions = Vec::new();
        let mut gaps=Vec::new();
        let mut has_more=false;
        if req.include_interventions {
            let iv = service.user_interventions(InterventionsRequest {
                consumer: consumer.clone(),
                session: None,
                since: None,
                limit: None,
                advance_cursor: false,
            })?;
            new_interventions = iv.interventions;
            gaps=iv.gaps;
            has_more=iv.has_more;
        }

        if !matched.is_empty() || !new_interventions.is_empty() || !gaps.is_empty() || has_more {
            break WaitEventsResult {
                gaps,
                has_more,
                timed_out: false,
                elapsed_ms: start.elapsed().as_millis() as u64,
                matched_conversations: matched,
                state_changes,
                new_interventions,
            };
        }

        first_pass = false;
        let now = Instant::now();
        if now >= deadline {
            break WaitEventsResult {
                gaps,
                has_more,
                timed_out: true,
                elapsed_ms: start.elapsed().as_millis() as u64,
                matched_conversations: Vec::new(),
                state_changes,
                new_interventions: Vec::new(),
            };
        }

        let wait_for = poll_interval.min(deadline - now);
        let _ = wake_rx.recv_timeout(wait_for);
        while wake_rx.try_recv().is_ok() {}
    };

    stop.store(true, Ordering::Relaxed);
    Ok(result)
}

fn matches_target_filter(conv: &ConversationSummary, targets: &[String]) -> bool {
    if targets.is_empty() {
        return true;
    }
    targets.iter().any(|t| {
        let t = t.trim();
        conv.label == t
            || conv.block_id == t
            || conv.window_label == t
            || (t.len() >= 6 && conv.block_id.ends_with(t))
    })
}
