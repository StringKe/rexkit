pub mod ipc;
pub mod render;
pub mod watcher;
pub mod window;

pub use ipc::{PreviewRequest, PreviewResult, open_request};
pub use render::{assets_health, render_request_standalone_html, render_standalone_html};
pub use window::run_preview_window;

use crate::config::Config;
use anyhow::Result;
use std::path::{Path, PathBuf};

/// Open a Markdown file in the singleton native preview window.
pub fn open_markdown_file(
    path: &Path,
    anchor: Option<&str>,
    cfg: &Config,
) -> Result<PreviewResult> {
    let abs = resolve_abs_path(path);
    let title = abs
        .file_name()
        .and_then(|s| s.to_str())
        .map(ToOwned::to_owned);
    open_request(
        PreviewRequest::MarkdownFile {
            path: abs,
            anchor: anchor.map(ToOwned::to_owned),
            title,
            watch: cfg.preview.watch_files,
            pin: cfg.preview.always_on_top,
        },
        cfg,
    )
}

/// Open inline Markdown content in the singleton native preview window.
pub fn open_markdown_content(
    content: &str,
    title: Option<&str>,
    cfg: &Config,
) -> Result<PreviewResult> {
    open_request(
        PreviewRequest::MarkdownContent {
            content: content.to_string(),
            title: title.unwrap_or("Markdown 预览").to_string(),
            pin: cfg.preview.always_on_top,
        },
        cfg,
    )
}

/// Open a Mermaid diagram in the singleton native preview window.
pub fn open_mermaid(code: &str, title: Option<&str>, cfg: &Config) -> Result<PreviewResult> {
    open_request(
        PreviewRequest::Mermaid {
            code: code.to_string(),
            title: title.unwrap_or("Mermaid 图表").to_string(),
            pin: cfg.preview.always_on_top,
        },
        cfg,
    )
}

/// Open (or focus and refresh) the Rex Hub live conversation dashboard tab.
pub fn open_hub_dashboard(cfg: &Config) -> Result<PreviewResult> {
    open_request(
        PreviewRequest::HubDashboard {
            pin: cfg.preview.always_on_top,
        },
        cfg,
    )
}

fn resolve_abs_path(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}
