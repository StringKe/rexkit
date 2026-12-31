use crate::config::Config;
use crate::hub::delivery::{
    DeliveryResult, DeliveryStatus, SendRequest, default_wait_typing_secs, send_message,
};
use crate::hub::discovery::{discover_blocks, truncate_chars};
use crate::hub::orchestration::{MailSendRequest, MailSendResult, mail_send};
use crate::hub::store::HubStore;
use crate::hub::worktree::{find_git_toplevel, normalize_path_key};
use crate::rex_client::RexClient;
use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffLine {
    /// `"add"` | `"del"` | `"ctx"`
    pub kind: String,
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffHunk {
    pub header: String,
    pub old_start: usize,
    pub new_start: usize,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffFile {
    pub path: String,
    /// `"modified"` | `"added"` | `"deleted"` | `"renamed"` | `"untracked"`
    pub status: String,
    pub additions: usize,
    pub deletions: usize,
    pub is_binary: bool,
    pub hunks: Vec<DiffHunk>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffAnnotation {
    pub id: i64,
    pub repo_root: String,
    pub file_path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub comment: String,
    pub resolved: bool,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffAgentTarget {
    pub label: String,
    pub block_id: String,
    pub session_id: String,
    pub engine: String,
    pub state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffSnapshot {
    pub repo_root: String,
    pub base_ref: String,
    pub branch: Option<String>,
    pub total_additions: usize,
    pub total_deletions: usize,
    pub files: Vec<DiffFile>,
    pub annotations: Vec<DiffAnnotation>,
    pub active_agents: Vec<DiffAgentTarget>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffAnnotateAddRequest {
    pub repo_root: PathBuf,
    pub file_path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub comment: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffSendBatchRequest {
    pub repo_root: PathBuf,
    pub target_agent: String,
    pub session: Option<String>,
    #[serde(default)]
    pub resolve_after_send: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffSendBatchResult {
    pub annotation_count: usize,
    pub formatted_prompt: String,
    pub delivery: DeliveryResult,
    pub mail_result: Option<MailSendResult>,
}

/// Parse standard `git diff --unified=3` output into structured files, hunks, and line numbers.
pub fn parse_unified_diff(raw: &str) -> Vec<DiffFile> {
    let mut files: Vec<DiffFile> = Vec::new();
    let mut cur_file: Option<DiffFile> = None;
    let mut cur_hunk: Option<DiffHunk> = None;
    let mut old_ln: usize = 0;
    let mut new_ln: usize = 0;

    let flush_hunk = |cur_file: &mut Option<DiffFile>, cur_hunk: &mut Option<DiffHunk>| {
        if let (Some(f), Some(h)) = (cur_file.as_mut(), cur_hunk.take()) {
            f.hunks.push(h);
        }
    };
    let flush_file = |files: &mut Vec<DiffFile>,
                      cur_file: &mut Option<DiffFile>,
                      cur_hunk: &mut Option<DiffHunk>| {
        flush_hunk(cur_file, cur_hunk);
        if let Some(f) = cur_file.take() {
            files.push(f);
        }
    };

    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            flush_file(&mut files, &mut cur_file, &mut cur_hunk);
            let path = extract_diff_b_path(rest);
            cur_file = Some(DiffFile {
                path,
                status: "modified".to_string(),
                additions: 0,
                deletions: 0,
                is_binary: false,
                hunks: Vec::new(),
            });
            continue;
        }

        let Some(f) = cur_file.as_mut() else {
            continue;
        };

        if line.starts_with("new file mode ") {
            f.status = "added".to_string();
            continue;
        }
        if line.starts_with("deleted file mode ") {
            f.status = "deleted".to_string();
            continue;
        }
        if let Some(to) = line.strip_prefix("rename to ") {
            f.status = "renamed".to_string();
            f.path = to.trim().to_string();
            continue;
        }
        if line.starts_with("Binary files ") || line == "GIT binary patch" {
            f.is_binary = true;
            continue;
        }
        if line.starts_with("+++ b/") {
            f.path = line["+++ b/".len()..].to_string();
            continue;
        }
        if line.starts_with("--- ") || line.starts_with("+++ ") || line.starts_with("index ") || line.starts_with("similarity ") || line.starts_with("rename from ") {
            continue;
        }

        if line.starts_with("@@ ") {
            flush_hunk(&mut cur_file, &mut cur_hunk);
            let (os, ns) = parse_hunk_header(line);
            old_ln = os;
            new_ln = ns;
            cur_hunk = Some(DiffHunk {
                header: line.to_string(),
                old_start: os,
                new_start: ns,
                lines: Vec::new(),
            });
            continue;
        }

        if let Some(h) = cur_hunk.as_mut() {
            if let Some(content) = line.strip_prefix('+') {
                h.lines.push(DiffLine {
                    kind: "add".to_string(),
                    old_line: None,
                    new_line: Some(new_ln),
                    content: content.to_string(),
                });
                new_ln += 1;
                if let Some(f2) = cur_file.as_mut() {
                    f2.additions += 1;
                }
            } else if let Some(content) = line.strip_prefix('-') {
                h.lines.push(DiffLine {
                    kind: "del".to_string(),
                    old_line: Some(old_ln),
                    new_line: None,
                    content: content.to_string(),
                });
                old_ln += 1;
                if let Some(f2) = cur_file.as_mut() {
                    f2.deletions += 1;
                }
            } else if let Some(content) = line.strip_prefix(' ') {
                h.lines.push(DiffLine {
                    kind: "ctx".to_string(),
                    old_line: Some(old_ln),
                    new_line: Some(new_ln),
                    content: content.to_string(),
                });
                old_ln += 1;
                new_ln += 1;
            }
        }
    }

    flush_file(&mut files, &mut cur_file, &mut cur_hunk);
    files
}

fn extract_diff_b_path(rest: &str) -> String {
    if let Some(idx) = rest.rfind(" b/") {
        return rest[idx + 3..].trim_matches('"').to_string();
    }
    rest.split_whitespace()
        .last()
        .unwrap_or(rest)
        .trim_start_matches("b/")
        .trim_matches('"')
        .to_string()
}

fn parse_hunk_header(line: &str) -> (usize, usize) {
    // Format: `@@ -old_start[,old_len] +new_start[,new_len] @@...`
    let mut old_start = 1usize;
    let mut new_start = 1usize;
    for tok in line.split_whitespace() {
        if let Some(rest) = tok.strip_prefix('-') {
            if let Ok(n) = rest.split(',').next().unwrap_or("1").parse::<usize>() {
                old_start = n;
            }
        } else if let Some(rest) = tok.strip_prefix('+') {
            if let Ok(n) = rest.split(',').next().unwrap_or("1").parse::<usize>() {
                new_start = n;
            }
        }
    }
    (old_start, new_start)
}

pub fn diff_collect(
    rex: &RexClient,
    store: &HubStore,
    target_or_path: &str,
    base_ref: Option<&str>,
) -> Result<DiffSnapshot> {
    let resolved_dir = resolve_diff_directory(rex, target_or_path)?;
    let repo_root_pb = find_git_toplevel(&resolved_dir)?;
    let repo_root = normalize_path_key(&repo_root_pb);
    let base = base_ref
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("HEAD")
        .to_string();

    let branch = Command::new("git")
        .args(["-C", &repo_root, "branch", "--show-current"])
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|b| !b.is_empty());

    let diff_out = Command::new("git")
        .args(["-C", &repo_root, "diff", "--unified=3", "--no-color", &base])
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("failed to run git diff {base}"))?;
    let mut files = if diff_out.status.success() {
        parse_unified_diff(&String::from_utf8_lossy(&diff_out.stdout))
    } else {
        // Fallback for unborn HEAD repositories (no commits yet): diff cached + working tree
        let cached = Command::new("git")
            .args(["-C", &repo_root, "diff", "--cached", "--unified=3", "--no-color"])
            .stdin(Stdio::null())
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        parse_unified_diff(&cached)
    };

    // Include untracked files so newly created files can also be reviewed & annotated
    if let Ok(untracked_out) = Command::new("git")
        .args([
            "-C",
            &repo_root,
            "ls-files",
            "--others",
            "--exclude-standard",
        ])
        .stdin(Stdio::null())
        .output()
        && untracked_out.status.success()
    {
        for rel in String::from_utf8_lossy(&untracked_out.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
        {
            let full = Path::new(&repo_root).join(rel);
            if !full.is_file() {
                continue;
            }
            files.push(build_untracked_diff_file(rel, &full));
        }
    }

    let total_additions: usize = files.iter().map(|f| f.additions).sum();
    let total_deletions: usize = files.iter().map(|f| f.deletions).sum();

    let annotations = list_annotations_for_repo(store, &repo_root)?;

    let active_agents: Vec<DiffAgentTarget> = discover_blocks(rex, None, &crate::config::ApprovalConfig::default())
        .unwrap_or_default()
        .into_iter()
        .filter(|c| {
            c.engine.is_ai_agent()
                && c.cwd
                    .as_deref()
                    .map(|cwd| {
                        let norm = normalize_path_key(Path::new(cwd));
                        norm == repo_root || norm.starts_with(&format!("{repo_root}/"))
                    })
                    .unwrap_or(false)
        })
        .map(|c| DiffAgentTarget {
            label: c.label,
            block_id: c.block_id,
            session_id: c.session_id,
            engine: c.engine.as_str().to_string(),
            state: c.state.as_str().to_string(),
        })
        .collect();

    Ok(DiffSnapshot {
        repo_root,
        base_ref: base,
        branch,
        total_additions,
        total_deletions,
        files,
        annotations,
        active_agents,
    })
}

fn resolve_diff_directory(rex: &RexClient, target_or_path: &str) -> Result<PathBuf> {
    let trimmed = target_or_path.trim();
    if trimmed.is_empty() || trimmed == "." {
        return std::env::current_dir().map_err(Into::into);
    }
    let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(rest)
    } else {
        PathBuf::from(trimmed)
    };
    if expanded.is_dir() {
        return Ok(expanded);
    }
    if expanded.is_file()
        && let Some(parent) = expanded.parent()
    {
        return Ok(parent.to_path_buf());
    }
    // Otherwise resolve as a Rex conversation label / block_id and use its cwd
    let blocks = discover_blocks(rex, None, &crate::config::ApprovalConfig::default())?;
    if let Some(found) = blocks.into_iter().find(|c| {
        c.label == trimmed
            || c.block_id == trimmed
            || c.window_label == trimmed
            || (trimmed.len() >= 6 && c.block_id.ends_with(trimmed))
    }) && let Some(cwd) = found.cwd
    {
        return Ok(PathBuf::from(cwd));
    }
    Err(anyhow!(
        "cannot resolve diff target `{target_or_path}` as a directory or active conversation"
    ))
}

fn build_untracked_diff_file(rel: &str, full: &Path) -> DiffFile {
    let Ok(bytes) = fs::read(full) else {
        return DiffFile {
            path: rel.to_string(),
            status: "untracked".to_string(),
            additions: 0,
            deletions: 0,
            is_binary: true,
            hunks: Vec::new(),
        };
    };
    if bytes.len() > 128 * 1024 || bytes.iter().take(1024).any(|&b| b == 0) {
        return DiffFile {
            path: rel.to_string(),
            status: "untracked".to_string(),
            additions: 0,
            deletions: 0,
            is_binary: true,
            hunks: Vec::new(),
        };
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = Vec::new();
    for (idx, line) in text.lines().take(400).enumerate() {
        lines.push(DiffLine {
            kind: "add".to_string(),
            old_line: None,
            new_line: Some(idx + 1),
            content: line.to_string(),
        });
    }
    let additions = lines.len();
    let header = format!("@@ -0,0 +1,{additions} @@ (untracked)");
    DiffFile {
        path: rel.to_string(),
        status: "untracked".to_string(),
        additions,
        deletions: 0,
        is_binary: false,
        hunks: vec![DiffHunk {
            header,
            old_start: 0,
            new_start: 1,
            lines,
        }],
    }
}

pub fn diff_annotate_add(
    store: &HubStore,
    req: &DiffAnnotateAddRequest,
) -> Result<DiffAnnotation> {
    if req.comment.trim().is_empty() {
        return Err(anyhow!("annotation comment cannot be empty"));
    }
    let repo_root = normalize_path_key(&req.repo_root);
    let start_line = req.start_line.min(req.end_line).max(1);
    let end_line = req.start_line.max(req.end_line).max(1);
    let now = Utc::now().to_rfc3339();

    store.conn().execute(
        "INSERT INTO diff_annotations (repo_root, file_path, start_line, end_line, comment, resolved, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6)",
        params![
            repo_root,
            req.file_path.trim(),
            start_line as i64,
            end_line as i64,
            req.comment.trim(),
            now,
        ],
    )?;
    let id = store.conn().last_insert_rowid();

    Ok(DiffAnnotation {
        id,
        repo_root,
        file_path: req.file_path.trim().to_string(),
        start_line,
        end_line,
        comment: req.comment.trim().to_string(),
        resolved: false,
        created_at: now,
    })
}

pub fn diff_annotate_resolve(
    store: &HubStore,
    id: i64,
    resolved: bool,
) -> Result<DiffAnnotation> {
    let changed = store.conn().execute(
        "UPDATE diff_annotations SET resolved = ?1 WHERE id = ?2",
        params![if resolved { 1i64 } else { 0i64 }, id],
    )?;
    if changed == 0 {
        return Err(anyhow!("diff annotation #{id} not found"));
    }
    store
        .conn()
        .query_row(
            "SELECT id, repo_root, file_path, start_line, end_line, comment, resolved, created_at
             FROM diff_annotations WHERE id = ?1",
            params![id],
            parse_annotation_row,
        )
        .map_err(Into::into)
}

pub fn diff_annotate_clear(
    store: &HubStore,
    repo_root: &Path,
    resolved_only: bool,
) -> Result<usize> {
    let key = normalize_path_key(repo_root);
    let n = if resolved_only {
        store.conn().execute(
            "DELETE FROM diff_annotations WHERE repo_root = ?1 AND resolved = 1",
            params![key],
        )?
    } else {
        store.conn().execute(
            "DELETE FROM diff_annotations WHERE repo_root = ?1",
            params![key],
        )?
    };
    Ok(n)
}

pub fn list_annotations_for_repo(store: &HubStore, repo_root: &str) -> Result<Vec<DiffAnnotation>> {
    let mut stmt = store.conn().prepare(
        "SELECT id, repo_root, file_path, start_line, end_line, comment, resolved, created_at
         FROM diff_annotations
         WHERE repo_root = ?1
         ORDER BY resolved ASC, file_path ASC, start_line ASC, id ASC",
    )?;
    let rows = stmt.query_map(params![repo_root], parse_annotation_row)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn parse_annotation_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<DiffAnnotation> {
    Ok(DiffAnnotation {
        id: row.get(0)?,
        repo_root: row.get(1)?,
        file_path: row.get(2)?,
        start_line: row.get::<_, i64>(3)?.max(1) as usize,
        end_line: row.get::<_, i64>(4)?.max(1) as usize,
        comment: row.get(5)?,
        resolved: row.get::<_, i64>(6)? != 0,
        created_at: row.get(7)?,
    })
}

pub fn format_batch_annotations_prompt(repo_root: &str, annotations: &[DiffAnnotation]) -> String {
    let mut lines = Vec::with_capacity(annotations.len() + 3);
    lines.push(format!(
        "Diff 审阅批量修订请求（仓库：{}，共 {} 条未解决批注，请一次性按行号锚点修齐）：",
        repo_root,
        annotations.len()
    ));
    for (idx, ann) in annotations.iter().enumerate() {
        let range = if ann.start_line == ann.end_line {
            format!("{}:{}", ann.file_path, ann.start_line)
        } else {
            format!("{}:{}-{}", ann.file_path, ann.start_line, ann.end_line)
        };
        lines.push(format!(
            "{}. `{range}` — {}",
            idx + 1,
            truncate_chars(&ann.comment, 500)
        ));
    }
    lines.push("修改完成后请运行相关检查，并执行 `rexkit hub checkpoint` 或回报结果。".to_string());
    lines.join("\n")
}

pub fn diff_send_batch(
    rex: &RexClient,
    cfg: &Config,
    store: &HubStore,
    req: &DiffSendBatchRequest,
) -> Result<DiffSendBatchResult> {
    let repo_key = normalize_path_key(&req.repo_root);
    let unresolved: Vec<DiffAnnotation> = list_annotations_for_repo(store, &repo_key)?
        .into_iter()
        .filter(|a| !a.resolved)
        .collect();
    if unresolved.is_empty() {
        return Err(anyhow!(
            "no unresolved diff annotations found for `{repo_key}`"
        ));
    }

    let prompt = format_batch_annotations_prompt(&repo_key, &unresolved);

    // If target is an orchestration address (`run:` / `dispatch:` / `@...`), deliver via mailbox + wake;
    // otherwise send directly via atomic Rex terminal delivery (and also record in mailbox).
    let (delivery, mail_result) = if req.target_agent.starts_with("run:")
        || req.target_agent.starts_with("dispatch:")
        || req.target_agent.starts_with('@')
    {
        let mr = mail_send(
            rex,
            cfg,
            store,
            &MailSendRequest {
                to: req.target_agent.clone(),
                subject: format!("Diff review batch ({} annotations)", unresolved.len()),
                body: prompt.clone(),
                msg_type: Some("dispatch".to_string()),
                run_id: None,
                from_addr: Some("diff-review".to_string()),
                task_id: None,
                dispatch_id: None,
                wake: true,
            },
        )?;
        let status = if !mr.delivered_ids.is_empty() {
            DeliveryStatus::Delivered
        } else {
            DeliveryStatus::NotFound
        };
        let dr = DeliveryResult {
            status,
            target: req.target_agent.clone(),
            host: rex.host_name().to_string(),
            session_id: None,
            block_id: mr.woken_blocks.first().cloned(),
            label: Some(req.target_agent.clone()),
            attempts: 1,
            message: format!(
                "sent {} annotations via mailbox to {} recipient(s)",
                unresolved.len(),
                mr.resolved_recipients.len()
            ),
            delivered_text: Some(prompt.clone()),
        };
        (dr, Some(mr))
    } else {
        let dr = send_message(
            rex,
            cfg,
            &SendRequest {
                target: req.target_agent.clone(),
                message: prompt.clone(),
                session: req.session.clone(),
                host: rex.server().map(ToString::to_string),
                wait_approval_secs: 0,
                wait_typing_secs: default_wait_typing_secs(),
                force: false,
                timeout_secs: None,
            },
        )?;
        let mr = mail_send(
            rex,
            cfg,
            store,
            &MailSendRequest {
                to: dr
                    .block_id
                    .clone()
                    .unwrap_or_else(|| req.target_agent.clone()),
                subject: format!("Diff review batch ({} annotations)", unresolved.len()),
                body: prompt.clone(),
                msg_type: Some("status".to_string()),
                run_id: None,
                from_addr: Some("diff-review".to_string()),
                task_id: None,
                dispatch_id: None,
                wake: false,
            },
        )
        .ok();
        (dr, mr)
    };

    if req.resolve_after_send
        && matches!(
            delivery.status,
            DeliveryStatus::Delivered | DeliveryStatus::Queued
        )
    {
        for ann in &unresolved {
            let _ = diff_annotate_resolve(store, ann.id, true);
        }
    }

    Ok(DiffSendBatchResult {
        annotation_count: unresolved.len(),
        formatted_prompt: prompt,
        delivery,
        mail_result,
    })
}
