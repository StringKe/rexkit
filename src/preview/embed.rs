use crate::config::{Config, PreviewMode};
use crate::preview::ipc::{PreviewRequest, PreviewResult, open_request_window};
use crate::preview::kitty::{
    TerminalGeometry, clear_kitty_images, draw_kitty_png, fit_image_cells, png_dimensions,
};
use crate::preview::tui_md::{
    ExternalOpenAction, format_footer_bar, resolve_external_open, truncate_display,
};
use crate::preview::{PreviewOpenOptions, open_mermaid_with_opts};
use crate::rex_client::{FlatBlock, RexClient};
use anyhow::{Context, Result, anyhow};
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
use serde_json::{Value, json};
use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use unicode_width::UnicodeWidthStr;
use uuid::Uuid;

/// Route a `PreviewRequest` according to its effective `PreviewMode` (`Split` / `Float` / `Window`),
/// automatically falling back to `Window` if Rex is unavailable or no active session exists.
pub fn open_request_routed(req: PreviewRequest, cfg: &Config) -> Result<PreviewResult> {
    open_request_routed_with_fns(
        req,
        cfg,
        |r, mode, c| try_open_embedded(r, mode, c),
        |r, c| open_request_window(r, c),
    )
}

fn open_request_routed_with_fns<FE, FW>(
    req: PreviewRequest,
    cfg: &Config,
    embed_fn: FE,
    window_fn: FW,
) -> Result<PreviewResult>
where
    FE: FnOnce(&PreviewRequest, PreviewMode, &Config) -> Result<PreviewResult>,
    FW: FnOnce(PreviewRequest, &Config) -> Result<PreviewResult>,
{
    let mode = effective_mode(&req, cfg);
    if matches!(req, PreviewRequest::Focus) || mode == PreviewMode::Window {
        return window_fn(req, cfg);
    }

    match embed_fn(&req, mode, cfg) {
        Ok(res) => Ok(res),
        Err(embed_err) => {
            let mut fallback_req = req.clone();
            fallback_req.set_mode(Some(PreviewMode::Window));
            let mut res = window_fn(fallback_req, cfg).with_context(|| {
                format!("embedded preview failed ({embed_err}) and window fallback also failed")
            })?;
            res.mode = "window_fallback".into();
            res.message = Some(format!(
                "内嵌预览不可用（{embed_err}），已自动回退到独立窗口模式"
            ));
            Ok(res)
        }
    }
}

pub fn effective_mode(req: &PreviewRequest, cfg: &Config) -> PreviewMode {
    match req {
        PreviewRequest::Focus => PreviewMode::Window,
        _ => req.requested_mode().unwrap_or(cfg.preview.mode),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EmbedToggleAction {
    /// Target window already displays a matching embedded pane -> close it (Toggle Off).
    CloseInCurrentWindow { to_close: Vec<(String, String)> },
    /// Matching embedded pane(s) exist only in other windows/sessions -> close them, then open here (Move Here).
    MoveToCurrentWindow { to_close: Vec<(String, String)> },
    /// A different managed preview pane already exists in the current window under split mode ->
    /// close it before opening the new preview (at most one preview split per window).
    ReplaceInCurrentWindow { to_close: Vec<(String, String)> },
    /// No matching embedded pane exists anywhere -> open fresh (Toggle On).
    OpenFresh,
}

/// Allowlist of RexKit-managed embedded pane labels so ordinary user terminals are never closed.
pub(crate) fn is_managed_embed_label(label: &str) -> bool {
    label == "hub-dashboard"
        || label == "hub-history"
        || label.starts_with("md:")
        || label.starts_with("mermaid:")
        || label.starts_with("diff:")
}

/// Decide whether invoking an embedded preview should Toggle Off, Move Here, Replace or Open Fresh.
#[cfg(test)]
pub(crate) fn decide_embed_toggle_action(
    blocks: &[FlatBlock],
    target_session_id: &str,
    target_window_id: Option<&str>,
    label: &str,
) -> EmbedToggleAction {
    decide_embed_toggle_action_with_mode(
        blocks,
        target_session_id,
        target_window_id,
        label,
        PreviewMode::Split,
    )
}

/// Same as [`decide_embed_toggle_action`], aware of the active preview mode.
///
/// In `split` mode RexKit keeps at most one managed preview pane per window: opening a
/// different `.md`/preview replaces the existing preview pane in the current window instead of
/// stacking another split. `float`/`window` keep independent panes.
pub(crate) fn decide_embed_toggle_action_with_mode(
    blocks: &[FlatBlock],
    target_session_id: &str,
    target_window_id: Option<&str>,
    label: &str,
    mode: PreviewMode,
) -> EmbedToggleAction {
    if !is_managed_embed_label(label) {
        return EmbedToggleAction::OpenFresh;
    }

    let is_in_current = |b: &FlatBlock| -> bool {
        if b.session_id != target_session_id {
            return false;
        }
        match target_window_id {
            Some(wid) if !wid.is_empty() => b.window_id == wid,
            _ => b.is_active_window,
        }
    };

    let matching: Vec<&FlatBlock> = blocks.iter().filter(|b| b.block_label == label).collect();
    let all_pairs: Vec<(String, String)> = matching
        .iter()
        .map(|b| (b.session_id.clone(), b.block_id.clone()))
        .collect();
    let has_in_current = matching.iter().any(|b| is_in_current(b));

    if has_in_current {
        return EmbedToggleAction::CloseInCurrentWindow {
            to_close: all_pairs,
        };
    }

    if mode == PreviewMode::Split {
        let mut to_close = all_pairs.clone();
        for b in blocks {
            if is_in_current(b)
                && is_managed_embed_label(&b.block_label)
                && b.block_label != label
            {
                let pair = (b.session_id.clone(), b.block_id.clone());
                if !to_close.contains(&pair) {
                    to_close.push(pair);
                }
            }
        }
        if !to_close.is_empty() {
            return if matching.is_empty() {
                EmbedToggleAction::ReplaceInCurrentWindow { to_close }
            } else {
                EmbedToggleAction::MoveToCurrentWindow { to_close }
            };
        }
    }

    if !all_pairs.is_empty() {
        EmbedToggleAction::MoveToCurrentWindow {
            to_close: all_pairs,
        }
    } else {
        EmbedToggleAction::OpenFresh
    }
}

struct EmbedToggleLockGuard {
    #[cfg(unix)]
    _file: fs::File,
}

impl EmbedToggleLockGuard {
    fn acquire() -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            unsafe extern "C" {
                fn flock(fd: i32, operation: i32) -> i32;
            }
            const LOCK_EX: i32 = 2;

            let dir = Config::data_dir();
            let _ = fs::create_dir_all(&dir);
            let lock_path = dir.join("embed-toggle.lock");
            let file = fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&lock_path)
                .ok()?;
            let _ = unsafe { flock(file.as_raw_fd(), LOCK_EX) };
            Some(Self { _file: file })
        }
        #[cfg(not(unix))]
        {
            Some(Self {})
        }
    }
}

fn preview_embed_label(req: &PreviewRequest) -> Option<String> {
    match req {
        PreviewRequest::MarkdownFile { path, title, .. } => {
            let abs = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            let file_title = title.clone().unwrap_or_else(|| {
                abs.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Markdown")
                    .to_string()
            });
            Some(format!("md:{file_title}"))
        }
        PreviewRequest::MarkdownContent { title, .. } => Some(format!("md:{title}")),
        PreviewRequest::Mermaid { title, .. } => Some(format!("mermaid:{title}")),
        PreviewRequest::HubDashboard { .. } => Some("hub-dashboard".into()),
        PreviewRequest::DiffReview { path, title, .. } => {
            let abs = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            let resolved_title = title.clone().unwrap_or_else(|| {
                let name = abs
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Diff");
                format!("Diff · {name}")
            });
            Some(format!("diff:{resolved_title}"))
        }
        PreviewRequest::Focus => None,
    }
}

fn try_open_embedded(
    req: &PreviewRequest,
    mode: PreviewMode,
    cfg: &Config,
) -> Result<PreviewResult> {
    // Serialize rapid shortcut presses to prevent duplicate split/float panes.
    let _lock = EmbedToggleLockGuard::acquire();

    let rex = RexClient::new();
    let (session_id, mut block_id) = resolve_rex_anchor(&rex, req.session_id(), req.block_id())?;
    let all_blocks = rex.list_all_blocks().unwrap_or_default();

    let target_window_id: Option<String> = block_id
        .as_deref()
        .and_then(|bid| {
            all_blocks
                .iter()
                .find(|b| b.block_id == bid)
                .map(|b| b.window_id.clone())
        })
        .or_else(|| {
            all_blocks
                .iter()
                .find(|b| b.session_id == session_id && b.is_active_window && b.is_focused)
                .or_else(|| {
                    all_blocks
                        .iter()
                        .find(|b| b.session_id == session_id && b.is_active_window)
                })
                .map(|b| b.window_id.clone())
        })
        .or_else(|| {
            block_id
                .as_deref()
                .and_then(|bid| rex.find_window_for_block(&session_id, bid).ok().flatten())
        });

    if let Some(planned_label) = preview_embed_label(req) {
        match decide_embed_toggle_action_with_mode(
            &all_blocks,
            &session_id,
            target_window_id.as_deref(),
            &planned_label,
            mode,
        ) {
            EmbedToggleAction::CloseInCurrentWindow { to_close } => {
                let mut last_closed = String::new();
                for (sid, bid) in to_close {
                    let _ = rex.close_block(&sid, &bid);
                    last_closed = bid;
                }
                return Ok(PreviewResult {
                    ok: true,
                    tab_id: last_closed,
                    mode: "closed".into(),
                    url: None,
                    message: Some(format!("已关闭当前显示的 {planned_label}")),
                });
            }
            EmbedToggleAction::MoveToCurrentWindow { to_close }
            | EmbedToggleAction::ReplaceInCurrentWindow { to_close } => {
                let closed_ids: std::collections::HashSet<&str> =
                    to_close.iter().map(|(_, bid)| bid.as_str()).collect();
                for (sid, bid) in &to_close {
                    let _ = rex.close_block(sid, bid);
                }
                if let Some(ref cur_bid) = block_id
                    && closed_ids.contains(cur_bid.as_str())
                {
                    block_id = all_blocks
                        .iter()
                        .find(|b| {
                            b.session_id == session_id
                                && target_window_id
                                    .as_deref()
                                    .map(|w| b.window_id == w)
                                    .unwrap_or(b.is_active_window)
                                && !closed_ids.contains(b.block_id.as_str())
                        })
                        .map(|b| b.block_id.clone());
                }
            }
            EmbedToggleAction::OpenFresh => {}
        }
    }

    let exe = std::env::current_exe()
        .context("failed to resolve current rexkit executable")?
        .to_string_lossy()
        .into_owned();

    let (label, command, cwd) = build_embed_command(&exe, req, cfg)?;
    let resp = match mode {
        PreviewMode::Split => rex.new_split_block(
            &session_id,
            block_id.as_deref().unwrap_or(""),
            "horizontal",
            cfg.preview.split_ratio,
            &label,
            &command,
            cwd.as_deref(),
        )?,
        PreviewMode::Float => rex.new_floating_layer(
            &session_id,
            target_window_id.as_deref(),
            cfg.preview.float_bounds,
            &label,
            &command,
            cwd.as_deref(),
        )?,
        PreviewMode::Window => unreachable!("handled by caller"),
    };

    let created_id = extract_created_id(&resp).unwrap_or_else(|| format!("embed-{}", short_id()));
    let mode_str = match mode {
        PreviewMode::Split => "split",
        PreviewMode::Float => "float",
        PreviewMode::Window => "window",
    };

    Ok(PreviewResult {
        ok: true,
        tab_id: created_id,
        mode: mode_str.into(),
        url: None,
        message: Some(format!("已在 Rex {mode_str} 模式打开 {label}")),
    })
}

fn resolve_rex_anchor(
    rex: &RexClient,
    req_session: Option<&str>,
    req_block: Option<&str>,
) -> Result<(String, Option<String>)> {
    let mut session = req_session
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| std::env::var("REX_SESSION").ok().filter(|s| !s.trim().is_empty()));
    let mut block = req_block
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| std::env::var("REX_BLOCK").ok().filter(|s| !s.trim().is_empty()));

    if session.is_none() || block.is_none() {
        if let Ok(me) = rex.whoami() {
            if session.is_none() {
                session = me.session_id.filter(|s| !s.trim().is_empty());
            }
            if block.is_none() {
                block = me.block_id.filter(|s| !s.trim().is_empty());
            }
        }
    }

    if session.is_none() || block.is_none() {
        if let Ok(blocks) = rex.list_all_blocks()
            && let Some((picked_sid, picked_bid)) =
                pick_anchor_from_blocks(&blocks, session.as_deref(), block.as_deref())
        {
            session = Some(picked_sid);
            if block.is_none() {
                block = picked_bid;
            }
        }
    }

    let sid = session.ok_or_else(|| anyhow!("未检测到活跃 Rex 会话"))?;
    Ok((sid, block))
}

/// Choose the best `(session_id, block_id)` anchor from all known Rex blocks when
/// `Rex.app` triggers an action without `REX_SESSION`/`REX_BLOCK` env vars.
pub(crate) fn pick_anchor_from_blocks(
    blocks: &[FlatBlock],
    session_hint: Option<&str>,
    block_hint: Option<&str>,
) -> Option<(String, Option<String>)> {
    if let Some(bid) = block_hint.filter(|s| !s.trim().is_empty()) {
        if let Some(found) = blocks.iter().find(|b| b.block_id == bid) {
            return Some((found.session_id.clone(), Some(found.block_id.clone())));
        }
        if let Some(sid) = session_hint.filter(|s| !s.trim().is_empty()) {
            return Some((sid.to_string(), Some(bid.to_string())));
        }
    }

    if let Some(sid) = session_hint.filter(|s| !s.trim().is_empty()) {
        let in_session = |b: &&FlatBlock| b.session_id == sid || b.session_label == sid;
        let chosen = blocks
            .iter()
            .find(|b| in_session(b) && b.is_active_window && b.is_focused)
            .or_else(|| blocks.iter().find(|b| in_session(b) && b.is_active_window))
            .or_else(|| blocks.iter().find(|b| in_session(b)));
        return Some((
            chosen.map(|b| b.session_id.clone()).unwrap_or_else(|| sid.to_string()),
            chosen.map(|b| b.block_id.clone()),
        ));
    }

    let active = blocks
        .iter()
        .find(|b| b.is_active_window && b.is_focused)
        .or_else(|| blocks.iter().find(|b| b.is_active_window))
        .or_else(|| blocks.first())?;
    Some((active.session_id.clone(), Some(active.block_id.clone())))
}

fn build_embed_command(
    exe: &str,
    req: &PreviewRequest,
    cfg: &Config,
) -> Result<(String, Vec<String>, Option<String>)> {
    match req {
        PreviewRequest::MarkdownFile {
            path,
            anchor,
            title,
            watch,
            ..
        } => {
            let abs = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            let file_title = title.clone().unwrap_or_else(|| {
                abs.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Markdown")
                    .to_string()
            });
            let mut cmd = vec![
                exe.to_string(),
                "embed-view".into(),
                "md".into(),
                abs.to_string_lossy().into_owned(),
                "--title".into(),
                file_title.clone(),
            ];
            if let Some(anc) = anchor {
                cmd.push("--anchor".into());
                cmd.push(anc.clone());
            }
            if !(*watch && cfg.preview.watch_files) {
                cmd.push("--no-watch".into());
            }
            let cwd = abs.parent().map(|p| p.to_string_lossy().into_owned());
            Ok((format!("md:{file_title}"), cmd, cwd))
        }
        PreviewRequest::MarkdownContent { content, title, .. } => {
            let cached = write_embed_cache("md", content)?;
            let cmd = vec![
                exe.to_string(),
                "embed-view".into(),
                "md".into(),
                cached.to_string_lossy().into_owned(),
                "--title".into(),
                title.clone(),
                "--no-watch".into(),
                "--cleanup".into(),
            ];
            Ok((format!("md:{title}"), cmd, None))
        }
        PreviewRequest::Mermaid { code, title, .. } => {
            let cached = write_embed_cache("mmd", code)?;
            let cmd = vec![
                exe.to_string(),
                "embed-view".into(),
                "mermaid".into(),
                cached.to_string_lossy().into_owned(),
                "--title".into(),
                title.clone(),
                "--cleanup".into(),
            ];
            Ok((format!("mermaid:{title}"), cmd, None))
        }
        PreviewRequest::HubDashboard { session_id, .. } => {
            let mut cmd = vec![exe.to_string(), "embed-view".into(), "hub".into()];
            if let Some(sid) = session_id.as_deref().filter(|s| !s.is_empty()) {
                let _ = sid;
            }
            let _ = &mut cmd;
            Ok(("hub-dashboard".into(), cmd, None))
        }
        PreviewRequest::DiffReview {
            path,
            base_ref,
            target_agent,
            title,
            ..
        } => {
            let abs = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            let resolved_title = title.clone().unwrap_or_else(|| {
                let name = abs
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Diff");
                format!("Diff · {name}")
            });
            let mut cmd = vec![
                exe.to_string(),
                "embed-view".into(),
                "diff".into(),
                abs.to_string_lossy().into_owned(),
                "--title".into(),
                resolved_title.clone(),
            ];
            if let Some(base) = base_ref.as_deref().filter(|s| !s.is_empty()) {
                cmd.push("--base".into());
                cmd.push(base.to_string());
            }
            if let Some(target) = target_agent.as_deref().filter(|s| !s.is_empty()) {
                cmd.push("--target-agent".into());
                cmd.push(target.to_string());
            }
            let cwd = Some(abs.to_string_lossy().into_owned());
            Ok((format!("diff:{resolved_title}"), cmd, cwd))
        }
        PreviewRequest::Focus => Err(anyhow!("Focus request is window-only")),
    }
}

pub fn write_embed_cache(ext: &str, content: &str) -> Result<PathBuf> {
    let dir = Config::embed_cache_dir();
    fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create embed cache dir {}", dir.display()))?;
    let path = dir.join(format!("{}.{}", Uuid::new_v4(), ext));
    fs::write(&path, content)
        .with_context(|| format!("failed to write embed cache file {}", path.display()))?;
    Ok(path)
}

fn extract_created_id(val: &Value) -> Option<String> {
    for key in ["block_id", "layer_id", "id"] {
        if let Some(s) = val.get(key).and_then(|v| v.as_str()) {
            return Some(s.to_string());
        }
    }
    if let Some(block) = val.get("block") {
        for key in ["block_id", "id"] {
            if let Some(s) = block.get(key).and_then(|v| v.as_str()) {
                return Some(s.to_string());
            }
        }
    }
    if let Some(blocks) = val.get("blocks").and_then(|v| v.as_array()) {
        if let Some(first) = blocks.first() {
            if let Some(s) = first
                .get("block_id")
                .or_else(|| first.get("id"))
                .and_then(|v| v.as_str())
            {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn short_id() -> String {
    Uuid::new_v4().to_string()[..8].to_string()
}

// =============================================================================
// Embedded Mermaid Renderer (`embed-view mermaid`) using mmdc + Kitty Graphics
// =============================================================================

#[derive(Debug)]
enum MermaidRenderOutcome {
    Png {
        bytes: Vec<u8>,
        width: u32,
        height: u32,
    },
    Unavailable(String),
}

struct MermaidTerminalGuard;

impl MermaidTerminalGuard {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode().context("failed to enable raw terminal mode")?;
        let mut out = io::stdout();
        execute!(out, EnterAlternateScreen, EnableMouseCapture, Hide)?;
        Ok(Self)
    }
}

impl Drop for MermaidTerminalGuard {
    fn drop(&mut self) {
        let mut out = io::stdout();
        let _ = clear_kitty_images(&mut out);
        let _ = execute!(out, Show, DisableMouseCapture, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

struct CleanupGuard(Option<PathBuf>);
impl Drop for CleanupGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = fs::remove_file(p);
        }
    }
}

/// Exit reason for the embedded Mermaid TUI loop so callers (e.g. `tui_md` inline modal)
/// can close the parent sidebar pane consistently when the diagram was popped out to a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MermaidLoopExit {
    Closed,
    OpenedInWindow,
}

/// Interactive embedded Mermaid viewer (`rexkit embed-view mermaid`).
pub fn run_embed_mermaid(
    path: PathBuf,
    title: Option<String>,
    cleanup: bool,
    cfg: Config,
) -> Result<()> {
    let _cleanup = CleanupGuard(if cleanup { Some(path.clone()) } else { None });
    let code = fs::read_to_string(&path)
        .with_context(|| format!("failed to read mermaid file {}", path.display()))?;
    let display_title = title.unwrap_or_else(|| {
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Mermaid 图表")
            .to_string()
    });

    let _term = MermaidTerminalGuard::enter()?;
    let _ = run_mermaid_tui_loop(&code, &display_title, &cfg)?;
    Ok(())
}

/// Modal helper invoked when pressing `m` inside `embed-view md` (terminal already in raw/alt screen).
pub fn run_mermaid_inline_modal(
    code: &str,
    title: &str,
    cfg: &Config,
) -> Result<MermaidLoopExit> {
    let res = run_mermaid_tui_loop(code, title, cfg);
    let mut out = io::stdout();
    let _ = clear_kitty_images(&mut out);
    let _ = execute!(out, Clear(ClearType::All));
    res
}

fn run_mermaid_tui_loop(code: &str, title: &str, cfg: &Config) -> Result<MermaidLoopExit> {
    let mut geom = TerminalGeometry::query();
    let mut status_msg = "正在渲染 Mermaid 高清图...".to_string();
    draw_mermaid_loading(title, &status_msg, geom)?;

    let mut rendered = render_mermaid_png(code, target_render_size(geom));
    // Re-query terminal size after mmdc finishes because Rex split/float resize may settle
    // while rendering was in progress.
    geom = TerminalGeometry::query();
    let mut show_source = !matches!(rendered, MermaidRenderOutcome::Png { .. });
    let mut scroll: usize = 0;

    status_msg = match &rendered {
        MermaidRenderOutcome::Png { width, height, .. } => {
            format!("Kitty 图形协议 · {width}×{height}px")
        }
        MermaidRenderOutcome::Unavailable(reason) => format!("源码回退 · {reason}"),
    };

    draw_mermaid_screen(code, title, &rendered, show_source, scroll, &status_msg, geom)?;

    loop {
        if !event::poll(Duration::from_millis(80))? {
            let latest = TerminalGeometry::query();
            if latest.cols != geom.cols || latest.rows != geom.rows {
                geom = latest;
                draw_mermaid_screen(code, title, &rendered, show_source, scroll, &status_msg, geom)?;
            }
            continue;
        }
        match event::read()? {
            Event::Resize(nc, nr) => {
                let mut latest = TerminalGeometry::query();
                if nc > 0 {
                    latest.cols = nc;
                }
                if nr > 0 {
                    latest.rows = nr;
                }
                geom = latest;
                draw_mermaid_screen(code, title, &rendered, show_source, scroll, &status_msg, geom)?;
            }
            Event::Mouse(me) => {
                if show_source {
                    let max_scroll = code.lines().count().saturating_sub(geom.rows.saturating_sub(6) as usize);
                    match me.kind {
                        MouseEventKind::ScrollDown => scroll = (scroll + 3).min(max_scroll),
                        MouseEventKind::ScrollUp => scroll = scroll.saturating_sub(3),
                        _ => continue,
                    }
                    draw_mermaid_screen(code, title, &rendered, show_source, scroll, &status_msg, geom)?;
                }
            }
            Event::Key(KeyEvent {
                code: kcode,
                modifiers,
                kind: KeyEventKind::Press,
                ..
            }) => {
                if modifiers.contains(KeyModifiers::CONTROL) && kcode == KeyCode::Char('c') {
                    break;
                }
                match kcode {
                    KeyCode::Char('q') | KeyCode::Esc => break,
                    KeyCode::Char('s') => {
                        show_source = !show_source;
                        scroll = 0;
                        draw_mermaid_screen(
                            code,
                            title,
                            &rendered,
                            show_source,
                            scroll,
                            &status_msg,
                            geom,
                        )?;
                    }
                    KeyCode::Char('r') => {
                        geom = TerminalGeometry::query();
                        draw_mermaid_loading(title, "正在重新渲染 Mermaid...", geom)?;
                        rendered = render_mermaid_png(code, target_render_size(geom));
                        show_source = !matches!(rendered, MermaidRenderOutcome::Png { .. });
                        status_msg = match &rendered {
                            MermaidRenderOutcome::Png { width, height, .. } => {
                                format!("已重绘 · {width}×{height}px")
                            }
                            MermaidRenderOutcome::Unavailable(reason) => {
                                format!("源码回退 · {reason}")
                            }
                        };
                        draw_mermaid_screen(
                            code,
                            title,
                            &rendered,
                            show_source,
                            scroll,
                            &status_msg,
                            geom,
                        )?;
                    }
                    KeyCode::Char('w') => {
                        let opts = PreviewOpenOptions {
                            mode: Some(PreviewMode::Window),
                            title: Some(title.to_string()),
                            ..Default::default()
                        };
                        match resolve_external_open(
                            open_mermaid_with_opts(code, opts, cfg),
                            "独立窗口打开失败",
                        ) {
                            ExternalOpenAction::CloseSidebar => {
                                return Ok(MermaidLoopExit::OpenedInWindow);
                            }
                            ExternalOpenAction::KeepOpenWithError(msg) => {
                                status_msg = msg;
                                draw_mermaid_screen(
                                    code,
                                    title,
                                    &rendered,
                                    show_source,
                                    scroll,
                                    &status_msg,
                                    geom,
                                )?;
                            }
                        }
                    }
                    KeyCode::Char('j') | KeyCode::Down if show_source => {
                        let max_scroll =
                            code.lines().count().saturating_sub(geom.rows.saturating_sub(6) as usize);
                        scroll = (scroll + 1).min(max_scroll);
                        draw_mermaid_screen(
                            code,
                            title,
                            &rendered,
                            show_source,
                            scroll,
                            &status_msg,
                            geom,
                        )?;
                    }
                    KeyCode::Char('k') | KeyCode::Up if show_source => {
                        scroll = scroll.saturating_sub(1);
                        draw_mermaid_screen(
                            code,
                            title,
                            &rendered,
                            show_source,
                            scroll,
                            &status_msg,
                            geom,
                        )?;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    Ok(MermaidLoopExit::Closed)
}

fn target_render_size(geom: TerminalGeometry) -> u32 {
    let (cw, ch) = geom.cell_pixel_size();
    let w = (geom.cols as f64 * cw) as u32;
    let h = (geom.rows.saturating_sub(2) as f64 * ch) as u32;
    w.max(h).clamp(800, 2000)
}

fn draw_mermaid_loading(title: &str, msg: &str, geom: TerminalGeometry) -> Result<()> {
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    clear_kitty_images(&mut out)?;
    execute!(out, Clear(ClearType::All))?;
    draw_mermaid_chrome(&mut out, title, "渲染中", msg, geom)?;
    let mid_r = geom.rows / 2;
    execute!(
        out,
        MoveTo(3, mid_r),
        SetForegroundColor(Color::Rgb { r: 196, g: 167, b: 255 })
    )?;
    write!(out, "◇ {msg}")?;
    execute!(out, ResetColor)?;
    out.flush()?;
    Ok(())
}

fn draw_mermaid_screen(
    code: &str,
    title: &str,
    rendered: &MermaidRenderOutcome,
    show_source: bool,
    scroll: usize,
    status_msg: &str,
    geom: TerminalGeometry,
) -> Result<()> {
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());

    clear_kitty_images(&mut out)?;
    execute!(out, Clear(ClearType::All))?;

    let mode_badge = if !show_source && matches!(rendered, MermaidRenderOutcome::Png { .. }) {
        "Kitty 高清图"
    } else {
        "源码视图"
    };

    let body_rows = geom.rows.saturating_sub(2);
    let body_cols = geom.cols;

    if !show_source
        && let MermaidRenderOutcome::Png {
            bytes,
            width,
            height,
        } = rendered
    {
        let avail_c = body_cols.saturating_sub(2).max(1);
        let avail_r = body_rows.saturating_sub(1).max(1);
        let (off_c, off_r, cols, rows) = fit_image_cells(*width, *height, avail_c, avail_r, geom);
        draw_kitty_png(&mut out, bytes, off_c + 1, off_r + 1, cols, rows)?;
        draw_mermaid_chrome(&mut out, title, mode_badge, status_msg, geom)?;
        out.flush()?;
        return Ok(());
    }

    draw_mermaid_chrome(&mut out, title, mode_badge, status_msg, geom)?;

    // Source / fallback summary view
    let mut row_cursor: u16 = 2;
    if let MermaidRenderOutcome::Unavailable(reason) = rendered {
        execute!(
            out,
            MoveTo(2, row_cursor),
            SetForegroundColor(Color::Rgb { r: 240, g: 160, b: 32 }),
            SetAttribute(Attribute::Bold)
        )?;
        write!(
            out,
            "{}",
            truncate_display(&format!("! 图形渲染回退: {reason}"), body_cols.saturating_sub(4) as usize)
        )?;
        execute!(out, SetAttribute(Attribute::Reset), ResetColor)?;
        row_cursor += 1;
        execute!(
            out,
            MoveTo(2, row_cursor),
            SetForegroundColor(Color::Rgb { r: 150, g: 156, b: 175 })
        )?;
        write!(
            out,
            "{}",
            truncate_display(
                "提示：按 w 可使用离线 WKWebView 矢量渲染，或安装 mmdc (`npm i -g @mermaid-js/mermaid-cli`)",
                body_cols.saturating_sub(4) as usize
            )
        )?;
        execute!(out, ResetColor)?;
        row_cursor += 2;
    }

    // Diagram summary line
    let summary = summarize_mermaid_source(code);
    execute!(
        out,
        MoveTo(2, row_cursor),
        SetForegroundColor(Color::Rgb { r: 196, g: 167, b: 255 }),
        SetAttribute(Attribute::Bold)
    )?;
    write!(
        out,
        "{}",
        truncate_display(&summary, body_cols.saturating_sub(4) as usize)
    )?;
    execute!(out, SetAttribute(Attribute::Reset), ResetColor)?;
    row_cursor += 2;

    let max_r = geom.rows.saturating_sub(1);
    let max_text_w = body_cols.saturating_sub(9) as usize;
    for (idx, line) in code.lines().enumerate().skip(scroll) {
        if row_cursor >= max_r {
            break;
        }
        execute!(
            out,
            MoveTo(2, row_cursor),
            SetForegroundColor(Color::Rgb { r: 110, g: 116, b: 136 })
        )?;
        write!(out, "{:>4} │ ", idx + 1)?;
        execute!(out, SetForegroundColor(Color::Rgb { r: 222, g: 228, b: 242 }))?;
        write!(out, "{}", truncate_display(line, max_text_w))?;
        execute!(out, ResetColor)?;
        row_cursor += 1;
    }

    out.flush()?;
    Ok(())
}

fn draw_mermaid_chrome<W: Write>(
    out: &mut W,
    title: &str,
    badge: &str,
    status_msg: &str,
    geom: TerminalGeometry,
) -> Result<()> {
    let cols_u = geom.cols as usize;
    execute!(
        out,
        MoveTo(0, 0),
        SetBackgroundColor(Color::Rgb { r: 28, g: 31, b: 42 }),
        SetForegroundColor(Color::Rgb { r: 235, g: 240, b: 255 }),
        SetAttribute(Attribute::Bold)
    )?;
    let left = format!(" ◇ {title}");
    let right = format!(" [{badge}] ");
    let fill = cols_u.saturating_sub(
        UnicodeWidthStr::width(left.as_str()) + UnicodeWidthStr::width(right.as_str()),
    );
    write!(out, "{}{}{}", truncate_display(&left, cols_u), " ".repeat(fill), right)?;
    execute!(out, SetAttribute(Attribute::Reset), ResetColor)?;

    execute!(
        out,
        MoveTo(0, geom.rows.saturating_sub(1)),
        Clear(ClearType::CurrentLine),
        SetBackgroundColor(Color::Rgb { r: 24, g: 26, b: 34 }),
        SetForegroundColor(Color::Rgb { r: 166, g: 173, b: 200 })
    )?;
    let keys = "[s] 源码/图形  [r] 重绘  [w] 独立窗口  [q/Esc] 关闭";
    write!(out, "{}", format_footer_bar(keys, status_msg, cols_u))?;
    execute!(out, ResetColor)?;
    Ok(())
}

fn summarize_mermaid_source(code: &str) -> String {
    let lines: Vec<&str> = code
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("%%"))
        .collect();
    let header = lines.first().copied().unwrap_or("mermaid");
    let edges = lines
        .iter()
        .filter(|l| {
            l.contains("-->")
                || l.contains("->>")
                || l.contains("->")
                || l.contains("---")
                || l.contains("==>")
        })
        .count();
    format!(
        "图表摘要: {} · {} 行有效定义 · {} 条连线/交互",
        header,
        lines.len(),
        edges
    )
}

fn render_mermaid_png(code: &str, size_px: u32) -> MermaidRenderOutcome {
    let Some(mmdc_bin) = find_mmdc_bin() else {
        return MermaidRenderOutcome::Unavailable("未在 PATH 中找到 mmdc".into());
    };

    let tmp_dir = Config::embed_cache_dir().join(format!("mmdc-{}", short_id()));
    if let Err(err) = fs::create_dir_all(&tmp_dir) {
        return MermaidRenderOutcome::Unavailable(format!("无法创建临时目录: {err}"));
    }

    let in_file = tmp_dir.join("diagram.mmd");
    let out_file = tmp_dir.join("diagram.png");
    let result = (|| -> MermaidRenderOutcome {
        if let Err(err) = fs::write(&in_file, code) {
            return MermaidRenderOutcome::Unavailable(format!("写入临时图表失败: {err}"));
        }

        // First attempt: standard mmdc invocation
        let first_err = match run_mmdc(&mmdc_bin, &in_file, &out_file, size_px, None) {
            Ok(bytes) => {
                if let Ok((w, h)) = png_dimensions(&bytes) {
                    return MermaidRenderOutcome::Png {
                        bytes,
                        width: w,
                        height: h,
                    };
                }
                "mmdc 输出了无效 PNG".to_string()
            }
            Err(err) => err.to_string(),
        };

        // Second attempt: if Puppeteer's bundled chrome-headless-shell is missing,
        // retry with system-installed Chromium/Chrome executablePath.
        if let Some(browser) = find_system_chromium() {
            let cfg_file = tmp_dir.join("puppeteer.json");
            let cfg_json = json!({
                "executablePath": browser,
                "args": ["--no-sandbox", "--disable-setuid-sandbox"]
            });
            if fs::write(&cfg_file, cfg_json.to_string()).is_ok() {
                if let Ok(bytes) = run_mmdc(&mmdc_bin, &in_file, &out_file, size_px, Some(&cfg_file))
                    && let Ok((w, h)) = png_dimensions(&bytes)
                {
                    return MermaidRenderOutcome::Png {
                        bytes,
                        width: w,
                        height: h,
                    };
                }
            }
        }

        let compact_err = first_err
            .lines()
            .next()
            .unwrap_or("mmdc 渲染失败")
            .trim()
            .to_string();
        MermaidRenderOutcome::Unavailable(compact_err)
    })();

    let _ = fs::remove_dir_all(&tmp_dir);
    result
}

fn run_mmdc(
    mmdc_bin: &Path,
    in_file: &Path,
    out_file: &Path,
    size_px: u32,
    puppeteer_cfg: Option<&Path>,
) -> Result<Vec<u8>> {
    let size_str = size_px.to_string();
    let mut cmd = Command::new(mmdc_bin);
    cmd.args([
        "-i",
        in_file.to_str().unwrap_or(""),
        "-o",
        out_file.to_str().unwrap_or(""),
        "-t",
        "dark",
        "-b",
        "#161618",
        "-s",
        "2",
        "--size",
        &size_str,
        "-q",
    ]);
    if let Some(cfg) = puppeteer_cfg {
        cmd.arg("-p").arg(cfg);
    }
    if let Some(aug_path) = augmented_path_for_mmdc(mmdc_bin) {
        cmd.env("PATH", aug_path);
    }
    let output = cmd
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("failed to spawn {}", mmdc_bin.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("{}", stderr.trim()));
    }
    let bytes = fs::read(out_file).context("mmdc succeeded but output PNG missing")?;
    Ok(bytes)
}

fn standard_tool_bin_dirs() -> Vec<PathBuf> {
    let mut dirs_vec = Vec::new();
    if let Some(bun_install) = std::env::var_os("BUN_INSTALL") {
        dirs_vec.push(PathBuf::from(bun_install).join("bin"));
    }
    if let Some(home) = dirs::home_dir() {
        dirs_vec.push(home.join(".bun").join("bin"));
        dirs_vec.push(home.join(".npm-global").join("bin"));
        dirs_vec.push(home.join(".local").join("bin"));
        dirs_vec.push(home.join(".volta").join("bin"));
        dirs_vec.push(home.join(".local").join("share").join("mise").join("shims"));
    }
    dirs_vec.push(PathBuf::from("/opt/homebrew/bin"));
    dirs_vec.push(PathBuf::from("/usr/local/bin"));
    dirs_vec
}

fn build_augmented_path_entries(
    mmdc_bin: &Path,
    current_path: Option<&std::ffi::OsStr>,
    extra_dirs: &[PathBuf],
    login_shell_path: Option<&str>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !out.contains(&p) {
            out.push(p);
        }
    };

    if let Some(parent) = mmdc_bin.parent() {
        push_unique(parent.to_path_buf());
    }
    if let Some(cur) = current_path {
        for p in std::env::split_paths(cur) {
            push_unique(p);
        }
    }
    for d in extra_dirs {
        push_unique(d.clone());
    }
    if let Some(lsp) = login_shell_path {
        for p in std::env::split_paths(lsp) {
            push_unique(p);
        }
    }
    out
}

fn augmented_path_for_mmdc(mmdc_bin: &Path) -> Option<std::ffi::OsString> {
    let current = std::env::var_os("PATH");
    let extra = standard_tool_bin_dirs();
    let initial = build_augmented_path_entries(mmdc_bin, current.as_deref(), &extra, None);
    let has_runtime = initial
        .iter()
        .any(|d| d.join("node").is_file() || d.join("bun").is_file());

    let entries = if has_runtime {
        initial
    } else {
        let login_path = query_login_shell_path();
        build_augmented_path_entries(
            mmdc_bin,
            current.as_deref(),
            &extra,
            login_path.as_deref(),
        )
    };
    std::env::join_paths(entries).ok()
}

fn query_login_shell_path() -> Option<String> {
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|s| !s.trim().is_empty() && Path::new(s).is_file())
        .unwrap_or_else(|| "/bin/zsh".to_string());
    let out = Command::new(shell)
        .args(["-lc", "printf '%s' \"$PATH\""])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

/// Discover `mmdc` generically via env override, `PATH`, standard global JS/Homebrew bin dirs,
/// and interactive login shell fallback (never hardcoding any personal paths).
pub fn find_mmdc_bin() -> Option<PathBuf> {
    if let Some(env_bin) = std::env::var_os("REXKIT_MMDC_BIN") {
        let p = PathBuf::from(env_bin);
        if p.is_file() {
            return Some(p);
        }
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join("mmdc");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }

    for dir in standard_tool_bin_dirs() {
        let cand = dir.join("mmdc");
        if cand.is_file() {
            return Some(cand);
        }
    }

    // Fallback: ask login shell (helps when invoked from launchd/GUI where PATH is minimal)
    if let Some(login_path) = query_login_shell_path() {
        for dir in std::env::split_paths(&login_path) {
            let cand = dir.join("mmdc");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }

    None
}

fn find_system_chromium() -> Option<String> {
    let candidates = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        "/Applications/Arc.app/Contents/MacOS/Arc",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/usr/bin/google-chrome",
    ];
    for c in candidates {
        if Path::new(c).is_file() {
            return Some(c.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn effective_mode_prefers_request_override_over_config() {
        let mut cfg = Config::default();
        assert_eq!(cfg.preview.mode, PreviewMode::Split);

        let req_default = PreviewRequest::Mermaid {
            code: "graph TD\nA-->B".into(),
            title: "t".into(),
            pin: false,
            mode: None,
            session_id: None,
            block_id: None,
        };
        assert_eq!(effective_mode(&req_default, &cfg), PreviewMode::Split);

        let req_float = PreviewRequest::Mermaid {
            code: "graph TD\nA-->B".into(),
            title: "t".into(),
            pin: false,
            mode: Some(PreviewMode::Float),
            session_id: None,
            block_id: None,
        };
        assert_eq!(effective_mode(&req_float, &cfg), PreviewMode::Float);

        cfg.preview.mode = PreviewMode::Window;
        assert_eq!(effective_mode(&req_default, &cfg), PreviewMode::Window);
        assert_eq!(effective_mode(&PreviewRequest::Focus, &cfg), PreviewMode::Window);
    }

    #[test]
    fn build_embed_command_for_markdown_file_and_mermaid() {
        let tmp = TempDir::new().unwrap();
        let md_path = tmp.path().join("guide.md");
        fs::write(&md_path, "# Guide\n").unwrap();
        let cfg = Config::default();

        let (label, cmd, cwd) = build_embed_command(
            "/usr/local/bin/rexkit",
            &PreviewRequest::MarkdownFile {
                path: md_path.clone(),
                anchor: Some("intro".into()),
                title: None,
                watch: true,
                pin: false,
                mode: Some(PreviewMode::Split),
                session_id: None,
                block_id: None,
            },
            &cfg,
        )
        .unwrap();

        assert_eq!(label, "md:guide.md");
        assert_eq!(cmd[0], "/usr/local/bin/rexkit");
        assert_eq!(cmd[1], "embed-view");
        assert_eq!(cmd[2], "md");
        assert!(cmd.contains(&"--anchor".to_string()));
        assert!(cmd.contains(&"intro".to_string()));
        assert!(cwd.is_some());

        let (mlabel, mcmd, _) = build_embed_command(
            "/usr/local/bin/rexkit",
            &PreviewRequest::Mermaid {
                code: "graph LR\nA-->B".into(),
                title: "Flow".into(),
                pin: false,
                mode: Some(PreviewMode::Float),
                session_id: None,
                block_id: None,
            },
            &cfg,
        )
        .unwrap();
        assert_eq!(mlabel, "mermaid:Flow");
        assert_eq!(mcmd[1], "embed-view");
        assert_eq!(mcmd[2], "mermaid");
        assert!(mcmd.contains(&"--cleanup".to_string()));
        let cached_path = PathBuf::from(&mcmd[3]);
        assert!(cached_path.exists());
        let _ = fs::remove_file(cached_path);
    }

    #[test]
    fn extract_created_id_handles_multiple_rex_response_shapes() {
        assert_eq!(
            extract_created_id(&json!({"block_id": "block:123"})).as_deref(),
            Some("block:123")
        );
        assert_eq!(
            extract_created_id(&json!({"layer_id": "layer:999"})).as_deref(),
            Some("layer:999")
        );
        assert_eq!(
            extract_created_id(&json!({"block": {"id": "b-1"}})).as_deref(),
            Some("b-1")
        );
    }

    #[test]
    fn summarize_mermaid_counts_lines_and_edges() {
        let s = summarize_mermaid_source("sequenceDiagram\n  Alice->>Bob: Hi\n  Bob-->Alice: Ok\n");
        assert!(s.contains("sequenceDiagram"));
        assert!(s.contains("2 条连线"));
    }

    #[test]
    fn routed_fallback_to_window_when_rex_unavailable() {
        let cfg = Config::default(); // default mode = Split
        let req = PreviewRequest::Mermaid {
            code: "graph TD\nA-->B".into(),
            title: "Demo".into(),
            pin: false,
            mode: None,
            session_id: None,
            block_id: None,
        };

        // 1. Embed succeeds -> returns split, never invokes window
        let ok_res = open_request_routed_with_fns(
            req.clone(),
            &cfg,
            |_r, m, _c| {
                assert_eq!(m, PreviewMode::Split);
                Ok(PreviewResult::ok("block:1", "split"))
            },
            |_r, _c| panic!("window should not be invoked when embed succeeds"),
        )
        .unwrap();
        assert!(ok_res.ok);
        assert_eq!(ok_res.mode, "split");

        // 2. Embed fails -> falls back to window with mode="window_fallback"
        let fb_res = open_request_routed_with_fns(
            req.clone(),
            &cfg,
            |_r, _m, _c| Err(anyhow!("未检测到活跃 Rex 会话")),
            |r, _c| {
                assert_eq!(r.requested_mode(), Some(PreviewMode::Window));
                Ok(PreviewResult::ok("win-1", "mermaid"))
            },
        )
        .unwrap();
        assert!(fb_res.ok);
        assert_eq!(fb_res.mode, "window_fallback");
        assert!(fb_res.message.as_deref().unwrap_or("").contains("回退"));

        // 3. Explicit Window mode -> skips embed directly
        let mut win_req = req;
        win_req.set_mode(Some(PreviewMode::Window));
        let win_res = open_request_routed_with_fns(
            win_req,
            &cfg,
            |_r, _m, _c| panic!("embed should not be invoked in Window mode"),
            |_r, _c| Ok(PreviewResult::ok("win-2", "mermaid")),
        )
        .unwrap();
        assert_eq!(win_res.tab_id, "win-2");
    }

    #[test]
    fn pick_anchor_from_blocks_selects_active_focused_without_env() {
        let mk = |sid: &str, bid: &str, active: bool, focused: bool| FlatBlock {
            host: "local".into(),
            session_id: sid.into(),
            session_label: format!("label-{sid}"),
            window_id: "w1".into(),
            window_label: "win".into(),
            block_id: bid.into(),
            block_label: "blk".into(),
            flavor: "com.superlogical.terminal.shell".into(),
            is_active_window: active,
            is_focused: focused,
        };
        let blocks = vec![
            mk("s1", "b1", false, true),
            mk("s2", "b2", true, false),
            mk("s2", "b3", true, true),
        ];

        // Neither session nor block -> active+focused (s2, b3)
        assert_eq!(
            pick_anchor_from_blocks(&blocks, None, None),
            Some(("s2".into(), Some("b3".into())))
        );
        // Only session hint -> active+focused in that session
        assert_eq!(
            pick_anchor_from_blocks(&blocks, Some("s1"), None),
            Some(("s1".into(), Some("b1".into())))
        );
        // Only block hint -> owning session resolved
        assert_eq!(
            pick_anchor_from_blocks(&blocks, None, Some("b2")),
            Some(("s2".into(), Some("b2".into())))
        );
    }

    #[test]
    fn augmented_path_preserves_mmdc_dir_and_merges_login_shell_path() {
        let entries = build_augmented_path_entries(
            Path::new("/opt/custom-bun/bin/mmdc"),
            Some(std::ffi::OsStr::new("/usr/bin:/bin")),
            &[PathBuf::from("/opt/homebrew/bin")],
            Some("/opt/mise/shims:/usr/bin"),
        );
        assert_eq!(entries[0], PathBuf::from("/opt/custom-bun/bin"));
        assert!(entries.contains(&PathBuf::from("/opt/homebrew/bin")));
        assert!(entries.contains(&PathBuf::from("/opt/mise/shims")));
        assert_eq!(
            entries.iter().filter(|p| **p == PathBuf::from("/usr/bin")).count(),
            1
        );
    }

    #[test]
    fn split_preview_replaces_other_managed_preview_in_same_window() {
        let mk = |sid: &str, wid: &str, bid: &str, label: &str, active: bool| FlatBlock {
            host: "local".into(),
            session_id: sid.into(),
            session_label: sid.into(),
            window_id: wid.into(),
            window_label: wid.into(),
            block_id: bid.into(),
            block_label: label.into(),
            flavor: "com.superlogical.terminal.shell".into(),
            is_active_window: active,
            is_focused: active,
        };
        let blocks = vec![
            mk("s1", "w1", "b1", "shell", true),
            mk("s1", "w1", "b_md_old", "md:README.md", true),
            mk("s1", "w2", "b_md_other", "md:OTHER.md", false),
        ];

        // Opening a different .md in the same split window replaces the old preview pane.
        assert_eq!(
            decide_embed_toggle_action_with_mode(
                &blocks,
                "s1",
                Some("w1"),
                "md:guide.md",
                PreviewMode::Split
            ),
            EmbedToggleAction::ReplaceInCurrentWindow {
                to_close: vec![("s1".into(), "b_md_old".into())],
            }
        );

        // Same label in current window still toggles off (closes matching label only).
        assert_eq!(
            decide_embed_toggle_action_with_mode(
                &blocks,
                "s1",
                Some("w1"),
                "md:README.md",
                PreviewMode::Split
            ),
            EmbedToggleAction::CloseInCurrentWindow {
                to_close: vec![("s1".into(), "b_md_old".into())],
            }
        );

        // Float mode keeps independent overlays, no replacement.
        assert_eq!(
            decide_embed_toggle_action_with_mode(
                &blocks,
                "s1",
                Some("w1"),
                "md:guide.md",
                PreviewMode::Float
            ),
            EmbedToggleAction::OpenFresh
        );

        // Once only one preview row exists in the window, opening another replaces it.
        let only_old = vec![
            mk("s1", "w1", "b1", "shell", true),
            mk("s1", "w1", "b_md_old", "md:README.md", true),
        ];
        assert_eq!(
            decide_embed_toggle_action_with_mode(
                &only_old,
                "s1",
                Some("w1"),
                "md:guide.md",
                PreviewMode::Split
            ),
            EmbedToggleAction::ReplaceInCurrentWindow {
                to_close: vec![("s1".into(), "b_md_old".into())],
            }
        );
    }

    #[test]
    fn decide_embed_toggle_handles_close_move_open_and_unmanaged_labels() {
        let mk = |sid: &str, wid: &str, bid: &str, label: &str, active: bool| FlatBlock {
            host: "local".into(),
            session_id: sid.into(),
            session_label: sid.into(),
            window_id: wid.into(),
            window_label: wid.into(),
            block_id: bid.into(),
            block_label: label.into(),
            flavor: "com.superlogical.terminal.shell".into(),
            is_active_window: active,
            is_focused: active,
        };

        // 1. Absent -> OpenFresh
        let base_blocks = vec![mk("s1", "w1", "b1", "shell", true)];
        assert_eq!(
            decide_embed_toggle_action(&base_blocks, "s1", Some("w1"), "hub-dashboard"),
            EmbedToggleAction::OpenFresh
        );

        // 2. Present in current window -> CloseInCurrentWindow (Toggle Off)
        let with_hub_w1 = vec![
            mk("s1", "w1", "b1", "shell", true),
            mk("s1", "w1", "b_hub", "hub-dashboard", true),
            mk("s1", "w2", "b2", "shell", false),
        ];
        assert_eq!(
            decide_embed_toggle_action(&with_hub_w1, "s1", Some("w1"), "hub-dashboard"),
            EmbedToggleAction::CloseInCurrentWindow {
                to_close: vec![("s1".into(), "b_hub".into())],
            }
        );

        // 3. Present only in another window (w1), invoked in w2 -> MoveToCurrentWindow
        assert_eq!(
            decide_embed_toggle_action(&with_hub_w1, "s1", Some("w2"), "hub-dashboard"),
            EmbedToggleAction::MoveToCurrentWindow {
                to_close: vec![("s1".into(), "b_hub".into())],
            }
        );

        // 4. Present only in another session (s1), invoked in s2 -> MoveToCurrentWindow
        assert_eq!(
            decide_embed_toggle_action(&with_hub_w1, "s2", Some("w9"), "hub-dashboard"),
            EmbedToggleAction::MoveToCurrentWindow {
                to_close: vec![("s1".into(), "b_hub".into())],
            }
        );

        // 5. Ordinary user terminal label is NEVER closed
        assert!(!is_managed_embed_label("shell"));
        assert!(!is_managed_embed_label("my-workspace"));
        assert!(is_managed_embed_label("hub-dashboard"));
        assert!(is_managed_embed_label("hub-history"));
        assert!(is_managed_embed_label("md:README.md"));
        assert!(is_managed_embed_label("mermaid:Flow"));
        assert!(is_managed_embed_label("diff:Diff · repo"));
        assert_eq!(
            decide_embed_toggle_action(&with_hub_w1, "s1", Some("w1"), "shell"),
            EmbedToggleAction::OpenFresh
        );
    }
}
