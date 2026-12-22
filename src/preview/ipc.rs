use crate::config::{Config, PreviewMode};
use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const MAX_IPC_LINE_BYTES: usize = 32 * 1024 * 1024;
const STARTUP_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const STARTUP_POLL_INTERVAL: Duration = Duration::from_millis(50);

fn default_watch() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PreviewOpenOptions {
    #[serde(default)]
    pub mode: Option<PreviewMode>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub block_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub watch: Option<bool>,
    #[serde(default)]
    pub pin: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PreviewRequest {
    MarkdownFile {
        path: PathBuf,
        #[serde(default)]
        anchor: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default = "default_watch")]
        watch: bool,
        #[serde(default)]
        pin: bool,
        #[serde(default)]
        mode: Option<PreviewMode>,
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        block_id: Option<String>,
    },
    MarkdownContent {
        content: String,
        title: String,
        #[serde(default)]
        pin: bool,
        #[serde(default)]
        mode: Option<PreviewMode>,
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        block_id: Option<String>,
    },
    Mermaid {
        code: String,
        title: String,
        #[serde(default)]
        pin: bool,
        #[serde(default)]
        mode: Option<PreviewMode>,
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        block_id: Option<String>,
    },
    HubDashboard {
        #[serde(default)]
        pin: bool,
        #[serde(default)]
        mode: Option<PreviewMode>,
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        block_id: Option<String>,
    },
    DiffReview {
        path: PathBuf,
        #[serde(default)]
        base_ref: Option<String>,
        #[serde(default)]
        target_agent: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        pin: bool,
        #[serde(default)]
        mode: Option<PreviewMode>,
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        block_id: Option<String>,
    },
    Focus,
}

impl PreviewRequest {
    pub fn requested_mode(&self) -> Option<PreviewMode> {
        match self {
            Self::MarkdownFile { mode, .. }
            | Self::MarkdownContent { mode, .. }
            | Self::Mermaid { mode, .. }
            | Self::HubDashboard { mode, .. }
            | Self::DiffReview { mode, .. } => *mode,
            Self::Focus => Some(PreviewMode::Window),
        }
    }

    pub fn set_mode(&mut self, new_mode: Option<PreviewMode>) {
        match self {
            Self::MarkdownFile { mode, .. }
            | Self::MarkdownContent { mode, .. }
            | Self::Mermaid { mode, .. }
            | Self::HubDashboard { mode, .. }
            | Self::DiffReview { mode, .. } => *mode = new_mode,
            Self::Focus => {}
        }
    }

    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::MarkdownFile { session_id, .. }
            | Self::MarkdownContent { session_id, .. }
            | Self::Mermaid { session_id, .. }
            | Self::HubDashboard { session_id, .. }
            | Self::DiffReview { session_id, .. } => session_id.as_deref(),
            Self::Focus => None,
        }
    }

    pub fn block_id(&self) -> Option<&str> {
        match self {
            Self::MarkdownFile { block_id, .. }
            | Self::MarkdownContent { block_id, .. }
            | Self::Mermaid { block_id, .. }
            | Self::HubDashboard { block_id, .. }
            | Self::DiffReview { block_id, .. } => block_id.as_deref(),
            Self::Focus => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PreviewResult {
    pub ok: bool,
    pub tab_id: String,
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl PreviewResult {
    pub fn ok(tab_id: impl Into<String>, mode: impl Into<String>) -> Self {
        Self {
            ok: true,
            tab_id: tab_id.into(),
            mode: mode.into(),
            url: None,
            message: None,
        }
    }

    pub fn err(mode: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            tab_id: String::new(),
            mode: mode.into(),
            url: None,
            message: Some(message.into()),
        }
    }
}

/// Encode a `PreviewRequest` as a single newline-terminated JSON line.
pub fn encode_request(req: &PreviewRequest) -> Result<String> {
    let mut line = serde_json::to_string(req).context("failed to serialize PreviewRequest")?;
    line.push('\n');
    Ok(line)
}

/// Decode a `PreviewRequest` from a single JSON line.
pub fn decode_request(line: &str) -> Result<PreviewRequest> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("empty preview IPC request"));
    }
    serde_json::from_str(trimmed).context("failed to deserialize PreviewRequest")
}

/// Encode a `PreviewResult` as a single newline-terminated JSON line.
pub fn encode_result(res: &PreviewResult) -> Result<String> {
    let mut line = serde_json::to_string(res).context("failed to serialize PreviewResult")?;
    line.push('\n');
    Ok(line)
}

/// Decode a `PreviewResult` from a single JSON line.
pub fn decode_result(line: &str) -> Result<PreviewResult> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("empty preview IPC response"));
    }
    serde_json::from_str(trimmed).context("failed to deserialize PreviewResult")
}

/// Send a `PreviewRequest` to a running preview window via its Unix domain socket.
pub fn send_request_to_socket(
    socket_path: &Path,
    req: &PreviewRequest,
    io_timeout: Duration,
) -> Result<PreviewResult> {
    let mut stream = UnixStream::connect(socket_path)
        .with_context(|| format!("failed to connect to preview socket {}", socket_path.display()))?;
    stream.set_read_timeout(Some(io_timeout)).ok();
    stream.set_write_timeout(Some(io_timeout)).ok();

    let encoded = encode_request(req)?;
    stream
        .write_all(encoded.as_bytes())
        .context("failed to write preview IPC request")?;
    stream.flush().context("failed to flush preview IPC request")?;

    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    let n = read_bounded_line(&mut reader, &mut resp_line, MAX_IPC_LINE_BYTES)?;
    if n == 0 {
        return Err(anyhow!("preview window closed connection without response"));
    }
    decode_result(&resp_line)
}

/// Deliver a `PreviewRequest` directly to the singleton native `WKWebView` preview window,
/// auto-launching `rexkit preview-window` detached if no instance is currently listening.
pub fn open_request_window(req: PreviewRequest, _cfg: &Config) -> Result<PreviewResult> {
    let socket_path = Config::preview_socket_path();
    open_request_at(&socket_path, req, spawn_preview_window_detached)
}

/// Route a `PreviewRequest` according to `req.mode` / `cfg.preview.mode` (`Split` / `Float` / `Window`).
pub fn open_request(req: PreviewRequest, cfg: &Config) -> Result<PreviewResult> {
    crate::preview::embed::open_request_routed(req, cfg)
}

/// Testable core for `open_request_window` with custom socket path and spawner.
pub fn open_request_at<F>(
    socket_path: &Path,
    req: PreviewRequest,
    spawn_fn: F,
) -> Result<PreviewResult>
where
    F: FnOnce() -> Result<()>,
{
    if let Ok(res) = send_request_to_socket(socket_path, &req, Duration::from_secs(3)) {
        return Ok(res);
    }

    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create socket dir {}", parent.display()))?;
    }

    spawn_fn().context("failed to launch rexkit preview-window")?;

    let deadline = Instant::now() + STARTUP_WAIT_TIMEOUT;
    let mut last_err = anyhow!("timed out waiting for preview-window socket");
    while Instant::now() < deadline {
        match send_request_to_socket(socket_path, &req, Duration::from_secs(3)) {
            Ok(res) => return Ok(res),
            Err(err) => {
                last_err = err;
                thread::sleep(STARTUP_POLL_INTERVAL);
            }
        }
    }

    Err(anyhow!(
        "preview-window did not become ready within {:?} ({}): {}",
        STARTUP_WAIT_TIMEOUT,
        socket_path.display(),
        last_err
    ))
}

fn spawn_preview_window_detached() -> Result<()> {
    let exe = std::env::current_exe().context("failed to resolve current rexkit binary")?;
    let mut cmd = Command::new(&exe);
    cmd.arg("preview-window")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    cmd.spawn()
        .with_context(|| format!("failed to spawn detached `{}` preview-window", exe.display()))?;
    Ok(())
}

pub enum BindOutcome {
    Bound {
        listener: UnixListener,
        guard: SocketGuard,
    },
    AlreadyRunning,
}

/// RAII guard that removes the Unix domain socket file when the preview window exits.
pub struct SocketGuard {
    path: PathBuf,
}

impl SocketGuard {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Bind the singleton Unix socket. If another live instance is listening,
/// sends `PreviewRequest::Focus` to it and returns `BindOutcome::AlreadyRunning`.
pub fn bind_ipc_listener(socket_path: &Path) -> Result<BindOutcome> {
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create socket dir {}", parent.display()))?;
    }

    if socket_path.exists() {
        if send_request_to_socket(socket_path, &PreviewRequest::Focus, Duration::from_millis(400))
            .is_ok()
        {
            return Ok(BindOutcome::AlreadyRunning);
        }
        let _ = fs::remove_file(socket_path);
    }

    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("failed to bind preview socket {}", socket_path.display()))?;
    let _ = fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600));

    Ok(BindOutcome::Bound {
        listener,
        guard: SocketGuard {
            path: socket_path.to_path_buf(),
        },
    })
}

/// Spawn a background thread accepting IPC requests on `listener` and dispatching each
/// line to `handler`.
pub fn spawn_ipc_server<F>(listener: UnixListener, handler: F) -> thread::JoinHandle<()>
where
    F: Fn(PreviewRequest) -> PreviewResult + Send + 'static,
{
    thread::Builder::new()
        .name("rexkit-preview-ipc".into())
        .spawn(move || {
            for incoming in listener.incoming() {
                let Ok(stream) = incoming else {
                    break;
                };
                handle_client_stream(stream, &handler);
            }
        })
        .expect("failed to spawn preview IPC server thread")
}

fn handle_client_stream<F>(stream: UnixStream, handler: &F)
where
    F: Fn(PreviewRequest) -> PreviewResult,
{
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let res = match read_bounded_line(&mut reader, &mut line, MAX_IPC_LINE_BYTES) {
        Ok(0) => return,
        Ok(_) => match decode_request(&line) {
            Ok(req) => handler(req),
            Err(err) => PreviewResult::err("ipc", format!("invalid request: {err}")),
        },
        Err(err) => PreviewResult::err("ipc", format!("read failed: {err}")),
    };

    if let Ok(encoded) = encode_result(&res) {
        let _ = writer.write_all(encoded.as_bytes());
        let _ = writer.flush();
    }
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    out: &mut String,
    max_bytes: usize,
) -> Result<usize> {
    let mut total = 0;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(total);
        }
        let newline_pos = buf.iter().position(|&b| b == b'\n');
        let take = match newline_pos {
            Some(pos) => pos + 1,
            None => buf.len(),
        };
        if total + take > max_bytes {
            return Err(anyhow!("IPC message exceeds {} bytes", max_bytes));
        }
        let chunk = std::str::from_utf8(&buf[..take]).context("IPC line is not valid UTF-8")?;
        out.push_str(chunk);
        reader.consume(take);
        total += take;
        if newline_pos.is_some() {
            return Ok(total);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;

    #[test]
    fn roundtrip_all_request_variants() {
        let cases = vec![
            PreviewRequest::MarkdownFile {
                path: PathBuf::from("/tmp/readme.md"),
                anchor: Some("中文标题".into()),
                title: Some("README".into()),
                watch: true,
                pin: false,
                mode: Some(PreviewMode::Split),
                session_id: Some("sess-1".into()),
                block_id: Some("block:1".into()),
            },
            PreviewRequest::MarkdownContent {
                content: "# 标题\n\n```mermaid\ngraph TD\n  A-->B\n```".into(),
                title: "内联文档".into(),
                pin: true,
                mode: Some(PreviewMode::Float),
                session_id: None,
                block_id: None,
            },
            PreviewRequest::Mermaid {
                code: "sequenceDiagram\n  Alice->>Bob: 你好 🚀".into(),
                title: "时序图".into(),
                pin: false,
                mode: None,
                session_id: None,
                block_id: None,
            },
            PreviewRequest::HubDashboard {
                pin: true,
                mode: Some(PreviewMode::Window),
                session_id: None,
                block_id: None,
            },
            PreviewRequest::DiffReview {
                path: PathBuf::from("/tmp/repo"),
                base_ref: Some("origin/main".into()),
                target_agent: Some("worker-1".into()),
                title: Some("Diff Review".into()),
                pin: false,
                mode: Some(PreviewMode::Window),
                session_id: None,
                block_id: None,
            },
            PreviewRequest::Focus,
        ];

        for req in cases {
            let wire = encode_request(&req).unwrap();
            assert!(wire.ends_with('\n'));
            assert_eq!(wire.matches('\n').count(), 1);
            let decoded = decode_request(&wire).unwrap();
            assert_eq!(decoded, req);
        }
    }

    #[test]
    fn roundtrip_preview_result() {
        let res = PreviewResult {
            ok: true,
            tab_id: "tab-1".into(),
            mode: "markdown_file".into(),
            url: Some("rexkit://localhost/index.html".into()),
            message: Some("opened".into()),
        };
        let wire = encode_result(&res).unwrap();
        let decoded = decode_result(&wire).unwrap();
        assert_eq!(decoded, res);
    }

    #[test]
    fn decode_rejects_empty_and_malformed() {
        assert!(decode_request("").is_err());
        assert!(decode_request("   \n").is_err());
        assert!(decode_request("{not json}").is_err());
        assert!(decode_result("").is_err());
        assert!(decode_result("123").is_err());
    }

    #[test]
    fn unix_socket_server_client_roundtrip_and_singleton_detection() {
        let tmp = TempDir::new().unwrap();
        let sock = tmp.path().join("preview.sock");

        let received = Arc::new(Mutex::new(Vec::new()));
        let recv_clone = Arc::clone(&received);

        let BindOutcome::Bound { listener, guard } = bind_ipc_listener(&sock).unwrap() else {
            panic!("expected Bound on fresh socket");
        };

        let _handle = spawn_ipc_server(listener, move |req| {
            recv_clone.lock().unwrap().push(req.clone());
            match req {
                PreviewRequest::Mermaid { title, .. } => PreviewResult::ok("m-1", title),
                PreviewRequest::Focus => PreviewResult::ok("", "focus"),
                _ => PreviewResult::ok("t-1", "other"),
            }
        });

        let resp = send_request_to_socket(
            &sock,
            &PreviewRequest::Mermaid {
                code: "graph LR\n  A-->B".into(),
                title: "demo".into(),
                pin: false,
                mode: None,
                session_id: None,
                block_id: None,
            },
            Duration::from_secs(2),
        )
        .unwrap();
        assert!(resp.ok);
        assert_eq!(resp.tab_id, "m-1");
        assert_eq!(resp.mode, "demo");

        // Second bind must detect live server and send Focus
        let second = bind_ipc_listener(&sock).unwrap();
        assert!(matches!(second, BindOutcome::AlreadyRunning));

        let log = received.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert!(matches!(log[1], PreviewRequest::Focus));

        drop(guard);
        assert!(!sock.exists());
    }

    #[test]
    fn open_request_at_spawns_and_waits_for_socket() {
        let tmp = TempDir::new().unwrap();
        let sock = tmp.path().join("lazy.sock");
        let sock_for_spawn = sock.clone();

        let res = open_request_at(
            &sock,
            PreviewRequest::HubDashboard {
                pin: true,
                mode: Some(PreviewMode::Window),
                session_id: None,
                block_id: None,
            },
            move || {
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(120));
                    if let Ok(BindOutcome::Bound { listener, guard }) =
                        bind_ipc_listener(&sock_for_spawn)
                    {
                        let _h = spawn_ipc_server(listener, |_| {
                            PreviewResult::ok("hub-1", "hub_dashboard")
                        });
                        thread::sleep(Duration::from_millis(400));
                        drop(guard);
                    }
                });
                Ok(())
            },
        )
        .unwrap();

        assert!(res.ok);
        assert_eq!(res.tab_id, "hub-1");
        assert_eq!(res.mode, "hub_dashboard");
    }
}
