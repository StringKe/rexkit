use crate::hub::discovery::{ConversationSummary, Engine, detect_engine_from_signals};
use crate::hub::scope_file::{self, ScopeIssue};
use crate::hub::sessions::{EngineLogRoots, encode_claude_project_dir};
use crate::rex_client::{FlatBlock, ResumeRecord, RexClient, TerminalProcess};
use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug)]
pub(super) struct ScopeFile {
    allow: Vec<Binding>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    pub(super) session_id: String,
    pub(super) block_id: String,
    pub(super) engine: Engine,
    pub(super) pid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) process_started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) engine_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) session_file: Option<PathBuf>,
}

#[derive(Debug)]
pub struct Scope(Option<ScopeFile>, Vec<ScopeIssue>);

pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-:.".contains(&c))
        && id != "."
        && id != ".."
}

pub(super) fn valid_path(path: &Path) -> bool {
    path.is_absolute() && !path.components().any(|c| matches!(c, Component::ParentDir))
}

impl Scope {
    pub fn load() -> Result<Self> {
        let override_path = std::env::var_os("REXKIT_SCOPE_FILE");
        let path = scope_file::path()?;
        ensure!(valid_path(&path), "REXKIT_SCOPE_FILE 必须是绝对路径");
        let missing = match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if override_path.is_none() && !path.with_extension("required").try_exists()? {
                    return Ok(Self(None, Vec::new()));
                }
                true
            }
            Err(e) => return Err(e).context("无法访问 RexKit 纳管配置"),
            Ok(meta) => {
                ensure!(meta.is_file(), "RexKit 纳管配置必须是普通文件");
                false
            }
        };
        let raw = if missing {
            None
        } else {
            Some(fs::read(&path).context("无法读取 RexKit 纳管配置")?)
        };
        let resolved = scope_file::resolve(&path, raw.as_deref())?;
        if let Some(raw) = raw.filter(|_| resolved.issues.is_empty()) {
            scope_file::remember(&path, &raw);
        }
        Ok(Self(
            Some(ScopeFile {
                allow: resolved.allow.into_iter().map(|(_, b)| b).collect(),
            }),
            resolved.issues,
        ))
    }

    /// 严格解析一份完整配置，任何一条不合格都返回带条目与字段位置的错误。
    pub fn parse_json(raw: &[u8]) -> Result<Self> {
        let resolved = scope_file::resolve_with(raw, &[]).map_err(|i| anyhow!("{i}"))?;
        if let Some(issue) = resolved.issues.first() {
            return Err(anyhow!("{issue}"));
        }
        Ok(Self(
            Some(ScopeFile {
                allow: resolved.allow.into_iter().map(|(_, b)| b).collect(),
            }),
            Vec::new(),
        ))
    }

    /// 已被隔离或回退处理的配置问题。为空表示文件完全有效。
    pub fn issues(&self) -> &[ScopeIssue] {
        &self.1
    }

    pub fn is_restricted(&self) -> bool {
        self.0.is_some()
    }

    pub(super) fn len(&self) -> usize {
        self.0.as_ref().map_or(0, |p| p.allow.len())
    }

    fn binding(&self, sid: &str, bid: &str) -> Option<&Binding> {
        self.0
            .as_ref()?
            .allow
            .iter()
            .find(|b| b.session_id == sid && b.block_id == bid)
    }

    pub fn allows(&self, session_id: &str, block_id: &str) -> bool {
        !self.is_restricted() || self.binding(session_id, block_id).is_some()
    }

    pub(super) fn verify_actor(&self, block_id: &str) -> Result<()> {
        let Some(policy) = &self.0 else { return Ok(()) };
        let b = policy
            .allow
            .iter()
            .find(|b| b.block_id == block_id)
            .context("当前窗格不在纳管范围")?;
        self.verify(&RexClient::new(), &b.session_id, block_id)
    }

    pub(super) fn source_key(&self, consumer: &str, conv: &ConversationSummary) -> String {
        let binding = self.binding(&conv.session_id, &conv.block_id);
        let target = binding.map_or(&conv.session_id, |b| &b.block_id);
        let source = binding
            .and_then(|b| b.engine_session_id.as_deref())
            .or(conv.session_file.as_deref())
            .unwrap_or(&conv.block_id);
        serde_json::json!([consumer, target, conv.engine, source]).to_string()
    }

    pub fn verify(&self, rex: &RexClient, session_id: &str, block_id: &str) -> Result<()> {
        if !self.is_restricted() {
            return Ok(());
        }
        let b = self
            .binding(session_id, block_id)
            .context("目标窗格未纳管")?;
        let process = rex
            .terminal_process(session_id, block_id)
            .map_err(|_| anyhow!("无法核实窗格进程"))?;
        ensure!(
            process_identity(&process) == Some((b.engine, b.pid)),
            "窗格进程身份已变化"
        );
        if !rex.is_remote()
            && let Some(start) = &b.process_started_at
        {
            ensure!(
                started_at(b.pid).as_ref() == Some(start),
                "窗格进程启动时间不匹配"
            );
        }
        if let Some(id) = &b.engine_session_id {
            let current = rex
                .terminal_resume_records(session_id, block_id)
                .ok()
                .and_then(|r| selected_session(&r.records, b.engine));
            let matched = match current {
                Some(current_id) => current_id == *id,
                None if !rex.is_remote() => {
                    open_session(b.pid, b.engine, &EngineLogRoots::default()).is_some_and(
                        |(active, path)| {
                            active == *id && b.session_file.as_ref().is_none_or(|p| p == &path)
                        },
                    )
                }
                None => false,
            };
            ensure!(matched, "无法核实窗格的当前引擎会话");
        }
        Ok(())
    }

    pub fn filter_blocks(&self, rex: &RexClient, blocks: &mut Vec<FlatBlock>) -> Result<()> {
        if !self.is_restricted() {
            return Ok(());
        }
        let mut mixed = HashSet::new();
        blocks.retain(|b| {
            let keep = self.verify(rex, &b.session_id, &b.block_id).is_ok();
            if !keep {
                mixed.insert((b.session_id.clone(), b.window_id.clone()));
            }
            keep
        });
        for b in blocks {
            if mixed.contains(&(b.session_id.clone(), b.window_id.clone())) {
                b.window_label.clear();
            }
        }
        Ok(())
    }

    pub(super) fn session_path(
        &self,
        conv: &ConversationSummary,
        roots: &EngineLogRoots,
    ) -> Option<PathBuf> {
        let b = self.binding(&conv.session_id, &conv.block_id)?;
        if conv.pid != Some(b.pid) || conv.engine != b.engine {
            return None;
        }
        Self::bound_file(b, roots)
    }

    pub(super) fn history_sources(
        &self,
        rex: &RexClient,
        roots: &EngineLogRoots,
    ) -> Vec<(Engine, String, PathBuf)> {
        self.0
            .iter()
            .flat_map(|p| &p.allow)
            .filter_map(|b| {
                self.verify(rex, &b.session_id, &b.block_id).ok()?;
                Some((b.engine, b.block_id.clone(), Self::bound_file(b, roots)?))
            })
            .collect()
    }

    fn bound_file(b: &Binding, roots: &EngineLogRoots) -> Option<PathBuf> {
        let path = b.session_file.as_ref()?;
        let root = match b.engine {
            Engine::Claude => &roots.claude_projects_dir,
            Engine::Codex => &roots.codex_sessions_dir,
            Engine::Agy => &roots.agy_root_dir,
            _ => return None,
        };
        let relative = path.strip_prefix(root).ok()?;
        if fs::canonicalize(root).ok()?.join(relative) != fs::canonicalize(path).ok()? {
            return None;
        }
        Some(path.clone())
    }

    pub(super) fn check_file(
        &self,
        path: &Path,
        engine: Engine,
        block: Option<&str>,
    ) -> Result<Option<String>> {
        let Some(policy) = &self.0 else {
            return Ok(None);
        };
        let b = policy
            .allow
            .iter()
            .find(|b| {
                b.engine == engine
                    && Some(b.block_id.as_str()) == block
                    && b.session_file.as_deref() == Some(path)
            })
            .context("会话文件未纳管")?;
        let meta = fs::symlink_metadata(path)?;
        ensure!(meta.is_file(), "会话文件必须是普通文件");
        #[cfg(unix)]
        ensure!(
            std::os::unix::fs::MetadataExt::nlink(&meta) == 1,
            "不支持多重硬链接的会话文件"
        );
        Ok(b.engine_session_id.clone())
    }

    pub(super) fn missing_sources(
        &self,
        session: Option<&str>,
        summaries: &[ConversationSummary],
    ) -> Vec<String> {
        let Some(policy) = &self.0 else {
            return Vec::new();
        };
        if let Some(filter) = session.map(str::trim).filter(|s| !s.is_empty())
            && summaries.is_empty()
            && !policy.allow.iter().any(|b| b.session_id == filter)
        {
            return vec!["指定分组没有可核实的纳管来源".to_string()];
        }
        policy
            .allow
            .iter()
            .filter(|b| {
                session.is_none_or(|s| {
                    s.is_empty()
                        || b.session_id == s
                        || summaries
                            .iter()
                            .any(|c| c.session_label == s && c.session_id == b.session_id)
                }) && !summaries
                    .iter()
                    .any(|c| c.session_id == b.session_id && c.block_id == b.block_id)
            })
            .map(|b| format!("{} 缺少已核实的在线进程", b.block_id))
            .collect()
    }
}

pub(super) fn process_identity(process: &TerminalProcess) -> Option<(Engine, u32)> {
    let (engine, pid, _, _) = detect_engine_from_signals(Some(process), None, &[], None, "");
    let pid = pid.filter(|p| *p > 0)?;
    if engine.is_ai_agent()
        && process
            .foreground
            .iter()
            .chain(&process.child)
            .any(|p| p.pid == pid)
    {
        Some((engine, pid))
    } else {
        None
    }
}

pub(super) fn started_at(pid: u32) -> Option<String> {
    let result = Command::new("ps")
        .env("LC_ALL", "C")
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let value = String::from_utf8(result.stdout).ok()?.trim().to_string();
    (result.status.success() && !value.is_empty()).then_some(value)
}

pub(super) fn selected_session(records: &[ResumeRecord], engine: Engine) -> Option<String> {
    let mut chosen = records.iter().filter(|r| r.chosen == Some(true));
    let rec = chosen.next().or_else(|| {
        (records.len() == 1 && records[0].chosen != Some(false)).then(|| &records[0])
    })?;
    if chosen.next().is_some()
        || detect_engine_from_signals(None, None, std::slice::from_ref(rec), None, "").0 != engine
    {
        return None;
    }
    let args = &rec.command;
    let mut ids = args.iter().enumerate().filter_map(|(i, arg)| {
        if matches!(arg.as_str(), "--resume" | "-r" | "resume") {
            args.get(i + 1).map(String::as_str)
        } else {
            arg.strip_prefix("--resume=")
        }
    });
    let id = ids.next()?;
    (valid_id(id) && !id.starts_with('-') && ids.next().is_none()).then(|| id.to_string())
}

pub(super) fn path_matches(path: &Path, engine: Engine, id: &str) -> bool {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    match engine {
        Engine::Claude => name == format!("{id}.jsonl"),
        Engine::Codex => name.starts_with("rollout-") && name.ends_with(&format!("-{id}.jsonl")),
        Engine::Agy => path.ends_with(format!(
            "brain/{id}/.system_generated/logs/transcript.jsonl"
        )),
        _ => false,
    }
}

fn open_session(pid: u32, engine: Engine, roots: &EngineLogRoots) -> Option<(String, PathBuf)> {
    let result = Command::new("lsof")
        .args(["-n", "-P", "-Fn", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !result.status.success() {
        return None;
    }
    let mut seen = HashSet::new();
    for line in String::from_utf8(result.stdout).ok()?.lines() {
        let Some(name) = line.strip_prefix('n') else {
            continue;
        };
        let path = Path::new(name);
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let (id, log) = match engine {
            Engine::Claude if path.starts_with(&roots.claude_projects_dir) => {
                (stem, path.to_owned())
            }
            Engine::Codex if path.starts_with(&roots.codex_sessions_dir) => {
                let Some(id) = stem.len().checked_sub(36).and_then(|n| stem.get(n..)) else {
                    continue;
                };
                if uuid::Uuid::parse_str(id).is_err() {
                    continue;
                }
                (id, path.to_owned())
            }
            Engine::Agy
                if path.starts_with(roots.agy_root_dir.join("conversations"))
                    && path.extension().is_some_and(|s| s == "db") =>
            {
                (
                    stem,
                    roots.agy_root_dir.join(format!(
                        "brain/{stem}/.system_generated/logs/transcript.jsonl"
                    )),
                )
            }
            _ => continue,
        };
        if valid_id(id) && path_matches(&log, engine, id) {
            seen.insert((id.to_string(), log));
        }
    }
    (seen.len() == 1).then(|| seen.into_iter().next().unwrap())
}

pub fn identify(rex: &RexClient, block: &FlatBlock) -> Result<serde_json::Value> {
    let process = rex
        .terminal_process(&block.session_id, &block.block_id)
        .map_err(|_| anyhow!("无法核实目标窗格进程"))?;
    let (engine, pid) = process_identity(&process).context("未找到可核实的 AI 进程")?;
    let start = started_at(pid);
    let resume = rex
        .terminal_resume_records(&block.session_id, &block.block_id)
        .ok()
        .and_then(|r| selected_session(&r.records, engine));
    let roots = EngineLogRoots::default();
    let open = open_session(pid, engine, &roots);
    let (engine_session_id, session_file) = match (resume, open) {
        (Some(id), Some((active, _))) if id != active => {
            return Err(anyhow!("引擎会话与已打开文件不匹配"));
        }
        (_, Some((active, path))) => (Some(active), Some(path)),
        (Some(id), None) => {
            let file = match engine {
                Engine::Claude => process
                    .foreground
                    .iter()
                    .chain(&process.child)
                    .find(|p| p.pid == pid)
                    .and_then(|p| p.cwd.as_deref())
                    .map(|cwd| {
                        roots
                            .claude_projects_dir
                            .join(encode_claude_project_dir(cwd))
                            .join(format!("{id}.jsonl"))
                    }),
                Engine::Agy => Some(roots.agy_root_dir.join(format!(
                    "brain/{id}/.system_generated/logs/transcript.jsonl"
                ))),
                _ => None,
            };
            (Some(id), file.filter(|path| path.is_file()))
        }
        _ => (None, None),
    };
    ensure!(
        start.is_some() || engine_session_id.is_some(),
        "无法核实进程启动时间或引擎会话"
    );
    serde_json::to_value(Binding {
        session_id: block.session_id.clone(),
        block_id: block.block_id.clone(),
        engine,
        pid,
        process_started_at: start,
        engine_session_id,
        session_file,
    })
    .map_err(Into::into)
}
