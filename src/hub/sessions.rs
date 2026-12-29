use crate::hub::discovery::{
    ConversationState, ConversationSummary, Engine, detect_screen_error, is_screen_confirming,
    tail_non_empty_lines, truncate_chars,
};
use crate::hub::scope::Scope;
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const FAST_PARSE_HEAD_BYTES: usize = 128 * 1024;
const FAST_PARSE_TAIL_BYTES: usize = 2 * 1024 * 1024;
const FAST_PARSE_FULL_THRESHOLD: u64 = (FAST_PARSE_HEAD_BYTES + FAST_PARSE_TAIL_BYTES) as u64;
const SESSION_CACHE_MAX_ENTRIES: usize = 256;

pub(super) fn compare_timestamp(a: &str, b: &str) -> std::cmp::Ordering {
    DateTime::parse_from_rfc3339(a)
        .ok()
        .cmp(&DateTime::parse_from_rfc3339(b).ok())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SessionCacheKey {
    path: PathBuf,
    full_scan: bool,
}

#[derive(Debug, Clone)]
struct CachedParsedSession {
    len: u64,
    mtime_nanos: u128,
    parsed: ParsedSession,
}

fn session_parse_cache() -> &'static Mutex<HashMap<SessionCacheKey, CachedParsedSession>> {
    static CACHE: OnceLock<Mutex<HashMap<SessionCacheKey, CachedParsedSession>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn file_signature(path: &Path) -> Option<(u64, u128)> {
    let meta = fs::metadata(path).ok()?;
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some((meta.len(), mtime_nanos))
}

fn cache_get(
    path: &Path,
    full_scan: bool,
    default_label: &str,
    block_id: Option<&str>,
    exclude_prefixes: &[String],
) -> Option<ParsedSession> {
    if !exclude_prefixes.is_empty() {
        return None;
    }
    let (len, mtime_nanos) = file_signature(path)?;
    let key = SessionCacheKey {
        path: path.to_path_buf(),
        full_scan,
    };
    let guard = session_parse_cache().lock().ok()?;
    let entry = guard.get(&key)?;
    if entry.len == len && entry.mtime_nanos == mtime_nanos {
        let mut parsed = entry.parsed.clone();
        // Stamp caller-specific label/block_id if the cached entry came from another block view
        for m in &mut parsed.user_messages {
            if !default_label.is_empty() && m.label.is_empty() {
                m.label = default_label.to_string();
            }
            if let Some(bid) = block_id {
                m.block_id = Some(bid.to_string());
            }
        }
        return Some(parsed);
    }
    None
}

fn cache_put(path: &Path, full_scan: bool, exclude_prefixes: &[String], parsed: &ParsedSession) {
    if !exclude_prefixes.is_empty() {
        return;
    }
    let Some((len, mtime_nanos)) = file_signature(path) else {
        return;
    };
    if let Ok(mut guard) = session_parse_cache().lock() {
        if guard.len() >= SESSION_CACHE_MAX_ENTRIES {
            guard.clear();
        }
        guard.insert(
            SessionCacheKey {
                path: path.to_path_buf(),
                full_scan,
            },
            CachedParsedSession {
                len,
                mtime_nanos,
                parsed: parsed.clone(),
            },
        );
    }
}

struct WindowedLines {
    /// `(absolute_byte_offset, is_tail_segment, line_text)`
    lines: Vec<(u64, bool, String)>,
    identity: String,
    /// True when the middle of a large file (>2.125 MiB) was skipped between head and tail.
    has_gap: bool,
}

#[cfg(unix)]
fn file_identity(meta: &fs::Metadata) -> Result<String> {
    use std::os::unix::fs::MetadataExt;
    Ok(format!("{}:{}", meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_identity(meta: &fs::Metadata) -> Result<String> {
    Ok(meta
        .created()?
        .duration_since(UNIX_EPOCH)?
        .as_nanos()
        .to_string())
}

fn stable_message_id(
    engine: Engine,
    session: Option<&str>,
    file: &str,
    offset: u64,
    record: &Value,
) -> String {
    let sid = session.unwrap_or("unknown");
    let native = [
        record.get("uuid"),
        record.get("message_id"),
        record.get("id"),
        record.pointer("/payload/message_id"),
        record.pointer("/payload/id"),
        record.pointer("/message/id"),
    ]
    .into_iter()
    .flatten()
    .find_map(|id| match id {
        Value::String(s) if !s.is_empty() && s.len() <= 256 => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    });
    match native {
        Some(id) => format!("{engine}:{sid}:id:{id}"),
        None => format!("{engine}:{sid}:file:{file}:{offset}"),
    }
}

/// Read JSONL lines with Head (128 KiB) + Tail (2 MiB) sliding window for files larger than 2.125 MiB,
/// or full file scan when `full_scan == true` or file is <= 2.125 MiB.
fn read_jsonl_window_lines(path: &Path, full_scan: bool) -> Result<WindowedLines> {
    let mut file = File::open(path)?;
    let meta = file.metadata()?;
    let identity = file_identity(&meta)?;
    let file_len = meta.len();

    if full_scan || file_len <= FAST_PARSE_FULL_THRESHOLD {
        let mut reader = BufReader::new(file.take(file_len));
        let mut lines = Vec::new();
        let mut offset = 0;
        loop {
            let mut line = String::new();
            let bytes = reader.read_line(&mut line)?;
            if bytes == 0 {
                break;
            }
            lines.push((offset, false, line));
            offset += bytes as u64;
        }
        return Ok(WindowedLines {
            lines,
            identity,
            has_gap: false,
        });
    }

    // Large file (> 2.125 MiB): read first 128 KiB + last 2 MiB on clean UTF-8 newline boundaries
    let mut head_buf = vec![0u8; FAST_PARSE_HEAD_BYTES];
    let head_read = file.read(&mut head_buf)?;
    head_buf.truncate(head_read);

    let mut lines = Vec::new();
    if let Some(last_nl) = head_buf.iter().rposition(|&b| b == b'\n') {
        let mut offset = 0;
        for line in head_buf[..=last_nl].split_inclusive(|&b| b == b'\n') {
            lines.push((offset, false, String::from_utf8_lossy(line).into_owned()));
            offset += line.len() as u64;
        }
    }

    file.seek(SeekFrom::Start(file_len - FAST_PARSE_TAIL_BYTES as u64))?;
    let mut tail_buf = Vec::with_capacity(FAST_PARSE_TAIL_BYTES + 1024);
    file.take(FAST_PARSE_TAIL_BYTES as u64)
        .read_to_end(&mut tail_buf)?;

    let tail_slice = match tail_buf.iter().position(|&b| b == b'\n') {
        Some(first_nl) => &tail_buf[first_nl + 1..],
        None => &tail_buf[0..0],
    };
    let mut offset = file_len - tail_slice.len() as u64;
    for line in tail_slice.split_inclusive(|&b| b == b'\n') {
        lines.push((offset, true, String::from_utf8_lossy(line).into_owned()));
        offset += line.len() as u64;
    }

    Ok(WindowedLines {
        lines,
        identity,
        has_gap: true,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InspectDepth {
    Summary,
    RecentTurns,
    Errors,
    RawScreen,
}

impl Default for InspectDepth {
    fn default() -> Self {
        Self::Summary
    }
}

impl FromStr for InspectDepth {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "summary" => Ok(InspectDepth::Summary),
            "recent_turns" | "turns" | "recent" => Ok(InspectDepth::RecentTurns),
            "errors" | "error" => Ok(InspectDepth::Errors),
            "raw_screen" | "screen" | "raw" => Ok(InspectDepth::RawScreen),
            other => Err(anyhow::anyhow!("unknown inspect depth: {other}")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserIntervention {
    pub id: String,
    pub engine: Engine,
    pub session_id: Option<String>,
    pub block_id: Option<String>,
    pub label: String,
    pub session_file: String,
    pub timestamp: String,
    pub text: String,
    #[serde(default)]
    pub is_queued: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct SourceSnapshot {
    identity: String,
    length: u64,
    digest: String,
    session_id: Option<String>,
    pub(super) resume_offset: u64,
}

fn intervention_text(engine: Engine, record: &Value, kind: &str) -> Result<Option<(String, bool)>> {
    let payload = &record["payload"];
    let signal = match engine {
        Engine::Claude if kind == "user" && record["isMeta"] != true => {
            let content = record
                .pointer("/message/content")
                .context("缺少用户输入内容")?;
            let tool_reply = content
                .as_array()
                .is_some_and(|parts| parts.iter().any(|part| part["type"] == "tool_result"));
            if tool_reply {
                return Ok(None);
            }
            Some((
                extract_claude_user_text(content).context("无法解析用户输入内容")?,
                false,
            ))
        }
        Engine::Claude if kind == "queue-operation" && record["operation"] == "enqueue" => Some((
            extract_claude_user_text(&record["content"]).context("无法解析排队输入")?,
            true,
        )),
        Engine::Agy if kind == "USER_INPUT" || record["source"] == "USER_EXPLICIT" => {
            let raw = record
                .get("content")
                .or_else(|| record.get("text"))
                .or_else(|| record.get("user_input"))
                .and_then(Value::as_str)
                .context("无法解析用户输入内容")?;
            Some((strip_user_request_tags(raw), false))
        }
        Engine::Codex if kind == "event_msg" && payload["type"] == "user_message" => {
            let text = payload["message"]
                .as_str()
                .context("无法解析用户输入内容")?;
            Some((text.to_string(), false))
        }
        Engine::Codex
            if kind == "response_item"
                && payload["type"] == "message"
                && payload["role"] == "user" =>
        {
            let content = payload.get("content").context("缺少用户输入内容")?;
            ensure!(
                content.is_array() || content.is_string(),
                "无法解析用户输入内容"
            );
            let text = extract_codex_message_content(Some(content));
            (!is_codex_system_wrapper(text.trim())).then_some((text, false))
        }
        _ => None,
    };
    Ok(signal)
}

pub(super) fn scan_interventions(
    conv: &ConversationSummary,
    policy: &Scope,
    roots: &EngineLogRoots,
    previous: Option<&SourceSnapshot>,
    replay: bool,
) -> Result<(SourceSnapshot, Vec<UserIntervention>)> {
    let path = if policy.is_restricted() {
        policy.session_path(conv, roots)
    } else {
        conv.session_file.as_deref().map(PathBuf::from)
    }
    .context("没有可核实的会话文件")?;
    let expected = policy.check_file(&path, conv.engine, Some(&conv.block_id))?;
    let file = File::open(&path).map_err(|_| anyhow::anyhow!("无法读取会话文件"))?;
    let meta = file.metadata()?;
    let identity = file_identity(&meta)?;
    let length = meta.len();
    if let Some(prior) = previous {
        ensure!(identity == prior.identity, "会话文件轮换，连续性待核实");
        ensure!(length >= prior.length, "会话文件已截断，连续性待核实");
    }
    let mut session_id = match conv.engine {
        Engine::Claude => path.file_stem().and_then(|s| s.to_str()).map(String::from),
        Engine::Agy => path
            .ancestors()
            .nth(3)
            .and_then(Path::file_name)
            .and_then(|s| s.to_str())
            .map(String::from),
        Engine::Codex => None,
        _ => return Err(anyhow::anyhow!("当前引擎无法连续读取插话")),
    };
    let mut reader = BufReader::new(file.take(length));
    let mut hasher = Sha256::new();
    let mut offset = 0u64;
    if !replay
        && let Some(prior) = previous
        && prior.resume_offset > 0
    {
        ensure!(prior.resume_offset <= prior.length, "插话续读位置异常");
        session_id = prior.session_id.clone();
        while offset < prior.resume_offset {
            let chunk = reader.fill_buf()?;
            ensure!(!chunk.is_empty(), "复核已读部分时日志截断");
            let len = chunk.len().min((prior.resume_offset - offset) as usize);
            hasher.update(&chunk[..len]);
            reader.consume(len);
            offset += len as u64;
        }
        if offset == prior.length {
            ensure!(
                format!("{:x}", hasher.clone().finalize()) == prior.digest,
                "会话文件已读部分发生变化"
            );
        }
    }
    let mut seen = HashSet::new();
    let mut mirror = CodexMirror::default();
    let mut messages = Vec::new();
    let mut line = Vec::new();
    let mut resume_offset = offset;
    while offset < length {
        line.clear();
        let bytes = reader.read_until(b'\n', &mut line)?;
        ensure!(bytes > 0, "会话文件读取时被截断");
        let pos = offset;
        offset += bytes as u64;
        resume_offset = if line.last() == Some(&b'\n') {
            offset
        } else {
            pos
        };
        if let Some(prior) = previous
            && prior.length > pos
            && prior.length <= offset
        {
            let mut check = hasher.clone();
            check.update(&line[..(prior.length - pos) as usize]);
            ensure!(
                format!("{:x}", check.finalize()) == prior.digest,
                "会话文件已读部分发生变化"
            );
        }
        hasher.update(&line);
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let value: Value = serde_json::from_slice(&line)
            .map_err(|_| anyhow::anyhow!("会话记录损坏或尚未写完，字节位置 {pos}"))?;
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .context("无法识别会话记录类型")?;
        let native_session = match conv.engine {
            Engine::Claude => value.get("sessionId"),
            Engine::Codex if kind == "session_meta" => value.pointer("/payload/id"),
            _ => None,
        }
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
        if let Some(id) = native_session {
            ensure!(
                expected.as_deref().is_none_or(|e| e == id),
                "引擎会话身份变化"
            );
            session_id = Some(id.to_string());
        }
        let Some((text, is_queued)) = intervention_text(conv.engine, &value, kind)
            .with_context(|| format!("插话格式不完整，字节位置 {pos}"))?
        else {
            mirror.last = None;
            continue;
        };
        let cleaned = normalize_whitespace(&text);
        if is_noise_user_message(&cleaned, &[]) {
            continue;
        }
        let ts = value
            .get("created_at")
            .or_else(|| value.get("timestamp"))
            .and_then(Value::as_str)
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&Utc).to_rfc3339())
            .with_context(|| format!("插话时间不完整，字节位置 {pos}"))?;
        let id = stable_message_id(conv.engine, session_id.as_deref(), &identity, pos, &value);
        if conv.engine == Engine::Codex && mirror.duplicate(kind, Some(&ts), &cleaned, &id) {
            continue;
        }
        if conv.engine == Engine::Codex {
            resume_offset = pos;
        }
        if !seen.insert(id.clone()) {
            continue;
        }
        messages.push(UserIntervention {
            id,
            engine: conv.engine,
            session_id: session_id.clone(),
            block_id: Some(conv.block_id.clone()),
            label: conv.label.clone(),
            session_file: path.to_string_lossy().into_owned(),
            timestamp: ts,
            text: text.trim().to_string(),
            is_queued,
        });
    }
    ensure!(
        expected.is_none() || expected == session_id,
        "无法核实会话身份"
    );
    let after = fs::metadata(&path).context("读取后无法复核文件")?;
    ensure!(
        file_identity(&after)? == identity && after.len() >= length,
        "读取时日志轮换或截断"
    );
    let snapshot = SourceSnapshot {
        identity,
        length,
        digest: format!("{:x}", hasher.finalize()),
        session_id,
        resume_offset,
    };
    Ok((snapshot, messages))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationTurn {
    pub role: String,
    pub timestamp: Option<String>,
    pub text: String,
    pub model: Option<String>,
    #[serde(default)]
    pub is_error: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedSession {
    pub engine: Engine,
    pub session_id: Option<String>,
    pub session_file: PathBuf,
    pub cwd: Option<String>,
    pub agent_name: Option<String>,
    pub title: Option<String>,
    pub model: Option<String>,
    pub last_activity_at: Option<String>,
    pub current_goal: Option<String>,
    pub user_messages: Vec<UserIntervention>,
    pub turns: Vec<ConversationTurn>,
    pub errors: Vec<String>,
    /// Unrecovered errors since the latest user input / normal assistant response.
    #[serde(default)]
    pub active_errors: Vec<String>,
    pub detected_commits: Vec<String>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// True if an AGY transcript contains at least one top-level `USER_EXPLICIT` entry.
    #[serde(default)]
    pub has_user_explicit: bool,
    /// Earliest timestamp of a `USER_INPUT` / user message (used for AGY main-session disambiguation).
    pub earliest_user_timestamp: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InspectResponse {
    pub conversation: ConversationSummary,
    pub depth: InspectDepth,
    pub session_file: Option<String>,
    pub current_goal: Option<String>,
    pub recent_user_messages: Vec<UserIntervention>,
    pub recent_assistant_conclusions: Vec<ConversationTurn>,
    pub turns: Option<Vec<ConversationTurn>>,
    pub detected_commits: Vec<String>,
    pub errors: Vec<String>,
    pub blockers: Vec<String>,
    pub raw_screen: Option<String>,
    pub token_usage: Option<TokenUsage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

/// Configurable root paths for the three engine log stores (overridable in tests).
#[derive(Debug, Clone)]
pub struct EngineLogRoots {
    pub claude_projects_dir: PathBuf,
    pub agy_root_dir: PathBuf,
    pub codex_sessions_dir: PathBuf,
}

impl Default for EngineLogRoots {
    fn default() -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        Self {
            claude_projects_dir: home.join(".claude").join("projects"),
            agy_root_dir: home.join(".gemini").join("antigravity-cli"),
            codex_sessions_dir: home.join(".codex").join("sessions"),
        }
    }
}

/// Single batched `lsof -n -P -Fn -p <csv>` query to discover open files for all given PIDs.
pub fn collect_open_files_for_pids(pids: &[u32]) -> HashMap<u32, Vec<PathBuf>> {
    let mut map: HashMap<u32, Vec<PathBuf>> = HashMap::new();
    let unique: Vec<u32> = {
        let mut set = HashSet::new();
        pids.iter()
            .copied()
            .filter(|&p| p > 0 && set.insert(p))
            .collect()
    };
    if unique.is_empty() {
        return map;
    }

    // Discover direct children in a single fast `ps -eo pid=,ppid=` snapshot (avoids 2*N pgrep forks)
    let mut children_by_parent: HashMap<u32, Vec<u32>> = HashMap::new();
    let unique_set: HashSet<u32> = unique.iter().copied().collect();
    if let Ok(ps_out) = Command::new("ps")
        .args(["-eo", "pid=,ppid="])
        .stdin(Stdio::null())
        .output()
        && ps_out.status.success()
    {
        for line in String::from_utf8_lossy(&ps_out.stdout).lines() {
            let mut parts = line.split_whitespace();
            if let (Some(pid_s), Some(ppid_s)) = (parts.next(), parts.next())
                && let (Ok(pid), Ok(ppid)) = (pid_s.parse::<u32>(), ppid_s.parse::<u32>())
                && unique_set.contains(&ppid)
            {
                children_by_parent.entry(ppid).or_default().push(pid);
            }
        }
    }

    let mut expanded = unique.clone();
    let mut seen: HashSet<u32> = unique.iter().copied().collect();
    for kids in children_by_parent.values() {
        for &child_pid in kids {
            if seen.insert(child_pid) {
                expanded.push(child_pid);
            }
        }
    }

    let pid_csv = expanded
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");

    let Ok(out) = Command::new("lsof")
        .args(["-n", "-P", "-Fn", "-p", &pid_csv])
        .stdin(Stdio::null())
        .output()
    else {
        return map;
    };

    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut current_pid: Option<u32> = None;
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix('p') {
            current_pid = rest.trim().parse::<u32>().ok();
        } else if let Some(rest) = line.strip_prefix('n')
            && let Some(pid) = current_pid
            && rest.starts_with('/')
        {
            map.entry(pid).or_default().push(PathBuf::from(rest));
        }
    }

    // Propagate child PIDs' open files back to parent PIDs using the already-collected map
    for (&parent, kids) in &children_by_parent {
        let mut extra = Vec::new();
        for &child_pid in kids {
            if let Some(files) = map.get(&child_pid) {
                extra.extend(files.iter().cloned());
            }
        }
        if !extra.is_empty() {
            map.entry(parent).or_default().extend(extra);
        }
    }

    map
}

/// Resolve and parse the 1:1 session log file for a discovered conversation (fast Head+Tail window).
pub fn resolve_and_parse_session(
    conv: &ConversationSummary,
    roots: &EngineLogRoots,
    open_files_by_pid: &HashMap<u32, Vec<PathBuf>>,
    exclude_prefixes: &[String],
) -> Option<ParsedSession> {
    resolve_and_parse_session_with_mode(conv, roots, open_files_by_pid, exclude_prefixes, false)
}

/// Resolve and parse the 1:1 session log file; set `full_scan = true` for exhaustive history (e.g. `InspectDepth::Errors`).
pub fn resolve_and_parse_session_with_mode(
    conv: &ConversationSummary,
    roots: &EngineLogRoots,
    open_files_by_pid: &HashMap<u32, Vec<PathBuf>>,
    exclude_prefixes: &[String],
    full_scan: bool,
) -> Option<ParsedSession> {
    let policy = Scope::load().ok()?;
    if policy.is_restricted() {
        let path = policy.session_path(conv, roots)?;
        let parse = match conv.engine {
            Engine::Claude => parse_claude_jsonl_with_mode,
            Engine::Agy => parse_agy_transcript_with_mode,
            Engine::Codex => parse_codex_rollout_with_mode,
            _ => return None,
        };
        return parse(
            &path,
            &conv.label,
            Some(&conv.block_id),
            exclude_prefixes,
            full_scan,
        )
        .ok();
    }
    let open_files = gather_open_files_for_conv(conv, open_files_by_pid);
    match conv.engine {
        Engine::Claude => {
            let path = resolve_claude_session_file(
                conv.cwd.as_deref(),
                conv.resume_session_id.as_deref(),
                Some(&conv.label),
                &open_files,
                &roots.claude_projects_dir,
            )?;
            parse_claude_jsonl_with_mode(
                &path,
                &conv.label,
                Some(&conv.block_id),
                exclude_prefixes,
                full_scan,
            )
            .ok()
        }
        Engine::Agy => {
            let title_hint = conv
                .osc_status
                .as_ref()
                .and_then(|o| o.title.as_deref())
                .or(conv.terminal_title.as_deref());
            let path = resolve_agy_session_file(
                &open_files,
                &roots.agy_root_dir,
                title_hint,
                conv.cwd.as_deref(),
            )?;
            parse_agy_transcript_with_mode(
                &path,
                &conv.label,
                Some(&conv.block_id),
                exclude_prefixes,
                full_scan,
            )
            .ok()
        }
        Engine::Codex => {
            let path = resolve_codex_session_file(
                &open_files,
                conv.cwd.as_deref(),
                &roots.codex_sessions_dir,
            )?;
            parse_codex_rollout_with_mode(
                &path,
                &conv.label,
                Some(&conv.block_id),
                exclude_prefixes,
                full_scan,
            )
            .ok()
        }
        _ => None,
    }
}

fn gather_open_files_for_conv(
    conv: &ConversationSummary,
    open_files_by_pid: &HashMap<u32, Vec<PathBuf>>,
) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    let mut pids = Vec::new();
    if let Some(p) = conv.pid {
        pids.push(p);
    }
    for &p in &conv.candidate_pids {
        if !pids.contains(&p) {
            pids.push(p);
        }
    }
    for pid in pids {
        if let Some(list) = open_files_by_pid.get(&pid) {
            for f in list {
                if seen.insert(f.clone()) {
                    files.push(f.clone());
                }
            }
        }
    }
    files
}

// ---------------------------------------------------------------------------
// Claude Code 1:1 binding & parser
// ---------------------------------------------------------------------------

pub fn encode_claude_project_dir(cwd: &str) -> String {
    cwd.chars()
        .map(|c| match c {
            '/' | '.' | ' ' => '-',
            other => other,
        })
        .collect()
}

pub fn resolve_claude_session_file(
    cwd: Option<&str>,
    resume_id: Option<&str>,
    label: Option<&str>,
    open_files: &[PathBuf],
    claude_projects_dir: &Path,
) -> Option<PathBuf> {
    if Scope::load().ok()?.is_restricted() {
        return None;
    }
    // 1. Direct `--resume <uuid>` match in encoded cwd dir
    if let Some(uuid) = resume_id {
        if let Some(c) = cwd {
            for encoded in [encode_claude_project_dir(c), c.replace('/', "-")] {
                let direct = claude_projects_dir
                    .join(&encoded)
                    .join(format!("{uuid}.jsonl"));
                if direct.is_file() {
                    return Some(direct);
                }
            }
        }
        // Fallback: search all project dirs for `<uuid>.jsonl`
        if let Ok(entries) = fs::read_dir(claude_projects_dir) {
            for entry in entries.flatten() {
                let candidate = entry.path().join(format!("{uuid}.jsonl"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    // 2. Open `.jsonl` from lsof
    for f in open_files {
        let s = f.to_string_lossy();
        if s.contains(".claude/projects/") && s.ends_with(".jsonl") && f.is_file() {
            return Some(f.clone());
        }
    }

    // 3. Fallback: encoded cwd directory -> match agentName == label or most recent mtime
    if let Some(c) = cwd {
        for encoded in [encode_claude_project_dir(c), c.replace('/', "-")] {
            let dir = claude_projects_dir.join(&encoded);
            if !dir.is_dir() {
                continue;
            }
            let mut candidates: Vec<(SystemTime, PathBuf)> = fs::read_dir(&dir)
                .ok()?
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
                .filter_map(|p| {
                    let mtime = fs::metadata(&p).ok()?.modified().ok()?;
                    Some((mtime, p))
                })
                .collect();
            candidates.sort_by(|a, b| b.0.cmp(&a.0));

            if let Some(lbl) = label
                && !lbl.is_empty()
            {
                for (_, path) in candidates.iter().take(15) {
                    if claude_jsonl_has_agent_name(path, lbl) {
                        return Some(path.clone());
                    }
                }
            }
            if let Some((_, newest)) = candidates.into_iter().next() {
                return Some(newest);
            }
        }
    }

    None
}

fn claude_jsonl_has_agent_name(path: &Path, target: &str) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    let needle = format!("\"agentName\":\"{target}\"");
    let reader = BufReader::new(file);
    for line in reader.lines().take(200).flatten() {
        if line.contains(&needle) {
            return true;
        }
    }
    false
}

pub fn parse_claude_jsonl(
    path: &Path,
    default_label: &str,
    block_id: Option<&str>,
    exclude_prefixes: &[String],
) -> Result<ParsedSession> {
    parse_claude_jsonl_with_mode(path, default_label, block_id, exclude_prefixes, false)
}

pub fn parse_claude_jsonl_with_mode(
    path: &Path,
    default_label: &str,
    block_id: Option<&str>,
    exclude_prefixes: &[String],
    full_scan: bool,
) -> Result<ParsedSession> {
    let expected = Scope::load()?.check_file(path, Engine::Claude, block_id)?;
    if expected.is_none()
        && let Some(hit) = cache_get(path, full_scan, default_label, block_id, exclude_prefixes)
    {
        return Ok(hit);
    }

    let windowed = read_jsonl_window_lines(path, full_scan)?;

    let mut session_id: Option<String> = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(ToString::to_string);
    let mut cwd: Option<String> = None;
    let mut agent_name: Option<String> = None;
    let mut model: Option<String> = None;
    let mut last_activity_at: Option<String> = None;
    let mut user_messages: Vec<UserIntervention> = Vec::new();
    let mut turns: Vec<ConversationTurn> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut active_errors: Vec<String> = Vec::new();
    let mut commits: Vec<String> = Vec::new();
    let mut input_tokens: Option<u64> = None;
    let mut output_tokens: Option<u64> = None;
    let mut seen_user_keys: HashSet<String> = HashSet::new();
    let mut crossed_gap = false;

    for (line_idx, is_tail, line) in windowed.lines {
        if windowed.has_gap && is_tail && !crossed_gap {
            crossed_gap = true;
            active_errors.clear();
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        if let Some(sid) = v.get("sessionId").and_then(Value::as_str)
            && !sid.is_empty()
        {
            ensure!(
                expected.as_deref().is_none_or(|id| id == sid),
                "会话身份不匹配"
            );
            session_id = Some(sid.to_string());
        }
        if let Some(c) = v.get("cwd").and_then(Value::as_str)
            && !c.is_empty()
        {
            cwd = Some(c.to_string());
        }
        if let Some(an) = v.get("agentName").and_then(Value::as_str)
            && !an.is_empty()
        {
            agent_name = Some(an.to_string());
        }
        let ts = v
            .get("timestamp")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        if let Some(ref t) = ts {
            last_activity_at = Some(t.clone());
        }

        let rec_type = v.get("type").and_then(Value::as_str).unwrap_or("");
        match rec_type {
            "user" => {
                if v.get("isMeta").and_then(Value::as_bool).unwrap_or(false) {
                    continue;
                }
                if let Some(content) = v.pointer("/message/content") {
                    if let Some(text) = extract_claude_user_text(content) {
                        let cleaned = normalize_whitespace(&text);
                        if !cleaned.is_empty() && !is_noise_user_message(&cleaned, exclude_prefixes)
                        {
                            let ts_val = ts.clone().unwrap_or_default();
                            let id = stable_message_id(
                                Engine::Claude,
                                session_id.as_deref(),
                                &windowed.identity,
                                line_idx,
                                &v,
                            );
                            if seen_user_keys.insert(id.clone()) {
                                let label = agent_name
                                    .clone()
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or_else(|| default_label.to_string());
                                user_messages.push(UserIntervention {
                                    id,
                                    engine: Engine::Claude,
                                    session_id: session_id.clone(),
                                    block_id: block_id.map(ToString::to_string),
                                    label,
                                    session_file: path.to_string_lossy().into_owned(),
                                    timestamp: ts_val,
                                    text: truncate_chars(&cleaned, 500),
                                    is_queued: false,
                                });
                            }
                            active_errors.clear();
                            turns.push(ConversationTurn {
                                role: "user".to_string(),
                                timestamp: ts.clone(),
                                text: truncate_chars(&cleaned, 1200),
                                model: None,
                                is_error: false,
                            });
                        }
                    } else if let Some(err) = extract_claude_tool_error(content) {
                        push_unique_limited(&mut errors, err.clone(), 20);
                        push_unique_limited(&mut active_errors, err, 10);
                    }
                }
            }
            "queue-operation" => {
                if v.get("operation").and_then(Value::as_str) == Some("enqueue") {
                    let text = v
                        .get("content")
                        .and_then(|c| {
                            c.as_str()
                                .map(ToString::to_string)
                                .or_else(|| extract_claude_user_text(c))
                        })
                        .unwrap_or_default();
                    let cleaned = normalize_whitespace(&text);
                    if !cleaned.is_empty() && !is_noise_user_message(&cleaned, exclude_prefixes) {
                        let ts_val = ts.clone().unwrap_or_default();
                        let id = stable_message_id(
                            Engine::Claude,
                            session_id.as_deref(),
                            &windowed.identity,
                            line_idx,
                            &v,
                        );
                        if seen_user_keys.insert(id.clone()) {
                            let label = agent_name
                                .clone()
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| default_label.to_string());
                            user_messages.push(UserIntervention {
                                id,
                                engine: Engine::Claude,
                                session_id: session_id.clone(),
                                block_id: block_id.map(ToString::to_string),
                                label,
                                session_file: path.to_string_lossy().into_owned(),
                                timestamp: ts_val,
                                text: truncate_chars(&cleaned, 500),
                                is_queued: true,
                            });
                        }
                    }
                }
            }
            "assistant" => {
                if let Some(m) = v.pointer("/message/model").and_then(Value::as_str)
                    && !m.is_empty()
                {
                    model = Some(m.to_string());
                }
                if let Some(inp) = v
                    .pointer("/message/usage/input_tokens")
                    .and_then(Value::as_u64)
                {
                    input_tokens = Some(inp);
                }
                if let Some(outp) = v
                    .pointer("/message/usage/output_tokens")
                    .and_then(Value::as_u64)
                {
                    output_tokens = Some(outp);
                }
                let is_api_err = v
                    .get("isApiErrorMessage")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Some(content) = v.pointer("/message/content")
                    && let Some(text) = extract_claude_assistant_text(content)
                {
                    let trimmed_text = text.trim();
                    if !trimmed_text.is_empty() {
                        extract_commits_into(trimmed_text, &mut commits);
                        let has_err = is_api_err || looks_like_error_text(trimmed_text);
                        if has_err {
                            let snippet = truncate_chars(trimmed_text, 240);
                            push_unique_limited(&mut errors, snippet.clone(), 20);
                            push_unique_limited(&mut active_errors, snippet, 10);
                        } else {
                            active_errors.clear();
                        }
                        turns.push(ConversationTurn {
                            role: "assistant".to_string(),
                            timestamp: ts.clone(),
                            text: truncate_chars(trimmed_text, 1200),
                            model: model.clone(),
                            is_error: has_err,
                        });
                    }
                }
            }
            "system" => {
                if v.get("level").and_then(Value::as_str) == Some("error")
                    && let Some(content) = v.get("content").and_then(Value::as_str)
                {
                    let snippet = truncate_chars(content.trim(), 240);
                    push_unique_limited(&mut errors, snippet.clone(), 20);
                    push_unique_limited(&mut active_errors, snippet, 10);
                }
            }
            _ => {}
        }
    }

    let earliest_user_timestamp = user_messages
        .first()
        .map(|m| m.timestamp.clone())
        .filter(|s| !s.is_empty());
    let current_goal = user_messages.first().map(|m| truncate_chars(&m.text, 200));

    let parsed = ParsedSession {
        engine: Engine::Claude,
        session_id,
        session_file: path.to_path_buf(),
        cwd,
        agent_name,
        title: None,
        model,
        last_activity_at,
        current_goal,
        user_messages,
        turns,
        errors,
        active_errors,
        detected_commits: commits,
        input_tokens,
        output_tokens,
        has_user_explicit: !earliest_user_timestamp.is_none(),
        earliest_user_timestamp,
    };
    if expected.is_none() {
        cache_put(path, full_scan, exclude_prefixes, &parsed);
    }
    Ok(parsed)
}

fn extract_claude_user_text(content: &Value) -> Option<String> {
    match content {
        Value::String(s) => Some(s.clone()),
        Value::Array(arr) => {
            // Skip tool_result messages — they are tool responses, not user inputs
            if arr
                .iter()
                .any(|item| item.get("type").and_then(Value::as_str) == Some("tool_result"))
            {
                return None;
            }
            let mut parts = Vec::new();
            let mut has_image = false;
            for item in arr {
                match item.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = item.get("text").and_then(Value::as_str) {
                            parts.push(t.to_string());
                        }
                    }
                    Some("image") => has_image = true,
                    _ => {}
                }
            }
            let joined = parts.join(" ");
            if !joined.trim().is_empty() {
                Some(joined)
            } else if has_image {
                Some("[image]".to_string())
            } else {
                None
            }
        }
        _ => None,
    }
}

fn extract_claude_tool_error(content: &Value) -> Option<String> {
    let arr = content.as_array()?;
    for item in arr {
        if item.get("type").and_then(Value::as_str) == Some("tool_result")
            && item.get("is_error").and_then(Value::as_bool) == Some(true)
        {
            if let Some(text) = item.get("content").and_then(Value::as_str) {
                return Some(truncate_chars(text.trim(), 240));
            }
        }
    }
    None
}

fn extract_claude_assistant_text(content: &Value) -> Option<String> {
    match content {
        Value::String(s) => Some(s.clone()),
        Value::Array(arr) => {
            let parts: Vec<&str> = arr
                .iter()
                .filter(|item| item.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n"))
            }
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Antigravity (`agy`) 1:1 binding & transcript parser
// ---------------------------------------------------------------------------

pub fn extract_agy_conversation_uuids(open_files: &[PathBuf]) -> Vec<String> {
    let mut uuids = Vec::new();
    let mut seen = HashSet::new();
    for path in open_files {
        let s = path.to_string_lossy();
        if let Some(pos) = s.find("conversations/") {
            let rest = &s[pos + "conversations/".len()..];
            let file_name = rest.split('/').next().unwrap_or("");
            // Strip `.db`, `.db-wal`, `.db-shm`, `.sqlite`, etc.
            let stem = file_name
                .split(".db")
                .next()
                .unwrap_or("")
                .trim_end_matches(".sqlite");
            if is_uuid_like(stem) && seen.insert(stem.to_string()) {
                uuids.push(stem.to_string());
            }
        }
    }
    uuids
}

fn is_uuid_like(s: &str) -> bool {
    s.len() == 36
        && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
        && s.matches('-').count() == 4
}

pub fn resolve_agy_session_file(
    open_files: &[PathBuf],
    agy_root_dir: &Path,
    title_hint: Option<&str>,
    cwd_hint: Option<&str>,
) -> Option<PathBuf> {
    if Scope::load().ok()?.is_restricted() {
        return None;
    }
    let brain_dir = agy_root_dir.join("brain");
    let uuids = extract_agy_conversation_uuids(open_files);

    let mut candidates: Vec<PathBuf> = uuids
        .into_iter()
        .map(|u| {
            brain_dir
                .join(u)
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl")
        })
        .filter(|p| p.is_file())
        .collect();

    // If an active AGY process currently only holds a swarm worker/subagent DB open (while the
    // main coordinator DB is closed/idle), follow `sender=<parent-uuid>` in the worker's
    // initial SYSTEM_MESSAGE back to the parent conversation transcript!
    if !candidates.is_empty() {
        let mut extra_parents = Vec::new();
        for c in &candidates {
            if let Some(parent_uuid) = extract_agy_parent_uuid(c) {
                let parent_path = brain_dir
                    .join(parent_uuid)
                    .join(".system_generated")
                    .join("logs")
                    .join("transcript.jsonl");
                if parent_path.is_file()
                    && !candidates.contains(&parent_path)
                    && !extra_parents.contains(&parent_path)
                {
                    extra_parents.push(parent_path);
                }
            }
        }
        candidates.extend(extra_parents);
    }

    let from_lsof = !candidates.is_empty();

    if !from_lsof {
        // Fallback: scan recently modified transcripts under brain/, requiring a real title or cwd match
        // so an idle AGY tab never falsely binds to a different conversation's transcript!
        if let Ok(entries) = fs::read_dir(&brain_dir) {
            let mut recent: Vec<(SystemTime, PathBuf)> = entries
                .flatten()
                .map(|e| {
                    e.path()
                        .join(".system_generated")
                        .join("logs")
                        .join("transcript.jsonl")
                })
                .filter(|p| p.is_file())
                .filter_map(|p| {
                    let mtime = fs::metadata(&p).ok()?.modified().ok()?;
                    Some((mtime, p))
                })
                .collect();
            recent.sort_by(|a, b| b.0.cmp(&a.0));
            candidates = recent.into_iter().take(25).map(|(_, p)| p).collect();
        }
    }

    if candidates.is_empty() {
        return None;
    }
    if from_lsof && candidates.len() == 1 {
        return candidates.into_iter().next();
    }

    // Disambiguate when multiple `.db` files are open (e.g. main session + subagents/swarm workers):
    // Priority:
    // 1. Contains top-level `source == "USER_EXPLICIT"`
    // 2. Title or cwd matches `title_hint` / `cwd_hint`
    // 3. Earliest `USER_INPUT` timestamp (root/main conversation rather than newly spawned subagent)
    let mut scored: Vec<(i32, bool, String, PathBuf)> = Vec::new();
    for path in candidates {
        // In fallback mode (no lsof hits), pre-filter cheaply on cwd/title in first 20 lines
        // BEFORE parsing up to 2MB of transcript JSONL!
        let cwd_hit = cwd_hint
            .filter(|cw| !cw.is_empty())
            .map(|cw| agy_transcript_mentions_cwd(&path, cw))
            .unwrap_or(false);
        let title_quick_hit = title_hint
            .filter(|th| !th.trim().is_empty())
            .map(|th| agy_transcript_mentions_text(&path, th.trim()))
            .unwrap_or(false);
        if !from_lsof && !cwd_hit && !title_quick_hit {
            continue;
        }

        if let Ok(parsed) = parse_agy_transcript(&path, "", None, &[]) {
            let mut score = 0i32;
            let mut matched_hint = cwd_hit || title_quick_hit;
            if parsed.has_user_explicit {
                score += 100;
            }
            if let Some(th) = title_hint
                && !th.trim().is_empty()
            {
                let th_l = th.to_ascii_lowercase();
                let matches_title = title_quick_hit
                    || parsed
                        .title
                        .as_deref()
                        .map(|t| {
                            let tl = t.to_ascii_lowercase();
                            tl.contains(&th_l) || th_l.contains(&tl)
                        })
                        .unwrap_or(false)
                    || parsed
                        .user_messages
                        .iter()
                        .any(|m| m.text.to_ascii_lowercase().contains(&th_l));
                if matches_title {
                    score += 50;
                    matched_hint = true;
                }
            }
            if let Some(cw) = cwd_hint
                && !cw.is_empty()
                && (cwd_hit || parsed.cwd.as_deref() == Some(cw))
            {
                score += 40;
                matched_hint = true;
            }
            if !from_lsof && !matched_hint {
                continue;
            }
            let ts_key = parsed
                .earliest_user_timestamp
                .unwrap_or_else(|| "9999-99-99T99:99:99Z".to_string());
            scored.push((score, matched_hint, ts_key, path));
        }
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.2.cmp(&b.2)));
    scored.into_iter().next().map(|(_, _, _, p)| p)
}

fn agy_transcript_mentions_cwd(path: &Path, cwd: &str) -> bool {
    agy_transcript_mentions_text(path, cwd)
}

fn agy_transcript_mentions_text(path: &Path, needle: &str) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    let needle_l = needle.to_ascii_lowercase();
    let reader = BufReader::new(file);
    for line in reader.lines().take(20).flatten() {
        if line.to_ascii_lowercase().contains(&needle_l) {
            return true;
        }
    }
    false
}

fn extract_agy_parent_uuid(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);
    for line in reader.lines().take(5).flatten() {
        if let Some(pos) = line.find("sender=") {
            let rest = &line[pos + "sender=".len()..];
            let token: String = rest
                .chars()
                .take_while(|c| c.is_ascii_hexdigit() || *c == '-')
                .collect();
            if is_uuid_like(&token) {
                return Some(token);
            }
        }
    }
    None
}

pub fn strip_user_request_tags(raw: &str) -> String {
    if let Some(start) = raw.find("<USER_REQUEST>") {
        let after = &raw[start + "<USER_REQUEST>".len()..];
        if let Some(end) = after.find("</USER_REQUEST>") {
            return after[..end].trim().to_string();
        }
        return after.trim().to_string();
    }
    raw.replace("<USER_REQUEST>", "")
        .replace("</USER_REQUEST>", "")
        .trim()
        .to_string()
}

pub fn parse_agy_transcript(
    path: &Path,
    default_label: &str,
    block_id: Option<&str>,
    exclude_prefixes: &[String],
) -> Result<ParsedSession> {
    parse_agy_transcript_with_mode(path, default_label, block_id, exclude_prefixes, false)
}

pub fn parse_agy_transcript_with_mode(
    path: &Path,
    default_label: &str,
    block_id: Option<&str>,
    exclude_prefixes: &[String],
    full_scan: bool,
) -> Result<ParsedSession> {
    let expected = Scope::load()?.check_file(path, Engine::Agy, block_id)?;
    if expected.is_none()
        && let Some(hit) = cache_get(path, full_scan, default_label, block_id, exclude_prefixes)
    {
        return Ok(hit);
    }

    let windowed = read_jsonl_window_lines(path, full_scan)?;

    // Extract conversation UUID from `.../brain/<uuid>/.system_generated/logs/transcript.jsonl`
    let session_id = path
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .map(ToString::to_string);

    let mut model: Option<String> = None;
    let mut last_activity_at: Option<String> = None;
    let mut user_messages: Vec<UserIntervention> = Vec::new();
    let mut turns: Vec<ConversationTurn> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut active_errors: Vec<String> = Vec::new();
    let mut commits: Vec<String> = Vec::new();
    let mut input_tokens: Option<u64> = None;
    let mut output_tokens: Option<u64> = None;
    let mut has_user_explicit = false;
    let mut earliest_user_timestamp: Option<String> = None;
    let mut title: Option<String> = None;
    let mut crossed_gap = false;

    for (line_idx, is_tail, line) in windowed.lines {
        if windowed.has_gap && is_tail && !crossed_gap {
            crossed_gap = true;
            active_errors.clear();
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        let ts = v
            .get("created_at")
            .or_else(|| v.get("timestamp"))
            .and_then(Value::as_str)
            .map(ToString::to_string);
        if let Some(ref t) = ts {
            last_activity_at = Some(t.clone());
        }

        let source = v.get("source").and_then(Value::as_str).unwrap_or("");
        let step_type = v.get("type").and_then(Value::as_str).unwrap_or("");
        let status = v.get("status").and_then(Value::as_str).unwrap_or("");

        if source == "USER_EXPLICIT" {
            has_user_explicit = true;
        }

        if step_type == "USER_INPUT" || source == "USER_EXPLICIT" {
            let raw_content = v
                .get("content")
                .or_else(|| v.get("text"))
                .or_else(|| v.get("user_input"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let unwrapped = strip_user_request_tags(raw_content);
            let cleaned = normalize_whitespace(&unwrapped);
            if !cleaned.is_empty() {
                if let Some(ref t) = ts {
                    if earliest_user_timestamp
                        .as_deref()
                        .map(|cur| compare_timestamp(t, cur).is_lt())
                        .unwrap_or(true)
                    {
                        earliest_user_timestamp = Some(t.clone());
                    }
                }
                if title.is_none() {
                    title = Some(truncate_chars(&cleaned, 80));
                }
                if !is_noise_user_message(&cleaned, exclude_prefixes) {
                    let id = stable_message_id(
                        Engine::Agy,
                        session_id.as_deref(),
                        &windowed.identity,
                        line_idx,
                        &v,
                    );
                    user_messages.push(UserIntervention {
                        id,
                        engine: Engine::Agy,
                        session_id: session_id.clone(),
                        block_id: block_id.map(ToString::to_string),
                        label: default_label.to_string(),
                        session_file: path.to_string_lossy().into_owned(),
                        timestamp: ts.clone().unwrap_or_default(),
                        text: truncate_chars(&cleaned, 500),
                        is_queued: false,
                    });
                    active_errors.clear();
                    turns.push(ConversationTurn {
                        role: "user".to_string(),
                        timestamp: ts.clone(),
                        text: truncate_chars(&cleaned, 1200),
                        model: None,
                        is_error: false,
                    });
                }
            }
            continue;
        }

        if step_type == "PLANNER_RESPONSE" || source == "MODEL" {
            if let Some(m) = v.get("model").and_then(Value::as_str)
                && !m.is_empty()
            {
                model = Some(m.to_string());
            }
            if let Some(inp) = v.get("input_tokens").and_then(Value::as_u64) {
                input_tokens = Some(inp);
            }
            if let Some(outp) = v.get("output_tokens").and_then(Value::as_u64) {
                output_tokens = Some(outp);
            }

            if step_type == "PLANNER_RESPONSE" {
                let text = v
                    .get("response")
                    .or_else(|| v.get("content"))
                    .or_else(|| v.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if !text.is_empty() {
                    extract_commits_into(text, &mut commits);
                    let is_err = status.eq_ignore_ascii_case("ERROR")
                        || status.eq_ignore_ascii_case("FAILED")
                        || looks_like_error_text(text);
                    if is_err {
                        let snippet = truncate_chars(text, 240);
                        push_unique_limited(&mut errors, snippet.clone(), 20);
                        push_unique_limited(&mut active_errors, snippet, 10);
                    } else {
                        active_errors.clear();
                    }
                    turns.push(ConversationTurn {
                        role: "assistant".to_string(),
                        timestamp: ts.clone(),
                        text: truncate_chars(text, 1200),
                        model: model.clone(),
                        is_error: is_err,
                    });
                }
            }
        }

        if status.eq_ignore_ascii_case("ERROR") || status.eq_ignore_ascii_case("FAILED") {
            let err_msg = v
                .get("error")
                .or_else(|| v.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("step error");
            if !err_msg.trim().is_empty() {
                let snippet = truncate_chars(err_msg.trim(), 240);
                push_unique_limited(&mut errors, snippet.clone(), 20);
                push_unique_limited(&mut active_errors, snippet, 10);
            }
        }
    }

    let current_goal = user_messages.first().map(|m| truncate_chars(&m.text, 200));

    let parsed = ParsedSession {
        engine: Engine::Agy,
        session_id,
        session_file: path.to_path_buf(),
        cwd: None,
        agent_name: None,
        title,
        model,
        last_activity_at,
        current_goal,
        user_messages,
        turns,
        errors,
        active_errors,
        detected_commits: commits,
        input_tokens,
        output_tokens,
        has_user_explicit,
        earliest_user_timestamp,
    };
    if expected.is_none() {
        cache_put(path, full_scan, exclude_prefixes, &parsed);
    }
    Ok(parsed)
}

// ---------------------------------------------------------------------------
// Codex 1:1 binding & rollout parser
// ---------------------------------------------------------------------------

pub fn resolve_codex_session_file(
    open_files: &[PathBuf],
    cwd: Option<&str>,
    codex_sessions_dir: &Path,
) -> Option<PathBuf> {
    if Scope::load().ok()?.is_restricted() {
        return None;
    }
    // 1. Open rollout-*.jsonl directly from lsof.
    // A Codex process with spawned subagents keeps multiple rollout files open simultaneously;
    // prefer top-level CLI sessions (`session_meta.payload.source == "cli"`, not `{"subagent": ...}`),
    // tie-breaking by earliest filename/timestamp.
    let mut open_rollouts: Vec<PathBuf> = Vec::new();
    let mut seen = HashSet::new();
    for f in open_files {
        let s = f.to_string_lossy();
        if s.contains(".codex/sessions/")
            && s.ends_with(".jsonl")
            && f.is_file()
            && seen.insert(f.clone())
        {
            open_rollouts.push(f.clone());
        }
    }
    if !open_rollouts.is_empty() {
        return pick_main_codex_rollout(open_rollouts, cwd);
    }

    // 2. Fallback: walk codex_sessions_dir sorted by mtime descending and match cwd (preferring non-subagent)
    let mut rollouts: Vec<(SystemTime, PathBuf)> = Vec::new();
    collect_jsonl_recursive(codex_sessions_dir, 4, &mut rollouts);
    rollouts.sort_by(|a, b| b.0.cmp(&a.0));

    if let Some(target_cwd) = cwd {
        let canonical_target = fs::canonicalize(target_cwd)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| target_cwd.to_string());
        let mut fallback_subagent: Option<PathBuf> = None;
        for (_, path) in rollouts.iter().take(40) {
            let (file_cwd, is_subagent) = peek_codex_meta(path);
            if let Some(fc) = file_cwd {
                let canonical_file = fs::canonicalize(&fc)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or(fc);
                if canonical_file == canonical_target {
                    if !is_subagent {
                        return Some(path.clone());
                    } else if fallback_subagent.is_none() {
                        fallback_subagent = Some(path.clone());
                    }
                }
            }
        }
        return fallback_subagent;
    }

    None
}

fn pick_main_codex_rollout(paths: Vec<PathBuf>, cwd: Option<&str>) -> Option<PathBuf> {
    let canonical_target = cwd.map(|c| {
        fs::canonicalize(c)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| c.to_string())
    });

    let mut scored: Vec<(i32, String, PathBuf)> = paths
        .into_iter()
        .map(|p| {
            let (file_cwd, is_subagent) = peek_codex_meta(&p);
            let mut score = if is_subagent { 0 } else { 100 };
            if let (Some(tc), Some(fc)) = (&canonical_target, file_cwd) {
                let cf = fs::canonicalize(&fc)
                    .map(|x| x.to_string_lossy().into_owned())
                    .unwrap_or(fc);
                if cf == *tc {
                    score += 50;
                }
            }
            let name_key = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            (score, name_key, p)
        })
        .collect();
    // Higher score first; on ties, earlier rollout filename timestamp wins (root session)
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().next().map(|(_, _, p)| p)
}

fn collect_jsonl_recursive(dir: &Path, max_depth: usize, out: &mut Vec<(SystemTime, PathBuf)>) {
    if max_depth == 0 || !dir.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_jsonl_recursive(&path, max_depth - 1, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl")
            && let Ok(meta) = fs::metadata(&path)
            && let Ok(mtime) = meta.modified()
        {
            out.push((mtime, path));
        }
    }
}

fn peek_codex_meta(path: &Path) -> (Option<String>, bool) {
    let Ok(file) = File::open(path) else {
        return (None, false);
    };
    let reader = BufReader::new(file);
    let mut cwd = None;
    let mut is_subagent = false;
    for line in reader.lines().take(25).flatten() {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if v.get("type").and_then(Value::as_str) == Some("session_meta") {
            if let Some(src) = v.pointer("/payload/source")
                && src.is_object()
                && src.get("subagent").is_some()
            {
                is_subagent = true;
            }
        }
        if cwd.is_none()
            && let Some(c) = v.pointer("/payload/cwd").and_then(Value::as_str)
            && !c.is_empty()
        {
            cwd = Some(c.to_string());
        }
        if cwd.is_some() && v.get("type").and_then(Value::as_str) == Some("session_meta") {
            break;
        }
    }
    (cwd, is_subagent)
}

pub fn parse_codex_rollout(
    path: &Path,
    default_label: &str,
    block_id: Option<&str>,
    exclude_prefixes: &[String],
) -> Result<ParsedSession> {
    parse_codex_rollout_with_mode(path, default_label, block_id, exclude_prefixes, false)
}

pub fn parse_codex_rollout_with_mode(
    path: &Path,
    default_label: &str,
    block_id: Option<&str>,
    exclude_prefixes: &[String],
    full_scan: bool,
) -> Result<ParsedSession> {
    let expected = Scope::load()?.check_file(path, Engine::Codex, block_id)?;
    if expected.is_none()
        && let Some(hit) = cache_get(path, full_scan, default_label, block_id, exclude_prefixes)
    {
        return Ok(hit);
    }

    let windowed = read_jsonl_window_lines(path, full_scan)?;

    let mut session_id: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut model: Option<String> = None;
    let mut last_activity_at: Option<String> = None;
    let mut user_messages: Vec<UserIntervention> = Vec::new();
    let mut turns: Vec<ConversationTurn> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut active_errors: Vec<String> = Vec::new();
    let mut commits: Vec<String> = Vec::new();
    let mut input_tokens: Option<u64> = None;
    let mut output_tokens: Option<u64> = None;
    let mut seen_user_ids: HashSet<String> = HashSet::new();
    let mut mirror = CodexMirror::default();
    let mut last_assistant_text: Option<String> = None;
    let mut crossed_gap = false;

    for (line_idx, is_tail, line) in windowed.lines {
        if windowed.has_gap && is_tail && !crossed_gap {
            crossed_gap = true;
            active_errors.clear();
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        let ts = v
            .get("timestamp")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        if let Some(ref t) = ts {
            last_activity_at = Some(t.clone());
        }

        let rec_type = v.get("type").and_then(Value::as_str).unwrap_or("");
        let payload = v.get("payload").unwrap_or(&Value::Null);

        match rec_type {
            "session_meta" => {
                if let Some(id) = payload.get("id").and_then(Value::as_str) {
                    ensure!(
                        expected.as_deref().is_none_or(|e| e == id),
                        "会话身份不匹配"
                    );
                    session_id = Some(id.to_string());
                }
                if let Some(c) = payload.get("cwd").and_then(Value::as_str) {
                    cwd = Some(c.to_string());
                }
                if let Some(m) = payload.get("model").and_then(Value::as_str) {
                    model = Some(m.to_string());
                }
            }
            "turn_context" => {
                if let Some(c) = payload.get("cwd").and_then(Value::as_str) {
                    cwd = Some(c.to_string());
                }
                if let Some(m) = payload.get("model").and_then(Value::as_str) {
                    model = Some(m.to_string());
                }
            }
            "event_msg" => {
                let ev_type = payload.get("type").and_then(Value::as_str).unwrap_or("");
                match ev_type {
                    "user_message" => {
                        if let Some(msg) = payload.get("message").and_then(Value::as_str) {
                            let cleaned = normalize_whitespace(msg);
                            if !cleaned.is_empty()
                                && !is_noise_user_message(&cleaned, exclude_prefixes)
                            {
                                let id = stable_message_id(
                                    Engine::Codex,
                                    session_id.as_deref(),
                                    &windowed.identity,
                                    line_idx,
                                    &v,
                                );
                                if !mirror.duplicate(rec_type, ts.as_deref(), &cleaned, &id)
                                    && seen_user_ids.insert(id.clone())
                                {
                                    user_messages.push(UserIntervention {
                                        id,
                                        engine: Engine::Codex,
                                        session_id: session_id.clone(),
                                        block_id: block_id.map(ToString::to_string),
                                        label: default_label.to_string(),
                                        session_file: path.to_string_lossy().into_owned(),
                                        timestamp: ts.clone().unwrap_or_default(),
                                        text: truncate_chars(&cleaned, 500),
                                        is_queued: false,
                                    });
                                    active_errors.clear();
                                    turns.push(ConversationTurn {
                                        role: "user".to_string(),
                                        timestamp: ts.clone(),
                                        text: truncate_chars(&cleaned, 1200),
                                        model: None,
                                        is_error: false,
                                    });
                                }
                            }
                        }
                    }
                    "agent_message" => {
                        if let Some(msg) = payload.get("message").and_then(Value::as_str) {
                            let trimmed_msg = msg.trim();
                            if !trimmed_msg.is_empty()
                                && last_assistant_text.as_deref() != Some(trimmed_msg)
                            {
                                last_assistant_text = Some(trimmed_msg.to_string());
                                extract_commits_into(trimmed_msg, &mut commits);
                                let is_err = looks_like_error_text(trimmed_msg);
                                if is_err {
                                    let snippet = truncate_chars(trimmed_msg, 240);
                                    push_unique_limited(&mut errors, snippet.clone(), 20);
                                    push_unique_limited(&mut active_errors, snippet, 10);
                                } else {
                                    active_errors.clear();
                                }
                                turns.push(ConversationTurn {
                                    role: "assistant".to_string(),
                                    timestamp: ts.clone(),
                                    text: truncate_chars(trimmed_msg, 1200),
                                    model: model.clone(),
                                    is_error: is_err,
                                });
                            }
                        }
                    }
                    "error" | "turn_aborted" => {
                        let msg = payload
                            .get("message")
                            .or_else(|| payload.get("reason"))
                            .and_then(Value::as_str)
                            .unwrap_or(ev_type);
                        let snippet = truncate_chars(msg.trim(), 240);
                        push_unique_limited(&mut errors, snippet.clone(), 20);
                        push_unique_limited(&mut active_errors, snippet, 10);
                    }
                    "token_count" => {
                        if let Some(inp) = payload
                            .pointer("/info/total_token_usage/input_tokens")
                            .and_then(Value::as_u64)
                        {
                            input_tokens = Some(inp);
                        }
                        if let Some(outp) = payload
                            .pointer("/info/total_token_usage/output_tokens")
                            .and_then(Value::as_u64)
                        {
                            output_tokens = Some(outp);
                        }
                    }
                    _ => {}
                }
            }
            "response_item" => {
                let item_type = payload.get("type").and_then(Value::as_str).unwrap_or("");
                match item_type {
                    "message" => {
                        let role = payload.get("role").and_then(Value::as_str).unwrap_or("");
                        let text = extract_codex_message_content(payload.get("content"));
                        let cleaned = normalize_whitespace(&text);
                        if role == "user"
                            && !cleaned.is_empty()
                            && !is_codex_system_wrapper(&cleaned)
                            && !is_noise_user_message(&cleaned, exclude_prefixes)
                        {
                            let id = stable_message_id(
                                Engine::Codex,
                                session_id.as_deref(),
                                &windowed.identity,
                                line_idx,
                                &v,
                            );
                            if !mirror.duplicate(rec_type, ts.as_deref(), &cleaned, &id)
                                && seen_user_ids.insert(id.clone())
                            {
                                user_messages.push(UserIntervention {
                                    id,
                                    engine: Engine::Codex,
                                    session_id: session_id.clone(),
                                    block_id: block_id.map(ToString::to_string),
                                    label: default_label.to_string(),
                                    session_file: path.to_string_lossy().into_owned(),
                                    timestamp: ts.clone().unwrap_or_default(),
                                    text: truncate_chars(&cleaned, 500),
                                    is_queued: false,
                                });
                                active_errors.clear();
                                turns.push(ConversationTurn {
                                    role: "user".to_string(),
                                    timestamp: ts.clone(),
                                    text: truncate_chars(&cleaned, 1200),
                                    model: None,
                                    is_error: false,
                                });
                            }
                        } else if role == "assistant" {
                            let trimmed_text = text.trim();
                            if !trimmed_text.is_empty()
                                && last_assistant_text.as_deref() != Some(trimmed_text)
                            {
                                last_assistant_text = Some(trimmed_text.to_string());
                                extract_commits_into(trimmed_text, &mut commits);
                                let is_err = looks_like_error_text(trimmed_text);
                                if is_err {
                                    let snippet = truncate_chars(trimmed_text, 240);
                                    push_unique_limited(&mut errors, snippet.clone(), 20);
                                    push_unique_limited(&mut active_errors, snippet, 10);
                                } else {
                                    active_errors.clear();
                                }
                                turns.push(ConversationTurn {
                                    role: "assistant".to_string(),
                                    timestamp: ts.clone(),
                                    text: truncate_chars(trimmed_text, 1200),
                                    model: model.clone(),
                                    is_error: is_err,
                                });
                            }
                        }
                    }
                    "function_call_output" | "custom_tool_call_output" => {
                        if let Some(output) = payload.get("output").and_then(Value::as_str) {
                            if output.contains("Process exited with code ")
                                && !output.contains("Process exited with code 0")
                            {
                                let snippet = truncate_chars(output.trim(), 240);
                                push_unique_limited(&mut errors, snippet.clone(), 20);
                                push_unique_limited(&mut active_errors, snippet, 10);
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    let has_user_explicit = !user_messages.is_empty();
    let earliest_user_timestamp = user_messages
        .first()
        .map(|m| m.timestamp.clone())
        .filter(|s| !s.is_empty());
    let current_goal = user_messages.first().map(|m| truncate_chars(&m.text, 200));

    let parsed = ParsedSession {
        engine: Engine::Codex,
        session_id,
        session_file: path.to_path_buf(),
        cwd,
        agent_name: None,
        title: None,
        model,
        last_activity_at,
        current_goal,
        user_messages,
        turns,
        errors,
        active_errors,
        detected_commits: commits,
        input_tokens,
        output_tokens,
        has_user_explicit,
        earliest_user_timestamp,
    };
    if let Some(expected) = expected {
        ensure!(
            parsed.session_id.as_deref() == Some(&expected),
            "无法核实会话身份"
        );
    } else {
        cache_put(path, full_scan, exclude_prefixes, &parsed);
    }
    Ok(parsed)
}

fn extract_codex_message_content(content: Option<&Value>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    match val {
        Value::String(s) => s.clone(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(|item| {
                item.get("text")
                    .or_else(|| item.get("input_text"))
                    .or_else(|| item.get("output_text"))
                    .and_then(Value::as_str)
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

#[derive(Default)]
struct CodexMirror {
    last: Option<(String, String, String, String)>,
}

impl CodexMirror {
    fn duplicate(&mut self, kind: &str, timestamp: Option<&str>, text: &str, id: &str) -> bool {
        let ts = timestamp.unwrap_or_default();
        if let Some((prev_kind, prev_ts, prev_text, prev_id)) = self.last.take()
            && kind != prev_kind
            && !ts.is_empty()
            && compare_timestamp(ts, &prev_ts).is_eq()
            && text == prev_text
            && (id == prev_id || id.contains(":file:") || prev_id.contains(":file:"))
        {
            return true;
        }
        self.last = Some((
            kind.to_owned(),
            ts.to_owned(),
            text.to_owned(),
            id.to_owned(),
        ));
        false
    }
}

fn is_codex_system_wrapper(s: &str) -> bool {
    s.starts_with("<environment_context>")
        || s.starts_with("<INSTRUCTIONS>")
        || s.starts_with("# AGENTS.md")
        || s.starts_with("<permissions instructions>")
        || s.starts_with("<collaboration_mode>")
        || s.starts_with("<app-context>")
}

// ---------------------------------------------------------------------------
// Noise filtering, commit/error extraction, and 3-tier inspect assembly
// ---------------------------------------------------------------------------

pub fn is_noise_user_message(cleaned: &str, extra_exclude_prefixes: &[String]) -> bool {
    if cleaned.is_empty() {
        return true;
    }
    const STRUCTURAL_PREFIXES: &[&str] = &[
        "<",
        "[Cross-session",
        "【来自",
        "/swarm 派活：读 ",
        "This session is being continued",
        "Base directory for this skill",
        "Caveat:",
        "Stop hook feedback:",
        "[Request interrupted",
        "[Scheduled",
        "总控派活：",
        "派活：读 ",
    ];
    if STRUCTURAL_PREFIXES.iter().any(|p| cleaned.starts_with(p)) {
        return true;
    }
    if extra_exclude_prefixes
        .iter()
        .any(|p| !p.is_empty() && cleaned.starts_with(p.as_str()))
    {
        return true;
    }
    false
}

fn normalize_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn looks_like_error_text(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.contains("api error:")
        || lower.contains("safeguards flagged")
        || lower.contains("rate_limit_error")
        || lower.contains("overloaded_error")
        || lower.contains("credit balance is too low")
        || lower.contains("cannot continue this conversation")
        || lower.contains("don't share my internal instructions")
        || lower.contains("don’t share my internal instructions")
        || lower.contains("cannot share my internal instructions")
}

fn commit_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:\bcommit\s+|\[[a-z0-9_./-]+\s+)([0-9a-f]{7,40})\b")
            .expect("valid commit regex")
    })
}

fn extract_commits_into(text: &str, commits: &mut Vec<String>) {
    for cap in commit_regex().captures_iter(text) {
        if let Some(m) = cap.get(1) {
            let sha = m.as_str().to_string();
            if !commits.contains(&sha) {
                commits.push(sha);
            }
        }
    }
}

fn push_unique_limited(vec: &mut Vec<String>, item: String, max_len: usize) {
    if !item.is_empty() && !vec.contains(&item) {
        if vec.len() >= max_len {
            vec.remove(0);
        }
        vec.push(item);
    }
}

pub fn build_inspect_response(
    conv: ConversationSummary,
    parsed: Option<ParsedSession>,
    depth: InspectDepth,
    user_turns_limit: usize,
    recent_turns_limit: usize,
    raw_screen: Option<String>,
) -> InspectResponse {
    let mut blockers = Vec::new();
    if conv.state == ConversationState::AwaitingApproval {
        blockers.push(format!("awaiting_approval: {}", conv.state_reason));
    } else if conv.state == ConversationState::Error {
        blockers.push(format!("error: {}", conv.state_reason));
    }
    if let Some(ref scr) = raw_screen {
        if is_screen_confirming(scr) {
            blockers.push(format!(
                "screen confirmation:\n{}",
                tail_non_empty_lines(scr, 10)
            ));
        }
        if let Some(err) = detect_screen_error(scr) {
            blockers.push(format!("screen error: {err}"));
        }
    }

    let (
        session_file,
        current_goal,
        recent_user_messages,
        recent_assistant_conclusions,
        all_turns,
        detected_commits,
        errors,
        token_usage,
    ) = if let Some(p) = parsed {
        let user_start = p.user_messages.len().saturating_sub(user_turns_limit);
        let recent_users = p.user_messages[user_start..].to_vec();

        let assistant_turns: Vec<ConversationTurn> = p
            .turns
            .iter()
            .filter(|t| t.role == "assistant")
            .cloned()
            .collect();
        let asst_start = assistant_turns.len().saturating_sub(2);
        let recent_conclusions: Vec<ConversationTurn> = assistant_turns[asst_start..]
            .iter()
            .map(|t| ConversationTurn {
                role: t.role.clone(),
                timestamp: t.timestamp.clone(),
                text: truncate_chars(&t.text, 600),
                model: t.model.clone(),
                is_error: t.is_error,
            })
            .collect();

        let turns_slice = if depth == InspectDepth::RecentTurns {
            let start = p.turns.len().saturating_sub(recent_turns_limit);
            Some(p.turns[start..].to_vec())
        } else {
            None
        };

        let usage = if p.input_tokens.is_some() || p.output_tokens.is_some() {
            Some(TokenUsage {
                input_tokens: p.input_tokens,
                output_tokens: p.output_tokens,
            })
        } else {
            None
        };

        let selected_errors = match depth {
            InspectDepth::Errors => p.errors,
            _ => p.active_errors,
        };

        (
            Some(p.session_file.to_string_lossy().into_owned()),
            p.current_goal.or_else(|| {
                conv.osc_status
                    .as_ref()
                    .and_then(|o| o.title.clone())
                    .or_else(|| conv.terminal_title.clone())
            }),
            recent_users,
            recent_conclusions,
            turns_slice,
            p.detected_commits,
            selected_errors,
            usage,
        )
    } else {
        (
            conv.session_file.clone(),
            conv.osc_status
                .as_ref()
                .and_then(|o| o.title.clone())
                .or_else(|| conv.terminal_title.clone()),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
            Vec::new(),
            None,
        )
    };

    let mut errors = errors;
    if conv.state == ConversationState::Error {
        if !conv.state_reason.trim().is_empty() {
            push_unique_limited(&mut errors, conv.state_reason.clone(), 12);
        }
        if let Some(ref scr) = raw_screen
            && let Some(err) = detect_screen_error(scr)
        {
            push_unique_limited(&mut errors, err, 12);
        } else if let Some(ref hint) = conv.screen_tail_hint
            && let Some(err) = detect_screen_error(hint)
        {
            push_unique_limited(&mut errors, err, 12);
        }
    }

    let screen_out = match depth {
        InspectDepth::RawScreen => raw_screen,
        InspectDepth::Errors => raw_screen.map(|s| tail_non_empty_lines(&s, 25)),
        _ => None,
    };

    InspectResponse {
        conversation: conv,
        depth,
        session_file,
        current_goal,
        recent_user_messages,
        recent_assistant_conclusions,
        turns: all_turns,
        detected_commits,
        errors,
        blockers,
        raw_screen: screen_out,
        token_usage,
    }
}
