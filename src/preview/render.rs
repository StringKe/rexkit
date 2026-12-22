use crate::preview::ipc::PreviewRequest;
use anyhow::{Context, Result, anyhow};
use serde_json::json;
use std::fs;
use std::path::Path;

const INDEX_HTML: &str = include_str!("../../assets/preview/index.html");
const APP_CSS: &str = include_str!("../../assets/preview/app.css");
const APP_JS: &str = include_str!("../../assets/preview/app.js");
const MARKDOWN_IT_JS: &str = include_str!("../../assets/preview/vendor/markdown-it.min.js");
const HIGHLIGHT_JS: &str = include_str!("../../assets/preview/vendor/highlight.min.js");
const KATEX_JS: &str = include_str!("../../assets/preview/vendor/katex.min.js");
const MERMAID_JS: &str = include_str!("../../assets/preview/vendor/mermaid.min.js");

const MAX_LOCAL_MEDIA_BYTES: u64 = 32 * 1024 * 1024;

/// Look up an embedded offline asset for the `rexkit://localhost/...` custom protocol.
pub fn lookup_asset(path: &str) -> Option<(&'static str, &'static [u8])> {
    match path.trim_start_matches('/') {
        "" | "index.html" => Some(("text/html; charset=utf-8", INDEX_HTML.as_bytes())),
        "assets/app.css" => Some(("text/css; charset=utf-8", APP_CSS.as_bytes())),
        "assets/app.js" => Some(("application/javascript; charset=utf-8", APP_JS.as_bytes())),
        "assets/vendor/markdown-it.min.js" => {
            Some(("application/javascript; charset=utf-8", MARKDOWN_IT_JS.as_bytes()))
        }
        "assets/vendor/highlight.min.js" => {
            Some(("application/javascript; charset=utf-8", HIGHLIGHT_JS.as_bytes()))
        }
        "assets/vendor/katex.min.js" => {
            Some(("application/javascript; charset=utf-8", KATEX_JS.as_bytes()))
        }
        "assets/vendor/mermaid.min.js" => {
            Some(("application/javascript; charset=utf-8", MERMAID_JS.as_bytes()))
        }
        _ => None,
    }
}

/// Serve a local image/media file referenced from a Markdown document.
pub fn read_local_media(path: &Path) -> Option<(&'static str, Vec<u8>)> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "avif" => "image/avif",
        _ => return None,
    };
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_LOCAL_MEDIA_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    Some((mime, bytes))
}

/// Escape HTML special characters for safe interpolation in attributes/text nodes.
pub fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Escape JSON text so it can be safely embedded inside an inline `<script>` tag
/// without allowing `</script>` breakout, HTML comment injection, or JS line separators.
pub fn escape_json_for_script(json_str: &str) -> String {
    let mut out = String::with_capacity(json_str.len() + 16);
    let chars: Vec<char> = json_str.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '<' => {
                if i + 1 < chars.len() && chars[i + 1] == '/' {
                    out.push_str("<\\/");
                    i += 2;
                    continue;
                }
                if i + 3 < chars.len()
                    && chars[i + 1] == '!'
                    && chars[i + 2] == '-'
                    && chars[i + 3] == '-'
                {
                    out.push_str("<\\!--");
                    i += 4;
                    continue;
                }
                out.push('<');
            }
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            other => out.push(other),
        }
        i += 1;
    }
    out
}

/// Render a self-contained offline HTML document from raw Markdown or Mermaid text.
pub fn render_standalone_html(content: &str, is_mermaid: bool) -> String {
    let req = if is_mermaid {
        PreviewRequest::Mermaid {
            code: content.to_string(),
            title: "Mermaid Diagram".to_string(),
            pin: false,
            mode: None,
            session_id: None,
            block_id: None,
        }
    } else {
        PreviewRequest::MarkdownContent {
            content: content.to_string(),
            title: "Markdown Preview".to_string(),
            pin: false,
            mode: None,
            session_id: None,
            block_id: None,
        }
    };
    render_request_standalone_html(&req).unwrap_or_default()
}

/// Render a completely self-contained offline HTML document for any `PreviewRequest`.
/// Useful for automated testing, static export, and remote `rex open` browser preview.
pub fn render_request_standalone_html(req: &PreviewRequest) -> Result<String> {
    let (title, payload) = match req {
        PreviewRequest::MarkdownFile {
            path,
            anchor,
            title,
            watch,
            ..
        } => {
            let content = fs::read_to_string(path)
                .with_context(|| format!("failed to read markdown file {}", path.display()))?;
            let resolved_title = title.clone().unwrap_or_else(|| {
                path.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Markdown")
                    .to_string()
            });
            (
                resolved_title.clone(),
                json!({
                    "id": "standalone-md-file",
                    "mode": "markdown_file",
                    "title": resolved_title,
                    "path": path.to_string_lossy(),
                    "anchor": anchor,
                    "watch": watch,
                    "content": content,
                }),
            )
        }
        PreviewRequest::MarkdownContent { content, title, .. } => (
            title.clone(),
            json!({
                "id": "standalone-md-content",
                "mode": "markdown_content",
                "title": title,
                "content": content,
            }),
        ),
        PreviewRequest::Mermaid { code, title, .. } => (
            title.clone(),
            json!({
                "id": "standalone-mermaid",
                "mode": "mermaid",
                "title": title,
                "content": code,
            }),
        ),
        PreviewRequest::HubDashboard { .. } => (
            "Rex Hub 实时态势".to_string(),
            json!({
                "id": "standalone-hub",
                "mode": "hub_dashboard",
                "title": "Rex Hub 实时态势",
                "snapshot": { "conversations": [] },
            }),
        ),
        PreviewRequest::DiffReview {
            path,
            base_ref,
            target_agent,
            title,
            ..
        } => {
            let resolved_title = title.clone().unwrap_or_else(|| {
                let name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Diff");
                format!("Diff · {name}")
            });
            (
                resolved_title.clone(),
                json!({
                    "id": "standalone-diff",
                    "mode": "diff_review",
                    "title": resolved_title,
                    "path": path.to_string_lossy(),
                    "base_ref": base_ref,
                    "target_agent": target_agent,
                }),
            )
        }
        PreviewRequest::Focus => (
            "RexKit Preview".to_string(),
            json!({
                "id": "standalone-empty",
                "mode": "markdown_content",
                "title": "RexKit Preview",
                "content": "",
            }),
        ),
    };

    let bootstrap_json = escape_json_for_script(&serde_json::to_string(&payload)?);
    let safe_title = escape_html(&title);

    // Inline CSS + vendor JS + app JS so the exported HTML works 100% offline in any browser
    let mut html = String::with_capacity(
        INDEX_HTML.len()
            + APP_CSS.len()
            + MARKDOWN_IT_JS.len()
            + HIGHLIGHT_JS.len()
            + KATEX_JS.len()
            + MERMAID_JS.len()
            + APP_JS.len()
            + bootstrap_json.len()
            + 512,
    );

    html.push_str("<!DOCTYPE html>\n<html lang=\"zh-CN\">\n<head>\n");
    html.push_str("  <meta charset=\"UTF-8\" />\n");
    html.push_str("  <meta name=\"viewport\" content=\"width=device-width, initial-scale=1.0\" />\n");
    html.push_str(&format!("  <title>{safe_title} — RexKit Preview</title>\n"));
    html.push_str("  <style>\n");
    html.push_str(&APP_CSS.replace("</style", "<\\/style"));
    html.push_str("\n  </style>\n</head>\n<body>\n");
    html.push_str(
        r#"  <div id="app" class="app-shell">
    <header class="tabbar hidden" id="tabbar" role="tablist">
      <div class="tab-list" id="tab-list"></div>
    </header>
    <div class="toolbar" id="toolbar">
      <div class="toolbar-group toolbar-left" id="toolbar-left"></div>
      <div class="toolbar-group toolbar-center" id="toolbar-center"></div>
      <div class="toolbar-group toolbar-right" id="toolbar-right"></div>
    </div>
    <main class="workspace" id="workspace">
      <div class="empty-state" id="empty-state">
        <div class="empty-icon">◇</div>
        <div class="empty-title">RexKit 原生预览</div>
      </div>
    </main>
    <div class="toast-host" id="toast-host" aria-live="polite"></div>
  </div>
"#,
    );
    html.push_str("  <script>window.__REXKIT_STANDALONE__ = ");
    html.push_str(&bootstrap_json);
    html.push_str(";</script>\n");

    for script in [MARKDOWN_IT_JS, HIGHLIGHT_JS, KATEX_JS, MERMAID_JS, APP_JS] {
        html.push_str("  <script>\n");
        html.push_str(&escape_script_body(script));
        html.push_str("\n  </script>\n");
    }

    html.push_str("</body>\n</html>\n");
    Ok(html)
}

fn escape_script_body(js: &str) -> String {
    js.replace("</script", "<\\/script")
        .replace("</SCRIPT", "<\\/SCRIPT")
}

/// Decode standard Base64 (also accepts `data:...;base64,<payload>` URLs).
pub fn decode_base64(input: &str) -> Result<Vec<u8>> {
    let raw = match input.find(";base64,") {
        Some(idx) => &input[idx + 8..],
        None => input,
    };

    let mut out = Vec::with_capacity(raw.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;

    for b in raw.bytes() {
        if b.is_ascii_whitespace() || b == b'=' {
            continue;
        }
        let val = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(anyhow!("invalid base64 byte: 0x{:02x}", b)),
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }

    Ok(out)
}

/// Verify all offline assets are embedded and non-empty (useful for `rexkit doctor`).
pub fn assets_health() -> serde_json::Value {
    json!({
        "offline_bundled": true,
        "index_html_bytes": INDEX_HTML.len(),
        "app_css_bytes": APP_CSS.len(),
        "app_js_bytes": APP_JS.len(),
        "markdown_it_bytes": MARKDOWN_IT_JS.len(),
        "highlight_js_bytes": HIGHLIGHT_JS.len(),
        "katex_js_bytes": KATEX_JS.len(),
        "mermaid_js_bytes": MERMAID_JS.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn embedded_assets_all_present_and_nonempty() {
        for path in [
            "/",
            "/index.html",
            "/assets/app.css",
            "/assets/app.js",
            "/assets/vendor/markdown-it.min.js",
            "/assets/vendor/highlight.min.js",
            "/assets/vendor/katex.min.js",
            "/assets/vendor/mermaid.min.js",
        ] {
            let (mime, bytes) = lookup_asset(path).expect("asset must exist");
            assert!(!mime.is_empty());
            assert!(!bytes.is_empty(), "asset {path} must be non-empty");
        }
        assert!(lookup_asset("/assets/nonexistent.js").is_none());
    }

    #[test]
    fn escape_json_prevents_script_breakout() {
        let evil = r#"{"content":"</script><script>alert(1)</script><!--x-->"}"#;
        let escaped = escape_json_for_script(evil);
        assert!(!escaped.contains("</script>"));
        assert!(!escaped.contains("<!--"));
        assert!(escaped.contains("<\\/script>"));
        assert!(escaped.contains("<\\!--"));
    }

    #[test]
    fn escape_html_handles_special_chars() {
        assert_eq!(
            escape_html(r#"<a href="x">&'test'</a>"#),
            "&lt;a href=&quot;x&quot;&gt;&amp;&#39;test&#39;&lt;/a&gt;"
        );
    }

    #[test]
    fn standalone_html_markdown_and_mermaid_contain_no_cdn() {
        let req = PreviewRequest::MarkdownContent {
            content: "# 测试\n\n</script><img src=x onerror=alert(1)>\n\n```mermaid\ngraph TD\n  A-->B\n```".into(),
            title: "安全测试 <script>".into(),
            pin: false,
            mode: None,
            session_id: None,
            block_id: None,
        };
        let html = render_request_standalone_html(&req).unwrap();
        assert!(html.contains("<title>安全测试 &lt;script&gt; — RexKit Preview</title>"));
        assert!(html.contains("window.__REXKIT_STANDALONE__"));
        assert!(!html.contains("cdn.jsdelivr.net"));
        assert!(!html.contains("unpkg.com"));
        // Verify evil closing tag inside payload is escaped
        assert!(!html.contains("</script><img src=x"));

        let simple_md = render_standalone_html("# Hello", false);
        assert!(simple_md.contains("standalone-md-content"));
        let simple_mmd = render_standalone_html("graph TD\nA-->B", true);
        assert!(simple_mmd.contains("standalone-mermaid"));
    }

    #[test]
    fn standalone_html_reads_markdown_file() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("doc.md");
        fs::write(&file, "# Hello\n\n- [x] Done\n").unwrap();
        let html = render_request_standalone_html(&PreviewRequest::MarkdownFile {
            path: file,
            anchor: Some("hello".into()),
            title: None,
            watch: true,
            pin: false,
            mode: None,
            session_id: None,
            block_id: None,
        })
        .unwrap();
        assert!(html.contains("doc.md"));
        assert!(html.contains("standalone-md-file"));
    }

    #[test]
    fn base64_decoder_handles_plain_and_data_url() {
        assert_eq!(decode_base64("SGVsbG8gV29ybGQ=").unwrap(), b"Hello World");
        assert_eq!(
            decode_base64("data:image/png;base64,iVBORw0K").unwrap(),
            vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A]
        );
        assert!(decode_base64("@@@invalid@@@").is_err());
    }

    #[test]
    fn read_local_media_allows_images_and_blocks_non_media() {
        let tmp = TempDir::new().unwrap();
        let img = tmp.path().join("shot.png");
        fs::write(&img, b"\x89PNG\r\n\x1a\n").unwrap();
        let secret = tmp.path().join("secrets.env");
        fs::write(&secret, b"API_KEY=123").unwrap();

        let (mime, bytes) = read_local_media(&img).expect("png should be served");
        assert_eq!(mime, "image/png");
        assert_eq!(bytes, b"\x89PNG\r\n\x1a\n");
        assert!(read_local_media(&secret).is_none());
    }

    #[test]
    fn assets_health_reports_all_offline_bundles() {
        let health = assets_health();
        assert_eq!(health["offline_bundled"], true);
        assert!(health["mermaid_js_bytes"].as_u64().unwrap() > 100_000);
        assert!(health["markdown_it_bytes"].as_u64().unwrap() > 10_000);
        assert!(health["highlight_js_bytes"].as_u64().unwrap() > 10_000);
        assert!(health["katex_js_bytes"].as_u64().unwrap() > 10_000);
    }
}
