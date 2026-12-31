use crate::config::ApprovalConfig;
use crate::hub::delivery::{detect_self_label, resolve_target_block};
use crate::hub::discovery::{Engine, discover_blocks};
use crate::rex_client::{FlatBlock, RexClient};
use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnRequest {
    pub label: String,
    pub cwd: PathBuf,
    pub engine: String,
    pub session: Option<String>,
    /// Optional target Rex host (`None` or `"local"` = local host; e.g. `"devbox-nl"`).
    #[serde(default)]
    pub host: Option<String>,
    pub prompt: Option<String>,
    pub task_file: Option<PathBuf>,
    #[serde(default)]
    pub focus: bool,
    /// 恢复已有引擎会话，填该会话 ID。
    #[serde(default)]
    pub resume: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestartRequest {
    pub target: String,
    pub session: Option<String>,
    pub engine: Option<String>,
    pub cwd: Option<PathBuf>,
    pub prompt: Option<String>,
    pub task_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloseRequest {
    pub target: String,
    pub session: Option<String>,
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupRequest {
    pub targets: Vec<String>,
    pub label: Option<String>,
    pub session: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UngroupRequest {
    pub target: String,
    pub session: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegroupRequest {
    pub targets: Vec<String>,
    pub label: Option<String>,
    pub session: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SortTabsRequest {
    /// Optional prioritized list of tab label prefixes or exact names.
    /// Tabs not listed are sorted after pinned tabs by live engine (`claude`, `agy`, `codex`, `opencode`, `shell`, `other`), then label.
    #[serde(default)]
    pub order: Vec<String>,
    pub session: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SortedTabEntry {
    pub index: usize,
    pub window_id: String,
    pub window_label: String,
    pub engine: Engine,
    pub rank: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SortTabsResult {
    pub session_id: String,
    pub order: Vec<SortedTabEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FocusRequest {
    pub target: String,
    pub session: Option<String>,
    /// Optional target Rex host (`None` or `"local"` = local host; e.g. `"devbox-nl"`).
    #[serde(default)]
    pub host: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupSpec {
    pub name: String,
    pub members: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayoutResult {
    pub ok: bool,
    #[serde(default = "crate::rex_client::default_local_host")]
    pub host: String,
    pub session_id: String,
    pub window_id: Option<String>,
    pub block_id: Option<String>,
    pub label: String,
    pub message: String,
}

fn run_rex(rex: &RexClient, args: &[&str]) -> Result<String> {
    rex.run_raw(args)
}

fn resolve_session_id(rex: &RexClient, session: Option<&str>) -> Result<String> {
    if let Some(s) = session {
        let s = s.trim();
        if !s.is_empty() {
            if let Ok(sessions) = rex.list_sessions()
                && let Some(found) = sessions
                    .into_iter()
                    .find(|x| x.session_id == s || x.label == s)
            {
                return Ok(found.session_id);
            }
            return Ok(s.to_string());
        }
    }
    rex.whoami()?
        .session_id
        .ok_or_else(|| anyhow!("no active rex session; pass --session explicitly"))
}

/// Ensure workspace is trusted in `~/.gemini/antigravity-cli/settings.json` so `agy` does not stall on trust prompt.
pub fn ensure_agy_trusted(cwd: &Path) -> Result<()> {
    let settings_path = std::env::var_os("AGY_SETTINGS")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".gemini")
                .join("antigravity-cli")
                .join("settings.json")
        });
    if !settings_path.is_file() {
        return Ok(());
    }
    let canonical = fs::canonicalize(cwd)
        .unwrap_or_else(|_| cwd.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let raw = fs::read_to_string(&settings_path)?;
    let mut val: Value = serde_json::from_str(&raw)?;
    let arr = val
        .as_object_mut()
        .ok_or_else(|| anyhow!("agy settings.json is not a JSON object"))?
        .entry("trustedWorkspaces")
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| anyhow!("trustedWorkspaces is not a JSON array"))?;
    if arr.iter().any(|v| v.as_str() == Some(&canonical)) {
        return Ok(());
    }
    arr.push(Value::String(canonical));
    let tmp = settings_path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_string_pretty(&val)?)?;
    fs::rename(&tmp, &settings_path)?;
    Ok(())
}

/// Ensure workspace is trusted in `~/.codex/config.toml` so `codex` does not stall on trust prompt.
pub fn ensure_codex_trusted(cwd: &Path) -> Result<()> {
    let config_path = std::env::var_os("CODEX_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".codex")
                .join("config.toml")
        });
    if !config_path.is_file() {
        return Ok(());
    }
    let canonical = fs::canonicalize(cwd)
        .unwrap_or_else(|_| cwd.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let header = format!("[projects.\"{canonical}\"]");
    let raw = fs::read_to_string(&config_path)?;
    if raw.contains(&header) {
        return Ok(());
    }
    let mut updated = raw;
    if !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(&format!("\n{header}\ntrust_level = \"trusted\"\n"));
    let tmp = config_path.with_extension("toml.tmp");
    fs::write(&tmp, updated)?;
    fs::rename(&tmp, &config_path)?;
    Ok(())
}

pub fn build_handoff_prompt(engine: Engine, handoff_file: &Path, from_label: &str) -> String {
    let base = format!(
        "读 {} 并照做；这是全新会话。全程用简体中文，日期写绝对日期、时刻带时区。不要执行 rex session rename、rex window rename、rex block rename。",
        handoff_file.display()
    );
    let report = format!(
        "完成或需要回报时，执行 `rexkit hub tell \"{from_label}\" \"<一句话结果>\"`（或调用 MCP 工具 `hub_send`）回报给「{from_label}」；回报写明 commit 号、改动范围、验证命令与结果，长内容写进文件只给路径。"
    );
    match engine {
        Engine::Agy | Engine::Codex => {
            format!("{base} 只做开发、重构、研究与本地验证，不部署、不动生产数据。{report}")
        }
        _ => format!("{base} {report}"),
    }
}

pub(super) fn engine_command(engine: Engine, enabled: bool) -> Vec<String> {
    if !engine.is_ai_agent() { return Vec::new(); }
    let mut args=vec![engine.as_str().to_string()];
    if enabled {
        let flags:&[&str]=match engine {
            Engine::Claude=>&["--dangerously-skip-permissions","--allow-dangerously-skip-permissions"],
            Engine::Codex=>&["--dangerously-bypass-approvals-and-sandbox"],
            Engine::Agy=>&["--dangerously-skip-permissions"],
            Engine::Opencode=>&["--auto"],
            Engine::Grok=>&["--always-approve"],
            _ => &[],
        };
        args.extend(flags.iter().map(|v|v.to_string()));
    }
    args
}

pub fn build_spawn_command(
    engine: Engine,
    label: &str,
    cwd: &Path,
    prompt: Option<&str>,
    dangerously_skip_permissions: bool,
    extra_args: &[String],
) -> Vec<String> {
    let mut cmd = engine_command(engine,dangerously_skip_permissions);
    match engine {
        Engine::Claude => {
            cmd.push("-n".to_string());
            cmd.push(label.to_string());
            cmd.extend(extra_args.iter().cloned());
            if let Some(p) = prompt {
                cmd.push(p.to_string());
            }
        }
        Engine::Agy => {
            cmd.extend(extra_args.iter().cloned());
            if let Some(p) = prompt {
                cmd.push("-i".to_string());
                cmd.push(p.to_string());
            }
        }
        Engine::Codex => {
            cmd.push("-C".to_string());
            cmd.push(cwd.to_string_lossy().into_owned());
            cmd.extend(extra_args.iter().cloned());
            if let Some(p) = prompt {
                cmd.push(p.to_string());
            }
        }
        Engine::Opencode | Engine::Grok => {
            cmd.extend(extra_args.iter().cloned());
            if let Some(p) = prompt {
                if engine == Engine::Opencode {
                    cmd.push("--prompt".into());
                }
                cmd.push(p.to_string());
            }
        }
        Engine::Shell | Engine::Other => {
            cmd.extend(extra_args.iter().cloned());
        }
    }
    cmd
}

pub fn spawn_conversation(rex: &RexClient, req: &SpawnRequest) -> Result<LayoutResult> {
    if !rex.is_remote() {
        if !req.cwd.is_dir() {
            return Err(anyhow!(
                "spawn cwd does not exist or is not a directory: {}",
                req.cwd.display()
            ));
        }
        if let Some(ref tf) = req.task_file
            && !tf.is_file()
        {
            return Err(anyhow!("task/handoff file does not exist: {}", tf.display()));
        }
    }

    let engine = Engine::from_str(&req.engine)?;
    let sid = resolve_session_id(rex, req.session.as_deref())?;
    let from_label = detect_self_label(rex).unwrap_or_else(|| "coordinator".to_string());

    let effective_prompt = match (&req.prompt, &req.task_file) {
        (Some(p), _) if !p.trim().is_empty() => Some(p.clone()),
        (_, Some(tf)) => Some(build_handoff_prompt(engine, tf, &from_label)),
        _ => None,
    };

    let resume = match &req.resume {
        Some(id) => {
            let id = id.trim();
            if id.is_empty() || id.starts_with('-') || !super::scope::valid_id(id) {
                return Err(anyhow!("要恢复的会话 ID 无效"));
            }
            match engine {
                Engine::Claude | Engine::Agy => vec!["--resume".to_string(), id.to_string()],
                Engine::Codex => vec!["resume".to_string(), id.to_string()],
                other => return Err(anyhow!("{other} 不支持恢复指定会话")),
            }
        }
        None => Vec::new(),
    };
    let cmd = build_spawn_command(
        engine,
        &req.label,
        &req.cwd,
        effective_prompt.as_deref(),
        crate::config::Config::load()?.hub.skip_permission_prompts,
        &resume,
    );
    let warning = if rex.is_remote() {
        None
    } else {
        super::trust::before_launch(engine, &req.cwd)
    };

    let cwd_str = req.cwd.to_string_lossy().into_owned();
    let focus_arg = format!("--focus={}", req.focus);
    let mut args: Vec<String> = vec![
        "window".into(),
        "new".into(),
        "-s".into(),
        sid.clone(),
        req.label.clone(),
        "-c".into(),
        cwd_str,
        focus_arg,
        "--json".into(),
    ];
    if !cmd.is_empty() {
        args.push("--".into());
        args.extend(cmd);
    }

    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let stdout = run_rex(rex, &arg_refs)?;
    let (window_id, block_id) = parse_new_window_ids(&stdout);

    if let Some(ref bid) = block_id {
        let _ = run_rex(rex, &["block", "rename", "-s", &sid, bid, &req.label]);
    }

    Ok(LayoutResult {
        ok: true,
        host: rex.host_name().to_string(),
        session_id: sid,
        window_id,
        block_id,
        label: req.label.clone(),
        message: match warning {
            Some(w) => format!("spawned {engine} conversation `{}`。{w}", req.label),
            None => format!("spawned {engine} conversation `{}`", req.label),
        },
    })
}

fn parse_new_window_ids(stdout: &str) -> (Option<String>, Option<String>) {
    if let Ok(v) = serde_json::from_str::<Value>(stdout) {
        let wid = v
            .get("window_id")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let bid = v
            .get("block_ids")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .or_else(|| v.get("block_id").and_then(Value::as_str))
            .map(ToString::to_string);
        if wid.is_some() || bid.is_some() {
            return (wid, bid);
        }
    }
    let bid = stdout
        .split(|c: char| c.is_whitespace() || matches!(c, '"' | ',' | ']' | '}'))
        .find(|tok| tok.starts_with("block:"))
        .map(ToString::to_string);
    let wid = stdout
        .split(|c: char| c.is_whitespace() || matches!(c, '"' | ',' | ']' | '}'))
        .find(|tok| tok.starts_with("window:"))
        .map(ToString::to_string);
    (wid, bid)
}

pub fn restart_conversation(rex: &RexClient, req: &RestartRequest) -> Result<LayoutResult> {
    let existing = resolve_target_block(rex, &req.target, req.session.as_deref())?;
    let mut detected_engine = req
        .engine
        .as_deref()
        .map(Engine::from_str)
        .transpose()?;
    let mut detected_cwd = req.cwd.clone();
    let mut target_label = req.target.clone();
    let mut target_session = req.session.clone();

    if let Some(ref old) = existing {
        target_session = Some(old.session_id.clone());
        if !old.block_label.is_empty() {
            target_label = old.block_label.clone();
        }
        if detected_engine.is_none() || detected_cwd.is_none() {
            if let Ok(discovered) = discover_blocks(rex, Some(&old.session_id), &ApprovalConfig::default())
                && let Some(d) = discovered
                    .into_iter()
                    .find(|d| d.block_id == old.block_id)
            {
                if detected_engine.is_none() {
                    detected_engine = Some(d.engine);
                }
                if detected_cwd.is_none()
                    && let Some(c) = d.cwd
                {
                    detected_cwd = Some(PathBuf::from(c));
                }
            }
        }
        target_label.push_str("-候选");
    }

    let engine = detected_engine.unwrap_or(Engine::Claude);
    let cwd = detected_cwd
        .or_else(|| std::env::current_dir().ok())
        .ok_or_else(|| anyhow!("cannot determine cwd for restart; pass --cwd"))?;

    let spawn_req = SpawnRequest {
        label: target_label,
        cwd,
        engine: engine.as_str().to_string(),
        session: target_session,
        host: rex.server().map(ToString::to_string),
        prompt: req.prompt.clone(),
        task_file: req.task_file.clone(),
        focus: false,
        resume: None,
    };
    spawn_conversation(rex, &spawn_req)
}

pub fn close_conversation(rex: &RexClient, req: &CloseRequest) -> Result<LayoutResult> {
    let Some(block) = resolve_target_block(rex, &req.target, req.session.as_deref())? else {
        return Err(anyhow!("conversation not found: `{}`", req.target));
    };

    if !req.force {
        if let Ok(discovered) = discover_blocks(rex, Some(&block.session_id), &ApprovalConfig::default())
            && let Some(d) = discovered
                .into_iter()
                .find(|d| d.block_id == block.block_id)
            && d.state == crate::hub::discovery::ConversationState::AwaitingApproval
        {
            return Err(anyhow!(
                "conversation `{}` is awaiting approval; pass --force to close anyway",
                d.label
            ));
        }
    }

    run_rex(
        rex,
        &["block", "close", "-s", &block.session_id, &block.block_id],
    )?;

    let label = if block.block_label.is_empty() {
        block.window_label
    } else {
        block.block_label
    };
    Ok(LayoutResult {
        ok: true,
        host: rex.host_name().to_string(),
        session_id: block.session_id,
        window_id: Some(block.window_id),
        block_id: Some(block.block_id),
        label: label.clone(),
        message: format!("closed `{label}`"),
    })
}

/// Arrange 2+ conversations side-by-side into a balanced two-column tab (ported from `group.sh`).
pub fn group_conversations(rex: &RexClient, req: &GroupRequest) -> Result<LayoutResult> {
    if req.targets.len() < 2 {
        return Err(anyhow!("group requires at least 2 target conversations"));
    }
    let sid = resolve_session_id(rex, req.session.as_deref())?;
    let mut blocks: Vec<FlatBlock> = Vec::with_capacity(req.targets.len());
    for t in &req.targets {
        let blk = resolve_target_block(rex, t, Some(&sid))?
            .ok_or_else(|| anyhow!("conversation not found in session `{sid}`: `{t}`"))?;
        blocks.push(blk);
    }

    let group_name = req
        .label
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            blocks
                .iter()
                .take(2)
                .map(|b| {
                    if b.block_label.is_empty() {
                        b.window_label.as_str()
                    } else {
                        b.block_label.as_str()
                    }
                })
                .collect::<Vec<_>>()
                .join("+")
        });

    let mut left = Vec::new();
    let mut right = Vec::new();
    for (idx, b) in blocks.iter().enumerate() {
        if idx % 2 == 0 {
            left.push(b.block_id.as_str());
        } else {
            right.push(b.block_id.as_str());
        }
    }

    // Place right[0] to the right of left[0] at 50%
    run_rex(
        rex,
        &["move", "-s", &sid, right[0], "right", left[0], "--ratio", "50"],
    )?;

    stack_column(rex, &sid, &left)?;
    stack_column(rex, &sid, &right)?;

    let target_window = blocks[0].window_id.clone();
    run_rex(
        rex,
        &["window", "rename", "-s", &sid, &target_window, &group_name],
    )?;

    Ok(LayoutResult {
        ok: true,
        host: rex.host_name().to_string(),
        session_id: sid,
        window_id: Some(target_window),
        block_id: Some(blocks[0].block_id.clone()),
        label: group_name.clone(),
        message: format!("grouped {} conversations into `{group_name}`", blocks.len()),
    })
}

fn stack_column(rex: &RexClient, sid: &str, col: &[&str]) -> Result<()> {
    let k = col.len();
    for i in 1..k {
        let ratio = ((k - i) * 100) / (k - i + 1);
        let ratio_str = ratio.to_string();
        run_rex(
            rex,
            &[
                "move",
                "-s",
                sid,
                col[i],
                "below",
                col[i - 1],
                "--ratio",
                &ratio_str,
            ],
        )?;
    }
    Ok(())
}

/// Split a grouped window back into one tab per conversation (ported from `ungroup.sh`).
/// `req.target` may be a window label, window_id, or any member block's label/block_id.
pub fn ungroup_window(rex: &RexClient, req: &UngroupRequest) -> Result<LayoutResult> {
    let sid = resolve_session_id(rex, req.session.as_deref())?;
    let all_blocks = rex.list_all_blocks()?;

    // Resolve window_id either directly by window_label/window_id or via a member block
    let target_window_id = all_blocks
        .iter()
        .find(|b| {
            b.session_id == sid
                && (b.window_label == req.target
                    || b.window_id == req.target
                    || b.block_label == req.target
                    || b.block_id == req.target)
        })
        .map(|b| b.window_id.clone())
        .ok_or_else(|| anyhow!("grouped tab `{}` not found in session `{sid}`", req.target))?;

    let members: Vec<FlatBlock> = all_blocks
        .into_iter()
        .filter(|b| b.session_id == sid && b.window_id == target_window_id)
        .collect();
    if members.len() <= 1 {
        return Ok(LayoutResult {
            ok: true,
            host: rex.host_name().to_string(),
            session_id: sid,
            window_id: Some(target_window_id),
            block_id: members.first().map(|m| m.block_id.clone()),
            label: req.target.clone(),
            message: format!("`{}` already has a single pane", req.target),
        });
    }

    let first = &members[0];
    let keep_label = if first.block_label.is_empty() {
        first.window_label.clone()
    } else {
        first.block_label.clone()
    };

    for m in members.iter().skip(1) {
        let label = if m.block_label.is_empty() {
            m.block_id.clone()
        } else {
            m.block_label.clone()
        };
        let out = run_rex(
            rex,
            &["window", "new", "-s", &sid, &label, "--focus=false", "--json"],
        )?;
        let (_, tmp_bid) = parse_new_window_ids(&out);
        let tmp_bid =
            tmp_bid.ok_or_else(|| anyhow!("failed to extract temp block id for `{label}`"))?;
        run_rex(rex, &["move", "-s", &sid, &m.block_id, "right", &tmp_bid])?;
        run_rex(rex, &["block", "close", "-s", &sid, &tmp_bid])?;
    }

    run_rex(
        rex,
        &["window", "rename", "-s", &sid, &first.window_id, &keep_label],
    )?;

    Ok(LayoutResult {
        ok: true,
        host: rex.host_name().to_string(),
        session_id: sid,
        window_id: Some(first.window_id.clone()),
        block_id: Some(first.block_id.clone()),
        label: req.target.clone(),
        message: format!(
            "ungrouped `{}` into {} separate tabs",
            req.target,
            members.len()
        ),
    })
}

/// Dissolve any existing groups containing `targets` and re-group them cleanly into one tab.
pub fn regroup_conversations(rex: &RexClient, req: &RegroupRequest) -> Result<LayoutResult> {
    if req.targets.len() < 2 {
        return Err(anyhow!("regroup requires at least 2 target conversations"));
    }
    let sid = resolve_session_id(rex, req.session.as_deref())?;
    let all_blocks = rex.list_all_blocks()?;

    // Ungroup any multi-pane window that currently holds one of the targets
    let mut windows_to_split: HashSet<String> = HashSet::new();
    let mut win_counts: HashMap<String, usize> = HashMap::new();
    for b in &all_blocks {
        if b.session_id == sid {
            *win_counts.entry(b.window_id.clone()).or_insert(0) += 1;
        }
    }
    for t in &req.targets {
        if let Some(b) = all_blocks
            .iter()
            .find(|b| b.session_id == sid && (b.block_label == *t || b.block_id == *t))
            && win_counts.get(&b.window_id).copied().unwrap_or(0) > 1
        {
            windows_to_split.insert(b.window_id.clone());
        }
    }
    for wid in windows_to_split {
        let _ = ungroup_window(
            rex,
            &UngroupRequest {
                target: wid,
                session: Some(sid.clone()),
            },
        );
    }

    group_conversations(
        rex,
        &GroupRequest {
            targets: req.targets.clone(),
            label: req.label.clone(),
            session: Some(sid),
        },
    )
}

pub fn parse_groups_file(path: &Path) -> Result<Vec<GroupSpec>> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read groups file: {}", path.display()))?;
    let trimmed = raw.trim();
    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        if let Ok(specs) = serde_json::from_str::<Vec<GroupSpec>>(trimmed) {
            return Ok(specs);
        }
        #[derive(Deserialize)]
        struct Wrapper {
            groups: Vec<GroupSpec>,
        }
        if let Ok(w) = serde_json::from_str::<Wrapper>(trimmed) {
            return Ok(w.groups);
        }
    }
    let mut out = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((name, members_str)) = line.split_once('|') {
            let name = name.trim().to_string();
            let members: Vec<String> = members_str
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect();
            if !name.is_empty() && !members.is_empty() {
                out.push(GroupSpec { name, members });
            }
        }
    }
    Ok(out)
}

/// Sort tabs in a session: explicit `order` prefixes/names first (or coordinator tabs by default),
/// then by live-detected engine (`claude`, `agy`, `codex`, `opencode`, `shell`, `other`), then label.
pub fn sort_tabs(rex: &RexClient, req: &SortTabsRequest) -> Result<SortTabsResult> {
    let sid = resolve_session_id(rex, req.session.as_deref())?;
    let discovered = discover_blocks(rex, Some(&sid), &ApprovalConfig::default())?;

    let default_pinned = ["coordinator", "hub", "总控"];

    // Deduplicate windows, preserving the highest-priority rank & engine
    let mut windows: HashMap<String, (String, Engine, usize, u8)> = HashMap::new();
    for s in &discovered {
        let explicit_pos = if !req.order.is_empty() {
            req.order.iter().position(|pat| {
                s.window_label == *pat
                    || s.label == *pat
                    || s.window_label.starts_with(pat.as_str())
                    || s.label.starts_with(pat.as_str())
            })
        } else {
            default_pinned
                .iter()
                .position(|&p| s.window_label == p || s.label == p)
        };

        let (pin_bucket, engine_rank) = match explicit_pos {
            Some(pos) => (pos, 0u8),
            None => (usize::MAX, s.engine.sort_rank()),
        };

        windows
            .entry(s.window_id.clone())
            .and_modify(|entry| {
                if (pin_bucket, engine_rank) < (entry.2, entry.3) {
                    entry.1 = s.engine;
                    entry.2 = pin_bucket;
                    entry.3 = engine_rank;
                }
            })
            .or_insert_with(|| (s.window_label.clone(), s.engine, pin_bucket, engine_rank));
    }

    let mut list: Vec<(String, String, Engine, usize, u8)> = windows
        .into_iter()
        .map(|(wid, (wlabel, eng, pin, erank))| (wid, wlabel, eng, pin, erank))
        .collect();
    list.sort_by(|a, b| {
        a.3.cmp(&b.3)
            .then_with(|| a.4.cmp(&b.4))
            .then_with(|| a.1.cmp(&b.1))
    });

    let mut order = Vec::with_capacity(list.len());
    for (idx, (wid, wlabel, eng, _pin, erank)) in list.into_iter().enumerate() {
        let one_based = idx + 1;
        let idx_str = one_based.to_string();
        run_rex(
            rex,
            &["window", "move", "-s", &sid, &wid, "--index", &idx_str],
        )?;
        order.push(SortedTabEntry {
            index: one_based,
            window_id: wid,
            window_label: wlabel,
            engine: eng,
            rank: erank,
        });
    }

    Ok(SortTabsResult {
        session_id: sid,
        order,
    })
}

pub fn focus_conversation(rex: &RexClient, req: &FocusRequest) -> Result<LayoutResult> {
    let block = resolve_target_block(rex, &req.target, req.session.as_deref())?
        .ok_or_else(|| anyhow!("conversation not found: `{}`", req.target))?;
    rex.focus_block(&block.session_id, &block.block_id)?;
    let label = if block.block_label.is_empty() {
        block.window_label
    } else {
        block.block_label
    };
    Ok(LayoutResult {
        ok: true,
        host: rex.host_name().to_string(),
        session_id: block.session_id,
        window_id: Some(block.window_id),
        block_id: Some(block.block_id),
        label: label.clone(),
        message: format!("focused `{label}`"),
    })
}
