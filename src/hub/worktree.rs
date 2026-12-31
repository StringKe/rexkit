use crate::config::ApprovalConfig;
use crate::hub::discovery::discover_blocks;
use crate::hub::layout::{LayoutResult, SpawnRequest, spawn_conversation};
use crate::hub::store::HubStore;
use crate::rex_client::RexClient;
use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeCheckpoint {
    pub worktree_path: String,
    pub comment: String,
    pub card_status: String,
    pub updated_by: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeCreateRequest {
    pub repo: Option<PathBuf>,
    pub name: String,
    pub from_ref: Option<String>,
    pub agent: Option<String>,
    #[serde(default)]
    pub spawn_in_rex: bool,
    pub session: Option<String>,
    pub prompt: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeCreateResult {
    pub worktree_path: PathBuf,
    pub branch: String,
    pub copied_includes: Vec<String>,
    pub linked_shared: Vec<String>,
    pub spawned: Option<LayoutResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeInfo {
    pub path: String,
    pub branch: Option<String>,
    pub head_sha: Option<String>,
    pub is_main: bool,
    pub dirty_count: usize,
    pub active_blocks: Vec<String>,
    pub checkpoint: Option<WorktreeCheckpoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeCleanRequest {
    pub path: PathBuf,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub delete_branch: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeCleanResult {
    pub removed_path: String,
    pub deleted_branch: Option<String>,
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointSetRequest {
    pub path: Option<PathBuf>,
    pub comment: String,
    pub card_status: Option<String>,
    pub updated_by: Option<String>,
}

pub fn normalize_path_key(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn sanitize_worktree_slug(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else if ch == '/' || ch.is_whitespace() {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '.').to_string();
    if trimmed.is_empty() {
        "worktree".to_string()
    } else {
        trimmed
    }
}

fn git_stdout(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("failed to execute git {}", args.join(" ")))?;
    if !out.status.success() {
        return Err(anyhow!(
            "git {} failed ({}): {}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn find_git_toplevel(dir: &Path) -> Result<PathBuf> {
    let top = git_stdout(dir, &["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(top.trim()))
}

pub fn wt_create(rex: &RexClient, req: &WorktreeCreateRequest) -> Result<WorktreeCreateResult> {
    let repo_dir = match &req.repo {
        Some(p) => p.clone(),
        None => std::env::current_dir()?,
    };
    if !repo_dir.exists() {
        return Err(anyhow!("repo path does not exist: {}", repo_dir.display()));
    }
    let repo_root = find_git_toplevel(&repo_dir)?;
    let slug = sanitize_worktree_slug(&req.name);
    let wt_path = if Path::new(&req.name).is_absolute() {
        PathBuf::from(&req.name)
    } else {
        repo_root.join(".worktrees").join(&slug)
    };
    if let Some(parent) = wt_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let branch = if req.name.contains('/') && !Path::new(&req.name).is_absolute() {
        req.name.trim().to_string()
    } else {
        format!("wt/{slug}")
    };
    let from_ref = req
        .from_ref
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("HEAD");

    let wt_str = wt_path.to_string_lossy().into_owned();
    let branch_exists = Command::new("git")
        .arg("-C")
        .arg(&repo_root)
        .args(["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")])
        .stdin(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if branch_exists {
        git_stdout(&repo_root, &["worktree", "add", &wt_str, &branch])?;
    } else {
        git_stdout(
            &repo_root,
            &["worktree", "add", "-b", &branch, &wt_str, from_ref],
        )?;
    }

    let copied_includes = apply_worktree_includes(&repo_root, &wt_path)?;
    let linked_shared = apply_shared_directories(&repo_root, &wt_path)?;

    let spawned = if req.spawn_in_rex {
        let engine = req
            .agent
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "claude".to_string());
        let label = slug.clone();
        let res = spawn_conversation(
            rex,
            &SpawnRequest {
                label,
                cwd: wt_path.clone(),
                engine,
                session: req.session.clone(),
                host: rex.server().map(ToString::to_string),
                prompt: req.prompt.clone(),
                task_file: None,
                focus: false,
                resume: None,
            },
        )?;
        Some(res)
    } else {
        None
    };

    Ok(WorktreeCreateResult {
        worktree_path: fs::canonicalize(&wt_path).unwrap_or(wt_path),
        branch,
        copied_includes,
        linked_shared,
        spawned,
    })
}

/// Copy files matching `.worktreeinclude` (exact paths or simple globs) from main repo into new worktree.
pub fn apply_worktree_includes(repo_root: &Path, worktree_path: &Path) -> Result<Vec<String>> {
    let include_file = repo_root.join(".worktreeinclude");
    if !include_file.is_file() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(&include_file)?;
    let patterns: Vec<String> = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.trim_start_matches("./").to_string())
        .collect();
    if patterns.is_empty() {
        return Ok(Vec::new());
    }

    let mut copied = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for pat in &patterns {
        if !pat.contains('*') && !pat.contains('?') {
            let src = repo_root.join(pat);
            if src.exists() && seen.insert(pat.clone()) {
                let dst = worktree_path.join(pat);
                copy_path_recursive(&src, &dst)?;
                copied.push(pat.clone());
            }
        } else {
            let mut matched = Vec::new();
            collect_matching_paths(repo_root, repo_root, pat, 5, &mut matched);
            for rel in matched {
                if seen.insert(rel.clone()) {
                    let src = repo_root.join(&rel);
                    let dst = worktree_path.join(&rel);
                    copy_path_recursive(&src, &dst)?;
                    copied.push(rel);
                }
            }
        }
    }
    copied.sort();
    Ok(copied)
}

fn collect_matching_paths(
    root: &Path,
    dir: &Path,
    pattern: &str,
    max_depth: usize,
    out: &mut Vec<String>,
) {
    if max_depth == 0 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".git" || name_str == ".worktrees" || name_str == "target" || name_str == "node_modules" {
            continue;
        }
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if glob_match(pattern, &rel_str) || (!pattern.contains('/') && glob_match(pattern, &name_str)) {
            out.push(rel_str);
            continue;
        }
        if path.is_dir() {
            collect_matching_paths(root, &path, pattern, max_depth - 1, out);
        }
    }
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn copy_path_recursive(src: &Path, dst: &Path) -> Result<()> {
    if src.is_dir() {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let next_src = entry.path();
            let next_dst = dst.join(entry.file_name());
            copy_path_recursive(&next_src, &next_dst)?;
        }
    } else if src.is_file() {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(src, dst)?;
    }
    Ok(())
}

/// Symlink shared directories declared in `.rexkit-shared` or `orca.yaml` (`worktree.sharedDirectories`).
pub fn apply_shared_directories(repo_root: &Path, worktree_path: &Path) -> Result<Vec<String>> {
    let mut dirs_to_share = Vec::new();
    let rexkit_shared = repo_root.join(".rexkit-shared");
    if rexkit_shared.is_file()
        && let Ok(raw) = fs::read_to_string(&rexkit_shared)
    {
        for line in raw.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                dirs_to_share.push(trimmed.trim_start_matches("./").to_string());
            }
        }
    }

    let orca_yaml = repo_root.join("orca.yaml");
    if orca_yaml.is_file()
        && let Ok(raw) = fs::read_to_string(&orca_yaml)
    {
        dirs_to_share.extend(parse_orca_shared_dirs(&raw));
    }

    let mut linked = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for rel in dirs_to_share {
        if !seen.insert(rel.clone()) {
            continue;
        }
        let src = repo_root.join(&rel);
        let dst = worktree_path.join(&rel);
        if !src.exists() || dst.exists() || dst.symlink_metadata().is_ok() {
            continue;
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&src, &dst)?;
            linked.push(rel);
        }
    }
    Ok(linked)
}

fn parse_orca_shared_dirs(yaml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_shared = false;
    let mut shared_indent: usize = 0;

    for line in yaml.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if trimmed.starts_with("sharedDirectories:") {
            in_shared = true;
            shared_indent = indent;
            if let Some(inline) = trimmed.strip_prefix("sharedDirectories:").map(str::trim)
                && inline.starts_with('[')
                && inline.ends_with(']')
            {
                for item in inline[1..inline.len() - 1].split(',') {
                    let clean = item.trim().trim_matches(|c| c == '"' || c == '\'');
                    if !clean.is_empty() {
                        out.push(clean.to_string());
                    }
                }
                in_shared = false;
            }
            continue;
        }
        if in_shared {
            if indent <= shared_indent && !trimmed.starts_with('-') {
                in_shared = false;
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix('-') {
                let clean = rest.trim().trim_matches(|c| c == '"' || c == '\'');
                if !clean.is_empty() {
                    out.push(clean.to_string());
                }
            }
        }
    }
    out
}

pub fn wt_list(rex: &RexClient, store: &HubStore, repo: Option<&Path>) -> Result<Vec<WorktreeInfo>> {
    let base_dir = match repo {
        Some(p) => p.to_path_buf(),
        None => std::env::current_dir()?,
    };
    let repo_root = find_git_toplevel(&base_dir)?;
    let porcelain = git_stdout(&repo_root, &["worktree", "list", "--porcelain"])?;

    let active_blocks_all = discover_blocks(rex, None, &ApprovalConfig::default()).unwrap_or_default();
    let checkpoints = list_all_checkpoints(store).unwrap_or_default();

    let mut entries = Vec::new();
    let mut cur_path: Option<String> = None;
    let mut cur_head: Option<String> = None;
    let mut cur_branch: Option<String> = None;
    let mut idx = 0usize;

    let flush = |entries: &mut Vec<WorktreeInfo>,
                 cur_path: &mut Option<String>,
                 cur_head: &mut Option<String>,
                 cur_branch: &mut Option<String>,
                 idx: &mut usize| {
        if let Some(p) = cur_path.take() {
            let canonical = normalize_path_key(Path::new(&p));
            let dirty_count = Command::new("git")
                .args(["-C", &p, "status", "--porcelain"])
                .stdin(Stdio::null())
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .lines()
                        .filter(|l| !l.trim().is_empty())
                        .count()
                })
                .unwrap_or(0);

            let active_blocks: Vec<String> = active_blocks_all
                .iter()
                .filter(|c| {
                    c.cwd
                        .as_deref()
                        .map(|cwd| {
                            let cc = normalize_path_key(Path::new(cwd));
                            cc == canonical || cc.starts_with(&format!("{canonical}/"))
                        })
                        .unwrap_or(false)
                })
                .map(|c| c.label.clone())
                .collect();

            let checkpoint = checkpoints.get(&canonical).cloned();
            entries.push(WorktreeInfo {
                path: canonical,
                branch: cur_branch.take(),
                head_sha: cur_head.take(),
                is_main: *idx == 0,
                dirty_count,
                active_blocks,
                checkpoint,
            });
            *idx += 1;
        }
    };

    for line in porcelain.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            flush(&mut entries, &mut cur_path, &mut cur_head, &mut cur_branch, &mut idx);
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("worktree ") {
            cur_path = Some(rest.trim().to_string());
        } else if let Some(rest) = trimmed.strip_prefix("HEAD ") {
            let sha = rest.trim();
            cur_head = Some(sha.chars().take(8).collect());
        } else if let Some(rest) = trimmed.strip_prefix("branch ") {
            cur_branch = Some(
                rest.trim()
                    .strip_prefix("refs/heads/")
                    .unwrap_or(rest.trim())
                    .to_string(),
            );
        }
    }
    flush(&mut entries, &mut cur_path, &mut cur_head, &mut cur_branch, &mut idx);

    Ok(entries)
}

pub fn wt_clean(store: &HubStore, req: &WorktreeCleanRequest) -> Result<WorktreeCleanResult> {
    let canonical = normalize_path_key(&req.path);
    let branch = Command::new("git")
        .args(["-C", &canonical, "branch", "--show-current"])
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|b| !b.is_empty());

    let common_dir = git_stdout(Path::new(&canonical), &["rev-parse", "--git-common-dir"])?;
    let common_path = {
        let p = PathBuf::from(common_dir.trim());
        if p.is_absolute() {
            p
        } else {
            Path::new(&canonical).join(p)
        }
    };
    let main_repo = fs::canonicalize(&common_path)
        .unwrap_or(common_path)
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| anyhow!("cannot determine main repository for {}", req.path.display()))?;

    let mut args = vec!["worktree", "remove"];
    if req.force {
        args.push("--force");
    }
    args.push(&canonical);
    git_stdout(&main_repo, &args)?;

    let mut deleted_branch = None;
    if req.delete_branch
        && let Some(ref br) = branch
    {
        let flag = if req.force { "-D" } else { "-d" };
        if git_stdout(&main_repo, &["branch", flag, br]).is_ok() {
            deleted_branch = Some(br.clone());
        }
    }

    let _ = store.conn().execute(
        "DELETE FROM worktree_checkpoints WHERE worktree_path = ?1",
        params![canonical],
    );

    Ok(WorktreeCleanResult {
        removed_path: canonical,
        deleted_branch,
        ok: true,
    })
}

pub fn checkpoint_set(store: &HubStore, req: &CheckpointSetRequest) -> Result<WorktreeCheckpoint> {
    if req.comment.trim().is_empty() {
        return Err(anyhow!("checkpoint comment cannot be empty"));
    }
    let path = match &req.path {
        Some(p) => p.clone(),
        None => std::env::current_dir()?,
    };
    let canonical = normalize_path_key(&path);
    let card_status = req
        .card_status
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "in-progress".to_string());
    if !matches!(
        card_status.as_str(),
        "todo" | "in-progress" | "in-review" | "completed"
    ) {
        return Err(anyhow!(
            "invalid checkpoint card_status `{card_status}`; expected todo|in-progress|in-review|completed"
        ));
    }

    let now = Utc::now().to_rfc3339();
    store.conn().execute(
        "INSERT INTO worktree_checkpoints (worktree_path, comment, card_status, updated_by, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(worktree_path) DO UPDATE SET
             comment = excluded.comment,
             card_status = excluded.card_status,
             updated_by = excluded.updated_by,
             updated_at = excluded.updated_at",
        params![canonical, req.comment.trim(), card_status, req.updated_by, now],
    )?;

    Ok(WorktreeCheckpoint {
        worktree_path: canonical,
        comment: req.comment.trim().to_string(),
        card_status,
        updated_by: req.updated_by.clone(),
        updated_at: now,
    })
}

pub fn checkpoint_get(store: &HubStore, path: &Path) -> Result<Option<WorktreeCheckpoint>> {
    let canonical = normalize_path_key(path);
    store
        .conn()
        .query_row(
            "SELECT worktree_path, comment, card_status, updated_by, updated_at
             FROM worktree_checkpoints WHERE worktree_path = ?1",
            params![canonical],
            |row| {
                Ok(WorktreeCheckpoint {
                    worktree_path: row.get(0)?,
                    comment: row.get(1)?,
                    card_status: row.get(2)?,
                    updated_by: row.get(3)?,
                    updated_at: row.get(4)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
}

pub fn list_all_checkpoints(store: &HubStore) -> Result<HashMap<String, WorktreeCheckpoint>> {
    let mut stmt = store.conn().prepare(
        "SELECT worktree_path, comment, card_status, updated_by, updated_at
         FROM worktree_checkpoints",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(WorktreeCheckpoint {
            worktree_path: row.get(0)?,
            comment: row.get(1)?,
            card_status: row.get(2)?,
            updated_by: row.get(3)?,
            updated_at: row.get(4)?,
        })
    })?;
    let mut map = HashMap::new();
    for row in rows {
        let cp = row?;
        map.insert(cp.worktree_path.clone(), cp);
    }
    Ok(map)
}
