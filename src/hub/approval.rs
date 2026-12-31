use crate::config::{ApprovalConfig, Config};
use crate::hub::delivery::{
    DeliveryResult, DeliveryStatus, SendRequest, resolve_target_block, send_message,
};
use crate::hub::discovery::{
    ConversationState, Engine, classify_state, discover_blocks, is_screen_confirming,
    tail_non_empty_lines, truncate_chars,
};
use crate::hub::orchestration::resolve_wake_block;
use crate::hub::store::HubStore;
use crate::rex_client::RexClient;
use anyhow::Result;
use chrono::Utc;
use regex::Regex;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "level", rename_all = "snake_case")]
pub enum SafetyVerdict {
    SafeWhitelist { matched_commands: Vec<String> },
    NeedsReview { reasons: Vec<String> },
    HighRiskBlocked { matched_rules: Vec<String> },
}

impl SafetyVerdict {
    pub fn level_str(&self) -> &'static str {
        match self {
            SafetyVerdict::SafeWhitelist { .. } => "safe_whitelist",
            SafetyVerdict::NeedsReview { .. } => "needs_review",
            SafetyVerdict::HighRiskBlocked { .. } => "high_risk_blocked",
        }
    }

    pub fn is_safe(&self) -> bool {
        matches!(self, SafetyVerdict::SafeWhitelist { .. })
    }

    pub fn is_high_risk(&self) -> bool {
        matches!(self, SafetyVerdict::HighRiskBlocked { .. })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalPrompt {
    /// `"bash_command"` | `"allow_prompt"` | `"confirm_prompt"` | `"generic"`
    pub kind: String,
    pub title: Option<String>,
    pub command: String,
    pub reason: Option<String>,
    pub options: Vec<String>,
    pub fingerprint: String,
    pub safety: SafetyVerdict,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalAuditEntry {
    pub id: i64,
    pub block_id: String,
    pub label: String,
    pub engine: String,
    pub command: String,
    pub reason: Option<String>,
    pub safety_level: String,
    /// `"approved"` | `"denied"` | `"auto_approved"` | `"blocked_high_risk"`
    pub decision: String,
    pub actor: String,
    pub note: Option<String>,
    pub fingerprint: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingApprovalItem {
    pub session_id: String,
    pub block_id: String,
    pub label: String,
    pub engine: Engine,
    pub cwd: Option<String>,
    pub prompt: ApprovalPrompt,
    pub action_taken: Option<String>,
    pub audit_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalsRequest {
    pub session: Option<String>,
    #[serde(default)]
    pub auto_approve: bool,
    pub wake_coordinator: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalsResponse {
    pub total_pending: usize,
    pub auto_approved_count: usize,
    pub blocked_high_risk_count: usize,
    pub needs_review_count: usize,
    pub items: Vec<PendingApprovalItem>,
    pub woken_coordinators: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApproveRequest {
    pub target: String,
    pub session: Option<String>,
    pub reason: Option<String>,
    #[serde(default)]
    pub force: bool,
    /// `"human"` | `"coordinator"` | `"auto_whitelist"`
    pub actor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApproveResult {
    pub ok: bool,
    /// `"approved"` | `"auto_approved"` | `"blocked_high_risk"` | `"policy_denied"` | `"not_awaiting_approval"` | `"not_found"` | `"still_confirming"`
    pub decision: String,
    pub target: String,
    pub block_id: Option<String>,
    pub label: Option<String>,
    pub prompt: Option<ApprovalPrompt>,
    pub audit_id: Option<i64>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DenyRequest {
    pub target: String,
    pub session: Option<String>,
    pub reason: Option<String>,
    pub actor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DenyResult {
    pub ok: bool,
    /// `"denied"` | `"not_awaiting_approval"` | `"not_found"` | `"still_confirming"`
    pub decision: String,
    pub target: String,
    pub block_id: Option<String>,
    pub label: Option<String>,
    pub prompt: Option<ApprovalPrompt>,
    pub followup_delivery: Option<DeliveryResult>,
    pub audit_id: Option<i64>,
    pub message: String,
}

// ---------------------------------------------------------------------------
// 1. Prompt Extraction
// ---------------------------------------------------------------------------

fn option_line_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*(?:[❯›>]\s*)?(?:\d+\.\s+.+|Allow\s+\(?(?:once|always|for this session)\)?.*)$")
            .expect("valid option regex")
    })
}

fn confirm_footer_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(Do you want to|Press enter to confirm|Esc to cancel|\[y/n\]|Allow\s*\(?(?:once|always)|Yes,\s*allow)")
            .expect("valid confirm footer regex")
    })
}

fn reason_hint_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(can't be sure|cannot be sure|Command contains|requires approval|ambiguous|shell expansion|outside workspace|permission|unsafe|substitution|Warning:)")
            .expect("valid reason regex")
    })
}

fn is_horizontal_rule(line: &str) -> bool {
    let t = line.trim();
    if t.chars().count() < 4 {
        return false;
    }
    t.chars()
        .all(|c| matches!(c, '─' | '╌' | '┄' | '┈' | '━' | '═' | '-' | '=' | '┌' | '┐' | '└' | '┘' | '╭' | '╮' | '╰' | '╯'))
}

fn strip_box_borders(line: &str) -> Option<&str> {
    let t = line.trim();
    if let Some(rest) = t.strip_prefix('│').or_else(|| t.strip_prefix('┃')) {
        let inner = rest
            .strip_suffix('│')
            .or_else(|| rest.strip_suffix('┃'))
            .unwrap_or(rest);
        Some(inner.trim())
    } else {
        None
    }
}

/// Extract structured confirmation prompt details + safety verdict from a live terminal screen.
/// Returns `None` if the screen does not show a confirmation dialog.
pub fn extract_approval_prompt(screen: &str, cfg: &ApprovalConfig) -> Option<ApprovalPrompt> {
    if !is_screen_confirming(screen) {
        return None;
    }

    let tail = tail_non_empty_lines(screen, 45);
    let lines: Vec<&str> = tail.lines().collect();
    if lines.is_empty() {
        return None;
    }

    // Determine prompt kind
    let lower_tail = tail.to_ascii_lowercase();
    let kind = if lower_tail.contains("bash command")
        || lower_tail.contains("shell command")
        || lower_tail.contains("run command")
    {
        "bash_command".to_string()
    } else if lower_tail.contains("allow once")
        || lower_tail.contains("allow (once")
        || lower_tail.contains("allow always")
        || lower_tail.contains("allow for this session")
    {
        "allow_prompt".to_string()
    } else if lower_tail.contains("[y/n]")
        || lower_tail.contains("do you want to")
        || lower_tail.contains("press enter to confirm")
    {
        "confirm_prompt".to_string()
    } else {
        "generic".to_string()
    };

    // Find footer anchor (`Do you want to...` / `[y/n]` / `Press enter to confirm` / `Allow once`)
    let footer_idx = lines
        .iter()
        .rposition(|l| {
            let ll = l.to_ascii_lowercase();
            ll.contains("do you want to")
                || ll.contains("press enter to confirm")
                || ll.contains("[y/n]")
                || ll.contains("allow once")
                || ll.contains("allow (once")
        })
        .unwrap_or(lines.len().saturating_sub(1));

    // Extract selectable options starting from footer_idx downward
    let mut options: Vec<String> = Vec::new();
    for line in lines.iter().skip(footer_idx) {
        let t = line.trim();
        if option_line_regex().is_match(t) {
            let cleaned = t
                .trim_start_matches(|c| matches!(c, '❯' | '›' | '>' | ' '))
                .trim()
                .to_string();
            if !cleaned.is_empty() && !options.contains(&cleaned) {
                options.push(cleaned);
            }
        }
    }
    if options.is_empty() && lower_tail.contains("[y/n]") {
        options.push("y".to_string());
        options.push("n".to_string());
    }

    // Locate header above footer (`Bash command`, `Shell command`, `Run command`, or top horizontal rule)
    let header_idx = lines[..footer_idx].iter().rposition(|l| {
        let t = l.trim().to_ascii_lowercase();
        t == "bash command"
            || t.starts_with("bash command")
            || t == "shell command"
            || t.starts_with("run command")
            || t.starts_with("tool:")
    });

    let title = header_idx.map(|idx| lines[idx].trim().to_string());

    // Slice body lines between header (or last divider before footer) and footer
    let body_start = match header_idx {
        Some(h) => h + 1,
        None => lines[..footer_idx]
            .iter()
            .rposition(|l| is_horizontal_rule(l))
            .map(|r| r + 1)
            .unwrap_or_else(|| footer_idx.saturating_sub(12)),
    };
    let body_lines = &lines[body_start..footer_idx];

    // Check if there is a `│ ...` boxed command block (e.g. Claude Code `╌╌╌` + `│ ` box)
    let mut boxed_cmd_lines: Vec<String> = Vec::new();
    let mut plain_cmd_lines: Vec<String> = Vec::new();
    let mut reason_lines: Vec<String> = Vec::new();
    let mut seen_reason = false;

    for raw in body_lines {
        let t = raw.trim();
        if t.is_empty() || is_horizontal_rule(t) {
            continue;
        }
        if let Some(inner) = strip_box_borders(raw) {
            if !inner.is_empty() {
                boxed_cmd_lines.push(inner.to_string());
            }
            continue;
        }
        if reason_hint_regex().is_match(t) || (seen_reason && !t.starts_with('$')) {
            seen_reason = true;
            reason_lines.push(t.to_string());
            continue;
        }
        if !confirm_footer_regex().is_match(t) && !option_line_regex().is_match(t) {
            plain_cmd_lines.push(t.to_string());
        }
    }

    let command = if !boxed_cmd_lines.is_empty() {
        join_wrapped_command(&boxed_cmd_lines)
    } else if !plain_cmd_lines.is_empty() {
        join_wrapped_command(&plain_cmd_lines)
    } else {
        // Fallback: use the footer line itself when no separate command body exists
        lines
            .get(footer_idx)
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    };

    let reason = if reason_lines.is_empty() {
        None
    } else {
        Some(reason_lines.join(" "))
    };

    let fingerprint = compute_fingerprint(&command, reason.as_deref());
    let safety = evaluate_command_safety(&command, cfg);

    Some(ApprovalPrompt {
        kind,
        title,
        command,
        reason,
        options,
        fingerprint,
        safety,
    })
}

fn join_wrapped_command(lines: &[String]) -> String {
    let mut out = String::new();
    for line in lines {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        if out.is_empty() {
            out.push_str(l);
        } else if out.ends_with('\\') {
            out.pop();
            out.push(' ');
            out.push_str(l);
        } else if out.ends_with(';')
            || out.ends_with('|')
            || out.ends_with("&&")
            || out.ends_with("||")
            || out.ends_with('(')
            || l.starts_with('|')
            || l.starts_with("&&")
            || l.starts_with("||")
            || l.starts_with(';')
        {
            out.push(' ');
            out.push_str(l);
        } else {
            out.push(' ');
            out.push_str(l);
        }
    }
    out.trim().to_string()
}

pub fn compute_fingerprint(command: &str, reason: Option<&str>) -> String {
    let norm_cmd: String = command.split_whitespace().collect::<Vec<_>>().join(" ");
    let norm_reason: String = reason
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let input = format!("{norm_cmd}\n{norm_reason}");
    // Deterministic 64-bit FNV-1a hash
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in input.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

// ---------------------------------------------------------------------------
// 2. Layered Safety Evaluation (Hard Blacklist -> Strict Segmented Whitelist)
// ---------------------------------------------------------------------------

struct DenyRule {
    name: &'static str,
    regex: Regex,
}

fn hard_deny_rules() -> &'static [DenyRule] {
    static RULES: OnceLock<Vec<DenyRule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let defs: &[(&str, &str)] = &[
            (
                "delete_rm_rmdir_unlink_shred_mkfs",
                r"(?i)(?:^|[\s;|&(`'])(?:/(?:usr/)?bin/)?(?:rm|rmdir|unlink|shred|mkfs(?:\.[a-z0-9]+)?)(?:$|[\s;|&)`'])",
            ),
            (
                "disk_dd",
                r"(?i)(?:^|[\s;|&(])(?:/bin/)?dd\s+",
            ),
            ("diskutil_erase", r"(?i)\bdiskutil\s+erase\w*\b"),
            ("find_delete", r"(?i)\bfind\b[^;|&]*\s-delete\b"),
            (
                "git_force_push",
                r"(?i)\bgit\s+(?:-[a-zA-Z]\s+\S+\s+)*push\b[^;|&]*(?:\s--force(?:-with-lease)?\b|\s-f\b)",
            ),
            (
                "git_reset_hard",
                r"(?i)\bgit\s+(?:-[a-zA-Z]\s+\S+\s+)*reset\s+--hard\b",
            ),
            (
                "git_clean_force",
                r"(?i)\bgit\s+(?:-[a-zA-Z]\s+\S+\s+)*clean\b[^;|&]*\s-[a-zA-Z]*f",
            ),
            (
                "git_branch_force_delete",
                r"(?i)\bgit\s+(?:-[a-zA-Z]\s+\S+\s+)*branch\b[^;|&]*\s-D\b",
            ),
            (
                "sql_destructive",
                r"(?i)\b(?:DROP\s+TABLE|DROP\s+DATABASE|TRUNCATE\s+TABLE?|DELETE\s+FROM)\b",
            ),
            ("kubectl_delete", r"(?i)\bkubectl\s+delete\b"),
            ("nomad_stop", r"(?i)\bnomad\s+(?:job\s+)?stop\b"),
            ("terraform_destroy", r"(?i)\bterraform\s+destroy\b"),
            (
                "systemctl_stop_restart",
                r"(?i)\bsystemctl\s+(?:stop|restart|disable)\b",
            ),
            (
                "privilege_or_eval",
                r"(?i)(?:^|[\s;|&(`'])(?:/(?:usr/)?bin/)?(?:sudo|chmod|chown|eval)(?:$|[\s;|&)`'])",
            ),
            (
                "remote_pipe_shell",
                r"(?i)\b(?:curl|wget)\b[^;|&]*\|\s*(?:env\s+)?(?:sh|bash|zsh)\b",
            ),
            (
                "redirect_system_dir",
                r">{1,2}\s*/(?:etc|usr|bin|sbin|System|Library)/",
            ),
        ];
        defs.iter()
            .map(|(name, pat)| DenyRule {
                name,
                regex: Regex::new(pat).expect("valid deny regex"),
            })
            .collect()
    })
}

/// Strictly evaluate a shell command string into `HighRiskBlocked`, `SafeWhitelist`, or `NeedsReview`.
pub fn evaluate_command_safety(command: &str, cfg: &ApprovalConfig) -> SafetyVerdict {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return SafetyVerdict::NeedsReview {
            reasons: vec!["empty command cannot be auto-approved".to_string()],
        };
    }

    // Priority 1: Hard blacklist (unbypassable)
    let mut matched_rules = Vec::new();
    for rule in hard_deny_rules() {
        if rule.regex.is_match(trimmed) {
            matched_rules.push(rule.name.to_string());
        }
    }
    for extra in &cfg.extra_deny_patterns {
        let pat = extra.trim();
        if pat.is_empty() {
            continue;
        }
        let hit = Regex::new(pat)
            .map(|re| re.is_match(trimmed))
            .unwrap_or_else(|_| trimmed.to_ascii_lowercase().contains(&pat.to_ascii_lowercase()));
        if hit {
            matched_rules.push(format!("extra_deny:{pat}"));
        }
    }
    if !matched_rules.is_empty() {
        return SafetyVerdict::HighRiskBlocked { matched_rules };
    }

    // Priority 2: Strict segmented static whitelist
    let mut matched_commands = Vec::new();
    let mut review_reasons = Vec::new();
    validate_shell_script(trimmed, cfg, &mut matched_commands, &mut review_reasons, 0);

    if !review_reasons.is_empty() {
        return SafetyVerdict::NeedsReview {
            reasons: review_reasons,
        };
    }
    if matched_commands.is_empty() {
        return SafetyVerdict::NeedsReview {
            reasons: vec!["no statically identifiable whitelisted command".to_string()],
        };
    }

    SafetyVerdict::SafeWhitelist { matched_commands }
}

fn validate_shell_script(
    input: &str,
    cfg: &ApprovalConfig,
    matched_commands: &mut Vec<String>,
    review_reasons: &mut Vec<String>,
    depth: usize,
) {
    if depth > 6 {
        push_unique(review_reasons, "excessive command nesting depth".to_string());
        return;
    }

    // 1. Recursively extract & validate all `$(...)` command substitutions and detect unclosed quotes/backticks
    let (cleaned, substs) = match extract_command_substitutions(input) {
        Ok(res) => res,
        Err(reason) => {
            push_unique(review_reasons, reason);
            return;
        }
    };
    for sub in substs {
        validate_shell_script(&sub, cfg, matched_commands, review_reasons, depth + 1);
    }

    // 2. Split into top-level command segments (`;`, `&&`, `||`, `|`, `&`, `\n`) outside quotes
    let segments = match split_top_level_segments(&cleaned) {
        Ok(segs) => segs,
        Err(reason) => {
            push_unique(review_reasons, reason);
            return;
        }
    };

    for seg in segments {
        validate_single_segment(&seg, cfg, matched_commands, review_reasons);
    }
}

/// Replace `$(...)` blocks with harmless placeholder tokens while returning their inner scripts
/// for recursive validation. Rejects backticks and unbalanced quotes/parentheses.
fn extract_command_substitutions(input: &str) -> Result<(String, Vec<String>), String> {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut substs = Vec::new();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;

    while i < chars.len() {
        let c = chars[i];
        if in_single {
            out.push(c);
            if c == '\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if c == '\\' && i + 1 < chars.len() {
            out.push(c);
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if !in_double && c == '\'' {
            in_single = true;
            out.push(c);
            i += 1;
            continue;
        }
        if c == '"' {
            in_double = !in_double;
            out.push(c);
            i += 1;
            continue;
        }
        if c == '`' {
            return Err("backtick command substitution requires review".to_string());
        }
        if c == '$' && i + 1 < chars.len() && chars[i + 1] == '(' {
            // Arithmetic expansion `$((...))` is not a command execution
            if i + 2 < chars.len() && chars[i + 2] == '(' {
                out.push_str("$((");
                i += 3;
                continue;
            }
            let start = i + 2;
            let mut j = start;
            let mut paren_depth = 1usize;
            let mut sub_single = false;
            let mut sub_double = false;
            while j < chars.len() && paren_depth > 0 {
                let sc = chars[j];
                if sub_single {
                    if sc == '\'' {
                        sub_single = false;
                    }
                    j += 1;
                    continue;
                }
                if sc == '\\' && j + 1 < chars.len() {
                    j += 2;
                    continue;
                }
                if !sub_double && sc == '\'' {
                    sub_single = true;
                } else if sc == '"' {
                    sub_double = !sub_double;
                } else if !sub_double {
                    if sc == '(' {
                        paren_depth += 1;
                    } else if sc == ')' {
                        paren_depth -= 1;
                    }
                }
                j += 1;
            }
            if paren_depth != 0 {
                return Err("unclosed command substitution `$(`".to_string());
            }
            let inner: String = chars[start..j - 1].iter().collect();
            if !inner.trim().is_empty() {
                substs.push(inner);
            }
            out.push_str("__SUBST__");
            i = j;
            continue;
        }
        out.push(c);
        i += 1;
    }

    if in_single || in_double {
        return Err("unbalanced quote in command".to_string());
    }
    Ok((out, substs))
}

fn split_top_level_segments(input: &str) -> Result<Vec<String>, String> {
    let chars: Vec<char> = input.chars().collect();
    let mut segments = Vec::new();
    let mut cur = String::new();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut paren_depth = 0usize;
    let mut brace_depth = 0usize;

    while i < chars.len() {
        let c = chars[i];
        if in_single {
            cur.push(c);
            if c == '\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if c == '\\' && i + 1 < chars.len() {
            cur.push(c);
            cur.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if !in_double && c == '\'' {
            in_single = true;
            cur.push(c);
            i += 1;
            continue;
        }
        if c == '"' {
            in_double = !in_double;
            cur.push(c);
            i += 1;
            continue;
        }
        if !in_double {
            if c == '(' {
                // Process substitution `<(` / `>(` requires review
                if cur.ends_with('<') || cur.ends_with('>') {
                    return Err("process substitution `<(...)`/`>(...)` requires review".to_string());
                }
                paren_depth += 1;
                cur.push(c);
                i += 1;
                continue;
            }
            if c == ')' && paren_depth > 0 {
                paren_depth -= 1;
                cur.push(c);
                i += 1;
                continue;
            }
            if c == '{' && cur.ends_with('$') {
                brace_depth += 1;
                cur.push(c);
                i += 1;
                continue;
            }
            if c == '}' && brace_depth > 0 {
                brace_depth -= 1;
                cur.push(c);
                i += 1;
                continue;
            }

            if paren_depth == 0 && brace_depth == 0 {
                // Check for `&&` or `||`
                if (c == '&' && i + 1 < chars.len() && chars[i + 1] == '&')
                    || (c == '|' && i + 1 < chars.len() && chars[i + 1] == '|')
                {
                    if !cur.trim().is_empty() {
                        segments.push(cur.trim().to_string());
                    }
                    cur.clear();
                    i += 2;
                    continue;
                }
                // Check for FD duplication `>&1`, `2>&1`, `1>&2` (NOT a command separator!)
                if c == '&' && cur.ends_with('>') {
                    cur.push(c);
                    i += 1;
                    continue;
                }
                if matches!(c, ';' | '|' | '&' | '\n') {
                    if !cur.trim().is_empty() {
                        segments.push(cur.trim().to_string());
                    }
                    cur.clear();
                    i += 1;
                    continue;
                }
            }
        }
        cur.push(c);
        i += 1;
    }

    if !cur.trim().is_empty() {
        segments.push(cur.trim().to_string());
    }
    Ok(segments)
}

fn tokenize_segment(seg: &str) -> Vec<String> {
    let chars: Vec<char> = seg.chars().collect();
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut paren_depth = 0usize;
    let mut brace_depth = 0usize;

    while i < chars.len() {
        let c = chars[i];
        if in_single {
            cur.push(c);
            if c == '\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if c == '\\' && i + 1 < chars.len() {
            cur.push(c);
            cur.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if !in_double && c == '\'' {
            in_single = true;
            cur.push(c);
            i += 1;
            continue;
        }
        if c == '"' {
            in_double = !in_double;
            cur.push(c);
            i += 1;
            continue;
        }
        if !in_double {
            if c == '(' {
                paren_depth += 1;
            } else if c == ')' && paren_depth > 0 {
                paren_depth -= 1;
            } else if c == '{' && cur.ends_with('$') {
                brace_depth += 1;
            } else if c == '}' && brace_depth > 0 {
                brace_depth -= 1;
            }
            if paren_depth == 0 && brace_depth == 0 && c.is_whitespace() {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
                i += 1;
                continue;
            }
        }
        cur.push(c);
        i += 1;
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn unquote_token(tok: &str) -> String {
    let t = tok.trim();
    if (t.starts_with('"') && t.ends_with('"') && t.len() >= 2)
        || (t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2)
    {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

fn is_env_assignment(tok: &str) -> bool {
    let Some((lhs, _)) = tok.split_once('=') else {
        return false;
    };
    !lhs.is_empty()
        && lhs
            .chars()
            .next()
            .map(|c| c.is_ascii_alphabetic() || c == '_')
            .unwrap_or(false)
        && lhs
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_safe_redirect_target(raw_target: &str) -> bool {
    let target = unquote_token(raw_target);
    if target.is_empty() {
        return false;
    }
    if target == "/dev/null" {
        return true;
    }
    if target.contains("..") {
        return false;
    }
    if target.starts_with("/tmp/") || target.starts_with("/private/tmp/") {
        return true;
    }
    if target.starts_with(".local/logs/") || target.starts_with("./.local/logs/") {
        return true;
    }
    if !target.starts_with('/') && !target.starts_with('~') && target.ends_with(".log") {
        return true;
    }
    false
}

fn validate_single_segment(
    seg: &str,
    cfg: &ApprovalConfig,
    matched_commands: &mut Vec<String>,
    review_reasons: &mut Vec<String>,
) {
    let mut tokens = tokenize_segment(seg);
    if tokens.is_empty() {
        return;
    }

    // Strip shell control-flow prefixes & suffixes
    while let Some(first) = tokens.first().map(String::as_str) {
        if matches!(
            first,
            "do" | "then" | "else" | "elif" | "if" | "while" | "until" | "!" | "{" | "(" | "time"
        ) {
            tokens.remove(0);
        } else {
            break;
        }
    }
    while let Some(last) = tokens.last().map(String::as_str) {
        if matches!(last, "done" | "fi" | "}" | ")") {
            tokens.pop();
        } else {
            break;
        }
    }
    if tokens.is_empty() {
        return;
    }

    // `for <var> in ...` loop header (no external command executed; any `$(...)` was already validated)
    if tokens[0] == "for" || tokens[0] == "in" || tokens[0] == "case" || tokens[0] == "esac" {
        return;
    }

    // Strip leading env/variable assignments (`FOO=bar`, `F=(...)`, `local x=1`, `export FOO=bar`)
    if matches!(tokens[0].as_str(), "local" | "export" | "typeset" | "declare") {
        // Pure variable declaration/assignment
        if tokens[1..].iter().all(|t| is_env_assignment(t) || t.starts_with('-') || t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')) {
            return;
        }
    }
    let mut idx = 0usize;
    while idx < tokens.len() && is_env_assignment(&tokens[idx]) {
        idx += 1;
    }
    if idx >= tokens.len() {
        // Assignment-only segment (e.g. `F=(...)`); any `$(...)` inside was already validated!
        return;
    }

    // Separate redirections from command arguments & validate every output redirection target
    let mut cmd_tokens: Vec<String> = Vec::new();
    let mut i = idx;
    while i < tokens.len() {
        let tok = &tokens[i];
        // Ignore pure FD duplication like `2>&1`, `1>&2`, `>&2`, `&>&1`
        if matches!(tok.as_str(), "2>&1" | "1>&2" | ">&2" | ">&1") {
            i += 1;
            continue;
        }
        // Standalone redirection operator: `>`, `>>`, `1>`, `2>`, `&>`, `2>>`, `&>>`
        if matches!(
            tok.as_str(),
            ">" | ">>" | "1>" | "1>>" | "2>" | "2>>" | "&>" | "&>>"
        ) {
            let Some(target) = tokens.get(i + 1) else {
                push_unique(review_reasons, "redirection missing target".to_string());
                return;
            };
            if !is_safe_redirect_target(target) {
                push_unique(
                    review_reasons,
                    format!("output redirection target requires review: {target}"),
                );
            }
            i += 2;
            continue;
        }
        // Inline redirection like `>/dev/null`, `2>/dev/null`, `>>.local/logs/a.log`
        if let Some(target) = strip_inline_redirect(tok) {
            if !target.starts_with('&') && !is_safe_redirect_target(target) {
                push_unique(
                    review_reasons,
                    format!("output redirection target requires review: {target}"),
                );
            }
            i += 1;
            continue;
        }
        // Input redirection `<` is read-only; keep scanning
        if tok == "<" {
            i += 2;
            continue;
        }
        cmd_tokens.push(tok.clone());
        i += 1;
    }

    if cmd_tokens.is_empty() {
        return;
    }

    let raw_head = cmd_tokens[0].as_str();
    // Reject dynamic / unresolvable command names (`$cmd`, `${cmd}`, `*`, `__SUBST__`)
    if raw_head.contains('$')
        || raw_head.contains('`')
        || raw_head.contains('*')
        || raw_head.contains("__SUBST__")
    {
        push_unique(
            review_reasons,
            format!("dynamic command invocation requires review: {raw_head}"),
        );
        return;
    }

    let head_unquoted = unquote_token(raw_head);
    let head = head_unquoted
        .rsplit('/')
        .next()
        .unwrap_or(&head_unquoted);
    let args: Vec<String> = cmd_tokens[1..].iter().map(|t| unquote_token(t)).collect();

    // Check user-configured extra_allow_commands
    if cfg
        .extra_allow_commands
        .iter()
        .any(|c| c.trim() == head || c.trim() == head_unquoted)
    {
        push_unique(matched_commands, head.to_string());
        return;
    }

    match head {
        // Pure read-only / inspection builtins & utilities
        "cd" | "pwd" | "ls" | "cat" | "head" | "tail" | "wc" | "echo" | "printf" | "rg"
        | "grep" | "awk" | "cut" | "sort" | "uniq" | "which" | "jq" | "true" | "false" | "test"
        | "[" | "[[" | "basename" | "dirname" | "stat" | "file" | "diff" | "tr" => {
            push_unique(matched_commands, head.to_string());
        }
        "sed" => {
            let has_inplace = args
                .iter()
                .any(|a| a == "-i" || a.starts_with("-i") || a == "--in-place" || a.starts_with("--in-place="));
            if has_inplace {
                push_unique(
                    review_reasons,
                    "sed in-place modification (`-i`) requires review".to_string(),
                );
            } else {
                push_unique(matched_commands, "sed".to_string());
            }
        }
        "git" => validate_git_subcommand(&args, matched_commands, review_reasons),
        "cargo" => validate_cargo_subcommand(&args, matched_commands, review_reasons),
        "mise" => validate_mise_subcommand(&args, matched_commands, review_reasons),
        "rustc" | "pytest" => {
            push_unique(matched_commands, head.to_string());
        }
        "node" => {
            if args.iter().any(|a| a == "--check" || a == "-c") {
                push_unique(matched_commands, "node --check".to_string());
            } else {
                push_unique(
                    review_reasons,
                    "node execution without `--check` requires review".to_string(),
                );
            }
        }
        "npm" | "pnpm" => validate_js_pkg_manager(head, &args, matched_commands, review_reasons),
        "go" => validate_go_subcommand(&args, matched_commands, review_reasons),
        other => {
            push_unique(
                review_reasons,
                format!("command `{other}` is not in safe read-only/build whitelist"),
            );
        }
    }
}

fn strip_inline_redirect(tok: &str) -> Option<&str> {
    for prefix in ["2>>", "1>>", "&>>", ">>", "2>", "1>", "&>", ">"] {
        if let Some(rest) = tok.strip_prefix(prefix)
            && !rest.is_empty()
        {
            return Some(rest);
        }
    }
    None
}

fn validate_git_subcommand(
    args: &[String],
    matched_commands: &mut Vec<String>,
    review_reasons: &mut Vec<String>,
) {
    // Skip global git flags like `-C <dir>`, `--no-pager`, `-c k=v`
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        if matches!(a, "-C" | "-c" | "--git-dir" | "--work-tree") {
            i += 2;
        } else if a.starts_with('-') {
            i += 1;
        } else {
            break;
        }
    }
    let Some(sub) = args.get(i).map(String::as_str) else {
        push_unique(review_reasons, "git command missing subcommand".to_string());
        return;
    };
    let rest = &args[i + 1..];
    match sub {
        "status" | "diff" | "log" | "show" | "rev-parse" | "grep" | "ls-files" => {
            push_unique(matched_commands, format!("git {sub}"));
        }
        "branch" => {
            let mutates = rest.iter().any(|a| {
                matches!(
                    a.as_str(),
                    "-d" | "-D" | "-m" | "-M" | "-c" | "-C" | "--delete" | "--move" | "--copy" | "-f" | "--force"
                )
            });
            if mutates {
                push_unique(
                    review_reasons,
                    "mutating `git branch` operation requires review".to_string(),
                );
            } else {
                push_unique(matched_commands, "git branch".to_string());
            }
        }
        other => {
            push_unique(
                review_reasons,
                format!("git subcommand `{other}` is not in read-only whitelist"),
            );
        }
    }
}

fn validate_cargo_subcommand(
    args: &[String],
    matched_commands: &mut Vec<String>,
    review_reasons: &mut Vec<String>,
) {
    let sub = args.iter().find(|a| !a.starts_with('+') && !a.starts_with('-'));
    match sub.map(String::as_str) {
        Some(s @ ("check" | "test" | "clippy" | "fmt" | "build" | "metadata" | "doc")) => {
            push_unique(matched_commands, format!("cargo {s}"));
        }
        Some(other) => {
            push_unique(
                review_reasons,
                format!("cargo subcommand `{other}` requires review"),
            );
        }
        None => {
            push_unique(review_reasons, "cargo missing subcommand".to_string());
        }
    }
}

fn validate_mise_subcommand(
    args: &[String],
    matched_commands: &mut Vec<String>,
    review_reasons: &mut Vec<String>,
) {
    if args.first().map(String::as_str) != Some("run") {
        push_unique(
            review_reasons,
            format!(
                "mise subcommand `{}` requires review",
                args.first().map(String::as_str).unwrap_or("")
            ),
        );
        return;
    }
    let task = args[1..].iter().find(|a| !a.starts_with('-'));
    let Some(task_name) = task else {
        push_unique(review_reasons, "mise run missing task name".to_string());
        return;
    };
    let lower = task_name.to_ascii_lowercase();
    let allowed_kw = ["lint", "test", "check", "fmt", "clippy", "build"];
    if allowed_kw.iter().any(|kw| lower.contains(kw)) {
        push_unique(matched_commands, "mise run".to_string());
    } else {
        push_unique(
            review_reasons,
            format!("mise task `{task_name}` is not in lint/test/check/fmt/clippy/build whitelist"),
        );
    }
}

fn validate_js_pkg_manager(
    mgr: &str,
    args: &[String],
    matched_commands: &mut Vec<String>,
    review_reasons: &mut Vec<String>,
) {
    let sub = args.iter().find(|a| !a.starts_with('-')).map(String::as_str);
    match sub {
        Some(s @ ("test" | "lint" | "check" | "build")) => {
            push_unique(matched_commands, format!("{mgr} {s}"));
        }
        Some("run") => {
            let script = args
                .iter()
                .skip_while(|a| a.as_str() != "run")
                .skip(1)
                .find(|a| !a.starts_with('-'));
            if let Some(sc) = script {
                let lower = sc.to_ascii_lowercase();
                if ["lint", "test", "check", "fmt", "clippy", "build"]
                    .iter()
                    .any(|kw| lower.contains(kw))
                {
                    push_unique(matched_commands, format!("{mgr} run"));
                    return;
                }
            }
            push_unique(
                review_reasons,
                format!("{mgr} run script requires review"),
            );
        }
        Some(other) => {
            push_unique(
                review_reasons,
                format!("{mgr} subcommand `{other}` requires review"),
            );
        }
        None => push_unique(review_reasons, format!("{mgr} missing subcommand")),
    }
}

fn validate_go_subcommand(
    args: &[String],
    matched_commands: &mut Vec<String>,
    review_reasons: &mut Vec<String>,
) {
    match args.first().map(String::as_str) {
        Some(s @ ("test" | "vet" | "build")) => {
            push_unique(matched_commands, format!("go {s}"));
        }
        Some(other) => {
            push_unique(
                review_reasons,
                format!("go subcommand `{other}` requires review"),
            );
        }
        None => push_unique(review_reasons, "go missing subcommand".to_string()),
    }
}

fn push_unique(vec: &mut Vec<String>, item: String) {
    if !item.is_empty() && !vec.contains(&item) {
        vec.push(item);
    }
}

// ---------------------------------------------------------------------------
// 3. Audit Persistence & Execution (approve / deny / approvals / log)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn record_approval_audit(
    store: &HubStore,
    block_id: &str,
    label: &str,
    engine: &str,
    prompt: &ApprovalPrompt,
    decision: &str,
    actor: &str,
    note: Option<&str>,
) -> Result<i64> {
    let now = Utc::now().to_rfc3339();
    store.conn().execute(
        "INSERT INTO approval_audit_logs (
            block_id, label, engine, command, reason, safety_level,
            decision, actor, note, fingerprint, created_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            block_id,
            label,
            engine,
            prompt.command,
            prompt.reason,
            prompt.safety.level_str(),
            decision,
            actor,
            note,
            prompt.fingerprint,
            now,
        ],
    )?;
    Ok(store.conn().last_insert_rowid())
}

pub fn approval_log(store: &HubStore, limit: usize) -> Result<Vec<ApprovalAuditEntry>> {
    let lim = limit.clamp(1, 500) as i64;
    let mut stmt = store.conn().prepare(
        "SELECT id, block_id, label, engine, command, reason, safety_level,
                decision, actor, note, fingerprint, created_at
         FROM approval_audit_logs
         ORDER BY id DESC
         LIMIT ?1",
    )?;
    let rows = stmt.query_map(params![lim], |r| {
        Ok(ApprovalAuditEntry {
            id: r.get(0)?,
            block_id: r.get(1)?,
            label: r.get(2)?,
            engine: r.get(3)?,
            command: r.get(4)?,
            reason: r.get(5)?,
            safety_level: r.get(6)?,
            decision: r.get(7)?,
            actor: r.get(8)?,
            note: r.get(9)?,
            fingerprint: r.get(10)?,
            created_at: r.get(11)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn mark_fingerprint_notified(store: &HubStore, block_id: &str, fingerprint: &str) -> bool {
    let already: bool = store
        .conn()
        .query_row(
            "SELECT 1 FROM approval_notified_fingerprints WHERE block_id = ?1 AND fingerprint = ?2",
            params![block_id, fingerprint],
            |_| Ok(true),
        )
        .optional()
        .ok()
        .flatten()
        .unwrap_or(false);
    if already {
        return false;
    }
    let now = Utc::now().to_rfc3339();
    let _ = store.conn().execute(
        "INSERT OR IGNORE INTO approval_notified_fingerprints (block_id, fingerprint, notified_at)
         VALUES (?1, ?2, ?3)",
        params![block_id, fingerprint, now],
    );
    true
}

fn capture_live_screen(rex: &RexClient, sid: &str, bid: &str) -> String {
    rex.terminal_format(sid, bid, true, true, true)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| rex.terminal_format(sid, bid, true, true, false).ok())
        .unwrap_or_default()
}

pub fn approve_conversation(
    rex: &RexClient,
    cfg: &Config,
    store: &HubStore,
    req: &ApproveRequest,
) -> Result<ApproveResult> {
    let actor = req
        .actor
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "human".to_string());

    // Policy guard for coordinator-initiated approval
    if actor == "coordinator" && !cfg.hub.approval.allow_coordinator_approve && !req.force {
        return Ok(ApproveResult {
            ok: false,
            decision: "policy_denied".to_string(),
            target: req.target.clone(),
            block_id: None,
            label: None,
            prompt: None,
            audit_id: None,
            message: "coordinator approval is disabled (set hub.approval.allow_coordinator_approve = true or pass --force)".to_string(),
        });
    }

    let Some(block) = resolve_target_block(rex, &req.target, req.session.as_deref())? else {
        return Ok(ApproveResult {
            ok: false,
            decision: "not_found".to_string(),
            target: req.target.clone(),
            block_id: None,
            label: None,
            prompt: None,
            audit_id: None,
            message: format!("conversation not found: `{}`", req.target),
        });
    };

    let sid = block.session_id.clone();
    let bid = block.block_id.clone();
    let label = if block.block_label.is_empty() {
        block.window_label.clone()
    } else {
        block.block_label.clone()
    };

    let osc = rex
        .terminal_program_status(&sid, &bid)
        .ok()
        .and_then(|mut r| {
            r.records.sort_by(|a, b| a.updated_at.cmp(&b.updated_at));
            r.records.pop().map(crate::hub::discovery::OscStatus::from)
        });
    let screen = capture_live_screen(rex, &sid, &bid);
    let (state, _) = classify_state(osc.as_ref(), &screen, Engine::Other);

    // Safety guard: NEVER press Enter on a pane that is not currently awaiting approval!
    if state != ConversationState::AwaitingApproval && !is_screen_confirming(&screen) {
        return Ok(ApproveResult {
            ok: false,
            decision: "not_awaiting_approval".to_string(),
            target: req.target.clone(),
            block_id: Some(bid),
            label: Some(label.clone()),
            prompt: None,
            audit_id: None,
            message: format!(
                "target `{label}` is currently `{state}`, not awaiting approval; refused to send Enter"
            ),
        });
    }

    let prompt = extract_approval_prompt(&screen, &cfg.hub.approval).unwrap_or_else(|| {
        let fallback_cmd = osc
            .as_ref()
            .and_then(|o| o.msg.clone())
            .unwrap_or_else(|| tail_non_empty_lines(&screen, 6));
        let safety = evaluate_command_safety(&fallback_cmd, &cfg.hub.approval);
        let fp = compute_fingerprint(&fallback_cmd, None);
        ApprovalPrompt {
            kind: "generic".to_string(),
            title: osc.as_ref().and_then(|o| o.title.clone()),
            command: fallback_cmd,
            reason: None,
            options: Vec::new(),
            fingerprint: fp,
            safety,
        }
    });

    let engine_name = discover_blocks(rex, Some(&sid), &cfg.hub.approval)
        .ok()
        .and_then(|list| list.into_iter().find(|c| c.block_id == bid))
        .map(|c| c.engine.as_str().to_string())
        .unwrap_or_else(|| "other".to_string());

    // Hard blacklist protection: HighRiskBlocked is ALWAYS rejected unless explicit `--force` (and never auto-approved!)
    if prompt.safety.is_high_risk() && (!req.force || actor == "auto_whitelist") {
        let audit_id = record_approval_audit(
            store,
            &bid,
            &label,
            &engine_name,
            &prompt,
            "blocked_high_risk",
            &actor,
            req.reason.as_deref(),
        )
        .ok();
        return Ok(ApproveResult {
            ok: false,
            decision: "blocked_high_risk".to_string(),
            target: req.target.clone(),
            block_id: Some(bid),
            label: Some(label.clone()),
            prompt: Some(prompt),
            audit_id,
            message: format!(
                "refused to approve `{label}`: command hit hard high-risk blacklist (use explicit --force only after human review)"
            ),
        });
    }

    // Auto-whitelist actor is strictly restricted to SafeWhitelist
    if actor == "auto_whitelist" && !prompt.safety.is_safe() {
        return Ok(ApproveResult {
            ok: false,
            decision: "policy_denied".to_string(),
            target: req.target.clone(),
            block_id: Some(bid),
            label: Some(label.clone()),
            prompt: Some(prompt),
            audit_id: None,
            message: format!("auto_whitelist refused non-whitelisted command on `{label}`"),
        });
    }

    // Send Enter to accept default option (`1. Yes` / `Allow once` / `[Y/n]`)
    rex.terminal_send_key(&sid, &bid, "enter")?;
    thread::sleep(Duration::from_millis(1500));

    let after_screen = capture_live_screen(rex, &sid, &bid);
    let still_confirming = is_screen_confirming(&after_screen)
        && extract_approval_prompt(&after_screen, &cfg.hub.approval)
            .map(|p| p.fingerprint == prompt.fingerprint)
            .unwrap_or(false);

    let decision = if still_confirming {
        "still_confirming"
    } else if actor == "auto_whitelist" {
        "auto_approved"
    } else {
        "approved"
    };

    let audit_id = record_approval_audit(
        store,
        &bid,
        &label,
        &engine_name,
        &prompt,
        decision,
        &actor,
        req.reason.as_deref(),
    )
    .ok();

    Ok(ApproveResult {
        ok: !still_confirming,
        decision: decision.to_string(),
        target: req.target.clone(),
        block_id: Some(bid),
        label: Some(label.clone()),
        prompt: Some(prompt),
        audit_id,
        message: if still_confirming {
            format!("sent Enter to `{label}`, but confirmation prompt is still visible")
        } else {
            format!("{decision} confirmation prompt on `{label}`")
        },
    })
}

pub fn deny_conversation(
    rex: &RexClient,
    cfg: &Config,
    store: &HubStore,
    req: &DenyRequest,
) -> Result<DenyResult> {
    let actor = req
        .actor
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "human".to_string());

    let Some(block) = resolve_target_block(rex, &req.target, req.session.as_deref())? else {
        return Ok(DenyResult {
            ok: false,
            decision: "not_found".to_string(),
            target: req.target.clone(),
            block_id: None,
            label: None,
            prompt: None,
            followup_delivery: None,
            audit_id: None,
            message: format!("conversation not found: `{}`", req.target),
        });
    };

    let sid = block.session_id.clone();
    let bid = block.block_id.clone();
    let label = if block.block_label.is_empty() {
        block.window_label.clone()
    } else {
        block.block_label.clone()
    };

    let screen = capture_live_screen(rex, &sid, &bid);
    let osc = rex
        .terminal_program_status(&sid, &bid)
        .ok()
        .and_then(|mut r| {
            r.records.sort_by(|a, b| a.updated_at.cmp(&b.updated_at));
            r.records.pop().map(crate::hub::discovery::OscStatus::from)
        });
    let (state, _) = classify_state(osc.as_ref(), &screen, Engine::Other);

    if state != ConversationState::AwaitingApproval && !is_screen_confirming(&screen) {
        return Ok(DenyResult {
            ok: false,
            decision: "not_awaiting_approval".to_string(),
            target: req.target.clone(),
            block_id: Some(bid),
            label: Some(label.clone()),
            prompt: None,
            followup_delivery: None,
            audit_id: None,
            message: format!("target `{label}` is currently `{state}`, not awaiting approval"),
        });
    }

    let prompt = extract_approval_prompt(&screen, &cfg.hub.approval).unwrap_or_else(|| {
        let fallback_cmd = tail_non_empty_lines(&screen, 6);
        let safety = evaluate_command_safety(&fallback_cmd, &cfg.hub.approval);
        let fp = compute_fingerprint(&fallback_cmd, None);
        ApprovalPrompt {
            kind: "generic".to_string(),
            title: None,
            command: fallback_cmd,
            reason: None,
            options: Vec::new(),
            fingerprint: fp,
            safety,
        }
    });

    let engine_name = discover_blocks(rex, Some(&sid), &cfg.hub.approval)
        .ok()
        .and_then(|list| list.into_iter().find(|c| c.block_id == bid))
        .map(|c| c.engine.as_str().to_string())
        .unwrap_or_else(|| "other".to_string());

    // Cancel confirmation prompt via Escape
    rex.terminal_send_key(&sid, &bid, "escape")?;
    thread::sleep(Duration::from_millis(1200));

    let after_screen = capture_live_screen(rex, &sid, &bid);
    let still_confirming = is_screen_confirming(&after_screen)
        && extract_approval_prompt(&after_screen, &cfg.hub.approval)
            .map(|p| p.fingerprint == prompt.fingerprint)
            .unwrap_or(false);

    let decision = if still_confirming {
        "still_confirming"
    } else {
        "denied"
    };

    let audit_id = record_approval_audit(
        store,
        &bid,
        &label,
        &engine_name,
        &prompt,
        decision,
        &actor,
        req.reason.as_deref(),
    )
    .ok();

    // Optionally send alternative guidance after prompt dismissal
    let followup_delivery = if !still_confirming
        && let Some(reason_text) = req.reason.as_deref().map(str::trim).filter(|s| !s.is_empty())
    {
        let followup = format!("已拒绝刚才的待确认命令，请改用更安全/简洁的方式继续：{reason_text}");
        send_message(
            rex,
            cfg,
            &SendRequest {
                target: bid.clone(),
                message: followup,
                session: Some(sid.clone()),
                host: rex.server().map(ToString::to_string),
                wait_approval_secs: 0,
                wait_typing_secs: 5,
                force: false,
                timeout_secs: Some(12),
            },
        )
        .ok()
    } else {
        None
    };

    Ok(DenyResult {
        ok: !still_confirming,
        decision: decision.to_string(),
        target: req.target.clone(),
        block_id: Some(bid),
        label: Some(label.clone()),
        prompt: Some(prompt),
        followup_delivery,
        audit_id,
        message: if still_confirming {
            format!("sent Escape to `{label}`, but confirmation prompt is still visible")
        } else {
            format!("denied confirmation prompt on `{label}`")
        },
    })
}

pub fn list_or_process_approvals(
    rex: &RexClient,
    cfg: &Config,
    store: &HubStore,
    req: &ApprovalsRequest,
) -> Result<ApprovalsResponse> {
    let blocks = discover_blocks(rex, req.session.as_deref(), &cfg.hub.approval)?;
    let should_auto = req.auto_approve || cfg.hub.approval.auto_approve_safe;

    let mut items = Vec::new();
    let mut auto_approved_count = 0usize;
    let mut blocked_high_risk_count = 0usize;
    let mut needs_review_count = 0usize;
    let mut woken_coordinators = Vec::new();

    for conv in blocks {
        if conv.state != ConversationState::AwaitingApproval {
            continue;
        }
        let prompt = match conv.approval_prompt {
            Some(p) => p,
            None => {
                let screen = capture_live_screen(rex, &conv.session_id, &conv.block_id);
                match extract_approval_prompt(&screen, &cfg.hub.approval) {
                    Some(p) => p,
                    None => continue,
                }
            }
        };

        let mut action_taken = None;
        let mut audit_id = None;

        match &prompt.safety {
            SafetyVerdict::SafeWhitelist { .. } if should_auto => {
                if let Ok(res) = approve_conversation(
                    rex,
                    cfg,
                    store,
                    &ApproveRequest {
                        target: conv.block_id.clone(),
                        session: Some(conv.session_id.clone()),
                        reason: Some("matched strict read-only/local-build whitelist".to_string()),
                        force: false,
                        actor: Some("auto_whitelist".to_string()),
                    },
                ) {
                    action_taken = Some(res.decision.clone());
                    audit_id = res.audit_id;
                    if res.ok {
                        auto_approved_count += 1;
                    }
                }
            }
            SafetyVerdict::HighRiskBlocked { .. } => {
                blocked_high_risk_count += 1;
                if let Some(target_coord) = find_coordinator_for_block(store, &conv.block_id, req.wake_coordinator.as_deref())
                    && mark_fingerprint_notified(store, &conv.block_id, &prompt.fingerprint)
                {
                    let wake_msg = format!(
                        "[rexkit approval:HIGH_RISK] `{}` 卡在高危待确认命令：{} — 请人工核查后决定 `rexkit hub deny {}` 或手动处理。",
                        conv.label,
                        truncate_chars(&prompt.command, 140),
                        conv.label
                    );
                    if wake_target(rex, cfg, store, &target_coord, &wake_msg) {
                        push_unique(&mut woken_coordinators, target_coord);
                    }
                }
            }
            SafetyVerdict::NeedsReview { .. } | SafetyVerdict::SafeWhitelist { .. } => {
                needs_review_count += 1;
                if let Some(target_coord) = find_coordinator_for_block(store, &conv.block_id, req.wake_coordinator.as_deref())
                    && mark_fingerprint_notified(store, &conv.block_id, &prompt.fingerprint)
                {
                    let wake_msg = format!(
                        "[rexkit approval:REVIEW] `{}` 停在确认框：{} — 运行 `rexkit hub approvals` 查看，审阅后执行 `rexkit hub approve {}` 或 `rexkit hub deny {}`。",
                        conv.label,
                        truncate_chars(&prompt.command, 140),
                        conv.label,
                        conv.label
                    );
                    if wake_target(rex, cfg, store, &target_coord, &wake_msg) {
                        push_unique(&mut woken_coordinators, target_coord);
                    }
                }
            }
        }

        items.push(PendingApprovalItem {
            session_id: conv.session_id,
            block_id: conv.block_id,
            label: conv.label,
            engine: conv.engine,
            cwd: conv.cwd,
            prompt,
            action_taken,
            audit_id,
        });
    }

    Ok(ApprovalsResponse {
        total_pending: items.len(),
        auto_approved_count,
        blocked_high_risk_count,
        needs_review_count,
        items,
        woken_coordinators,
    })
}

fn find_coordinator_for_block(
    store: &HubStore,
    block_id: &str,
    explicit: Option<&str>,
) -> Option<String> {
    if let Some(e) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(e.to_string());
    }
    // Check if this block belongs to an active orchestration dispatch whose run has a bound coordinator
    let run_id: Option<String> = store
        .conn()
        .query_row(
            "SELECT run_id FROM orch_dispatches WHERE block_id = ?1 AND status = 'running' ORDER BY created_at DESC LIMIT 1",
            params![block_id],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    run_id.map(|r| format!("run:{r}"))
}

fn wake_target(
    rex: &RexClient,
    cfg: &Config,
    store: &HubStore,
    target: &str,
    message: &str,
) -> bool {
    let (session, block_target) = resolve_wake_block(rex, store, target)
        .unwrap_or((None, target.to_string()));
    send_message(
        rex,
        cfg,
        &SendRequest {
            target: block_target,
            message: message.to_string(),
            session,
            host: rex.server().map(ToString::to_string),
            wait_approval_secs: 0,
            wait_typing_secs: 2,
            force: false,
            timeout_secs: Some(10),
        },
    )
    .map(|r| matches!(r.status, DeliveryStatus::Delivered | DeliveryStatus::Queued))
    .unwrap_or(false)
}
