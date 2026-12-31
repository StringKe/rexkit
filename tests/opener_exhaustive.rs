use std::fs;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use rexkit::config::{Config, DefaultAction, EditorKind, FolderAction, MarkdownAction, PreviewMode};
use rexkit::opener::{
    byte_span_to_utf16_span, byte_to_utf16_offset, classify_path, detect_at_utf16,
    detect_at_utf16_with_missing, dispatch_target, dispatch_target_in_context,
    extract_mermaid_blocks, is_executable_binary, parse_location_suffix, plan_dispatch,
    plan_dispatch_in_context, resolve_input, scan_paths, utf16_len, utf16_to_byte_offset,
    DispatchOutcome, HitTarget, MissingPathTarget, ResolveContext, ResolvedTarget, TargetKind,
};
use rexkit::rex_client::BlockPathContext;
use tempfile::TempDir;

struct Fixture {
    _tmp: TempDir,
    home: PathBuf,
    repo: PathBuf,
    sub_cwd: PathBuf,
    alt_cwd: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new().expect("create tempdir");
        let root = tmp.path().to_path_buf();
        let home = root.join("home");
        let repo = root.join("workspace").join("demo-repo");
        let sub_cwd = repo.join("crates").join("sub");
        let alt_cwd = root.join("alt-dir");

        // Create directory layout
        let dirs = [
            home.join(".config").join("rex"),
            home.join("docs"),
            repo.join(".git"),
            repo.join("src"),
            repo.join("crates").join("foo"),
            repo.join("crates").join("sub"),
            repo.join("docs"),
            repo.join("assets"),
            repo.join("include"),
            repo.join("lib"),
            repo.join("my dir"),
            repo.join("文档"),
            repo.join("a"),
            repo.join("deep").join("nested").join("very_long_directory_name_for_wrap"),
            alt_cwd.clone(),
        ];
        for d in &dirs {
            fs::create_dir_all(d).expect("mkdir");
        }

        // Create real files
        let files: &[(&Path, &str)] = &[
            (&home.join(".config/rex/init.lua"), "-- lua config\n"),
            (&home.join("sss"), "home sss\n"),
            (&home.join("a.md"), "# Home A\n"),
            (&home.join("notes.md"), "# Notes\n"),
            (&repo.join("Cargo.toml"), "[package]\nname = \"demo\"\n"),
            (&repo.join("Makefile"), "all:\n\techo hi\n"),
            (&repo.join(".gitignore"), "/target\n"),
            (&repo.join(".env"), "MODE=test\n"),
            (&repo.join("README.md"), "# 标题\n## 中文标题\n"),
            (&repo.join("a.md"), "# A\n"),
            (&repo.join("b.md"), "# B\n"),
            (&repo.join("sss"), "plain sss\n"),
            (&repo.join("real_dot."), "literal trailing dot file\n"),
            (&repo.join("src/main.rs"), "fn main() {}\n"),
            (&repo.join("src/app.py"), "print('hi')\n"),
            (&repo.join("src/index.ts"), "export const x = 1;\n"),
            (&repo.join("crates/foo/bar.ts"), "export {};\n"),
            (&repo.join("crates/sub/local.rs"), "pub fn local() {}\n"),
            (&repo.join("crates/sub/shared.txt"), "sub version\n"),
            (&repo.join("shared.txt"), "repo version\n"),
            (&repo.join("docs/guide.md"), "# Guide\n"),
            (&repo.join("assets/logo.png"), "PNG"),
            (&repo.join("assets/manual.pdf"), "%PDF-1.7"),
            (&repo.join("assets/raw.bin"), "BIN"),
            (&repo.join("my dir/a b.txt"), "spaced file\n"),
            (&repo.join("文档/设计方案.md"), "# 设计\n"),
            (&repo.join("a/real_in_a.rs"), "pub fn a() {}\n"),
            (
                &repo.join("deep/nested/very_long_directory_name_for_wrap/target_module.rs"),
                "pub fn wrapped() {}\n",
            ),
            (&alt_cwd.join("only_in_alt.rs"), "pub fn alt() {}\n"),
        ];
        for (p, content) in files {
            fs::write(p, content).expect("write fixture file");
        }

        #[cfg(unix)]
        {
            symlink(repo.join("src/main.rs"), repo.join("link_main.rs")).expect("file symlink");
            symlink(repo.join("docs"), repo.join("link_docs")).expect("dir symlink");
        }

        Self {
            _tmp: tmp,
            home,
            repo,
            sub_cwd,
            alt_cwd,
        }
    }

    fn repo_ctx(&self) -> ResolveContext {
        ResolveContext::from_cwd(self.repo.clone()).with_home(self.home.clone())
    }

    fn sub_ctx(&self) -> ResolveContext {
        ResolveContext::from_cwd(self.sub_cwd.clone())
            .with_home(self.home.clone())
            .with_candidate_cwd(self.alt_cwd.clone())
    }
}

fn utf16_offset_of(haystack: &str, needle: &str) -> usize {
    let byte_idx = haystack
        .find(needle)
        .unwrap_or_else(|| panic!("needle {:?} not found in {:?}", needle, haystack));
    byte_to_utf16_offset(haystack, byte_idx)
}

fn slice_by_utf16_span(text: &str, span: (usize, usize)) -> &str {
    let start = utf16_to_byte_offset(text, span.0);
    let end = utf16_to_byte_offset(text, span.0 + span.1);
    &text[start..end]
}

fn expect_path(hit: Option<HitTarget>) -> ResolvedTarget {
    match hit {
        Some(HitTarget::Path(t)) => t,
        other => panic!("expected HitTarget::Path, got {:?}", other),
    }
}

// =============================================================================
// 1. UTF-16 <-> UTF-8 Conversion Tests
// =============================================================================

#[test]
fn utf16_ascii_roundtrip() {
    let s = "hello/world.rs:42";
    assert_eq!(utf16_len(s), s.len());
    for i in 0..=s.len() {
        assert_eq!(utf16_to_byte_offset(s, i), i);
        assert_eq!(byte_to_utf16_offset(s, i), i);
    }
}

#[test]
fn utf16_cjk_conversion() {
    let s = "看下./src/main.rs";
    // '看' (3 bytes, 1 u16), '下' (3 bytes, 1 u16), '.' starts at byte 6 / u16 2
    assert_eq!(utf16_to_byte_offset(s, 0), 0);
    assert_eq!(utf16_to_byte_offset(s, 1), 3);
    assert_eq!(utf16_to_byte_offset(s, 2), 6);
    assert_eq!(byte_to_utf16_offset(s, 6), 2);
    // Mid-byte of '看' floors to 0; mid-byte of '下' floors to 1
    assert_eq!(byte_to_utf16_offset(s, 1), 0);
    assert_eq!(byte_to_utf16_offset(s, 4), 1);
}

#[test]
fn utf16_emoji_surrogate_pairs_and_clamping() {
    let s = "a🚀中😀b";
    // 'a': 0..1 (u16 0..1)
    // '🚀': 1..5 (u16 1..3)
    // '中': 5..8 (u16 3..4)
    // '😀': 8..12 (u16 4..6)
    // 'b': 12..13 (u16 6..7)
    assert_eq!(utf16_len(s), 7);
    assert_eq!(utf16_to_byte_offset(s, 1), 1);
    // Trailing surrogate of '🚀' clamps to start of '🚀' (valid UTF-8 boundary)
    assert_eq!(utf16_to_byte_offset(s, 2), 1);
    assert_eq!(utf16_to_byte_offset(s, 3), 5);
    assert_eq!(utf16_to_byte_offset(s, 4), 8);
    assert_eq!(utf16_to_byte_offset(s, 5), 8);
    assert_eq!(utf16_to_byte_offset(s, 6), 12);
    assert_eq!(utf16_to_byte_offset(s, 7), 13);
    assert_eq!(utf16_to_byte_offset(s, 999), 13);

    assert_eq!(byte_to_utf16_offset(s, 1), 1);
    assert_eq!(byte_to_utf16_offset(s, 3), 1); // mid emoji
    assert_eq!(byte_to_utf16_offset(s, 5), 3);
    assert_eq!(byte_to_utf16_offset(s, 12), 6);
    assert_eq!(byte_to_utf16_offset(s, 999), 7);
}

#[test]
fn utf16_empty_and_span_helper() {
    assert_eq!(utf16_len(""), 0);
    assert_eq!(utf16_to_byte_offset("", 5), 0);
    assert_eq!(byte_to_utf16_offset("", 5), 0);

    let line = "🚀 打开 ./src/main.rs 看看";
    let start = line.find("./src/main.rs").unwrap();
    let end = start + "./src/main.rs".len();
    let span = byte_span_to_utf16_span(line, start, end);
    assert_eq!(slice_by_utf16_span(line, span), "./src/main.rs");
}

// =============================================================================
// 2. Basic & Extended Path Format Tests
// =============================================================================

#[test]
fn resolve_absolute_file_and_directory() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let abs_file = fx.repo.join("src/main.rs");
    let t = expect_path(resolve_input(&abs_file.display().to_string(), &ctx));
    assert_eq!(t.path, abs_file);
    assert_eq!(t.kind, TargetKind::Code);

    let abs_dir = fx.repo.join("src");
    let d = expect_path(resolve_input(&abs_dir.display().to_string(), &ctx));
    assert_eq!(d.path, abs_dir);
    assert_eq!(d.kind, TargetKind::Directory);
}

#[test]
fn resolve_tilde_home_alone() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let t = expect_path(resolve_input("~", &ctx));
    assert_eq!(t.path, fx.home);
    assert_eq!(t.kind, TargetKind::Directory);
    assert_eq!(t.display, "~");

    let text = "cd ~ && ls";
    let off = utf16_offset_of(text, "~");
    let t2 = expect_path(detect_at_utf16(text, off, None, &ctx, false));
    assert_eq!(t2.path, fx.home);
}

#[test]
fn resolve_tilde_paths_and_hidden_config() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let t1 = expect_path(resolve_input("~/sss", &ctx));
    assert_eq!(t1.path, fx.home.join("sss"));
    assert_eq!(t1.display, "~/sss");

    let t2 = expect_path(resolve_input("~/.config/rex/init.lua", &ctx));
    assert_eq!(t2.path, fx.home.join(".config/rex/init.lua"));
    assert_eq!(t2.kind, TargetKind::Code);
    assert_eq!(t2.display, "~/.config/rex/init.lua");
}

#[test]
fn resolve_dot_relative_and_trailing_period_peeling() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let t1 = expect_path(resolve_input("./sss", &ctx));
    assert_eq!(t1.path, fx.repo.join("sss"));

    // `./sss.` does NOT exist -> peel `.` -> resolves `./sss`
    let line = "请看下 ./sss. 谢谢";
    let off = utf16_offset_of(line, "./sss");
    let t2 = expect_path(detect_at_utf16(line, off, None, &ctx, false));
    assert_eq!(t2.path, fx.repo.join("sss"));
    assert_eq!(slice_by_utf16_span(line, t2.span_utf16.unwrap()), "./sss");
}

#[test]
fn resolve_literal_trailing_period_file_wins_first() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    // `./real_dot.` literally exists on disk -> MUST NOT peel trailing `.`
    let line = "check ./real_dot. here";
    let off = utf16_offset_of(line, "./real_dot.");
    let t = expect_path(detect_at_utf16(line, off, None, &ctx, false));
    assert_eq!(t.path, fx.repo.join("real_dot."));
    assert_eq!(
        slice_by_utf16_span(line, t.span_utf16.unwrap()),
        "./real_dot."
    );
}

#[test]
fn resolve_parent_relative_single_and_multi_level() {
    let fx = Fixture::new();
    let ctx = fx.sub_ctx();

    let t1 = expect_path(resolve_input("../foo/bar.ts", &ctx));
    assert_eq!(t1.path, fx.repo.join("crates/foo/bar.ts"));
    assert_eq!(t1.kind, TargetKind::Code);

    let t2 = expect_path(resolve_input("../../src/main.rs", &ctx));
    assert_eq!(t2.path, fx.repo.join("src/main.rs"));

    let t3 = expect_path(resolve_input("../../docs", &ctx));
    assert_eq!(t3.path, fx.repo.join("docs"));
    assert_eq!(t3.kind, TargetKind::Directory);
}

#[test]
fn resolve_bare_relative_paths() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let t1 = expect_path(resolve_input("src/main.rs", &ctx));
    assert_eq!(t1.path, fx.repo.join("src/main.rs"));

    let t2 = expect_path(resolve_input("crates/foo/bar.ts", &ctx));
    assert_eq!(t2.path, fx.repo.join("crates/foo/bar.ts"));

    let t3 = expect_path(resolve_input("Cargo.toml", &ctx));
    assert_eq!(t3.path, fx.repo.join("Cargo.toml"));
    assert_eq!(t3.kind, TargetKind::Code);

    let t4 = expect_path(resolve_input("Makefile", &ctx));
    assert_eq!(t4.path, fx.repo.join("Makefile"));
    assert_eq!(t4.kind, TargetKind::Code);

    let t5 = expect_path(resolve_input(".env", &ctx));
    assert_eq!(t5.path, fx.repo.join(".env"));
}

#[test]
fn resolve_hidden_dotfile_relative() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let t = expect_path(resolve_input("./.gitignore", &ctx));
    assert_eq!(t.path, fx.repo.join(".gitignore"));
    assert_eq!(t.kind, TargetKind::Code);
}

#[cfg(unix)]
#[test]
fn resolve_symlinks_file_and_dir() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let tf = expect_path(resolve_input("./link_main.rs", &ctx));
    assert_eq!(tf.path, fx.repo.join("link_main.rs"));
    assert_eq!(tf.kind, TargetKind::Code);

    let td = expect_path(resolve_input("./link_docs", &ctx));
    assert_eq!(td.path, fx.repo.join("link_docs"));
    assert_eq!(td.kind, TargetKind::Directory);

    let inside = expect_path(resolve_input("./link_docs/guide.md", &ctx));
    assert_eq!(inside.path, fx.repo.join("link_docs/guide.md"));
    assert_eq!(inside.kind, TargetKind::Markdown);
}

#[test]
fn resolve_file_url_plain_and_percent_encoded() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let spaced = fx.repo.join("my dir/a b.txt");
    let encoded = spaced
        .to_string_lossy()
        .replace(' ', "%20");
    let url = format!("file://{encoded}");

    let t = expect_path(resolve_input(&url, &ctx));
    assert_eq!(t.path, spaced);
    assert_eq!(t.kind, TargetKind::Code);

    let line = format!("open {url}, ok");
    let off = utf16_offset_of(&line, "file://");
    let t2 = expect_path(detect_at_utf16(&line, off + 10, None, &ctx, false));
    assert_eq!(t2.path, spaced);
    assert_eq!(slice_by_utf16_span(&line, t2.span_utf16.unwrap()), url);
}

#[test]
fn resolve_file_url_with_line_range_and_anchor() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let main_rs = fx.repo.join("src/main.rs");
    let u1 = format!("file://{}#L10-L20", main_rs.display());
    let t1 = expect_path(resolve_input(&u1, &ctx));
    assert_eq!(t1.path, main_rs);
    assert_eq!(t1.line, Some(10));
    assert_eq!(t1.column, None);
    assert_eq!(t1.anchor, None);

    let u2 = format!("file://{}#L10C5", main_rs.display());
    let t2 = expect_path(resolve_input(&u2, &ctx));
    assert_eq!(t2.line, Some(10));
    assert_eq!(t2.column, Some(5));

    let readme = fx.repo.join("README.md");
    let u3 = format!("file://{}#中文标题", readme.display());
    let t3 = expect_path(resolve_input(&u3, &ctx));
    assert_eq!(t3.path, readme);
    assert_eq!(t3.anchor.as_deref(), Some("中文标题"));

    let u4 = format!("file://{}:42:10", main_rs.display());
    let t4 = expect_path(resolve_input(&u4, &ctx));
    assert_eq!(t4.path, main_rs);
    assert_eq!(t4.line, Some(42));
    assert_eq!(t4.column, Some(10));
}

#[test]
fn resolve_git_diff_a_and_b_prefixes() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let line = "--- a/src/main.rs\n+++ b/crates/foo/bar.ts";
    let off_a = utf16_offset_of(line, "a/src/main.rs");
    let ta = expect_path(detect_at_utf16(line, off_a + 3, None, &ctx, false));
    assert_eq!(ta.path, fx.repo.join("src/main.rs"));

    let off_b = utf16_offset_of(line, "b/crates/foo/bar.ts");
    let tb = expect_path(detect_at_utf16(line, off_b + 4, None, &ctx, false));
    assert_eq!(tb.path, fx.repo.join("crates/foo/bar.ts"));
}

#[test]
fn resolve_real_a_dir_wins_over_git_diff_strip() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    // `a/real_in_a.rs` literally exists under `repo/a/real_in_a.rs`
    let t = expect_path(resolve_input("a/real_in_a.rs", &ctx));
    assert_eq!(t.path, fx.repo.join("a/real_in_a.rs"));
}

// =============================================================================
// 3. Location Suffixes & Diagnostics Tests
// =============================================================================

#[test]
fn resolve_colon_line_and_column_variants() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let t1 = expect_path(resolve_input("src/main.rs:42", &ctx));
    assert_eq!(t1.line, Some(42));
    assert_eq!(t1.column, None);

    let t2 = expect_path(resolve_input("src/main.rs:42:10", &ctx));
    assert_eq!(t2.line, Some(42));
    assert_eq!(t2.column, Some(10));

    let t3 = expect_path(resolve_input("src/main.rs:42:10:", &ctx));
    assert_eq!(t3.line, Some(42));
    assert_eq!(t3.column, Some(10));

    let t4 = expect_path(resolve_input("src/main.rs:42:", &ctx));
    assert_eq!(t4.line, Some(42));
    assert_eq!(t4.column, None);

    let t5 = expect_path(resolve_input("src/main.rs:10-20", &ctx));
    assert_eq!(t5.line, Some(10));
}

#[test]
fn resolve_paren_line_and_column_variants() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let line1 = "error TS2322: src/index.ts(42,10): type mismatch";
    let off1 = utf16_offset_of(line1, "src/index.ts");
    let t1 = expect_path(detect_at_utf16(line1, off1 + 2, None, &ctx, false));
    assert_eq!(t1.path, fx.repo.join("src/index.ts"));
    assert_eq!(t1.line, Some(42));
    assert_eq!(t1.column, Some(10));

    let t2 = expect_path(resolve_input("src/index.ts(42)", &ctx));
    assert_eq!(t2.path, fx.repo.join("src/index.ts"));
    assert_eq!(t2.line, Some(42));
    assert_eq!(t2.column, None);

    let t3 = expect_path(resolve_input("src/index.ts(42, 10)", &ctx));
    assert_eq!(t3.line, Some(42));
    assert_eq!(t3.column, Some(10));
}

#[test]
fn resolve_hash_line_and_heading_anchors() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let t1 = expect_path(resolve_input("src/main.rs#L42", &ctx));
    assert_eq!(t1.line, Some(42));
    assert_eq!(t1.column, None);
    assert_eq!(t1.anchor, None);

    let t2 = expect_path(resolve_input("src/main.rs#L10-L20", &ctx));
    assert_eq!(t2.line, Some(10));
    assert_eq!(t2.column, None);

    let t3 = expect_path(resolve_input("src/main.rs#L10C5", &ctx));
    assert_eq!(t3.line, Some(10));
    assert_eq!(t3.column, Some(5));

    let t4 = expect_path(resolve_input("README.md#heading", &ctx));
    assert_eq!(t4.path, fx.repo.join("README.md"));
    assert_eq!(t4.anchor.as_deref(), Some("heading"));
    assert_eq!(t4.line, None);

    let line = "请查看 ./README.md#中文标题，里面有详细说明。";
    let off = utf16_offset_of(line, "./README.md");
    let t5 = expect_path(detect_at_utf16(line, off + 3, None, &ctx, false));
    assert_eq!(t5.path, fx.repo.join("README.md"));
    assert_eq!(t5.anchor.as_deref(), Some("中文标题"));
    assert_eq!(
        slice_by_utf16_span(line, t5.span_utf16.unwrap()),
        "./README.md#中文标题"
    );
}

#[test]
fn resolve_python_traceback_format() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let app_py = fx.repo.join("src/app.py");
    let line = format!(r#"  File "{}", line 42, in run"#, app_py.display());
    let off = utf16_offset_of(&line, "app.py");
    let t = expect_path(detect_at_utf16(&line, off, None, &ctx, false));
    assert_eq!(t.path, app_py);
    assert_eq!(t.line, Some(42));
    assert_eq!(t.kind, TargetKind::Code);

    let t_input = expect_path(resolve_input(&line, &ctx));
    assert_eq!(t_input.path, app_py);
    assert_eq!(t_input.line, Some(42));
}

#[test]
fn resolve_rust_diagnostic_arrow_format() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let line = "  --> src/main.rs:42:13";
    let off = utf16_offset_of(line, "src/main.rs");
    let t = expect_path(detect_at_utf16(line, off + 4, None, &ctx, false));
    assert_eq!(t.path, fx.repo.join("src/main.rs"));
    assert_eq!(t.line, Some(42));
    assert_eq!(t.column, Some(13));
    assert_eq!(
        slice_by_utf16_span(line, t.span_utf16.unwrap()),
        "src/main.rs:42:13"
    );

    let t2 = expect_path(resolve_input(line, &ctx));
    assert_eq!(t2.path, fx.repo.join("src/main.rs"));
    assert_eq!(t2.line, Some(42));
    assert_eq!(t2.column, Some(13));
}

#[test]
fn parse_location_suffix_unit_cases() {
    let (base, loc) = parse_location_suffix("src/a.rs:12:34:");
    assert_eq!(base, "src/a.rs");
    assert_eq!(loc.line, Some(12));
    assert_eq!(loc.column, Some(34));

    let (base2, loc2) = parse_location_suffix("doc.md#L5C9-L10C2");
    assert_eq!(base2, "doc.md");
    assert_eq!(loc2.line, Some(5));
    assert_eq!(loc2.column, Some(9));
}

// =============================================================================
// 4. Quoting, Escaping, Brackets, Punctuation, Markdown Links & CLI Flags
// =============================================================================

#[test]
fn resolve_quoted_paths_with_spaces() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let line1 = r#"cat "./my dir/a b.txt" done"#;
    let off1 = utf16_offset_of(line1, "a b.txt");
    let t1 = expect_path(detect_at_utf16(line1, off1, None, &ctx, false));
    assert_eq!(t1.path, fx.repo.join("my dir/a b.txt"));

    let line2 = "cat './my dir/a b.txt' done";
    let off2 = utf16_offset_of(line2, "my dir");
    let t2 = expect_path(detect_at_utf16(line2, off2, None, &ctx, false));
    assert_eq!(t2.path, fx.repo.join("my dir/a b.txt"));

    let line3 = "see `./my dir/a b.txt` please";
    let off3 = utf16_offset_of(line3, "my dir");
    let t3 = expect_path(detect_at_utf16(line3, off3, None, &ctx, false));
    assert_eq!(t3.path, fx.repo.join("my dir/a b.txt"));
}

#[test]
fn resolve_quoted_path_with_trailing_line_col() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let line = r#"error in "./my dir/a b.txt":12:4 here"#;
    let off = utf16_offset_of(line, "my dir");
    let t = expect_path(detect_at_utf16(line, off, None, &ctx, false));
    assert_eq!(t.path, fx.repo.join("my dir/a b.txt"));
    assert_eq!(t.line, Some(12));
    assert_eq!(t.column, Some(4));
}

#[test]
fn resolve_escaped_spaces_path() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let line = r#"open ./my\ dir/a\ b.txt now"#;
    let off = utf16_offset_of(line, "dir");
    let t = expect_path(detect_at_utf16(line, off, None, &ctx, false));
    assert_eq!(t.path, fx.repo.join("my dir/a b.txt"));
    assert_eq!(
        slice_by_utf16_span(line, t.span_utf16.unwrap()),
        r#"./my\ dir/a\ b.txt"#
    );

    let t2 = expect_path(resolve_input(r#"./my\ dir/a\ b.txt:9"#, &ctx));
    assert_eq!(t2.path, fx.repo.join("my dir/a b.txt"));
    assert_eq!(t2.line, Some(9));
}

#[test]
fn resolve_english_and_cjk_brackets_and_separators() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let l1 = "see (./src/main.rs) and [./Cargo.toml]";
    let t1 = expect_path(detect_at_utf16(
        l1,
        utf16_offset_of(l1, "./src/main.rs"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(t1.path, fx.repo.join("src/main.rs"));
    assert_eq!(slice_by_utf16_span(l1, t1.span_utf16.unwrap()), "./src/main.rs");

    let l2 = "修改了「~/a.md」和【./README.md】";
    let t2a = expect_path(detect_at_utf16(
        l2,
        utf16_offset_of(l2, "~/a.md"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(t2a.path, fx.home.join("a.md"));
    assert_eq!(slice_by_utf16_span(l2, t2a.span_utf16.unwrap()), "~/a.md");

    let t2b = expect_path(detect_at_utf16(
        l2,
        utf16_offset_of(l2, "./README.md"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(t2b.path, fx.repo.join("README.md"));

    // Chinese enumeration comma `、`
    let l3 = "对比 ./a.md、./b.md 两个文件";
    let ta = expect_path(detect_at_utf16(
        l3,
        utf16_offset_of(l3, "./a.md"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(ta.path, fx.repo.join("a.md"));
    let tb = expect_path(detect_at_utf16(
        l3,
        utf16_offset_of(l3, "./b.md"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(tb.path, fx.repo.join("b.md"));
}

#[test]
fn resolve_cjk_glued_prose_and_cjk_filename() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    // CJK prose directly adjacent without spaces
    let l1 = "打开./src/main.rs:5看看";
    let t1 = expect_path(detect_at_utf16(
        l1,
        utf16_offset_of(l1, "./src/main.rs"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(t1.path, fx.repo.join("src/main.rs"));
    assert_eq!(t1.line, Some(5));

    // Actual CJK filename on disk
    let l2 = "请审阅 ./文档/设计方案.md。";
    let t2 = expect_path(detect_at_utf16(
        l2,
        utf16_offset_of(l2, "设计方案"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(t2.path, fx.repo.join("文档/设计方案.md"));
    assert_eq!(t2.kind, TargetKind::Markdown);
    assert_eq!(
        slice_by_utf16_span(l2, t2.span_utf16.unwrap()),
        "./文档/设计方案.md"
    );
}

#[test]
fn resolve_markdown_links_and_images() {
    let fx = Fixture::new();
    let ctx = fx.sub_ctx();

    let l1 = "See [Guide](../../docs/guide.md#intro) for details.";
    // Cursor on target inside parens
    let t1 = expect_path(detect_at_utf16(
        l1,
        utf16_offset_of(l1, "guide.md"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(t1.path, fx.repo.join("docs/guide.md"));
    assert_eq!(t1.anchor.as_deref(), Some("intro"));

    // Cursor on link label `[Guide]`
    let t1_label = expect_path(detect_at_utf16(
        l1,
        utf16_offset_of(l1, "Guide"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(t1_label.path, fx.repo.join("docs/guide.md"));

    // Markdown image
    let l2 = "Logo: ![logo](../../assets/logo.png)";
    let t2 = expect_path(detect_at_utf16(
        l2,
        utf16_offset_of(l2, "logo.png"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(t2.path, fx.repo.join("assets/logo.png"));
    assert_eq!(t2.kind, TargetKind::Image);

    // Markdown link with angle-bracket spaces and title
    let repo_ctx = fx.repo_ctx();
    let l3 = r#"[doc](<./my dir/a b.txt> "Title")"#;
    let t3 = expect_path(resolve_input(l3, &repo_ctx));
    assert_eq!(t3.path, fx.repo.join("my dir/a b.txt"));

    // Markdown link pointing to https:// must passthrough
    let l4 = "[site](https://example.com/docs)";
    let hit4 = detect_at_utf16(l4, utf16_offset_of(l4, "example.com"), None, &ctx, false);
    assert_eq!(
        hit4,
        Some(HitTarget::PassthroughUrl(
            "https://example.com/docs".to_string()
        ))
    );
}

#[test]
fn resolve_cli_flags_glued_to_paths() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let l1 = "rex --config=~/.config/rex/init.lua --verbose";
    let t1 = expect_path(detect_at_utf16(
        l1,
        utf16_offset_of(l1, "~/.config"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(t1.path, fx.home.join(".config/rex/init.lua"));
    assert_eq!(
        slice_by_utf16_span(l1, t1.span_utf16.unwrap()),
        "~/.config/rex/init.lua"
    );

    let sub_ctx = fx.sub_ctx();
    let l2 = "cc -I../../include -L../../lib main.c";
    let t2 = expect_path(detect_at_utf16(
        l2,
        utf16_offset_of(l2, "../../include"),
        None,
        &sub_ctx,
        false,
    ));
    assert_eq!(t2.path, fx.repo.join("include"));
    assert_eq!(t2.kind, TargetKind::Directory);

    let t2b = expect_path(detect_at_utf16(
        l2,
        utf16_offset_of(l2, "../../lib"),
        None,
        &sub_ctx,
        false,
    ));
    assert_eq!(t2b.path, fx.repo.join("lib"));

    let l3 = "file=./a.md";
    let t3 = expect_path(detect_at_utf16(
        l3,
        utf16_offset_of(l3, "./a.md"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(t3.path, fx.repo.join("a.md"));
}

// =============================================================================
// 5. Multi-Level Base Directory Resolution Order Tests
// =============================================================================

#[test]
fn multi_level_resolution_priority_primary_then_candidates_then_git_root() {
    let fx = Fixture::new();
    let ctx = fx.sub_ctx();

    // 1. Exists in BOTH sub_cwd and repo (git_root): primary_cwd wins!
    let t_primary = expect_path(resolve_input("shared.txt", &ctx));
    assert_eq!(t_primary.path, fx.sub_cwd.join("shared.txt"));

    // 2. Exists only in candidate_cwds (`alt_cwd`): candidate wins!
    let t_alt = expect_path(resolve_input("only_in_alt.rs", &ctx));
    assert_eq!(t_alt.path, fx.alt_cwd.join("only_in_alt.rs"));

    // 3. Exists only in git_root (`repo`): git_root fallback wins!
    let t_git = expect_path(resolve_input("src/main.rs", &ctx));
    assert_eq!(t_git.path, fx.repo.join("src/main.rs"));

    // 4. Git diff prefix resolved against git_root from nested subdir
    let t_git_diff = expect_path(resolve_input("b/src/main.rs", &ctx));
    assert_eq!(t_git_diff.path, fx.repo.join("src/main.rs"));
}

#[test]
fn resolve_context_from_block_path_context() {
    let fx = Fixture::new();
    let bpc = BlockPathContext {
        session_id: "sess-1".to_string(),
        block_id: "blk-1".to_string(),
        primary_cwd: Some(fx.sub_cwd.clone()),
        candidate_cwds: vec![fx.sub_cwd.clone(), fx.alt_cwd.clone()],
        git_root: Some(fx.repo.clone()),
        home: Some(fx.home.clone()),
    };
    let ctx = ResolveContext::from(bpc);
    assert_eq!(ctx.session_id.as_deref(), Some("sess-1"));
    assert_eq!(ctx.block_id.as_deref(), Some("blk-1"));
    let t = expect_path(resolve_input("only_in_alt.rs", &ctx));
    assert_eq!(t.path, fx.alt_cwd.join("only_in_alt.rs"));
}

// =============================================================================
// 6. Terminal Soft-Wrap Rejoining Tests
// =============================================================================

#[test]
fn soft_wrap_two_lines_with_exact_columns() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let full_rel = "./deep/nested/very_long_directory_name_for_wrap/target_module.rs:18:4";
    // Build a 40-column soft-wrapped terminal snippet:
    // Line 0 (len 40): "open ./deep/nested/very_long_directory_n"
    // Line 1:          "ame_for_wrap/target_module.rs:18:4 done"
    let combined = format!("open {full_rel} done");
    let (l0, l1) = combined.split_at(40);
    let wrapped = format!("{l0}\n{l1}");

    // Cursor on line 0 part of path
    let off0 = utf16_offset_of(&wrapped, "very_long");
    let t0 = expect_path(detect_at_utf16(&wrapped, off0, Some(40), &ctx, false));
    assert_eq!(
        t0.path,
        fx.repo
            .join("deep/nested/very_long_directory_name_for_wrap/target_module.rs")
    );
    assert_eq!(t0.line, Some(18));
    assert_eq!(t0.column, Some(4));
    let spanned = slice_by_utf16_span(&wrapped, t0.span_utf16.unwrap());
    assert!(spanned.contains('\n'));
    assert_eq!(spanned.replace('\n', ""), full_rel);

    // Cursor on line 1 continuation part of path
    let off1 = utf16_offset_of(&wrapped, "target_module.rs");
    let t1 = expect_path(detect_at_utf16(&wrapped, off1, Some(40), &ctx, false));
    assert_eq!(t1.path, t0.path);
    assert_eq!(t1.line, Some(18));
    assert_eq!(t1.column, Some(4));
}

#[test]
fn soft_wrap_three_lines_with_exact_columns() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let full_rel = "./deep/nested/very_long_directory_name_for_wrap/target_module.rs:99:7";
    let combined = format!("err: {full_rel} end");
    let l0 = &combined[0..25];
    let l1 = &combined[25..50];
    let l2 = &combined[50..];
    let wrapped = format!("{l0}\n{l1}\n{l2}");

    // Cursor on middle line (line 1)
    let off_mid = utf16_offset_of(&wrapped, "directory");
    let t = expect_path(detect_at_utf16(&wrapped, off_mid, Some(25), &ctx, false));
    assert_eq!(
        t.path,
        fx.repo
            .join("deep/nested/very_long_directory_name_for_wrap/target_module.rs")
    );
    assert_eq!(t.line, Some(99));
    assert_eq!(t.column, Some(7));

    // Cursor on third line (line 2)
    let off_end = utf16_offset_of(&wrapped, "module.rs");
    let t2 = expect_path(detect_at_utf16(&wrapped, off_end, Some(25), &ctx, false));
    assert_eq!(t2.path, t.path);
    assert_eq!(t2.line, Some(99));
}

#[test]
fn soft_wrap_heuristic_without_columns() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let wrapped = "check ./deep/nested/very_long_directory_\nname_for_wrap/target_module.rs:7 ok";
    let off0 = utf16_offset_of(wrapped, "nested");
    let t0 = expect_path(detect_at_utf16(wrapped, off0, None, &ctx, false));
    assert_eq!(
        t0.path,
        fx.repo
            .join("deep/nested/very_long_directory_name_for_wrap/target_module.rs")
    );
    assert_eq!(t0.line, Some(7));

    let off1 = utf16_offset_of(wrapped, "target_module.rs");
    let t1 = expect_path(detect_at_utf16(wrapped, off1, None, &ctx, false));
    assert_eq!(t1.path, t0.path);
    assert_eq!(t1.line, Some(7));
}

#[test]
fn soft_wrap_with_cjk_wide_chars_and_emoji_utf16_offset() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    // Each CJK char and Emoji is display width 2; Emoji is 2 UTF-16 code units.
    // "🚀 查看 ./src/main.rs:12:3 完成"
    let line = "🚀 查看 ./src/main.rs:12:3 完成";
    let off = utf16_offset_of(line, "./src/main.rs");
    // '🚀' (2) + ' ' (1) + '查' (1) + '看' (1) + ' ' (1) = 6
    assert_eq!(off, 6);
    let t = expect_path(detect_at_utf16(line, off + 3, None, &ctx, false));
    assert_eq!(t.path, fx.repo.join("src/main.rs"));
    assert_eq!(t.line, Some(12));
    assert_eq!(t.column, Some(3));
    assert_eq!(
        slice_by_utf16_span(line, t.span_utf16.unwrap()),
        "./src/main.rs:12:3"
    );
}

// =============================================================================
// 7. Mermaid Fenced Code Block Tests
// =============================================================================

#[test]
fn mermaid_detect_at_utf16_enabled_vs_disabled() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let text = "Architecture:\n```mermaid\nflowchart TD\n  A[Client] --> B[Server]\n```\nDone.";
    let off = utf16_offset_of(text, "A[Client]");

    // Enabled -> HitTarget::Mermaid
    match detect_at_utf16(text, off, None, &ctx, true) {
        Some(HitTarget::Mermaid {
            code,
            title,
            span_utf16,
        }) => {
            assert_eq!(code, "flowchart TD\n  A[Client] --> B[Server]");
            assert_eq!(title, None);
            let spanned = slice_by_utf16_span(text, span_utf16);
            assert!(spanned.starts_with("```mermaid"));
            assert!(spanned.ends_with("```"));
        }
        other => panic!("expected Mermaid hit, got {:?}", other),
    }

    // Disabled -> None
    assert_eq!(detect_at_utf16(text, off, None, &ctx, false), None);
}

#[test]
fn mermaid_extract_indented_list_and_blockquote() {
    let text = r#"
Here are two diagrams:

- ```mermaid title="Flow A"
  graph LR
    A --> B
    B --> C
  ```

> ```mermaid
> ---
> title: Sequence B
> ---
> sequenceDiagram
>   Alice->>Bob: Hello
> ```

~~~mermaid
stateDiagram-v2
  [*] --> Ready
~~~
"#;
    let blocks = extract_mermaid_blocks(text);
    assert_eq!(blocks.len(), 3);
    assert_eq!(blocks[0], "graph LR\n  A --> B\n  B --> C");
    assert!(blocks[1].contains("sequenceDiagram"));
    assert!(blocks[1].contains("Alice->>Bob: Hello"));
    assert!(!blocks[1].lines().any(|l| l.trim_start().starts_with('>')));
    assert_eq!(blocks[2], "stateDiagram-v2\n  [*] --> Ready");

    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let off0 = utf16_offset_of(text, "A --> B");
    match detect_at_utf16(text, off0, None, &ctx, true) {
        Some(HitTarget::Mermaid { title, .. }) => assert_eq!(title.as_deref(), Some("Flow A")),
        other => panic!("expected Mermaid Flow A, got {:?}", other),
    }

    let off1 = utf16_offset_of(text, "Alice->>Bob");
    match detect_at_utf16(text, off1, None, &ctx, true) {
        Some(HitTarget::Mermaid { title, .. }) => assert_eq!(title.as_deref(), Some("Sequence B")),
        other => panic!("expected Mermaid Sequence B, got {:?}", other),
    }
}

#[test]
fn mermaid_unclosed_fence_not_extracted() {
    let text = "```mermaid\ngraph TD\n  A --> B\n(not closed)";
    assert!(extract_mermaid_blocks(text).is_empty());
}

// =============================================================================
// 8. Full-Screen Scanner (`scan_paths`) Tests
// =============================================================================

#[test]
fn scan_paths_mixed_terminal_output_dedup_and_order() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let app_py = fx.repo.join("src/app.py");
    let screen = format!(
        r#"
error: failed at src/main.rs:10:2
  --> src/main.rs:10:2
  --> src/main.rs:25:1
  File "{}", line 42, in main
See https://example.com/src/main.rs and non/existent/file.rs
Also check [Guide](./docs/guide.md#intro) and `./my dir/a b.txt`
diff --git a/Cargo.toml b/Cargo.toml
看下 ./sss. 以及 ./a.md、./b.md，还有 ~/.config/rex/init.lua
ignore v1.2.3, read/write, 1/2, /
"#,
        app_py.display()
    );

    let hits = scan_paths(&screen, &ctx);
    let paths: Vec<(PathBuf, Option<u32>, Option<String>)> = hits
        .iter()
        .map(|h| (h.path.clone(), h.line, h.anchor.clone()))
        .collect();

    // `src/main.rs:10:2` appeared twice -> deduplicated; `src/main.rs:25:1` kept separately
    assert_eq!(
        paths
            .iter()
            .filter(|(p, l, _)| *p == fx.repo.join("src/main.rs") && *l == Some(10))
            .count(),
        1
    );
    assert!(paths.contains(&(fx.repo.join("src/main.rs"), Some(25), None)));
    assert!(paths.contains(&(app_py, Some(42), None)));
    assert!(paths.contains(&(fx.repo.join("docs/guide.md"), None, Some("intro".to_string()))));
    assert!(paths.contains(&(fx.repo.join("my dir/a b.txt"), None, None)));
    assert!(paths.contains(&(fx.repo.join("Cargo.toml"), None, None)));
    assert!(paths.contains(&(fx.repo.join("sss"), None, None)));
    assert!(paths.contains(&(fx.repo.join("a.md"), None, None)));
    assert!(paths.contains(&(fx.repo.join("b.md"), None, None)));
    assert!(paths.contains(&(fx.home.join(".config/rex/init.lua"), None, None)));

    // Every scanned target has a valid span_utf16
    for h in &hits {
        let span = h.span_utf16.expect("span_utf16 set");
        assert!(span.1 > 0);
    }
}

// =============================================================================
// 9. Negative Cases & Passthrough URLs (Anti-False-Positive Suite)
// =============================================================================

#[test]
fn passthrough_http_https_mailto_ssh_urls() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let urls = [
        "https://example.com/src/main.rs",
        "http://localhost:8080/api/v1",
        "mailto:dev@example.com",
        "ssh://git@example.com/org/repo.git",
    ];
    for u in urls {
        assert_eq!(
            resolve_input(u, &ctx),
            Some(HitTarget::PassthroughUrl(u.to_string()))
        );
        let line = format!("visit ({u}).");
        let off = utf16_offset_of(&line, u);
        assert_eq!(
            detect_at_utf16(&line, off + 3, None, &ctx, false),
            Some(HitTarget::PassthroughUrl(u.to_string()))
        );
    }
}

#[test]
fn passthrough_url_with_balanced_parens() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let line = "see (https://en.wikipedia.org/wiki/Rust_(programming_language)).";
    let off = utf16_offset_of(line, "wikipedia");
    assert_eq!(
        detect_at_utf16(line, off, None, &ctx, false),
        Some(HitTarget::PassthroughUrl(
            "https://en.wikipedia.org/wiki/Rust_(programming_language)".to_string()
        ))
    );
}

#[test]
fn negative_nonexistent_paths_return_none() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let cases = [
        "/definitely/does/not/exist/file.rs",
        "~/no_such_file_in_home.md",
        "./does_not_exist.rs",
        "./does_not_exist.rs:10:2",
        "../no_such_sibling/foo.ts",
        "src/ghost.rs",
        "a/src/ghost.rs",
        "b/src/ghost.rs",
        "file:///definitely/does/not/exist.txt",
    ];
    for c in cases {
        assert_eq!(resolve_input(c, &ctx), None, "should reject {c}");
        assert_eq!(
            detect_at_utf16(c, 2.min(utf16_len(c).saturating_sub(1)), None, &ctx, false),
            None,
            "detect_at_utf16 should reject {c}"
        );
    }
}

#[test]
fn negative_versions_ratios_slashes_and_dots_return_none() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let cases = [
        "v1.2.3",
        "0.1.0",
        "read/write",
        "true/false",
        "1/2",
        "2026/12/22",
        "/",
        "//",
        "///",
        ".",
        "...",
    ];
    for c in cases {
        assert_eq!(resolve_input(c, &ctx), None, "should reject {c}");
    }

    let line = "release v1.2.3 mode read/write ratio 1/2 root / dot .";
    assert!(scan_paths(line, &ctx).is_empty());
}

#[test]
fn negative_cursor_on_whitespace_returns_none() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let line = "src/main.rs     Cargo.toml";
    let off = utf16_offset_of(line, "     ") + 2;
    assert_eq!(detect_at_utf16(line, off, None, &ctx, false), None);
}

// =============================================================================
// 10. Classification, Dispatch Planning & Serialization Tests
// =============================================================================

#[test]
fn classify_all_target_kinds() {
    let fx = Fixture::new();
    assert_eq!(classify_path(&fx.repo.join("src")), TargetKind::Directory);
    assert_eq!(classify_path(&fx.repo.join("README.md")), TargetKind::Markdown);
    assert_eq!(classify_path(&fx.repo.join("src/main.rs")), TargetKind::Code);
    assert_eq!(classify_path(&fx.repo.join("Makefile")), TargetKind::Code);
    assert_eq!(classify_path(&fx.repo.join("assets/logo.png")), TargetKind::Image);
    assert_eq!(classify_path(&fx.repo.join("assets/manual.pdf")), TargetKind::Pdf);
    assert_eq!(classify_path(&fx.repo.join("assets/raw.bin")), TargetKind::File);
    assert_eq!(classify_path(&fx.repo.join("my dir/a b.txt")), TargetKind::Code);
}

#[test]
fn dispatch_plan_directory_default_and_alt_actions() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let dir_target = expect_path(resolve_input("./src", &ctx));

    let mut cfg = Config::default();
    // Default: Finder, alt: RexTab
    let d1 = plan_dispatch(&dir_target, false, &cfg);
    assert_eq!(d1.action, "finder");
    let d2 = plan_dispatch(&dir_target, true, &cfg);
    assert_eq!(d2.action, "rex_tab");

    // Override folder_action to Cursor, alt to Code
    cfg.opener.folder_action = FolderAction::Cursor;
    cfg.opener.folder_alt_action = FolderAction::Code;
    assert_eq!(plan_dispatch(&dir_target, false, &cfg).action, "cursor");
    assert_eq!(plan_dispatch(&dir_target, true, &cfg).action, "code");
}

#[test]
fn dispatch_plan_markdown_actions() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let md_target = expect_path(resolve_input("./README.md#中文标题", &ctx));

    let mut cfg = Config::default();
    // Default: Preview with PreviewMode::Split
    let p1 = plan_dispatch(&md_target, false, &cfg);
    assert_eq!(p1.action, "preview_markdown");
    assert_eq!(p1.detail.as_deref(), Some("mode=split, anchor=#中文标题"));

    // Context forwarding (session_id + block_id) and float/window preview modes
    cfg.preview.mode = PreviewMode::Float;
    let p_ctx = plan_dispatch_in_context(&md_target, false, &cfg, Some("sess-a"), Some("blk-b"));
    assert_eq!(p_ctx.action, "preview_markdown");
    assert_eq!(
        p_ctx.detail.as_deref(),
        Some("mode=float, anchor=#中文标题, session=sess-a, block=blk-b")
    );

    cfg.preview.mode = PreviewMode::Window;
    let dry = dispatch_target_in_context(
        &md_target,
        false,
        &cfg,
        Some("sess-a"),
        Some("blk-b"),
        true,
    )
    .expect("dry run markdown in context");
    assert_eq!(dry.action, "preview_markdown");
    assert_eq!(
        dry.detail.as_deref(),
        Some("mode=window, anchor=#中文标题, session=sess-a, block=blk-b")
    );

    // Editor
    cfg.opener.markdown_action = MarkdownAction::Editor;
    cfg.opener.editor = EditorKind::Zed;
    let p2 = plan_dispatch(&md_target, false, &cfg);
    assert_eq!(p2.action, "zed");

    // Open
    cfg.opener.markdown_action = MarkdownAction::Open;
    assert_eq!(plan_dispatch(&md_target, false, &cfg).action, "open");
}

#[test]
fn dispatch_plan_default_action_editor_and_alt_fallback() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let dir_target = expect_path(resolve_input("./src", &ctx));
    let md_target = expect_path(resolve_input("./README.md#中文标题", &ctx));
    let code_target = expect_path(resolve_input("src/main.rs:12:4", &ctx));
    let img_target = expect_path(resolve_input("assets/logo.png", &ctx));
    let pdf_target = expect_path(resolve_input("assets/manual.pdf", &ctx));

    let mut cfg = Config::default();
    cfg.opener.default_action = DefaultAction::Editor;
    cfg.opener.editor = EditorKind::Code;

    // Directory opens in configured editor on Cmd+Click, falls back to folder_alt_action on Cmd+Option+Click
    let d_dir = plan_dispatch(&dir_target, false, &cfg);
    assert_eq!(d_dir.action, "code");
    assert_eq!(
        d_dir.detail.as_deref(),
        Some(format!("code {}", dir_target.path.display()).as_str())
    );
    let d_dir_alt = plan_dispatch(&dir_target, true, &cfg);
    assert_eq!(d_dir_alt.action, "rex_tab");

    // Markdown opens in configured editor on Cmd+Click, toggles back to preview on Cmd+Option+Click
    let d_md = plan_dispatch(&md_target, false, &cfg);
    assert_eq!(d_md.action, "code");
    let d_md_alt = plan_dispatch(&md_target, true, &cfg);
    assert_eq!(d_md_alt.action, "preview_markdown");

    // Code opens in configured editor
    let d_code = plan_dispatch(&code_target, false, &cfg);
    assert_eq!(d_code.action, "code");

    // Image & PDF still open via system preview (`open`)
    assert_eq!(plan_dispatch(&img_target, false, &cfg).action, "open");
    assert_eq!(plan_dispatch(&pdf_target, false, &cfg).action, "open");
}

#[test]
fn dispatch_plan_custom_editor_and_arg_templates() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let dir_target = expect_path(resolve_input("./src", &ctx));
    let code_target = expect_path(resolve_input("src/main.rs:42:10", &ctx));

    let mut cfg = Config::default();
    cfg.opener.default_action = DefaultAction::Editor;
    cfg.opener.editor = EditorKind::Custom("webstorm".into());
    cfg.opener.editor_bin = Some("/usr/local/bin/webstorm".into());
    cfg.opener.editor_args = Some(vec![
        "--line".into(),
        "{line}".into(),
        "--column".into(),
        "{col}".into(),
        "{path}".into(),
    ]);
    cfg.opener.editor_dir_args = Some(vec!["--project".into(), "{path}".into()]);

    let o_file = plan_dispatch(&code_target, false, &cfg);
    assert_eq!(o_file.action, "webstorm");
    assert_eq!(
        o_file.detail.as_deref(),
        Some(
            format!(
                "/usr/local/bin/webstorm --line 42 --column 10 {}",
                code_target.path.display()
            )
            .as_str()
        )
    );

    let o_dir = plan_dispatch(&dir_target, false, &cfg);
    assert_eq!(o_dir.action, "webstorm");
    assert_eq!(
        o_dir.detail.as_deref(),
        Some(
            format!(
                "/usr/local/bin/webstorm --project {}",
                dir_target.path.display()
            )
            .as_str()
        )
    );

    // Built-in Windsurf & Antigravity & Subl
    cfg.opener.editor_bin = None;
    cfg.opener.editor_args = None;
    cfg.opener.editor_dir_args = None;

    cfg.opener.editor = EditorKind::Windsurf;
    assert_eq!(plan_dispatch(&code_target, false, &cfg).action, "windsurf");
    cfg.opener.editor = EditorKind::Antigravity;
    assert_eq!(plan_dispatch(&code_target, false, &cfg).action, "antigravity");
    cfg.opener.editor = EditorKind::Subl;
    assert_eq!(plan_dispatch(&code_target, false, &cfg).action, "subl");
}

#[test]
fn dispatch_plan_editors_with_line_and_column() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let code_target = expect_path(resolve_input("src/main.rs:42:10", &ctx));
    let expected_loc = format!("{}:42:10", fx.repo.join("src/main.rs").display());

    let mut cfg = Config::default();
    cfg.opener.editor = EditorKind::Cursor;
    let o1 = plan_dispatch(&code_target, false, &cfg);
    assert_eq!(o1.action, "cursor");
    assert_eq!(o1.target, expected_loc);
    assert_eq!(o1.detail.as_deref(), Some(format!("cursor -r -g {expected_loc}").as_str()));

    cfg.opener.editor = EditorKind::Code;
    let o2 = plan_dispatch(&code_target, false, &cfg);
    assert_eq!(o2.action, "code");
    assert_eq!(o2.detail.as_deref(), Some(format!("code -r -g {expected_loc}").as_str()));

    cfg.opener.editor = EditorKind::Zed;
    let o3 = plan_dispatch(&code_target, false, &cfg);
    assert_eq!(o3.action, "zed");
    assert_eq!(o3.detail.as_deref(), Some(format!("zed {expected_loc}").as_str()));

    cfg.opener.editor = EditorKind::Open;
    let o4 = plan_dispatch(&code_target, false, &cfg);
    assert_eq!(o4.action, "open");
}

#[test]
fn dispatch_plan_image_pdf_and_dry_run() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let cfg = Config::default();

    let img = expect_path(resolve_input("assets/logo.png", &ctx));
    let o_img = dispatch_target(&img, false, &cfg, None, true).expect("dry run img");
    assert_eq!(o_img.action, "open");

    let pdf = expect_path(resolve_input("assets/manual.pdf", &ctx));
    let o_pdf = dispatch_target(&pdf, false, &cfg, None, true).expect("dry run pdf");
    assert_eq!(o_pdf.action, "open");
}

#[test]
fn serde_roundtrip_types() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let target = expect_path(resolve_input("src/main.rs:10:2", &ctx));

    let json = serde_json::to_string(&target).expect("serialize ResolvedTarget");
    let back: ResolvedTarget = serde_json::from_str(&json).expect("deserialize ResolvedTarget");
    assert_eq!(target, back);

    let hit = HitTarget::Path(target);
    let hit_json = serde_json::to_string(&hit).expect("serialize HitTarget");
    let hit_back: HitTarget = serde_json::from_str(&hit_json).expect("deserialize HitTarget");
    assert_eq!(hit, hit_back);

    let outcome = DispatchOutcome {
        action: "cursor".to_string(),
        target: "/tmp/a.rs:10:2".to_string(),
        detail: Some("cursor -r -g /tmp/a.rs:10:2".to_string()),
    };
    let out_json = serde_json::to_string(&outcome).expect("serialize DispatchOutcome");
    assert!(out_json.contains("\"action\":\"cursor\""));
}

// =============================================================================
// 11. Additional Edge-Case Coverage (to exceed 50+ granular tests)
// =============================================================================

#[test]
fn edge_single_quoted_python_traceback() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let app_py = fx.repo.join("src/app.py");
    let line = format!("  File '{}', line 7, in <module>", app_py.display());
    let off = utf16_offset_of(&line, "app.py");
    let t = expect_path(detect_at_utf16(&line, off, None, &ctx, false));
    assert_eq!(t.path, app_py);
    assert_eq!(t.line, Some(7));
}

#[test]
fn edge_file_url_localhost_authority() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let main_rs = fx.repo.join("src/main.rs");
    let url = format!("file://localhost{}", main_rs.display());
    let t = expect_path(resolve_input(&url, &ctx));
    assert_eq!(t.path, main_rs);
}

#[test]
fn edge_double_wrapped_parens_and_quotes() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let line = r#"check ("./src/main.rs:8") ok"#;
    let off = utf16_offset_of(line, "main.rs");
    let t = expect_path(detect_at_utf16(line, off, None, &ctx, false));
    assert_eq!(t.path, fx.repo.join("src/main.rs"));
    assert_eq!(t.line, Some(8));
}

#[test]
fn edge_sentence_period_after_line_col() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let line = "Crash happens in ./src/main.rs:42:10.";
    let off = utf16_offset_of(line, "main.rs");
    let t = expect_path(detect_at_utf16(line, off, None, &ctx, false));
    assert_eq!(t.path, fx.repo.join("src/main.rs"));
    assert_eq!(t.line, Some(42));
    assert_eq!(t.column, Some(10));
    assert_eq!(
        slice_by_utf16_span(line, t.span_utf16.unwrap()),
        "./src/main.rs:42:10"
    );
}

#[test]
fn edge_grep_trailing_colon_span_clean() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let line = "src/main.rs:42:10: fn main() {}";
    let off = utf16_offset_of(line, "src/main.rs");
    let t = expect_path(detect_at_utf16(line, off + 2, None, &ctx, false));
    assert_eq!(t.path, fx.repo.join("src/main.rs"));
    assert_eq!(t.line, Some(42));
    assert_eq!(t.column, Some(10));
    assert_eq!(
        slice_by_utf16_span(line, t.span_utf16.unwrap()),
        "src/main.rs:42:10"
    );
}

#[test]
fn edge_comma_separated_paths() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let line = "files: ./a.md, ./b.md; ./Cargo.toml";
    let t1 = expect_path(detect_at_utf16(line, utf16_offset_of(line, "./a.md"), None, &ctx, false));
    let t2 = expect_path(detect_at_utf16(line, utf16_offset_of(line, "./b.md"), None, &ctx, false));
    let t3 = expect_path(detect_at_utf16(
        line,
        utf16_offset_of(line, "./Cargo.toml"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(t1.path, fx.repo.join("a.md"));
    assert_eq!(t2.path, fx.repo.join("b.md"));
    assert_eq!(t3.path, fx.repo.join("Cargo.toml"));
}

#[test]
fn edge_quoted_prose_containing_path_falls_through() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let line = r#"echo "please inspect ./src/main.rs:3 now""#;
    let off = utf16_offset_of(line, "./src/main.rs");
    let t = expect_path(detect_at_utf16(line, off + 2, None, &ctx, false));
    assert_eq!(t.path, fx.repo.join("src/main.rs"));
    assert_eq!(t.line, Some(3));
}

#[test]
fn edge_crlf_line_endings_and_mermaid() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let text = "line1 ./src/main.rs\r\n```mermaid\r\ngraph TD\r\n  X --> Y\r\n```\r\n";
    let off_p = utf16_offset_of(text, "./src/main.rs");
    let tp = expect_path(detect_at_utf16(text, off_p, None, &ctx, true));
    assert_eq!(tp.path, fx.repo.join("src/main.rs"));

    let off_m = utf16_offset_of(text, "X --> Y");
    match detect_at_utf16(text, off_m, None, &ctx, true) {
        Some(HitTarget::Mermaid { code, .. }) => assert_eq!(code, "graph TD\n  X --> Y"),
        other => panic!("expected Mermaid on CRLF, got {:?}", other),
    }
}

#[test]
fn edge_tilde_slash_directory_and_dot_slash_directory() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let t1 = expect_path(resolve_input("~/", &ctx));
    assert_eq!(t1.path, fx.home);
    assert_eq!(t1.kind, TargetKind::Directory);

    let t2 = expect_path(resolve_input("./", &ctx));
    assert_eq!(t2.path, fx.repo);
    assert_eq!(t2.kind, TargetKind::Directory);

    let sub_ctx = fx.sub_ctx();
    let t3 = expect_path(resolve_input("../", &sub_ctx));
    assert_eq!(t3.path, fx.repo.join("crates"));
    assert_eq!(t3.kind, TargetKind::Directory);
}

#[test]
fn edge_cursor_on_cli_flag_name_resolves_value() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let line = "--config=~/.config/rex/init.lua";
    let t = expect_path(detect_at_utf16(line, 2, None, &ctx, false));
    assert_eq!(t.path, fx.home.join(".config/rex/init.lua"));
}

#[test]
fn edge_env_assignment_with_absolute_path() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let target = fx.repo.join("Cargo.toml");
    let line = format!("CARGO_MANIFEST_PATH={}", target.display());
    let off = utf16_offset_of(&line, "Cargo.toml");
    let t = expect_path(detect_at_utf16(&line, off, None, &ctx, false));
    assert_eq!(t.path, target);
}

#[test]
fn edge_four_backtick_mermaid_fence() {
    let text = "````mermaid\nflowchart LR\n  Start --> End\n````";
    let blocks = extract_mermaid_blocks(text);
    assert_eq!(blocks, vec!["flowchart LR\n  Start --> End".to_string()]);
}

#[test]
fn edge_inline_mermaid_mention_in_prose_ignored() {
    let text = "Use ```mermaid to start a diagram in Markdown.";
    assert!(extract_mermaid_blocks(text).is_empty());
}

#[test]
fn edge_anchor_with_trailing_cjk_period_and_paren() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let line = "（见 ./README.md#中文标题。）";
    let off = utf16_offset_of(line, "README.md");
    let t = expect_path(detect_at_utf16(line, off, None, &ctx, false));
    assert_eq!(t.path, fx.repo.join("README.md"));
    assert_eq!(t.anchor.as_deref(), Some("中文标题"));
    assert_eq!(
        slice_by_utf16_span(line, t.span_utf16.unwrap()),
        "./README.md#中文标题"
    );
}

#[test]
fn edge_empty_inputs_return_none() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    assert_eq!(resolve_input("", &ctx), None);
    assert_eq!(resolve_input("   ", &ctx), None);
    assert_eq!(detect_at_utf16("", 0, None, &ctx, true), None);
    assert!(scan_paths("", &ctx).is_empty());
    assert!(extract_mermaid_blocks("").is_empty());
}

#[test]
fn edge_zwj_emoji_utf16_precision() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    // Family emoji 👨‍👩‍👧‍👦 consists of 4 supplementary code points + 3 ZWJ = 4*2 + 3*1 = 11 UTF-16 units
    let line = "👨‍👩‍👧‍👦 ./src/main.rs:5";
    let off = utf16_offset_of(line, "./src/main.rs");
    assert_eq!(off, 12);
    let t = expect_path(detect_at_utf16(line, off + 2, None, &ctx, false));
    assert_eq!(t.path, fx.repo.join("src/main.rs"));
    assert_eq!(t.line, Some(5));
    assert_eq!(
        slice_by_utf16_span(line, t.span_utf16.unwrap()),
        "./src/main.rs:5"
    );
}

#[test]
fn edge_display_abbreviates_home_and_keeps_line_col() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let t = expect_path(resolve_input("~/.config/rex/init.lua:12:4", &ctx));
    assert_eq!(t.display, "~/.config/rex/init.lua:12:4");

    let t2 = expect_path(resolve_input("~/a.md#section", &ctx));
    assert_eq!(t2.display, "~/a.md#section");
}

#[test]
fn edge_file_kind_opens_in_editor() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let mut cfg = Config::default();
    cfg.opener.editor = EditorKind::Cursor;

    let txt = expect_path(resolve_input("./sss", &ctx));
    assert_eq!(txt.kind, TargetKind::Code);
    let plan = plan_dispatch(&txt, false, &cfg);
    assert_eq!(plan.action, "cursor");
}

#[test]
fn negative_nonexistent_prefixed_with_existing_abs_dir_not_split() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    // Must NOT split `foo/tmp` into `/tmp` even though `/tmp` exists on Unix!
    assert_eq!(resolve_input("foo/tmp", &ctx), None);
    assert_eq!(resolve_input("bad/usr", &ctx), None);
    assert_eq!(detect_at_utf16("foo/tmp", 2, None, &ctx, false), None);

    // Must NOT peel nonexistent CJK filename back into existing `./文档/` parent dir!
    assert_eq!(resolve_input("./文档/不存在", &ctx), None);
    assert_eq!(detect_at_utf16("./文档/不存在", 4, None, &ctx, false), None);

    // Legitimate CJK prose before an absolute path SHOULD resolve:
    let abs = fx.repo.join("Cargo.toml");
    let line = format!("查看{}完成", abs.display());
    let off = utf16_offset_of(&line, "Cargo.toml");
    let t = expect_path(detect_at_utf16(&line, off, None, &ctx, false));
    assert_eq!(t.path, abs);

    // Bare single-letter prose token `A` / `a` must NOT hijack in free text, while `./a` MUST resolve:
    assert_eq!(detect_at_utf16("A file is here", 0, None, &ctx, false), None);
    let ta = expect_path(detect_at_utf16("dir ./a here", 5, None, &ctx, false));
    assert_eq!(ta.path, fx.repo.join("a"));
    assert_eq!(ta.kind, TargetKind::Directory);
}

#[test]
fn executable_binaries_dispatch_to_reveal_in_finder() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let cfg = Config::default();

    let bin_dir = fx.repo.join("target/release");
    fs::create_dir_all(&bin_dir).expect("mkdir target/release");

    let cases: &[(&str, &[u8])] = &[
        ("macho_le", &[0xCF, 0xFA, 0xED, 0xFE, 0x0C, 0x00, 0x00, 0x01]),
        ("macho_be", &[0xFE, 0xED, 0xFA, 0xCF, 0x00, 0x00, 0x00, 0x00]),
        ("macho_fat", &[0xCA, 0xFE, 0xBA, 0xBE, 0x00, 0x00, 0x00, 0x02]),
        ("elf_bin", &[0x7F, b'E', b'L', b'F', 0x02, 0x01, 0x01, 0x00]),
    ];

    for (name, bytes) in cases {
        let p = bin_dir.join(name);
        fs::write(&p, bytes).expect("write binary fixture");
        assert!(is_executable_binary(&p), "{name} should be detected as binary");

        let rel = format!("target/release/{name}");
        let target = expect_path(resolve_input(&rel, &ctx));
        assert_eq!(target.path, p);
        assert_eq!(target.kind, TargetKind::File);

        let plan = plan_dispatch(&target, false, &cfg);
        assert_eq!(plan.action, "reveal_in_finder");
        assert_eq!(plan.target, p.display().to_string());
        assert_eq!(plan.detail.as_deref(), Some(format!("open -R {}", p.display()).as_str()));

        let dry = dispatch_target(&target, false, &cfg, None, true).expect("dry run binary");
        assert_eq!(dry.action, "reveal_in_finder");
    }

    // Java `.class` starts with CAFEBABE but has an extension -> must NOT be flagged as native binary
    let java_class = bin_dir.join("Demo.class");
    fs::write(&java_class, [0xCA, 0xFE, 0xBA, 0xBE, 0x00, 0x00, 0x00, 0x41]).expect("write class");
    assert!(!is_executable_binary(&java_class));

    // Plain text extensionless file -> must NOT be flagged as binary
    assert!(!is_executable_binary(&fx.repo.join("sss")));
    assert!(!is_executable_binary(&fx.repo.join("Makefile")));
}

#[test]
fn box_drawing_cjk_punctuation_adjacent_dirs_regression() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let cfg = Config::default();

    let abs_dir = fx.repo.join("docs");
    let home_rel_dir = fx.home.join("docs");
    let line = format!(
        "│ 提示：已保留 {}，期间保留了；可稍后用 trash ~/docs 清理。",
        abs_dir.display()
    );

    // 1. Hover/click absolute dir followed immediately by Chinese comma `，`
    let off_abs = utf16_offset_of(&line, &abs_dir.display().to_string());
    let t_abs = expect_path(detect_at_utf16(&line, off_abs + 4, None, &ctx, false));
    assert_eq!(t_abs.path, abs_dir);
    assert_eq!(t_abs.kind, TargetKind::Directory);
    assert_eq!(
        slice_by_utf16_span(&line, t_abs.span_utf16.unwrap()),
        abs_dir.display().to_string()
    );
    assert_eq!(plan_dispatch(&t_abs, false, &cfg).action, "finder");

    // 2. Hover/click `~/docs` surrounded by CJK prose
    let off_tilde = utf16_offset_of(&line, "~/docs");
    let t_tilde = expect_path(detect_at_utf16(&line, off_tilde + 2, None, &ctx, false));
    assert_eq!(t_tilde.path, home_rel_dir);
    assert_eq!(t_tilde.kind, TargetKind::Directory);
    assert_eq!(
        slice_by_utf16_span(&line, t_tilde.span_utf16.unwrap()),
        "~/docs"
    );
    assert_eq!(plan_dispatch(&t_tilde, false, &cfg).action, "finder");

    // 3. Direct CLI `resolve_input` with trailing Chinese comma / prose attached
    let with_comma = format!("{}，", abs_dir.display());
    assert_eq!(expect_path(resolve_input(&with_comma, &ctx)).path, abs_dir);
    let with_prose = format!("{}，期间保留了", abs_dir.display());
    assert_eq!(expect_path(resolve_input(&with_prose, &ctx)).path, abs_dir);

    // 4. Direct CLI `resolve_input` on CJK directory name followed by Chinese comma prose
    let cjk_dir = fx.repo.join("文档");
    let cjk_prose = format!("{}，期间保留了", cjk_dir.display());
    assert_eq!(expect_path(resolve_input(&cjk_prose, &ctx)).path, cjk_dir);

    // 5. `scan_paths` picks up both directories cleanly
    let scanned = scan_paths(&line, &ctx);
    let scanned_paths: Vec<PathBuf> = scanned.into_iter().map(|t| t.path).collect();
    assert!(scanned_paths.contains(&abs_dir));
    assert!(scanned_paths.contains(&home_rel_dir));
}

// =============================================================================
// 12. Long CJK Filename & TUI Continuation-Wrap Regression Suite
// =============================================================================

fn create_long_cjk_doc(fx: &Fixture) -> (PathBuf, String) {
    let rel = ".local/work/sub-dir/prefix薪资调整确认文档-2026-12-23.md";
    let full = fx.repo.join(rel);
    fs::create_dir_all(full.parent().unwrap()).expect("mkdir .local/work/sub-dir");
    fs::write(&full, "# 确认文档\n").expect("write cjk doc");
    (full, rel.to_string())
}

#[test]
fn cjk_long_filename_every_utf16_offset_single_line() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let (full, rel) = create_long_cjk_doc(&fx);
    let abs_str = full.display().to_string();

    // Case A: absolute path right after fullwidth colon `：`
    let line_a = format!("  可以直接转发：{abs_str}");
    let start_a = utf16_offset_of(&line_a, &abs_str);
    let len_a = utf16_len(&abs_str);
    for off in start_a..(start_a + len_a) {
        let t = expect_path(detect_at_utf16(&line_a, off, None, &ctx, false));
        assert_eq!(t.path, full, "failed at utf16 offset {off} in line_a");
        assert_eq!(t.kind, TargetKind::Markdown);
        assert_eq!(
            slice_by_utf16_span(&line_a, t.span_utf16.unwrap()),
            abs_str,
            "span mismatch at utf16 offset {off} in line_a"
        );
    }

    // Case B: relative `.local/...` path followed by fullwidth period `。`
    let line_b = format!("  1. 说明：文件是 {rel}。");
    let start_b = utf16_offset_of(&line_b, &rel);
    let len_b = utf16_len(&rel);
    for off in start_b..(start_b + len_b) {
        let t = expect_path(detect_at_utf16(&line_b, off, None, &ctx, false));
        assert_eq!(t.path, full, "failed at utf16 offset {off} in line_b");
        assert_eq!(t.kind, TargetKind::Markdown);
        assert_eq!(
            slice_by_utf16_span(&line_b, t.span_utf16.unwrap()),
            rel,
            "span mismatch at utf16 offset {off} in line_b"
        );
    }
}

#[test]
fn wrapped_at_existing_parent_dir_boundary_upgrades_to_full_file() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let (full, _) = create_long_cjk_doc(&fx);
    let dir_prefix = format!("{}/", full.parent().unwrap().display());
    let filename = full.file_name().unwrap().to_str().unwrap();

    // Line 0 ends cleanly at an EXISTING directory `.../sub-dir/`, line 1 holds the CJK filename.
    let wrapped = format!("  可以直接转发：{dir_prefix}\n{filename}");

    for cols in [None, Some(202)] {
        // Hovering inside parent directory prefix on line 0 MUST upgrade to full `.md` file
        let off0 = utf16_offset_of(&wrapped, "sub-dir");
        let t0 = expect_path(detect_at_utf16(&wrapped, off0, cols, &ctx, false));
        assert_eq!(t0.path, full, "line 0 failed with cols={cols:?}");
        assert_eq!(t0.kind, TargetKind::Markdown);
        let span0 = slice_by_utf16_span(&wrapped, t0.span_utf16.unwrap());
        assert_eq!(span0.replace('\n', ""), full.display().to_string());

        // Hovering inside CJK filename on line 1 MUST resolve full `.md` file
        let off1 = utf16_offset_of(&wrapped, "薪资调整");
        let t1 = expect_path(detect_at_utf16(&wrapped, off1, cols, &ctx, false));
        assert_eq!(t1.path, full, "line 1 failed with cols={cols:?}");
        assert_eq!(t1.kind, TargetKind::Markdown);
    }
}

#[test]
fn wrapped_mid_cjk_filename_with_trailing_padding() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let (full, _) = create_long_cjk_doc(&fx);
    let abs_str = full.display().to_string();
    let split_at = abs_str.find("确认文档").unwrap();
    let (part1, part2) = abs_str.split_at(split_at);

    // Non-last line also has trailing padding spaces
    let wrapped = format!("  可以直接转发：{part1}   \n{part2}");

    let off0 = utf16_offset_of(&wrapped, "薪资");
    let t0 = expect_path(detect_at_utf16(&wrapped, off0, Some(202), &ctx, false));
    assert_eq!(t0.path, full);
    assert_eq!(t0.kind, TargetKind::Markdown);

    let off1 = utf16_offset_of(&wrapped, "确认文档");
    let t1 = expect_path(detect_at_utf16(&wrapped, off1, None, &ctx, false));
    assert_eq!(t1.path, full);
    assert_eq!(t1.kind, TargetKind::Markdown);
}

#[test]
fn wrapped_with_two_and_five_space_tui_continuation_indent() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let (full, _) = create_long_cjk_doc(&fx);
    let dir_prefix = format!("{}/", full.parent().unwrap().display());
    let filename = full.file_name().unwrap().to_str().unwrap();

    for indent in ["  ", "     "] {
        let wrapped = format!("  1. 说明：可以直接转发：{dir_prefix}  \n{indent}{filename}");

        let off0 = utf16_offset_of(&wrapped, ".local/work");
        let t0 = expect_path(detect_at_utf16(&wrapped, off0, Some(180), &ctx, false));
        assert_eq!(t0.path, full);
        assert_eq!(t0.kind, TargetKind::Markdown);

        let off1 = utf16_offset_of(&wrapped, "2026-12-23.md");
        let t1 = expect_path(detect_at_utf16(&wrapped, off1, None, &ctx, false));
        assert_eq!(t1.path, full);
        assert_eq!(t1.kind, TargetKind::Markdown);

        let span = slice_by_utf16_span(&wrapped, t1.span_utf16.unwrap());
        assert!(span.starts_with(&dir_prefix));
        assert!(span.ends_with(filename));

        // Cursor sitting purely in the leading continuation whitespace on line 1 must NOT match
        let line1_start = wrapped.find('\n').unwrap() + 1;
        let indent_off = byte_to_utf16_offset(&wrapped, line1_start);
        assert_eq!(detect_at_utf16(&wrapped, indent_off, None, &ctx, false), None);
    }
}

#[test]
fn wrapped_with_tui_box_gutter_and_blockquote_margins() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let (full, _) = create_long_cjk_doc(&fx);
    let abs_str = full.display().to_string();
    let split_at = abs_str.find("prefix薪资").unwrap();
    let (part1, part2) = abs_str.split_at(split_at);

    // Left gutter `│ ` only
    let gutter_wrap = format!("│ 可直接转发：{part1}\n│ {part2}");
    let off_g0 = utf16_offset_of(&gutter_wrap, "sub-dir");
    let off_g1 = utf16_offset_of(&gutter_wrap, "确认文档");
    assert_eq!(
        expect_path(detect_at_utf16(&gutter_wrap, off_g0, None, &ctx, false)).path,
        full
    );
    assert_eq!(
        expect_path(detect_at_utf16(&gutter_wrap, off_g1, None, &ctx, false)).path,
        full
    );

    // Framed box with both left and right `│` borders and padding spaces
    let framed_wrap = format!("│ 可直接转发：{part1}   │\n│ {part2}    │");
    let off_f0 = utf16_offset_of(&framed_wrap, "sub-dir");
    let off_f1 = utf16_offset_of(&framed_wrap, "薪资调整");
    assert_eq!(
        expect_path(detect_at_utf16(&framed_wrap, off_f0, None, &ctx, false)).path,
        full
    );
    assert_eq!(
        expect_path(detect_at_utf16(&framed_wrap, off_f1, None, &ctx, false)).path,
        full
    );

    // Blockquote `> ` margin
    let quote_wrap = format!("> 可直接转发：{part1}\n> {part2}");
    let off_q1 = utf16_offset_of(&quote_wrap, "确认文档");
    assert_eq!(
        expect_path(detect_at_utf16(&quote_wrap, off_q1, None, &ctx, false)).path,
        full
    );
}

#[test]
fn wrapped_across_three_lines_with_continuation_indent() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let (full, _) = create_long_cjk_doc(&fx);
    let abs_str = full.display().to_string();
    let s1 = abs_str.find("sub-dir/").unwrap();
    let s2 = abs_str.find("确认文档").unwrap();
    let p0 = &abs_str[..s1];
    let p1 = &abs_str[s1..s2];
    let p2 = &abs_str[s2..];

    let wrapped = format!("  路径：{p0}\n  {p1}\n  {p2}");

    for needle in [".local/work", "薪资调整", "2026-12-23.md"] {
        let off = utf16_offset_of(&wrapped, needle);
        let t = expect_path(detect_at_utf16(&wrapped, off, Some(202), &ctx, false));
        assert_eq!(t.path, full, "3-line wrap failed on needle {needle}");
        assert_eq!(t.kind, TargetKind::Markdown);
    }
}

#[test]
fn independent_paths_on_adjacent_lines_never_false_merge() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    // Case 1: bullet list items
    let list_text = "  - ./a.md\n  - ./b.md";
    let ta = expect_path(detect_at_utf16(
        list_text,
        utf16_offset_of(list_text, "./a.md"),
        None,
        &ctx,
        false,
    ));
    let tb = expect_path(detect_at_utf16(
        list_text,
        utf16_offset_of(list_text, "./b.md"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(ta.path, fx.repo.join("a.md"));
    assert_eq!(tb.path, fx.repo.join("b.md"));

    // Case 2: directory ending with `/` followed by an independent `./guide.md` or `- ./guide.md`
    // Even if `./docs/guide.md` exists, an explicit `./` or `- ` on line 2 MUST NOT merge onto `./docs/`!
    let dir_then_dot = "  ./docs/\n  ./a.md";
    let td = expect_path(detect_at_utf16(
        dir_then_dot,
        utf16_offset_of(dir_then_dot, "./docs/"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(td.path, fx.repo.join("docs"));
    assert_eq!(td.kind, TargetKind::Directory);
    let ta2 = expect_path(detect_at_utf16(
        dir_then_dot,
        utf16_offset_of(dir_then_dot, "./a.md"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(ta2.path, fx.repo.join("a.md"));

    // Even when `docs/guide.md` exists on disk, line 2 `- guide.md` is a new list item, NOT a wrap!
    let dir_then_bullet = "  ./docs/\n  - guide.md";
    let td2 = expect_path(detect_at_utf16(
        dir_then_bullet,
        utf16_offset_of(dir_then_bullet, "./docs/"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(td2.path, fx.repo.join("docs"));
    assert_eq!(td2.kind, TargetKind::Directory);
}

// =============================================================================
// 13. High-Confidence Missing Local Path Detection (`detect_at_utf16_with_missing`)
// =============================================================================

fn expect_missing(hit: Option<HitTarget>) -> MissingPathTarget {
    match hit {
        Some(HitTarget::MissingPath(m)) => m,
        other => panic!("expected HitTarget::MissingPath, got {:?}", other),
    }
}

#[test]
fn missing_path_existing_parent_dir_and_old_api_unchanged() {
    let fx = Fixture::new();
    let design_dir = fx.repo.join("apps/demo/docs/design");
    fs::create_dir_all(&design_dir).expect("mkdir apps/demo/docs/design");
    let ctx = fx.repo_ctx();

    let line = "  计划产出：apps/demo/docs/design/research-dossier.md（尚未生成）";
    let off = utf16_offset_of(line, "research-dossier.md");

    // Existing API MUST remain unchanged and return None for non-existent files
    assert_eq!(detect_at_utf16(line, off, None, &ctx, false), None);
    assert_eq!(
        resolve_input("apps/demo/docs/design/research-dossier.md", &ctx),
        None
    );
    assert!(scan_paths(line, &ctx).is_empty());

    // New API detects MissingPathTarget with `ancestor_is_parent == true`
    let m = expect_missing(detect_at_utf16_with_missing(line, off, None, &ctx, false));
    assert_eq!(m.raw, "apps/demo/docs/design/research-dossier.md");
    assert_eq!(m.candidate_path, design_dir.join("research-dossier.md"));
    assert_eq!(m.existing_ancestor.as_deref(), Some(design_dir.as_path()));
    assert!(m.ancestor_is_parent);
    assert_eq!(
        slice_by_utf16_span(line, m.span_utf16),
        "apps/demo/docs/design/research-dossier.md"
    );
}

#[test]
fn missing_path_multi_level_uncreated_dirs_with_existing_ancestor() {
    let fx = Fixture::new();
    let design_dir = fx.repo.join("apps/demo/docs/design");
    fs::create_dir_all(&design_dir).expect("mkdir apps/demo/docs/design");
    let ctx = fx.repo_ctx();

    // Case 1: deeper ancestor (`apps/demo/docs/design`) exists, intermediate dirs do not
    let line1 = "check apps/demo/docs/design/v2/draft/plan.md here";
    let m1 = expect_missing(detect_at_utf16_with_missing(
        line1,
        utf16_offset_of(line1, "plan.md"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(m1.candidate_path, design_dir.join("v2/draft/plan.md"));
    assert_eq!(m1.existing_ancestor.as_deref(), Some(design_dir.as_path()));
    assert!(!m1.ancestor_is_parent);

    // Case 2: >= 2 slashes (3+ segments) + common extension even when top subdir doesn't exist yet
    let line2 = "next future/sub/design/research-dossier.md.";
    let m2 = expect_missing(detect_at_utf16_with_missing(
        line2,
        utf16_offset_of(line2, "research-dossier.md"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(
        m2.candidate_path,
        fx.repo.join("future/sub/design/research-dossier.md")
    );
    assert_eq!(m2.existing_ancestor.as_deref(), Some(fx.repo.as_path()));
    assert!(!m2.ancestor_is_parent);
    assert_eq!(
        slice_by_utf16_span(line2, m2.span_utf16),
        "future/sub/design/research-dossier.md"
    );
}

#[test]
fn missing_path_explicit_prefixes_dot_dotdot_tilde_abs_and_file_url() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    // `./` with trailing period peeled
    let l1 = "待写 ./not-yet.md.";
    let m1 = expect_missing(detect_at_utf16_with_missing(
        l1,
        utf16_offset_of(l1, "./not-yet.md"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(m1.candidate_path, fx.repo.join("not-yet.md"));
    assert_eq!(m1.existing_ancestor.as_deref(), Some(fx.repo.as_path()));
    assert!(m1.ancestor_is_parent);
    assert_eq!(slice_by_utf16_span(l1, m1.span_utf16), "./not-yet.md");

    // `../` relative to repo
    let l2 = "see ../sibling-missing/notes.md now";
    let m2 = expect_missing(detect_at_utf16_with_missing(
        l2,
        utf16_offset_of(l2, "notes.md"),
        None,
        &ctx,
        false,
    ));
    let repo_parent = fx.repo.parent().unwrap();
    assert_eq!(m2.candidate_path, repo_parent.join("sibling-missing/notes.md"));
    assert_eq!(m2.existing_ancestor.as_deref(), Some(repo_parent));
    assert!(!m2.ancestor_is_parent);

    // `~/` existing parent vs multi-level ancestor
    let l3 = "output ~/docs/upcoming-report.md";
    let m3 = expect_missing(detect_at_utf16_with_missing(
        l3,
        utf16_offset_of(l3, "upcoming-report.md"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(m3.candidate_path, fx.home.join("docs/upcoming-report.md"));
    assert_eq!(
        m3.existing_ancestor.as_deref(),
        Some(fx.home.join("docs").as_path())
    );
    assert!(m3.ancestor_is_parent);

    // `/tmp/...` absolute path with real ancestor `/tmp` (never bare `/`)
    let l4 = "tmp: /tmp/rexkit_nonexistent_dir_abc_999/report.md";
    let m4 = expect_missing(detect_at_utf16_with_missing(
        l4,
        utf16_offset_of(l4, "report.md"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(
        m4.candidate_path,
        PathBuf::from("/tmp/rexkit_nonexistent_dir_abc_999/report.md")
    );
    assert_eq!(m4.existing_ancestor.as_deref(), Some(Path::new("/tmp")));
    assert!(!m4.ancestor_is_parent);

    // Non-existent top-level absolute path with >= 2 segments + common ext -> existing_ancestor MUST be None (never `/`)
    let l5 = "abs: /nonexistent_top_level_xyz/sub/report.md";
    let m5 = expect_missing(detect_at_utf16_with_missing(
        l5,
        utf16_offset_of(l5, "report.md"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(
        m5.candidate_path,
        PathBuf::from("/nonexistent_top_level_xyz/sub/report.md")
    );
    assert_eq!(m5.existing_ancestor, None);
    assert!(!m5.ancestor_is_parent);

    // `file://` URL to non-existent file inside existing `docs` dir
    let missing_doc = fx.repo.join("docs/not-yet.md");
    let l6 = format!("link file://{}", missing_doc.display());
    let m6 = expect_missing(detect_at_utf16_with_missing(
        &l6,
        utf16_offset_of(&l6, "not-yet.md"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(m6.candidate_path, missing_doc);
    assert_eq!(
        m6.existing_ancestor.as_deref(),
        Some(fx.repo.join("docs").as_path())
    );
    assert!(m6.ancestor_is_parent);
}

#[test]
fn missing_path_wrapped_across_lines_with_cjk_and_indent() {
    let fx = Fixture::new();
    let design_dir = fx.repo.join("apps/demo/docs/design");
    fs::create_dir_all(&design_dir).expect("mkdir apps/demo/docs/design");
    let ctx = fx.repo_ctx();

    let wrapped = format!(
        "  待生成：{}/prefix待审阅  \n     确认文档-2026-12-23.md",
        design_dir.display()
    );
    let expected = design_dir.join("prefix待审阅确认文档-2026-12-23.md");

    // Hover on line 0 part
    let m0 = expect_missing(detect_at_utf16_with_missing(
        &wrapped,
        utf16_offset_of(&wrapped, "待审阅"),
        Some(202),
        &ctx,
        false,
    ));
    assert_eq!(m0.candidate_path, expected);
    assert_eq!(m0.existing_ancestor.as_deref(), Some(design_dir.as_path()));
    assert!(m0.ancestor_is_parent);

    // Hover on line 1 part
    let m1 = expect_missing(detect_at_utf16_with_missing(
        &wrapped,
        utf16_offset_of(&wrapped, "确认文档"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(m1.candidate_path, expected);
    assert_eq!(m1.existing_ancestor.as_deref(), Some(design_dir.as_path()));
    assert!(m1.ancestor_is_parent);
    let spanned = slice_by_utf16_span(&wrapped, m1.span_utf16);
    assert!(spanned.starts_with(&design_dir.display().to_string()));
    assert!(spanned.ends_with("确认文档-2026-12-23.md"));
}

#[test]
fn missing_path_strict_negative_cases_and_existing_passthrough_priority() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();

    let reject_cases = [
        "/swarm",
        "/plan",
        "/compact",
        "bet.how",
        "example.com",
        "nonexistent.md",
        "focus/blur",
        "读/写",
        "2026/12/23",
        "184/184",
        "1/2",
        "foo/bar",
        "--dry-run",
        "-v",
        ".",
        "..",
        "...",
        "/",
        "/nonexistent_top_level_xyz/noext",
    ];

    for case in reject_cases {
        let line = format!("  text {case} end");
        let off = utf16_offset_of(&line, case);
        assert_eq!(
            detect_at_utf16_with_missing(&line, off, None, &ctx, false),
            None,
            "missing detector must reject `{case}`"
        );
    }

    // Standard URLs MUST remain PassthroughUrl, never MissingPath
    let url_line = "see https://example.com/a/b.md now";
    assert_eq!(
        detect_at_utf16_with_missing(
            url_line,
            utf16_offset_of(url_line, "a/b.md"),
            None,
            &ctx,
            false
        ),
        Some(HitTarget::PassthroughUrl(
            "https://example.com/a/b.md".to_string()
        ))
    );

    // Existing file MUST still return HitTarget::Path
    let existing_line = "open ./src/main.rs now";
    let existing = expect_path(detect_at_utf16_with_missing(
        existing_line,
        utf16_offset_of(existing_line, "main.rs"),
        None,
        &ctx,
        false,
    ));
    assert_eq!(existing.path, fx.repo.join("src/main.rs"));

    // Serde roundtrip for HitTarget::MissingPath
    let sample = HitTarget::MissingPath(MissingPathTarget {
        raw: "./missing.md".to_string(),
        candidate_path: fx.repo.join("missing.md"),
        display: "./missing.md".to_string(),
        existing_ancestor: Some(fx.repo.clone()),
        ancestor_is_parent: true,
        span_utf16: (5, 12),
    });
    let json = serde_json::to_string(&sample).expect("serialize MissingPath");
    let back: HitTarget = serde_json::from_str(&json).expect("deserialize MissingPath");
    assert_eq!(sample, back);
}

// =============================================================================
// 12. Regressions: non-code files use system open; VS Code family reuses window
// =============================================================================

#[test]
fn regression_non_code_file_targets_always_use_system_open() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let mut cfg = Config::default();
    cfg.opener.default_action = DefaultAction::Editor;
    cfg.opener.editor = EditorKind::Code;

    fs::create_dir_all(fx.repo.join("docs")).unwrap();
    for (name, bytes) in [
        ("docs/report.xlsx", b"PK\x03\x04fake-xlsx".as_slice()),
        ("docs/deck.pptx", b"PK\x03\x04fake-pptx".as_slice()),
        ("docs/notes.docx", b"PK\x03\x04fake-docx".as_slice()),
        ("docs/archive.zip", b"PK\x03\x04fake-zip".as_slice()),
    ] {
        fs::write(fx.repo.join(name), bytes).unwrap();
        let target = expect_path(resolve_input(name, &ctx));
        assert_eq!(target.kind, TargetKind::File, "{name} should classify as File");
        let plan = plan_dispatch(&target, false, &cfg);
        assert_eq!(plan.action, "open", "{name} must not open in editor");
        assert_eq!(
            plan.detail.as_deref(),
            Some(format!("open {}", target.path.display()).as_str())
        );
        let dry = dispatch_target(&target, false, &cfg, None, true).unwrap();
        assert_eq!(dry.action, "open");
    }

    // Plain-text files still go to the editor.
    fs::write(fx.repo.join("docs/readme.txt"), "plain text\n").unwrap();
    let txt = expect_path(resolve_input("docs/readme.txt", &ctx));
    let plan = plan_dispatch(&txt, false, &cfg);
    assert_eq!(plan.action, "code");
}

#[test]
fn regression_vscode_family_reuses_window_and_allows_config_override() {
    let fx = Fixture::new();
    let ctx = fx.repo_ctx();
    let code_target = expect_path(resolve_input("src/main.rs:42:10", &ctx));
    let expected_loc = format!("{}:42:10", fx.repo.join("src/main.rs").display());

    let mut cfg = Config::default();
    for (editor, cli) in [
        (EditorKind::Code, "code"),
        (EditorKind::Cursor, "cursor"),
        (EditorKind::Windsurf, "windsurf"),
        (EditorKind::Antigravity, "agy"),
    ] {
        cfg.opener.editor = editor;
        let plan = plan_dispatch(&code_target, false, &cfg);
        assert_eq!(
            plan.detail.as_deref(),
            Some(format!("{cli} -r -g {expected_loc}").as_str())
        );

        // Config switch can disable reuse-window.
        cfg.opener.editor_reuse_window = false;
        let plan_no_reuse = plan_dispatch(&code_target, false, &cfg);
        assert_eq!(
            plan_no_reuse.detail.as_deref(),
            Some(format!("{cli} -g {expected_loc}").as_str())
        );
        cfg.opener.editor_reuse_window = true;
    }

    // Explicit editor_args template still overrides defaults completely.
    cfg.opener.editor = EditorKind::Code;
    cfg.opener.editor_args = Some(vec!["--new-window".into(), "{loc}".into()]);
    let custom = plan_dispatch(&code_target, false, &cfg);
    assert_eq!(
        custom.detail.as_deref(),
        Some(format!("code --new-window {expected_loc}").as_str())
    );
}
