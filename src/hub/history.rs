use crate::hub::discovery::{Engine, truncate_chars};
use crate::hub::layout::{LayoutResult, engine_command};
use crate::hub::scope::Scope;
use crate::hub::sessions::{
    EngineLogRoots, ParsedSession, parse_agy_transcript, parse_claude_jsonl, parse_codex_rollout,
};
use crate::hub::store::HubStore;
use crate::rex_client::RexClient;
use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::UNIX_EPOCH;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistorySearchRequest {
    #[serde(default)]
    pub query: String,
    pub agent: Option<String>,
    pub repo_filter: Option<String>,
    pub limit: Option<usize>,
    #[serde(default = "default_true")]
    pub refresh: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub session_id: String,
    pub engine: String,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    pub model: Option<String>,
    pub first_prompt: String,
    pub snippet: String,
    pub message_count: usize,
    pub updated_at: String,
    pub resume_command: String,
    pub log_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistorySearchResponse {
    pub query: String,
    pub indexed_total: usize,
    pub refreshed_files: usize,
    pub results: Vec<HistoryEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryResumeRequest {
    pub session_id: String,
    #[serde(default)]
    pub in_split: bool,
    pub target_session: Option<String>,
}

#[derive(Debug, Clone)]
struct DiscoveredLogFile {
    engine: Engine,
    path: PathBuf,
    mtime: i64,
    size: i64,
}

/// Incrementally scan all local engine log files (Claude, Codex, Antigravity, OpenCode) and update
/// `session_history` + `session_history_fts` ONLY for files whose `(mtime, size)` changed.
pub fn refresh_history_index(store: &mut HubStore, roots: &EngineLogRoots) -> Result<usize> {
    anyhow::ensure!(!Scope::load()?.is_restricted(), "纳管模式禁用全局历史索引");
    let opencode_dir = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local")
        .join("share")
        .join("opencode");

    let mut discovered = Vec::new();
    collect_claude_logs(&roots.claude_projects_dir, &mut discovered);
    collect_codex_logs(&roots.codex_sessions_dir, &mut discovered);
    collect_agy_logs(&roots.agy_root_dir, &mut discovered);
    collect_opencode_logs(&opencode_dir, &mut discovered);

    let existing: HashMap<String, (i64, i64)> = {
        let mut stmt = store
            .conn()
            .prepare("SELECT file_path, file_mtime, file_size FROM session_history")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                (row.get::<_, i64>(1)?, row.get::<_, i64>(2)?),
            ))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (k, v) = row?;
            map.insert(k, v);
        }
        map
    };

    let mut to_parse = Vec::new();
    for item in discovered {
        let path_str = item.path.to_string_lossy().into_owned();
        if existing.get(&path_str) != Some(&(item.mtime, item.size)) {
            to_parse.push(item);
        }
    }

    if to_parse.is_empty() {
        return Ok(0);
    }

    let mut parsed_rows = Vec::with_capacity(to_parse.len());
    for item in to_parse {
        if let Some(row) = parse_history_file(&item, None) {
            parsed_rows.push(row);
        }
    }
    save_rows(store, parsed_rows)
}

fn save_rows(store: &mut HubStore, parsed_rows: Vec<HistoryRowInput>) -> Result<usize> {
    let refreshed = parsed_rows.len();
    if refreshed == 0 {
        return Ok(0);
    }

    let tx = store.conn_mut().transaction()?;
    for row in parsed_rows {
        tx.execute(
            "DELETE FROM session_history_fts WHERE session_id = ?1",
            params![row.session_id],
        )?;
        tx.execute(
            "INSERT INTO session_history (
                session_id, engine, file_path, file_mtime, file_size,
                cwd, branch, model, first_prompt, body_text,
                message_count, updated_at, resume_command
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
            ON CONFLICT(session_id) DO UPDATE SET
                engine = excluded.engine,
                file_path = excluded.file_path,
                file_mtime = excluded.file_mtime,
                file_size = excluded.file_size,
                cwd = excluded.cwd,
                branch = excluded.branch,
                model = excluded.model,
                first_prompt = excluded.first_prompt,
                body_text = excluded.body_text,
                message_count = excluded.message_count,
                updated_at = excluded.updated_at,
                resume_command = excluded.resume_command",
            params![
                row.session_id,
                row.engine,
                row.file_path,
                row.file_mtime,
                row.file_size,
                row.cwd,
                row.branch,
                row.model,
                row.first_prompt,
                row.body_text,
                row.message_count as i64,
                row.updated_at,
                row.resume_command,
            ],
        )?;
        tx.execute(
            "INSERT INTO session_history_fts (
                session_id, engine, cwd, branch, first_prompt, body_text
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                row.session_id,
                row.engine,
                row.cwd.as_deref().unwrap_or(""),
                row.branch.as_deref().unwrap_or(""),
                row.first_prompt,
                row.body_text,
            ],
        )?;
    }
    tx.commit()?;
    Ok(refreshed)
}

struct HistoryRowInput {
    session_id: String,
    engine: String,
    file_path: String,
    file_mtime: i64,
    file_size: i64,
    cwd: Option<String>,
    branch: Option<String>,
    model: Option<String>,
    first_prompt: String,
    body_text: String,
    message_count: usize,
    updated_at: String,
    resume_command: String,
}

fn parse_history_file(item: &DiscoveredLogFile, block: Option<&str>) -> Option<HistoryRowInput> {
    match item.engine {
        Engine::Claude => {
            let parsed = parse_claude_jsonl(&item.path, "", block, &[]).ok()?;
            Some(row_from_parsed(item, parsed))
        }
        Engine::Codex => {
            let parsed = parse_codex_rollout(&item.path, "", block, &[]).ok()?;
            Some(row_from_parsed(item, parsed))
        }
        Engine::Agy => {
            let parsed = parse_agy_transcript(&item.path, "", block, &[]).ok()?;
            // Skip subagent/swarm worker transcripts without top-level user prompt to keep search high-signal
            if !parsed.has_user_explicit && parsed.user_messages.is_empty() {
                return None;
            }
            Some(row_from_parsed(item, parsed))
        }
        Engine::Opencode => parse_opencode_history(item),
        _ => None,
    }
}

fn row_from_parsed(item: &DiscoveredLogFile, parsed: ParsedSession) -> HistoryRowInput {
    let fallback_id = item
        .path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
        .to_string();
    let session_id = parsed.session_id.unwrap_or(fallback_id);
    let first_prompt = parsed
        .user_messages
        .first()
        .map(|m| m.text.clone())
        .or(parsed.title.clone())
        .unwrap_or_default();

    let mut body_parts = Vec::new();
    let mut total_chars = 0usize;
    for t in &parsed.turns {
        if total_chars >= 28_000 {
            break;
        }
        let chunk = truncate_chars(&t.text, 1200);
        total_chars += chunk.chars().count();
        body_parts.push(chunk);
    }
    let body_text = body_parts.join("\n");

    let cwd = parsed.cwd.or_else(|| {
        if item.engine == Engine::Agy {
            extract_agy_workspace_from_file(&item.path)
        } else {
            None
        }
    });
    let branch = cwd.as_deref().and_then(quick_git_branch);
    let updated_at = parsed
        .last_activity_at
        .unwrap_or_else(|| mtime_to_rfc3339(item.mtime));
    let resume_command = build_resume_command(item.engine, &session_id);

    HistoryRowInput {
        session_id,
        engine: item.engine.as_str().to_string(),
        file_path: item.path.to_string_lossy().into_owned(),
        file_mtime: item.mtime,
        file_size: item.size,
        cwd,
        branch,
        model: parsed.model,
        first_prompt: truncate_chars(&first_prompt, 4000),
        body_text,
        message_count: parsed.turns.len().max(parsed.user_messages.len()),
        updated_at,
        resume_command,
    }
}

fn parse_opencode_history(item: &DiscoveredLogFile) -> Option<HistoryRowInput> {
    let raw = fs::read_to_string(&item.path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let session_id = val
        .get("id")
        .or_else(|| val.get("sessionID"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or_else(|| {
            item.path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(ToString::to_string)
        })?;
    let title = val
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let cwd = val
        .get("directory")
        .or_else(|| val.get("cwd"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    if title.is_empty() && cwd.is_none() {
        return None;
    }
    let updated_at = mtime_to_rfc3339(item.mtime);
    Some(HistoryRowInput {
        resume_command: build_resume_command(Engine::Opencode, &session_id),
        session_id,
        engine: Engine::Opencode.as_str().to_string(),
        file_path: item.path.to_string_lossy().into_owned(),
        file_mtime: item.mtime,
        file_size: item.size,
        branch: cwd.as_deref().and_then(quick_git_branch),
        cwd,
        model: None,
        first_prompt: truncate_chars(&title, 4000),
        body_text: title,
        message_count: 1,
        updated_at,
    })
}

fn extract_agy_workspace_from_file(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    for line in raw.lines().take(5) {
        if let Some(pos) = line.find("Active Workspaces:") {
            let rest = &line[pos..];
            for seg in rest.split("\\n").take(4) {
                let t = seg.trim();
                if let Some(p) = t.strip_prefix("- /") {
                    let clean = p.split_whitespace().next().unwrap_or("");
                    if !clean.is_empty() {
                        return Some(format!("/{clean}"));
                    }
                }
            }
        }
    }
    None
}

fn quick_git_branch(cwd: &str) -> Option<String> {
    let head_path = Path::new(cwd).join(".git").join("HEAD");
    if let Ok(content) = fs::read_to_string(&head_path)
        && let Some(r) = content.trim().strip_prefix("ref: refs/heads/")
    {
        return Some(r.to_string());
    }
    None
}

fn build_resume_command(engine: Engine, session_id: &str) -> String {
    match engine {
        Engine::Claude => format!("claude --resume {session_id}"),
        Engine::Codex => format!("codex resume {session_id}"),
        Engine::Agy => format!("agy --resume {session_id}"),
        Engine::Opencode => format!("opencode --session {session_id}"),
        _ => format!("# session {session_id}"),
    }
}

fn mtime_to_rfc3339(mtime: i64) -> String {
    DateTime::<Utc>::from_timestamp(mtime, 0)
        .unwrap_or_else(Utc::now)
        .to_rfc3339()
}

fn file_mtime_size(path: &Path) -> Option<(i64, i64)> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs() as i64;
    Some((mtime, meta.len() as i64))
}

fn collect_claude_logs(projects_dir: &Path, out: &mut Vec<DiscoveredLogFile>) {
    let Ok(entries) = fs::read_dir(projects_dir) else {
        return;
    };
    for proj in entries.flatten() {
        let p = proj.path();
        if !p.is_dir() {
            continue;
        }
        let Ok(files) = fs::read_dir(&p) else {
            continue;
        };
        for f in files.flatten() {
            let fp = f.path();
            if fp.extension().and_then(|e| e.to_str()) == Some("jsonl")
                && let Some((mtime, size)) = file_mtime_size(&fp)
                && size > 0
            {
                out.push(DiscoveredLogFile {
                    engine: Engine::Claude,
                    path: fp,
                    mtime,
                    size,
                });
            }
        }
    }
}

fn collect_codex_logs(sessions_dir: &Path, out: &mut Vec<DiscoveredLogFile>) {
    walk_files_with_ext(sessions_dir, "jsonl", 5, Engine::Codex, out);
}

fn collect_agy_logs(agy_root: &Path, out: &mut Vec<DiscoveredLogFile>) {
    let brain = agy_root.join("brain");
    let Ok(entries) = fs::read_dir(&brain) else {
        return;
    };
    for e in entries.flatten() {
        let fp = e
            .path()
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        if fp.is_file()
            && let Some((mtime, size)) = file_mtime_size(&fp)
            && size > 0
        {
            out.push(DiscoveredLogFile {
                engine: Engine::Agy,
                path: fp,
                mtime,
                size,
            });
        }
    }
}

fn collect_opencode_logs(opencode_dir: &Path, out: &mut Vec<DiscoveredLogFile>) {
    let session_dir = opencode_dir.join("storage").join("session");
    if session_dir.is_dir() {
        walk_files_with_ext(&session_dir, "json", 4, Engine::Opencode, out);
    }
}

fn walk_files_with_ext(
    dir: &Path,
    ext: &str,
    depth: usize,
    engine: Engine,
    out: &mut Vec<DiscoveredLogFile>,
) {
    if depth == 0 || !dir.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk_files_with_ext(&p, ext, depth - 1, engine, out);
        } else if p.extension().and_then(|s| s.to_str()) == Some(ext)
            && let Some((mtime, size)) = file_mtime_size(&p)
            && size > 0
        {
            out.push(DiscoveredLogFile {
                engine,
                path: p,
                mtime,
                size,
            });
        }
    }
}

fn build_fts5_query(raw: &str) -> String {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .filter(|t| !t.is_empty())
        .map(|t| {
            let escaped = t.replace('"', "\"\"");
            format!("\"{escaped}\"")
        })
        .collect();
    tokens.join(" AND ")
}

pub fn history_search(
    store: &mut HubStore,
    roots: &EngineLogRoots,
    req: &HistorySearchRequest,
) -> Result<HistorySearchResponse> {
    anyhow::ensure!(
        !Scope::load()?.is_restricted(),
        "纳管模式禁止访问全局历史缓存"
    );
    let refreshed_files = if req.refresh {
        refresh_history_index(store, roots)?
    } else {
        0
    };

    search_index(store, req, refreshed_files)
}

pub(super) fn scoped_search(
    rex: &RexClient,
    scope: &Scope,
    roots: &EngineLogRoots,
    req: &HistorySearchRequest,
) -> Result<HistorySearchResponse> {
    let mut index = HubStore::open_in_memory()?;
    let mut rows = Vec::new();
    if req.refresh {
        for (engine, block, path) in scope.history_sources(rex, roots) {
            let Some((mtime, size)) = file_mtime_size(&path) else {
                continue;
            };
            let item = DiscoveredLogFile {
                engine,
                path,
                mtime,
                size,
            };
            if let Some(row) = parse_history_file(&item, Some(&block)) {
                rows.push(row);
            }
        }
    }
    let refreshed_files = save_rows(&mut index, rows)?;
    search_index(&index, req, refreshed_files)
}

fn search_index(
    store: &HubStore,
    req: &HistorySearchRequest,
    refreshed_files: usize,
) -> Result<HistorySearchResponse> {
    let indexed_total: usize = store
        .conn()
        .query_row("SELECT COUNT(*) FROM session_history", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap_or(0) as usize;

    let limit = req.limit.unwrap_or(30).clamp(1, 200) as i64;
    let agent_filter = req
        .agent
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let repo_filter = req
        .repo_filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let query_trimmed = req.query.trim();

    let mut results = Vec::new();

    if query_trimmed.is_empty() {
        let mut stmt = store.conn().prepare(
            "SELECT session_id, engine, cwd, branch, model, first_prompt, body_text,
                    message_count, updated_at, resume_command, file_path
             FROM session_history
             WHERE (?1 IS NULL OR engine = ?1)
               AND (?2 IS NULL OR COALESCE(cwd, '') LIKE '%' || ?2 || '%')
             ORDER BY updated_at DESC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![agent_filter, repo_filter, limit], |row| {
            let first_prompt: String = row.get(5)?;
            let body: String = row.get(6)?;
            let snippet = if !first_prompt.is_empty() {
                truncate_chars(&first_prompt, 180)
            } else {
                truncate_chars(&body, 180)
            };
            Ok(HistoryEntry {
                session_id: row.get(0)?,
                engine: row.get(1)?,
                cwd: row.get(2)?,
                branch: row.get(3)?,
                model: row.get(4)?,
                first_prompt,
                snippet,
                message_count: row.get::<_, i64>(7)?.max(0) as usize,
                updated_at: row.get(8)?,
                resume_command: row.get(9)?,
                log_path: row.get(10)?,
            })
        })?;
        for r in rows {
            results.push(r?);
        }
    } else {
        let fts_q = build_fts5_query(query_trimmed);
        if !fts_q.is_empty() {
            let mut stmt = store.conn().prepare(
                "SELECT h.session_id, h.engine, h.cwd, h.branch, h.model, h.first_prompt,
                        snippet(session_history_fts, 5, '[', ']', '…', 20) AS snip,
                        h.message_count, h.updated_at, h.resume_command, h.file_path
                 FROM session_history_fts
                 JOIN session_history h ON h.session_id = session_history_fts.session_id
                 WHERE session_history_fts MATCH ?1
                   AND (?2 IS NULL OR h.engine = ?2)
                   AND (?3 IS NULL OR COALESCE(h.cwd, '') LIKE '%' || ?3 || '%')
                 ORDER BY bm25(session_history_fts), h.updated_at DESC
                 LIMIT ?4",
            )?;
            if let Ok(rows) =
                stmt.query_map(params![fts_q, agent_filter, repo_filter, limit], |row| {
                    let first_prompt: String = row.get(5)?;
                    let snip: String = row.get::<_, Option<String>>(6)?.unwrap_or_default();
                    let snippet = if snip.trim().is_empty() {
                        truncate_chars(&first_prompt, 180)
                    } else {
                        snip
                    };
                    Ok(HistoryEntry {
                        session_id: row.get(0)?,
                        engine: row.get(1)?,
                        cwd: row.get(2)?,
                        branch: row.get(3)?,
                        model: row.get(4)?,
                        first_prompt,
                        snippet,
                        message_count: row.get::<_, i64>(7)?.max(0) as usize,
                        updated_at: row.get(8)?,
                        resume_command: row.get(9)?,
                        log_path: row.get(10)?,
                    })
                })
            {
                for r in rows.flatten() {
                    results.push(r);
                }
            }
        }

        // Substring fallback (especially helpful for CJK multi-character substrings under unicode61)
        if results.is_empty() {
            let like_pat = format!("%{query_trimmed}%");
            let mut stmt = store.conn().prepare(
                "SELECT session_id, engine, cwd, branch, model, first_prompt, body_text,
                        message_count, updated_at, resume_command, file_path
                 FROM session_history
                 WHERE (first_prompt LIKE ?1 OR body_text LIKE ?1 OR COALESCE(cwd, '') LIKE ?1 OR COALESCE(branch, '') LIKE ?1)
                   AND (?2 IS NULL OR engine = ?2)
                   AND (?3 IS NULL OR COALESCE(cwd, '') LIKE '%' || ?3 || '%')
                 ORDER BY updated_at DESC
                 LIMIT ?4",
            )?;
            let rows =
                stmt.query_map(params![like_pat, agent_filter, repo_filter, limit], |row| {
                    let first_prompt: String = row.get(5)?;
                    let body: String = row.get(6)?;
                    let snippet = extract_match_snippet(&first_prompt, &body, query_trimmed);
                    Ok(HistoryEntry {
                        session_id: row.get(0)?,
                        engine: row.get(1)?,
                        cwd: row.get(2)?,
                        branch: row.get(3)?,
                        model: row.get(4)?,
                        first_prompt,
                        snippet,
                        message_count: row.get::<_, i64>(7)?.max(0) as usize,
                        updated_at: row.get(8)?,
                        resume_command: row.get(9)?,
                        log_path: row.get(10)?,
                    })
                })?;
            for r in rows {
                results.push(r?);
            }
        }
    }

    Ok(HistorySearchResponse {
        query: req.query.clone(),
        indexed_total,
        refreshed_files,
        results,
    })
}

fn extract_match_snippet(first_prompt: &str, body: &str, query: &str) -> String {
    let ql = query.to_ascii_lowercase();
    for src in [first_prompt, body] {
        if let Some(pos) = src.to_ascii_lowercase().find(&ql) {
            let prefix_chars = src[..pos].chars().count();
            let start_char = prefix_chars.saturating_sub(40);
            let excerpt: String = src.chars().skip(start_char).take(160).collect();
            return excerpt;
        }
    }
    truncate_chars(first_prompt, 160)
}

pub fn history_resume(
    rex: &RexClient,
    store: &mut HubStore,
    roots: &EngineLogRoots,
    req: &HistoryResumeRequest,
) -> Result<LayoutResult> {
    anyhow::ensure!(
        !Scope::load()?.is_restricted(),
        "纳管模式禁止通过旧历史索引启动会话"
    );
    let mut entry = lookup_history_entry(store, &req.session_id)?;
    if entry.is_none() {
        let _ = refresh_history_index(store, roots);
        entry = lookup_history_entry(store, &req.session_id)?;
    }
    let entry = entry.ok_or_else(|| {
        anyhow!(
            "session `{}` not found in local history index",
            req.session_id
        )
    })?;

    let cwd = entry
        .cwd
        .as_deref()
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."));

    let sid = if let Some(ref s) = req.target_session {
        s.clone()
    } else {
        rex.whoami()?
            .session_id
            .ok_or_else(|| anyhow!("no active rex session; specify target_session"))?
    };

    let engine=entry.engine.parse::<Engine>()?;
    let option=match engine {
        Engine::Claude | Engine::Agy => "--resume",
        Engine::Codex => "resume",
        Engine::Opencode => "--session",
        other => return Err(anyhow!("unsupported engine for resume: {other}")),
    };
    let mut cmd=engine_command(engine,crate::config::Config::load()?.hub.skip_permission_prompts);
    cmd.extend([option.into(),entry.session_id.clone()]);
    super::trust::before_launch(engine, &cwd);

    let short_id: String = entry.session_id.chars().take(8).collect();
    let label = format!("resume-{}-{short_id}", entry.engine);
    let cwd_str = cwd.to_string_lossy().into_owned();

    let out = if req.in_split {
        let mut args = vec![
            "split".to_string(),
            "right".to_string(),
            "-s".to_string(),
            sid.clone(),
            "-c".to_string(),
            cwd_str,
            "--json".to_string(),
            "--".to_string(),
        ];
        args.extend(cmd);
        Command::new(rex.rex_bin())
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .with_context(|| "failed to execute rex split for history resume")?
    } else {
        let mut args = vec![
            "window".to_string(),
            "new".to_string(),
            "-s".to_string(),
            sid.clone(),
            label.clone(),
            "-c".to_string(),
            cwd_str,
            "--focus=true".to_string(),
            "--json".to_string(),
            "--".to_string(),
        ];
        args.extend(cmd);
        Command::new(rex.rex_bin())
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .with_context(|| "failed to execute rex window new for history resume")?
    };

    if !out.status.success() {
        return Err(anyhow!(
            "rex resume spawn failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    let val = serde_json::from_str::<Value>(&stdout).ok();
    let window_id = val
        .as_ref()
        .and_then(|v| v.get("window_id"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let block_id = val
        .as_ref()
        .and_then(|v| {
            v.get("block_ids")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_str)
                .or_else(|| v.get("block_id").and_then(Value::as_str))
        })
        .map(ToString::to_string);

    if let Some(ref bid) = block_id {
        let _ = Command::new(rex.rex_bin())
            .args(["block", "rename", "-s", &sid, bid, &label])
            .stdin(Stdio::null())
            .output();
    }

    Ok(LayoutResult {
        ok: true,
        host: rex.host_name().to_string(),
        session_id: sid,
        window_id,
        block_id,
        label,
        message: format!(
            "resumed {} session {} in {}",
            entry.engine,
            entry.session_id,
            cwd.display()
        ),
    })
}

fn lookup_history_entry(store: &HubStore, session_id: &str) -> Result<Option<HistoryEntry>> {
    store
        .conn()
        .query_row(
            "SELECT session_id, engine, cwd, branch, model, first_prompt, body_text,
                    message_count, updated_at, resume_command, file_path
             FROM session_history
             WHERE session_id = ?1 OR session_id LIKE ?1 || '%'
             ORDER BY updated_at DESC LIMIT 1",
            params![session_id],
            |row| {
                let first_prompt: String = row.get(5)?;
                Ok(HistoryEntry {
                    session_id: row.get(0)?,
                    engine: row.get(1)?,
                    cwd: row.get(2)?,
                    branch: row.get(3)?,
                    model: row.get(4)?,
                    snippet: truncate_chars(&first_prompt, 180),
                    first_prompt,
                    message_count: row.get::<_, i64>(7)?.max(0) as usize,
                    updated_at: row.get(8)?,
                    resume_command: row.get(9)?,
                    log_path: row.get(10)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
}
