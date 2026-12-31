use std::fs::{self, File};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow};

use crate::config::{Config, EditorKind};
use crate::rex_client::{ProcessInfo, TerminalProcess};

use super::resolve::{LocationSuffix, normalize_path, parse_location_suffix};
use super::{MissingPathTarget, TargetKind};

pub const DEFAULT_REMOTE_CACHE_DIR: &str = "/tmp/rexkit-remote";
pub const REMOTE_CACHE_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Splits a foreground `ps` command line into argv tokens, respecting simple shell quoting.
pub fn split_command_line(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut has_token = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else if ch == '\\' && q == '"' {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                } else {
                    cur.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    has_token = true;
                }
                '\\' => {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                        has_token = true;
                    }
                }
                c if c.is_whitespace() => {
                    if has_token {
                        out.push(std::mem::take(&mut cur));
                        has_token = false;
                    }
                }
                c => {
                    cur.push(c);
                    has_token = true;
                }
            },
        }
    }
    if has_token {
        out.push(cur);
    }
    out
}

fn normalize_ssh_destination(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return None;
    }
    if let Ok(url) = url::Url::parse(trimmed)
        && url.scheme() == "ssh"
    {
        let host = url.host_str()?.to_string();
        return match url.username() {
            "" => Some(host),
            user => Some(format!("{user}@{host}")),
        };
    }
    let host = match trimmed.rsplit_once('@') {
        Some((_, h)) if !h.is_empty() => h,
        Some(_) => return None,
        None => trimmed,
    };
    if host.is_empty() || host.chars().any(char::is_whitespace) {
        return None;
    }
    Some(host.to_string())
}

/// Options accepted by OpenSSH that consume the following argv token as their value.
fn ssh_option_takes_value(flag: &str) -> bool {
    matches!(
        flag,
        "-B" | "-b"
            | "-c"
            | "-D"
            | "-E"
            | "-e"
            | "-F"
            | "-I"
            | "-i"
            | "-J"
            | "-L"
            | "-l"
            | "-m"
            | "-O"
            | "-o"
            | "-P"
            | "-p"
            | "-Q"
            | "-R"
            | "-S"
            | "-W"
            | "-w"
    )
}

/// Extracts the destination host alias from an `ssh ...` argv list.
pub fn parse_ssh_host_from_args(args: &[String]) -> Option<String> {
    if args.is_empty() {
        return None;
    }
    let mut i = 1usize;
    let mut end_opts = false;
    while i < args.len() {
        let arg = &args[i];
        if !end_opts {
            if arg == "--" {
                end_opts = true;
                i += 1;
                continue;
            }
            if arg.starts_with('-') && arg.len() > 1 {
                if ssh_option_takes_value(arg) {
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
        }
        return normalize_ssh_destination(arg);
    }
    None
}

pub fn is_ssh_process(info: &ProcessInfo) -> bool {
    let check = |s: &str| {
        if s.trim().is_empty() {
            return false;
        }
        Path::new(s)
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n == "ssh")
            .unwrap_or(false)
    };
    check(&info.path)
        || check(&info.name)
        || info.argv0.as_deref().map(check).unwrap_or(false)
        || info.invoked_path.as_deref().map(check).unwrap_or(false)
}

fn read_process_args(pid: u32) -> Option<Vec<String>> {
    let out = Command::new("ps")
        .args(["-ww", "-o", "args=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&out.stdout);
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let tokens = split_command_line(line);
    (!tokens.is_empty()).then_some(tokens)
}

/// Reads the foreground process of a Rex terminal pane and returns the target SSH host alias
/// when it is an `ssh` invocation.
pub fn foreground_ssh_host(proc: &TerminalProcess) -> Option<String> {
    let fg = proc.foreground.as_ref()?;
    if !is_ssh_process(fg) {
        return None;
    }
    let args = read_process_args(fg.pid)?;
    parse_ssh_host_from_args(&args)
}

/// Matches a remote absolute path against the configured `remote.remote_hosts` prefix map.
pub fn host_from_path_prefixes(path: &str, cfg: &Config) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for (host, prefixes) in &cfg.remote.remote_hosts {
        for prefix in prefixes {
            let p = prefix.trim_end_matches('/');
            if p.is_empty() {
                continue;
            }
            let is_match = path == p || path.starts_with(&format!("{p}/"));
            if is_match {
                let len = p.len();
                if best.as_ref().is_none_or(|(best_len, _)| len > *best_len) {
                    best = Some((len, host.clone()));
                }
            }
        }
    }
    best.map(|(_, host)| host)
}

/// Resolves the remote host: foreground SSH target first, then configured path prefix fallback.
pub fn detect_remote_host(
    proc: Option<&TerminalProcess>,
    path: &str,
    cfg: &Config,
) -> Option<String> {
    if !cfg.remote.enabled {
        return None;
    }
    if let Some(proc) = proc
        && let Some(host) = foreground_ssh_host(proc)
    {
        return Some(host);
    }
    host_from_path_prefixes(path, cfg)
}

/// Converts a missing local path into a remote absolute location when it carries an SSH-style
/// absolute path (`/data/...`, possibly with `:line:col` / `#anchor` suffix).
pub fn remote_location_from_missing(
    missing: &MissingPathTarget,
) -> Option<(String, LocationSuffix, TargetKind)> {
    let (base_raw, loc) = parse_location_suffix(&missing.raw);
    let base = base_raw.trim();
    if !base.starts_with('/') || base.starts_with("//") {
        return None;
    }
    if base.chars().any(|c| c.is_control() || c == '\0') {
        return None;
    }
    let normalized = normalize_path(Path::new(base));
    let normalized_str = normalized.to_str()?.to_string();
    let kind = classify_remote_path(&normalized_str);
    Some((normalized_str, loc, kind))
}

pub fn classify_remote_path(remote_path: &str) -> TargetKind {
    super::resolve::classify_path(Path::new(remote_path))
}

pub fn remote_cache_root(cfg: &Config) -> PathBuf {
    cfg.remote
        .cache_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_REMOTE_CACHE_DIR))
}

fn sanitize_host(host: &str) -> Option<String> {
    let sanitized: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        None
    } else {
        Some(sanitized)
    }
}

/// Maps `(host, /absolute/remote/path)` to a deterministic local cache path under
/// `<cache_root>/<host>/<path>` while rejecting traversal components.
pub fn cache_path_for(host: &str, remote_path: &str, cfg: &Config) -> Option<PathBuf> {
    let host = sanitize_host(host)?;
    if !remote_path.starts_with('/') || remote_path.chars().any(|c| c == '\0' || c.is_control()) {
        return None;
    }
    let normalized = normalize_path(Path::new(remote_path));
    let rel = normalized.strip_prefix("/").ok()?;
    if rel.as_os_str().is_empty() {
        return None;
    }
    for comp in rel.components() {
        match comp {
            Component::Normal(_) => {}
            _ => return None,
        }
    }
    Some(remote_cache_root(cfg).join(host).join(rel))
}

pub fn ssh_quote_path(path: &str) -> String {
    format!("'{}'", path.replace('\'', "'\\''"))
}

pub fn build_ssh_cat_args(host: &str, remote_path: &str) -> Vec<String> {
    vec![
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        "ConnectTimeout=10".to_string(),
        host.to_string(),
        "cat".to_string(),
        "--".to_string(),
        ssh_quote_path(remote_path),
    ]
}

/// Pulls a remote file into the local cache using the existing SSH ControlMaster connection.
pub fn pull_remote_file(host: &str, remote_path: &str, cfg: &Config) -> Result<PathBuf> {
    pull_remote_file_with_bin(Path::new("ssh"), host, remote_path, cfg)
}

pub fn pull_remote_file_with_bin(
    ssh_bin: &Path,
    host: &str,
    remote_path: &str,
    cfg: &Config,
) -> Result<PathBuf> {
    if host.trim().is_empty() || host.starts_with('-') {
        return Err(anyhow!("invalid remote host: {host}"));
    }
    let dest = cache_path_for(host, remote_path, cfg)
        .ok_or_else(|| anyhow!("invalid remote path: {remote_path}"))?;
    let parent = dest
        .parent()
        .ok_or_else(|| anyhow!("invalid cache path: {}", dest.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create remote cache dir {}", parent.display()))?;

    let file_name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = parent.join(format!(".{file_name}.part-{}", std::process::id()));
    let stdout = File::create(&tmp)
        .with_context(|| format!("failed to create temp cache file {}", tmp.display()))?;
    let args = build_ssh_cat_args(host, remote_path);
    let output = Command::new(ssh_bin)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::piped())
        .output();
    let output = match output {
        Ok(o) => o,
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            return Err(anyhow!(
                "failed to execute `{}` for remote pull: {err}",
                ssh_bin.display()
            ));
        }
    };
    if !output.status.success() {
        let _ = fs::remove_file(&tmp);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!(
            "ssh pull failed for {host}:{remote_path} ({}): {}",
            output.status,
            stderr.trim()
        ));
    }
    fs::rename(&tmp, &dest)
        .with_context(|| format!("failed to move remote cache file into {}", dest.display()))?;

    let root = remote_cache_root(cfg);
    let _ = prune_remote_cache(&root, REMOTE_CACHE_MAX_AGE);
    Ok(dest)
}

/// Removes cached remote files older than `max_age` and prunes empty directories.
pub fn prune_remote_cache(root: &Path, max_age: Duration) -> Result<usize> {
    fn walk(dir: &Path, max_age: Duration, removed: &mut usize) -> Result<bool> {
        let mut empty = true;
        let entries = match fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => return Ok(false),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                let child_empty = walk(&path, max_age, removed).unwrap_or(false);
                if child_empty {
                    let _ = fs::remove_dir(&path);
                } else {
                    empty = false;
                }
            } else {
                let age = meta
                    .modified()
                    .ok()
                    .and_then(|t| SystemTime::now().duration_since(t).ok())
                    .unwrap_or(Duration::ZERO);
                if age >= max_age {
                    if fs::remove_file(&path).is_ok() {
                        *removed += 1;
                    } else {
                        empty = false;
                    }
                } else {
                    empty = false;
                }
            }
        }
        Ok(empty)
    }

    let mut removed = 0usize;
    if root.exists() {
        let _ = walk(root, max_age, &mut removed);
    }
    Ok(removed)
}

pub fn format_remote_loc(remote_path: &str, line: Option<u32>, column: Option<u32>) -> String {
    match (line, column) {
        (Some(l), Some(c)) => format!("{remote_path}:{l}:{c}"),
        (Some(l), None) => format!("{remote_path}:{l}"),
        (None, _) => remote_path.to_string(),
    }
}

pub fn render_remote_editor_args(
    template: &[String],
    host: &str,
    remote_path: &str,
    line: Option<u32>,
    column: Option<u32>,
    loc: &str,
) -> Vec<String> {
    let line_str = line.unwrap_or(1).to_string();
    let col_str = column.unwrap_or(1).to_string();
    let remote_spec = format!("ssh-remote+{host}");
    let mut has_path_placeholder = false;
    let mut out = Vec::with_capacity(template.len() + 1);
    for raw in template {
        if raw.contains("{path}") || raw.contains("{loc}") {
            has_path_placeholder = true;
        }
        let expanded = raw
            .replace("{loc}", loc)
            .replace("{path}", remote_path)
            .replace("{line}", &line_str)
            .replace("{col}", &col_str)
            .replace("{host}", host)
            .replace("{remote}", &remote_spec);
        out.push(expanded);
    }
    if !has_path_placeholder {
        out.push(loc.to_string());
    }
    out
}

/// Default Remote-SSH arguments for editors with native SSH support.
/// Returns `None` for editors without a supported Remote-SSH CLI protocol.
pub fn default_remote_editor_args(
    editor: &EditorKind,
    host: &str,
    loc: &str,
    reuse_window: bool,
) -> Option<Vec<String>> {
    match editor {
        EditorKind::Cursor | EditorKind::Code | EditorKind::Windsurf | EditorKind::Antigravity => {
            let mut args = vec!["--remote".to_string(), format!("ssh-remote+{host}")];
            if reuse_window {
                args.push("-r".to_string());
            }
            args.push("-g".to_string());
            args.push(loc.to_string());
            Some(args)
        }
        EditorKind::Zed => Some(vec![format!("ssh://{host}{loc}")]),
        EditorKind::Subl | EditorKind::Open | EditorKind::Custom(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CompanionConfig, HubConfig, OpenerConfig, PreviewConfig};
    use std::collections::HashMap;
    use tempfile::TempDir;

    fn cfg_with_cache(dir: &Path) -> Config {
        let mut cfg = Config::default();
        cfg.remote.cache_dir = Some(dir.display().to_string());
        cfg
    }

    #[test]
    fn parse_ssh_args_handles_options_user_and_scheme() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            parse_ssh_host_from_args(&args(&["ssh", "devbox-nl"])),
            Some("devbox-nl".into())
        );
        assert_eq!(
            parse_ssh_host_from_args(&args(&["ssh", "-p", "2222", "xiaobai@devbox-nl"])),
            Some("devbox-nl".into())
        );
        assert_eq!(
            parse_ssh_host_from_args(&args(&["ssh", "-i", "/key", "-T", "devbox-nl", "ls"])),
            Some("devbox-nl".into())
        );
        assert_eq!(
            parse_ssh_host_from_args(&args(&["ssh", "--", "devbox-nl"])),
            Some("devbox-nl".into())
        );
        assert_eq!(
            parse_ssh_host_from_args(&args(&["ssh", "ssh://u@devbox-nl:22"])),
            Some("u@devbox-nl".into())
        );
        assert_eq!(parse_ssh_host_from_args(&args(&["ssh"])), None);
        assert_eq!(
            parse_ssh_host_from_args(&args(&["ssh", "-o", "BatchMode=yes"])),
            None
        );
    }

    #[test]
    fn split_command_line_respects_quotes() {
        let toks = split_command_line("ssh -o 'ProxyCommand=echo hi' devbox-nl");
        assert_eq!(toks, vec!["ssh", "-o", "ProxyCommand=echo hi", "devbox-nl"]);
    }

    #[test]
    fn path_prefix_mapping_matches_longest_prefix() {
        let mut cfg = Config::default();
        let mut map = HashMap::new();
        map.insert("devbox-nl".to_string(), vec!["/data".to_string()]);
        map.insert("devbox-us".to_string(), vec!["/data/code".to_string()]);
        cfg.remote.remote_hosts = map;
        assert_eq!(
            host_from_path_prefixes("/data/docs/report.xlsx", &cfg),
            Some("devbox-nl".into())
        );
        assert_eq!(
            host_from_path_prefixes("/data/code/x.rs", &cfg),
            Some("devbox-us".into())
        );
        assert_eq!(host_from_path_prefixes("/mnt/x", &cfg), None);
    }

    #[test]
    fn cache_path_maps_under_host_and_rejects_traversal() {
        let tmp = TempDir::new().unwrap();
        let cfg = cfg_with_cache(tmp.path());
        let p = cache_path_for("devbox-nl", "/data/docs/report.xlsx", &cfg).unwrap();
        assert_eq!(p, tmp.path().join("devbox-nl/data/docs/report.xlsx"));
        assert_eq!(
            cache_path_for("devbox-nl", "/data/../etc/passwd", &cfg),
            Some(tmp.path().join("devbox-nl/etc/passwd"))
        );
        assert!(cache_path_for("devbox-nl", "relative/path.rs", &cfg).is_none());
        assert!(cache_path_for("", "/data/a.rs", &cfg).is_none());
    }

    #[test]
    fn pull_remote_file_uses_control_master_args_and_prunes_stale_cache() {
        let tmp = TempDir::new().unwrap();
        let cfg = cfg_with_cache(tmp.path());
        let remote_root = TempDir::new().unwrap();
        let remote_file = remote_root.path().join("docs/report.xlsx");
        fs::create_dir_all(remote_file.parent().unwrap()).unwrap();
        fs::write(&remote_file, b"REMOTE-XLSX-BYTES").unwrap();

        // Fake ssh: logs argv and emits the remote file bytes.
        let fake_ssh = tmp.path().join("fake-ssh");
        let log = tmp.path().join("ssh-args.log");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\ncat '{}'\n",
            log.display(),
            remote_file.display()
        );
        fs::write(&fake_ssh, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_ssh, fs::Permissions::from_mode(0o755)).unwrap();
        }

        // Seed a stale cached file that should be pruned.
        let stale = tmp.path().join("old-host/stale.txt");
        fs::create_dir_all(stale.parent().unwrap()).unwrap();
        fs::write(&stale, b"old").unwrap();

        let dest =
            pull_remote_file_with_bin(&fake_ssh, "devbox-nl", "/data/docs/report.xlsx", &cfg)
                .expect("pull with fake ssh");
        assert_eq!(fs::read(&dest).unwrap(), b"REMOTE-XLSX-BYTES");
        assert_eq!(dest, tmp.path().join("devbox-nl/data/docs/report.xlsx"));

        let logged = fs::read_to_string(&log).unwrap();
        let args: Vec<&str> = logged.lines().collect();
        assert!(args.contains(&"BatchMode=yes"));
        assert!(args.contains(&"devbox-nl"));
        assert!(args.contains(&"cat"));
        assert!(args.iter().any(|a| a.contains("/data/docs/report.xlsx")));

        // Zero max-age prunes every cached file (including freshly pulled).
        let removed = prune_remote_cache(tmp.path(), Duration::ZERO).unwrap();
        assert!(
            removed >= 2,
            "expected stale + fresh files pruned, got {removed}"
        );
        assert!(!dest.exists());
    }

    #[test]
    fn remote_editor_args_for_vscode_family_and_zed() {
        let loc = "/data/code/foo.rs:42:10";
        let args = default_remote_editor_args(&EditorKind::Code, "devbox-nl", loc, true).unwrap();
        assert_eq!(
            args,
            vec![
                "--remote",
                "ssh-remote+devbox-nl",
                "-r",
                "-g",
                "/data/code/foo.rs:42:10"
            ]
        );
        let cursor =
            default_remote_editor_args(&EditorKind::Cursor, "devbox-nl", loc, true).unwrap();
        assert_eq!(cursor, args);
        let windsurf =
            default_remote_editor_args(&EditorKind::Windsurf, "devbox-nl", loc, false).unwrap();
        assert_eq!(
            windsurf,
            vec!["--remote", "ssh-remote+devbox-nl", "-g", loc]
        );
        let zed = default_remote_editor_args(&EditorKind::Zed, "devbox-nl", loc, true).unwrap();
        assert_eq!(zed, vec!["ssh://devbox-nl/data/code/foo.rs:42:10"]);
        assert!(default_remote_editor_args(&EditorKind::Subl, "devbox-nl", loc, true).is_none());
    }

    #[test]
    fn remote_location_from_missing_requires_absolute_path() {
        let mk = |raw: &str, path: &str| MissingPathTarget {
            raw: raw.to_string(),
            candidate_path: PathBuf::from(path),
            display: raw.to_string(),
            existing_ancestor: None,
            ancestor_is_parent: false,
            span_utf16: (0, raw.len()),
        };
        let (path, loc, kind) =
            remote_location_from_missing(&mk("/data/code/foo.rs:42:10", "/data/code/foo.rs"))
                .unwrap();
        assert_eq!(path, "/data/code/foo.rs");
        assert_eq!(loc.line, Some(42));
        assert_eq!(loc.column, Some(10));
        assert_eq!(kind, TargetKind::Code);

        assert!(remote_location_from_missing(&mk("./local.rs", "./local.rs")).is_none());
        assert!(remote_location_from_missing(&mk("~/a.rs", "/home/u/a.rs")).is_none());
    }

    #[test]
    fn remote_cache_config_defaults() {
        let cfg = Config::default();
        assert!(cfg.remote.enabled);
        assert_eq!(cfg.remote.cache_dir, None);
        assert!(cfg.remote.remote_hosts.is_empty());
        let _ = (
            OpenerConfig::default(),
            PreviewConfig::default(),
            CompanionConfig::default(),
            HubConfig::default(),
        );
    }
}
