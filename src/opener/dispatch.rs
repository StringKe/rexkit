use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};

use crate::config::{Config, EditorKind, FolderAction, MarkdownAction, PreviewMode};
use crate::rex_client::RexClient;

use super::resolve::is_executable_binary;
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
        TargetKind::File if is_executable_binary(&target.path) => DispatchOutcome {
            action: "reveal_in_finder".to_string(),
            target: target.path.display().to_string(),
            detail: Some(format!("open -R {}", target.path.display())),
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
        TargetKind::File if is_executable_binary(&target.path) => {
            spawn_reveal_in_finder(&target.path)?;
        }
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

fn spawn_editor_dir(editor: EditorKind, dir: &Path, cfg: &Config) -> Result<()> {
    let dir_str = dir.to_string_lossy().into_owned();
    let override_bin = if editor == cfg.opener.editor {
        cfg.opener.editor_bin.as_deref()
    } else {
        None
    };
    match editor {
        EditorKind::Cursor => {
            if let Some(bin) = resolve_editor_cli(EditorKind::Cursor, override_bin) {
                if spawn_detached(&bin, &[&dir_str]).is_ok() {
                    return Ok(());
                }
            }
            spawn_open_with_app("Cursor", dir)
        }
        EditorKind::Code => {
            if let Some(bin) = resolve_editor_cli(EditorKind::Code, override_bin) {
                if spawn_detached(&bin, &[&dir_str]).is_ok() {
                    return Ok(());
                }
            }
            spawn_open_with_app("Visual Studio Code", dir)
        }
        EditorKind::Zed => {
            if let Some(bin) = resolve_editor_cli(EditorKind::Zed, override_bin) {
                if spawn_detached(&bin, &[&dir_str]).is_ok() {
                    return Ok(());
                }
            }
            spawn_open_with_app("Zed", dir)
        }
        EditorKind::Open => spawn_open(dir),
    }
}

fn spawn_editor_file(target: &ResolvedTarget, cfg: &Config) -> Result<()> {
    let loc = format_path_line_col(&target.path, target.line, target.column);
    let override_bin = cfg.opener.editor_bin.as_deref();
    match cfg.opener.editor {
        EditorKind::Cursor => {
            if let Some(bin) = resolve_editor_cli(EditorKind::Cursor, override_bin) {
                if spawn_detached(&bin, &["-g", &loc]).is_ok() {
                    return Ok(());
                }
            }
            spawn_open_with_app("Cursor", &target.path)
        }
        EditorKind::Code => {
            if let Some(bin) = resolve_editor_cli(EditorKind::Code, override_bin) {
                if spawn_detached(&bin, &["-g", &loc]).is_ok() {
                    return Ok(());
                }
            }
            spawn_open_with_app("Visual Studio Code", &target.path)
        }
        EditorKind::Zed => {
            if let Some(bin) = resolve_editor_cli(EditorKind::Zed, override_bin) {
                if spawn_detached(&bin, &[&loc]).is_ok() {
                    return Ok(());
                }
            }
            spawn_open_with_app("Zed", &target.path)
        }
        EditorKind::Open => spawn_open(&target.path),
    }
}

/// Resolves the CLI executable path for `editor` robustly even under minimal GUI `PATH`
/// (`/usr/bin:/bin:/usr/sbin:/sbin`): checks `override_bin` -> `PATH` -> standard macOS CLI
/// directories (`/opt/homebrew/bin`, `/usr/local/bin`, `~/.local/bin`, `~/.bun/bin`,
/// `~/.cargo/bin`) -> macOS `.app` bundle CLI paths (in `/Applications` and `~/Applications`).
pub fn resolve_editor_cli(editor: EditorKind, override_bin: Option<&str>) -> Option<PathBuf> {
    let (name, app_rel_paths): (&str, &[&str]) = match editor {
        EditorKind::Cursor => (
            "cursor",
            &["Cursor.app/Contents/Resources/app/bin/cursor"],
        ),
        EditorKind::Code => (
            "code",
            &[
                "Visual Studio Code.app/Contents/Resources/app/bin/code",
                "Visual Studio Code - Insiders.app/Contents/Resources/app/bin/code",
            ],
        ),
        EditorKind::Zed => ("zed", &["Zed.app/Contents/MacOS/cli"]),
        EditorKind::Open => return None,
    };

    let home = dirs::home_dir();
    let path_var = std::env::var_os("PATH");
    let extra_dirs = standard_cli_dirs(home.as_deref());
    let app_bins = standard_app_cli_paths(home.as_deref(), app_rel_paths);

    resolve_cli_in_candidates(
        override_bin,
        name,
        path_var.as_deref(),
        &extra_dirs,
        &app_bins,
    )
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
    let bundle = format!("{app}.app");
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
