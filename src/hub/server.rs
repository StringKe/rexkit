use crate::hub::{
    AskRequest, DispatchRequest, FocusRequest, GateCreateRequest, GateResolveRequest, HubService,
    InspectRequest, ListFilter, MailCheckRequest, MailSendRequest, PatrolRequest, RunCreateRequest,
    SendRequest, SpawnRequest, TaskCreateRequest, TaskUpdateRequest, WorkerDoneRequest,
    WorkerStartRequest, desk,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct HubServerOptions {
    pub listen: String,
    pub allowed_logins: Vec<String>,
}

impl Default for HubServerOptions {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:7298".to_string(),
            allowed_logins: Vec::new(),
        }
    }
}

pub struct HubServerHandle {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl HubServerHandle {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn stop(mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for HubServerHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Validate that the listen address resolves exclusively to a loopback interface
/// (`127.0.0.1`, `::1`, or `localhost`), since `hub serve` is designed to sit behind
/// `tailscale serve --bg --https=7298`.
pub fn validate_loopback_addr(listen: &str) -> Result<SocketAddr> {
    let addrs: Vec<SocketAddr> = listen
        .to_socket_addrs()
        .with_context(|| format!("invalid listen address: `{listen}`"))?
        .collect();
    ensure!(!addrs.is_empty(), "listen address resolved to no sockets");
    let chosen = addrs
        .iter()
        .find(|a| a.is_ipv4() && a.ip().is_loopback())
        .or_else(|| addrs.iter().find(|a| a.ip().is_loopback()))
        .copied()
        .ok_or_else(|| {
            anyhow!(
                "hub serve only binds to localhost/loopback (got `{listen}`); expose externally via `tailscale serve --bg --https=7298 http://127.0.0.1:7298`"
            )
        })?;
    Ok(chosen)
}

pub fn start_hub_server(svc: HubService, opts: HubServerOptions) -> Result<HubServerHandle> {
    let bind_addr = validate_loopback_addr(&opts.listen)?;
    let listener = TcpListener::bind(bind_addr)
        .with_context(|| format!("failed to bind hub server on {bind_addr}"))?;
    let local_addr = listener.local_addr()?;
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_bg = Arc::clone(&shutdown);
    let svc = Arc::new(svc.without_remote());
    let allowed_logins = Arc::new(
        opts.allowed_logins
            .into_iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>(),
    );

    let thread = thread::spawn(move || {
        for incoming in listener.incoming() {
            if shutdown_bg.load(Ordering::SeqCst) {
                break;
            }
            let Ok(stream) = incoming else {
                continue;
            };
            let svc_c = Arc::clone(&svc);
            let logins_c = Arc::clone(&allowed_logins);
            thread::spawn(move || {
                let _ = handle_connection(stream, &svc_c, &logins_c);
            });
        }
    });

    Ok(HubServerHandle {
        addr: local_addr,
        shutdown,
        thread: Some(thread),
    })
}

pub fn run_hub_server(svc: HubService, opts: HubServerOptions) -> Result<()> {
    let handle = start_hub_server(svc, opts)?;
    eprintln!(
        "rexkit hub serve listening on {} (proxy via: tailscale serve --bg --https=7298 http://{})",
        handle.addr(),
        handle.addr()
    );
    if let Some(thread) = handle.thread.as_ref() {
        let _ = thread;
    }
    // Block foreground thread until process terminates
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}

fn handle_connection(
    stream: TcpStream,
    svc: &HubService,
    allowed_logins: &[String],
) -> Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);

    let mut req_line = String::new();
    let n = reader.read_line(&mut req_line)?;
    if n == 0 || req_line.trim().is_empty() {
        return Ok(());
    }
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 2 {
        write_json_response(&mut writer, 400, &json!({"ok": false, "error": "malformed HTTP request"}))?;
        return Ok(());
    }
    let method = parts[0];
    let raw_target = parts[1];
    let path = raw_target.split('?').next().unwrap_or(raw_target);

    let mut headers: HashMap<String, String> = HashMap::new();
    let mut header_bytes = req_line.len();
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        header_bytes += read;
        if header_bytes > MAX_HEADER_BYTES {
            write_json_response(&mut writer, 431, &json!({"ok": false, "error": "headers too large"}))?;
            return Ok(());
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let body = if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        read_chunked(&mut reader)?
    } else if let Some(len_str) = headers.get("content-length") {
        let len = len_str.parse::<usize>().unwrap_or(0);
        if len > MAX_BODY_BYTES {
            write_json_response(&mut writer, 413, &json!({"ok": false, "error": "payload too large"}))?;
            return Ok(());
        }
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf)?;
        buf
    } else {
        Vec::new()
    };

    // Tailscale identity header check
    let ts_login = headers
        .get("tailscale-user-login")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    if path != "/health" && !allowed_logins.is_empty() {
        let authorized = ts_login
            .as_deref()
            .is_some_and(|login| allowed_logins.iter().any(|a| a == login));
        if !authorized {
            write_json_response(
                &mut writer,
                403,
                &json!({
                    "ok": false,
                    "error": "forbidden: missing or unauthorized Tailscale-User-Login header"
                }),
            )?;
            return Ok(());
        }
    }

    let x_rex_host = headers
        .get("x-rex-host")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let x_rex_block = headers
        .get("x-rex-block")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let (status, response_val) = desk::with_actor_override(x_rex_host, x_rex_block, || {
        dispatch_route(svc, method, path, &body, ts_login.as_deref())
    });

    write_json_response(&mut writer, status, &response_val)?;
    Ok(())
}

fn read_chunked<R: BufRead>(reader: &mut R) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        let n = reader.read_line(&mut size_line)?;
        if n == 0 {
            break;
        }
        let size_hex = size_line.trim().split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)?;
        if size == 0 {
            let mut trailer = String::new();
            let _ = reader.read_line(&mut trailer);
            break;
        }
        if out.len() + size > MAX_BODY_BYTES {
            bail!("chunked payload exceeds max body size");
        }
        let mut chunk = vec![0u8; size];
        reader.read_exact(&mut chunk)?;
        out.extend_from_slice(&chunk);
        let mut crlf = [0u8; 2];
        let _ = reader.read_exact(&mut crlf);
    }
    Ok(out)
}

fn write_json_response<W: Write>(writer: &mut W, status: u16, body: &Value) -> Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        _ => "Internal Server Error",
    };
    let bytes = serde_json::to_vec(body)?;
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    writer.write_all(header.as_bytes())?;
    writer.write_all(&bytes)?;
    writer.flush()?;
    Ok(())
}

fn parse_body<T: for<'de> Deserialize<'de>>(body: &[u8]) -> Result<T> {
    if body.is_empty() {
        serde_json::from_str("{}").context("invalid empty JSON body")
    } else {
        serde_json::from_slice(body).context("invalid JSON request body")
    }
}

fn ok_json<T: serde::Serialize>(res: Result<T>) -> (u16, Value) {
    match res {
        Ok(v) => match serde_json::to_value(v) {
            Ok(val) => (200, json!({"ok": true, "result": val})),
            Err(e) => (500, json!({"ok": false, "error": e.to_string()})),
        },
        Err(e) => (400, json!({"ok": false, "error": e.to_string()})),
    }
}

#[derive(Deserialize)]
struct DeskHttpRequest {
    action: String,
    #[serde(default = "default_json_obj")]
    data: Value,
    #[serde(default)]
    preview: bool,
}

fn default_json_obj() -> Value {
    json!({})
}

#[derive(Deserialize)]
struct DispatchIdRequest {
    dispatch_id: String,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    agent: Option<String>,
}

#[derive(Deserialize)]
struct RunIdRequest {
    run_id: String,
}

#[derive(Deserialize)]
struct OptionalRunRequest {
    #[serde(default)]
    run_id: Option<String>,
    #[serde(default = "default_true_bool")]
    open_only: bool,
}

fn default_true_bool() -> bool {
    true
}

#[derive(Deserialize)]
struct SetHostCapsRequest {
    host: String,
    #[serde(default)]
    capabilities: Vec<String>,
    #[serde(default)]
    notes: Option<String>,
}

fn dispatch_route(
    svc: &HubService,
    method: &str,
    path: &str,
    body: &[u8],
    ts_login: Option<&str>,
) -> (u16, Value) {
    match (method, path) {
        ("GET", "/health") => (
            200,
            json!({
                "ok": true,
                "result": {
                    "status": "ok",
                    "version": env!("CARGO_PKG_VERSION"),
                    "host": svc.rex_client().host_name(),
                    "tailscale_login": ts_login,
                }
            }),
        ),
        ("GET", "/api/v1/hosts") => ok_json(svc.list_hosts()),
        ("POST", "/api/v1/hosts/capabilities") => {
            ok_json(parse_body::<SetHostCapsRequest>(body).and_then(|req| {
                svc.set_host_capabilities(&req.host, &req.capabilities, req.notes.as_deref())
            }))
        }
        ("POST", "/api/v1/desk") => ok_json(
            parse_body::<DeskHttpRequest>(body)
                .and_then(|req| svc.desk(&req.action, req.data, req.preview)),
        ),
        ("POST", "/api/v1/list") => {
            ok_json(parse_body::<ListFilter>(body).and_then(|req| svc.list(req)))
        }
        ("POST", "/api/v1/inspect") => {
            ok_json(parse_body::<InspectRequest>(body).and_then(|req| svc.inspect(req)))
        }
        ("POST", "/api/v1/patrol") => {
            ok_json(parse_body::<PatrolRequest>(body).and_then(|req| svc.patrol(req)))
        }
        ("POST", "/api/v1/send") => {
            ok_json(parse_body::<SendRequest>(body).and_then(|req| svc.send(req)))
        }
        ("POST", "/api/v1/dispatch") => {
            ok_json(parse_body::<DispatchRequest>(body).and_then(|req| svc.dispatch(req)))
        }
        ("POST", "/api/v1/spawn") => {
            ok_json(parse_body::<SpawnRequest>(body).and_then(|req| svc.spawn(req)))
        }
        ("POST", "/api/v1/focus") => {
            ok_json(parse_body::<FocusRequest>(body).and_then(|req| svc.focus(req)))
        }
        ("POST", "/api/v1/mail/send") => {
            ok_json(parse_body::<MailSendRequest>(body).and_then(|req| svc.mail_send(req)))
        }
        ("POST", "/api/v1/mail/check") => {
            ok_json(parse_body::<MailCheckRequest>(body).and_then(|req| svc.mail_check(req)))
        }
        ("POST", "/api/v1/worker/start") => {
            ok_json(parse_body::<WorkerStartRequest>(body).and_then(|req| svc.worker_start(req)))
        }
        ("POST", "/api/v1/worker/done") => {
            ok_json(parse_body::<WorkerDoneRequest>(body).and_then(|req| svc.worker_done(req)))
        }
        ("POST", "/api/v1/worker/show") => ok_json(
            parse_body::<DispatchIdRequest>(body).and_then(|req| svc.worker_show(&req.dispatch_id)),
        ),
        ("POST", "/api/v1/worker/read") => ok_json(
            parse_body::<DispatchIdRequest>(body)
                .and_then(|req| svc.worker_read(&req.dispatch_id, req.limit)),
        ),
        ("POST", "/api/v1/worker/release") => ok_json(
            parse_body::<DispatchIdRequest>(body)
                .and_then(|req| svc.worker_release(&req.dispatch_id)),
        ),
        ("POST", "/api/v1/worker/retry") => ok_json(
            parse_body::<DispatchIdRequest>(body)
                .and_then(|req| svc.worker_retry(&req.dispatch_id, req.agent)),
        ),
        ("POST", "/api/v1/worker/stop") => ok_json(
            parse_body::<DispatchIdRequest>(body).and_then(|req| svc.worker_stop(&req.dispatch_id)),
        ),
        ("POST", "/api/v1/run/create") => {
            ok_json(parse_body::<RunCreateRequest>(body).and_then(|req| svc.run_create(req)))
        }
        ("POST", "/api/v1/run/list") => ok_json(svc.run_list()),
        ("POST", "/api/v1/run/show") => {
            ok_json(parse_body::<RunIdRequest>(body).and_then(|req| svc.run_show(&req.run_id)))
        }
        ("POST", "/api/v1/task/create") => {
            ok_json(parse_body::<TaskCreateRequest>(body).and_then(|req| svc.task_create(req)))
        }
        ("POST", "/api/v1/task/list") => ok_json(
            parse_body::<OptionalRunRequest>(body)
                .and_then(|req| svc.task_list(req.run_id.as_deref())),
        ),
        ("POST", "/api/v1/task/update") => {
            ok_json(parse_body::<TaskUpdateRequest>(body).and_then(|req| svc.task_update(req)))
        }
        ("POST", "/api/v1/ask") => {
            ok_json(parse_body::<AskRequest>(body).and_then(|req| svc.ask(req)))
        }
        ("POST", "/api/v1/gate/create") => {
            ok_json(parse_body::<GateCreateRequest>(body).and_then(|req| svc.gate_create(req)))
        }
        ("POST", "/api/v1/gate/resolve") => {
            ok_json(parse_body::<GateResolveRequest>(body).and_then(|req| svc.gate_resolve(req)))
        }
        ("POST", "/api/v1/gate/list") => ok_json(
            parse_body::<OptionalRunRequest>(body)
                .and_then(|req| svc.gate_list(req.run_id.as_deref(), req.open_only)),
        ),
        _ => (
            404,
            json!({"ok": false, "error": format!("unknown route: {method} {path}")}),
        ),
    }
}
