use super::scope::{Binding, Scope, path_matches, valid_id, valid_path};
use crate::hub::discovery::Engine;
use anyhow::{Context, Result, anyhow, ensure};
use chrono::Utc;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

const KEEP: usize = 20;
const FIELDS: [&str; 7] = [
    "session_id",
    "block_id",
    "engine",
    "pid",
    "process_started_at",
    "engine_session_id",
    "session_file",
];

/// 纳管配置中的一处问题。`entry` 是 allow 数组中从 0 开始的下标，整份文件的问题为 None。
#[derive(Debug, Clone, Serialize)]
pub struct ScopeIssue {
    pub entry: Option<usize>,
    pub block_id: Option<String>,
    pub field: String,
    pub reason: String,
    pub handling: String,
}

impl fmt::Display for ScopeIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.entry {
            Some(i) => write!(f, "scope.json allow[{i}]")?,
            None => write!(f, "scope.json")?,
        }
        if let Some(id) = &self.block_id {
            write!(f, "（{id}）")?;
        }
        write!(f, " 的 {}：{}", self.field, self.reason)?;
        if !self.handling.is_empty() {
            write!(f, "。{}", self.handling)?;
        }
        Ok(())
    }
}

pub(super) struct Resolved {
    pub(super) allow: Vec<(Value, Binding)>,
    pub(super) issues: Vec<ScopeIssue>,
    quarantined: Vec<Value>,
}

pub fn path() -> Result<PathBuf> {
    Ok(match std::env::var_os("REXKIT_SCOPE_FILE") {
        Some(path) => PathBuf::from(path),
        None => dirs::home_dir()
            .context("无法确定 RexKit 纳管配置目录")?
            .join(".config/rexkit/scope.json"),
    })
}

fn issue(field: &str, reason: impl Into<String>) -> ScopeIssue {
    ScopeIssue {
        entry: None,
        block_id: None,
        field: field.into(),
        reason: reason.into(),
        handling: String::new(),
    }
}

fn text<'a>(entry: &'a Value, field: &str, needed: bool) -> Result<Option<&'a str>, ScopeIssue> {
    match entry.get(field) {
        None | Some(Value::Null) if needed => Err(issue(field, "缺少必填字段")),
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s)),
        Some(Value::String(_)) => Err(issue(field, "不能为空")),
        Some(_) => Err(issue(field, "必须是字符串")),
    }
}

fn check_entry(entry: &Value) -> Result<Binding, ScopeIssue> {
    let map = entry
        .as_object()
        .ok_or_else(|| issue("条目", "必须是 JSON 对象"))?;
    if let Some(name) = map.keys().find(|k| !FIELDS.contains(&k.as_str())) {
        return Err(issue(name, "不认识的字段"));
    }
    for (field, needed) in [
        ("session_id", true),
        ("block_id", true),
        ("engine_session_id", false),
    ] {
        if let Some(id) = text(entry, field, needed)?
            && !valid_id(id)
        {
            return Err(issue(field, "含有不允许的字符，只接受字母、数字和 _-:."));
        }
    }
    text(entry, "engine", true)?;
    let engine: Engine = serde_json::from_value(entry["engine"].clone())
        .map_err(|_| issue("engine", "不认识的引擎名"))?;
    if !engine.is_ai_agent() {
        return Err(issue("engine", "必须是 AI 引擎"));
    }
    if entry["pid"]
        .as_u64()
        .is_none_or(|p| p == 0 || p > u64::from(u32::MAX))
    {
        return Err(issue("pid", "必须是正整数进程号"));
    }
    let id = text(entry, "engine_session_id", false)?;
    if text(entry, "process_started_at", false)?.is_none() && id.is_none() {
        return Err(issue(
            "process_started_at",
            "与 engine_session_id 至少要有一个",
        ));
    }
    if let Some(file) = text(entry, "session_file", false)? {
        let file = Path::new(file);
        if !valid_path(file) {
            return Err(issue("session_file", "必须是不含 .. 的绝对路径"));
        }
        let Some(id) = id else {
            return Err(issue(
                "engine_session_id",
                "填写 session_file 时必须同时填写",
            ));
        };
        if !path_matches(file, engine, id) {
            let expected = match engine {
                Engine::Claude => format!("文件名应为 {id}.jsonl"),
                Engine::Codex => format!("文件名应为 rollout-…-{id}.jsonl"),
                Engine::Agy => {
                    format!("路径应以 brain/{id}/.system_generated/logs/transcript.jsonl 结尾")
                }
                _ => "该引擎不支持 session_file，请删除此字段".into(),
            };
            return Err(issue(
                "session_file",
                format!("与 engine_session_id 不匹配，{expected}"),
            ));
        }
    }
    serde_json::from_value(entry.clone()).map_err(|_| issue("条目", "字段类型不符"))
}

fn clash(kept: &[(usize, Value, Binding)], b: &Binding) -> Option<(usize, &'static str)> {
    kept.iter().find_map(|(i, _, k)| {
        if k.block_id == b.block_id {
            Some((*i, "block_id"))
        } else if b.session_file.is_some()
            && k.session_file.is_some()
            && (k.session_file == b.session_file
                || (k.engine == b.engine && k.engine_session_id == b.engine_session_id))
        {
            Some((*i, "session_file"))
        } else {
            None
        }
    })
}

fn entries(raw: &[u8]) -> Result<(Vec<Value>, Vec<ScopeIssue>), ScopeIssue> {
    let mut doc: Value = serde_json::from_slice(raw).map_err(|e| {
        issue(
            "JSON 格式",
            format!("第 {} 行第 {} 列无法解析", e.line(), e.column()),
        )
    })?;
    let map = doc
        .as_object_mut()
        .ok_or_else(|| issue("顶层", "必须是 JSON 对象"))?;
    let list = match map.remove("allow") {
        Some(Value::Array(list)) => list,
        Some(_) => return Err(issue("allow", "必须是数组")),
        None => return Err(issue("allow", "缺少必填字段")),
    };
    let extra = map
        .keys()
        .map(|k| {
            let mut i = issue(k, "不认识的顶层字段");
            i.handling = "已忽略".into();
            i
        })
        .collect();
    Ok((list, extra))
}

/// 逐条校验。重复声明以后写的为准，坏条目隔离后按未纳管处理；
/// `previous` 中有同一窗格的有效条目时沿用它，进程身份仍在每次访问时核对。
pub(super) fn resolve_with(raw: &[u8], previous: &[Value]) -> Result<Resolved, ScopeIssue> {
    let (list, mut issues) = entries(raw)?;
    let mut kept: Vec<(usize, Value, Binding)> = Vec::new();
    let mut broken = Vec::new();
    for (index, entry) in list.into_iter().enumerate().rev() {
        let problem = match check_entry(&entry) {
            Ok(b) => match clash(&kept, &b) {
                None => {
                    kept.push((index, entry, b));
                    continue;
                }
                Some((other, field)) => {
                    let mut i = issue(field, format!("与 allow[{other}] 重复"));
                    i.handling = format!("已采用后写的 allow[{other}]，忽略本条");
                    i
                }
            },
            Err(i) => i,
        };
        let block_id = entry["block_id"].as_str().map(ToString::to_string);
        issues.push(ScopeIssue {
            entry: Some(index),
            block_id,
            ..problem
        });
        if issues.last().is_some_and(|i| i.handling.is_empty()) {
            broken.push((issues.len() - 1, index, entry));
        }
    }
    let mut quarantined = Vec::new();
    for (at, index, entry) in broken {
        let restored = previous
            .iter()
            .filter(|p| p["block_id"].is_string() && p["block_id"] == entry["block_id"])
            .find_map(|p| Some((p, check_entry(p).ok()?)))
            .filter(|(_, b)| clash(&kept, b).is_none());
        issues[at].handling = if let Some((value, b)) = restored {
            kept.push((index, value.clone(), b));
            "已沿用上一有效版本中该窗格的条目".into()
        } else if let Some((other, _, _)) = kept
            .iter()
            .find(|(_, v, _)| v["block_id"] == entry["block_id"])
        {
            format!("已忽略本条，该窗格以 allow[{other}] 为准")
        } else {
            quarantined.push(entry);
            "已隔离本条，该窗格按未纳管处理，其余条目不受影响".into()
        };
    }
    kept.sort_by_key(|(i, _, _)| *i);
    issues.sort_by_key(|i| i.entry);
    quarantined.reverse();
    Ok(Resolved {
        allow: kept.into_iter().map(|(_, v, b)| (v, b)).collect(),
        issues,
        quarantined,
    })
}

pub(super) fn resolve(path: &Path, raw: Option<&[u8]>) -> Result<Resolved> {
    let direct = match raw {
        Some(raw) => {
            let clean = resolve_with(raw, &[]);
            if clean.as_ref().is_ok_and(|r| r.issues.is_empty()) {
                return clean.map_err(|i| anyhow!("{i}"));
            }
            clean
        }
        None => Err(issue("文件", "不存在")),
    };
    let previous = versions(path).into_iter().next();
    match direct {
        Ok(partial) => match (raw, previous) {
            (Some(raw), Some((_, old))) => resolve_with(raw, &old).map_err(|i| anyhow!("{i}")),
            _ => Ok(partial),
        },
        Err(mut problem) => {
            let Some((name, old)) = previous else {
                return Err(anyhow!(
                    "{problem}。没有可回退的有效版本，请修正 {} 后运行 rexkit hub scope check",
                    path.display()
                ));
            };
            let bytes = serde_json::to_vec(&json!({"allow":old}))?;
            let mut resolved = resolve_with(&bytes, &[]).map_err(|i| anyhow!("{i}"))?;
            problem.handling = format!("整份文件不可用，已回退到上一有效版本 {}", name.display());
            resolved.issues.insert(0, problem);
            Ok(resolved)
        }
    }
}

fn history(path: &Path) -> PathBuf {
    path.with_extension("history")
}

fn files(path: &Path, prefix: &str) -> Vec<PathBuf> {
    let mut list: Vec<_> = fs::read_dir(history(path))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(prefix) && n.ends_with(".json"))
        })
        .collect();
    list.sort();
    list.reverse();
    list
}

/// 曾完整通过校验的历史版本，新的在前。
pub(super) fn versions(path: &Path) -> Vec<(PathBuf, Vec<Value>)> {
    files(path, "good-")
        .into_iter()
        .filter_map(|p| {
            let r = resolve_with(&fs::read(&p).ok()?, &[]).ok()?;
            r.issues
                .is_empty()
                .then(|| (p, r.allow.into_iter().map(|(v, _)| v).collect()))
        })
        .collect()
}

fn write_private(target: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = target.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut opt = fs::OpenOptions::new();
    opt.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opt, 0o600);
    let done = opt
        .open(&tmp)
        .and_then(|mut f| f.write_all(bytes).and_then(|_| f.sync_all()))
        .and_then(|_| fs::rename(&tmp, target));
    if done.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    done.with_context(|| format!("无法写入 {}", target.display()))
}

fn archive(path: &Path, prefix: &str, bytes: &[u8]) -> Result<PathBuf> {
    let dir = history(path);
    fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let target = dir.join(format!(
        "{prefix}{}.json",
        Utc::now().format("%Y%m%dT%H%M%S%.6fZ")
    ));
    write_private(&target, bytes)?;
    for old in files(path, prefix).into_iter().skip(KEEP) {
        let _ = fs::remove_file(old);
    }
    Ok(target)
}

/// 留存完全有效的版本供回退。失败不影响当前读取。
pub(super) fn remember(path: &Path, raw: &[u8]) {
    let known = files(path, "good-")
        .first()
        .and_then(|p| fs::read(p).ok())
        .is_some_and(|old| old == raw);
    if !known {
        let _ = archive(path, "good-", raw);
    }
}

/// 加锁改写纳管条目。`commit` 在新内容通过校验、即将替换前调用，返回错误则不改文件。
/// 仍无法使用的条目原样留在文件中等待修正，`drop_broken` 为真时才移除。
pub(super) fn edit(
    drop_broken: bool,
    change: impl FnOnce(&mut Vec<Value>) -> Result<()>,
    commit: impl FnOnce(&Scope) -> Result<()>,
) -> Result<Option<PathBuf>> {
    let path = path()?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    let read = || match fs::read(&path) {
        Ok(raw) => Ok(Some(raw)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).context("无法读取 RexKit 纳管配置"),
    };
    let before = read()?;
    let resolved = resolve(&path, before.as_deref())?;
    let mut allow: Vec<Value> = resolved.allow.into_iter().map(|(v, _)| v).collect();
    change(&mut allow)?;
    let clean = serde_json::to_vec_pretty(&json!({"allow":allow}))?;
    let candidate = Scope::parse_json(&clean)?;
    let bytes = if drop_broken || resolved.quarantined.is_empty() {
        clean
    } else {
        let mut all = resolved.quarantined;
        all.extend(allow);
        serde_json::to_vec_pretty(&json!({"allow":all}))?
    };
    let backup = match &before {
        Some(raw) if !resolved.issues.is_empty() => Some(archive(&path, "broken-", raw)?),
        _ => None,
    };
    ensure!(read()? == before, "范围配置已被其他进程更新，请重新核对");
    commit(&candidate)?;
    write_private(&path, &bytes)?;
    Ok(backup)
}

pub fn check() -> Result<Value> {
    let path = path()?;
    let scope = Scope::load()?;
    Ok(json!({
        "path": path,
        "restricted": scope.is_restricted(),
        "ok": scope.issues().is_empty(),
        "entries": scope.len(),
        "issues": scope.issues(),
        "fix": (!scope.issues().is_empty()).then_some("rexkit hub scope repair"),
        "versions": versions(&path).into_iter().map(|(p, v)| json!({"path":p,"entries":v.len()})).collect::<Vec<_>>(),
    }))
}

/// 把当前实际生效的条目写回文件。只落实已在使用的范围，不新增授权。
pub fn repair(preview: bool) -> Result<Value> {
    let mut report = check()?;
    let needed = report["ok"] == false;
    if needed && !preview {
        let backup = edit(true, |_| Ok(()), |_| Ok(()))?;
        Scope::load()?;
        report["backup"] = json!(backup);
    }
    report["repaired"] = json!(needed && !preview);
    report["preview"] = json!(preview);
    Ok(report)
}

/// 每个窗格最近一次有效的绑定记录，当前文件优先，其次是历史版本。
pub(super) fn latest_bindings() -> Result<HashMap<String, Binding>> {
    let path = path()?;
    let mut found = HashMap::new();
    let current = fs::read(&path)
        .ok()
        .and_then(|raw| entries(&raw).ok())
        .map(|(list, _)| list)
        .unwrap_or_default();
    let older = versions(&path).into_iter().map(|(_, list)| list);
    for list in std::iter::once(current).chain(older) {
        for b in list.iter().rev().filter_map(|v| check_entry(v).ok()) {
            found.entry(b.block_id.clone()).or_insert(b);
        }
    }
    Ok(found)
}
