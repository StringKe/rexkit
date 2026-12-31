use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use rexkit::config::{Config, EditorKind, MarkdownAction, OpenerConfig};
use rexkit::opener::{
    MissingPathTarget, dispatch_missing_path_in_context, plan_remote_dispatch,
    resolve_missing_absolute_input,
};
use tempfile::TempDir;

fn remote_cfg(cache: &TempDir) -> Config {
    let mut cfg = Config::default();
    cfg.remote.cache_dir = Some(cache.path().display().to_string());
    cfg
}

fn missing(raw: &str, candidate: &str) -> MissingPathTarget {
    MissingPathTarget {
        raw: raw.to_string(),
        candidate_path: PathBuf::from(candidate),
        display: raw.to_string(),
        existing_ancestor: None,
        ancestor_is_parent: false,
        span_utf16: (0, raw.len()),
    }
}

#[test]
fn remote_code_opens_with_remote_ssh_and_line_column_for_vscode_family() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = remote_cfg(&tmp);
    cfg.opener.editor = EditorKind::Code;

    let plan = plan_remote_dispatch(
        "devbox-nl",
        "/data/code/growth-workspace/crates/foo/src/lib.rs",
        Some(42),
        Some(7),
        false,
        &cfg,
        None,
        None,
    );
    assert_eq!(plan.action, "code");
    assert_eq!(
        plan.target,
        "/data/code/growth-workspace/crates/foo/src/lib.rs:42:7"
    );
    assert_eq!(
        plan.detail.as_deref(),
        Some(
            "code --remote ssh-remote+devbox-nl -r -g /data/code/growth-workspace/crates/foo/src/lib.rs:42:7"
        )
    );

    cfg.opener.editor = EditorKind::Cursor;
    let plan = plan_remote_dispatch(
        "devbox-nl",
        "/data/a.rs",
        Some(12),
        None,
        false,
        &cfg,
        None,
        None,
    );
    assert_eq!(
        plan.detail.as_deref(),
        Some("cursor --remote ssh-remote+devbox-nl -r -g /data/a.rs:12")
    );

    // reuse-window can be disabled by config
    cfg.opener.editor_reuse_window = false;
    let plan = plan_remote_dispatch(
        "devbox-nl",
        "/data/a.rs",
        Some(12),
        None,
        false,
        &cfg,
        None,
        None,
    );
    assert_eq!(
        plan.detail.as_deref(),
        Some("cursor --remote ssh-remote+devbox-nl -g /data/a.rs:12")
    );
}

#[test]
fn remote_code_supports_zed_ssh_url_and_custom_editor_template() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = remote_cfg(&tmp);
    cfg.opener.editor = EditorKind::Zed;
    let plan = plan_remote_dispatch(
        "devbox-nl",
        "/data/code/lib.rs",
        Some(9),
        Some(3),
        false,
        &cfg,
        None,
        None,
    );
    assert_eq!(plan.action, "zed");
    assert_eq!(
        plan.detail.as_deref(),
        Some("zed ssh://devbox-nl/data/code/lib.rs:9:3")
    );

    cfg.opener.editor = EditorKind::Custom("webstorm".into());
    cfg.opener.editor_args = Some(vec![
        "--remote".into(),
        "{host}".into(),
        "-r".into(),
        "-g".into(),
        "{loc}".into(),
    ]);
    let plan = plan_remote_dispatch(
        "devbox-nl",
        "/data/a.rs",
        Some(2),
        None,
        false,
        &cfg,
        None,
        None,
    );
    assert_eq!(
        plan.detail.as_deref(),
        Some("webstorm --remote devbox-nl -r -g /data/a.rs:2")
    );
}

#[test]
fn remote_non_code_and_markdown_preview_use_cache_pull_plans() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = remote_cfg(&tmp);
    cfg.opener.editor = EditorKind::Code;
    cfg.opener.default_action = rexkit::config::DefaultAction::Editor;

    // .xlsx always goes system open after pull even when default_action=editor
    let plan = plan_remote_dispatch(
        "devbox-nl",
        "/data/docs/report.xlsx",
        None,
        None,
        false,
        &cfg,
        None,
        None,
    );
    assert_eq!(plan.action, "open");
    assert_eq!(plan.target, "/data/docs/report.xlsx");
    let detail = plan.detail.unwrap();
    assert!(detail.starts_with("open "), "{detail}");
    assert!(
        detail.contains(&format!(
            "{}/devbox-nl/data/docs/report.xlsx",
            tmp.path().display()
        )),
        "{detail}"
    );
    assert!(
        detail.contains("pull devbox-nl:/data/docs/report.xlsx"),
        "{detail}"
    );

    // image also opens via system open after pull
    let plan = plan_remote_dispatch(
        "devbox-nl",
        "/data/img/chart.png",
        None,
        None,
        false,
        &cfg,
        None,
        None,
    );
    assert_eq!(plan.action, "open");

    // Markdown default preview uses native preview after pull
    cfg.opener.default_action = rexkit::config::DefaultAction::Smart;
    let plan = plan_remote_dispatch(
        "devbox-nl",
        "/data/docs/guide.md",
        None,
        None,
        false,
        &cfg,
        Some("s1"),
        Some("b1"),
    );
    assert_eq!(plan.action, "preview_markdown");
    assert_eq!(
        plan.detail.as_deref(),
        Some("mode=split, remote=devbox-nl, session=s1, block=b1")
    );

    // Markdown with markdown_action=editor uses Remote-SSH
    cfg.opener.markdown_action = MarkdownAction::Editor;
    let plan = plan_remote_dispatch(
        "devbox-nl",
        "/data/docs/guide.md",
        Some(3),
        None,
        false,
        &cfg,
        None,
        None,
    );
    assert_eq!(plan.action, "code");
    assert_eq!(
        plan.detail.as_deref(),
        Some("code --remote ssh-remote+devbox-nl -r -g /data/docs/guide.md:3")
    );
}

#[test]
fn missing_remote_path_uses_prefix_mapping_and_falls_back_without_session() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = remote_cfg(&tmp);
    cfg.opener.editor = EditorKind::Code;

    // No session and no prefix mapping -> fallback (None) to existing local behavior.
    let m = missing("/data/code/lib.rs:42", "/data/code/lib.rs");
    assert!(
        dispatch_missing_path_in_context(&m, false, &cfg, None, None, true)
            .unwrap()
            .is_none()
    );

    // Configured path prefix mapping identifies the host as an alternative to ssh detection.
    let mut map = HashMap::new();
    map.insert("devbox-nl".to_string(), vec!["/data".to_string()]);
    cfg.remote.remote_hosts = map;

    let out = dispatch_missing_path_in_context(&m, false, &cfg, None, None, true)
        .unwrap()
        .expect("remote plan from prefix map");
    assert_eq!(out.action, "code");
    assert_eq!(
        out.detail.as_deref(),
        Some("code --remote ssh-remote+devbox-nl -r -g /data/code/lib.rs:42")
    );

    let xlsx = missing("/data/docs/report.xlsx", "/data/docs/report.xlsx");
    let out = dispatch_missing_path_in_context(&xlsx, false, &cfg, None, None, true)
        .unwrap()
        .expect("remote open plan");
    assert_eq!(out.action, "open");

    let md = missing("/data/docs/guide.md", "/data/docs/guide.md");
    let out = dispatch_missing_path_in_context(&md, false, &cfg, None, None, true)
        .unwrap()
        .expect("remote preview plan");
    assert_eq!(out.action, "preview_markdown");

    // Relative paths are not treated as remote.
    let rel = missing("./code/lib.rs", "./code/lib.rs");
    assert!(
        dispatch_missing_path_in_context(&rel, false, &cfg, None, None, true)
            .unwrap()
            .is_none()
    );

    // Disabled remote feature falls back to existing behavior.
    cfg.remote.enabled = false;
    assert!(
        dispatch_missing_path_in_context(&m, false, &cfg, None, None, true)
            .unwrap()
            .is_none()
    );
}

#[test]
fn resolve_input_missing_absolute_remote_path_has_location_suffix() {
    let tmp = TempDir::new().unwrap();
    let ctx = rexkit::opener::ResolveContext::from_cwd(tmp.path().to_path_buf());
    let m = resolve_missing_absolute_input(
        "/data/code/growth-workspace/crates/foo/src/lib.rs:42",
        &ctx,
    )
    .expect("missing absolute path");
    assert_eq!(
        m.candidate_path,
        PathBuf::from("/data/code/growth-workspace/crates/foo/src/lib.rs")
    );
    assert!(resolve_missing_absolute_input("./relative/missing.rs", &ctx).is_none());
    // Ensure config defaults did not accidentally change opener defaults.
    let cfg = OpenerConfig::default();
    assert!(cfg.editor_reuse_window);
    let _ = fs::metadata(tmp.path());
}

#[test]
fn clicked_remote_paths_in_ssh_session_detect_and_plan_actions() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = remote_cfg(&tmp);
    cfg.opener.editor = EditorKind::Cursor;
    let mut map = HashMap::new();
    map.insert("devbox-nl".to_string(), vec!["/data".to_string()]);
    cfg.remote.remote_hosts = map;

    let ctx = rexkit::opener::ResolveContext::from_cwd(tmp.path().to_path_buf());

    let click = |line: &str, needle: &str| -> rexkit::opener::MissingPathTarget {
        let offset = line.find(needle).unwrap();
        // byte offset == utf16 offset for ASCII lines used here
        match rexkit::opener::detect_at_utf16_with_missing(line, offset, None, &ctx, false) {
            Some(rexkit::opener::HitTarget::MissingPath(m)) => m,
            other => panic!("expected remote MissingPath, got {other:?}"),
        }
    };

    let rs_line = "  open /data/code/growth-workspace/crates/foo/src/lib.rs:42:9 now";
    let rs = click(rs_line, "/data/code");
    let out = dispatch_missing_path_in_context(&rs, false, &cfg, None, None, true)
        .unwrap()
        .expect("remote code plan");
    assert_eq!(out.action, "cursor");
    assert_eq!(
        out.detail.as_deref(),
        Some(
            "cursor --remote ssh-remote+devbox-nl -r -g /data/code/growth-workspace/crates/foo/src/lib.rs:42:9"
        )
    );

    let xlsx_line = "  file: /data/docs/report.xlsx end";
    let xlsx = click(xlsx_line, "/data/docs");
    let out = dispatch_missing_path_in_context(&xlsx, false, &cfg, None, None, true)
        .unwrap()
        .expect("remote xlsx plan");
    assert_eq!(out.action, "open");
    assert!(
        out.detail
            .as_deref()
            .unwrap()
            .contains("/data/docs/report.xlsx")
    );

    let md_line = "  preview /data/docs/guide.md here";
    let md = click(md_line, "/data/docs");
    let out = dispatch_missing_path_in_context(&md, false, &cfg, None, None, true)
        .unwrap()
        .expect("remote md plan");
    assert_eq!(out.action, "preview_markdown");

    // No ssh session and no path-prefix mapping -> fallback to existing behavior.
    cfg.remote.remote_hosts.clear();
    assert!(
        dispatch_missing_path_in_context(&rs, false, &cfg, None, None, true)
            .unwrap()
            .is_none()
    );
}
