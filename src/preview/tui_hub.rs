use crate::config::{Config, PreviewMode};
use crate::hub::{
    ConversationState, ConversationSummary, DashboardSnapshot, Engine, HistoryEntry,
    HistoryResumeRequest, HistorySearchRequest, HistorySearchResponse, HubService, InspectDepth,
    InspectRequest, InspectResponse, SafetyVerdict, TriageBucket,
};
use crate::preview::tui_md::truncate_display;
use crate::preview::{
    PreviewOpenOptions, open_diff_review_with_opts, open_hub_dashboard_with_opts,
};
use crate::rex_client::RexClient;
use anyhow::{Context, Result};
use chrono::Local;
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseEventKind,
};
use crossterm::execute;
use crossterm::style::{
    Attribute, Color, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor,
};
use crossterm::terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use std::collections::{HashMap, HashSet};
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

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

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode().context("failed to enable raw terminal mode")?;
        let mut out = io::stdout();
        execute!(out, EnterAlternateScreen, EnableMouseCapture, Hide)?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut out = io::stdout();
        let _ = execute!(out, Show, DisableMouseCapture, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

/// Interactive embedded Orca 4-state triage Hub TUI (`rexkit embed-view hub`).
pub fn run_embed_hub(session: Option<String>, cfg: Config) -> Result<()> {
    run_embed_hub_with_view(session, false, cfg)
}

/// Interactive embedded Hub TUI with option to start directly in FTS5 History Search mode.
pub fn run_embed_hub_with_view(
    session: Option<String>,
    start_history: bool,
    cfg: Config,
) -> Result<()> {
    let _term = TerminalGuard::enter()?;
    let (mut cols, mut rows) = terminal::size().unwrap_or((110, 34));

    let (tx, rx) = mpsc::channel::<BgUpdate>();
    let mut view = if start_history {
        ActiveView::History
    } else {
        ActiveView::Triage
    };

    // Triage state
    let mut snapshot: Option<DashboardSnapshot> = None;
    let mut details: HashMap<String, InspectResponse> = HashMap::new();
    let mut loading_details: HashSet<String> = HashSet::new();
    let mut selected_item_idx: usize = 0;
    let mut show_idle = false; // Orca rule: Idle collapsed by default; toggle with `i`
    let mut status_msg = if start_history {
        "正在索引历史会话...".to_string()
    } else {
        "正在拉取 Orca 四态态势...".to_string()
    };
    let mut last_refresh = Instant::now();
    let refresh_interval = Duration::from_secs(cfg.hub.poll_interval_secs.max(5));

    // History FTS5 search state
    let mut history_query = String::new();
    let mut history_editing = start_history;
    let mut history_results: Vec<HistoryEntry> = Vec::new();
    let mut history_indexed_total: usize = 0;
    let mut history_selected: usize = 0;

    spawn_snapshot_fetch(cfg.clone(), tx.clone());
    if start_history {
        spawn_history_search(cfg.clone(), String::new(), true, tx.clone());
    }

    draw_current_view(
        view,
        snapshot.as_ref(),
        session.as_deref(),
        show_idle,
        selected_item_idx,
        &details,
        &history_query,
        history_editing,
        &history_results,
        history_indexed_total,
        history_selected,
        &status_msg,
        cols,
        rows,
    )?;

    loop {
        let mut dirty = false;

        while let Ok(msg) = rx.try_recv() {
            dirty = true;
            match msg {
                BgUpdate::Snapshot(Ok(snap)) => {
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
                    let visible = visible_triage_items(snapshot.as_ref(), session.as_deref(), show_idle);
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

        if view == ActiveView::Triage && last_refresh.elapsed() >= refresh_interval {
            last_refresh = Instant::now();
            spawn_snapshot_fetch(cfg.clone(), tx.clone());
        }

        if dirty {
            draw_current_view(
                view,
                snapshot.as_ref(),
                session.as_deref(),
                show_idle,
                selected_item_idx,
                &details,
                &history_query,
                history_editing,
                &history_results,
                history_indexed_total,
                history_selected,
                &status_msg,
                cols,
                rows,
            )?;
        }

        if !event::poll(Duration::from_millis(80))? {
            continue;
        }

        match event::read()? {
            Event::Resize(nc, nr) => {
                cols = nc;
                rows = nr;
            }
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
                (ActiveView::History, MouseEventKind::ScrollDown) if !history_results.is_empty() => {
                    history_selected = (history_selected + 1).min(history_results.len() - 1);
                }
                (ActiveView::History, MouseEventKind::ScrollUp) if !history_results.is_empty() => {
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
                    // ActiveView::Triage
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
                                            status_msg = format!("已打开 {} 的 Diff 审阅视图", item.label);
                                        }
                                        Err(err) => status_msg = format!("打开 Diff 失败: {err}"),
                                    }
                                } else {
                                    status_msg = "当前对话无有效工作目录".into();
                                }
                            }
                        }
                        KeyCode::Char('r') => {
                            details.clear();
                            loading_details.clear();
                            status_msg = "正在刷新...".into();
                            last_refresh = Instant::now();
                            spawn_snapshot_fetch(cfg.clone(), tx.clone());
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
                            match open_hub_dashboard_with_opts(opts, &cfg) {
                                Ok(_) => status_msg = "已在独立 WKWebView 窗口打开看板".into(),
                                Err(err) => status_msg = format!("独立窗口打开失败: {err}"),
                            }
                        }
                        _ => continue,
                    }
                }
            }
            _ => continue,
        }

        draw_current_view(
            view,
            snapshot.as_ref(),
            session.as_deref(),
            show_idle,
            selected_item_idx,
            &details,
            &history_query,
            history_editing,
            &history_results,
            history_indexed_total,
            history_selected,
            &status_msg,
            cols,
            rows,
        )?;
    }

    Ok(())
}

fn spawn_snapshot_fetch(cfg: Config, tx: mpsc::Sender<BgUpdate>) {
    thread::spawn(move || {
        let res = HubService::new(cfg).and_then(|svc| svc.dashboard_snapshot());
        let _ = tx.send(BgUpdate::Snapshot(res));
    });
}

fn spawn_history_search(
    cfg: Config,
    query: String,
    refresh: bool,
    tx: mpsc::Sender<BgUpdate>,
) {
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
fn draw_current_view(
    view: ActiveView,
    snapshot: Option<&DashboardSnapshot>,
    session_filter: Option<&str>,
    show_idle: bool,
    selected_item_idx: usize,
    details: &HashMap<String, InspectResponse>,
    history_query: &str,
    history_editing: bool,
    history_results: &[HistoryEntry],
    history_indexed_total: usize,
    history_selected: usize,
    status_msg: &str,
    cols: u16,
    rows: u16,
) -> Result<()> {
    match view {
        ActiveView::Triage => draw_triage_screen(
            snapshot,
            session_filter,
            show_idle,
            selected_item_idx,
            details,
            status_msg,
            cols,
            rows,
        ),
        ActiveView::History => draw_history_screen(
            history_query,
            history_editing,
            history_results,
            history_indexed_total,
            history_selected,
            status_msg,
            cols,
            rows,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_triage_screen(
    snapshot: Option<&DashboardSnapshot>,
    session_filter: Option<&str>,
    show_idle: bool,
    selected_item_idx: usize,
    details: &HashMap<String, InspectResponse>,
    status_msg: &str,
    cols: u16,
    rows: u16,
) -> Result<()> {
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    let cols_u = cols as usize;
    let body_rows = rows.saturating_sub(2) as usize;

    // Header
    execute!(
        out,
        MoveTo(0, 0),
        SetBackgroundColor(Color::Rgb { r: 28, g: 31, b: 42 }),
        SetForegroundColor(Color::Rgb { r: 235, g: 240, b: 255 }),
        SetAttribute(Attribute::Bold)
    )?;
    let counts_str = if let Some(s) = snapshot {
        let idle_flag = if show_idle { "展开" } else { "折叠" };
        format!(
            " ◎ Rex Hub 四态分诊  需我处理:{}  运行中:{}  已完成:{}  空闲:{}({})  Runs:{}  Gates:{} ",
            s.triage_counts.needs_you,
            s.triage_counts.working,
            s.triage_counts.done,
            s.triage_counts.idle,
            idle_flag,
            s.runs_summary.len(),
            s.open_gates.len()
        )
    } else {
        " ◎ Rex Hub 四态分诊  加载中... ".into()
    };
    write!(out, "{}", pad_right(&counts_str, cols_u))?;
    execute!(out, SetAttribute(Attribute::Reset), ResetColor)?;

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

    for r in 0..body_rows {
        execute!(out, MoveTo(0, (r + 1) as u16), Clear(ClearType::CurrentLine))?;
    }

    if cols >= 94 {
        let left_w = ((cols_u * 48) / 100).clamp(38, 62);
        let right_x = left_w + 1;
        let right_w = cols_u.saturating_sub(right_x + 1);

        draw_triage_list(
            &mut out,
            &triage_rows,
            selected_item.map(|c| c.block_id.as_str()),
            0,
            1,
            left_w,
            body_rows,
        )?;
        for r in 0..body_rows {
            execute!(
                out,
                MoveTo(left_w as u16, (r + 1) as u16),
                SetForegroundColor(Color::Rgb { r: 65, g: 70, b: 86 })
            )?;
            write!(out, "│")?;
            execute!(out, ResetColor)?;
        }
        draw_detail_pane(
            &mut out,
            snapshot,
            selected_item,
            selected_item.and_then(|it| details.get(&it.block_id)),
            right_x,
            1,
            right_w,
            body_rows,
        )?;
    } else {
        let list_h = (body_rows / 2).max(6);
        let detail_y = 1 + list_h + 1;
        let detail_h = body_rows.saturating_sub(list_h + 1);

        draw_triage_list(
            &mut out,
            &triage_rows,
            selected_item.map(|c| c.block_id.as_str()),
            0,
            1,
            cols_u,
            list_h,
        )?;
        execute!(
            out,
            MoveTo(0, (1 + list_h) as u16),
            SetForegroundColor(Color::Rgb { r: 65, g: 70, b: 86 })
        )?;
        write!(out, "{}", "─".repeat(cols_u))?;
        execute!(out, ResetColor)?;
        draw_detail_pane(
            &mut out,
            snapshot,
            selected_item,
            selected_item.and_then(|it| details.get(&it.block_id)),
            1,
            detail_y,
            cols_u.saturating_sub(2),
            detail_h,
        )?;
    }

    // Footer
    execute!(
        out,
        MoveTo(0, rows.saturating_sub(1)),
        Clear(ClearType::CurrentLine),
        SetBackgroundColor(Color::Rgb { r: 24, g: 26, b: 34 }),
        SetForegroundColor(Color::Rgb { r: 166, g: 173, b: 200 })
    )?;
    let keys = " [j/k] 选  [Enter] 跳Rex  [i] 空闲折叠  [h] 历史搜索  [d] Diff  [r] 刷新  [w] 窗口  [q] 关";
    let right_f = format!(" {status_msg} ");
    let fill_f = cols_u.saturating_sub(
        UnicodeWidthStr::width(keys) + UnicodeWidthStr::width(right_f.as_str()),
    );
    write!(
        out,
        "{}{}{}",
        truncate_display(keys, cols_u),
        " ".repeat(fill_f),
        truncate_display(&right_f, cols_u.saturating_sub(UnicodeWidthStr::width(keys)))
    )?;
    execute!(out, ResetColor)?;
    out.flush()?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn draw_triage_list<W: Write>(
    out: &mut W,
    triage_rows: &[TriageRow<'_>],
    selected_block_id: Option<&str>,
    x: usize,
    y: usize,
    width: usize,
    height: usize,
) -> Result<()> {
    if triage_rows.is_empty() {
        execute!(
            out,
            MoveTo((x + 1) as u16, (y + 1) as u16),
            SetForegroundColor(Color::Rgb { r: 130, g: 136, b: 155 })
        )?;
        write!(out, "暂无活跃对话（按 h 搜索历史会话）")?;
        execute!(out, ResetColor)?;
        return Ok(());
    }

    let sel_row_idx = selected_block_id
        .and_then(|sid| {
            triage_rows.iter().position(|r| match r {
                TriageRow::Item(c) => c.block_id == sid,
                TriageRow::Header { .. } => false,
            })
        })
        .unwrap_or(0);

    let scroll = if sel_row_idx >= height {
        sel_row_idx + 1 - height
    } else {
        0
    };

    for (row_idx, row) in triage_rows.iter().skip(scroll).take(height).enumerate() {
        execute!(out, MoveTo(x as u16, (y + row_idx) as u16))?;
        match row {
            TriageRow::Header {
                bucket,
                count,
                collapsed,
            } => {
                let (label, color) = triage_bucket_style(*bucket);
                let arrow = if *collapsed { "▸" } else { "▾" };
                let hint = if *collapsed { "  (按 i 展开)" } else { "" };
                let text = format!(" {arrow} {label} ({count}){hint}");
                execute!(
                    out,
                    SetBackgroundColor(Color::Rgb { r: 22, g: 24, b: 32 }),
                    SetForegroundColor(color),
                    SetAttribute(Attribute::Bold)
                )?;
                write!(out, "{}", pad_right(&text, width))?;
                execute!(out, SetAttribute(Attribute::Reset), ResetColor)?;
            }
            TriageRow::Item(item) => {
                let is_sel = selected_block_id == Some(item.block_id.as_str());
                if is_sel {
                    execute!(out, SetBackgroundColor(Color::Rgb { r: 42, g: 56, b: 84 }))?;
                }

                let marker = if is_sel { "▸" } else { " " };
                let (lamp_color, _) = state_style(item.state);
                let (eng_tag, eng_color) = engine_badge(item.engine);
                let branch_str = item
                    .git
                    .as_ref()
                    .and_then(|g| g.branch.as_deref())
                    .map(|b| format!(" ({b})"))
                    .unwrap_or_default();

                let badges = build_item_badges(item);
                let badge_w: usize = badges
                    .iter()
                    .map(|(txt, _)| UnicodeWidthStr::width(txt.as_str()) + 1)
                    .sum();

                execute!(out, SetForegroundColor(Color::Rgb { r: 137, g: 180, b: 250 }))?;
                write!(out, "{marker}")?;
                execute!(out, SetForegroundColor(lamp_color))?;
                write!(out, "● ")?;
                execute!(out, SetForegroundColor(eng_color), SetAttribute(Attribute::Bold))?;
                write!(out, "{eng_tag:<6} ")?;
                execute!(out, SetAttribute(Attribute::Reset))?;

                let used = 10;
                let rem = width.saturating_sub(used);
                let show_badges = badge_w > 0 && rem >= badge_w + 6;
                let text_budget = if show_badges {
                    rem.saturating_sub(badge_w)
                } else {
                    rem
                };

                let label_clipped = truncate_display(&item.label, text_budget);
                let label_w = UnicodeWidthStr::width(label_clipped.as_str());
                let branch_budget = text_budget.saturating_sub(label_w);
                let branch_clipped = if !branch_str.is_empty() && branch_budget >= 4 {
                    truncate_display(&branch_str, branch_budget)
                } else {
                    String::new()
                };
                let branch_w = UnicodeWidthStr::width(branch_clipped.as_str());
                let written_w = label_w + branch_w + if show_badges { badge_w } else { 0 };
                let trailing_pad = rem.saturating_sub(written_w);

                if is_sel {
                    execute!(
                        out,
                        SetBackgroundColor(Color::Rgb { r: 42, g: 56, b: 84 }),
                        SetForegroundColor(Color::Rgb { r: 245, g: 247, b: 255 }),
                        SetAttribute(Attribute::Bold)
                    )?;
                } else {
                    execute!(out, SetForegroundColor(Color::Rgb { r: 220, g: 224, b: 238 }))?;
                }
                write!(out, "{label_clipped}")?;

                if !branch_clipped.is_empty() {
                    execute!(out, SetAttribute(Attribute::Reset))?;
                    if is_sel {
                        execute!(out, SetBackgroundColor(Color::Rgb { r: 42, g: 56, b: 84 }))?;
                    }
                    execute!(out, SetForegroundColor(Color::Rgb { r: 120, g: 130, b: 152 }))?;
                    write!(out, "{branch_clipped}")?;
                }

                if show_badges {
                    for (txt, col) in &badges {
                        execute!(out, SetAttribute(Attribute::Reset))?;
                        if is_sel {
                            execute!(out, SetBackgroundColor(Color::Rgb { r: 42, g: 56, b: 84 }))?;
                        }
                        execute!(out, SetForegroundColor(*col))?;
                        write!(out, " {txt}")?;
                    }
                }

                if trailing_pad > 0 {
                    if is_sel {
                        execute!(out, SetBackgroundColor(Color::Rgb { r: 42, g: 56, b: 84 }))?;
                    }
                    write!(out, "{}", " ".repeat(trailing_pad))?;
                }
                execute!(out, SetAttribute(Attribute::Reset), ResetColor)?;
            }
        }
    }

    Ok(())
}

fn approval_safety_badge(verdict: &SafetyVerdict) -> (&'static str, Color) {
    match verdict {
        SafetyVerdict::SafeWhitelist { .. } => ("[白名单可放行]", Color::Rgb { r: 63, g: 185, b: 80 }),
        SafetyVerdict::NeedsReview { .. } => ("[需审阅]", Color::Rgb { r: 240, g: 160, b: 32 }),
        SafetyVerdict::HighRiskBlocked { .. } => ("[高危拦截]", Color::Rgb { r: 248, g: 81, b: 73 }),
    }
}

fn build_item_badges(item: &ConversationSummary) -> Vec<(String, Color)> {
    let mut out = Vec::new();
    if let Some(ref ap) = item.approval_prompt {
        let (lbl, col) = approval_safety_badge(&ap.safety);
        out.push((lbl.into(), col));
    } else if item.state == ConversationState::AwaitingApproval {
        out.push(("[待审批]".into(), Color::Rgb { r: 240, g: 160, b: 32 }));
    } else if item.state == ConversationState::Error {
        out.push(("[报错]".into(), Color::Rgb { r: 248, g: 81, b: 73 }));
    }
    if item.open_gates_count > 0 {
        out.push((
            format!("[Gate {}]", item.open_gates_count),
            Color::Rgb { r: 196, g: 167, b: 255 },
        ));
    }
    if item.has_new_intervention {
        out.push(("[新插话]".into(), Color::Rgb { r: 250, g: 179, b: 135 }));
    }
    if item.unread_mail_count > 0 {
        out.push((
            format!("[邮{}]", item.unread_mail_count),
            Color::Rgb { r: 100, g: 196, b: 255 },
        ));
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn draw_detail_pane<W: Write>(
    out: &mut W,
    snapshot: Option<&DashboardSnapshot>,
    item: Option<&ConversationSummary>,
    detail: Option<&InspectResponse>,
    x: usize,
    y: usize,
    width: usize,
    height: usize,
) -> Result<()> {
    let Some(conv) = item else {
        return Ok(());
    };
    if width < 10 || height < 3 {
        return Ok(());
    }

    let mut lines: Vec<(Color, bool, String)> = Vec::new();
    let (state_color, state_label) = state_style(conv.state);
    let (triage_label, _) = triage_bucket_style(conv.triage);

    lines.push((
        Color::Rgb { r: 240, g: 244, b: 255 },
        true,
        format!("{}  [{}]", conv.label, short_block_suffix(&conv.block_id)),
    ));
    lines.push((
        state_color,
        true,
        format!(
            "● {} · {} · {} · {}",
            triage_label,
            state_label,
            conv.engine.as_str(),
            conv.session_label
        ),
    ));

    if let Some(ref model) = conv.model {
        lines.push((Color::Rgb { r: 166, g: 173, b: 200 }, false, format!("模型: {model}")));
    }
    if let Some(ref git) = conv.git {
        let br = git.branch.as_deref().unwrap_or("detached");
        let dirty = if git.dirty_count > 0 {
            format!(" *{}", git.dirty_count)
        } else {
            String::new()
        };
        let wt = if git.is_worktree { " [worktree]" } else { "" };
        lines.push((
            Color::Rgb { r: 137, g: 180, b: 250 },
            false,
            format!("Git:  {br}{dirty}{wt}"),
        ));
    }
    if let Some(ref cwd) = conv.cwd {
        lines.push((
            Color::Rgb { r: 140, g: 146, b: 165 },
            false,
            format!("目录: {}", shorten_home(cwd)),
        ));
    }

    // Pending Approval Command Summary (up to 2 lines) + Safety Verdict
    if let Some(ref ap) = conv.approval_prompt {
        let (badge_lbl, badge_col) = approval_safety_badge(&ap.safety);
        let head = match ap.title.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(t) => format!("待确认: {t}  {badge_lbl}"),
            None => format!("待确认命令  {badge_lbl}"),
        };
        lines.push((badge_col, true, head));
        let cmd_text = ap.command.trim();
        if !cmd_text.is_empty() {
            for wl in wrap_plain(cmd_text, width.saturating_sub(4)).into_iter().take(2) {
                lines.push((
                    Color::Rgb { r: 245, g: 222, b: 179 },
                    false,
                    format!("  $ {wl}"),
                ));
            }
        }
        if let Some(ref reason) = ap.reason
            && !reason.trim().is_empty()
        {
            for wl in wrap_plain(reason.trim(), width.saturating_sub(4)).into_iter().take(1) {
                lines.push((
                    Color::Rgb { r: 195, g: 175, b: 155 },
                    false,
                    format!("  原因: {wl}"),
                ));
            }
        }
    }

    // Orca Task / Checkpoint / Gates
    if conv.active_task_title.is_some() || conv.task_note.is_some() {
        let title = conv.active_task_title.as_deref().unwrap_or("");
        let tid = conv.active_task_id.as_deref().unwrap_or("");
        lines.push((
            Color::Rgb { r: 196, g: 167, b: 255 },
            true,
            format!("编排任务: {title} ({tid})"),
        ));
        if let Some(ref note) = conv.task_note {
            for wl in wrap_plain(note, width.saturating_sub(2)).into_iter().take(2) {
                lines.push((Color::Rgb { r: 215, g: 205, b: 245 }, false, format!("  注记: {wl}")));
            }
        }
    }

    if let Some(ref cp) = conv.checkpoint {
        lines.push((
            Color::Rgb { r: 100, g: 210, b: 160 },
            true,
            format!("Checkpoint [{}]:", cp.card_status),
        ));
        for wl in wrap_plain(&cp.comment, width.saturating_sub(2)).into_iter().take(2) {
            lines.push((Color::Rgb { r: 190, g: 235, b: 210 }, false, format!("  {wl}")));
        }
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
            lines.push((Color::Rgb { r: 240, g: 160, b: 32 }, true, "待决议 Gate:".into()));
            for g in related_gates.into_iter().take(2) {
                lines.push((
                    Color::Rgb { r: 250, g: 200, b: 120 },
                    false,
                    format!("  ? [{}] {}", g.id, g.question),
                ));
            }
        }
    }

    lines.push((Color::Rgb { r: 70, g: 75, b: 92 }, false, "─".repeat(width.min(64))));

    if let Some(resp) = detail {
        if !resp.blockers.is_empty() || !resp.errors.is_empty() {
            lines.push((Color::Rgb { r: 248, g: 113, b: 113 }, true, "卡点 / 报错:".into()));
            for b in resp.blockers.iter().chain(resp.errors.iter()).take(3) {
                for wl in wrap_plain(b, width.saturating_sub(2)) {
                    lines.push((Color::Rgb { r: 248, g: 160, b: 160 }, false, format!("  ! {wl}")));
                }
            }
        }
        if let Some(ref goal) = resp.current_goal {
            lines.push((Color::Rgb { r: 137, g: 180, b: 250 }, true, "当前目标:".into()));
            for wl in wrap_plain(goal, width.saturating_sub(2)).into_iter().take(3) {
                lines.push((Color::Rgb { r: 215, g: 222, b: 238 }, false, format!("  {wl}")));
            }
        }
        if !resp.recent_user_messages.is_empty() {
            lines.push((Color::Rgb { r: 250, g: 179, b: 135 }, true, "最近用户插话:".into()));
            for msg in resp.recent_user_messages.iter().rev().take(3) {
                for wl in wrap_plain(&msg.text, width.saturating_sub(4)).into_iter().take(2) {
                    lines.push((Color::Rgb { r: 230, g: 224, b: 210 }, false, format!("  › {wl}")));
                }
            }
        }
        if !resp.recent_assistant_conclusions.is_empty() {
            lines.push((Color::Rgb { r: 166, g: 227, b: 161 }, true, "最新助手结论:".into()));
            if let Some(last) = resp.recent_assistant_conclusions.last() {
                for wl in wrap_plain(&last.text, width.saturating_sub(2)).into_iter().take(4) {
                    lines.push((Color::Rgb { r: 205, g: 214, b: 230 }, false, format!("  {wl}")));
                }
            }
        }
    } else {
        if let Some(ref u) = conv.last_user_message {
            lines.push((Color::Rgb { r: 250, g: 179, b: 135 }, true, "最近用户插话:".into()));
            for wl in wrap_plain(u, width.saturating_sub(2)).into_iter().take(3) {
                lines.push((Color::Rgb { r: 230, g: 224, b: 210 }, false, format!("  {wl}")));
            }
        }
        if let Some(ref a) = conv.last_assistant_summary {
            lines.push((Color::Rgb { r: 166, g: 227, b: 161 }, true, "最新结论:".into()));
            for wl in wrap_plain(a, width.saturating_sub(2)).into_iter().take(4) {
                lines.push((Color::Rgb { r: 205, g: 214, b: 230 }, false, format!("  {wl}")));
            }
        }
    }

    for (idx, (color, bold, text)) in lines.into_iter().take(height).enumerate() {
        execute!(out, MoveTo((x + 1) as u16, (y + idx) as u16), SetForegroundColor(color))?;
        if bold {
            execute!(out, SetAttribute(Attribute::Bold))?;
        }
        write!(out, "{}", truncate_display(&text, width))?;
        execute!(out, SetAttribute(Attribute::Reset), ResetColor)?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn draw_history_screen(
    query: &str,
    editing: bool,
    results: &[HistoryEntry],
    indexed_total: usize,
    selected: usize,
    status_msg: &str,
    cols: u16,
    rows: u16,
) -> Result<()> {
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    let cols_u = cols as usize;
    let body_rows = rows.saturating_sub(3) as usize;

    // Header
    execute!(
        out,
        MoveTo(0, 0),
        SetBackgroundColor(Color::Rgb { r: 28, g: 31, b: 42 }),
        SetForegroundColor(Color::Rgb { r: 235, g: 240, b: 255 }),
        SetAttribute(Attribute::Bold)
    )?;
    let head = format!(
        " ⌕ 全引擎历史会话 FTS5 检索  命中:{}  索引总量:{} ",
        results.len(),
        indexed_total
    );
    write!(out, "{}", pad_right(&head, cols_u))?;
    execute!(out, SetAttribute(Attribute::Reset), ResetColor)?;

    // Search input row
    execute!(
        out,
        MoveTo(0, 1),
        Clear(ClearType::CurrentLine),
        SetBackgroundColor(if editing {
            Color::Rgb { r: 38, g: 52, b: 78 }
        } else {
            Color::Rgb { r: 24, g: 26, b: 36 }
        }),
        SetForegroundColor(Color::Rgb { r: 240, g: 244, b: 255 })
    )?;
    let cursor_str = if editing { "▏" } else { "" };
    let prompt = format!(
        " 搜索词 (按 / 编辑, Enter 检索): {query}{cursor_str}"
    );
    write!(out, "{}", pad_right(&prompt, cols_u))?;
    execute!(out, ResetColor)?;

    for r in 0..body_rows {
        execute!(out, MoveTo(0, (r + 2) as u16), Clear(ClearType::CurrentLine))?;
    }

    if results.is_empty() {
        execute!(
            out,
            MoveTo(2, 3),
            SetForegroundColor(Color::Rgb { r: 140, g: 148, b: 168 })
        )?;
        write!(out, "未找到匹配的历史会话（按 / 输入关键词，或按 R 刷新索引）")?;
        execute!(out, ResetColor)?;
    } else {
        let left_w = if cols >= 94 {
            ((cols_u * 46) / 100).clamp(36, 56)
        } else {
            cols_u
        };
        let scroll = if selected >= body_rows {
            selected + 1 - body_rows
        } else {
            0
        };

        for (i, entry) in results.iter().skip(scroll).take(body_rows).enumerate() {
            let abs = scroll + i;
            let is_sel = abs == selected;
            execute!(out, MoveTo(0, (i + 2) as u16))?;
            if is_sel {
                execute!(out, SetBackgroundColor(Color::Rgb { r: 42, g: 56, b: 84 }))?;
            }
            let marker = if is_sel { "▸" } else { " " };
            let eng_upper = entry.engine.to_ascii_uppercase();
            let date_short = entry.updated_at.get(..10).unwrap_or(&entry.updated_at);
            let first_line = entry.first_prompt.lines().next().unwrap_or("(无首轮提示)");
            let row_txt = format!("{marker} {eng_upper:<6} {date_short}  {first_line}");
            execute!(
                out,
                SetForegroundColor(if is_sel {
                    Color::Rgb { r: 245, g: 247, b: 255 }
                } else {
                    Color::Rgb { r: 215, g: 220, b: 235 }
                })
            )?;
            write!(out, "{}", pad_right(&row_txt, left_w))?;
            execute!(out, ResetColor)?;
        }

        if cols >= 94
            && let Some(cur) = results.get(selected)
        {
            for r in 0..body_rows {
                execute!(
                    out,
                    MoveTo(left_w as u16, (r + 2) as u16),
                    SetForegroundColor(Color::Rgb { r: 65, g: 70, b: 86 })
                )?;
                write!(out, "│")?;
                execute!(out, ResetColor)?;
            }
            let right_x = left_w + 2;
            let right_w = cols_u.saturating_sub(right_x + 1);
            let mut dlines: Vec<(Color, bool, String)> = vec![
                (
                    Color::Rgb { r: 240, g: 244, b: 255 },
                    true,
                    format!("[{}] {}", cur.engine.to_ascii_uppercase(), cur.session_id),
                ),
                (
                    Color::Rgb { r: 140, g: 148, b: 168 },
                    false,
                    format!(
                        "目录: {}",
                        cur.cwd.as_deref().map(shorten_home).unwrap_or_else(|| "-".into())
                    ),
                ),
                (
                    Color::Rgb { r: 137, g: 180, b: 250 },
                    false,
                    format!(
                        "分支: {}  ·  消息数: {}  ·  更新: {}",
                        cur.branch.as_deref().unwrap_or("-"),
                        cur.message_count,
                        cur.updated_at
                    ),
                ),
                (
                    Color::Rgb { r: 166, g: 227, b: 161 },
                    false,
                    format!("恢复命令: {}", cur.resume_command),
                ),
                (Color::Rgb { r: 70, g: 75, b: 92 }, false, "─".repeat(right_w.min(60))),
                (Color::Rgb { r: 250, g: 179, b: 135 }, true, "完整首轮需求 (First Prompt):".into()),
            ];
            for wl in wrap_plain(&cur.first_prompt, right_w).into_iter().take(8) {
                dlines.push((Color::Rgb { r: 230, g: 234, b: 245 }, false, format!("  {wl}")));
            }
            if !cur.snippet.is_empty() {
                dlines.push((Color::Rgb { r: 196, g: 167, b: 255 }, true, "命中片段:".into()));
                for wl in wrap_plain(&cur.snippet, right_w).into_iter().take(6) {
                    dlines.push((Color::Rgb { r: 205, g: 210, b: 228 }, false, format!("  {wl}")));
                }
            }
            for (idx, (col, bold, txt)) in dlines.into_iter().take(body_rows).enumerate() {
                execute!(out, MoveTo(right_x as u16, (idx + 2) as u16), SetForegroundColor(col))?;
                if bold {
                    execute!(out, SetAttribute(Attribute::Bold))?;
                }
                write!(out, "{}", truncate_display(&txt, right_w))?;
                execute!(out, SetAttribute(Attribute::Reset), ResetColor)?;
            }
        }
    }

    // Footer
    execute!(
        out,
        MoveTo(0, rows.saturating_sub(1)),
        Clear(ClearType::CurrentLine),
        SetBackgroundColor(Color::Rgb { r: 24, g: 26, b: 34 }),
        SetForegroundColor(Color::Rgb { r: 166, g: 173, b: 200 })
    )?;
    let keys = " [/] 搜索  [j/k] 选  [Enter] 新标签恢复  [S] 分屏恢复  [R] 重建索引  [h] 返回看板  [q] 关";
    let right_f = format!(" {status_msg} ");
    let fill_f = cols_u.saturating_sub(
        UnicodeWidthStr::width(keys) + UnicodeWidthStr::width(right_f.as_str()),
    );
    write!(
        out,
        "{}{}{}",
        truncate_display(keys, cols_u),
        " ".repeat(fill_f),
        truncate_display(&right_f, cols_u.saturating_sub(UnicodeWidthStr::width(keys)))
    )?;
    execute!(out, ResetColor)?;
    out.flush()?;
    Ok(())
}

fn triage_bucket_style(bucket: TriageBucket) -> (&'static str, Color) {
    match bucket {
        TriageBucket::NeedsYou => ("需我处理 (Needs You)", Color::Rgb { r: 240, g: 160, b: 32 }),
        TriageBucket::Working => ("运行中 (Working)", Color::Rgb { r: 64, g: 156, b: 255 }),
        TriageBucket::Done => ("已完成 (Done)", Color::Rgb { r: 63, g: 185, b: 80 }),
        TriageBucket::Idle => ("空闲 (Idle)", Color::Rgb { r: 130, g: 136, b: 155 }),
    }
}

fn state_style(state: ConversationState) -> (Color, &'static str) {
    match state {
        ConversationState::AwaitingApproval => (Color::Rgb { r: 240, g: 160, b: 32 }, "等待确认"),
        ConversationState::Error => (Color::Rgb { r: 248, g: 81, b: 73 }, "报错拦截"),
        ConversationState::Working => (Color::Rgb { r: 64, g: 156, b: 255 }, "运行中"),
        ConversationState::Idle => (Color::Rgb { r: 130, g: 136, b: 155 }, "空闲"),
        ConversationState::Unknown => (Color::Rgb { r: 110, g: 114, b: 130 }, "未知"),
    }
}

fn engine_badge(engine: Engine) -> (&'static str, Color) {
    match engine {
        Engine::Claude => ("CLAUDE", Color::Rgb { r: 240, g: 160, b: 60 }),
        Engine::Agy => ("AGY", Color::Rgb { r: 88, g: 166, b: 255 }),
        Engine::Codex => ("CODEX", Color::Rgb { r: 63, g: 185, b: 80 }),
        Engine::Opencode => ("OPEN", Color::Rgb { r: 167, g: 139, b: 250 }),
        Engine::Shell => ("SHELL", Color::Rgb { r: 140, g: 146, b: 165 }),
        Engine::Other => ("OTHER", Color::Rgb { r: 120, g: 126, b: 145 }),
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

fn pad_right(text: &str, width: usize) -> String {
    let clipped = truncate_display(text, width);
    let w = UnicodeWidthStr::width(clipped.as_str());
    format!("{}{}", clipped, " ".repeat(width.saturating_sub(w)))
}

fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    let max_w = width.max(12);
    let mut out = Vec::new();
    for raw_line in text.lines() {
        let mut cur = String::new();
        let mut w = 0usize;
        for ch in raw_line.chars() {
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
            if w + cw > max_w && !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
                w = 0;
            }
            cur.push(ch);
            w += cw;
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_conv(id: &str, triage: TriageBucket, state: ConversationState) -> ConversationSummary {
        ConversationSummary {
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

        let mut safe_conv = dummy_conv("a", TriageBucket::NeedsYou, ConversationState::AwaitingApproval);
        safe_conv.approval_prompt = Some(mk_prompt(SafetyVerdict::SafeWhitelist {
            matched_commands: vec!["cargo test".into()],
        }));
        assert_eq!(build_item_badges(&safe_conv)[0].0, "[白名单可放行]");

        let mut review_conv = dummy_conv("b", TriageBucket::NeedsYou, ConversationState::AwaitingApproval);
        review_conv.approval_prompt = Some(mk_prompt(SafetyVerdict::NeedsReview {
            reasons: vec!["unknown command".into()],
        }));
        assert_eq!(build_item_badges(&review_conv)[0].0, "[需审阅]");

        let mut risk_conv = dummy_conv("c", TriageBucket::NeedsYou, ConversationState::AwaitingApproval);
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
        // Idle is collapsed behind its header, order is NeedsYou -> Working -> Done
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
}
