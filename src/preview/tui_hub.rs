use crate::config::{Config, PreviewMode};
use crate::hub::{
    ConversationState, ConversationSummary, DashboardSnapshot, Engine, HistoryEntry,
    HistoryResumeRequest, HistorySearchRequest, HistorySearchResponse, HubService, HubStore,
    InspectDepth, InspectRequest, InspectResponse, OrchGate, RunSummary, SafetyVerdict,
    StateCounts, TriageBucket, TriageCounts,
};
use crate::preview::tui_md::{
    ExternalOpenAction, SyncTerm, format_footer_bar, resolve_external_open, truncate_display,
};
use crate::preview::{
    PreviewOpenOptions, open_diff_review_with_opts, open_hub_dashboard_with_opts,
};
use crate::rex_client::RexClient;
use anyhow::Result;
use chrono::Local;
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, List, ListItem, ListState, Paragraph, Scrollbar,
    ScrollbarOrientation, ScrollbarState, Wrap,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveView {
    Triage,
    History,
}

#[derive(Debug, Clone)]
pub enum TriageRow<'a> {
    Header {
        bucket: TriageBucket,
        count: usize,
        collapsed: bool,
    },
    Item(&'a ConversationSummary),
}

enum BgUpdate {
    Snapshot(Result<DashboardSnapshot>),
    Detail {
        block_id: String,
        result: Result<InspectResponse>,
    },
    History(Result<HistorySearchResponse>),
}

/// Interactive embedded Orca 4-state triage Hub TUI (`rexkit embed-view hub`) powered by `ratatui`.
pub fn run_embed_hub(session: Option<String>, cfg: Config) -> Result<()> {
    run_embed_hub_with_view(session, false, cfg)
}

/// Interactive embedded Hub TUI with option to start directly in FTS5 History Search mode.
pub fn run_embed_hub_with_view(
    session: Option<String>,
    start_history: bool,
    cfg: Config,
) -> Result<()> {
    let mut term = SyncTerm::enter()?;

    let (tx, rx) = mpsc::channel::<BgUpdate>();
    let mut view = if start_history {
        ActiveView::History
    } else {
        ActiveView::Triage
    };

    // Triage state: load last SQLite cached snapshot immediately (<5ms) for instant first frame
    let mut snapshot: Option<DashboardSnapshot> = if start_history {
        None
    } else {
        load_cached_dashboard_snapshot(&cfg)
    };
    let mut is_refreshing = true;
    let mut details: HashMap<String, InspectResponse> = HashMap::new();
    let mut loading_details: HashSet<String> = HashSet::new();
    let mut selected_item_idx: usize = 0;
    let mut show_idle = false; // Idle collapsed by default; toggle with `i`
    let mut status_msg = if start_history {
        "正在索引历史会话...".to_string()
    } else if snapshot.is_some() {
        "已秒开缓存快照 · 刷新中…".to_string()
    } else {
        "刷新中…".to_string()
    };
    let mut last_refresh = Instant::now();
    let refresh_interval = Duration::from_secs(cfg.hub.poll_interval_secs.max(5));

    // History FTS5 search state
    let mut history_query = String::new();
    let mut history_editing = start_history;
    let mut history_results: Vec<HistoryEntry> = Vec::new();
    let mut history_indexed_total: usize = 0;
    let mut history_selected: usize = 0;

    // Render first frame immediately before spawning background live refresh
    term.draw_sync(|f| {
        render_current_ui(
            f,
            view,
            snapshot.as_ref(),
            session.as_deref(),
            show_idle,
            selected_item_idx,
            &details,
            &loading_details,
            is_refreshing,
            &history_query,
            history_editing,
            &history_results,
            history_indexed_total,
            history_selected,
            &status_msg,
        );
    })?;

    spawn_snapshot_fetch(cfg.clone(), tx.clone());
    if start_history {
        spawn_history_search(cfg.clone(), String::new(), true, tx.clone());
    } else if let Some(first) =
        visible_triage_items(snapshot.as_ref(), session.as_deref(), show_idle).first()
    {
        maybe_fetch_detail(
            &cfg,
            &first.session_id,
            &first.block_id,
            &details,
            &mut loading_details,
            &tx,
        );
    }

    loop {
        let mut dirty = false;

        while let Ok(msg) = rx.try_recv() {
            dirty = true;
            match msg {
                BgUpdate::Snapshot(Ok(snap)) => {
                    is_refreshing = false;
                    status_msg = format!(
                        "已更新 {} · 需处理:{} 运行:{} 完成:{} 空闲:{}",
                        Local::now().format("%H:%M:%S"),
                        snap.triage_counts.needs_you,
                        snap.triage_counts.working,
                        snap.triage_counts.done,
                        snap.triage_counts.idle
                    );
                    snapshot = Some(snap);
                    last_refresh = Instant::now();
                    let visible =
                        visible_triage_items(snapshot.as_ref(), session.as_deref(), show_idle);
                    if !visible.is_empty() {
                        selected_item_idx = selected_item_idx.min(visible.len() - 1);
                        let item = visible[selected_item_idx];
                        maybe_fetch_detail(
                            &cfg,
                            &item.session_id,
                            &item.block_id,
                            &details,
                            &mut loading_details,
                            &tx,
                        );
                    } else {
                        selected_item_idx = 0;
                    }
                }
                BgUpdate::Snapshot(Err(err)) => {
                    is_refreshing = false;
                    status_msg = format!("拉取失败: {err}");
                    last_refresh = Instant::now();
                }
                BgUpdate::Detail { block_id, result } => {
                    loading_details.remove(&block_id);
                    if let Ok(resp) = result {
                        details.insert(block_id, resp);
                    }
                }
                BgUpdate::History(Ok(resp)) => {
                    history_indexed_total = resp.indexed_total;
                    history_results = resp.results;
                    history_selected = history_selected.min(history_results.len().saturating_sub(1));
                    status_msg = format!(
                        "历史检索命中 {} 条（共索引 {} 条）",
                        history_results.len(),
                        history_indexed_total
                    );
                }
                BgUpdate::History(Err(err)) => {
                    status_msg = format!("历史检索失败: {err}");
                }
            }
        }

        if view == ActiveView::Triage && !is_refreshing && last_refresh.elapsed() >= refresh_interval
        {
            is_refreshing = true;
            last_refresh = Instant::now();
            spawn_snapshot_fetch(cfg.clone(), tx.clone());
        }

        if dirty {
            term.draw_sync(|f| {
                render_current_ui(
                    f,
                    view,
                    snapshot.as_ref(),
                    session.as_deref(),
                    show_idle,
                    selected_item_idx,
                    &details,
                    &loading_details,
                    is_refreshing,
                    &history_query,
                    history_editing,
                    &history_results,
                    history_indexed_total,
                    history_selected,
                    &status_msg,
                );
            })?;
        }

        if !event::poll(Duration::from_millis(80))? {
            continue;
        }

        match event::read()? {
            Event::Resize(_, _) => {}
            Event::Mouse(me) => match (view, me.kind) {
                (ActiveView::Triage, MouseEventKind::ScrollDown) => {
                    let visible =
                        visible_triage_items(snapshot.as_ref(), session.as_deref(), show_idle);
                    if !visible.is_empty() {
                        selected_item_idx = (selected_item_idx + 1).min(visible.len() - 1);
                        let item = visible[selected_item_idx];
                        maybe_fetch_detail(
                            &cfg,
                            &item.session_id,
                            &item.block_id,
                            &details,
                            &mut loading_details,
                            &tx,
                        );
                    }
                }
                (ActiveView::Triage, MouseEventKind::ScrollUp) => {
                    let visible =
                        visible_triage_items(snapshot.as_ref(), session.as_deref(), show_idle);
                    if !visible.is_empty() {
                        selected_item_idx = selected_item_idx.saturating_sub(1);
                        let item = visible[selected_item_idx];
                        maybe_fetch_detail(
                            &cfg,
                            &item.session_id,
                            &item.block_id,
                            &details,
                            &mut loading_details,
                            &tx,
                        );
                    }
                }
                (ActiveView::History, MouseEventKind::ScrollDown)
                    if !history_results.is_empty() =>
                {
                    history_selected = (history_selected + 1).min(history_results.len() - 1);
                }
                (ActiveView::History, MouseEventKind::ScrollUp)
                    if !history_results.is_empty() =>
                {
                    history_selected = history_selected.saturating_sub(1);
                }
                _ => continue,
            },
            Event::Key(KeyEvent {
                code,
                modifiers,
                kind: KeyEventKind::Press,
                ..
            }) => {
                if modifiers.contains(KeyModifiers::CONTROL) && code == KeyCode::Char('c') {
                    break;
                }

                if view == ActiveView::History && history_editing {
                    match code {
                        KeyCode::Esc => {
                            history_editing = false;
                        }
                        KeyCode::Enter => {
                            history_editing = false;
                            status_msg = format!("正在检索 \"{}\"...", history_query);
                            spawn_history_search(
                                cfg.clone(),
                                history_query.clone(),
                                false,
                                tx.clone(),
                            );
                        }
                        KeyCode::Backspace => {
                            history_query.pop();
                        }
                        KeyCode::Char(c) => {
                            history_query.push(c);
                        }
                        _ => continue,
                    }
                } else if view == ActiveView::History {
                    match code {
                        KeyCode::Char('q') => break,
                        KeyCode::Esc | KeyCode::Char('h') => {
                            if start_history && code == KeyCode::Esc {
                                break;
                            }
                            view = ActiveView::Triage;
                        }
                        KeyCode::Char('/') => {
                            history_editing = true;
                        }
                        KeyCode::Char('j') | KeyCode::Down if !history_results.is_empty() => {
                            history_selected = (history_selected + 1).min(history_results.len() - 1);
                        }
                        KeyCode::Char('k') | KeyCode::Up if !history_results.is_empty() => {
                            history_selected = history_selected.saturating_sub(1);
                        }
                        KeyCode::Char('r') | KeyCode::Char('R') => {
                            status_msg = "正在刷新全引擎历史 FTS5 索引...".into();
                            spawn_history_search(
                                cfg.clone(),
                                history_query.clone(),
                                true,
                                tx.clone(),
                            );
                        }
                        KeyCode::Enter | KeyCode::Char('S') => {
                            if let Some(entry) = history_results.get(history_selected) {
                                let in_split = code == KeyCode::Char('S');
                                match HubService::new(cfg.clone()).and_then(|svc| {
                                    svc.history_resume(HistoryResumeRequest {
                                        session_id: entry.session_id.clone(),
                                        in_split,
                                        target_session: session.clone(),
                                    })
                                }) {
                                    Ok(_) => {
                                        status_msg = format!(
                                            "已在 Rex 恢复 {} 会话 {}",
                                            entry.engine,
                                            truncate_display(&entry.session_id, 16)
                                        );
                                    }
                                    Err(err) => status_msg = format!("恢复失败: {err}"),
                                }
                            }
                        }
                        _ => continue,
                    }
                } else {
                    let visible =
                        visible_triage_items(snapshot.as_ref(), session.as_deref(), show_idle);
                    match code {
                        KeyCode::Char('q') | KeyCode::Esc => break,
                        KeyCode::Char('j') | KeyCode::Down => {
                            if !visible.is_empty() {
                                selected_item_idx = (selected_item_idx + 1).min(visible.len() - 1);
                                let item = visible[selected_item_idx];
                                maybe_fetch_detail(
                                    &cfg,
                                    &item.session_id,
                                    &item.block_id,
                                    &details,
                                    &mut loading_details,
                                    &tx,
                                );
                            }
                        }
                        KeyCode::Char('k') | KeyCode::Up => {
                            if !visible.is_empty() {
                                selected_item_idx = selected_item_idx.saturating_sub(1);
                                let item = visible[selected_item_idx];
                                maybe_fetch_detail(
                                    &cfg,
                                    &item.session_id,
                                    &item.block_id,
                                    &details,
                                    &mut loading_details,
                                    &tx,
                                );
                            }
                        }
                        KeyCode::Char('i') => {
                            show_idle = !show_idle;
                            let next_vis = visible_triage_items(
                                snapshot.as_ref(),
                                session.as_deref(),
                                show_idle,
                            );
                            selected_item_idx =
                                selected_item_idx.min(next_vis.len().saturating_sub(1));
                            status_msg = if show_idle {
                                "已展开空闲 (Idle) 对话".into()
                            } else {
                                "已折叠空闲 (Idle) 对话".into()
                            };
                        }
                        KeyCode::Char('h') => {
                            view = ActiveView::History;
                            if history_results.is_empty() {
                                status_msg = "正在检索全引擎历史会话...".into();
                                spawn_history_search(
                                    cfg.clone(),
                                    history_query.clone(),
                                    true,
                                    tx.clone(),
                                );
                            }
                        }
                        KeyCode::Char('d') => {
                            if let Some(item) = visible.get(selected_item_idx) {
                                if let Some(ref cwd) = item.cwd {
                                    let opts = PreviewOpenOptions {
                                        mode: Some(PreviewMode::Window),
                                        session_id: Some(item.session_id.clone()),
                                        block_id: Some(item.block_id.clone()),
                                        ..Default::default()
                                    };
                                    match open_diff_review_with_opts(
                                        &PathBuf::from(cwd),
                                        None,
                                        Some(&item.label),
                                        opts,
                                        &cfg,
                                    ) {
                                        Ok(_) => {
                                            status_msg =
                                                format!("已打开 {} 的 Diff 审阅视图", item.label);
                                        }
                                        Err(err) => status_msg = format!("打开 Diff 失败: {err}"),
                                    }
                                } else {
                                    status_msg = "当前对话无有效工作目录".into();
                                }
                            }
                        }
                        KeyCode::Char('r') => {
                            // Keep existing cached details visible while refreshing to avoid blank flashes
                            loading_details.clear();
                            is_refreshing = true;
                            status_msg = "刷新中…".into();
                            last_refresh = Instant::now();
                            spawn_snapshot_fetch(cfg.clone(), tx.clone());
                            if let Some(item) = visible.get(selected_item_idx) {
                                force_fetch_detail(
                                    &cfg,
                                    &item.session_id,
                                    &item.block_id,
                                    &mut loading_details,
                                    &tx,
                                );
                            }
                        }
                        KeyCode::Enter => {
                            if let Some(item) = visible.get(selected_item_idx) {
                                match RexClient::new().focus_block(&item.session_id, &item.block_id)
                                {
                                    Ok(()) => status_msg = format!("已跳转到 {}", item.label),
                                    Err(err) => status_msg = format!("跳转失败: {err}"),
                                }
                            }
                        }
                        KeyCode::Char('w') => {
                            let opts = PreviewOpenOptions {
                                mode: Some(PreviewMode::Window),
                                ..Default::default()
                            };
                            match resolve_external_open(
                                open_hub_dashboard_with_opts(opts, &cfg),
                                "独立窗口打开失败",
                            ) {
                                ExternalOpenAction::CloseSidebar => break,
                                ExternalOpenAction::KeepOpenWithError(msg) => status_msg = msg,
                            }
                        }
                        _ => continue,
                    }
                }
            }
            _ => continue,
        }

        term.draw_sync(|f| {
            render_current_ui(
                f,
                view,
                snapshot.as_ref(),
                session.as_deref(),
                show_idle,
                selected_item_idx,
                &details,
                &loading_details,
                is_refreshing,
                &history_query,
                history_editing,
                &history_results,
                history_indexed_total,
                history_selected,
                &status_msg,
            );
        })?;
    }

    Ok(())
}

/// Build an instant initial `DashboardSnapshot` strictly from local SQLite (`hub.db`)
/// with zero Rex subprocess or `.jsonl` I/O so the TUI opens in < 10ms.
fn load_cached_dashboard_snapshot(cfg: &Config) -> Option<DashboardSnapshot> {
    let store = HubStore::open(&Config::hub_db_path()).ok()?;
    let conversations = store.list_cached_conversations().ok()?;
    if conversations.is_empty() {
        return None;
    }
    let (runs_summary, open_gates) = HubService::new(cfg.clone())
        .ok()
        .map(|svc| {
            (
                svc.run_list().unwrap_or_default(),
                svc.gate_list(None, true).unwrap_or_default(),
            )
        })
        .unwrap_or_default();
    Some(build_snapshot_from_cached_conversations(
        conversations,
        runs_summary,
        open_gates,
    ))
}

pub(crate) fn build_snapshot_from_cached_conversations(
    mut conversations: Vec<ConversationSummary>,
    runs_summary: Vec<RunSummary>,
    open_gates: Vec<OrchGate>,
) -> DashboardSnapshot {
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

    DashboardSnapshot {
        generated_at: chrono::Utc::now().to_rfc3339(),
        total: conversations.len(),
        counts,
        triage_counts,
        by_engine,
        conversations,
        awaiting_approval,
        errors,
        recent_interventions: Vec::new(),
        recent_events: Vec::new(),
        runs_summary,
        open_gates,
    }
}

fn spawn_snapshot_fetch(cfg: Config, tx: mpsc::Sender<BgUpdate>) {
    thread::spawn(move || {
        let res = HubService::new(cfg).and_then(|svc| svc.dashboard_snapshot());
        let _ = tx.send(BgUpdate::Snapshot(res));
    });
}

fn spawn_history_search(cfg: Config, query: String, refresh: bool, tx: mpsc::Sender<BgUpdate>) {
    thread::spawn(move || {
        let res = HubService::new(cfg).and_then(|svc| {
            svc.history_search(HistorySearchRequest {
                query,
                agent: None,
                repo_filter: None,
                limit: Some(50),
                refresh,
            })
        });
        let _ = tx.send(BgUpdate::History(res));
    });
}

fn maybe_fetch_detail(
    cfg: &Config,
    session_id: &str,
    block_id: &str,
    details: &HashMap<String, InspectResponse>,
    loading: &mut HashSet<String>,
    tx: &mpsc::Sender<BgUpdate>,
) {
    if details.contains_key(block_id) || loading.contains(block_id) {
        return;
    }
    force_fetch_detail(cfg, session_id, block_id, loading, tx);
}

fn force_fetch_detail(
    cfg: &Config,
    session_id: &str,
    block_id: &str,
    loading: &mut HashSet<String>,
    tx: &mpsc::Sender<BgUpdate>,
) {
    loading.insert(block_id.to_string());
    let cfg = cfg.clone();
    let sid = session_id.to_string();
    let bid = block_id.to_string();
    let tx = tx.clone();
    thread::spawn(move || {
        let res = HubService::new(cfg).and_then(|svc| {
            svc.inspect(InspectRequest {
                target: bid.clone(),
                session: Some(sid),
                host: None,
                depth: InspectDepth::Summary,
                turns: Some(4),
            })
        });
        let _ = tx.send(BgUpdate::Detail {
            block_id: bid,
            result: res,
        });
    });
}

/// Build the grouped Orca 4-state triage row sequence (`NeedsYou -> Working -> Done -> Idle`),
/// collapsing `Idle` items behind their header unless `show_idle` is true.
pub fn build_triage_rows<'a>(
    conversations: &'a [ConversationSummary],
    session_filter: Option<&str>,
    show_idle: bool,
) -> Vec<TriageRow<'a>> {
    let filtered: Vec<&ConversationSummary> = conversations
        .iter()
        .filter(|c| match session_filter {
            Some(sf) if !sf.is_empty() => c.session_id == sf || c.session_label == sf,
            _ => true,
        })
        .collect();

    let buckets = [
        TriageBucket::NeedsYou,
        TriageBucket::Working,
        TriageBucket::Done,
        TriageBucket::Idle,
    ];

    let mut rows = Vec::new();
    for bucket in buckets {
        let items: Vec<&ConversationSummary> = filtered
            .iter()
            .copied()
            .filter(|c| c.triage == bucket)
            .collect();
        if items.is_empty() {
            continue;
        }
        let collapsed = bucket == TriageBucket::Idle && !show_idle;
        rows.push(TriageRow::Header {
            bucket,
            count: items.len(),
            collapsed,
        });
        if !collapsed {
            for item in items {
                rows.push(TriageRow::Item(item));
            }
        }
    }
    rows
}

pub fn visible_triage_items<'a>(
    snapshot: Option<&'a DashboardSnapshot>,
    session_filter: Option<&str>,
    show_idle: bool,
) -> Vec<&'a ConversationSummary> {
    let Some(snap) = snapshot else {
        return Vec::new();
    };
    build_triage_rows(&snap.conversations, session_filter, show_idle)
        .into_iter()
        .filter_map(|r| match r {
            TriageRow::Item(c) => Some(c),
            TriageRow::Header { .. } => None,
        })
        .collect()
}

pub fn short_block_suffix(block_id: &str) -> &str {
    let stripped = block_id.strip_prefix("block:").unwrap_or(block_id);
    if stripped.len() > 8 {
        &stripped[stripped.len() - 8..]
    } else {
        stripped
    }
}

#[allow(clippy::too_many_arguments)]
fn render_current_ui(
    f: &mut Frame<'_>,
    view: ActiveView,
    snapshot: Option<&DashboardSnapshot>,
    session_filter: Option<&str>,
    show_idle: bool,
    selected_item_idx: usize,
    details: &HashMap<String, InspectResponse>,
    loading_details: &HashSet<String>,
    is_refreshing: bool,
    history_query: &str,
    history_editing: bool,
    history_results: &[HistoryEntry],
    history_indexed_total: usize,
    history_selected: usize,
    status_msg: &str,
) {
    match view {
        ActiveView::Triage => render_triage_ui(
            f,
            snapshot,
            session_filter,
            show_idle,
            selected_item_idx,
            details,
            loading_details,
            is_refreshing,
            status_msg,
        ),
        ActiveView::History => render_history_ui(
            f,
            history_query,
            history_editing,
            history_results,
            history_indexed_total,
            history_selected,
            status_msg,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn render_triage_ui(
    f: &mut Frame<'_>,
    snapshot: Option<&DashboardSnapshot>,
    session_filter: Option<&str>,
    show_idle: bool,
    selected_item_idx: usize,
    details: &HashMap<String, InspectResponse>,
    loading_details: &HashSet<String>,
    is_refreshing: bool,
    status_msg: &str,
) {
    let area = f.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(4),
            Constraint::Length(1),
        ])
        .split(area);

    // Header bar
    let refresh_tag = if is_refreshing { " · 刷新中…" } else { "" };
    let counts_str = if let Some(s) = snapshot {
        let idle_flag = if show_idle { "展开" } else { "折叠" };
        format!(
            "◎ Rex Hub 四态分诊  需我处理:{}  运行中:{}  已完成:{}  空闲:{}({})  Runs:{}  Gates:{}{}",
            s.triage_counts.needs_you,
            s.triage_counts.working,
            s.triage_counts.done,
            s.triage_counts.idle,
            idle_flag,
            s.runs_summary.len(),
            s.open_gates.len(),
            refresh_tag
        )
    } else {
        "◎ Rex Hub 四态分诊  刷新中…".into()
    };
    f.render_widget(
        Paragraph::new(format_footer_bar(&counts_str, "", area.width as usize)).style(
            Style::default()
                .bg(Color::Rgb(28, 31, 42))
                .fg(Color::Rgb(235, 240, 255))
                .add_modifier(Modifier::BOLD),
        ),
        chunks[0],
    );

    let triage_rows = snapshot
        .map(|s| build_triage_rows(&s.conversations, session_filter, show_idle))
        .unwrap_or_default();
    let visible_items: Vec<&ConversationSummary> = triage_rows
        .iter()
        .filter_map(|r| match r {
            TriageRow::Item(c) => Some(*c),
            TriageRow::Header { .. } => None,
        })
        .collect();
    let selected_item = visible_items.get(selected_item_idx).copied();
    let selected_block_id = selected_item.map(|c| c.block_id.as_str());

    let body_chunks = if area.width >= 94 {
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(48), Constraint::Percentage(52)])
            .split(chunks[1])
    } else {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(48), Constraint::Percentage(52)])
            .split(chunks[1])
    };

    // Left/Top Pane: Grouped Triage List
    let list_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Rgb(88, 130, 200)))
        .title(" 对话分诊 ");

    if triage_rows.is_empty() {
        f.render_widget(
            Paragraph::new(Line::styled(
                " 暂无活跃对话（按 h 搜索历史会话）",
                Style::default().fg(Color::Rgb(130, 136, 155)),
            ))
            .block(list_block),
            body_chunks[0],
        );
    } else {
        let mut selected_list_row: Option<usize> = None;
        let list_items: Vec<ListItem<'static>> = triage_rows
            .iter()
            .enumerate()
            .map(|(idx, row)| match row {
                TriageRow::Header {
                    bucket,
                    count,
                    collapsed,
                } => {
                    let (label, color) = triage_bucket_style(*bucket);
                    let arrow = if *collapsed { "▸" } else { "▾" };
                    let hint = if *collapsed { "  (按 i 展开)" } else { "" };
                    ListItem::new(Line::styled(
                        format!("{arrow} {label} ({count}){hint}"),
                        Style::default()
                            .bg(Color::Rgb(22, 24, 32))
                            .fg(color)
                            .add_modifier(Modifier::BOLD),
                    ))
                }
                TriageRow::Item(item) => {
                    let is_sel = selected_block_id == Some(item.block_id.as_str());
                    if is_sel {
                        selected_list_row = Some(idx);
                    }
                    let (lamp_color, _) = state_style(item.state);
                    let (eng_tag, eng_color) = engine_badge(item.engine);
                    let mut spans = vec![
                        Span::styled(
                            if is_sel { "▸" } else { " " },
                            Style::default().fg(Color::Rgb(137, 180, 250)),
                        ),
                        Span::styled("● ", Style::default().fg(lamp_color)),
                        Span::styled(
                            format!("{eng_tag:<6} "),
                            Style::default().fg(eng_color).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            item.label.clone(),
                            if is_sel {
                                Style::default()
                                    .fg(Color::Rgb(245, 247, 255))
                                    .add_modifier(Modifier::BOLD)
                            } else {
                                Style::default().fg(Color::Rgb(220, 224, 238))
                            },
                        ),
                    ];
                    if let Some(br) = item.git.as_ref().and_then(|g| g.branch.as_deref()) {
                        spans.push(Span::styled(
                            format!(" ({br})"),
                            Style::default().fg(Color::Rgb(120, 130, 152)),
                        ));
                    }
                    for (txt, col) in build_item_badges(item) {
                        spans.push(Span::styled(format!(" {txt}"), Style::default().fg(col)));
                    }
                    ListItem::new(Line::from(spans))
                }
            })
            .collect();

        let mut list_state = ListState::default();
        list_state.select(selected_list_row);

        let list = List::new(list_items)
            .block(list_block)
            .highlight_style(Style::default().bg(Color::Rgb(42, 56, 84)));
        f.render_stateful_widget(list, body_chunks[0], &mut list_state);

        if triage_rows.len() > body_chunks[0].height.saturating_sub(2) as usize {
            let mut sb = ScrollbarState::new(triage_rows.len())
                .position(selected_list_row.unwrap_or(0));
            f.render_stateful_widget(
                Scrollbar::new(ScrollbarOrientation::VerticalRight)
                    .thumb_style(Style::default().fg(Color::Rgb(90, 120, 180))),
                body_chunks[0],
                &mut sb,
            );
        }
    }

    // Right/Bottom Pane: Selected Conversation Detail
    let is_loading_detail = selected_item
        .map(|it| loading_details.contains(&it.block_id))
        .unwrap_or(false);
    let detail_lines = build_detail_lines(
        snapshot,
        selected_item,
        selected_item.and_then(|it| details.get(&it.block_id)),
        is_loading_detail,
    );
    let detail_title = if is_loading_detail {
        " 对话详情 (同步中…) "
    } else {
        " 对话详情 "
    };
    let detail_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Rgb(65, 70, 86)))
        .title(detail_title);
    f.render_widget(
        Paragraph::new(detail_lines)
            .block(detail_block)
            .wrap(Wrap { trim: false }),
        body_chunks[1],
    );

    // Footer bar
    let keys = "[j/k] 选  [Enter] 跳Rex  [i] 空闲折叠  [h] 历史搜索  [d] Diff  [r] 刷新  [w] 独立窗口  [q] 关";
    f.render_widget(
        Paragraph::new(format_footer_bar(keys, status_msg, area.width as usize)).style(
            Style::default()
                .bg(Color::Rgb(24, 26, 34))
                .fg(Color::Rgb(166, 173, 200)),
        ),
        chunks[2],
    );
}

fn build_detail_lines(
    snapshot: Option<&DashboardSnapshot>,
    item: Option<&ConversationSummary>,
    detail: Option<&InspectResponse>,
    is_loading_detail: bool,
) -> Vec<Line<'static>> {
    let Some(conv) = item else {
        return vec![Line::styled(
            " 请在左侧选择一个对话",
            Style::default().fg(Color::Rgb(130, 136, 155)),
        )];
    };

    let mut lines: Vec<Line<'static>> = Vec::new();
    let (state_color, state_label) = state_style(conv.state);
    let (triage_label, _) = triage_bucket_style(conv.triage);

    lines.push(Line::styled(
        format!("{}  [{}]", conv.label, short_block_suffix(&conv.block_id)),
        Style::default()
            .fg(Color::Rgb(240, 244, 255))
            .add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::styled(
        format!(
            "● {} · {} · {} · {}",
            triage_label,
            state_label,
            conv.engine.as_str(),
            conv.session_label
        ),
        Style::default().fg(state_color).add_modifier(Modifier::BOLD),
    ));

    if let Some(ref model) = conv.model {
        lines.push(Line::styled(
            format!("模型: {model}"),
            Style::default().fg(Color::Rgb(166, 173, 200)),
        ));
    }
    if let Some(ref git) = conv.git {
        let br = git.branch.as_deref().unwrap_or("detached");
        let dirty = if git.dirty_count > 0 {
            format!(" *{}", git.dirty_count)
        } else {
            String::new()
        };
        let wt = if git.is_worktree { " [worktree]" } else { "" };
        lines.push(Line::styled(
            format!("Git:  {br}{dirty}{wt}"),
            Style::default().fg(Color::Rgb(137, 180, 250)),
        ));
    }
    if let Some(ref cwd) = conv.cwd {
        lines.push(Line::styled(
            format!("目录: {}", shorten_home(cwd)),
            Style::default().fg(Color::Rgb(140, 146, 165)),
        ));
    }

    // Pending Approval Command Summary (up to 2 lines) + Safety Verdict
    if let Some(ref ap) = conv.approval_prompt {
        let (badge_lbl, badge_col) = approval_safety_badge(&ap.safety);
        let head = match ap.title.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(t) => format!("待确认: {t}  {badge_lbl}"),
            None => format!("待确认命令  {badge_lbl}"),
        };
        lines.push(Line::styled(
            head,
            Style::default().fg(badge_col).add_modifier(Modifier::BOLD),
        ));
        let cmd_text = ap.command.trim();
        if !cmd_text.is_empty() {
            for cmd_line in cmd_text.lines().take(2) {
                lines.push(Line::styled(
                    format!("  $ {}", cmd_line.trim()),
                    Style::default().fg(Color::Rgb(245, 222, 179)),
                ));
            }
        }
        if let Some(ref reason) = ap.reason
            && !reason.trim().is_empty()
        {
            lines.push(Line::styled(
                format!("  原因: {}", reason.trim()),
                Style::default().fg(Color::Rgb(195, 175, 155)),
            ));
        }
    }

    // Orca Task / Checkpoint / Gates
    if conv.active_task_title.is_some() || conv.task_note.is_some() {
        let title = conv.active_task_title.as_deref().unwrap_or("");
        let tid = conv.active_task_id.as_deref().unwrap_or("");
        lines.push(Line::styled(
            format!("编排任务: {title} ({tid})"),
            Style::default()
                .fg(Color::Rgb(196, 167, 255))
                .add_modifier(Modifier::BOLD),
        ));
        if let Some(ref note) = conv.task_note {
            lines.push(Line::styled(
                format!("  注记: {note}"),
                Style::default().fg(Color::Rgb(215, 205, 245)),
            ));
        }
    }

    if let Some(ref cp) = conv.checkpoint {
        lines.push(Line::styled(
            format!("Checkpoint [{}]:", cp.card_status),
            Style::default()
                .fg(Color::Rgb(100, 210, 160))
                .add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::styled(
            format!("  {}", cp.comment),
            Style::default().fg(Color::Rgb(190, 235, 210)),
        ));
    }

    if let Some(snap) = snapshot {
        let related_gates: Vec<_> = snap
            .open_gates
            .iter()
            .filter(|g| {
                conv.active_task_id.as_deref().is_some()
                    && g.task_id.as_deref() == conv.active_task_id.as_deref()
            })
            .collect();
        if !related_gates.is_empty() {
            lines.push(Line::styled(
                "待决议 Gate:",
                Style::default()
                    .fg(Color::Rgb(240, 160, 32))
                    .add_modifier(Modifier::BOLD),
            ));
            for g in related_gates.into_iter().take(2) {
                lines.push(Line::styled(
                    format!("  ? [{}] {}", g.id, g.question),
                    Style::default().fg(Color::Rgb(250, 200, 120)),
                ));
            }
        }
    }

    lines.push(Line::styled(
        "────────────────────────────────────────",
        Style::default().fg(Color::Rgb(65, 70, 86)),
    ));

    if let Some(resp) = detail {
        if !resp.blockers.is_empty() || !resp.errors.is_empty() {
            lines.push(Line::styled(
                "卡点 / 报错:",
                Style::default()
                    .fg(Color::Rgb(248, 113, 113))
                    .add_modifier(Modifier::BOLD),
            ));
            for b in resp.blockers.iter().chain(resp.errors.iter()).take(3) {
                lines.push(Line::styled(
                    format!("  ! {b}"),
                    Style::default().fg(Color::Rgb(248, 160, 160)),
                ));
            }
        }
        if let Some(ref goal) = resp.current_goal {
            lines.push(Line::styled(
                "当前目标:",
                Style::default()
                    .fg(Color::Rgb(137, 180, 250))
                    .add_modifier(Modifier::BOLD),
            ));
            lines.push(Line::styled(
                format!("  {goal}"),
                Style::default().fg(Color::Rgb(215, 222, 238)),
            ));
        }
        if !resp.recent_user_messages.is_empty() {
            lines.push(Line::styled(
                "最近用户插话:",
                Style::default()
                    .fg(Color::Rgb(250, 179, 135))
                    .add_modifier(Modifier::BOLD),
            ));
            for msg in resp.recent_user_messages.iter().rev().take(3) {
                lines.push(Line::styled(
                    format!("  › {}", msg.text),
                    Style::default().fg(Color::Rgb(230, 224, 210)),
                ));
            }
        }
        if !resp.recent_assistant_conclusions.is_empty() {
            lines.push(Line::styled(
                "最新助手结论:",
                Style::default()
                    .fg(Color::Rgb(166, 227, 161))
                    .add_modifier(Modifier::BOLD),
            ));
            if let Some(last) = resp.recent_assistant_conclusions.last() {
                lines.push(Line::styled(
                    format!("  {}", last.text),
                    Style::default().fg(Color::Rgb(205, 214, 230)),
                ));
            }
        }
    } else {
        if let Some(ref u) = conv.last_user_message {
            lines.push(Line::styled(
                "最近用户插话:",
                Style::default()
                    .fg(Color::Rgb(250, 179, 135))
                    .add_modifier(Modifier::BOLD),
            ));
            lines.push(Line::styled(
                format!("  {u}"),
                Style::default().fg(Color::Rgb(230, 224, 210)),
            ));
        }
        if let Some(ref a) = conv.last_assistant_summary {
            lines.push(Line::styled(
                "最新结论:",
                Style::default()
                    .fg(Color::Rgb(166, 227, 161))
                    .add_modifier(Modifier::BOLD),
            ));
            lines.push(Line::styled(
                format!("  {a}"),
                Style::default().fg(Color::Rgb(205, 214, 230)),
            ));
        }
        if is_loading_detail {
            lines.push(Line::styled(
                "（后台同步详细摘要中…）",
                Style::default().fg(Color::Rgb(130, 136, 155)),
            ));
        }
    }

    lines
}

#[allow(clippy::too_many_arguments)]
fn render_history_ui(
    f: &mut Frame<'_>,
    query: &str,
    editing: bool,
    results: &[HistoryEntry],
    indexed_total: usize,
    selected: usize,
    status_msg: &str,
) {
    let area = f.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(3),
            Constraint::Min(4),
            Constraint::Length(1),
        ])
        .split(area);

    // Header
    let head = format!(
        "⌕ 全引擎历史会话 FTS5 检索  命中:{}  索引总量:{}",
        results.len(),
        indexed_total
    );
    f.render_widget(
        Paragraph::new(format_footer_bar(&head, "", area.width as usize)).style(
            Style::default()
                .bg(Color::Rgb(28, 31, 42))
                .fg(Color::Rgb(235, 240, 255))
                .add_modifier(Modifier::BOLD),
        ),
        chunks[0],
    );

    // Search input box
    let cursor_str = if editing { "▏" } else { "" };
    let search_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if editing {
            Color::Rgb(88, 166, 255)
        } else {
            Color::Rgb(65, 70, 86)
        }))
        .title(" 搜索词 (按 / 编辑, Enter 检索) ");
    f.render_widget(
        Paragraph::new(format!(" {query}{cursor_str}")).block(search_block),
        chunks[1],
    );

    // Results body
    if results.is_empty() {
        f.render_widget(
            Paragraph::new(" 未找到匹配的历史会话（按 / 输入关键词，或按 R 刷新索引）")
                .style(Style::default().fg(Color::Rgb(140, 148, 168)))
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_type(BorderType::Rounded)
                        .border_style(Style::default().fg(Color::Rgb(65, 70, 86))),
                ),
            chunks[2],
        );
    } else {
        let body_chunks = if area.width >= 94 {
            Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(46), Constraint::Percentage(54)])
                .split(chunks[2])
        } else {
            Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
                .split(chunks[2])
        };

        let items: Vec<ListItem<'static>> = results
            .iter()
            .enumerate()
            .map(|(i, entry)| {
                let eng_upper = entry.engine.to_ascii_uppercase();
                let date_short = entry.updated_at.get(..10).unwrap_or(&entry.updated_at);
                let first_line = entry.first_prompt.lines().next().unwrap_or("(无首轮提示)");
                let marker = if i == selected { "▸" } else { " " };
                ListItem::new(Line::from(vec![
                    Span::styled(
                        format!("{marker} "),
                        Style::default().fg(Color::Rgb(137, 180, 250)),
                    ),
                    Span::styled(
                        format!("{eng_upper:<6} "),
                        Style::default()
                            .fg(Color::Rgb(166, 227, 161))
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("{date_short}  "),
                        Style::default().fg(Color::Rgb(120, 130, 152)),
                    ),
                    Span::raw(first_line.to_string()),
                ]))
            })
            .collect();

        let mut list_state = ListState::default();
        list_state.select(Some(selected.min(results.len() - 1)));
        let list = List::new(items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(Color::Rgb(88, 130, 200)))
                    .title(" 命中会话 "),
            )
            .highlight_style(
                Style::default()
                    .bg(Color::Rgb(42, 56, 84))
                    .fg(Color::Rgb(245, 247, 255))
                    .add_modifier(Modifier::BOLD),
            );
        f.render_stateful_widget(list, body_chunks[0], &mut list_state);

        if let Some(cur) = results.get(selected) {
            let mut dlines = vec![
                Line::styled(
                    format!("[{}] {}", cur.engine.to_ascii_uppercase(), cur.session_id),
                    Style::default()
                        .fg(Color::Rgb(240, 244, 255))
                        .add_modifier(Modifier::BOLD),
                ),
                Line::styled(
                    format!(
                        "目录: {}",
                        cur.cwd
                            .as_deref()
                            .map(shorten_home)
                            .unwrap_or_else(|| "-".into())
                    ),
                    Style::default().fg(Color::Rgb(140, 148, 168)),
                ),
                Line::styled(
                    format!(
                        "分支: {}  ·  消息数: {}  ·  更新: {}",
                        cur.branch.as_deref().unwrap_or("-"),
                        cur.message_count,
                        cur.updated_at
                    ),
                    Style::default().fg(Color::Rgb(137, 180, 250)),
                ),
                Line::styled(
                    format!("恢复命令: {}", cur.resume_command),
                    Style::default().fg(Color::Rgb(166, 227, 161)),
                ),
                Line::styled(
                    "────────────────────────────────────────",
                    Style::default().fg(Color::Rgb(65, 70, 86)),
                ),
                Line::styled(
                    "完整首轮需求 (First Prompt):",
                    Style::default()
                        .fg(Color::Rgb(250, 179, 135))
                        .add_modifier(Modifier::BOLD),
                ),
                Line::styled(
                    format!("  {}", cur.first_prompt),
                    Style::default().fg(Color::Rgb(230, 234, 245)),
                ),
            ];
            if !cur.snippet.is_empty() {
                dlines.push(Line::styled(
                    "命中片段:",
                    Style::default()
                        .fg(Color::Rgb(196, 167, 255))
                        .add_modifier(Modifier::BOLD),
                ));
                dlines.push(Line::styled(
                    format!("  {}", cur.snippet),
                    Style::default().fg(Color::Rgb(205, 210, 228)),
                ));
            }
            f.render_widget(
                Paragraph::new(dlines)
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .border_type(BorderType::Rounded)
                            .border_style(Style::default().fg(Color::Rgb(65, 70, 86)))
                            .title(" 会话详情 "),
                    )
                    .wrap(Wrap { trim: false }),
                body_chunks[1],
            );
        }
    }

    // Footer
    let keys = "[/] 搜索  [j/k] 选  [Enter] 新标签恢复  [S] 分屏恢复  [R] 重建索引  [h] 返回看板  [q] 关";
    f.render_widget(
        Paragraph::new(format_footer_bar(keys, status_msg, area.width as usize)).style(
            Style::default()
                .bg(Color::Rgb(24, 26, 34))
                .fg(Color::Rgb(166, 173, 200)),
        ),
        chunks[3],
    );
}

fn approval_safety_badge(verdict: &SafetyVerdict) -> (&'static str, Color) {
    match verdict {
        SafetyVerdict::SafeWhitelist { .. } => ("[白名单可放行]", Color::Rgb(63, 185, 80)),
        SafetyVerdict::NeedsReview { .. } => ("[需审阅]", Color::Rgb(240, 160, 32)),
        SafetyVerdict::HighRiskBlocked { .. } => ("[高危拦截]", Color::Rgb(248, 81, 73)),
    }
}

fn build_item_badges(item: &ConversationSummary) -> Vec<(String, Color)> {
    let mut out = Vec::new();
    if let Some(ref ap) = item.approval_prompt {
        let (lbl, col) = approval_safety_badge(&ap.safety);
        out.push((lbl.into(), col));
    } else if item.state == ConversationState::AwaitingApproval {
        out.push(("[待审批]".into(), Color::Rgb(240, 160, 32)));
    } else if item.state == ConversationState::Error {
        out.push(("[报错]".into(), Color::Rgb(248, 81, 73)));
    }
    if item.open_gates_count > 0 {
        out.push((
            format!("[Gate {}]", item.open_gates_count),
            Color::Rgb(196, 167, 255),
        ));
    }
    if item.has_new_intervention {
        out.push(("[新插话]".into(), Color::Rgb(250, 179, 135)));
    }
    if item.unread_mail_count > 0 {
        out.push((
            format!("[邮{}]", item.unread_mail_count),
            Color::Rgb(100, 196, 255),
        ));
    }
    out
}

fn triage_bucket_style(bucket: TriageBucket) -> (&'static str, Color) {
    match bucket {
        TriageBucket::NeedsYou => ("需我处理 (Needs You)", Color::Rgb(240, 160, 32)),
        TriageBucket::Working => ("运行中 (Working)", Color::Rgb(64, 156, 255)),
        TriageBucket::Done => ("已完成 (Done)", Color::Rgb(63, 185, 80)),
        TriageBucket::Idle => ("空闲 (Idle)", Color::Rgb(130, 136, 155)),
    }
}

fn state_style(state: ConversationState) -> (Color, &'static str) {
    match state {
        ConversationState::AwaitingApproval => (Color::Rgb(240, 160, 32), "等待确认"),
        ConversationState::Error => (Color::Rgb(248, 81, 73), "报错拦截"),
        ConversationState::Working => (Color::Rgb(64, 156, 255), "运行中"),
        ConversationState::Idle => (Color::Rgb(130, 136, 155), "空闲"),
        ConversationState::Unknown => (Color::Rgb(110, 114, 130), "未知"),
    }
}

fn engine_badge(engine: Engine) -> (&'static str, Color) {
    match engine {
        Engine::Claude => ("CLAUDE", Color::Rgb(240, 160, 60)),
        Engine::Agy => ("AGY", Color::Rgb(88, 166, 255)),
        Engine::Codex => ("CODEX", Color::Rgb(63, 185, 80)),
        Engine::Opencode => ("OPEN", Color::Rgb(167, 139, 250)),
        Engine::Grok => ("GROK", Color::Rgb(166, 192, 218)),
        Engine::Shell => ("SHELL", Color::Rgb(140, 146, 165)),
        Engine::Other => ("OTHER", Color::Rgb(120, 126, 145)),
    }
}

fn shorten_home(path: &str) -> String {
    if let Some(home) = dirs::home_dir() {
        let hs = home.to_string_lossy();
        if let Some(rest) = path.strip_prefix(hs.as_ref()) {
            return format!("~{rest}");
        }
    }
    path.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_conv(id: &str, triage: TriageBucket, state: ConversationState) -> ConversationSummary {
        ConversationSummary {
            host: "local".into(),
            session_id: "s1".into(),
            session_label: "main".into(),
            window_id: "w1".into(),
            window_label: id.into(),
            block_id: format!("block:{id}"),
            label: id.into(),
            flavor: "com.superlogical.terminal.shell".into(),
            is_grouped: false,
            is_active_window: false,
            is_focused: false,
            engine: Engine::Claude,
            state,
            state_reason: "test".into(),
            pid: None,
            candidate_pids: Vec::new(),
            process_name: None,
            cwd: None,
            terminal_title: None,
            osc_status: None,
            resume_session_id: None,
            session_file: None,
            git: None,
            model: None,
            last_user_message: None,
            last_assistant_summary: None,
            last_activity_at: None,
            screen_tail_hint: None,
            triage,
            checkpoint: None,
            active_task_id: None,
            active_task_title: None,
            task_note: None,
            open_gates_count: 0,
            unread_mail_count: 0,
            has_new_intervention: false,
            approval_prompt: None,
        }
    }

    #[test]
    fn approval_prompt_badges_map_all_three_safety_verdicts() {
        use crate::hub::ApprovalPrompt;

        let mk_prompt = |safety: SafetyVerdict| ApprovalPrompt {
            kind: "bash".into(),
            title: Some("Bash command".into()),
            command: "cargo test".into(),
            reason: None,
            options: vec!["1. Yes".into(), "2. No".into()],
            fingerprint: "fp-1".into(),
            safety,
        };

        let mut safe_conv =
            dummy_conv("a", TriageBucket::NeedsYou, ConversationState::AwaitingApproval);
        safe_conv.approval_prompt = Some(mk_prompt(SafetyVerdict::SafeWhitelist {
            matched_commands: vec!["cargo test".into()],
        }));
        assert_eq!(build_item_badges(&safe_conv)[0].0, "[白名单可放行]");

        let mut review_conv =
            dummy_conv("b", TriageBucket::NeedsYou, ConversationState::AwaitingApproval);
        review_conv.approval_prompt = Some(mk_prompt(SafetyVerdict::NeedsReview {
            reasons: vec!["unknown command".into()],
        }));
        assert_eq!(build_item_badges(&review_conv)[0].0, "[需审阅]");

        let mut risk_conv =
            dummy_conv("c", TriageBucket::NeedsYou, ConversationState::AwaitingApproval);
        risk_conv.approval_prompt = Some(mk_prompt(SafetyVerdict::HighRiskBlocked {
            matched_rules: vec!["rm".into()],
        }));
        assert_eq!(build_item_badges(&risk_conv)[0].0, "[高危拦截]");
    }

    #[test]
    fn short_block_suffix_extracts_unique_tail() {
        assert_eq!(
            short_block_suffix("block:019d2038-1b14-7c90-9f51-abcdef123456"),
            "ef123456"
        );
        assert_eq!(short_block_suffix("block:abc"), "abc");
    }

    #[test]
    fn triage_rows_order_and_collapse_idle_by_default() {
        let convs = vec![
            dummy_conv("idle-1", TriageBucket::Idle, ConversationState::Idle),
            dummy_conv("work-1", TriageBucket::Working, ConversationState::Working),
            dummy_conv("need-1", TriageBucket::NeedsYou, ConversationState::AwaitingApproval),
            dummy_conv("done-1", TriageBucket::Done, ConversationState::Idle),
        ];

        let collapsed = build_triage_rows(&convs, None, false);
        let item_ids: Vec<&str> = collapsed
            .iter()
            .filter_map(|r| match r {
                TriageRow::Item(c) => Some(c.label.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(item_ids, vec!["need-1", "work-1", "done-1"]);
        assert!(collapsed.iter().any(|r| matches!(
            r,
            TriageRow::Header {
                bucket: TriageBucket::Idle,
                count: 1,
                collapsed: true
            }
        )));

        let expanded = build_triage_rows(&convs, None, true);
        let all_ids: Vec<&str> = expanded
            .iter()
            .filter_map(|r| match r {
                TriageRow::Item(c) => Some(c.label.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(all_ids, vec!["need-1", "work-1", "done-1", "idle-1"]);
    }

    fn strip_ansi_sequences(raw: &str) -> String {
        let mut out = String::with_capacity(raw.len());
        let mut chars = raw.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\x1b' {
                if chars.peek() == Some(&'[') {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
            } else {
                out.push(ch);
            }
        }
        out
    }

    #[test]
    fn hub_triage_and_history_frames_use_sync_output_markers() {
        use crate::preview::tui_md::{SYNC_BEGIN, SYNC_END, render_ratatui_sync_frame};

        let details = HashMap::new();
        let loading = HashSet::new();
        let cached_snap = build_snapshot_from_cached_conversations(
            vec![dummy_conv(
                "need-1",
                TriageBucket::NeedsYou,
                ConversationState::AwaitingApproval,
            )],
            Vec::new(),
            Vec::new(),
        );
        let triage_frame = render_ratatui_sync_frame(120, 24, |f| {
            render_triage_ui(
                f,
                Some(&cached_snap),
                None,
                false,
                0,
                &details,
                &loading,
                true,
                "已载入本地缓存 · 正在刷新实时状态…",
            );
        })
        .unwrap();
        assert!(triage_frame.starts_with(SYNC_BEGIN));
        assert!(triage_frame.ends_with(SYNC_END));
        let plain = strip_ansi_sequences(&String::from_utf8_lossy(&triage_frame));
        assert!(plain.contains("刷新中"), "expected header refresh tag, got: {plain}");
        assert!(plain.contains("need-1"), "expected cached item rendered on first frame");

        let hist_frame = render_ratatui_sync_frame(100, 24, |f| {
            render_history_ui(f, "rexkit", false, &[], 0, 0, "ok");
        })
        .unwrap();
        assert!(hist_frame.starts_with(SYNC_BEGIN));
        assert!(hist_frame.ends_with(SYNC_END));
    }

    #[test]
    fn cached_snapshot_sorts_by_triage_priority_and_computes_counts() {
        let convs = vec![
            dummy_conv("idle-1", TriageBucket::Idle, ConversationState::Idle),
            dummy_conv("need-1", TriageBucket::NeedsYou, ConversationState::AwaitingApproval),
            dummy_conv("work-1", TriageBucket::Working, ConversationState::Working),
        ];
        let snap = build_snapshot_from_cached_conversations(convs, Vec::new(), Vec::new());
        assert_eq!(snap.total, 3);
        assert_eq!(snap.triage_counts.needs_you, 1);
        assert_eq!(snap.triage_counts.working, 1);
        assert_eq!(snap.triage_counts.idle, 1);
        assert_eq!(snap.conversations[0].label, "need-1");
        assert_eq!(snap.conversations[1].label, "work-1");
        assert_eq!(snap.conversations[2].label, "idle-1");
    }
}
