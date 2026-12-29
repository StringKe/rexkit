use crate::config::Config;
use crate::hub::discovery::Engine;
use crate::hub::layout::{ensure_agy_trusted, ensure_codex_trusted};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

struct DirLock(PathBuf);

impl Drop for DirLock {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.0);
    }
}

/// Claude Code 用同名目录锁保护自己的配置文件，这里遵守同一约定。
fn lock(file: &Path) -> Result<DirLock> {
    let mut name = file.as_os_str().to_owned();
    name.push(".lock");
    let dir = PathBuf::from(name);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(DirLock(dir)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = fs::metadata(&dir)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| SystemTime::now().duration_since(t).ok())
                    .is_some_and(|age| age > Duration::from_secs(15));
                if stale {
                    let _ = fs::remove_dir(&dir);
                }
                ensure!(Instant::now() < deadline, "Claude 配置正被其他进程占用");
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e).context("无法锁定 Claude 配置"),
        }
    }
}

fn claude_config() -> Result<PathBuf> {
    Ok(match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => dirs::home_dir().context("无法确定主目录")?,
    }
    .join(".claude.json"))
}

/// Claude 的信任从目录向上继承，到所在 git 仓库的根为止。
fn covered(doc: &Value, cwd: &Path) -> bool {
    for dir in cwd.ancestors() {
        if doc["projects"][dir.to_string_lossy().as_ref()]["hasTrustDialogAccepted"] == true {
            return true;
        }
        if dir.join(".git").exists() {
            return false;
        }
    }
    false
}

pub fn ensure_claude_trusted(cwd: &Path) -> Result<bool> {
    let cwd = fs::canonicalize(cwd).with_context(|| format!("目录不存在 {}", cwd.display()))?;
    let home = dirs::home_dir().and_then(|h| fs::canonicalize(h).ok());
    if cwd.parent().is_none() || home.is_some_and(|h| h.starts_with(&cwd)) {
        bail!(
            "{} 是主目录或其上级，Claude 不保存对它的信任，请改用具体项目目录",
            cwd.display()
        );
    }
    let file = claude_config()?;
    if !file.exists() {
        bail!(
            "未找到 {}，请先手动启动一次 Claude 完成首次设置",
            file.display()
        );
    }
    let file = fs::canonicalize(file)?;
    let read = || -> Result<Value> {
        serde_json::from_slice(&fs::read(&file)?).context("Claude 配置不是有效 JSON，未改动")
    };
    if covered(&read()?, &cwd) {
        return Ok(false);
    }
    let _lock = lock(&file)?;
    let mut doc = read()?;
    if covered(&doc, &cwd) {
        return Ok(false);
    }
    let entry = doc
        .as_object_mut()
        .context("Claude 配置格式不符，未改动")?
        .entry("projects")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("Claude 配置的 projects 格式不符，未改动")?
        .entry(cwd.to_string_lossy())
        .or_insert_with(|| json!({}));
    entry
        .as_object_mut()
        .context("Claude 项目记录格式不符，未改动")?
        .insert("hasTrustDialogAccepted".into(), true.into());
    let tmp = file.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4()));
    let mut opt = fs::OpenOptions::new();
    opt.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opt, 0o600);
    let done = opt
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(&serde_json::to_vec_pretty(&doc)?)?;
            f.sync_all()
        })
        .and_then(|_| fs::rename(&tmp, &file));
    if done.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    done.context("无法更新 Claude 配置")?;
    Ok(true)
}

pub fn ensure_trusted(engine: Engine, cwd: &Path) -> Result<()> {
    match engine {
        Engine::Claude => ensure_claude_trusted(cwd).map(|_| ()),
        Engine::Agy => ensure_agy_trusted(cwd),
        Engine::Codex => ensure_codex_trusted(cwd),
        _ => Ok(()),
    }
}

/// 启动对话前写入目录信任。仅在本机已选择跳过权限确认时执行，失败只提示，不阻止启动。
pub fn before_launch(engine: Engine, cwd: &Path) -> Option<String> {
    if !Config::load().is_ok_and(|c| c.hub.skip_permission_prompts) {
        return None;
    }
    let warning = ensure_trusted(engine, cwd)
        .err()
        .map(|e| format!("未能预先信任工作目录，新窗口可能停在确认提示：{e:#}"));
    if let Some(w) = &warning {
        eprintln!("{w}");
    }
    warning
}
