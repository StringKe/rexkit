use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[derive(Debug, Clone)]
pub struct RexClient {
    rex_bin: PathBuf,
    server: Option<String>,
}

pub fn default_local_host() -> String {
    "local".to_string()
}

pub fn normalize_host(host: Option<&str>) -> Option<String> {
    host.map(str::trim)
        .filter(|h| !h.is_empty() && !h.eq_ignore_ascii_case("local"))
        .map(ToString::to_string)
}

impl Default for RexClient {
    fn default() -> Self {
        Self::new()
    }
}

impl RexClient {
    pub fn resolve_rex_binary() -> PathBuf {
        if let Some(env_bin) = std::env::var_os("REX_BIN")
            && !env_bin.is_empty()
        {
            return PathBuf::from(env_bin);
        }
        Self::resolve_rex_binary_with(
            std::env::var_os("PATH").as_deref(),
            dirs::home_dir().as_deref(),
        )
    }

    pub(crate) fn resolve_rex_binary_with(
        path_var: Option<&std::ffi::OsStr>,
        home: Option<&std::path::Path>,
    ) -> PathBuf {
        if let Some(pv) = path_var {
            for dir in std::env::split_paths(pv) {
                let cand = dir.join("rex");
                if cand.is_file() {
                    return cand;
                }
            }
        }
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(h) = home {
            candidates.push(
                h.join("Library")
                    .join("Application Support")
                    .join("com.superlogical.rex")
                    .join("RexServer")
                    .join("Versions")
                    .join("Current")
                    .join("Rex Server.app")
                    .join("Contents")
                    .join("MacOS")
                    .join("rex"),
            );
            candidates.push(h.join(".local").join("bin").join("rex"));
        }
        candidates.push(PathBuf::from("/Applications/Rex.app/Contents/MacOS/rex"));
        candidates.push(PathBuf::from("/opt/homebrew/bin/rex"));
        candidates.push(PathBuf::from("/usr/local/bin/rex"));

        for cand in candidates {
            if cand.is_file() {
                return cand;
            }
        }
        PathBuf::from("rex")
    }

    pub fn new() -> Self {
        Self {
            rex_bin: Self::resolve_rex_binary(),
            server: None,
        }
    }

    pub fn rex_bin(&self) -> &PathBuf {
        &self.rex_bin
    }

    pub fn with_binary(path: PathBuf) -> Self {
        Self {
            rex_bin: path,
            server: None,
        }
    }

    pub fn with_host(host: Option<&str>) -> Self {
        Self::new().for_host(host)
    }

    pub fn for_host(&self, host: Option<&str>) -> Self {
        Self {
            rex_bin: self.rex_bin.clone(),
            server: normalize_host(host),
        }
    }

    pub fn server(&self) -> Option<&str> {
        self.server.as_deref()
    }

    pub fn host_name(&self) -> &str {
        self.server.as_deref().unwrap_or("local")
    }

    pub fn is_remote(&self) -> bool {
        self.server.is_some()
    }

    pub fn build_command_args(&self, args: &[&str]) -> Vec<String> {
        let mut out = Vec::with_capacity(args.len() + 2);
        if let Some(ref srv) = self.server {
            out.push("-S".to_string());
            out.push(srv.clone());
        }
        out.extend(args.iter().map(|s| (*s).to_string()));
        out
    }

    pub fn run_raw(&self, args: &[&str]) -> Result<String> {
        let full_args = self.build_command_args(args);
        let out = Command::new(&self.rex_bin)
            .args(&full_args)
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("failed to execute {:?}", self.rex_bin))?;
        if !out.status.success() {
            if crate::hub::scope::Scope::load()?.is_restricted() {
                return Err(anyhow!(
                    "rex {} 执行失败 ({})，受限模式不回显终端数据",
                    args.first().unwrap_or(&""),
                    out.status
                ));
            }
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(anyhow!(
                "rex {} failed ({}): {}",
                full_args.join(" "),
                out.status,
                stderr.trim()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn run_json<T: for<'de> Deserialize<'de>>(&self, args: &[&str]) -> Result<T> {
        let stdout = self.run_raw(args)?;
        serde_json::from_str(&stdout).with_context(|| {
            format!(
                "rex {} 响应不是有效 JSON",
                args.first().unwrap_or(&"")
            )
        })
    }

    pub fn list_hosts(&self) -> Result<Vec<RexHost>> {
        // Always query the local rex daemon's known hosts registry.
        let local = Self {
            rex_bin: self.rex_bin.clone(),
            server: None,
        };
        if let Ok(raw) = local.run_raw(&["hosts", "--json"])
            && let Ok(parsed) = Self::parse_hosts_json(&raw)
        {
            return Ok(parsed);
        }
        let table = local.run_raw(&["hosts"])?;
        Ok(Self::parse_hosts_table(&table))
    }

    pub fn parse_hosts_json(raw: &str) -> Result<Vec<RexHost>> {
        let val: Value = serde_json::from_str(raw).context("rex hosts --json 响应不是有效 JSON")?;
        let mut out = Vec::new();
        if let Some(arr) = val.get("hosts").and_then(|v| v.as_array()) {
            for item in arr {
                let host_obj = item.get("host").unwrap_or(item);
                let label = host_obj
                    .get("label")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_default()
                    .to_string();
                if label.is_empty() {
                    continue;
                }
                let endpoints = host_obj
                    .get("endpoints")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|e| e.as_str().map(ToString::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let id = host_obj
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                let host_id = host_obj
                    .get("host_id")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                let source = item
                    .get("from")
                    .and_then(|v| v.as_str())
                    .or_else(|| host_obj.get("source").and_then(|v| v.as_str()))
                    .unwrap_or("stored")
                    .to_string();
                let updated_at = host_obj
                    .get("updated_at")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                out.push(RexHost {
                    id,
                    label,
                    endpoints,
                    host_id,
                    source,
                    updated_at,
                });
            }
        }
        Ok(out)
    }

    pub fn parse_hosts_table(raw: &str) -> Vec<RexHost> {
        let mut out = Vec::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty()
                || trimmed.starts_with("LABEL")
                || trimmed.starts_with("NAME")
                || trimmed.starts_with("---")
            {
                continue;
            }
            let cols: Vec<&str> = trimmed.split_whitespace().collect();
            if cols.len() < 2 {
                continue;
            }
            let label = cols[0].to_string();
            let source = if cols.len() >= 3 {
                cols[cols.len() - 1].to_string()
            } else {
                "stored".to_string()
            };
            let endpoints_str = if cols.len() >= 3 {
                cols[1..cols.len() - 1].join(" ")
            } else {
                cols[1].to_string()
            };
            let endpoints: Vec<String> = endpoints_str
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect();
            out.push(RexHost {
                id: None,
                label,
                endpoints,
                host_id: None,
                source,
                updated_at: None,
            });
        }
        out
    }

    pub fn whoami(&self) -> Result<Whoami> {
        self.run_json(&["whoami", "--json"])
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionSummary>> {
        let resp: SessionListResponse = self.run_json(&["list", "--json"])?;
        Ok(resp.sessions)
    }

    pub fn inspect_session(&self, session_id: &str) -> Result<SessionView> {
        self.run_json(&["session", "inspect", session_id, "--json"])
    }

    pub fn block_call<T: for<'de> Deserialize<'de>>(
        &self,
        session_id: &str,
        block_id: &str,
        method: &str,
        args: Value,
    ) -> Result<T> {
        if !matches!(method, "process" | "program_resume_records") {
            crate::hub::scope::Scope::load()?.verify(self, session_id, block_id)?;
        }
        let args_str = serde_json::to_string(&args)?;
        self.run_json(&[
            "block",
            "call",
            "-s",
            session_id,
            "-b",
            block_id,
            method,
            &args_str,
        ])
    }

    pub fn terminal_process(&self, session_id: &str, block_id: &str) -> Result<TerminalProcess> {
        self.block_call(session_id, block_id, "process", json!({}))
    }

    pub fn terminal_pwd(&self, session_id: &str, block_id: &str) -> Result<TerminalPwd> {
        self.block_call(session_id, block_id, "pwd", json!({}))
    }

    pub fn terminal_program_status(
        &self,
        session_id: &str,
        block_id: &str,
    ) -> Result<ProgramStatusResponse> {
        self.block_call(session_id, block_id, "program_status", json!({}))
    }

    pub fn terminal_resume_records(
        &self,
        session_id: &str,
        block_id: &str,
    ) -> Result<ResumeRecordsResponse> {
        self.block_call(session_id, block_id, "program_resume_records", json!({}))
    }

    pub fn terminal_title(&self, session_id: &str, block_id: &str) -> Result<TerminalTitle> {
        self.block_call(session_id, block_id, "title", json!({}))
    }

    pub fn terminal_size(&self, session_id: &str, block_id: &str) -> Result<TerminalSize> {
        self.block_call(session_id, block_id, "size", json!({}))
    }

    pub(crate) fn build_terminal_format_request(unwrap: bool, trim: bool, live_only: bool) -> Value {
        let mut req = json!({
            "format": "text",
            "unwrap": unwrap,
            "trim": trim,
        });
        if live_only {
            req["area"] = json!({ "from": { "tag": "active", "x": 0, "y": 0 } });
        }
        req
    }

    pub fn terminal_format(
        &self,
        session_id: &str,
        block_id: &str,
        unwrap: bool,
        trim: bool,
        live_only: bool,
    ) -> Result<String> {
        let req = Self::build_terminal_format_request(unwrap, trim, live_only);
        let resp: Value = self.block_call(session_id, block_id, "format", req)?;
        if let Some(s) = resp.get("text").and_then(|v| v.as_str()) {
            return Ok(s.to_string());
        }
        if let Some(s) = resp.get("content").and_then(|v| v.as_str()) {
            return Ok(s.to_string());
        }
        // Fallback to `rex capture` if blob or alternative field is used
        let mut args = vec!["capture", "-s", session_id, "-b", block_id];
        if trim {
            args.push("--trim");
        }
        if unwrap {
            args.push("--unwrap");
        }
        self.run_raw(&args)
    }

    /// Paste text into terminal without pressing enter (used before settled enter submission).
    pub(crate) fn build_terminal_paste_payload(text: &str) -> Value {
        json!({
            "parts": [
                { "paste": text }
            ]
        })
    }

    pub fn terminal_input_paste(
        &self,
        session_id: &str,
        block_id: &str,
        text: &str,
    ) -> Result<Value> {
        match self.block_call(
            session_id,
            block_id,
            "input",
            Self::build_terminal_paste_payload(text),
        ) {
            Ok(v) => Ok(v),
            Err(err) if err.to_string().contains("has no method \"input\"") => {
                // Fallback for Rex 1.0.x servers (e.g. Linux apt 1.0.1) without `input` block method.
                let bracketed = format!("\x1b[200~{text}\x1b[201~");
                self.run_raw(&["send", "-s", session_id, "-b", block_id, "--", &bracketed])?;
                Ok(json!({"ok": true, "fallback": "send-paste"}))
            }
            Err(err) => Err(err),
        }
    }

    /// Atomic paste + key submission via `com.superlogical.terminal.input`.
    #[allow(dead_code)]
    pub fn terminal_input_paste_enter(
        &self,
        session_id: &str,
        block_id: &str,
        text: &str,
    ) -> Result<Value> {
        self.block_call(
            session_id,
            block_id,
            "input",
            json!({
                "parts": [
                    { "paste": text },
                    { "key": "enter" }
                ]
            }),
        )
    }

    pub fn terminal_send_key(&self, session_id: &str, block_id: &str, key: &str) -> Result<Value> {
        match self.block_call(
            session_id,
            block_id,
            "input",
            json!({ "parts": [{ "key": key }] }),
        ) {
            Ok(v) => Ok(v),
            Err(err) if err.to_string().contains("has no method \"input\"") => {
                let raw = match key.to_ascii_lowercase().as_str() {
                    "enter" | "return" => "\r",
                    "escape" | "esc" => "\x1b",
                    "tab" => "\t",
                    _ => return Err(err),
                };
                self.run_raw(&["send", "-s", session_id, "-b", block_id, "--", raw])?;
                Ok(json!({"ok": true, "fallback": "send-key"}))
            }
            Err(err) => Err(err),
        }
    }

    /// Write raw control bytes directly to a terminal (works on both Rex 1.0.x and 1.1.x).
    /// Used e.g. for `Ctrl+E` + `Ctrl+U` (`\x05\x15`) to clear an input line without sending Escape.
    pub fn terminal_write_raw(&self, session_id: &str, block_id: &str, data: &str) -> Result<Value> {
        match self.block_call(session_id, block_id, "write", json!({ "data": data })) {
            Ok(v) => Ok(v),
            Err(_) => {
                self.run_raw(&["send", "-s", session_id, "-b", block_id, "--", data])?;
                Ok(json!({"ok": true, "fallback": "send-raw"}))
            }
        }
    }

    pub(crate) fn build_focus_args<'a>(session_id: &'a str, block_id: &'a str) -> Vec<&'a str> {
        vec!["focus", "-s", session_id, block_id]
    }

    pub(crate) fn build_client_select_session_args(
        client_id: &str,
        session_id: &str,
        window_id: Option<&str>,
    ) -> Vec<String> {
        let mut args = vec![
            "-C".to_string(),
            client_id.to_string(),
            "do".to_string(),
            "session.select".to_string(),
            format!("session_id={session_id}"),
        ];
        if let Some(wid) = window_id
            && !wid.is_empty()
        {
            args.push(format!("window_id={wid}"));
        }
        args
    }

    pub(crate) fn pick_gui_client_id(clients_json: &Value, session_id: &str) -> Option<String> {
        let clients = clients_json.get("clients")?.as_array()?;
        let is_connected_app = |c: &&Value| {
            let connected = c
                .get("connection_state")
                .and_then(|v| v.as_str())
                .map(|s| s == "connected")
                .unwrap_or(true);
            let is_app = c
                .get("info")
                .and_then(|i| i.get("kind"))
                .and_then(|k| k.as_str())
                .map(|k| k == "app")
                .unwrap_or(false);
            connected && is_app
        };

        let matching = clients.iter().filter(is_connected_app).find(|c| {
            c.get("session_ids")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().any(|s| s.as_str() == Some(session_id)))
                .unwrap_or(false)
        });
        matching
            .or_else(|| clients.iter().find(is_connected_app))
            .and_then(|c| c.get("client_id"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    }

    pub fn focus_block(&self, session_id: &str, block_id: &str) -> Result<()> {
        let args = Self::build_focus_args(session_id, block_id);
        let _ = self.run_raw(&args)?;

        // Best-effort cross-session GUI switch via connected Rex.app client.
        if let Ok(clients_val) = self.run_json::<Value>(&["client", "ls", "--json"])
            && let Some(client_id) = Self::pick_gui_client_id(&clients_val, session_id)
        {
            let window_id = self
                .find_window_for_block(session_id, block_id)
                .ok()
                .flatten();
            let select_args = Self::build_client_select_session_args(
                &client_id,
                session_id,
                window_id.as_deref(),
            );
            let select_refs: Vec<&str> = select_args.iter().map(String::as_str).collect();
            let full_args = self.build_command_args(&select_refs);
            let _ = Command::new(&self.rex_bin)
                .args(&full_args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        Ok(())
    }

    pub fn new_window_in_dir(
        &self,
        session_id: Option<&str>,
        label: &str,
        cwd: &str,
        command: Option<&[String]>,
    ) -> Result<Value> {
        let mut options = json!({ "cwd": cwd });
        if let Some(cmd) = command {
            options["command"] = json!(cmd);
        }
        let sid = match session_id {
            Some(s) => s.to_string(),
            None => self
                .whoami()?
                .session_id
                .ok_or_else(|| anyhow!("no active rex session"))?,
        };
        let payload = json!({
            "session_id": sid,
            "label": label,
            "focus": true,
            "layout": {
                "block": {
                    "flavor": "com.superlogical.terminal.shell",
                    "label": label,
                    "options": options
                }
            }
        });
        let payload_str = serde_json::to_string(&payload)?;
        self.run_json(&["api", "call", "-s", &sid, "session.new_window", &payload_str])
    }

    pub(crate) fn build_new_split_payload(
        session_id: &str,
        anchor_block_id: &str,
        direction: &str,
        ratio: f64,
        label: &str,
        command: &[String],
        cwd: Option<&str>,
    ) -> Value {
        let mut options = json!({ "command": command });
        if let Some(dir) = cwd
            && !dir.is_empty()
        {
            options["cwd"] = json!(dir);
        }
        let clamped_ratio = if ratio.is_finite() {
            ratio.clamp(0.15, 0.85)
        } else {
            0.55
        };
        let mut payload = json!({
            "session_id": session_id,
            "direction": direction,
            "side": "after",
            "ratio": clamped_ratio,
            "focus": true,
            "layout": {
                "block": {
                    "flavor": "com.superlogical.terminal.shell",
                    "label": label,
                    "options": options
                }
            }
        });
        if !anchor_block_id.is_empty() {
            payload["anchor_id"] = json!(anchor_block_id);
        }
        payload
    }

    pub fn new_split_block(
        &self,
        session_id: &str,
        anchor_block_id: &str,
        direction: &str,
        ratio: f64,
        label: &str,
        command: &[String],
        cwd: Option<&str>,
    ) -> Result<Value> {
        let payload = Self::build_new_split_payload(
            session_id,
            anchor_block_id,
            direction,
            ratio,
            label,
            command,
            cwd,
        );
        let payload_str = serde_json::to_string(&payload)?;
        self.run_json(&[
            "api",
            "call",
            "-s",
            session_id,
            "session.new_split",
            &payload_str,
        ])
    }

    pub(crate) fn build_new_layer_payload(
        session_id: &str,
        window_id: Option<&str>,
        bounds: [f64; 4],
        label: &str,
        command: &[String],
        cwd: Option<&str>,
    ) -> Value {
        let mut options = json!({ "command": command });
        if let Some(dir) = cwd
            && !dir.is_empty()
        {
            options["cwd"] = json!(dir);
        }
        let mut payload = json!({
            "session_id": session_id,
            "bounds": bounds,
            "focus": true,
            "layout": {
                "block": {
                    "flavor": "com.superlogical.terminal.shell",
                    "label": label,
                    "options": options
                }
            }
        });
        if let Some(wid) = window_id
            && !wid.is_empty()
        {
            payload["window_id"] = json!(wid);
        }
        payload
    }

    pub fn new_floating_layer(
        &self,
        session_id: &str,
        window_id: Option<&str>,
        bounds: [f64; 4],
        label: &str,
        command: &[String],
        cwd: Option<&str>,
    ) -> Result<Value> {
        let payload =
            Self::build_new_layer_payload(session_id, window_id, bounds, label, command, cwd);
        let payload_str = serde_json::to_string(&payload)?;
        self.run_json(&[
            "api",
            "call",
            "-s",
            session_id,
            "session.new_layer",
            &payload_str,
        ])
    }

    pub(crate) fn build_close_block_payload(session_id: &str, block_id: &str) -> Value {
        json!({
            "session_id": session_id,
            "block_id": block_id,
        })
    }

    pub fn close_block(&self, session_id: &str, block_id: &str) -> Result<Value> {
        crate::hub::scope::Scope::load()?.verify(self, session_id, block_id)?;
        let payload = Self::build_close_block_payload(session_id, block_id);
        let payload_str = serde_json::to_string(&payload)?;
        self.run_json(&[
            "api",
            "call",
            "-s",
            session_id,
            "block.close",
            &payload_str,
        ])
    }

    pub fn find_window_for_block(
        &self,
        session_id: &str,
        block_id: &str,
    ) -> Result<Option<String>> {
        let view = self.inspect_session(session_id)?;
        for w in view.windows {
            for layer in w.layers {
                if layer.blocks.iter().any(|b| b.block_id == block_id) {
                    return Ok(Some(w.window_id));
                }
            }
        }
        Ok(None)
    }

    /// Resolve effective working directory + home directory for a Rex terminal block.
    /// Falls back from `process.foreground.cwd` -> `process.child.cwd` -> `process.ancestors[].cwd` -> `pwd` -> `$HOME`.
    pub fn resolve_block_context(
        &self,
        session_id: &str,
        block_id: &str,
    ) -> Result<BlockPathContext> {
        let proc = self.terminal_process(session_id, block_id).ok();
        let pwd = self.terminal_pwd(session_id, block_id).ok();

        let mut candidate_cwds = Vec::new();
        let mut home = dirs::home_dir();

        if let Some(ref p) = proc {
            if let Some(ref h) = p.home {
                home = Some(PathBuf::from(h));
            }
            if let Some(ref fg) = p.foreground
                && let Some(ref c) = fg.cwd
            {
                push_unique(&mut candidate_cwds, PathBuf::from(c));
            }
            if let Some(ref ch) = p.child
                && let Some(ref c) = ch.cwd
            {
                push_unique(&mut candidate_cwds, PathBuf::from(c));
            }
            for anc in &p.ancestors {
                if let Some(ref c) = anc.cwd {
                    push_unique(&mut candidate_cwds, PathBuf::from(c));
                }
            }
        }
        if let Some(ref pw) = pwd
            && let Some(ref raw) = pw.pwd
            && let Some(path) = parse_file_url_or_path(raw)
        {
            push_unique(&mut candidate_cwds, path);
        }

        let primary_cwd = candidate_cwds.first().cloned();
        let git_root = primary_cwd.as_deref().and_then(find_git_root);
        if let Some(ref gr) = git_root {
            push_unique(&mut candidate_cwds, gr.clone());
        }

        Ok(BlockPathContext {
            session_id: session_id.to_string(),
            block_id: block_id.to_string(),
            primary_cwd,
            candidate_cwds,
            git_root,
            home,
        })
    }

    /// Find all blocks across all sessions with their labels and window info.
    pub fn list_all_blocks(&self) -> Result<Vec<FlatBlock>> {
        let mut blocks = self.list_layout_blocks()?;
        crate::hub::scope::Scope::load()?.filter_blocks(self, &mut blocks)?;
        Ok(blocks)
    }

    pub fn list_layout_blocks(&self) -> Result<Vec<FlatBlock>> {
        let sessions = self.list_sessions()?;
        let mut out = Vec::new();
        for s in sessions {
            {
                let view = self.inspect_session(&s.session_id)?;
                for w in view.windows {
                    let is_active_window = view.active_window_id.as_deref() == Some(&w.window_id);
                    for layer in w.layers {
                        for b in layer.blocks {
                            let is_focused = w.focused_block_id.as_deref() == Some(&b.block_id);
                            out.push(FlatBlock {
                                host: self.host_name().to_string(),
                                session_id: s.session_id.clone(),
                                session_label: s.label.clone(),
                                window_id: w.window_id.clone(),
                                window_label: w.label.clone(),
                                block_id: b.block_id,
                                block_label: b.label,
                                flavor: b.flavor,
                                is_active_window,
                                is_focused,
                            });
                        }
                    }
                }
            }
        }
        Ok(out)
    }
}

fn push_unique(vec: &mut Vec<PathBuf>, p: PathBuf) {
    if !vec.contains(&p) {
        vec.push(p);
    }
}

pub fn parse_file_url_or_path(raw: &str) -> Option<PathBuf> {
    if let Ok(u) = url::Url::parse(raw)
        && u.scheme() == "file"
    {
        return u.to_file_path().ok();
    }
    if raw.starts_with('/') {
        return Some(PathBuf::from(raw));
    }
    None
}

pub fn find_git_root(dir: &std::path::Path) -> Option<PathBuf> {
    let mut cur = dir.to_path_buf();
    loop {
        if cur.join(".git").exists() {
            return Some(cur);
        }
        if !cur.pop() {
            return None;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockPathContext {
    pub session_id: String,
    pub block_id: String,
    pub primary_cwd: Option<PathBuf>,
    pub candidate_cwds: Vec<PathBuf>,
    pub git_root: Option<PathBuf>,
    pub home: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RexHost {
    #[serde(default)]
    pub id: Option<String>,
    pub label: String,
    #[serde(default)]
    pub endpoints: Vec<String>,
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlatBlock {
    #[serde(default = "default_local_host")]
    pub host: String,
    pub session_id: String,
    pub session_label: String,
    pub window_id: String,
    pub window_label: String,
    pub block_id: String,
    pub block_label: String,
    pub flavor: String,
    pub is_active_window: bool,
    pub is_focused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Whoami {
    pub session_id: Option<String>,
    pub window_id: Option<String>,
    pub block_id: Option<String>,
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub tailscale: Option<Value>,
    pub rex_version: Option<String>,
    pub api_revision: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
struct SessionListResponse {
    #[serde(default)]
    sessions: Vec<SessionSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: String,
    #[serde(default)]
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionView {
    pub session_id: String,
    #[serde(default)]
    pub label: String,
    pub active_window_id: Option<String>,
    #[serde(default)]
    pub windows: Vec<WindowView>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowView {
    pub window_id: String,
    #[serde(default)]
    pub label: String,
    pub focused_block_id: Option<String>,
    #[serde(default)]
    pub layers: Vec<LayerView>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayerView {
    pub layer_id: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub blocks: Vec<BlockView>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockView {
    pub block_id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub creator_name: String,
    #[serde(default)]
    pub flavor: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TerminalProcess {
    pub last_exit: Option<Value>,
    pub child: Option<ProcessInfo>,
    pub foreground: Option<ProcessInfo>,
    #[serde(default)]
    pub ancestors: Vec<ProcessInfo>,
    pub home: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessInfo {
    pub pid: u32,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub path: String,
    pub invoked_path: Option<String>,
    pub argv0: Option<String>,
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TerminalPwd {
    pub pwd: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TerminalTitle {
    #[serde(default)]
    pub title: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TerminalSize {
    pub columns: u32,
    pub rows: u32,
    pub cell_width_px: Option<u32>,
    pub cell_height_px: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProgramStatusResponse {
    #[serde(default)]
    pub records: Vec<ProgramStatusRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgramStatusRecord {
    pub state: String,
    pub app: Option<String>,
    pub effective_app: Option<String>,
    pub kind: Option<String>,
    pub title: Option<String>,
    pub msg: Option<String>,
    pub progress: Option<f64>,
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResumeRecordsResponse {
    #[serde(default)]
    pub records: Vec<ResumeRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResumeRecord {
    pub program: Option<String>,
    pub cwd: Option<String>,
    pub reported_at: Option<String>,
    #[serde(default)]
    pub command: Vec<String>,
    pub chosen: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_format_request_uses_text_format_and_optional_active_area() {
        let full = RexClient::build_terminal_format_request(true, true, false);
        assert_eq!(full["format"], "text");
        assert_eq!(full["unwrap"], true);
        assert_eq!(full["trim"], true);
        assert!(full.get("area").is_none());

        let live = RexClient::build_terminal_format_request(false, true, true);
        assert_eq!(live["format"], "text");
        assert_eq!(live["area"]["from"]["tag"], "active");
    }

    #[test]
    fn split_and_layer_payloads_match_rex_api_schema() {
        let cmd = vec!["rexkit".to_string(), "embed-view".to_string(), "md".to_string()];
        let split = RexClient::build_new_split_payload(
            "session:1",
            "block:1",
            "horizontal",
            0.55,
            "preview",
            &cmd,
            Some("/tmp"),
        );
        assert_eq!(split["session_id"], "session:1");
        assert_eq!(split["anchor_id"], "block:1");
        assert_eq!(split["direction"], "horizontal");
        assert_eq!(split["side"], "after");
        assert_eq!(split["ratio"], 0.55);
        assert_eq!(split["focus"], true);
        assert_eq!(split["layout"]["block"]["flavor"], "com.superlogical.terminal.shell");
        assert_eq!(split["layout"]["block"]["options"]["cwd"], "/tmp");

        let layer = RexClient::build_new_layer_payload(
            "session:1",
            Some("window:1"),
            [0.10, 0.08, 0.80, 0.84],
            "preview",
            &cmd,
            None,
        );
        assert_eq!(layer["session_id"], "session:1");
        assert_eq!(layer["window_id"], "window:1");
        assert_eq!(layer["bounds"], json!([0.10, 0.08, 0.80, 0.84]));
        assert_eq!(layer["focus"], true);
        assert!(layer["layout"]["block"]["options"].get("cwd").is_none());
    }

    #[test]
    fn resolve_rex_binary_finds_app_support_bundle_under_minimal_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let fake_rex = tmp
            .path()
            .join("Library")
            .join("Application Support")
            .join("com.superlogical.rex")
            .join("RexServer")
            .join("Versions")
            .join("Current")
            .join("Rex Server.app")
            .join("Contents")
            .join("MacOS")
            .join("rex");
        std::fs::create_dir_all(fake_rex.parent().unwrap()).unwrap();
        std::fs::write(&fake_rex, "#!/bin/sh\n").unwrap();

        let resolved = RexClient::resolve_rex_binary_with(
            Some(std::ffi::OsStr::new("/usr/bin:/bin")),
            Some(tmp.path()),
        );
        assert_eq!(resolved, fake_rex);
    }

    #[test]
    fn terminal_paste_payload_contains_only_paste_part() {
        let payload = RexClient::build_terminal_paste_payload("hello multi\nline");
        assert_eq!(payload, json!({ "parts": [{ "paste": "hello multi\nline" }] }));
    }

    #[test]
    fn focus_args_use_positional_target_and_pick_gui_client() {
        let args = RexClient::build_focus_args("session:abc", "block:123");
        assert_eq!(args, vec!["focus", "-s", "session:abc", "block:123"]);
        assert!(!args.contains(&"-b"));

        let clients = json!({
            "clients": [
                {
                    "client_id": "client:cli-1",
                    "info": { "kind": "cli" },
                    "connection_state": "connected"
                },
                {
                    "client_id": "client:app-1",
                    "info": { "kind": "app" },
                    "connection_state": "connected",
                    "session_ids": ["session:abc"]
                }
            ]
        });
        assert_eq!(
            RexClient::pick_gui_client_id(&clients, "session:abc").as_deref(),
            Some("client:app-1")
        );
        let select_args = RexClient::build_client_select_session_args(
            "client:app-1",
            "session:abc",
            Some("window:w1"),
        );
        assert_eq!(
            select_args,
            vec![
                "-C",
                "client:app-1",
                "do",
                "session.select",
                "session_id=session:abc",
                "window_id=window:w1"
            ]
        );
    }

    #[test]
    fn close_block_payload_matches_rex_api_schema() {
        let payload = RexClient::build_close_block_payload("session:abc", "block:123");
        assert_eq!(
            payload,
            json!({
                "session_id": "session:abc",
                "block_id": "block:123"
            })
        );
    }
}
