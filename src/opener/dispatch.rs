use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};

use crate::config::{Config, DefaultAction, EditorKind, FolderAction, MarkdownAction, PreviewMode};
use crate::rex_client::RexClient;

use super::remote;
use super::resolve::is_executable_binary;
use super::{DispatchOutcome, MissingPathTarget, ResolvedTarget, TargetKind};

fn preview_mode_label(mode: PreviewMode) -> &'static str {
    match mode {
        PreviewMode::Split => "split",
        PreviewMode::Float => "float",
        PreviewMode::Window => "window",
    }
}

/// Resolves the effective directory action taking `default_action` and `alt` (Cmd+Option+Click)
/// into account.
pub fn effective_folder_action(alt: bool, cfg: &Config) -> FolderAction {
    if alt {
        cfg.opener.folder_alt_action
    } else if cfg.opener.default_action == DefaultAction::Editor {
        FolderAction::Editor
    } else {
        cfg.opener.folder_action
    }
}

/// Resolves the effective Markdown action taking `default_action` and `alt` (Cmd+Option+Click)
/// into account. When primary is `Editor`, `alt` toggles back to `Preview` (and vice versa).
pub fn effective_markdown_action(alt: bool, cfg: &Config) -> MarkdownAction {
    let primary = match cfg.opener.default_action {
        DefaultAction::Editor => MarkdownAction::Editor,
        DefaultAction::Smart => cfg.opener.markdown_action,
    };
    if !alt {
        return primary;
    }
    match primary {
        MarkdownAction::Editor => MarkdownAction::Preview,
        MarkdownAction::Preview => MarkdownAction::Editor,
        MarkdownAction::Open => MarkdownAction::Open,
    }
}

/// Returns the human-readable badge label for an editor in hover tooltips.
pub fn editor_display_label(editor: &EditorKind, cfg: &Config) -> String {
    match editor {
        EditorKind::Cursor => "Cursor".to_string(),
        EditorKind::Code => "VS Code".to_string(),
        EditorKind::Zed => "Zed".to_string(),
        EditorKind::Windsurf => "Windsurf".to_string(),
        EditorKind::Antigravity => "Antigravity".to_string(),
        EditorKind::Subl => "Sublime Text".to_string(),
        EditorKind::Open => "打开".to_string(),
        EditorKind::Custom(name) => {
            if editor == &cfg.opener.editor {
                if let Some(app) = cfg
                    .opener
                    .editor_app
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let app_name = Path::new(app)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(app);
                    return app_name.strip_suffix(".app").unwrap_or(app_name).to_string();
                }
            }
            let trimmed = name.trim();
            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("custom") {
                return trimmed.to_string();
            }
            if editor == &cfg.opener.editor {
                if let Some(bin) = cfg
                    .opener
                    .editor_bin
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Path::new(bin)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(bin)
                        .to_string();
                }
            }
            "编辑器".to_string()
        }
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
        TargetKind::Directory => match effective_folder_action(alt, cfg) {
            FolderAction::Finder => DispatchOutcome {
                action: "finder".to_string(),
                target: target.path.display().to_string(),
                detail: Some(format!("open {}", target.path.display())),
            },
            FolderAction::Open => DispatchOutcome {
                action: "open".to_string(),
                target: target.path.display().to_string(),
                detail: Some(format!("open {}", target.path.display())),
            },
            FolderAction::Editor => plan_editor_dir_dispatch(&cfg.opener.editor, &target.path, cfg),
            FolderAction::Cursor => {
                plan_editor_dir_dispatch(&EditorKind::Cursor, &target.path, cfg)
            }
            FolderAction::Code => plan_editor_dir_dispatch(&EditorKind::Code, &target.path, cfg),
            FolderAction::Zed => plan_editor_dir_dispatch(&EditorKind::Zed, &target.path, cfg),
            FolderAction::RexTab => DispatchOutcome {
                action: "rex_tab".to_string(),
                target: target.path.display().to_string(),
                detail: Some(format!("rex new_window in {}", target.path.display())),
            },
        },
        TargetKind::Markdown => match effective_markdown_action(alt, cfg) {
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
        TargetKind::File if is_executable_binary(&target.path) => DispatchOutcome {
            action: "reveal_in_finder".to_string(),
            target: target.path.display().to_string(),
            detail: Some(format!("open -R {}", target.path.display())),
        },
        TargetKind::Code => plan_editor_dispatch(target, &target_str, cfg),
        TargetKind::File => DispatchOutcome {
            action: "open".to_string(),
            target: target.path.display().to_string(),
            detail: Some(format!("open {}", target.path.display())),
        },
        TargetKind::Image | TargetKind::Pdf => DispatchOutcome {
            action: "open".to_string(),
            target: target.path.display().to_string(),
            detail: Some(format!("open {}", target.path.display())),
        },
    }
}

#[derive(Debug, Clone)]
enum RemoteExecPlan {
    RemoteEditor {
        editor: EditorKind,
        args: Vec<String>,
    },
    LocalOpen,
    LocalPreview {
        anchor: Option<String>,
    },
    LocalEditor {
        target: ResolvedTarget,
    },
}

fn remote_pull_detail(host: &str, remote_path: &str, cfg: &Config) -> String {
    let cached = remote::cache_path_for(host, remote_path, cfg)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| format!("<cache>/{host}{remote_path}"));
    format!("pull {host}:{remote_path} -> {cached}")
}

fn build_remote_editor_plan(
    host: &str,
    remote_path: &str,
    line: Option<u32>,
    column: Option<u32>,
    loc: &str,
    cfg: &Config,
) -> (DispatchOutcome, RemoteExecPlan) {
    let editor = &cfg.opener.editor;
    let cli = editor_cli_label(editor, cfg);

    if editor == &cfg.opener.editor
        && let Some(tpl) = cfg.opener.editor_args.as_ref()
    {
        let args = remote::render_remote_editor_args(tpl, host, remote_path, line, column, loc);
        let detail = format!("{cli} {}", args.join(" "));
        return (
            DispatchOutcome {
                action: editor_action_name(editor),
                target: loc.to_string(),
                detail: Some(detail),
            },
            RemoteExecPlan::RemoteEditor {
                editor: editor.clone(),
                args,
            },
        );
    }

    if let Some(args) = remote::default_remote_editor_args(
        editor,
        host,
        loc,
        cfg.opener.editor_reuse_window,
    ) {
        let detail = format!("{cli} {}", args.join(" "));
        return (
            DispatchOutcome {
                action: editor_action_name(editor),
                target: loc.to_string(),
                detail: Some(detail),
            },
            RemoteExecPlan::RemoteEditor {
                editor: editor.clone(),
                args,
            },
        );
    }

    // No Remote-SSH protocol: pull to local cache and open in the local editor as fallback.
    let cached_path = remote::cache_path_for(host, remote_path, cfg)
        .unwrap_or_else(|| PathBuf::from(remote_path));
    let cached_loc = format_path_line_col(&cached_path, line, column);
    let target = ResolvedTarget {
        raw: remote_path.to_string(),
        path: cached_path,
        kind: TargetKind::Code,
        line,
        column,
        anchor: None,
        display: cached_loc.clone(),
        span_utf16: None,
    };
    let args = default_editor_file_args(editor, &cached_loc, cfg.opener.editor_reuse_window);
    let detail = format!("{cli} {}", args.join(" "));
    (
        DispatchOutcome {
            action: editor_action_name(editor),
            target: cached_loc,
            detail: Some(detail),
        },
        RemoteExecPlan::LocalEditor { target },
    )
}

fn build_remote_plan(
    host: &str,
    remote_path: &str,
    line: Option<u32>,
    column: Option<u32>,
    anchor: Option<String>,
    alt: bool,
    cfg: &Config,
    session_id: Option<&str>,
    block_id: Option<&str>,
) -> (DispatchOutcome, RemoteExecPlan) {
    let loc = remote::format_remote_loc(remote_path, line, column);
    let kind = remote::classify_remote_path(remote_path);
    let open_pull = || {
        (
            DispatchOutcome {
                action: "open".to_string(),
                target: remote_path.to_string(),
                detail: Some(format!(
                    "open {} ({})",
                    remote::cache_path_for(host, remote_path, cfg)
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| remote_path.to_string()),
                    remote_pull_detail(host, remote_path, cfg)
                )),
            },
            RemoteExecPlan::LocalOpen,
        )
    };

    match kind {
        TargetKind::Markdown => match effective_markdown_action(alt, cfg) {
            MarkdownAction::Preview => {
                let mut parts = vec![
                    format!("mode={}", preview_mode_label(cfg.preview.mode)),
                    format!("remote={host}"),
                ];
                if let Some(ref a) = anchor {
                    parts.push(format!("anchor=#{a}"));
                }
                if let Some(sid) = session_id {
                    parts.push(format!("session={sid}"));
                }
                if let Some(bid) = block_id {
                    parts.push(format!("block={bid}"));
                }
                (
                    DispatchOutcome {
                        action: "preview_markdown".to_string(),
                        target: remote_path.to_string(),
                        detail: Some(parts.join(", ")),
                    },
                    RemoteExecPlan::LocalPreview { anchor },
                )
            }
            MarkdownAction::Editor => {
                build_remote_editor_plan(host, remote_path, line, column, &loc, cfg)
            }
            MarkdownAction::Open => open_pull(),
        },
        TargetKind::Code => {
            if cfg.opener.editor == EditorKind::Open {
                open_pull()
            } else {
                build_remote_editor_plan(host, remote_path, line, column, &loc, cfg)
            }
        }
        TargetKind::Image | TargetKind::Pdf | TargetKind::File | TargetKind::Directory => {
            open_pull()
        }
    }
}

/// Plans a remote dispatch without performing network or filesystem side effects.
pub fn plan_remote_dispatch(
    host: &str,
    remote_path: &str,
    line: Option<u32>,
    column: Option<u32>,
    alt: bool,
    cfg: &Config,
    session_id: Option<&str>,
    block_id: Option<&str>,
) -> DispatchOutcome {
    build_remote_plan(
        host,
        remote_path,
        line,
        column,
        None,
        alt,
        cfg,
        session_id,
        block_id,
    )
    .0
}

#[allow(clippy::too_many_arguments)]
fn dispatch_remote_internal(
    host: &str,
    remote_path: &str,
    line: Option<u32>,
    column: Option<u32>,
    anchor: Option<String>,
    alt: bool,
    cfg: &Config,
    session_id: Option<&str>,
    block_id: Option<&str>,
    dry_run: bool,
) -> Result<DispatchOutcome> {
    let (mut outcome, plan) = build_remote_plan(
        host,
        remote_path,
        line,
        column,
        anchor,
        alt,
        cfg,
        session_id,
        block_id,
    );
    if dry_run {
        return Ok(outcome);
    }

    match plan {
        RemoteExecPlan::RemoteEditor { editor, args } => {
            let override_bin = if editor == cfg.opener.editor {
                cfg.opener.editor_bin.as_deref()
            } else {
                None
            };
            let bin = resolve_editor_cli(&editor, override_bin).ok_or_else(|| {
                anyhow::anyhow!(
                    "failed to resolve editor CLI for remote open: {}",
                    editor.as_str()
                )
            })?;
            let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
            spawn_detached(&bin, &arg_refs)?;
        }
        RemoteExecPlan::LocalOpen => {
            let cached = remote::pull_remote_file(host, remote_path, cfg)?;
            spawn_open(&cached)?;
        }
        RemoteExecPlan::LocalPreview { anchor } => {
            let cached = remote::pull_remote_file(host, remote_path, cfg)?;
            let opts = crate::preview::PreviewOpenOptions {
                mode: None,
                session_id: session_id.map(ToOwned::to_owned),
                block_id: block_id.map(ToOwned::to_owned),
                ..Default::default()
            };
            let res = crate::preview::open_markdown_file_with_opts(
                &cached,
                anchor.as_deref(),
                opts,
                cfg,
            )?;
            outcome.detail = res.message.or(Some(format!(
                "remote={host}, mode={}, tab_id={}",
                res.mode, res.tab_id
            )));
        }
        RemoteExecPlan::LocalEditor { target } => {
            let _ = remote::pull_remote_file(host, remote_path, cfg)?;
            spawn_editor_file(&target, cfg)?;
        }
    }
    Ok(outcome)
}

/// Dispatches a target located on a remote SSH host (Remote-SSH for code/editors, local cache pull
/// + system open / native preview for non-code files and Markdown preview).
#[allow(clippy::too_many_arguments)]
pub fn dispatch_remote_in_context(
    host: &str,
    remote_path: &str,
    line: Option<u32>,
    column: Option<u32>,
    alt: bool,
    cfg: &Config,
    session_id: Option<&str>,
    block_id: Option<&str>,
    dry_run: bool,
) -> Result<DispatchOutcome> {
    dispatch_remote_internal(
        host,
        remote_path,
        line,
        column,
        None,
        alt,
        cfg,
        session_id,
        block_id,
        dry_run,
    )
}

/// When `missing` is a remote absolute path inside an SSH session (or matched by configured
/// `remote.remote_hosts` prefixes), dispatch it to Remote-SSH or local cache pull. Returns
/// `Ok(None)` when the target is not a remote context, so callers fall back to existing behavior.
pub fn dispatch_missing_path_in_context(
    missing: &MissingPathTarget,
    alt: bool,
    cfg: &Config,
    session_id: Option<&str>,
    block_id: Option<&str>,
    dry_run: bool,
) -> Result<Option<DispatchOutcome>> {
    if !cfg.remote.enabled {
        return Ok(None);
    }
    let Some((remote_path, loc, _kind)) = remote::remote_location_from_missing(missing) else {
        return Ok(None);
    };
    let proc = match (session_id, block_id) {
        (Some(sid), Some(bid)) => RexClient::new().terminal_process(sid, bid).ok(),
        _ => None,
    };
    let Some(host) = remote::detect_remote_host(proc.as_ref(), &remote_path, cfg) else {
        return Ok(None);
    };
    let outcome = dispatch_remote_internal(
        &host,
        &remote_path,
        loc.line,
        loc.column,
        loc.anchor,
        alt,
        cfg,
        session_id,
        block_id,
        dry_run,
    )?;
    Ok(Some(outcome))
}

fn render_file_args(template: &[String], target: &ResolvedTarget, loc: &str) -> Vec<String> {
    let path_str = target.path.display().to_string();
    let line_str = target.line.unwrap_or(1).to_string();
    let col_str = target.column.unwrap_or(1).to_string();
    let mut has_path_placeholder = false;
    let mut out = Vec::with_capacity(template.len() + 1);
    for raw in template {
        if raw.contains("{path}") || raw.contains("{loc}") {
            has_path_placeholder = true;
        }
        let expanded = raw
            .replace("{loc}", loc)
            .replace("{path}", &path_str)
            .replace("{line}", &line_str)
            .replace("{col}", &col_str);
        out.push(expanded);
    }
    if !has_path_placeholder {
        out.push(loc.to_string());
    }
    out
}

fn render_dir_args(template: &[String], dir: &Path) -> Vec<String> {
    let dir_str = dir.display().to_string();
    let mut has_path_placeholder = false;
    let mut out = Vec::with_capacity(template.len() + 1);
    for raw in template {
        if raw.contains("{path}") || raw.contains("{loc}") {
            has_path_placeholder = true;
        }
        let expanded = raw.replace("{loc}", &dir_str).replace("{path}", &dir_str);
        out.push(expanded);
    }
    if !has_path_placeholder {
        out.push(dir_str);
    }
    out
}

fn default_editor_file_args(editor: &EditorKind, loc: &str, reuse_window: bool) -> Vec<String> {
    match editor {
        EditorKind::Cursor
        | EditorKind::Code
        | EditorKind::Windsurf
        | EditorKind::Antigravity => {
            if reuse_window {
                vec!["-r".to_string(), "-g".to_string(), loc.to_string()]
            } else {
                vec!["-g".to_string(), loc.to_string()]
            }
        }
        EditorKind::Zed | EditorKind::Subl | EditorKind::Custom(_) => vec![loc.to_string()],
        EditorKind::Open => vec![],
    }
}

fn effective_editor_file_args(
    editor: &EditorKind,
    target: &ResolvedTarget,
    loc: &str,
    cfg: &Config,
) -> Vec<String> {
    if editor == &cfg.opener.editor {
        if let Some(ref tpl) = cfg.opener.editor_args {
            return render_file_args(tpl, target, loc);
        }
    }
    default_editor_file_args(editor, loc, cfg.opener.editor_reuse_window)
}

fn effective_editor_dir_args(editor: &EditorKind, dir: &Path, cfg: &Config) -> Vec<String> {
    if editor == &cfg.opener.editor {
        if let Some(ref tpl) = cfg.opener.editor_dir_args {
            return render_dir_args(tpl, dir);
        }
    }
    vec![dir.display().to_string()]
}

fn editor_cli_label(editor: &EditorKind, cfg: &Config) -> String {
    if editor == &cfg.opener.editor {
        if let Some(bin) = cfg
            .opener
            .editor_bin
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return bin.to_string();
        }
    }
    match editor {
        EditorKind::Cursor => "cursor".to_string(),
        EditorKind::Code => "code".to_string(),
        EditorKind::Zed => "zed".to_string(),
        EditorKind::Windsurf => "windsurf".to_string(),
        EditorKind::Antigravity => "agy".to_string(),
        EditorKind::Subl => "subl".to_string(),
        EditorKind::Open => "open".to_string(),
        EditorKind::Custom(name) => {
            if !name.trim().is_empty() && !name.eq_ignore_ascii_case("custom") {
                name.trim().to_string()
            } else {
                "editor".to_string()
            }
        }
    }
}

fn editor_action_name(editor: &EditorKind) -> String {
    let raw = editor.as_str().trim();
    if raw.is_empty() {
        "custom".to_string()
    } else {
        raw.to_string()
    }
}

fn plan_editor_dir_dispatch(editor: &EditorKind, dir: &Path, cfg: &Config) -> DispatchOutcome {
    let dir_str = dir.display().to_string();
    if *editor == EditorKind::Open {
        return DispatchOutcome {
            action: "open".to_string(),
            target: dir_str.clone(),
            detail: Some(format!("open {dir_str}")),
        };
    }
    let args = effective_editor_dir_args(editor, dir, cfg);
    let cli = editor_cli_label(editor, cfg);
    let detail = if editor == &cfg.opener.editor
        && cfg.opener.editor_bin.is_none()
        && cfg.opener.editor_args.is_none()
        && cfg.opener.editor_dir_args.is_none()
        && cfg.opener.editor_app.is_some()
        && matches!(editor, EditorKind::Custom(_))
    {
        format!(
            "open -a {} {}",
            cfg.opener.editor_app.as_deref().unwrap_or(""),
            dir_str
        )
    } else {
        format!("{cli} {}", args.join(" "))
    };
    DispatchOutcome {
        action: editor_action_name(editor),
        target: dir_str,
        detail: Some(detail),
    }
}

fn plan_editor_dispatch(
    target: &ResolvedTarget,
    target_str: &str,
    cfg: &Config,
) -> DispatchOutcome {
    let editor = &cfg.opener.editor;
    if *editor == EditorKind::Open {
        return DispatchOutcome {
            action: "open".to_string(),
            target: target.path.display().to_string(),
            detail: Some(format!("open {}", target.path.display())),
        };
    }
    let args = effective_editor_file_args(editor, target, target_str, cfg);
    let cli = editor_cli_label(editor, cfg);
    let detail = if cfg.opener.editor_bin.is_none()
        && cfg.opener.editor_args.is_none()
        && cfg.opener.editor_app.is_some()
        && matches!(editor, EditorKind::Custom(_))
    {
        format!(
            "open -a {} {}",
            cfg.opener.editor_app.as_deref().unwrap_or(""),
            target.path.display()
        )
    } else {
        format!("{cli} {}", args.join(" "))
    };
    DispatchOutcome {
        action: editor_action_name(editor),
        target: target_str.to_string(),
        detail: Some(detail),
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
        TargetKind::Directory => match effective_folder_action(alt, cfg) {
            FolderAction::Finder | FolderAction::Open => {
                spawn_open(&target.path)?;
            }
            FolderAction::Editor => {
                spawn_editor_dir(&cfg.opener.editor, &target.path, cfg)?;
            }
            FolderAction::Cursor => {
                spawn_editor_dir(&EditorKind::Cursor, &target.path, cfg)?;
            }
            FolderAction::Code => {
                spawn_editor_dir(&EditorKind::Code, &target.path, cfg)?;
            }
            FolderAction::Zed => {
                spawn_editor_dir(&EditorKind::Zed, &target.path, cfg)?;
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
        },
        TargetKind::Markdown => match effective_markdown_action(alt, cfg) {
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
        TargetKind::File if is_executable_binary(&target.path) => {
            spawn_reveal_in_finder(&target.path)?;
        }
        TargetKind::Code => {
            spawn_editor_file(target, cfg)?;
        }
        TargetKind::File => {
            spawn_open(&target.path)?;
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

fn macos_open_bin() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        if Path::new("/usr/bin/open").is_file() {
            "/usr/bin/open"
        } else {
            "open"
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        "xdg-open"
    }
}

fn spawn_reveal_in_finder(path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let open_bin = macos_open_bin();
        Command::new(open_bin)
            .arg("-R")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("failed to execute `{open_bin} -R` for {}", path.display()))?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let target = path.parent().unwrap_or(path);
        spawn_open(target)
    }
}

fn spawn_open(path: &Path) -> Result<()> {
    let cmd = macos_open_bin();

    Command::new(cmd)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("failed to execute `{cmd}` for {}", path.display()))?;
    Ok(())
}

fn fallback_macos_app(editor: &EditorKind, cfg: &Config) -> Option<String> {
    if editor == &cfg.opener.editor {
        if let Some(app) = cfg
            .opener
            .editor_app
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(app.to_string());
        }
    }
    match editor {
        EditorKind::Cursor => Some("Cursor".to_string()),
        EditorKind::Code => Some("Visual Studio Code".to_string()),
        EditorKind::Zed => Some("Zed".to_string()),
        EditorKind::Windsurf => Some("Windsurf".to_string()),
        EditorKind::Antigravity => Some("Antigravity".to_string()),
        EditorKind::Subl => Some("Sublime Text".to_string()),
        EditorKind::Open => None,
        EditorKind::Custom(name) => {
            let trimmed = name.trim();
            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("custom") {
                Some(trimmed.to_string())
            } else {
                None
            }
        }
    }
}

fn spawn_editor_dir(editor: &EditorKind, dir: &Path, cfg: &Config) -> Result<()> {
    if *editor == EditorKind::Open {
        return spawn_open(dir);
    }
    let override_bin = if editor == &cfg.opener.editor {
        cfg.opener.editor_bin.as_deref()
    } else {
        None
    };
    let args = effective_editor_dir_args(editor, dir, cfg);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Some(bin) = resolve_editor_cli(editor, override_bin) {
        if spawn_detached(&bin, &arg_refs).is_ok() {
            return Ok(());
        }
    }
    if let Some(app) = fallback_macos_app(editor, cfg) {
        return spawn_open_with_app(&app, dir);
    }
    spawn_open(dir)
}

fn spawn_editor_file(target: &ResolvedTarget, cfg: &Config) -> Result<()> {
    let editor = &cfg.opener.editor;
    if *editor == EditorKind::Open {
        return spawn_open(&target.path);
    }
    let loc = format_path_line_col(&target.path, target.line, target.column);
    let override_bin = cfg.opener.editor_bin.as_deref();
    let args = effective_editor_file_args(editor, target, &loc, cfg);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Some(bin) = resolve_editor_cli(editor, override_bin) {
        if spawn_detached(&bin, &arg_refs).is_ok() {
            return Ok(());
        }
    }
    if let Some(app) = fallback_macos_app(editor, cfg) {
        return spawn_open_with_app(&app, &target.path);
    }
    spawn_open(&target.path)
}

/// Resolves the CLI executable path for `editor` robustly even under minimal GUI `PATH`
/// (`/usr/bin:/bin:/usr/sbin:/sbin`): checks `override_bin` -> `PATH` -> standard macOS CLI
/// directories (`/opt/homebrew/bin`, `/usr/local/bin`, `~/.local/bin`, `~/.bun/bin`,
/// `~/.cargo/bin`) -> macOS `.app` bundle CLI paths (in `/Applications` and `~/Applications`).
pub fn resolve_editor_cli(editor: &EditorKind, override_bin: Option<&str>) -> Option<PathBuf> {
    let (names, app_rel_paths): (Vec<&str>, &[&str]) = match editor {
        EditorKind::Cursor => (
            vec!["cursor"],
            &["Cursor.app/Contents/Resources/app/bin/cursor"],
        ),
        EditorKind::Code => (
            vec!["code"],
            &[
                "Visual Studio Code.app/Contents/Resources/app/bin/code",
                "Visual Studio Code - Insiders.app/Contents/Resources/app/bin/code",
            ],
        ),
        EditorKind::Zed => (vec!["zed"], &["Zed.app/Contents/MacOS/cli"]),
        EditorKind::Windsurf => (
            vec!["windsurf"],
            &["Windsurf.app/Contents/Resources/app/bin/windsurf"],
        ),
        EditorKind::Antigravity => (
            vec!["agy", "antigravity"],
            &[
                "Antigravity.app/Contents/Resources/app/bin/agy",
                "Antigravity.app/Contents/Resources/app/bin/antigravity",
            ],
        ),
        EditorKind::Subl => (
            vec!["subl"],
            &["Sublime Text.app/Contents/SharedSupport/bin/subl"],
        ),
        EditorKind::Open => return None,
        EditorKind::Custom(name) => {
            let trimmed = name.trim();
            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("custom") {
                (vec![trimmed], &[])
            } else {
                (vec![], &[])
            }
        }
    };

    let home = dirs::home_dir();
    let path_var = std::env::var_os("PATH");
    let extra_dirs = standard_cli_dirs(home.as_deref());
    let app_bins = standard_app_cli_paths(home.as_deref(), app_rel_paths);

    if let Some(raw) = override_bin.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(found) = resolve_cli_in_candidates(
            Some(raw),
            "",
            path_var.as_deref(),
            &extra_dirs,
            &[],
        ) {
            return Some(found);
        }
    }

    for name in &names {
        let p = Path::new(name);
        if (p.components().count() > 1 || p.is_absolute()) && p.is_file() {
            return Some(p.to_path_buf());
        }
        if let Some(found) = find_in_path_and_dirs(name, path_var.as_deref(), &extra_dirs) {
            return Some(found);
        }
    }

    for candidate in &app_bins {
        if candidate.is_file() {
            return Some(candidate.clone());
        }
    }

    None
}

fn standard_cli_dirs(home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ];
    if let Some(h) = home {
        dirs.push(h.join(".local/bin"));
        dirs.push(h.join(".bun/bin"));
        dirs.push(h.join(".cargo/bin"));
    }
    dirs
}

fn standard_app_cli_paths(home: Option<&Path>, rel_paths: &[&str]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for rel in rel_paths {
        out.push(PathBuf::from("/Applications").join(rel));
        if let Some(h) = home {
            out.push(h.join("Applications").join(rel));
        }
    }
    out
}

pub(crate) fn resolve_cli_in_candidates(
    override_bin: Option<&str>,
    name: &str,
    path_var: Option<&OsStr>,
    extra_dirs: &[PathBuf],
    app_bins: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(raw) = override_bin.map(str::trim).filter(|s| !s.is_empty()) {
        let p = Path::new(raw);
        if p.components().count() > 1 || p.is_absolute() {
            if p.is_file() {
                return Some(p.to_path_buf());
            }
        } else if let Some(found) = find_in_path_and_dirs(raw, path_var, extra_dirs) {
            return Some(found);
        }
    }

    if let Some(found) = find_in_path_and_dirs(name, path_var, extra_dirs) {
        return Some(found);
    }

    for candidate in app_bins {
        if candidate.is_file() {
            return Some(candidate.clone());
        }
    }

    None
}

fn find_in_path_and_dirs(
    name: &str,
    path_var: Option<&OsStr>,
    extra_dirs: &[PathBuf],
) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    if let Some(paths) = path_var {
        for dir in std::env::split_paths(paths) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    for dir in extra_dirs {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn augmented_path_env() -> Option<std::ffi::OsString> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    for extra in standard_cli_dirs(dirs::home_dir().as_deref()) {
        if !dirs.contains(&extra) {
            dirs.push(extra);
        }
    }
    std::env::join_paths(dirs).ok()
}

fn spawn_detached(bin: &Path, args: &[&str]) -> Result<()> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(path_env) = augmented_path_env() {
        cmd.env("PATH", path_env);
    }
    cmd.spawn()
        .with_context(|| format!("failed to execute `{}` {:?}", bin.display(), args))?;
    Ok(())
}

fn macos_app_exists(app: &str) -> bool {
    let p = Path::new(app);
    if (p.is_absolute() || app.ends_with(".app")) && p.exists() {
        return true;
    }
    let bundle = if app.ends_with(".app") {
        app.to_string()
    } else {
        format!("{app}.app")
    };
    if Path::new("/Applications").join(&bundle).exists() {
        return true;
    }
    if let Some(home) = dirs::home_dir() {
        if home.join("Applications").join(&bundle).exists() {
            return true;
        }
    }
    false
}

fn spawn_open_with_app(app: &str, path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        if macos_app_exists(app) {
            let open_bin = macos_open_bin();
            if Command::new(open_bin)
                .arg("-a")
                .arg(app)
                .arg(path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .is_ok()
            {
                return Ok(());
            }
        }
        spawn_open(path)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        spawn_open(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn resolve_cli_finds_standard_dirs_and_app_bundle_under_minimal_path() {
        let tmp = TempDir::new().expect("tempdir");
        let extra_bin_dir = tmp.path().join("homebrew_bin");
        let app_cli = tmp
            .path()
            .join("Applications/Cursor.app/Contents/Resources/app/bin/cursor");
        fs::create_dir_all(&extra_bin_dir).unwrap();
        fs::create_dir_all(app_cli.parent().unwrap()).unwrap();
        fs::write(&app_cli, "#!/bin/sh\n").unwrap();

        let minimal_path = OsString::from("/usr/bin:/bin:/usr/sbin:/sbin");

        // 1. Not in minimal PATH or extra_dirs -> falls back to `.app` bundle CLI
        let found_app = resolve_cli_in_candidates(
            None,
            "cursor",
            Some(&minimal_path),
            std::slice::from_ref(&extra_bin_dir),
            std::slice::from_ref(&app_cli),
        );
        assert_eq!(found_app.as_deref(), Some(app_cli.as_path()));

        // 2. Present in extra_dirs (e.g. /opt/homebrew/bin) -> prefers CLI dir over `.app`
        let extra_cursor = extra_bin_dir.join("cursor");
        fs::write(&extra_cursor, "#!/bin/sh\n").unwrap();
        let found_extra = resolve_cli_in_candidates(
            None,
            "cursor",
            Some(&minimal_path),
            std::slice::from_ref(&extra_bin_dir),
            std::slice::from_ref(&app_cli),
        );
        assert_eq!(found_extra.as_deref(), Some(extra_cursor.as_path()));

        // 3. Explicit override_bin wins when it exists; nonexistent override_bin falls back gracefully
        let custom = tmp.path().join("custom-cursor");
        fs::write(&custom, "#!/bin/sh\n").unwrap();
        let found_override = resolve_cli_in_candidates(
            custom.to_str(),
            "cursor",
            Some(&minimal_path),
            std::slice::from_ref(&extra_bin_dir),
            std::slice::from_ref(&app_cli),
        );
        assert_eq!(found_override.as_deref(), Some(custom.as_path()));

        let fallback_after_bad_override = resolve_cli_in_candidates(
            Some("/nonexistent/override/cursor"),
            "cursor",
            Some(&minimal_path),
            std::slice::from_ref(&extra_bin_dir),
            std::slice::from_ref(&app_cli),
        );
        assert_eq!(
            fallback_after_bad_override.as_deref(),
            Some(extra_cursor.as_path())
        );

        // 4. Missing everywhere -> returns None cleanly (caller falls back to `open -a` / `open`)
        let missing = resolve_cli_in_candidates(
            None,
            "zed",
            Some(&minimal_path),
            std::slice::from_ref(&extra_bin_dir),
            &[],
        );
        assert_eq!(missing, None);
    }
}
