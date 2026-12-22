pub mod embed;
pub mod ipc;
pub mod kitty;
pub mod render;
pub mod tui_diff;
pub mod tui_hub;
pub mod tui_md;
pub mod watcher;
pub mod window;

pub use embed::run_embed_mermaid;
pub use ipc::{PreviewOpenOptions, PreviewRequest, PreviewResult, open_request};
pub use render::{assets_health, render_request_standalone_html, render_standalone_html};
pub use tui_diff::run_embed_diff;
pub use tui_hub::{run_embed_hub, run_embed_hub_with_view};
pub use tui_md::run_embed_markdown;
pub use window::run_preview_window;

use crate::config::Config;
use anyhow::Result;
use std::path::{Path, PathBuf};

/// Open a Markdown file using the configured preview mode (default: Rex embedded `split`).
pub fn open_markdown_file(
    path: &Path,
    anchor: Option<&str>,
    cfg: &Config,
) -> Result<PreviewResult> {
    open_markdown_file_with_opts(path, anchor, PreviewOpenOptions::default(), cfg)
}

/// Open a Markdown file with explicit preview mode and Rex anchor context.
pub fn open_markdown_file_with_opts(
    path: &Path,
    anchor: Option<&str>,
    opts: PreviewOpenOptions,
    cfg: &Config,
) -> Result<PreviewResult> {
    let abs = resolve_abs_path(path);
    let title = opts.title.or_else(|| {
        abs.file_name()
            .and_then(|s| s.to_str())
            .map(ToOwned::to_owned)
    });
    open_request(
        PreviewRequest::MarkdownFile {
            path: abs,
            anchor: anchor.map(ToOwned::to_owned),
            title,
            watch: opts.watch.unwrap_or(cfg.preview.watch_files),
            pin: opts.pin.unwrap_or(cfg.preview.always_on_top),
            mode: opts.mode,
            session_id: opts.session_id,
            block_id: opts.block_id,
        },
        cfg,
    )
}

/// Open inline Markdown content using the configured preview mode.
pub fn open_markdown_content(
    content: &str,
    title: Option<&str>,
    cfg: &Config,
) -> Result<PreviewResult> {
    open_markdown_content_with_opts(
        content,
        PreviewOpenOptions {
            title: title.map(ToOwned::to_owned),
            ..Default::default()
        },
        cfg,
    )
}

/// Open inline Markdown content with explicit preview mode and Rex anchor context.
pub fn open_markdown_content_with_opts(
    content: &str,
    opts: PreviewOpenOptions,
    cfg: &Config,
) -> Result<PreviewResult> {
    open_request(
        PreviewRequest::MarkdownContent {
            content: content.to_string(),
            title: opts.title.unwrap_or_else(|| "Markdown 预览".to_string()),
            pin: opts.pin.unwrap_or(cfg.preview.always_on_top),
            mode: opts.mode,
            session_id: opts.session_id,
            block_id: opts.block_id,
        },
        cfg,
    )
}

/// Open a Mermaid diagram using the configured preview mode.
pub fn open_mermaid(code: &str, title: Option<&str>, cfg: &Config) -> Result<PreviewResult> {
    open_mermaid_with_opts(
        code,
        PreviewOpenOptions {
            title: title.map(ToOwned::to_owned),
            ..Default::default()
        },
        cfg,
    )
}

/// Open a Mermaid diagram with explicit preview mode and Rex anchor context.
pub fn open_mermaid_with_opts(
    code: &str,
    opts: PreviewOpenOptions,
    cfg: &Config,
) -> Result<PreviewResult> {
    open_request(
        PreviewRequest::Mermaid {
            code: code.to_string(),
            title: opts.title.unwrap_or_else(|| "Mermaid 图表".to_string()),
            pin: opts.pin.unwrap_or(cfg.preview.always_on_top),
            mode: opts.mode,
            session_id: opts.session_id,
            block_id: opts.block_id,
        },
        cfg,
    )
}

/// Open the Rex Hub live conversation dashboard using the configured preview mode.
pub fn open_hub_dashboard(cfg: &Config) -> Result<PreviewResult> {
    open_hub_dashboard_with_opts(PreviewOpenOptions::default(), cfg)
}

/// Open the Rex Hub live conversation dashboard with explicit preview mode and Rex anchor context.
pub fn open_hub_dashboard_with_opts(
    opts: PreviewOpenOptions,
    cfg: &Config,
) -> Result<PreviewResult> {
    open_request(
        PreviewRequest::HubDashboard {
            pin: opts.pin.unwrap_or(cfg.preview.always_on_top),
            mode: opts.mode,
            session_id: opts.session_id,
            block_id: opts.block_id,
        },
        cfg,
    )
}

/// Open AI Diff review & line annotation view for a Git repository/worktree.
pub fn open_diff_review(
    path: &Path,
    base_ref: Option<&str>,
    target_agent: Option<&str>,
    cfg: &Config,
) -> Result<PreviewResult> {
    open_diff_review_with_opts(path, base_ref, target_agent, PreviewOpenOptions::default(), cfg)
}

/// Open AI Diff review with explicit preview mode and Rex anchor context.
pub fn open_diff_review_with_opts(
    path: &Path,
    base_ref: Option<&str>,
    target_agent: Option<&str>,
    opts: PreviewOpenOptions,
    cfg: &Config,
) -> Result<PreviewResult> {
    let abs = resolve_abs_path(path);
    let title = opts.title.or_else(|| {
        let name = abs
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Diff");
        Some(format!("Diff · {name}"))
    });
    open_request(
        PreviewRequest::DiffReview {
            path: abs,
            base_ref: base_ref.map(ToOwned::to_owned),
            target_agent: target_agent.map(ToOwned::to_owned),
            title,
            pin: opts.pin.unwrap_or(cfg.preview.always_on_top),
            mode: opts.mode,
            session_id: opts.session_id,
            block_id: opts.block_id,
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
