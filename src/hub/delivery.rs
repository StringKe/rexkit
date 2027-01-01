use crate::config::Config;
use crate::hub::discovery::{
    ConversationState, OscStatus, classify_state, detect_prompt_draft,
    has_unsubmitted_input_in_prompt, is_screen_busy, is_screen_confirming, is_screen_prompt_empty,
    is_screen_queued, tail_non_empty_lines,
};
use crate::rex_client::{FlatBlock, RexClient};
use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

pub fn default_wait_typing_secs() -> u64 {
    15
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    Delivered,
    Queued,
    BlockedByApproval,
    BlockedByUserInput,
    Timeout,
    NotFound,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendRequest {
    pub target: String,
    pub message: String,
    pub session: Option<String>,
    /// Optional target Rex host (`None` or `"local"` = local host; e.g. `"devbox-nl"`).
    #[serde(default)]
    pub host: Option<String>,
    /// Seconds to wait if target is currently blocked on a confirmation prompt.
    /// `0` refuses to send immediately (`BlockedByApproval`) to prevent mis-clicking.
    #[serde(default)]
    pub wait_approval_secs: u64,
    /// Seconds to wait if the target input box currently has an unsubmitted user draft.
    /// Defaults to `15`; `0` aborts immediately (`BlockedByUserInput`) without pasting or pressing Enter.
    #[serde(default = "default_wait_typing_secs")]
    pub wait_typing_secs: u64,
    /// When `true`, bypasses confirmation-box and user-draft refusal (use with caution).
    #[serde(default)]
    pub force: bool,
    /// Receipt verification timeout per submit cycle (defaults to `config.hub.deliver_timeout_secs`).
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeliveryResult {
    pub status: DeliveryStatus,
    pub target: String,
    #[serde(default = "crate::rex_client::default_local_host")]
    pub host: String,
    pub session_id: Option<String>,
    pub block_id: Option<String>,
    pub label: Option<String>,
    pub attempts: u32,
    pub message: String,
    pub delivered_text: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DispatchRequest {
    pub target: String,
    /// Existing task markdown file path.
    pub task_file: Option<PathBuf>,
    /// Inline task body. If `task_file` is absent, auto-persisted under `<data_dir>/tasks/`.
    pub task: Option<String>,
    /// Sender conversation label for unified cross-engine reporting (defaults to current block label or `"coordinator"`).
    pub from_label: Option<String>,
    pub session: Option<String>,
    /// Optional target Rex host (`None` or `"local"` = local host; e.g. `"devbox-nl"`).
    #[serde(default)]
    pub host: Option<String>,
    /// Prefix `/swarm ` to trigger Antigravity swarm orchestration.
    #[serde(default)]
    pub swarm: bool,
    /// Explicit reply file path; defaults to `<task_stem>.reply.md`.
    pub reply_file: Option<PathBuf>,
    #[serde(default)]
    pub wait_approval_secs: u64,
    #[serde(default = "default_wait_typing_secs")]
    pub wait_typing_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DispatchResult {
    pub delivery: DeliveryResult,
    pub task_file: PathBuf,
    pub reply_file: PathBuf,
    pub from_label: String,
    pub swarm: bool,
    pub prompt_text: String,
}

/// Resolve a target conversation by exact `block_id`, bare UUID suffix, exact `block_label`,
/// or unique `window_label` (optionally scoped to `session`).
pub fn resolve_target_block(
    rex: &RexClient,
    target: &str,
    session_filter: Option<&str>,
) -> Result<Option<FlatBlock>> {
    let policy=super::scope::Scope::load()?;
    let mut blocks = rex.list_layout_blocks()?;
    if let Some(sf) = session_filter {
        let sf = sf.trim();
        if !sf.is_empty() {
            blocks.retain(|b| b.session_id == sf || b.session_label == sf);
        }
    }
    blocks.retain(|b|policy.allows(&b.session_id,&b.block_id));
    let found=resolve_target_from_list(&blocks,target)?;
    if let Some(ref block)=found {
        policy.verify(rex,&block.session_id,&block.block_id)?;
    }
    Ok(found)
}

pub fn resolve_target_from_list(blocks: &[FlatBlock], target: &str) -> Result<Option<FlatBlock>> {
    let q = target.trim();
    if q.is_empty() {
        return Ok(None);
    }

    // 1. Exact block_id match
    if let Some(b) = blocks.iter().find(|b| b.block_id == q) {
        return Ok(Some(b.clone()));
    }
    // 2. Normalized `block:<id>`
    let prefixed = if q.starts_with("block:") {
        q.to_string()
    } else {
        format!("block:{q}")
    };
    if let Some(b) = blocks.iter().find(|b| b.block_id == prefixed) {
        return Ok(Some(b.clone()));
    }
    // 3. Exact block_label match
    let label_matches: Vec<&FlatBlock> = blocks.iter().filter(|b| b.block_label == q).collect();
    if label_matches.len() == 1 {
        return Ok(Some(label_matches[0].clone()));
    }
    if label_matches.len() > 1 {
        let ids = label_matches
            .iter()
            .map(|b| format!("{} (session={})", b.block_id, b.session_label))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(anyhow!(
            "ambiguous target label `{q}` matched {} blocks: {ids}; specify --session or block_id",
            label_matches.len()
        ));
    }

    // 4. Unique window_label match
    let win_matches: Vec<&FlatBlock> = blocks.iter().filter(|b| b.window_label == q).collect();
    if win_matches.len() == 1 {
        return Ok(Some(win_matches[0].clone()));
    }

    // 5. Unique suffix match on block_id (min 6 chars to prevent accidental collisions)
    if q.len() >= 6 {
        let suffix_matches: Vec<&FlatBlock> = blocks
            .iter()
            .filter(|b| b.block_id.ends_with(q))
            .collect();
        if suffix_matches.len() == 1 {
            return Ok(Some(suffix_matches[0].clone()));
        }
    }

    Ok(None)
}

/// Derive `<task>.reply.md` from a task file path (stripping trailing `.md` if present).
pub fn derive_reply_path(task_path: &Path) -> PathBuf {
    let raw = task_path.to_string_lossy();
    if let Some(stem) = raw.strip_suffix(".md") {
        PathBuf::from(format!("{stem}.reply.md"))
    } else {
        PathBuf::from(format!("{raw}.reply.md"))
    }
}

/// Build the unified, engine-agnostic dispatch prompt line.
pub fn build_dispatch_prompt(
    task_file: &Path,
    reply_file: &Path,
    from_label: &str,
    swarm: bool,
) -> String {
    let prefix = if swarm { "/swarm " } else { "" };
    format!(
        "{prefix}派活：读 {} 并照做。做完把结果（commit 号、改动范围、验证命令与结果、待确认事项）写到 {}，然后执行 `rexkit hub tell {} \"<一句话总结>\"`（或调用 MCP 工具 `hub_send`）回报给「{}」。",
        task_file.display(),
        reply_file.display(),
        shell_quote_simple(from_label),
        from_label
    )
}

fn shell_quote_simple(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | '$' | '`' | '\\' | ';'))
    {
        s.to_string()
    } else {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

pub fn prepare_dispatch_files(
    req: &DispatchRequest,
    tasks_dir: &Path,
) -> Result<(PathBuf, PathBuf)> {
    let task_file = match (&req.task_file, &req.task) {
        (Some(path), Some(body)) => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, body)
                .with_context(|| format!("failed to write task file: {}", path.display()))?;
            path.clone()
        }
        (Some(path), None) => {
            if !path.is_file() {
                return Err(anyhow!("task file does not exist: {}", path.display()));
            }
            path.clone()
        }
        (None, Some(body)) => {
            fs::create_dir_all(tasks_dir).with_context(|| {
                format!("failed to create tasks dir: {}", tasks_dir.display())
            })?;
            let ts = Utc::now().format("%Y%m%d-%H%M%S");
            let short_id = &uuid::Uuid::new_v4().to_string()[..8];
            let file_path = tasks_dir.join(format!("{ts}-{short_id}.md"));
            fs::write(&file_path, body)
                .with_context(|| format!("failed to persist inline task: {}", file_path.display()))?;
            file_path
        }
        (None, None) => {
            return Err(anyhow!("dispatch requires either `task_file` or `task`"));
        }
    };

    let reply_file = req
        .reply_file
        .clone()
        .unwrap_or_else(|| derive_reply_path(&task_file));
    Ok((task_file, reply_file))
}

pub fn detect_self_label(rex: &RexClient) -> Option<String> {
    let who = rex.whoami().ok()?;
    let bid = who.block_id?;
    let blocks = rex.list_all_blocks().ok()?;
    blocks
        .into_iter()
        .find(|b| b.block_id == bid)
        .map(|b| {
            if b.block_label.is_empty() {
                b.window_label
            } else {
                b.block_label
            }
        })
        .filter(|s| !s.trim().is_empty())
}

fn read_live_osc_and_screen(rex: &RexClient, sid: &str, bid: &str) -> (Option<OscStatus>, String) {
    let osc = rex
        .terminal_program_status(sid, bid)
        .ok()
        .and_then(|mut r| {
            r.records.sort_by(|a, b| a.updated_at.cmp(&b.updated_at));
            r.records.pop().map(OscStatus::from)
        });
    let screen = rex
        .terminal_format(sid, bid, true, true, true)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| rex.terminal_format(sid, bid, true, true, false).ok())
        .unwrap_or_default();
    (osc, tail_non_empty_lines(&screen, 30))
}

fn is_awaiting_approval(osc: Option<&OscStatus>, screen: &str) -> bool {
    let (state, _) = classify_state(osc, screen, crate::hub::discovery::Engine::Other);
    state == ConversationState::AwaitingApproval || is_screen_confirming(screen)
}

fn is_working_signal(osc: Option<&OscStatus>, screen: &str) -> bool {
    let osc_working = osc
        .map(|o| {
            matches!(
                o.state.trim().to_ascii_lowercase().as_str(),
                "working" | "running" | "busy" | "thinking" | "in_progress" | "active"
            )
        })
        .unwrap_or(false);
    osc_working || is_screen_busy(screen)
}

/// Adaptive bracketed-paste settle delay before sending `Enter`, preventing TUIs
/// (Claude Code, Antigravity, Codex) from swallowing Enter while digesting long pastes.
pub fn paste_settle_ms(char_len: usize) -> u64 {
    if char_len <= 200 {
        250
    } else if char_len <= 800 {
        550
    } else {
        950
    }
}

/// Evaluate a single post-Enter poll observation without busy-state false positives.
/// - When `was_busy == true`, NEVER declares `Delivered` solely from `cur_osc_working` or OSC timestamps.
/// - If residual pasted text or a `[Pasted text ...]` pill is still visible in the prompt box, returns `None`.
pub fn evaluate_delivery_poll(
    was_busy: bool,
    pre_screen: &str,
    post_paste_screen: &str,
    cur_screen: &str,
    cur_osc_working: bool,
    message: &str,
) -> Option<DeliveryStatus> {
    if is_screen_queued(cur_screen) {
        return Some(DeliveryStatus::Queued);
    }

    if has_unsubmitted_input_in_prompt(cur_screen, message) {
        return None;
    }

    let prompt_empty = is_screen_prompt_empty(cur_screen);
    if !was_busy {
        if cur_osc_working || is_screen_busy(cur_screen) {
            return Some(DeliveryStatus::Delivered);
        }
        if prompt_empty {
            return Some(DeliveryStatus::Delivered);
        }
        return None;
    }

    // Target was already busy before submission: require real input consumption evidence.
    let paste_was_visible = has_unsubmitted_input_in_prompt(post_paste_screen, message);
    let screen_changed_after_paste = cur_screen != post_paste_screen;
    let screen_changed_from_pre = cur_screen != pre_screen;

    if prompt_empty && (paste_was_visible || screen_changed_after_paste || screen_changed_from_pre) {
        return Some(DeliveryStatus::Delivered);
    }
    if paste_was_visible && screen_changed_after_paste {
        return Some(DeliveryStatus::Delivered);
    }
    // If prompt is empty and input never lingered in the prompt box (agent consumed immediately),
    // accept as Delivered as long as no residual text or paste pill remains.
    if prompt_empty {
        return Some(DeliveryStatus::Delivered);
    }

    None
}

/// Pre-send safety gate protecting both confirmation prompts and unsubmitted user drafts,
/// with dual-sample anti-race confirmation (`dual_sample_gap`, 250ms in production) so an agent
/// never pastes into a human's half-typed input and presses Enter.
pub fn wait_for_clean_input_box<F>(
    label: &str,
    wait_approval_secs: u64,
    wait_typing_secs: u64,
    approval_poll: Duration,
    typing_poll: Duration,
    dual_sample_gap: Duration,
    mut sample_fn: F,
) -> std::result::Result<(Option<OscStatus>, String), (DeliveryStatus, String)>
where
    F: FnMut() -> (Option<OscStatus>, String),
{
    let approval_deadline = Instant::now() + Duration::from_secs(wait_approval_secs);
    let typing_deadline = Instant::now() + Duration::from_secs(wait_typing_secs);

    let format_draft_abort = |_: &str| {
        "目标输入框中有未提交用户输入，已中止发送。请稍后重试或改用 hub mail send".to_string()
    };
    let format_approval_abort = || {
        format!(
            "target `{label}` is awaiting confirmation/approval; refused to send to avoid selecting a prompt option"
        )
    };

    loop {
        // Sample 1
        let (osc1, screen1) = sample_fn();
        if is_awaiting_approval(osc1.as_ref(), &screen1) {
            if wait_approval_secs == 0 || Instant::now() >= approval_deadline {
                return Err((DeliveryStatus::BlockedByApproval, format_approval_abort()));
            }
            let remaining = approval_deadline.saturating_duration_since(Instant::now());
            thread::sleep(remaining.min(approval_poll));
            continue;
        }
        if let Some(draft) = detect_prompt_draft(&screen1) {
            if wait_typing_secs == 0 || Instant::now() >= typing_deadline {
                return Err((
                    DeliveryStatus::BlockedByUserInput,
                    format_draft_abort(&draft),
                ));
            }
            let remaining = typing_deadline.saturating_duration_since(Instant::now());
            thread::sleep(remaining.min(typing_poll));
            continue;
        }

        // Dual-sample anti-race verification: pause briefly and re-verify input box is still clean
        if !dual_sample_gap.is_zero() {
            thread::sleep(dual_sample_gap);
        }
        let (osc2, screen2) = sample_fn();
        if is_awaiting_approval(osc2.as_ref(), &screen2) {
            if wait_approval_secs == 0 || Instant::now() >= approval_deadline {
                return Err((DeliveryStatus::BlockedByApproval, format_approval_abort()));
            }
            let remaining = approval_deadline.saturating_duration_since(Instant::now());
            thread::sleep(remaining.min(approval_poll));
            continue;
        }
        if let Some(draft2) = detect_prompt_draft(&screen2) {
            if wait_typing_secs == 0 || Instant::now() >= typing_deadline {
                return Err((
                    DeliveryStatus::BlockedByUserInput,
                    format_draft_abort(&draft2),
                ));
            }
            let remaining = typing_deadline.saturating_duration_since(Instant::now());
            thread::sleep(remaining.min(typing_poll));
            continue;
        }

        // Both consecutive samples confirmed clean; return Sample 2 directly to minimize race gap
        return Ok((osc2, screen2));
    }
}

/// Reliably deliver a message to a Rex terminal block with confirmation-box protection,
/// unsubmitted user-draft hard protection (dual-sample anti-race),
/// two-phase `paste -> settle -> enter` submission, and busy-safe multi-signal receipt verification.
pub fn send_message(rex: &RexClient, cfg: &Config, req: &SendRequest) -> Result<DeliveryResult> {
    send_leased(rex,cfg,req,None)
}

pub(super) fn send_leased(rex:&RexClient, cfg:&Config, req:&SendRequest, lease:Option<rusqlite::Transaction<'_>>) -> Result<DeliveryResult> {
    if req.message.trim().is_empty() {
        return Err(anyhow!("cannot send empty message"));
    }

    let host = rex.host_name().to_string();
    let Some(block) = resolve_target_block(rex, &req.target, req.session.as_deref())? else {
        return Ok(DeliveryResult {
            status: DeliveryStatus::NotFound,
            target: req.target.clone(),
            host,
            session_id: None,
            block_id: None,
            label: None,
            attempts: 0,
            message: format!("target conversation not found: {}", req.target),
            delivered_text: None,
        });
    };

    let sid = block.session_id.clone();
    let bid = block.block_id.clone();
    let label = if block.block_label.is_empty() {
        block.window_label.clone()
    } else {
        block.block_label.clone()
    };

    // 1. Pre-send hard protection (approval box + user input draft + 250ms dual-sample anti-race)
    let (pre_osc, pre_screen) = if req.force {
        read_live_osc_and_screen(rex, &sid, &bid)
    } else {
        match wait_for_clean_input_box(
            &label,
            if lease.is_some(){0}else{req.wait_approval_secs},
            if lease.is_some(){0}else{req.wait_typing_secs},
            Duration::from_secs(3),
            Duration::from_millis(1500),
            Duration::from_millis(250),
            || read_live_osc_and_screen(rex, &sid, &bid),
        ) {
            Ok(snapshot) => snapshot,
            Err((status, message)) => {
                return Ok(DeliveryResult {
                    status,
                    target: req.target.clone(),
                    host: host.clone(),
                    session_id: Some(sid),
                    block_id: Some(bid),
                    label: Some(label.clone()),
                    attempts: 0,
                    message,
                    delivered_text: None,
                });
            }
        }
    };

    let was_busy = is_working_signal(pre_osc.as_ref(), &pre_screen);

    // 2. Two-phase submit: paste -> adaptive settle -> capture post-paste -> enter
    let char_len = req.message.chars().count();
    let initial_settle = Duration::from_millis(paste_settle_ms(char_len));

    let managed = lease.is_some() || super::scope::Scope::load()?.is_restricted();
    if managed {
        anyhow::ensure!(
            !req.force && !pre_screen.trim().is_empty(),
            "无法确认输入状态，改用持久邮箱"
        );
    }

    rex.terminal_input_paste(&sid, &bid, &req.message)
        .with_context(|| format!("paste failed for `{label}` ({bid})"))?;
    thread::sleep(initial_settle);
    let (post_osc, post_paste_screen) = read_live_osc_and_screen(rex, &sid, &bid);
    if !req.force && is_awaiting_approval(post_osc.as_ref(), &post_paste_screen) {
        return Ok(DeliveryResult {
            status: DeliveryStatus::BlockedByApproval,
            target: req.target.clone(),
            host: host.clone(),
            session_id: Some(sid),
            block_id: Some(bid),
            label: Some(label.clone()),
            attempts: 0,
            message: format!(
                "target `{label}` entered approval prompt after paste; aborted before Enter"
            ),
            delivered_text: None,
        });
    }
    rex.terminal_send_key(&sid, &bid, "enter")
        .with_context(|| format!("enter key failed for `{label}` ({bid})"))?;

    drop(lease);
    let total_timeout = Duration::from_secs(
        req.timeout_secs
            .unwrap_or(cfg.hub.deliver_timeout_secs)
            .max(4),
    );
    let retry_settle_ms: u64 = if char_len > 300 { 900 } else { 550 };
    let overall_deadline = Instant::now() + total_timeout;
    let max_attempts: u32 = if managed { 3 } else { 4 };

    for attempt in 1..=max_attempts {
        if attempt > 1 {
            let (osc, screen) = read_live_osc_and_screen(rex, &sid, &bid);
            if !req.force && is_awaiting_approval(osc.as_ref(), &screen) {
                return Ok(DeliveryResult {
                    status: DeliveryStatus::BlockedByApproval,
                    target: req.target.clone(),
                    host: host.clone(),
                    session_id: Some(sid),
                    block_id: Some(bid),
                    label: Some(label.clone()),
                    attempts: attempt - 1,
                    message: format!(
                        "target `{label}` entered approval prompt during retry; aborted"
                    ),
                    delivered_text: None,
                });
            }
            // In managed mode, only retry Enter when we positively observe our pasted text
            // still sitting unsubmitted in the prompt box — never press Enter blindly.
            let should_send_enter =
                !managed || has_unsubmitted_input_in_prompt(&screen, &req.message);
            if should_send_enter {
                thread::sleep(Duration::from_millis(retry_settle_ms));
                rex.terminal_send_key(&sid, &bid, "enter")?;
            }
        }

        let poll_window = Duration::from_secs(3);
        let slice_deadline = (Instant::now() + poll_window).min(overall_deadline);

        while Instant::now() < slice_deadline {
            thread::sleep(Duration::from_millis(450));
            let (osc, screen) = read_live_osc_and_screen(rex, &sid, &bid);

            let osc_working = osc
                .as_ref()
                .map(|o| {
                    matches!(
                        o.state.trim().to_ascii_lowercase().as_str(),
                        "working" | "running" | "busy" | "thinking" | "in_progress" | "active"
                    )
                })
                .unwrap_or(false);

            if let Some(status) = evaluate_delivery_poll(
                was_busy,
                &pre_screen,
                &post_paste_screen,
                &screen,
                osc_working,
                &req.message,
            ) {
                let msg = match status {
                    DeliveryStatus::Queued => {
                        format!("queued into `{label}` (attempt {attempt})")
                    }
                    _ => format!("delivered to `{label}` (attempt {attempt})"),
                };
                return Ok(DeliveryResult {
                    status,
                    target: req.target.clone(),
                    host: host.clone(),
                    session_id: Some(sid),
                    block_id: Some(bid),
                    label: Some(label.clone()),
                    attempts: attempt,
                    message: msg,
                    delivered_text: Some(req.message.clone()),
                });
            }
        }

        if Instant::now() >= overall_deadline {
            break;
        }
    }

    Ok(DeliveryResult {
        status: DeliveryStatus::Timeout,
        target: req.target.clone(),
        host,
        session_id: Some(sid),
        block_id: Some(bid),
        label: Some(label.clone()),
        attempts: max_attempts,
        message: format!(
            "submitted to `{label}` but could not verify receipt after {max_attempts} attempts; text may still sit in input box"
        ),
        delivered_text: Some(req.message.clone()),
    })
}

pub fn dispatch_task(
    rex: &RexClient,
    cfg: &Config,
    req: &DispatchRequest,
    tasks_dir: &Path,
) -> Result<DispatchResult> {
    dispatch_leased(rex,cfg,req,tasks_dir,None)
}

pub(super) fn dispatch_leased(rex:&RexClient,cfg:&Config,req:&DispatchRequest,tasks_dir:&Path,
    lease:Option<rusqlite::Transaction<'_>>) -> Result<DispatchResult> {
    let (task_file, reply_file) = prepare_dispatch_files(req, tasks_dir)?;
    let from_label = req
        .from_label
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| detect_self_label(rex))
        .unwrap_or_else(|| "coordinator".to_string());
    let prompt_text = build_dispatch_prompt(&task_file, &reply_file, &from_label, req.swarm);

    let send_req = SendRequest {
        target: req.target.clone(),
        message: prompt_text.clone(),
        session: req.session.clone(),
        host: req.host.clone(),
        wait_approval_secs: req.wait_approval_secs,
        wait_typing_secs: req.wait_typing_secs,
        force: false,
        timeout_secs: None,
    };
    let delivery = send_leased(rex, cfg, &send_req, lease)?;

    Ok(DispatchResult {
        delivery,
        task_file,
        reply_file,
        from_label,
        swarm: req.swarm,
        prompt_text,
    })
}
