use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct RemoteHubClient {
    base_url: String,
    host: Option<String>,
    block_id: Option<String>,
}

impl RemoteHubClient {
    pub fn from_env() -> Option<Self> {
        let raw = std::env::var("REXKIT_HUB_URL").ok()?;
        let trimmed = raw.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return None;
        }
        Some(Self::new(trimmed.to_string()))
    }

    pub fn new(base_url: String) -> Self {
        Self {
            base_url: base_url.trim().trim_end_matches('/').to_string(),
            host: None,
            block_id: None,
        }
    }

    pub fn with_identity(mut self, host: Option<String>, block_id: Option<String>) -> Self {
        self.host = host;
        self.block_id = block_id;
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn effective_host(&self) -> String {
        if let Some(ref h) = self.host
            && !h.trim().is_empty()
        {
            return h.trim().to_string();
        }
        std::env::var("REX_HOST")
            .ok()
            .or_else(|| std::env::var("REXKIT_HOST").ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "local".to_string())
    }

    fn effective_block(&self) -> Option<String> {
        if let Some(ref b) = self.block_id
            && !b.trim().is_empty()
        {
            return Some(b.trim().to_string());
        }
        std::env::var("REX_BLOCK")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    pub fn get<Resp: DeserializeOwned>(&self, path: &str) -> Result<Resp> {
        let raw = self.request("GET", path, None)?;
        Self::unwrap_envelope(raw)
    }

    pub fn post<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        path: &str,
        body: &Req,
    ) -> Result<Resp> {
        let payload = serde_json::to_vec(body)?;
        let raw = self.request("POST", path, Some(&payload))?;
        Self::unwrap_envelope(raw)
    }

    fn unwrap_envelope<Resp: DeserializeOwned>(raw: String) -> Result<Resp> {
        let val: Value =
            serde_json::from_str(&raw).with_context(|| format!("Hub 响应不是有效 JSON: {raw}"))?;
        if val.get("ok").and_then(|v| v.as_bool()) == Some(true) {
            let result = val.get("result").cloned().unwrap_or(Value::Null);
            serde_json::from_value(result).context("解析 Hub 响应 result 失败")
        } else {
            let msg = val
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown remote hub error");
            Err(anyhow!("{msg}"))
        }
    }

    fn request(&self, method: &str, path: &str, body: Option<&[u8]>) -> Result<String> {
        let url = format!("{}{}", self.base_url, path);
        if url.starts_with("http://") {
            self.request_http_tcp(method, &url, body)
        } else if url.starts_with("https://") {
            self.request_https_curl(method, &url, body)
        } else {
            bail!("unsupported REXKIT_HUB_URL scheme (expected http:// or https://): {url}")
        }
    }

    fn request_http_tcp(&self, method: &str, full_url: &str, body: Option<&[u8]>) -> Result<String> {
        let parsed = url::Url::parse(full_url)
            .with_context(|| format!("invalid REXKIT_HUB_URL: {full_url}"))?;
        let host = parsed
            .host_str()
            .ok_or_else(|| anyhow!("missing host in URL: {full_url}"))?;
        let port = parsed.port_or_known_default().unwrap_or(80);
        let addr = format!("{host}:{port}");
        let mut stream = TcpStream::connect(&addr)
            .with_context(|| format!("failed to connect to hub at {addr}"))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

        let mut req_target = parsed.path().to_string();
        if let Some(q) = parsed.query() {
            req_target.push('?');
            req_target.push_str(q);
        }
        if req_target.is_empty() {
            req_target = "/".to_string();
        }

        let body_bytes = body.unwrap_or(&[]);
        let mut headers = format!(
            "{method} {req_target} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\nAccept: application/json\r\nX-Rex-Host: {}\r\n",
            self.effective_host()
        );
        if let Some(block_id) = self.effective_block() {
            headers.push_str(&format!("X-Rex-Block: {block_id}\r\n"));
        }
        if let Ok(login) = std::env::var("REXKIT_HUB_LOGIN")
            && !login.trim().is_empty()
        {
            headers.push_str(&format!("Tailscale-User-Login: {}\r\n", login.trim()));
        }
        if body.is_some() {
            headers.push_str("Content-Type: application/json\r\n");
            headers.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
        }
        headers.push_str("\r\n");

        stream.write_all(headers.as_bytes())?;
        if !body_bytes.is_empty() {
            stream.write_all(body_bytes)?;
        }
        stream.flush()?;

        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        reader.read_line(&mut status_line)?;
        if status_line.trim().is_empty() {
            bail!("empty HTTP response from hub {addr}");
        }

        let mut content_length: Option<usize> = None;
        let mut chunked = false;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line)?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                let k_lower = k.trim().to_ascii_lowercase();
                let v_trim = v.trim();
                if k_lower == "content-length" {
                    content_length = v_trim.parse::<usize>().ok();
                } else if k_lower == "transfer-encoding"
                    && v_trim.to_ascii_lowercase().contains("chunked")
                {
                    chunked = true;
                }
            }
        }

        let resp_bytes = if chunked {
            read_chunked_body(&mut reader)?
        } else if let Some(len) = content_length {
            let mut buf = vec![0u8; len];
            reader.read_exact(&mut buf)?;
            buf
        } else {
            let mut buf = Vec::new();
            reader.read_to_end(&mut buf)?;
            buf
        };

        let resp_text = String::from_utf8(resp_bytes).context("hub response is not valid UTF-8")?;
        Ok(resp_text)
    }

    fn request_https_curl(
        &self,
        method: &str,
        full_url: &str,
        body: Option<&[u8]>,
    ) -> Result<String> {
        let mut cmd = Command::new("curl");
        cmd.args([
            "-sS",
            "--max-time",
            "60",
            "-X",
            method,
            "-H",
            "Accept: application/json",
            "-H",
            &format!("X-Rex-Host: {}", self.effective_host()),
        ]);
        if let Some(block_id) = self.effective_block() {
            cmd.args(["-H", &format!("X-Rex-Block: {block_id}")]);
        }
        if body.is_some() {
            cmd.args(["-H", "Content-Type: application/json", "--data-binary", "@-"]);
        }
        cmd.arg(full_url);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        if body.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to invoke curl for {full_url}"))?;
        if let Some(bytes) = body
            && let Some(mut stdin) = child.stdin.take()
        {
            stdin.write_all(bytes)?;
        }
        let out = child.wait_with_output()?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!("HTTPS hub request failed ({}): {}", out.status, stderr.trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        let n = reader.read_line(&mut size_line)?;
        if n == 0 {
            break;
        }
        let size_hex = size_line
            .trim()
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_hex, 16)
            .with_context(|| format!("invalid chunk size: {size_hex}"))?;
        if size == 0 {
            let mut trailer = String::new();
            let _ = reader.read_line(&mut trailer);
            break;
        }
        let mut chunk = vec![0u8; size];
        reader.read_exact(&mut chunk)?;
        out.extend_from_slice(&chunk);
        let mut crlf = [0u8; 2];
        let _ = reader.read_exact(&mut crlf);
    }
    Ok(out)
}
