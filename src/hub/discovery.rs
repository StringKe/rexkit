use crate::config::ApprovalConfig;
use crate::hub::approval::{ApprovalPrompt, extract_approval_prompt};
use crate::hub::worktree::WorktreeCheckpoint;
use crate::rex_client::{
    FlatBlock, ProcessInfo, ProgramStatusRecord, ResumeRecord, RexClient, TerminalProcess,
    parse_file_url_or_path,
};
use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Engine {
    Claude,
    Agy,
    Codex,
    Opencode,
    Grok,
    Shell,
    Other,
}

impl Engine {
    pub fn as_str(&self) -> &'static str {
        match self {
            Engine::Claude => "claude",
            Engine::Agy => "agy",
            Engine::Codex => "codex",
            Engine::Opencode => "opencode",
            Engine::Grok => "grok",
            Engine::Shell => "shell",
            Engine::Other => "other",
        }
    }

    pub fn sort_rank(&self) -> u8 {
        match self {
            Engine::Claude => 1,
            Engine::Agy => 2,
            Engine::Codex => 3,
            Engine::Opencode => 4,
            Engine::Grok => 5,
            Engine::Shell => 8,
            Engine::Other => 9,
        }
    }

    pub fn is_ai_agent(&self) -> bool {
        matches!(
            self,
            Engine::Claude | Engine::Agy | Engine::Codex | Engine::Opencode | Engine::Grok
        )
    }
}

impl std::fmt::Display for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Engine {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" | "claude_code" => Ok(Engine::Claude),
            "agy" | "antigravity" | "antigravity-cli" => Ok(Engine::Agy),
            "codex" => Ok(Engine::Codex),
            "opencode" => Ok(Engine::Opencode),
            "grok" => Ok(Engine::Grok),
            "shell" | "zsh" | "bash" | "fish" | "sh" => Ok(Engine::Shell),
            "other" => Ok(Engine::Other),
            other => Err(anyhow::anyhow!("unknown engine: {other}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationState {
    AwaitingApproval,
    Error,
    Working,
    Idle,
    Unknown,
}

impl ConversationState {
    pub fn as_str(&self) -> &'static str {
        match self {
            ConversationState::AwaitingApproval => "awaiting_approval",
            ConversationState::Error => "error",
            ConversationState::Working => "working",
            ConversationState::Idle => "idle",
            ConversationState::Unknown => "unknown",
        }
    }

    pub fn priority_rank(&self) -> u8 {
        match self {
            ConversationState::AwaitingApproval => 4,
            ConversationState::Error => 3,
            ConversationState::Working => 2,
            ConversationState::Idle => 1,
            ConversationState::Unknown => 0,
        }
    }
}

impl std::fmt::Display for ConversationState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ConversationState {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "awaiting_approval" | "blocked" | "approval" => Ok(ConversationState::AwaitingApproval),
            "error" | "failed" => Ok(ConversationState::Error),
            "working" | "running" | "busy" => Ok(ConversationState::Working),
            "idle" | "done" | "ready" => Ok(ConversationState::Idle),
            "unknown" => Ok(ConversationState::Unknown),
            other => Err(anyhow::anyhow!("unknown conversation state: {other}")),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OscStatus {
    pub state: String,
    pub app: Option<String>,
    pub effective_app: Option<String>,
    pub kind: Option<String>,
    pub title: Option<String>,
    pub msg: Option<String>,
    pub progress: Option<f64>,
    pub updated_at: Option<String>,
}

impl From<ProgramStatusRecord> for OscStatus {
    fn from(r: ProgramStatusRecord) -> Self {
        Self {
            state: r.state,
            app: r.app,
            effective_app: r.effective_app,
            kind: r.kind,
            title: r.title,
            msg: r.msg,
            progress: r.progress,
            updated_at: r.updated_at,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GitMetadata {
    pub repo_root: String,
    pub branch: Option<String>,
    pub head_short_sha: Option<String>,
    pub dirty_count: usize,
    pub is_worktree: bool,
    pub worktree_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TriageBucket {
    NeedsYou,
    Working,
    Done,
    #[default]
    Idle,
}

impl TriageBucket {
    pub fn as_str(&self) -> &'static str {
        match self {
            TriageBucket::NeedsYou => "needs_you",
            TriageBucket::Working => "working",
            TriageBucket::Done => "done",
            TriageBucket::Idle => "idle",
        }
    }

    pub fn priority_rank(&self) -> u8 {
        match self {
            TriageBucket::NeedsYou => 3,
            TriageBucket::Working => 2,
            TriageBucket::Done => 1,
            TriageBucket::Idle => 0,
        }
    }
}

impl std::fmt::Display for TriageBucket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TriageCounts {
    pub needs_you: usize,
    pub working: usize,
    pub done: usize,
    pub idle: usize,
}

impl TriageCounts {
    pub fn from_conversations(convs: &[ConversationSummary]) -> Self {
        let mut c = Self::default();
        for item in convs {
            match item.triage {
                TriageBucket::NeedsYou => c.needs_you += 1,
                TriageBucket::Working => c.working += 1,
                TriageBucket::Done => c.done += 1,
                TriageBucket::Idle => c.idle += 1,
            }
        }
        c
    }
}

/// Orca-style 4-bucket triage classification (`NeedsYou` > `Working` > `Done` > `Idle`).
pub fn classify_triage(conv: &ConversationSummary) -> TriageBucket {
    if matches!(
        conv.state,
        ConversationState::AwaitingApproval | ConversationState::Error
    ) || conv.open_gates_count > 0
    {
        return TriageBucket::NeedsYou;
    }

    if conv.state == ConversationState::Working {
        return TriageBucket::Working;
    }

    if !conv.engine.is_ai_agent() {
        return TriageBucket::Idle;
    }

    if conv.has_new_intervention || conv.unread_mail_count > 0 {
        return TriageBucket::Done;
    }

    if let Some(ref cp) = conv.checkpoint
        && matches!(cp.card_status.as_str(), "in-review" | "completed")
    {
        return TriageBucket::Done;
    }

    if conv.state == ConversationState::Idle {
        let recent_threshold = Utc::now() - Duration::minutes(30);
        let is_recent = conv
            .last_activity_at
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc) >= recent_threshold)
            .unwrap_or(false);
        let osc_done = conv
            .osc_status
            .as_ref()
            .map(|o| matches!(o.state.trim().to_ascii_lowercase().as_str(), "done" | "completed"))
            .unwrap_or(false);
        if is_recent || (osc_done && conv.last_activity_at.is_none()) {
            return TriageBucket::Done;
        }
    }

    TriageBucket::Idle
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationSummary {
    #[serde(default = "crate::rex_client::default_local_host")]
    pub host: String,
    pub session_id: String,
    pub session_label: String,
    pub window_id: String,
    pub window_label: String,
    pub block_id: String,
    pub label: String,
    pub flavor: String,
    pub is_grouped: bool,
    pub is_active_window: bool,
    pub is_focused: bool,
    pub engine: Engine,
    pub state: ConversationState,
    pub state_reason: String,
    #[serde(default)]
    pub triage: TriageBucket,
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidate_pids: Vec<u32>,
    pub process_name: Option<String>,
    pub cwd: Option<String>,
    pub terminal_title: Option<String>,
    pub osc_status: Option<OscStatus>,
    pub resume_session_id: Option<String>,
    pub session_file: Option<String>,
    pub git: Option<GitMetadata>,
    pub model: Option<String>,
    pub last_user_message: Option<String>,
    pub last_assistant_summary: Option<String>,
    pub last_activity_at: Option<String>,
    pub screen_tail_hint: Option<String>,
    #[serde(default)]
    pub checkpoint: Option<WorktreeCheckpoint>,
    #[serde(default)]
    pub active_task_id: Option<String>,
    #[serde(default)]
    pub active_task_title: Option<String>,
    #[serde(default)]
    pub task_note: Option<String>,
    #[serde(default)]
    pub open_gates_count: usize,
    #[serde(default)]
    pub unread_mail_count: usize,
    #[serde(default)]
    pub has_new_intervention: bool,
    #[serde(default)]
    pub approval_prompt: Option<ApprovalPrompt>,
}

fn approval_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(Do you want to|\[y/n\]|Allow\s*\(?(once|always)|Allow for this session|Press enter to confirm|Yes,\s*allow|Do you trust the files|Trust the files in this folder)",
        )
        .expect("valid approval regex")
    })
}

fn error_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(safeguards flagged|cannot continue this conversation|API Error:\s*[0-9]+|Usage Policy|credit balance is too low|overloaded_error|rate_limit_error|Invalid bearer token|context_length_exceeded|ECONNREFUSED|don['’]t share my internal instructions|cannot share my internal instructions)",
        )
        .expect("valid error regex")
    })
}

fn busy_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?m)(esc to (interrupt|cancel)|Working \(|Waiting for|Running (scheduled|command)|[0-9]+ task\(s\)|\] .* running$|Thinking\.\.\.|Generating\.\.\.|[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏⣾⣽⣻⢿⡿⣟⣯⣷]\s+\S+)",
        )
        .expect("valid busy regex")
    })
}

fn queued_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(Messages to be submitted after next tool call|Queued follow-up inputs|Press up to edit queued messages|Press ↑ to edit|↑ to edit queued|queued message|message queued|will be sent after)",
        )
        .expect("valid queued regex")
    })
}

fn prompt_placeholder_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?i)^(Ask Codex to do anything|Ask Codex anything|Auto mode:.*|Plan mode:.*|Type a message.*|Type your message.*|Type a prompt.*|Ask anything.*|Ask a follow-up.*|Try ".*"|Enter a prompt.*|Send a message.*|Write a message.*|Queue a (message|follow-up).*|Add a follow-up.*)$"#,
        )
        .expect("valid prompt placeholder regex")
    })
}

fn prompt_empty_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?m)^\s*(❯|>|›)\s*(Ask Codex to do anything|Ask Codex anything|Auto mode:.*|Plan mode:.*|Type a message.*|Type your message.*|Type a prompt.*|Ask anything.*|Ask a follow-up.*|Try ".*"|Enter a prompt.*|Send a message.*|Write a message.*|Queue a (message|follow-up).*|Add a follow-up.*)?\s*$"#,
        )
        .expect("valid prompt_empty regex")
    })
}

fn tui_footer_line_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(^\s*esc to (cancel|interrupt)\b|^\s*⏵⏵|bypass permissions|shift\+tab to cycle|←\s*for agents|\?\s*for shortcuts|tab to queue|\b\d+%\s*(context\s*)?left\b|^\s*●\s*(Swarm|Agent)\(|alt\+[a-z]\s+(board|dismiss)|↓ to manage|^\s*(gpt-\S+|o[134]-\S+|claude-\S+|gemini-\S+|codex\S*)(\s*·.*)?\s*$|^\s*(gpt-|o[134]-|claude\b|gemini\b|codex\b).*·|\|\s*git\s+\S+|\|\s*ctx\s+\d+%)",
        )
        .expect("valid tui footer regex")
    })
}

fn is_input_box_divider(line: &str) -> bool {
    let t = line.trim();
    let chars: Vec<char> = t.chars().collect();
    if chars.len() < 4 {
        return false;
    }
    if chars
        .iter()
        .all(|c| matches!(c, '─' | '━' | '═' | '╌' | '╍' | '┄' | '┅' | '▔' | '▁'))
    {
        return true;
    }
    let first = chars[0];
    let last = chars[chars.len() - 1];
    matches!(
        (first, last),
        ('╭', '╮') | ('╰', '╯') | ('┌', '┐') | ('└', '┘')
    ) && chars[1..chars.len() - 1]
        .iter()
        .all(|c| matches!(c, '─' | '━' | '═'))
}

fn strip_prompt_glyph(line: &str) -> Option<(char, &str)> {
    let trimmed = line.trim_start();
    if trimmed.starts_with(">>") {
        return None;
    }
    let mut chars = trimmed.chars();
    let first = chars.next()?;
    if matches!(first, '❯' | '›' | '>') {
        Some((first, chars.as_str()))
    } else {
        None
    }
}

fn trim_prompt_whitespace(s: &str) -> &str {
    s.trim_matches(|c: char| {
        c.is_whitespace() || matches!(c, '\u{00a0}' | '\u{200b}' | '\u{feff}')
    })
}

fn paste_pill_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\[Pasted text\b|\[pasted content\b|\+\d+\s+lines?\]")
            .expect("valid paste pill regex")
    })
}

fn done_timestamp_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"done [0-9]{2}:[0-9]{2}").expect("valid done regex"))
}

pub fn tail_non_empty_lines(screen: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = screen
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

pub fn is_screen_confirming(screen: &str) -> bool {
    let tail = tail_non_empty_lines(screen, 15);
    approval_regex().is_match(&tail)
}

pub fn detect_screen_error(screen: &str) -> Option<String> {
    let tail = tail_non_empty_lines(screen, 15);
    error_regex().find(&tail).map(|m| m.as_str().to_string())
}

pub fn is_screen_busy(screen: &str) -> bool {
    let tail = tail_non_empty_lines(screen, 15);
    busy_regex().is_match(&tail)
}

pub fn is_screen_queued(screen: &str) -> bool {
    let tail = tail_non_empty_lines(screen, 25);
    queued_regex().is_match(&tail)
}

pub fn is_screen_prompt_empty(screen: &str) -> bool {
    let tail = tail_non_empty_lines(screen, 14);
    prompt_empty_regex().is_match(&tail)
}

/// Extract the full (untruncated) user text currently sitting inside the bottom terminal input box,
/// along with a `is_lossy` flag (`true` if a collapsed `[Pasted text ...]` pill or overflow makes
/// lossless save/clear/restore unsafe).
pub fn extract_full_prompt_text(screen: &str) -> Option<(String, bool)> {
    if is_screen_confirming(screen) {
        return None;
    }

    let tail = tail_non_empty_lines(screen, 26);
    let lines: Vec<&str> = tail.lines().collect();
    if lines.is_empty() {
        return None;
    }

    // Pass 1: Framed input box (Claude Code / Antigravity) — highest confidence.
    // Scan bottom-up for a prompt line immediately below a horizontal box divider (`───` / `━━━`).
    let mut located: Option<(usize, bool)> = None;
    for idx in (1..lines.len()).rev() {
        if strip_prompt_glyph(lines[idx]).is_some() && is_input_box_divider(lines[idx - 1]) {
            located = Some((idx, true));
            break;
        }
    }

    // Pass 2: Unframed bottom prompt (Codex `›`, minimal/unframed Claude/AGY, shell `❯`).
    if located.is_none() {
        let start = lines.len().saturating_sub(10);
        // Prefer dedicated TUI prompt glyphs (`❯` / `›`) over ASCII `>`
        for idx in (start..lines.len()).rev() {
            if let Some((glyph, _)) = strip_prompt_glyph(lines[idx])
                && matches!(glyph, '❯' | '›')
            {
                located = Some((idx, false));
                break;
            }
        }
        // Fallback to unframed ASCII `>` only if it is not a Markdown blockquote in output
        if located.is_none() {
            for idx in (start..lines.len()).rev() {
                if let Some(('>', _)) = strip_prompt_glyph(lines[idx]) {
                    // Reject consecutive `>` lines (multi-line Markdown blockquote)
                    if idx > 0 && lines[idx - 1].trim_start().starts_with('>') {
                        continue;
                    }
                    // Reject if followed by non-indented conversation prose before any divider/footer
                    let mut looks_like_blockquote = false;
                    for &after in &lines[idx + 1..] {
                        if is_input_box_divider(after) || tui_footer_line_regex().is_match(after) {
                            break;
                        }
                        if after.starts_with("  ")
                            || after.starts_with('\t')
                            || paste_pill_regex().is_match(after)
                        {
                            continue;
                        }
                        looks_like_blockquote = true;
                        break;
                    }
                    if !looks_like_blockquote {
                        located = Some((idx, false));
                        break;
                    }
                }
            }
        }
    }

    let (prompt_idx, framed) = located?;
    let (_, rest) = strip_prompt_glyph(lines[prompt_idx])?;
    let first_body = trim_prompt_whitespace(rest);

    let mut parts: Vec<String> = Vec::new();
    if !first_body.is_empty() && !prompt_placeholder_regex().is_match(first_body) {
        parts.push(first_body.to_string());
    }

    let has_bottom_divider = framed
        && lines[prompt_idx + 1..]
            .iter()
            .take(16)
            .any(|l| is_input_box_divider(l));

    let mut hit_boundary = false;
    for &line in lines[prompt_idx + 1..].iter().take(16) {
        if is_input_box_divider(line) {
            hit_boundary = true;
            break;
        }
        if !has_bottom_divider && tui_footer_line_regex().is_match(line) {
            hit_boundary = true;
            break;
        }
        let cont = trim_prompt_whitespace(line);
        if !cont.is_empty() {
            parts.push(cont.to_string());
        }
    }

    if parts.is_empty() {
        return None;
    }

    let joined = parts.join("\n");
    let is_lossy = paste_pill_regex().is_match(&joined) || (parts.len() >= 16 && !hit_boundary);
    Some((joined, is_lossy))
}

/// Detect whether the bottom terminal input box currently holds an unsubmitted user draft
/// (e.g. partial Chinese/English typing, multi-line continuation, or a `[Pasted text ...]` pill)
/// across Claude Code (`❯`), Antigravity (`>`), and Codex (`›`).
///
/// Returns `None` for all known empty input boxes (including NBSP `\u{00a0}` and gray
/// placeholder text), approval prompts (handled separately by `is_screen_confirming`),
/// and historical Markdown blockquotes (`> quote`) outside the active input box.
pub fn detect_prompt_draft(screen: &str) -> Option<String> {
    extract_full_prompt_text(screen).map(|(text, _)| truncate_chars(&text, 160))
}

/// When a Hub `message` collides with user text already sitting in the input box
/// (e.g. `"可以全部提交推送了【来自 调度台】..."`), separate and return ONLY the user's draft
/// around `message`. Returns `None` if `prompt_text` contains only `message` (no user draft).
pub fn extract_user_draft_around_message(prompt_text: &str, message: &str) -> Option<String> {
    let prompt_trimmed = prompt_text.trim();
    let msg_trimmed = message.trim();
    if prompt_trimmed.is_empty() || msg_trimmed.is_empty() {
        return None;
    }

    // Build non-whitespace char -> byte offset map for prompt_trimmed
    let p_map: Vec<(usize, char)> = prompt_trimmed
        .char_indices()
        .filter(|(_, c)| !c.is_whitespace())
        .collect();
    let p_compact: String = p_map.iter().map(|(_, c)| *c).collect();
    let m_compact: String = msg_trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    let m_chars: usize = m_compact.chars().count();

    if m_chars == 0 || p_map.is_empty() {
        return None;
    }

    // Locate message start/end in p_compact (char indices)
    let matched_range: Option<(usize, usize)> = if let Some(byte_pos) = p_compact.find(&m_compact) {
        let start_ci = p_compact[..byte_pos].chars().count();
        Some((start_ci, (start_ci + m_chars).min(p_map.len())))
    } else if m_chars >= 6 {
        let head_len = m_chars.min(18);
        let head_sig: String = m_compact.chars().take(head_len).collect();
        p_compact.find(&head_sig).map(|byte_pos| {
            let start_ci = p_compact[..byte_pos].chars().count();
            // Head matched but full message may be wrapped/clipped at end; strip to end
            (start_ci, p_map.len())
        })
    } else {
        None
    };

    let (start_ci, end_ci) = matched_range?;
    let start_byte = p_map.get(start_ci).map(|(b, _)| *b).unwrap_or(prompt_trimmed.len());
    let prefix = prompt_trimmed[..start_byte].trim();
    let suffix = if end_ci < p_map.len() {
        let end_byte = p_map[end_ci].0;
        prompt_trimmed[end_byte..].trim()
    } else {
        ""
    };

    match (prefix.is_empty(), suffix.is_empty()) {
        (true, true) => None,
        (false, true) => Some(prefix.to_string()),
        (true, false) => Some(suffix.to_string()),
        (false, false) => Some(format!("{prefix}{suffix}")),
    }
}

/// Inspect the input prompt area (bottom ~12 non-empty lines around `❯` / `>` / `›`)
/// to detect whether a pasted message is STILL sitting unsubmitted in the TUI input box.
/// Catches both:
/// 1. Collapsed bracketed-paste pills (`[Pasted text #1 +5 lines]`) on or near the prompt line;
/// 2. Residual tail characters (last ~24 non-whitespace chars) of `message` on/after the prompt line.
pub fn has_unsubmitted_input_in_prompt(screen: &str, message: &str) -> bool {
    let tail = tail_non_empty_lines(screen, 14);
    let lines: Vec<&str> = tail.lines().collect();
    if lines.is_empty() {
        return false;
    }

    // Locate the last prompt line (`❯`, `>`, or `›`) in the bottom screen area
    let prompt_idx = lines.iter().rposition(|l| {
        let t = l.trim_start();
        t.starts_with('❯') || t.starts_with('>') || t.starts_with('›')
    });

    let region = match prompt_idx {
        Some(idx) => {
            // Take from the prompt line down to the next divider/status footer (max 10 lines)
            let mut slice = Vec::new();
            for line in lines.iter().skip(idx).take(10) {
                let t = line.trim();
                if slice.len() > 0 && (t.starts_with("───") || t.starts_with("━━━")) {
                    break;
                }
                slice.push(*line);
            }
            slice.join("\n")
        }
        None => {
            // No prompt marker visible: inspect bottom 6 lines for paste pills or exact tail
            let start = lines.len().saturating_sub(6);
            lines[start..].join("\n")
        }
    };

    if paste_pill_regex().is_match(&region) {
        return true;
    }

    // Check if the trailing or leading non-whitespace signature of `message` is still present in the prompt region
    let msg_compact: String = message.chars().filter(|c| !c.is_whitespace()).collect();
    if !msg_compact.is_empty() {
        let total_chars = msg_compact.chars().count();
        let sig_len = total_chars.min(24);
        let tail_sig: String = msg_compact
            .chars()
            .skip(total_chars.saturating_sub(sig_len))
            .collect();
        let region_compact: String = region.chars().filter(|c| !c.is_whitespace()).collect();
        if sig_len >= 4 && region_compact.contains(&tail_sig) {
            return true;
        }
        // Also check the head signature so long wrapped/scrolled prompts are still detected
        if total_chars >= 4 {
            let head_sig: String = msg_compact.chars().take(total_chars.min(24)).collect();
            if region_compact.contains(&head_sig) {
                return true;
            }
        }
    }

    false
}

/// Fused state machine strictly enforcing priority:
/// `AwaitingApproval` > `Error` > `Working` > `Idle` > `Unknown`.
pub fn classify_state(
    osc: Option<&OscStatus>,
    screen_tail: &str,
    engine: Engine,
) -> (ConversationState, String) {
    let osc_state = osc
        .map(|s| s.state.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let osc_kind = osc
        .and_then(|s| s.kind.as_deref())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();

    // Priority 1: AwaitingApproval
    if matches!(
        osc_state.as_str(),
        "blocked" | "approval" | "awaiting_approval" | "permission"
    ) || matches!(osc_kind.as_str(), "approval" | "permission" | "confirm")
    {
        let detail = osc
            .and_then(|s| s.msg.as_deref())
            .filter(|m| !m.trim().is_empty())
            .map(|m| format!("osc7501 blocked: {}", truncate_chars(m.trim(), 120)))
            .unwrap_or_else(|| "osc7501 blocked".to_string());
        return (ConversationState::AwaitingApproval, detail);
    }
    if is_screen_confirming(screen_tail) {
        let tail = tail_non_empty_lines(screen_tail, 15);
        let matched = approval_regex()
            .find(&tail)
            .map(|m| m.as_str())
            .unwrap_or("confirmation prompt");
        return (
            ConversationState::AwaitingApproval,
            format!("screen approval prompt: {matched}"),
        );
    }

    // Priority 2: Error
    if matches!(osc_state.as_str(), "error" | "failed" | "crashed") {
        let detail = osc
            .and_then(|s| s.msg.as_deref())
            .filter(|m| !m.trim().is_empty())
            .map(|m| format!("osc7501 error: {}", truncate_chars(m.trim(), 120)))
            .unwrap_or_else(|| "osc7501 error".to_string());
        return (ConversationState::Error, detail);
    }
    if let Some(matched) = detect_screen_error(screen_tail) {
        return (
            ConversationState::Error,
            format!("screen error: {matched}"),
        );
    }

    // Priority 3: Working
    if matches!(
        osc_state.as_str(),
        "working" | "running" | "busy" | "thinking" | "in_progress" | "active"
    ) {
        let detail = osc
            .and_then(|s| s.msg.as_deref())
            .filter(|m| !m.trim().is_empty())
            .map(|m| format!("osc7501 working: {}", truncate_chars(m.trim(), 120)))
            .unwrap_or_else(|| "osc7501 working".to_string());
        return (ConversationState::Working, detail);
    }
    if is_screen_busy(screen_tail) {
        return (
            ConversationState::Working,
            "screen active indicator".to_string(),
        );
    }

    // Priority 4: Idle
    if matches!(
        osc_state.as_str(),
        "done" | "idle" | "ready" | "completed" | "waiting"
    ) {
        return (ConversationState::Idle, format!("osc7501 {osc_state}"));
    }
    if is_screen_prompt_empty(screen_tail) {
        return (ConversationState::Idle, "empty input prompt".to_string());
    }
    let tail14 = tail_non_empty_lines(screen_tail, 14);
    if done_timestamp_regex().is_match(&tail14) {
        return (ConversationState::Idle, "screen done marker".to_string());
    }
    if engine == Engine::Shell {
        if let Some(last_line) = tail14.lines().last() {
            let trimmed = last_line.trim_end();
            if trimmed.ends_with('$')
                || trimmed.ends_with('%')
                || trimmed.ends_with('#')
                || trimmed.ends_with('❯')
            {
                return (ConversationState::Idle, "shell prompt".to_string());
            }
        }
    }

    (ConversationState::Unknown, "no status signal".to_string())
}

pub fn detect_engine_from_signals(
    proc: Option<&TerminalProcess>,
    osc: Option<&OscStatus>,
    resume_records: &[ResumeRecord],
    title: Option<&str>,
    screen_tail: &str,
) -> (Engine, Option<u32>, Option<String>, Vec<u32>) {
    let mut candidate_pids = Vec::new();
    let mut push_pid = |pid: u32| {
        if pid > 0 && !candidate_pids.contains(&pid) {
            candidate_pids.push(pid);
        }
    };

    let mut infos: Vec<&ProcessInfo> = Vec::new();
    if let Some(p) = proc {
        if let Some(ref fg) = p.foreground {
            infos.push(fg);
            push_pid(fg.pid);
        }
        if let Some(ref ch) = p.child {
            infos.push(ch);
            push_pid(ch.pid);
        }
        for anc in &p.ancestors {
            infos.push(anc);
            push_pid(anc.pid);
        }
    }

    // 1. Check process tree for known AI engines (highest reliability + captures exact engine PID)
    for info in &infos {
        if let Some(engine) = match_engine_from_process(info) {
            // Put the matched engine PID at the front of candidate_pids
            candidate_pids.retain(|&p| p != info.pid);
            candidate_pids.insert(0, info.pid);
            return (
                engine,
                Some(info.pid),
                Some(info.name.clone()),
                candidate_pids,
            );
        }
    }

    // 2. Check OSC 7501 app / effective_app
    if let Some(o) = osc {
        for candidate in [o.effective_app.as_deref(), o.app.as_deref()]
            .into_iter()
            .flatten()
        {
            if let Some(engine) = match_engine_from_str(candidate) {
                let first_pid = infos.first().map(|p| p.pid);
                let first_name = infos.first().map(|p| p.name.clone());
                return (engine, first_pid, first_name, candidate_pids);
            }
        }
    }

    // 3. Check resume records
    for rec in resume_records.iter().rev() {
        if let Some(ref prog) = rec.program
            && let Some(engine) = match_engine_from_str(prog)
        {
            let first_pid = infos.first().map(|p| p.pid);
            let first_name = infos.first().map(|p| p.name.clone());
            return (engine, first_pid, first_name, candidate_pids);
        }
        if let Some(cmd0) = rec.command.first()
            && let Some(engine) = match_engine_from_str(cmd0)
        {
            let first_pid = infos.first().map(|p| p.pid);
            let first_name = infos.first().map(|p| p.name.clone());
            return (engine, first_pid, first_name, candidate_pids);
        }
    }

    // 4. Check terminal title & screen hints
    if let Some(t) = title {
        let lower = t.to_ascii_lowercase();
        if lower.contains("claude") {
            return (
                Engine::Claude,
                infos.first().map(|p| p.pid),
                infos.first().map(|p| p.name.clone()),
                candidate_pids,
            );
        }
        if lower.contains("antigravity") || lower.starts_with("agy ") || lower == "agy" {
            return (
                Engine::Agy,
                infos.first().map(|p| p.pid),
                infos.first().map(|p| p.name.clone()),
                candidate_pids,
            );
        }
        if lower.contains("codex") {
            return (
                Engine::Codex,
                infos.first().map(|p| p.pid),
                infos.first().map(|p| p.name.clone()),
                candidate_pids,
            );
        }
        if lower.contains("opencode") {
            return (
                Engine::Opencode,
                infos.first().map(|p| p.pid),
                infos.first().map(|p| p.name.clone()),
                candidate_pids,
            );
        }
    }

    let tail8 = tail_non_empty_lines(screen_tail, 10);
    if tail8.contains("Ask Codex to do anything") || tail8.contains("tab to queue message") {
        return (
            Engine::Codex,
            infos.first().map(|p| p.pid),
            infos.first().map(|p| p.name.clone()),
            candidate_pids,
        );
    }

    // 5. Fallback to shell or other
    if let Some(fg) = infos.first() {
        let lower = fg.name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "zsh" | "-zsh" | "bash" | "-bash" | "fish" | "-fish" | "sh" | "nu" | "pwsh"
        ) {
            return (
                Engine::Shell,
                Some(fg.pid),
                Some(fg.name.clone()),
                candidate_pids,
            );
        }
        return (
            Engine::Other,
            Some(fg.pid),
            Some(fg.name.clone()),
            candidate_pids,
        );
    }

    (Engine::Other, None, None, candidate_pids)
}

fn match_engine_from_process(info: &ProcessInfo) -> Option<Engine> {
    let fields = [
        Some(info.name.as_str()),
        Some(info.path.as_str()),
        info.invoked_path.as_deref(),
        info.argv0.as_deref(),
    ];
    for f in fields.into_iter().flatten() {
        if let Some(engine) = match_engine_from_str(f) {
            return Some(engine);
        }
    }
    None
}

fn match_engine_from_str(raw: &str) -> Option<Engine> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    if base == "claude"
        || base == "claude-code"
        || lower.contains("/claude-code")
        || lower.contains("/.claude/")
        || lower.ends_with("/claude")
    {
        return Some(Engine::Claude);
    }
    if base == "agy"
        || base == "antigravity"
        || base.starts_with("language_server_macos")
        || lower.contains("antigravity-cli")
        || lower.ends_with("/agy")
    {
        return Some(Engine::Agy);
    }
    if base == "codex"
        || lower.contains("@openai/codex")
        || lower.contains("/codex/")
        || lower.ends_with("/codex")
    {
        return Some(Engine::Codex);
    }
    if base == "opencode" || lower.ends_with("/opencode") {
        return Some(Engine::Opencode);
    }
    if base == "grok" {
        return Some(Engine::Grok);
    }
    None
}

pub fn extract_resume_session_id(records: &[ResumeRecord]) -> Option<String> {
    let ordered: Vec<&ResumeRecord> = records
        .iter()
        .filter(|r| r.chosen == Some(true))
        .chain(records.iter().rev().filter(|r| r.chosen != Some(true)))
        .collect();

    for rec in ordered {
        let mut iter = rec.command.iter();
        while let Some(arg) = iter.next() {
            if arg == "--resume" || arg == "-r" {
                if let Some(val) = iter.next()
                    && !val.trim().is_empty()
                {
                    return Some(val.trim().to_string());
                }
            } else if let Some(val) = arg.strip_prefix("--resume=")
                && !val.trim().is_empty()
            {
                return Some(val.trim().to_string());
            }
        }
    }
    None
}

fn extract_best_cwd(proc: Option<&TerminalProcess>, pwd_raw: Option<&str>) -> Option<String> {
    if let Some(p) = proc {
        // Prefer child/ancestor AI process cwd if foreground is in a subshell or same
        if let Some(ref fg) = p.foreground
            && let Some(ref c) = fg.cwd
            && !c.is_empty()
        {
            return Some(c.clone());
        }
        if let Some(ref ch) = p.child
            && let Some(ref c) = ch.cwd
            && !c.is_empty()
        {
            return Some(c.clone());
        }
        for anc in &p.ancestors {
            if let Some(ref c) = anc.cwd
                && !c.is_empty()
            {
                return Some(c.clone());
            }
        }
    }
    if let Some(raw) = pwd_raw
        && let Some(pb) = parse_file_url_or_path(raw)
    {
        return Some(pb.to_string_lossy().into_owned());
    }
    None
}

pub fn collect_git_metadata(cwd: &Path) -> Option<GitMetadata> {
    if !cwd.exists() {
        return None;
    }
    let cwd_str = cwd.to_string_lossy().into_owned();

    // Run `rev-parse` and `status --porcelain=v2 --branch` in parallel (2 git spawns instead of 4 sequential!)
    let (rev_out, status_out) = std::thread::scope(|s| {
        let h_rev = s.spawn(|| {
            Command::new("git")
                .args([
                    "-C",
                    &cwd_str,
                    "rev-parse",
                    "--show-toplevel",
                    "--git-dir",
                    "--git-common-dir",
                ])
                .stdin(Stdio::null())
                .output()
                .ok()
        });
        let h_st = s.spawn(|| {
            Command::new("git")
                .args(["-C", &cwd_str, "status", "--porcelain=v2", "--branch"])
                .stdin(Stdio::null())
                .output()
                .ok()
        });
        (h_rev.join().ok().flatten(), h_st.join().ok().flatten())
    });

    let out = rev_out?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().map(str::trim).collect();
    if lines.len() < 3 {
        return None;
    }
    let repo_root = lines[0].to_string();
    let git_dir = resolve_git_path(cwd, lines[1]);
    let git_common_dir = resolve_git_path(cwd, lines[2]);
    let is_worktree = git_dir != git_common_dir;
    let worktree_path = if is_worktree {
        Some(repo_root.clone())
    } else {
        None
    };

    let mut branch: Option<String> = None;
    let mut head_short_sha: Option<String> = None;
    let mut dirty_count: usize = 0;

    if let Some(st) = status_out
        && st.status.success()
    {
        for line in String::from_utf8_lossy(&st.stdout).lines() {
            if let Some(rest) = line.strip_prefix("# branch.oid ") {
                let oid = rest.trim();
                if !oid.is_empty() && oid != "(initial)" {
                    head_short_sha = Some(oid.chars().take(7).collect());
                }
            } else if let Some(rest) = line.strip_prefix("# branch.head ") {
                let head = rest.trim();
                if !head.is_empty() && head != "(detached)" {
                    branch = Some(head.to_string());
                }
            } else if !line.starts_with('#') && !line.trim().is_empty() {
                dirty_count += 1;
            }
        }
    }

    Some(GitMetadata {
        repo_root,
        branch,
        head_short_sha,
        dirty_count,
        is_worktree,
        worktree_path,
    })
}

fn resolve_git_path(cwd: &Path, raw: &str) -> PathBuf {
    let p = PathBuf::from(raw);
    let abs = if p.is_absolute() { p } else { cwd.join(p) };
    std::fs::canonicalize(&abs).unwrap_or(abs)
}

pub(crate) fn discover_blocks(
    rex: &RexClient,
    session_filter: Option<&str>,
    approval_cfg: &ApprovalConfig,
) -> Result<Vec<ConversationSummary>> {
    let mut blocks = rex.list_all_blocks()?;
    if let Some(sf) = session_filter {
        let sf_trim = sf.trim();
        if !sf_trim.is_empty() {
            blocks.retain(|b| b.session_id == sf_trim || b.session_label == sf_trim);
        }
    }

    let mut win_counts: HashMap<String, usize> = HashMap::new();
    for b in &blocks {
        *win_counts.entry(b.window_id.clone()).or_insert(0) += 1;
    }

    let raw_results: Vec<Option<(FlatBlock, Option<TerminalProcess>, Option<OscStatus>, Vec<ResumeRecord>, Option<String>, Option<String>, String)>> =
        std::thread::scope(|scope| {
            let max_workers = 12usize.min(blocks.len().max(1));
            let chunk_size = blocks.len().div_ceil(max_workers).max(1);
            let mut handles = Vec::new();

            for chunk in blocks.chunks(chunk_size) {
                let handle = scope.spawn(move || {
                    let mut local = Vec::with_capacity(chunk.len());
                    for b in chunk {
                        local.push(probe_single_block(rex, b));
                    }
                    local
                });
                handles.push(handle);
            }

            let mut all = Vec::with_capacity(blocks.len());
            for h in handles {
                if let Ok(mut part) = h.join() {
                    all.append(&mut part);
                }
            }
            all
        });

    // Deduplicate git metadata collection across blocks sharing the same cwd
    let mut unique_cwds: HashSet<String> = HashSet::new();
    let mut intermediate = Vec::with_capacity(raw_results.len());
    for item in raw_results.into_iter().flatten() {
        let cwd = extract_best_cwd(item.1.as_ref(), item.5.as_deref());
        if let Some(ref c) = cwd {
            unique_cwds.insert(c.clone());
        }
        intermediate.push((item, cwd));
    }

    let cwds: Vec<String> = unique_cwds.into_iter().collect();
    let git_by_cwd: HashMap<String, Option<GitMetadata>> = if rex.is_remote() {
        HashMap::new()
    } else {
        std::thread::scope(|scope| {
            let max_workers = 8usize.min(cwds.len().max(1));
            let chunk_size = cwds.len().div_ceil(max_workers).max(1);
            let mut handles = Vec::new();
            for chunk in cwds.chunks(chunk_size) {
                let handle = scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|c| (c.clone(), collect_git_metadata(Path::new(c))))
                        .collect::<Vec<_>>()
                });
                handles.push(handle);
            }
            let mut map = HashMap::new();
            for h in handles {
                if let Ok(pairs) = h.join() {
                    for (k, v) in pairs {
                        map.insert(k, v);
                    }
                }
            }
            map
        })
    };

    let mut out = Vec::with_capacity(intermediate.len());
    for ((flat, proc, osc, resume_records, title, _pwd, screen_tail), cwd) in intermediate {
        let (engine, pid, process_name, candidate_pids) = detect_engine_from_signals(
            proc.as_ref(),
            osc.as_ref(),
            &resume_records,
            title.as_deref(),
            &screen_tail,
        );
        let (state, state_reason) = classify_state(osc.as_ref(), &screen_tail, engine);
        let resume_session_id = extract_resume_session_id(&resume_records);
        let git = cwd.as_ref().and_then(|c| git_by_cwd.get(c)).cloned().flatten();
        let label = if flat.block_label.trim().is_empty() {
            flat.window_label.clone()
        } else {
            flat.block_label.clone()
        };
        let is_grouped = win_counts.get(&flat.window_id).copied().unwrap_or(1) > 1
            || (!flat.window_label.is_empty() && flat.window_label != label);

        let screen_tail_hint = {
            let t = tail_non_empty_lines(&screen_tail, 4);
            if t.is_empty() {
                None
            } else {
                Some(truncate_chars(&t, 280))
            }
        };

        let last_activity_at = osc.as_ref().and_then(|o| o.updated_at.clone());

        let approval_prompt = if state == ConversationState::AwaitingApproval {
            extract_approval_prompt(&screen_tail, approval_cfg)
        } else {
            None
        };

        let mut item = ConversationSummary {
            host: rex.host_name().to_string(),
            session_id: flat.session_id,
            session_label: flat.session_label,
            window_id: flat.window_id,
            window_label: flat.window_label,
            block_id: flat.block_id,
            label,
            flavor: flat.flavor,
            is_grouped,
            is_active_window: flat.is_active_window,
            is_focused: flat.is_focused,
            engine,
            state,
            state_reason,
            triage: TriageBucket::Idle,
            pid,
            candidate_pids,
            process_name,
            cwd,
            terminal_title: title,
            osc_status: osc,
            resume_session_id,
            session_file: None,
            git,
            model: None,
            last_user_message: None,
            last_assistant_summary: None,
            last_activity_at,
            screen_tail_hint,
            checkpoint: None,
            active_task_id: None,
            active_task_title: None,
            task_note: None,
            open_gates_count: 0,
            unread_mail_count: 0,
            has_new_intervention: false,
            approval_prompt,
        };
        item.triage = classify_triage(&item);
        out.push(item);
    }

    Ok(out)
}

/// Targeted single-block probe used by `HubService::inspect()` so inspecting 1 conversation
/// never scans or probes any other unrelated blocks in the session.
pub(crate) fn probe_single_conversation(
    rex: &RexClient,
    flat: &FlatBlock,
    is_grouped: bool,
    approval_cfg: &ApprovalConfig,
) -> ConversationSummary {
    let (_, proc, osc, resume_records, title, pwd, screen_tail) =
        probe_single_block(rex, flat).unwrap_or_else(|| {
            (
                flat.clone(),
                None,
                None,
                Vec::new(),
                None,
                None,
                String::new(),
            )
        });

    let cwd = extract_best_cwd(proc.as_ref(), pwd.as_deref());
    let git = if rex.is_remote() {
        None
    } else {
        cwd.as_deref()
            .and_then(|c| collect_git_metadata(Path::new(c)))
    };
    let (engine, pid, process_name, candidate_pids) = detect_engine_from_signals(
        proc.as_ref(),
        osc.as_ref(),
        &resume_records,
        title.as_deref(),
        &screen_tail,
    );
    let (state, state_reason) = classify_state(osc.as_ref(), &screen_tail, engine);
    let resume_session_id = extract_resume_session_id(&resume_records);
    let label = if flat.block_label.trim().is_empty() {
        flat.window_label.clone()
    } else {
        flat.block_label.clone()
    };
    let effective_grouped =
        is_grouped || (!flat.window_label.is_empty() && flat.window_label != label);
    let screen_tail_hint = {
        let t = tail_non_empty_lines(&screen_tail, 4);
        if t.is_empty() {
            None
        } else {
            Some(truncate_chars(&t, 280))
        }
    };
    let last_activity_at = osc.as_ref().and_then(|o| o.updated_at.clone());
    let approval_prompt = if state == ConversationState::AwaitingApproval {
        extract_approval_prompt(&screen_tail, approval_cfg)
    } else {
        None
    };

    let mut item = ConversationSummary {
        host: rex.host_name().to_string(),
        session_id: flat.session_id.clone(),
        session_label: flat.session_label.clone(),
        window_id: flat.window_id.clone(),
        window_label: flat.window_label.clone(),
        block_id: flat.block_id.clone(),
        label,
        flavor: flat.flavor.clone(),
        is_grouped: effective_grouped,
        is_active_window: flat.is_active_window,
        is_focused: flat.is_focused,
        engine,
        state,
        state_reason,
        triage: TriageBucket::Idle,
        pid,
        candidate_pids,
        process_name,
        cwd,
        terminal_title: title,
        osc_status: osc,
        resume_session_id,
        session_file: None,
        git,
        model: None,
        last_user_message: None,
        last_assistant_summary: None,
        last_activity_at,
        screen_tail_hint,
        checkpoint: None,
        active_task_id: None,
        active_task_title: None,
        task_note: None,
        open_gates_count: 0,
        unread_mail_count: 0,
        has_new_intervention: false,
        approval_prompt,
    };
    item.triage = classify_triage(&item);
    item
}

fn probe_single_block(
    rex: &RexClient,
    b: &FlatBlock,
) -> Option<(
    FlatBlock,
    Option<TerminalProcess>,
    Option<OscStatus>,
    Vec<ResumeRecord>,
    Option<String>,
    Option<String>,
    String,
)> {
    let is_terminal = b.flavor.is_empty() || b.flavor.contains("terminal");
    if !is_terminal {
        return Some((b.clone(), None, None, Vec::new(), None, None, String::new()));
    }

    let sid = b.session_id.as_str();
    let bid = b.block_id.as_str();

    // Execute independent Rex terminal RPCs concurrently for this block
    let (proc, osc, resume_records, title, screen) = std::thread::scope(|s| {
        let h_proc = s.spawn(|| rex.terminal_process(sid, bid).ok());
        let h_osc = s.spawn(|| {
            rex.terminal_program_status(sid, bid)
                .ok()
                .and_then(|resp| pick_latest_osc_status(resp.records))
        });
        let h_resume = s.spawn(|| {
            rex.terminal_resume_records(sid, bid)
                .map(|r| r.records)
                .unwrap_or_default()
        });
        let h_title = s.spawn(|| {
            rex.terminal_title(sid, bid)
                .ok()
                .map(|t| t.title)
                .filter(|t| !t.trim().is_empty())
        });
        let h_screen = s.spawn(|| {
            rex.terminal_format(sid, bid, true, true, true)
                .ok()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| rex.terminal_format(sid, bid, true, true, false).ok())
                .unwrap_or_default()
        });
        (
            h_proc.join().ok().flatten(),
            h_osc.join().ok().flatten(),
            h_resume.join().ok().unwrap_or_default(),
            h_title.join().ok().flatten(),
            h_screen.join().ok().unwrap_or_default(),
        )
    });

    // Skip `terminal_pwd` RPC when `process` already yielded a cwd
    let pwd = if extract_best_cwd(proc.as_ref(), None).is_some() {
        None
    } else {
        rex.terminal_pwd(sid, bid).ok().and_then(|p| p.pwd)
    };
    let screen_tail = tail_non_empty_lines(&screen, 45);

    Some((b.clone(), proc, osc, resume_records, title, pwd, screen_tail))
}

fn pick_latest_osc_status(mut records: Vec<ProgramStatusRecord>) -> Option<OscStatus> {
    if records.is_empty() {
        return None;
    }
    records.sort_by(|a, b| {
        super::sessions::compare_timestamp(
            a.updated_at.as_deref().unwrap_or_default(),
            b.updated_at.as_deref().unwrap_or_default(),
        )
    });
    records.pop().map(OscStatus::from)
}

pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut iter = s.chars();
    let collected: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}
