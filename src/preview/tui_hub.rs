use crate::config::{Config, PreviewMode};
use crate::hub::{
    ConversationState, ConversationSummary, DashboardSnapshot, Engine, HubService, InspectDepth,
    InspectRequest, InspectResponse,
};
use crate::preview::tui_md::truncate_display;
use crate::preview::{PreviewOpenOptions, open_hub_dashboard_with_opts};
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
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HubFilterMode {
    All,
    Attention,
    Working,
    Idle,
}

impl HubFilterMode {
    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Attention,
            Self::Attention => Self::Working,
            Self::Working => Self::Idle,
            Self::Idle => Self::All,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Attention => "需关注",
            Self::Working => "运行中",
            Self::Idle => "空闲",
        }
    }

    pub fn matches(self, state: ConversationState) -> bool {
        match self {
            Self::All => true,
            Self::Attention => matches!(
                state,
                ConversationState::AwaitingApproval | ConversationState::Error
            ),
            Self::Working => state == ConversationState::Working,
            Self::Idle => matches!(state, ConversationState::Idle | ConversationState::Unknown),
        }
    }
}

enum BgUpdate {
    Snapshot(Result<DashboardSnapshot>),
    Detail {
        block_id: String,
        result: Result<InspectResponse>,
    },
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

/// Interactive embedded Rex Hub live dashboard (`rexkit embed-view hub`).
pub fn run_embed_hub(session: Option<String>, cfg: Config) -> Result<()> {
    let _term = TerminalGuard::enter()?;
    let (mut cols, mut rows) = terminal::size().unwrap_or((110, 32));

    let (tx, rx) = mpsc::channel::<BgUpdate>();
    let mut snapshot: Option<DashboardSnapshot> = None;
    let mut details: HashMap<String, InspectResponse> = HashMap::new();
    let mut loading_details: HashSet<String> = HashSet::new();
    let mut selected: usize = 0;
    let mut filter = HubFilterMode::All;
    let mut status_msg = "正在拉取 Rex 对话态势...".to_string();
    let mut last_refresh = Instant::now();
    let refresh_interval = Duration::from_secs(cfg.hub.poll_interval_secs.max(5));

    spawn_snapshot_fetch(cfg.clone(), tx.clone());

    draw_hub_screen(
        snapshot.as_ref(),
        session.as_deref(),
        filter,
        selected,
        &details,
        &status_msg,
        cols,
        rows,
    )?;

    loop {
        let mut dirty = false;

        // Drain async snapshot / detail updates
        while let Ok(msg) = rx.try_recv() {
            dirty = true;
            match msg {
                BgUpdate::Snapshot(Ok(snap)) => {
                    status_msg = format!(
                        "已更新 {} · 共 {} 个对话",
                        Local::now().format("%H:%M:%S"),
                        snap.total
                    );
                    snapshot = Some(snap);
                    last_refresh = Instant::now();
                    let visible = filtered_conversations(snapshot.as_ref(), session.as_deref(), filter);
                    if !visible.is_empty() {
                        selected = selected.min(visible.len() - 1);
                        let bid = visible[selected].block_id.clone();
                        let sid = visible[selected].session_id.clone();
                        maybe_fetch_detail(&cfg, &sid, &bid, &details, &mut loading_details, &tx);
                    } else {
                        selected = 0;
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
            }
        }

        // Periodic auto-refresh
        if last_refresh.elapsed() >= refresh_interval {
            last_refresh = Instant::now();
            spawn_snapshot_fetch(cfg.clone(), tx.clone());
        }

        if dirty {
            draw_hub_screen(
                snapshot.as_ref(),
                session.as_deref(),
                filter,
                selected,
                &details,
                &status_msg,
                cols,
                rows,
            )?;
        }

        if !event::poll(Duration::from_millis(80))? {
            continue;
        }

        let visible_len = filtered_conversations(snapshot.as_ref(), session.as_deref(), filter).len();

        match event::read()? {
            Event::Resize(nc, nr) => {
                cols = nc;
                rows = nr;
            }
            Event::Mouse(me) => match me.kind {
                MouseEventKind::ScrollDown if visible_len > 0 => {
                    selected = (selected + 1).min(visible_len - 1);
                    if let Some(item) =
                        filtered_conversations(snapshot.as_ref(), session.as_deref(), filter)
                            .get(selected)
                    {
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
                MouseEventKind::ScrollUp if visible_len > 0 => {
                    selected = selected.saturating_sub(1);
                    if let Some(item) =
                        filtered_conversations(snapshot.as_ref(), session.as_deref(), filter)
                            .get(selected)
                    {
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
                match code {
                    KeyCode::Char('q') | KeyCode::Esc => break,
                    KeyCode::Char('j') | KeyCode::Down => {
                        if visible_len > 0 {
                            selected = (selected + 1).min(visible_len - 1);
                            if let Some(item) = filtered_conversations(
                                snapshot.as_ref(),
                                session.as_deref(),
                                filter,
                            )
                            .get(selected)
                            {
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
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        if visible_len > 0 {
                            selected = selected.saturating_sub(1);
                            if let Some(item) = filtered_conversations(
                                snapshot.as_ref(),
                                session.as_deref(),
                                filter,
                            )
                            .get(selected)
                            {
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
                    }
                    KeyCode::Char('f') => {
                        filter = filter.next();
                        selected = 0;
                        if let Some(item) =
                            filtered_conversations(snapshot.as_ref(), session.as_deref(), filter)
                                .first()
                        {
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
                    KeyCode::Char('r') => {
                        details.clear();
                        loading_details.clear();
                        status_msg = "正在刷新...".into();
                        last_refresh = Instant::now();
                        spawn_snapshot_fetch(cfg.clone(), tx.clone());
                    }
                    KeyCode::Enter => {
                        if let Some(item) =
                            filtered_conversations(snapshot.as_ref(), session.as_deref(), filter)
                                .get(selected)
                        {
                            match RexClient::new().focus_block(&item.session_id, &item.block_id) {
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
            _ => continue,
        }

        draw_hub_screen(
            snapshot.as_ref(),
            session.as_deref(),
            filter,
            selected,
            &details,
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

pub fn filtered_conversations<'a>(
    snapshot: Option<&'a DashboardSnapshot>,
    session_filter: Option<&str>,
    filter: HubFilterMode,
) -> Vec<&'a ConversationSummary> {
    let Some(snap) = snapshot else {
        return Vec::new();
    };
    snap.conversations
        .iter()
        .filter(|c| filter.matches(c.state))
        .filter(|c| match session_filter {
            Some(sf) if !sf.is_empty() => c.session_id == sf || c.session_label == sf,
            _ => true,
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
fn draw_hub_screen(
    snapshot: Option<&DashboardSnapshot>,
    session_filter: Option<&str>,
    filter: HubFilterMode,
    selected: usize,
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
        format!(
            " ◎ Rex Hub 态势  [筛选: {}]  全部:{}  确认:{}  报错:{}  运行:{}  空闲:{} ",
            filter.label(),
            s.total,
            s.counts.awaiting_approval,
            s.counts.error,
            s.counts.working,
            s.counts.idle
        )
    } else {
        format!(" ◎ Rex Hub 态势  [筛选: {}]  加载中... ", filter.label())
    };
    let h_line = pad_right(&counts_str, cols_u);
    write!(out, "{h_line}")?;
    execute!(out, SetAttribute(Attribute::Reset), ResetColor)?;

    let items = filtered_conversations(snapshot, session_filter, filter);
    let selected_item = items.get(selected).copied();
    let unread_blocks: HashSet<&str> = snapshot
        .map(|s| {
            s.recent_interventions
                .iter()
                .filter_map(|u| u.block_id.as_deref())
                .collect()
        })
        .unwrap_or_default();

    // Clear body
    for r in 0..body_rows {
        execute!(out, MoveTo(0, (r + 1) as u16), Clear(ClearType::CurrentLine))?;
    }

    if cols >= 92 {
        // Side-by-side split layout: Left list (46%), Right detail (54%)
        let left_w = ((cols_u * 46) / 100).clamp(36, 58);
        let right_x = left_w + 1;
        let right_w = cols_u.saturating_sub(right_x + 1);

        draw_list_pane(
            &mut out,
            &items,
            selected,
            &unread_blocks,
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
            selected_item,
            selected_item.and_then(|it| details.get(&it.block_id)),
            right_x,
            1,
            right_w,
            body_rows,
        )?;
    } else {
        // Stacked layout for narrow split panes
        let list_h = (body_rows / 2).max(5);
        let detail_y = 1 + list_h + 1;
        let detail_h = body_rows.saturating_sub(list_h + 1);

        draw_list_pane(&mut out, &items, selected, &unread_blocks, 0, 1, cols_u, list_h)?;
        execute!(
            out,
            MoveTo(0, (1 + list_h) as u16),
            SetForegroundColor(Color::Rgb { r: 65, g: 70, b: 86 })
        )?;
        write!(out, "{}", "─".repeat(cols_u))?;
        execute!(out, ResetColor)?;
        draw_detail_pane(
            &mut out,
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
        SetBackgroundColor(Color::Rgb { r: 24, g: 26, b: 34 }),
        SetForegroundColor(Color::Rgb { r: 166, g: 173, b: 200 })
    )?;
    let keys = " [j/k] 选择  [Enter] 跳转Rex  [f] 筛选  [r] 刷新  [w] 独立窗口  [q] 关闭";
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
fn draw_list_pane<W: Write>(
    out: &mut W,
    items: &[&ConversationSummary],
    selected: usize,
    unread_blocks: &HashSet<&str>,
    x: usize,
    y: usize,
    width: usize,
    height: usize,
) -> Result<()> {
    if items.is_empty() {
        execute!(
            out,
            MoveTo((x + 1) as u16, (y + 1) as u16),
            SetForegroundColor(Color::Rgb { r: 130, g: 136, b: 155 })
        )?;
        write!(out, "暂无匹配对话")?;
        execute!(out, ResetColor)?;
        return Ok(());
    }

    let scroll = if selected >= height {
        selected + 1 - height
    } else {
        0
    };

    for (row_idx, item) in items.iter().skip(scroll).take(height).enumerate() {
        let abs_idx = scroll + row_idx;
        let is_sel = abs_idx == selected;
        execute!(out, MoveTo(x as u16, (y + row_idx) as u16))?;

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
        let unread_tag = if unread_blocks.contains(item.block_id.as_str()) {
            " [新插话]"
        } else {
            ""
        };

        execute!(out, SetForegroundColor(Color::Rgb { r: 137, g: 180, b: 250 }))?;
        write!(out, "{marker}")?;
        execute!(out, SetForegroundColor(lamp_color))?;
        write!(out, "● ")?;
        execute!(out, SetForegroundColor(eng_color), SetAttribute(Attribute::Bold))?;
        write!(out, "{eng_tag:<6} ")?;
        execute!(out, SetAttribute(Attribute::Reset))?;

        let used = 10; // marker(1) + dot(2) + engine(6) + space(1)
        let rem = width.saturating_sub(used);
        let unread_w = UnicodeWidthStr::width(unread_tag);
        let show_unread = !unread_tag.is_empty() && rem >= unread_w + 6;
        let text_budget = if show_unread {
            rem.saturating_sub(unread_w)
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
        let written_w = label_w + branch_w + if show_unread { unread_w } else { 0 };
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

        if show_unread {
            execute!(out, SetAttribute(Attribute::Reset))?;
            if is_sel {
                execute!(out, SetBackgroundColor(Color::Rgb { r: 42, g: 56, b: 84 }))?;
            }
            execute!(out, SetForegroundColor(Color::Rgb { r: 240, g: 160, b: 60 }))?;
            write!(out, "{unread_tag}")?;
        }

        if trailing_pad > 0 {
            if is_sel {
                execute!(out, SetBackgroundColor(Color::Rgb { r: 42, g: 56, b: 84 }))?;
            }
            write!(out, "{}", " ".repeat(trailing_pad))?;
        }
        execute!(out, SetAttribute(Attribute::Reset), ResetColor)?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn draw_detail_pane<W: Write>(
    out: &mut W,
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

    lines.push((
        Color::Rgb { r: 240, g: 244, b: 255 },
        true,
        format!("{}  [{}]", conv.label, short_block_suffix(&conv.block_id)),
    ));
    lines.push((
        state_color,
        true,
        format!(
            "● {} · {} · {} ({})",
            state_label,
            conv.engine.as_str(),
            conv.session_label,
            conv.state_reason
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

    if let Some(ref osc) = conv.osc_status {
        let msg = osc.msg.as_deref().or(osc.title.as_deref()).unwrap_or("");
        if !msg.is_empty() {
            lines.push((
                Color::Rgb { r: 196, g: 167, b: 255 },
                false,
                format!("OSC:  [{}] {}", osc.state, msg),
            ));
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

    #[test]
    fn short_block_suffix_extracts_unique_tail() {
        assert_eq!(
            short_block_suffix("block:019d2038-1b14-7c90-9f51-abcdef123456"),
            "ef123456"
        );
        assert_eq!(short_block_suffix("block:abc"), "abc");
    }

    #[test]
    fn hub_filter_mode_cycles_and_matches_states() {
        assert_eq!(HubFilterMode::All.next(), HubFilterMode::Attention);
        assert_eq!(HubFilterMode::Attention.next(), HubFilterMode::Working);
        assert_eq!(HubFilterMode::Working.next(), HubFilterMode::Idle);
        assert_eq!(HubFilterMode::Idle.next(), HubFilterMode::All);

        assert!(HubFilterMode::Attention.matches(ConversationState::AwaitingApproval));
        assert!(HubFilterMode::Attention.matches(ConversationState::Error));
        assert!(!HubFilterMode::Attention.matches(ConversationState::Working));
        assert!(HubFilterMode::Working.matches(ConversationState::Working));
        assert!(HubFilterMode::Idle.matches(ConversationState::Idle));
    }
}
