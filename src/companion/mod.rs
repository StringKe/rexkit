pub mod ax;
pub mod overlay;
pub mod tap;

use crate::config::Config;
use crate::rex_client::{BlockPathContext, FlatBlock, RexClient};
use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

const BLOCK_CACHE_TTL: Duration = Duration::from_secs(2);
const STALE_SERVE_MAX: Duration = Duration::from_secs(15);

/// Lifecycle status returned by `companion_status`, `ensure_companion_running`,
/// `stop_companion`, and `toggle_companion`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompanionStatus {
    pub running: bool,
    pub pid: Option<u32>,
    pub exe: Option<String>,
    pub pid_file: String,
    pub action: String,
    pub log_file: String,
    pub accessibility_trusted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct PidRecord {
    pid: u32,
    exe: String,
    #[serde(default)]
    exe_mtime_secs: Option<u64>,
    #[serde(default)]
    config_fingerprint: Option<String>,
}

pub fn companion_pid_path() -> PathBuf {
    Config::data_dir().join("companion.pid")
}

pub fn companion_log_path() -> PathBuf {
    Config::data_dir().join("companion.log")
}

fn companion_control_lock_path() -> PathBuf {
    Config::data_dir().join("companion.lock")
}

fn companion_run_lock_path() -> PathBuf {
    Config::data_dir().join("companion.run.lock")
}

fn config_fingerprint(cfg: &Config) -> String {
    serde_json::to_string(cfg).unwrap_or_default()
}

fn current_exe_identity() -> Result<(PathBuf, String, Option<u64>)> {
    let raw = std::env::current_exe().context("failed to determine current rexkit executable")?;
    let canon = fs::canonicalize(&raw).unwrap_or(raw);
    let mtime = fs::metadata(&canon)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    let exe_str = canon.display().to_string();
    Ok((canon, exe_str, mtime))
}

fn parse_pid_record(raw: &str) -> Option<PidRecord> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(rec) = serde_json::from_str::<PidRecord>(trimmed) {
        if rec.pid > 0 {
            return Some(rec);
        }
    }
    // Backwards-compatible fallback for plain integer PID files.
    if let Ok(pid) = trimmed.lines().next()?.trim().parse::<u32>() {
        if pid > 0 {
            return Some(PidRecord {
                pid,
                exe: String::new(),
                exe_mtime_secs: None,
                config_fingerprint: None,
            });
        }
    }
    None
}

fn read_pid_record(path: &Path) -> Option<PidRecord> {
    let raw = fs::read_to_string(path).ok()?;
    parse_pid_record(&raw)
}

fn write_pid_record(path: &Path, rec: &PidRecord) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("pid.tmp.{}", std::process::id()));
    let body = serde_json::to_string_pretty(rec)?;
    fs::write(&tmp, body)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn remove_pid_if_matches(path: &Path, expected_pid: u32) {
    if let Some(rec) = read_pid_record(path) {
        if rec.pid == expected_pid {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(unix)]
mod unix_proc {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::process::{Command, Stdio};

    const LOCK_EX: i32 = 0x02;
    const LOCK_NB: i32 = 0x04;
    const LOCK_UN: i32 = 0x08;
    const SIGTERM: i32 = 15;
    const SIGKILL: i32 = 9;

    unsafe extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
        fn kill(pid: i32, sig: i32) -> i32;
        pub(super) fn setsid() -> i32;
    }

    pub(super) struct FileLock {
        file: File,
    }

    impl FileLock {
        pub(super) fn acquire_blocking(path: &Path) -> Result<Self> {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(path)
                .with_context(|| format!("failed to open lock file {}", path.display()))?;
            let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX) };
            if rc != 0 {
                return Err(anyhow!(
                    "failed to acquire lock {}: {}",
                    path.display(),
                    std::io::Error::last_os_error()
                ));
            }
            Ok(Self { file })
        }

        pub(super) fn try_acquire_nonblocking(path: &Path) -> Result<Option<Self>> {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(path)
                .with_context(|| format!("failed to open lock file {}", path.display()))?;
            let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
            if rc == 0 {
                Ok(Some(Self { file }))
            } else {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::WouldBlock {
                    Ok(None)
                } else {
                    Err(anyhow!("failed to lock {}: {err}", path.display()))
                }
            }
        }
    }

    impl Drop for FileLock {
        fn drop(&mut self) {
            unsafe {
                let _ = flock(self.file.as_raw_fd(), LOCK_UN);
            }
        }
    }

    pub(super) fn is_pid_present(pid: u32) -> bool {
        if pid == 0 || pid > i32::MAX as u32 {
            return false;
        }
        let rc = unsafe { kill(pid as i32, 0) };
        if rc == 0 {
            return true;
        }
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        // EPERM (1) means the process exists but belongs to another user.
        errno == 1
    }

    /// Confirm `pid` is alive AND actually a `rexkit companion` process (guards against PID reuse).
    pub(super) fn is_companion_process_alive(pid: u32) -> bool {
        if !is_pid_present(pid) {
            return false;
        }
        let Ok(out) = Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "command="])
            .stdin(Stdio::null())
            .output()
        else {
            return false;
        };
        if !out.status.success() {
            return false;
        }
        let cmd = String::from_utf8_lossy(&out.stdout);
        let trimmed = cmd.trim();
        !trimmed.is_empty() && trimmed.contains("companion") && trimmed.contains("rexkit")
    }

    pub(super) fn terminate_companion_pid(pid: u32) -> bool {
        if !is_companion_process_alive(pid) {
            return false;
        }
        unsafe {
            let _ = kill(pid as i32, SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if !is_pid_present(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        unsafe {
            let _ = kill(pid as i32, SIGKILL);
        }
        let kill_deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < kill_deadline {
            if !is_pid_present(pid) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }
}

struct PidFileGuard {
    path: PathBuf,
    pid: u32,
}

impl Drop for PidFileGuard {
    fn drop(&mut self) {
        remove_pid_if_matches(&self.path, self.pid);
    }
}

fn read_log_tail(path: &Path, max_lines: usize) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return None;
    }
    let start = lines.len().saturating_sub(max_lines);
    Some(lines[start..].join(" | "))
}

#[cfg(target_os = "macos")]
fn spawn_detached_companion_locked(
    cfg: &Config,
    was_restarted: bool,
) -> Result<CompanionStatus> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let pid_path = companion_pid_path();
    let log_path = companion_log_path();
    let trusted = ax::is_process_trusted();

    if !trusted {
        return Ok(CompanionStatus {
            running: false,
            pid: None,
            exe: None,
            pid_file: pid_path.display().to_string(),
            action: "not_running".into(),
            log_file: log_path.display().to_string(),
            accessibility_trusted: false,
            message: Some(
                "macOS Accessibility permission is required; grant permission in System Settings -> Privacy & Security -> Accessibility."
                    .into(),
            ),
        });
    }

    let (exe_path, exe_str, _mtime) = current_exe_identity()?;
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let log_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)
        .with_context(|| format!("failed to open companion log {}", log_path.display()))?;

    let mut cmd = Command::new(&exe_path);
    cmd.arg("companion")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    // Ensure detached child inherits the resolved config overrides via env if needed,
    // and starts in its own session so exiting the parent `rex.exec` never sends SIGHUP.
    let _ = cfg;
    unsafe {
        cmd.pre_exec(|| {
            let _ = unix_proc::setsid();
            Ok(())
        });
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn detached `{}` companion", exe_path.display()))?;
    let child_pid = child.id();

    let deadline = Instant::now() + Duration::from_millis(2500);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            let tail = read_log_tail(&log_path, 5).unwrap_or_default();
            return Err(anyhow!(
                "rexkit companion exited early ({status}){}",
                if tail.is_empty() {
                    String::new()
                } else {
                    format!(": {tail}")
                }
            ));
        }
        if let Some(rec) = read_pid_record(&pid_path) {
            if rec.pid == child_pid {
                std::thread::sleep(Duration::from_millis(60));
                if let Some(status) = child.try_wait()? {
                    let tail = read_log_tail(&log_path, 5).unwrap_or_default();
                    return Err(anyhow!(
                        "rexkit companion exited right after startup ({status}){}",
                        if tail.is_empty() {
                            String::new()
                        } else {
                            format!(": {tail}")
                        }
                    ));
                }
                return Ok(CompanionStatus {
                    running: true,
                    pid: Some(child_pid),
                    exe: Some(exe_str),
                    pid_file: pid_path.display().to_string(),
                    action: if was_restarted { "restarted" } else { "started" }.into(),
                    log_file: log_path.display().to_string(),
                    accessibility_trusted: true,
                    message: None,
                });
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    // Fallback if child is still alive even if pid file was delayed.
    if child.try_wait()?.is_none() && unix_proc::is_pid_present(child_pid) {
        return Ok(CompanionStatus {
            running: true,
            pid: Some(child_pid),
            exe: Some(exe_str),
            pid_file: pid_path.display().to_string(),
            action: if was_restarted { "restarted" } else { "started" }.into(),
            log_file: log_path.display().to_string(),
            accessibility_trusted: true,
            message: Some("started (pid file initialization still in progress)".into()),
        });
    }

    let tail = read_log_tail(&log_path, 5).unwrap_or_default();
    Err(anyhow!(
        "rexkit companion did not stay running{}",
        if tail.is_empty() {
            String::new()
        } else {
            format!(": {tail}")
        }
    ))
}

/// Inspect whether the `rexkit companion` helper is currently running.
#[cfg(target_os = "macos")]
pub fn companion_status() -> Result<CompanionStatus> {
    let pid_path = companion_pid_path();
    let log_path = companion_log_path();
    let trusted = ax::is_process_trusted();

    if let Some(rec) = read_pid_record(&pid_path) {
        if unix_proc::is_companion_process_alive(rec.pid) {
            return Ok(CompanionStatus {
                running: true,
                pid: Some(rec.pid),
                exe: (!rec.exe.is_empty()).then_some(rec.exe),
                pid_file: pid_path.display().to_string(),
                action: "running".into(),
                log_file: log_path.display().to_string(),
                accessibility_trusted: trusted,
                message: None,
            });
        }
    }

    Ok(CompanionStatus {
        running: false,
        pid: None,
        exe: None,
        pid_file: pid_path.display().to_string(),
        action: "not_running".into(),
        log_file: log_path.display().to_string(),
        accessibility_trusted: trusted,
        message: None,
    })
}

#[cfg(not(target_os = "macos"))]
pub fn companion_status() -> Result<CompanionStatus> {
    Ok(CompanionStatus {
        running: false,
        pid: None,
        exe: None,
        pid_file: companion_pid_path().display().to_string(),
        action: "unsupported".into(),
        log_file: companion_log_path().display().to_string(),
        accessibility_trusted: false,
        message: Some("rexkit companion is only supported on macOS".into()),
    })
}

/// Atomically ensure a single up-to-date detached `rexkit companion` process is running.
///
/// Uses an advisory file lock (`companion.lock`) so concurrent `rex config reload` calls never
/// spawn duplicate instances. If the existing companion matches the current binary path, binary
/// mtime, and config fingerprint, returns `action = "already_running"` with zero side effects.
#[cfg(target_os = "macos")]
pub fn ensure_companion_running(cfg: &Config) -> Result<CompanionStatus> {
    let _guard = unix_proc::FileLock::acquire_blocking(&companion_control_lock_path())?;
    let pid_path = companion_pid_path();
    let log_path = companion_log_path();
    let (_exe_path, current_exe, current_mtime) = current_exe_identity()?;
    let current_fp = config_fingerprint(cfg);

    let mut was_restarted = false;
    if let Some(rec) = read_pid_record(&pid_path) {
        if unix_proc::is_companion_process_alive(rec.pid) {
            let same_binary = rec.exe == current_exe && rec.exe_mtime_secs == current_mtime;
            let same_config = rec.config_fingerprint.as_deref() == Some(current_fp.as_str());
            if same_binary && same_config {
                return Ok(CompanionStatus {
                    running: true,
                    pid: Some(rec.pid),
                    exe: Some(rec.exe),
                    pid_file: pid_path.display().to_string(),
                    action: "already_running".into(),
                    log_file: log_path.display().to_string(),
                    accessibility_trusted: ax::is_process_trusted(),
                    message: None,
                });
            }
            unix_proc::terminate_companion_pid(rec.pid);
            let _ = fs::remove_file(&pid_path);
            was_restarted = true;
        } else {
            let _ = fs::remove_file(&pid_path);
        }
    }

    spawn_detached_companion_locked(cfg, was_restarted)
}

#[cfg(not(target_os = "macos"))]
pub fn ensure_companion_running(_cfg: &Config) -> Result<CompanionStatus> {
    companion_status()
}

/// Stop any running `rexkit companion` instance cleanly and remove its PID file.
#[cfg(target_os = "macos")]
pub fn stop_companion() -> Result<CompanionStatus> {
    let _guard = unix_proc::FileLock::acquire_blocking(&companion_control_lock_path())?;
    let pid_path = companion_pid_path();
    let log_path = companion_log_path();
    let trusted = ax::is_process_trusted();

    if let Some(rec) = read_pid_record(&pid_path) {
        let stopped = unix_proc::terminate_companion_pid(rec.pid);
        let _ = fs::remove_file(&pid_path);
        if stopped {
            return Ok(CompanionStatus {
                running: false,
                pid: Some(rec.pid),
                exe: (!rec.exe.is_empty()).then_some(rec.exe),
                pid_file: pid_path.display().to_string(),
                action: "stopped".into(),
                log_file: log_path.display().to_string(),
                accessibility_trusted: trusted,
                message: None,
            });
        }
    } else if pid_path.exists() {
        let _ = fs::remove_file(&pid_path);
    }

    Ok(CompanionStatus {
        running: false,
        pid: None,
        exe: None,
        pid_file: pid_path.display().to_string(),
        action: "not_running".into(),
        log_file: log_path.display().to_string(),
        accessibility_trusted: trusted,
        message: None,
    })
}

#[cfg(not(target_os = "macos"))]
pub fn stop_companion() -> Result<CompanionStatus> {
    companion_status()
}

/// Atomically toggle the `rexkit companion` helper between running and stopped.
#[cfg(target_os = "macos")]
pub fn toggle_companion(cfg: &Config) -> Result<CompanionStatus> {
    let _guard = unix_proc::FileLock::acquire_blocking(&companion_control_lock_path())?;
    let pid_path = companion_pid_path();
    let log_path = companion_log_path();
    let trusted = ax::is_process_trusted();

    if let Some(rec) = read_pid_record(&pid_path) {
        if unix_proc::is_companion_process_alive(rec.pid) {
            unix_proc::terminate_companion_pid(rec.pid);
            let _ = fs::remove_file(&pid_path);
            return Ok(CompanionStatus {
                running: false,
                pid: Some(rec.pid),
                exe: (!rec.exe.is_empty()).then_some(rec.exe),
                pid_file: pid_path.display().to_string(),
                action: "stopped".into(),
                log_file: log_path.display().to_string(),
                accessibility_trusted: trusted,
                message: None,
            });
        }
        let _ = fs::remove_file(&pid_path);
    }

    spawn_detached_companion_locked(cfg, false)
}

#[cfg(not(target_os = "macos"))]
pub fn toggle_companion(_cfg: &Config) -> Result<CompanionStatus> {
    companion_status()
}

#[derive(Debug, Default)]
struct CachedBlocks {
    blocks: Vec<FlatBlock>,
    fetched_at: Option<Instant>,
}

#[derive(Debug, Clone)]
pub struct CachedBlockContext {
    pub context: BlockPathContext,
    pub columns: Option<usize>,
}

#[derive(Debug, Clone)]
struct CachedContextEntry {
    entry: CachedBlockContext,
    fetched_at: Instant,
}

/// Short-TTL, stale-while-revalidate cache mapping Rex AX `(window_title, block_label)`
/// pairs to their resolved `BlockPathContext` and terminal column count, preventing `rex`
/// CLI calls from ever blocking macOS `CGEventTap` callbacks.
pub struct RexContextCache {
    client: RexClient,
    blocks: RwLock<CachedBlocks>,
    contexts: RwLock<HashMap<(String, String), CachedContextEntry>>,
    ttl: Duration,
    refreshing_blocks: AtomicBool,
}

impl RexContextCache {
    pub fn new(client: RexClient) -> Self {
        Self {
            client,
            blocks: RwLock::new(CachedBlocks::default()),
            contexts: RwLock::new(HashMap::new()),
            ttl: BLOCK_CACHE_TTL,
            refreshing_blocks: AtomicBool::new(false),
        }
    }

    /// Pre-warm the block list in the background so the first hover is fast.
    pub fn warm_async(self: &Arc<Self>) {
        self.trigger_block_refresh_async();
    }

    /// Strictly non-blocking cache lookup (never spawns a `rex` subprocess).
    /// Safe to call from latency-sensitive paths.
    pub fn get_cached_nonblocking(
        self: &Arc<Self>,
        window_title: Option<&str>,
        block_label: Option<&str>,
    ) -> Option<CachedBlockContext> {
        let matched = {
            let guard = self.blocks.read().ok()?;
            let is_stale = guard
                .fetched_at
                .map(|t| t.elapsed() > self.ttl)
                .unwrap_or(true);
            if is_stale {
                self.trigger_block_refresh_async();
            }
            match_block(&guard.blocks, window_title, block_label).cloned()
        }?;

        let key = (matched.session_id.clone(), matched.block_id.clone());
        let cached = self
            .contexts
            .read()
            .ok()
            .and_then(|map| map.get(&key).cloned());
        match cached {
            Some(item) => {
                if item.fetched_at.elapsed() > self.ttl {
                    self.trigger_context_refresh_async(key.0, key.1);
                }
                Some(item.entry)
            }
            None => {
                self.trigger_context_refresh_async(key.0, key.1);
                None
            }
        }
    }

    /// Lookup context for a hover probe (called from background hover worker).
    /// Serves fresh or recently-stale entries immediately while refreshing asynchronously;
    /// falls back to synchronous fetch only on a cold miss.
    pub fn get_context_for_hit(
        self: &Arc<Self>,
        window_title: Option<&str>,
        block_label: Option<&str>,
    ) -> Option<CachedBlockContext> {
        let matched = self.resolve_flat_block(window_title, block_label)?;
        let key = (matched.session_id.clone(), matched.block_id.clone());

        if let Some(item) = self
            .contexts
            .read()
            .ok()
            .and_then(|map| map.get(&key).cloned())
        {
            let age = item.fetched_at.elapsed();
            if age <= self.ttl {
                return Some(item.entry);
            }
            if age <= STALE_SERVE_MAX {
                self.trigger_context_refresh_async(key.0, key.1);
                return Some(item.entry);
            }
        }

        // Cold miss: fetch synchronously on the hover worker thread and populate cache.
        let context = self
            .client
            .resolve_block_context(&matched.session_id, &matched.block_id)
            .ok()?;
        let columns = self
            .client
            .terminal_size(&matched.session_id, &matched.block_id)
            .ok()
            .map(|s| s.columns as usize)
            .filter(|&c| c > 0);
        let entry = CachedBlockContext { context, columns };
        if let Ok(mut map) = self.contexts.write() {
            map.insert(
                key,
                CachedContextEntry {
                    entry: entry.clone(),
                    fetched_at: Instant::now(),
                },
            );
        }
        Some(entry)
    }

    fn resolve_flat_block(
        self: &Arc<Self>,
        window_title: Option<&str>,
        block_label: Option<&str>,
    ) -> Option<FlatBlock> {
        let (cached_match, needs_sync_fetch, needs_async_refresh) = {
            let guard = self.blocks.read().ok()?;
            let age = guard.fetched_at.map(|t| t.elapsed());
            let found = match_block(&guard.blocks, window_title, block_label).cloned();
            match (found, age) {
                (Some(b), Some(a)) if a <= self.ttl => (Some(b), false, false),
                (Some(b), Some(a)) if a <= STALE_SERVE_MAX => (Some(b), false, true),
                _ => (None, true, false),
            }
        };

        if needs_async_refresh {
            self.trigger_block_refresh_async();
        }
        if let Some(b) = cached_match {
            return Some(b);
        }
        if !needs_sync_fetch {
            return None;
        }

        if let Ok(fresh_blocks) = self.client.list_all_blocks() {
            let found = match_block(&fresh_blocks, window_title, block_label).cloned();
            if let Ok(mut guard) = self.blocks.write() {
                guard.blocks = fresh_blocks;
                guard.fetched_at = Some(Instant::now());
            }
            return found;
        }
        None
    }

    fn trigger_block_refresh_async(self: &Arc<Self>) {
        if self
            .refreshing_blocks
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let this = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name("rexkit-companion-refresh".into())
            .spawn(move || {
                if let Ok(fresh) = this.client.list_all_blocks() {
                    if let Ok(mut guard) = this.blocks.write() {
                        guard.blocks = fresh;
                        guard.fetched_at = Some(Instant::now());
                    }
                }
                this.refreshing_blocks.store(false, Ordering::SeqCst);
            });
    }

    fn trigger_context_refresh_async(self: &Arc<Self>, session_id: String, block_id: String) {
        let this = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name("rexkit-companion-ctx".into())
            .spawn(move || {
                if let Ok(context) = this.client.resolve_block_context(&session_id, &block_id) {
                    let columns = this
                        .client
                        .terminal_size(&session_id, &block_id)
                        .ok()
                        .map(|s| s.columns as usize)
                        .filter(|&c| c > 0);
                    if let Ok(mut map) = this.contexts.write() {
                        map.insert(
                            (session_id, block_id),
                            CachedContextEntry {
                                entry: CachedBlockContext { context, columns },
                                fetched_at: Instant::now(),
                            },
                        );
                    }
                }
            });
    }
}

/// Disambiguate a hovered Rex terminal pane among all blocks across all sessions using
/// the AXWindow title (`"<window_label> - <session_label>"`) and parent AXGroup `block_label`.
pub fn match_block<'a>(
    blocks: &'a [FlatBlock],
    window_title: Option<&str>,
    block_label: Option<&str>,
) -> Option<&'a FlatBlock> {
    if blocks.is_empty() {
        return None;
    }

    let win_title = window_title.map(str::trim).filter(|s| !s.is_empty());
    let blk_label = block_label.map(str::trim).filter(|s| !s.is_empty());

    // Rex formats window titles as "<tab_label> - <session_label>".
    // Because either side may itself contain " - ", collect all candidate splits.
    let mut title_splits: Vec<(&str, &str)> = Vec::new();
    if let Some(t) = win_title {
        for (idx, _) in t.match_indices(" - ") {
            let left = t[..idx].trim();
            let right = t[idx + 3..].trim();
            if !left.is_empty() && !right.is_empty() {
                title_splits.push((left, right));
            }
        }
    }

    let mut best: Option<(i32, &'a FlatBlock)> = None;

    for b in blocks {
        let mut score: i32 = 0;

        if let Some(lbl) = blk_label {
            if b.block_label == lbl {
                score += 100;
            }
        }

        if let Some(t) = win_title {
            if title_splits
                .iter()
                .any(|&(tab, sess)| tab == b.window_label && sess == b.session_label)
            {
                score += 70;
            } else {
                let sess_match = b.session_label == t
                    || title_splits.iter().any(|&(_, sess)| sess == b.session_label);
                let win_match = b.window_label == t
                    || title_splits.iter().any(|&(tab, _)| tab == b.window_label);
                if sess_match {
                    score += 30;
                }
                if win_match {
                    score += 30;
                }
            }
        }

        if b.is_active_window {
            score += 4;
        }
        if b.is_focused {
            score += 2;
        }

        match best {
            None => best = Some((score, b)),
            Some((best_score, _)) if score > best_score => best = Some((score, b)),
            _ => {}
        }
    }

    best.map(|(_, b)| b)
}

/// Probe macOS Accessibility permissions and Rex.app `AXTextArea` capabilities.
#[cfg(target_os = "macos")]
pub fn probe_rex_ax() -> Result<Value> {
    ax::probe_rex_ax()
}

/// Non-macOS stub for `probe_rex_ax`.
#[cfg(not(target_os = "macos"))]
pub fn probe_rex_ax() -> Result<Value> {
    Ok(serde_json::json!({
        "platform": std::env::consts::OS,
        "supported": false,
        "accessibility_trusted": false,
        "ax_trusted": false,
        "rex_running": false,
        "rex_pid": null,
        "ok": false,
        "reason": "Accessibility companion is only supported on macOS"
    }))
}

/// Run the foreground macOS `Cmd+Hover` / `Cmd+Click` companion process.
///
/// Acquires an exclusive single-instance lock (`companion.run.lock`), writes `companion.pid`,
/// and cleans up the PID file on clean exit.
#[cfg(target_os = "macos")]
pub fn run_companion(cfg: Config) -> Result<()> {
    if !ax::is_process_trusted() {
        return Err(anyhow!(
            "macOS Accessibility permission is required for `rexkit companion`. \
             Enable it in System Settings -> Privacy & Security -> Accessibility."
        ));
    }

    let _run_lock = match unix_proc::FileLock::try_acquire_nonblocking(&companion_run_lock_path())? {
        Some(lock) => lock,
        None => {
            return Err(anyhow!(
                "another `rexkit companion` instance is already running"
            ));
        }
    };

    let pid = std::process::id();
    let (_exe_path, exe_str, mtime) = current_exe_identity()?;
    let pid_path = companion_pid_path();
    let record = PidRecord {
        pid,
        exe: exe_str,
        exe_mtime_secs: mtime,
        config_fingerprint: Some(config_fingerprint(&cfg)),
    };
    write_pid_record(&pid_path, &record)?;
    let _pid_guard = PidFileGuard {
        path: pid_path,
        pid,
    };

    let cache = Arc::new(RexContextCache::new(RexClient::new()));
    cache.warm_async();
    tap::run_event_loop(cfg, cache)
}

/// Non-macOS stub for `run_companion`.
#[cfg(not(target_os = "macos"))]
pub fn run_companion(_cfg: Config) -> Result<()> {
    Err(anyhow!("`rexkit companion` is only supported on macOS"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_block(
        session_id: &str,
        session_label: &str,
        window_id: &str,
        window_label: &str,
        block_id: &str,
        block_label: &str,
        is_active_window: bool,
        is_focused: bool,
    ) -> FlatBlock {
        FlatBlock {
            host: "local".into(),
            session_id: session_id.into(),
            session_label: session_label.into(),
            window_id: window_id.into(),
            window_label: window_label.into(),
            block_id: block_id.into(),
            block_label: block_label.into(),
            flavor: "com.superlogical.terminal.shell".into(),
            is_active_window,
            is_focused,
        }
    }

    #[test]
    fn match_block_disambiguates_duplicate_block_labels_across_sessions() {
        let blocks = vec![
            mk_block("s1", "work", "w1", "api", "b1", "shell", true, true),
            mk_block("s2", "personal", "w2", "docs", "b2", "shell", false, false),
        ];

        let hit = match_block(&blocks, Some("docs - personal"), Some("shell")).unwrap();
        assert_eq!(hit.block_id, "b2");
        assert_eq!(hit.session_id, "s2");
    }

    #[test]
    fn match_block_disambiguates_split_panes_in_same_window() {
        let blocks = vec![
            mk_block("s1", "dev", "w1", "backend", "b1", "server", true, true),
            mk_block("s1", "dev", "w1", "backend", "b2", "logs", true, false),
        ];

        // Hovering the unfocused split pane must still match "logs" instead of focused "server".
        let hit = match_block(&blocks, Some("backend - dev"), Some("logs")).unwrap();
        assert_eq!(hit.block_id, "b2");
    }

    #[test]
    fn match_block_handles_hyphenated_window_and_session_names() {
        let blocks = vec![
            mk_block("s1", "team - main", "w1", "app - frontend", "b1", "editor", false, false),
            mk_block("s2", "main", "w2", "app", "b2", "editor", true, true),
        ];

        let hit = match_block(&blocks, Some("app - frontend - team - main"), Some("editor")).unwrap();
        assert_eq!(hit.block_id, "b1");
    }

    #[test]
    fn match_block_falls_back_to_active_focused_when_ax_labels_missing() {
        let blocks = vec![
            mk_block("s1", "dev", "w1", "tab1", "b1", "a", false, false),
            mk_block("s1", "dev", "w2", "tab2", "b2", "b", true, true),
        ];

        let hit = match_block(&blocks, None, None).unwrap();
        assert_eq!(hit.block_id, "b2");
    }

    #[test]
    fn pid_record_roundtrip_and_plain_pid_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("companion.pid");
        let rec = PidRecord {
            pid: 4242,
            exe: "/usr/local/bin/rexkit".into(),
            exe_mtime_secs: Some(1_700_000_000),
            config_fingerprint: Some("{\"a\":1}".into()),
        };
        write_pid_record(&path, &rec).unwrap();
        assert_eq!(read_pid_record(&path), Some(rec));

        // Legacy plain integer pid file
        fs::write(&path, "9876\n").unwrap();
        let parsed = read_pid_record(&path).unwrap();
        assert_eq!(parsed.pid, 9876);
        assert!(parsed.exe.is_empty());

        // Guard only removes matching pid
        remove_pid_if_matches(&path, 1111);
        assert!(path.exists());
        remove_pid_if_matches(&path, 9876);
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn file_lock_prevents_concurrent_nonblocking_acquisition() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("test.lock");
        let first = unix_proc::FileLock::try_acquire_nonblocking(&lock_path)
            .unwrap()
            .expect("first lock should succeed");
        let second = unix_proc::FileLock::try_acquire_nonblocking(&lock_path).unwrap();
        assert!(second.is_none(), "second non-blocking lock must fail while held");
        drop(first);
        let third = unix_proc::FileLock::try_acquire_nonblocking(&lock_path).unwrap();
        assert!(third.is_some(), "lock should be re-acquirable after drop");
    }
}
