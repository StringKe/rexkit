use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result};

use crate::config::{Config, EditorKind, FolderAction, MarkdownAction, PreviewMode};
use crate::rex_client::RexClient;

use super::{DispatchOutcome, ResolvedTarget, TargetKind};

fn preview_mode_label(mode: PreviewMode) -> &'static str {
    match mode {
        PreviewMode::Split => "split",
        PreviewMode::Float => "float",
        PreviewMode::Window => "window",
    }
}

/// Computes the planned dispatch outcome without executing any external process or IPC.
pub fn plan_dispatch(target: &ResolvedTarget, alt: bool, cfg: &Config) -> DispatchOutcome {
    plan_dispatch_in_context(target, alt, cfg, None, None)
}

/// Computes the planned dispatch outcome including optional Rex session/block anchor context.
pub fn plan_dispatch_in_context(
    target: &ResolvedTarget,
    alt: bool,
    cfg: &Config,
    session_id: Option<&str>,
    block_id: Option<&str>,
) -> DispatchOutcome {
    let target_str = format_path_line_col(&target.path, target.line, target.column);
    match target.kind {
        TargetKind::Directory => {
            let folder_action = if alt {
                cfg.opener.folder_alt_action
            } else {
                cfg.opener.folder_action
            };
            let (action, detail) = match folder_action {
                FolderAction::Finder => ("finder", Some(format!("open {}", target.path.display()))),
                FolderAction::Open => ("open", Some(format!("open {}", target.path.display()))),
                FolderAction::Cursor => (
                    "cursor",
                    Some(format!("cursor {}", target.path.display())),
                ),
                FolderAction::Code => ("code", Some(format!("code {}", target.path.display()))),
                FolderAction::RexTab => (
                    "rex_tab",
                    Some(format!("rex new_window in {}", target.path.display())),
                ),
            };
            DispatchOutcome {
                action: action.to_string(),
                target: target.path.display().to_string(),
                detail,
            }
        }
        TargetKind::Markdown => match cfg.opener.markdown_action {
            MarkdownAction::Preview => {
                let mut parts = vec![format!("mode={}", preview_mode_label(cfg.preview.mode))];
                if let Some(ref a) = target.anchor {
                    parts.push(format!("anchor=#{a}"));
                }
                if let Some(sid) = session_id {
                    parts.push(format!("session={sid}"));
                }
                if let Some(bid) = block_id {
                    parts.push(format!("block={bid}"));
                }
                DispatchOutcome {
                    action: "preview_markdown".to_string(),
                    target: target.path.display().to_string(),
                    detail: Some(parts.join(", ")),
                }
            }
            MarkdownAction::Editor => plan_editor_dispatch(target, &target_str, cfg),
            MarkdownAction::Open => DispatchOutcome {
                action: "open".to_string(),
                target: target.path.display().to_string(),
                detail: Some(format!("open {}", target.path.display())),
            },
        },
        TargetKind::Code | TargetKind::File => plan_editor_dispatch(target, &target_str, cfg),
        TargetKind::Image | TargetKind::Pdf => DispatchOutcome {
            action: "open".to_string(),
            target: target.path.display().to_string(),
            detail: Some(format!("open {}", target.path.display())),
        },
    }
}

fn plan_editor_dispatch(
    target: &ResolvedTarget,
    target_str: &str,
    cfg: &Config,
) -> DispatchOutcome {
    match cfg.opener.editor {
        EditorKind::Cursor => DispatchOutcome {
            action: "cursor".to_string(),
            target: target_str.to_string(),
            detail: Some(format!("cursor -g {target_str}")),
        },
        EditorKind::Code => DispatchOutcome {
            action: "code".to_string(),
            target: target_str.to_string(),
            detail: Some(format!("code -g {target_str}")),
        },
        EditorKind::Zed => DispatchOutcome {
            action: "zed".to_string(),
            target: target_str.to_string(),
            detail: Some(format!("zed {target_str}")),
        },
        EditorKind::Open => DispatchOutcome {
            action: "open".to_string(),
            target: target.path.display().to_string(),
            detail: Some(format!("open {}", target.path.display())),
        },
    }
}

/// Dispatches a resolved target according to `Config` (backwards-compatible wrapper without `block_id`).
pub fn dispatch_target(
    target: &ResolvedTarget,
    alt: bool,
    cfg: &Config,
    session_id: Option<&str>,
    dry_run: bool,
) -> Result<DispatchOutcome> {
    dispatch_target_in_context(target, alt, cfg, session_id, None, dry_run)
}

/// Dispatches a resolved target according to `Config`, forwarding both `session_id` and
/// `block_id` so embedded Rex previews (`split`/`float`) anchor beside the clicked pane.
pub fn dispatch_target_in_context(
    target: &ResolvedTarget,
    alt: bool,
    cfg: &Config,
    session_id: Option<&str>,
    block_id: Option<&str>,
    dry_run: bool,
) -> Result<DispatchOutcome> {
    let planned = plan_dispatch_in_context(target, alt, cfg, session_id, block_id);
    if dry_run {
        return Ok(planned);
    }

    match target.kind {
        TargetKind::Directory => {
            let folder_action = if alt {
                cfg.opener.folder_alt_action
            } else {
                cfg.opener.folder_action
            };
            match folder_action {
                FolderAction::Finder | FolderAction::Open => {
                    spawn_open(&target.path)?;
                }
                FolderAction::Cursor => {
                    spawn_editor_dir(EditorKind::Cursor, &target.path, cfg)?;
                }
                FolderAction::Code => {
                    spawn_editor_dir(EditorKind::Code, &target.path, cfg)?;
                }
                FolderAction::RexTab => {
                    let label = target
                        .path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("shell");
                    let cwd = target.path.to_string_lossy();
                    let client = RexClient::new();
                    client.new_window_in_dir(session_id, label, &cwd, None)?;
                }
            }
        }
        TargetKind::Markdown => match cfg.opener.markdown_action {
            MarkdownAction::Preview => {
                let opts = crate::preview::PreviewOpenOptions {
                    mode: None,
                    session_id: session_id.map(ToOwned::to_owned),
                    block_id: block_id.map(ToOwned::to_owned),
                    ..Default::default()
                };
                let res = crate::preview::open_markdown_file_with_opts(
                    &target.path,
                    target.anchor.as_deref(),
                    opts,
                    cfg,
                )?;
                return Ok(DispatchOutcome {
                    action: "preview_markdown".to_string(),
                    target: target.path.display().to_string(),
                    detail: res
                        .message
                        .or_else(|| Some(format!("mode={}, tab_id={}", res.mode, res.tab_id))),
                });
            }
            MarkdownAction::Editor => {
                spawn_editor_file(target, cfg)?;
            }
            MarkdownAction::Open => {
                spawn_open(&target.path)?;
            }
        },
        TargetKind::Code | TargetKind::File => {
            spawn_editor_file(target, cfg)?;
        }
        TargetKind::Image | TargetKind::Pdf => {
            spawn_open(&target.path)?;
        }
    }

    Ok(planned)
}

pub fn format_path_line_col(path: &Path, line: Option<u32>, column: Option<u32>) -> String {
    match (line, column) {
        (Some(l), Some(c)) => format!("{}:{}:{}", path.display(), l, c),
        (Some(l), None) => format!("{}:{}", path.display(), l),
        (None, _) => path.display().to_string(),
    }
}

fn spawn_open(path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    let cmd = "open";
    #[cfg(not(target_os = "macos"))]
    let cmd = "xdg-open";

    Command::new(cmd)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("failed to execute `{cmd}` for {}", path.display()))?;
    Ok(())
}

fn spawn_editor_dir(editor: EditorKind, dir: &Path, cfg: &Config) -> Result<()> {
    let dir_str = dir.to_string_lossy().into_owned();
    match editor {
        EditorKind::Cursor => {
            if let Some(bin) = resolve_cli_bin(
                cfg.opener.editor_bin.as_deref(),
                "cursor",
                "/Applications/Cursor.app/Contents/Resources/app/bin/cursor",
            ) {
                spawn_detached(&bin, &[&dir_str])
            } else {
                spawn_open_with_app("Cursor", dir)
            }
        }
        EditorKind::Code => {
            if let Some(bin) = resolve_cli_bin(
                cfg.opener.editor_bin.as_deref(),
                "code",
                "/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code",
            ) {
                spawn_detached(&bin, &[&dir_str])
            } else {
                spawn_open_with_app("Visual Studio Code", dir)
            }
        }
        EditorKind::Zed => {
            if let Some(bin) = resolve_cli_bin(
                cfg.opener.editor_bin.as_deref(),
                "zed",
                "/Applications/Zed.app/Contents/MacOS/cli",
            ) {
                spawn_detached(&bin, &[&dir_str])
            } else {
                spawn_open_with_app("Zed", dir)
            }
        }
        EditorKind::Open => spawn_open(dir),
    }
}

fn spawn_editor_file(target: &ResolvedTarget, cfg: &Config) -> Result<()> {
    let loc = format_path_line_col(&target.path, target.line, target.column);
    match cfg.opener.editor {
        EditorKind::Cursor => {
            if let Some(bin) = resolve_cli_bin(
                cfg.opener.editor_bin.as_deref(),
                "cursor",
                "/Applications/Cursor.app/Contents/Resources/app/bin/cursor",
            ) {
                spawn_detached(&bin, &["-g", &loc])
            } else {
                spawn_open_with_app("Cursor", &target.path)
            }
        }
        EditorKind::Code => {
            if let Some(bin) = resolve_cli_bin(
                cfg.opener.editor_bin.as_deref(),
                "code",
                "/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code",
            ) {
                spawn_detached(&bin, &["-g", &loc])
            } else {
                spawn_open_with_app("Visual Studio Code", &target.path)
            }
        }
        EditorKind::Zed => {
            if let Some(bin) = resolve_cli_bin(
                cfg.opener.editor_bin.as_deref(),
                "zed",
                "/Applications/Zed.app/Contents/MacOS/cli",
            ) {
                spawn_detached(&bin, &[&loc])
            } else {
                spawn_open_with_app("Zed", &target.path)
            }
        }
        EditorKind::Open => spawn_open(&target.path),
    }
}

fn resolve_cli_bin(override_bin: Option<&str>, name: &str, mac_fallback: &str) -> Option<String> {
    if let Some(bin) = override_bin.filter(|s| !s.trim().is_empty()) {
        return Some(bin.to_string());
    }
    if which_in_path(name) {
        return Some(name.to_string());
    }
    if Path::new(mac_fallback).exists() {
        return Some(mac_fallback.to_string());
    }
    None
}

fn which_in_path(name: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return true;
        }
    }
    false
}

fn spawn_detached(bin: &str, args: &[&str]) -> Result<()> {
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("failed to execute `{bin}` {:?}", args))?;
    Ok(())
}

fn spawn_open_with_app(app: &str, path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg("-a")
            .arg(app)
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("failed to execute `open -a {app}` for {}", path.display()))?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        spawn_open(path)
    }
}
