use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use percent_encoding::percent_decode_str;
use regex::Regex;
use url::Url;

use super::{ResolveContext, ResolvedTarget, TargetKind};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocationSuffix {
    pub line: Option<u32>,
    pub column: Option<u32>,
    pub anchor: Option<String>,
}

static RE_COLON_LINE_COL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r":(\d+)(?::(\d+))?(?:-\d+(?::\d+)?)?:?$").expect("valid colon line regex")
});

static RE_PAREN_LINE_COL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\((\d+)(?:\s*,\s*(\d+))?\)$").expect("valid paren line regex")
});

static RE_HASH_LINE_COL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^L(\d+)(?:C(\d+))?(?:-L?\d+(?:C\d+)?)?$").expect("valid hash line regex")
});

static RE_CLI_ASSIGN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:--?[A-Za-z0-9][A-Za-z0-9_-]*|[A-Za-z_][A-Za-z0-9_.-]*)=(.+)$")
        .expect("valid cli assign regex")
});

/// Strips balanced/unbalanced outer wrappers or CLI prefixes and returns the inner slice
/// together with its byte start/end offsets relative to `input`.
pub fn strip_outer_wrappers(input: &str) -> (usize, usize) {
    let mut start = 0usize;
    let mut end = input.len();

    loop {
        let s = &input[start..end];
        let trimmed_start = s.len() - s.trim_start().len();
        let trimmed_end = s.len() - s.trim_end().len();
        if trimmed_start > 0 || trimmed_end > 0 {
            start += trimmed_start;
            end -= trimmed_end;
            continue;
        }
        let s = &input[start..end];
        if s.len() < 2 {
            break;
        }
        let pairs: &[(&str, &str)] = &[
            ("\"", "\""),
            ("'", "'"),
            ("`", "`"),
            ("(", ")"),
            ("[", "]"),
            ("{", "}"),
            ("<", ">"),
            ("「", "」"),
            ("『", "』"),
            ("【", "】"),
            ("（", "）"),
            ("《", "》"),
            ("〈", "〉"),
            ("“", "”"),
            ("‘", "’"),
        ];
        let mut changed = false;
        for &(open, close) in pairs {
            if s.starts_with(open) && s.ends_with(close) && s.len() > open.len() + close.len() {
                // Keep trailing `(42)` / `(42,10)` intact if `(` was only opened inside,
                // here `s` starts with `open` so stripping matching outer pair is safe.
                start += open.len();
                end -= close.len();
                changed = true;
                break;
            }
        }
        if !changed {
            break;
        }
    }

    (start, end)
}

/// Checks if a string is a standard non-file URL that should be passed through natively.
pub fn is_passthrough_url(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with("ssh://")
        || lower.starts_with("ftp://")
        || lower.starts_with("ftps://")
        || lower.starts_with("ws://")
        || lower.starts_with("wss://")
        || lower.starts_with("tel:")
}

/// Strips `a/` or `b/` git diff prefix if present.
pub fn strip_git_diff_prefix(path: &str) -> Option<&str> {
    if let Some(rest) = path.strip_prefix("a/") {
        if !rest.is_empty() {
            return Some(rest);
        }
    }
    if let Some(rest) = path.strip_prefix("b/") {
        if !rest.is_empty() {
            return Some(rest);
        }
    }
    None
}

/// Parses `:line`, `:line:col`, `:line:col:`, `(line)`, `(line,col)`, `#L42`, `#L10-L20`,
/// `#L10C5`, or `#heading` suffixes from a candidate path string.
/// Returns `(base_path_str, LocationSuffix)`.
pub fn parse_location_suffix(input: &str) -> (&str, LocationSuffix) {
    // 1. Check `#fragment` first (can be `#L42`, `#L10-L20`, `#L10C5`, or `#heading`).
    if let Some(hash_idx) = input.rfind('#') {
        let base = &input[..hash_idx];
        let frag = &input[hash_idx + 1..];
        if !base.is_empty() && !frag.is_empty() && !frag.contains('/') {
            let trimmed_frag = trim_anchor_trailing_punct(frag);
            if !trimmed_frag.is_empty() {
                if let Some(caps) = RE_HASH_LINE_COL.captures(trimmed_frag) {
                    let line = caps.get(1).and_then(|m| m.as_str().parse::<u32>().ok());
                    let col = caps.get(2).and_then(|m| m.as_str().parse::<u32>().ok());
                    return (
                        base,
                        LocationSuffix {
                            line,
                            column: col,
                            anchor: None,
                        },
                    );
                }
                let decoded = percent_decode_str(trimmed_frag)
                    .decode_utf8_lossy()
                    .into_owned();
                return (
                    base,
                    LocationSuffix {
                        line: None,
                        column: None,
                        anchor: Some(decoded),
                    },
                );
            }
        }
    }

    // 2. Check `:line`, `:line:col`, `:line:col:`
    if let Some(caps) = RE_COLON_LINE_COL.captures(input) {
        let m = caps.get(0).unwrap();
        let base = &input[..m.start()];
        if !base.is_empty() {
            let line = caps.get(1).and_then(|g| g.as_str().parse::<u32>().ok());
            let col = caps.get(2).and_then(|g| g.as_str().parse::<u32>().ok());
            return (
                base,
                LocationSuffix {
                    line,
                    column: col,
                    anchor: None,
                },
            );
        }
    }

    // 3. Check `(line)` or `(line,col)`
    if let Some(caps) = RE_PAREN_LINE_COL.captures(input) {
        let m = caps.get(0).unwrap();
        let base = &input[..m.start()];
        if !base.is_empty() {
            let line = caps.get(1).and_then(|g| g.as_str().parse::<u32>().ok());
            let col = caps.get(2).and_then(|g| g.as_str().parse::<u32>().ok());
            return (
                base,
                LocationSuffix {
                    line,
                    column: col,
                    anchor: None,
                },
            );
        }
    }

    (input, LocationSuffix::default())
}

fn trim_anchor_trailing_punct(frag: &str) -> &str {
    frag.trim_end_matches(|c: char| {
        matches!(
            c,
            '.' | ','
                | ';'
                | ':'
                | '!'
                | '?'
                | ')'
                | ']'
                | '}'
                | '>'
                | '"'
                | '\''
                | '`'
                | '。'
                | '，'
                | '、'
                | '；'
                | '：'
                | '！'
                | '？'
                | '）'
                | '】'
                | '」'
                | '』'
                | '》'
                | '〉'
                | '”'
                | '’'
        )
    })
}

/// Lexically normalizes `.` and `..` path components without resolving symlinks.
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    if !path.is_absolute() {
                        out.push("..");
                    }
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Returns true if `path` is a native executable binary (Mach-O or ELF) detected via magic bytes.
///
/// Used so clicking compiled binaries (e.g. `target/release/rexkit`) safely reveals them in Finder
/// (`open -R`) instead of opening binary garbage in an editor or executing them.
pub fn is_executable_binary(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() < 4 {
        return false;
    }
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    if file.read_exact(&mut magic).is_err() {
        return false;
    }
    match magic {
        // Mach-O 64-bit / 32-bit (little-endian & big-endian) and 64-bit Fat binary
        [0xCF, 0xFA, 0xED, 0xFE]
        | [0xFE, 0xED, 0xFA, 0xCF]
        | [0xCE, 0xFA, 0xED, 0xFE]
        | [0xFE, 0xED, 0xFA, 0xCE]
        | [0xCA, 0xFE, 0xBA, 0xBF]
        | [0xBF, 0xBA, 0xFE, 0xCA]
        | [0xBE, 0xBA, 0xFE, 0xCA] => true,
        // Mach-O 32-bit Fat binary (`CAFEBABE`) shares magic with Java `.class` files:
        // only treat as native binary when extensionless.
        [0xCA, 0xFE, 0xBA, 0xBE] => path.extension().is_none(),
        // ELF binary (`\x7FELF`)
        [0x7F, b'E', b'L', b'F'] => true,
        _ => false,
    }
}

/// Classifies an existing filesystem path into a `TargetKind`.
pub fn classify_path(path: &Path) -> TargetKind {
    if let Ok(meta) = fs::metadata(path) {
        if meta.is_dir() {
            return TargetKind::Directory;
        }
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());

    if let Some(ext) = ext.as_deref() {
        return match ext {
            "md" | "markdown" | "mdx" | "mkd" | "mdown" | "rmd" => TargetKind::Markdown,
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp" | "ico" | "heic" | "heif"
            | "tiff" | "tif" | "avif" => TargetKind::Image,
            "pdf" => TargetKind::Pdf,
            "rs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "py" | "pyi" | "go" | "java"
            | "kt" | "kts" | "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "cs" | "rb"
            | "php" | "swift" | "m" | "mm" | "lua" | "sh" | "bash" | "zsh" | "fish" | "ps1"
            | "sql" | "toml" | "yaml" | "yml" | "json" | "jsonc" | "json5" | "xml" | "html"
            | "htm" | "css" | "scss" | "sass" | "less" | "vue" | "svelte" | "astro" | "zig"
            | "nim" | "ex" | "exs" | "erl" | "hrl" | "hs" | "ml" | "mli" | "clj" | "cljs"
            | "scala" | "dart" | "r" | "jl" | "proto" | "graphql" | "gql" | "tf" | "tfvars"
            | "hcl" | "nix" | "cmake" | "gradle" | "groovy" | "ini" | "cfg" | "conf" | "env"
            | "properties" | "vim" | "el" | "lisp" | "scm" | "sol" | "move" | "wgsl"
            | "glsl" | "hlsl" | "tex" | "bib" | "diff" | "patch" | "lock" => TargetKind::Code,
            _ => TargetKind::File,
        };
    }

    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "makefile"
                | "dockerfile"
                | "justfile"
                | "procfile"
                | "gemfile"
                | "rakefile"
                | "brewfile"
                | "vagrantfile"
                | ".gitignore"
                | ".gitattributes"
                | ".editorconfig"
                | ".env"
                | ".zshrc"
                | ".bashrc"
                | ".vimrc"
        ) {
            return TargetKind::Code;
        }
    }

    TargetKind::File
}

/// Formats a user-facing display path (abbreviating `$HOME` to `~`, appending line/col/anchor).
pub fn format_display(
    path: &Path,
    ctx: &ResolveContext,
    line: Option<u32>,
    column: Option<u32>,
    anchor: Option<&str>,
) -> String {
    let home = ctx.home.clone().or_else(dirs::home_dir);
    let mut base = if let Some(ref h) = home {
        if path == h {
            "~".to_string()
        } else if let Ok(rel) = path.strip_prefix(h) {
            format!("~/{}", rel.display())
        } else {
            path.display().to_string()
        }
    } else {
        path.display().to_string()
    };

    if let Some(l) = line {
        base.push(':');
        base.push_str(&l.to_string());
        if let Some(c) = column {
            base.push(':');
            base.push_str(&c.to_string());
        }
    } else if let Some(a) = anchor {
        base.push('#');
        base.push_str(a);
    }

    base
}

fn unescape_shell_path(s: &str) -> Option<String> {
    if !s.contains('\\') {
        return None;
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    let mut changed = false;
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(&next) = chars.peek() {
                if matches!(
                    next,
                    ' ' | '(' | ')' | '[' | ']' | '\'' | '"' | '&' | ';' | '$' | '#' | ','
                ) {
                    out.push(next);
                    chars.next();
                    changed = true;
                    continue;
                }
            }
        }
        out.push(c);
    }
    if changed { Some(out) } else { None }
}

fn is_rejected_bare_path(p: &str, allow_bare_dotdot: bool) -> bool {
    if p.is_empty() {
        return true;
    }
    // Reject bare `/`, `//`, `///`, etc.
    if p.chars().all(|c| c == '/') {
        return true;
    }
    // Reject bare `.` or `...`
    if p == "." || (p.len() >= 3 && p.chars().all(|c| c == '.')) {
        return true;
    }
    if p == ".." && !allow_bare_dotdot {
        return true;
    }
    false
}

fn is_trailing_peelable_punct(c: char) -> bool {
    matches!(
        c,
        '.' | ','
            | ';'
            | ':'
            | '!'
            | '?'
            | ')'
            | ']'
            | '}'
            | '>'
            | '"'
            | '\''
            | '`'
            | '。'
            | '，'
            | '、'
            | '；'
            | '：'
            | '！'
            | '？'
            | '）'
            | '】'
            | '」'
            | '』'
            | '》'
            | '〉'
            | '”'
            | '’'
    )
}

fn resolve_existing_fs_path(
    raw_path: &str,
    ctx: &ResolveContext,
    allow_bare_dotdot: bool,
) -> Option<PathBuf> {
    if is_rejected_bare_path(raw_path, allow_bare_dotdot) {
        return None;
    }

    // 1. Tilde expansion: `~` or `~/...`
    if raw_path == "~" {
        let home = ctx.home.clone().or_else(dirs::home_dir)?;
        if fs::metadata(&home).is_ok() {
            return Some(normalize_path(&home));
        }
        return None;
    }
    if let Some(rest) = raw_path.strip_prefix("~/") {
        let home = ctx.home.clone().or_else(dirs::home_dir)?;
        let candidate = if rest.is_empty() {
            home
        } else {
            home.join(rest)
        };
        return check_existing_candidate(&candidate);
    }

    // 2. Absolute path
    if raw_path.starts_with('/') {
        let candidate = PathBuf::from(raw_path);
        return check_existing_candidate(&candidate);
    }

    // 3. Relative / bare path: try primary_cwd -> candidate_cwds -> git_root
    let bases = ordered_base_dirs(ctx);
    for base in &bases {
        let candidate = base.join(raw_path);
        if let Some(found) = check_existing_candidate(&candidate) {
            return Some(found);
        }
    }

    // 4. Git diff `a/` or `b/` prefix fallback
    if let Some(stripped) = strip_git_diff_prefix(raw_path) {
        if !is_rejected_bare_path(stripped, false) {
            for base in &bases {
                let candidate = base.join(stripped);
                if let Some(found) = check_existing_candidate(&candidate) {
                    return Some(found);
                }
            }
        }
    }

    None
}

fn ordered_base_dirs(ctx: &ResolveContext) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(ref p) = ctx.primary_cwd {
        dirs.push(p.clone());
    }
    for c in &ctx.candidate_cwds {
        if !dirs.contains(c) {
            dirs.push(c.clone());
        }
    }
    if let Some(ref g) = ctx.git_root {
        if !dirs.contains(g) {
            dirs.push(g.clone());
        }
    }
    dirs
}

fn check_existing_candidate(candidate: &Path) -> Option<PathBuf> {
    let normalized = normalize_path(candidate);
    if fs::metadata(&normalized).is_ok() {
        return Some(normalized);
    }
    // Fallback for symlinks traversed by `..` where lexical normalization differs from OS resolution.
    if fs::metadata(candidate).is_ok() {
        return fs::canonicalize(candidate).ok().or_else(|| Some(candidate.to_path_buf()));
    }
    None
}

fn try_resolve_file_url(raw: &str) -> Option<(PathBuf, LocationSuffix, usize)> {
    if !raw.to_ascii_lowercase().starts_with("file://") {
        return None;
    }

    // Try progressively peeling trailing punctuation in case prose follows the file:// URL.
    let mut cur = raw;
    loop {
        if let Some((path, loc)) = parse_single_file_url(cur) {
            return Some((path, loc, cur.len()));
        }
        let last = cur.chars().next_back()?;
        if !is_trailing_peelable_punct(last) {
            break;
        }
        cur = &cur[..cur.len() - last.len_utf8()];
        if cur.len() <= "file://".len() {
            break;
        }
    }

    None
}

fn parse_single_file_url(candidate: &str) -> Option<(PathBuf, LocationSuffix)> {
    let url = Url::parse(candidate).ok()?;
    if url.scheme() != "file" {
        return None;
    }

    // Parse fragment (#L10-L20, #L10C5, #heading, #中文标题)
    let mut loc = LocationSuffix::default();
    if let Some(frag) = url.fragment() {
        let decoded_frag = percent_decode_str(frag).decode_utf8_lossy().into_owned();
        let trimmed_frag = trim_anchor_trailing_punct(&decoded_frag);
        if !trimmed_frag.is_empty() {
            if let Some(caps) = RE_HASH_LINE_COL.captures(trimmed_frag) {
                loc.line = caps.get(1).and_then(|m| m.as_str().parse::<u32>().ok());
                loc.column = caps.get(2).and_then(|m| m.as_str().parse::<u32>().ok());
            } else {
                loc.anchor = Some(trimmed_frag.to_string());
            }
        }
    }

    // Strip fragment before converting to file path
    let mut without_frag = url.clone();
    without_frag.set_fragment(None);
    without_frag.set_query(None);
    let file_path = without_frag.to_file_path().ok()?;
    let path_str = file_path.to_str()?;

    if is_rejected_bare_path(path_str, false) {
        return None;
    }

    // Try exact path first
    if let Some(existing) = check_existing_candidate(&file_path) {
        return Some((existing, loc));
    }

    // If not found verbatim, try parsing `:line:col` suffix on the decoded path
    if loc.line.is_none() && loc.anchor.is_none() {
        let (base, suffix_loc) = parse_location_suffix(path_str);
        if base.len() < path_str.len() && !is_rejected_bare_path(base, false) {
            if let Some(existing) = check_existing_candidate(Path::new(base)) {
                return Some((existing, suffix_loc));
            }
        }
    }

    None
}

/// Core resolution result including the exact byte range `(start, end)` within the input
/// slice that actually resolved (excluding stripped CLI prefixes or trailing sentence punctuation).
#[derive(Debug, Clone)]
pub(crate) struct ResolvedWithRange {
    pub target: ResolvedTarget,
    pub start: usize,
    pub end: usize,
}

/// Attempts to resolve a candidate string (which may have outer wrappers, CLI flag prefixes,
/// escaped spaces, `file://` scheme, location suffixes, or trailing punctuation).
pub fn resolve_candidate(raw: &str, ctx: &ResolveContext) -> Option<ResolvedTarget> {
    resolve_candidate_with_range(raw, ctx, None, false).map(|r| r.target)
}

/// Internal resolver that also preserves exact `(start, end)` byte offsets within `raw`
/// and supports an optional pre-extracted line override (e.g. Python `File "...", line 42`).
pub(crate) fn resolve_candidate_with_range(
    raw: &str,
    ctx: &ResolveContext,
    override_line: Option<u32>,
    allow_bare_dotdot: bool,
) -> Option<ResolvedWithRange> {
    if raw.is_empty() || is_passthrough_url(raw) {
        return None;
    }

    let (w_start, w_end) = strip_outer_wrappers(raw);
    let inner = &raw[w_start..w_end];
    if inner.is_empty() || is_passthrough_url(inner) {
        return None;
    }

    // 1. Try resolving `inner` directly (including `file://`, raw, suffix, and trailing punct peeling).
    if let Some(res) = resolve_core(inner, ctx, override_line, allow_bare_dotdot) {
        return Some(ResolvedWithRange {
            target: res.target,
            start: w_start + res.start,
            end: w_start + res.end,
        });
    }

    // 2. Try stripping CLI `--flag=VALUE` / `key=VALUE` prefix
    if let Some(caps) = RE_CLI_ASSIGN.captures(inner) {
        let val = caps.get(1).unwrap();
        if let Some(res) = resolve_core(val.as_str(), ctx, override_line, allow_bare_dotdot) {
            return Some(ResolvedWithRange {
                target: res.target,
                start: w_start + val.start() + res.start,
                end: w_start + val.start() + res.end,
            });
        }
    }

    // 3. Try stripping short CLI flag prefix like `-I../include`, `-L./lib`, `-c~/.config/a`
    if inner.len() >= 3 && inner.starts_with('-') {
        let bytes = inner.as_bytes();
        if bytes[1].is_ascii_alphabetic() {
            let rest = &inner[2..];
            if rest.starts_with('/')
                || rest.starts_with("~/")
                || rest.starts_with("./")
                || rest.starts_with("../")
                || rest == "~"
            {
                if let Some(res) = resolve_core(rest, ctx, override_line, allow_bare_dotdot) {
                    return Some(ResolvedWithRange {
                        target: res.target,
                        start: w_start + 2 + res.start,
                        end: w_start + 2 + res.end,
                    });
                }
            }
        }
    }

    // 4. Try stripping leading unbalanced opener punct (e.g. `(./a.rs,` where `)` wasn't at end)
    let lead_trimmed = inner.trim_start_matches(|c: char| {
        matches!(
            c,
            '(' | '[' | '{' | '<' | '"' | '\'' | '`' | '「' | '『' | '【' | '（' | '《' | '〈'
        )
    });
    if lead_trimmed.len() < inner.len() && !lead_trimmed.is_empty() {
        let offset = inner.len() - lead_trimmed.len();
        if let Some(res) = resolve_core(lead_trimmed, ctx, override_line, allow_bare_dotdot) {
            return Some(ResolvedWithRange {
                target: res.target,
                start: w_start + offset + res.start,
                end: w_start + offset + res.end,
            });
        }
    }

    // 5. Try locating an embedded path starter after leading prose/CJK or colon (e.g. `打开./src/main.rs`, `path:/tmp/a`)
    for starter in ["file://", "~/", "../", "./", "/"] {
        if let Some(idx) = inner.find(starter) {
            if idx > 0 {
                let prev_char = inner[..idx].chars().next_back();
                let boundary_ok = match prev_char {
                    Some(c) => {
                        !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '/' | '.')
                    }
                    None => false,
                };
                if !boundary_ok {
                    continue;
                }
                let sub = &inner[idx..];
                if let Some(res) = resolve_core(sub, ctx, override_line, allow_bare_dotdot) {
                    return Some(ResolvedWithRange {
                        target: res.target,
                        start: w_start + idx + res.start,
                        end: w_start + idx + res.end,
                    });
                }
            }
        }
    }

    None
}

fn resolve_core(
    s: &str,
    ctx: &ResolveContext,
    override_line: Option<u32>,
    allow_bare_dotdot: bool,
) -> Option<ResolvedWithRange> {
    if s.is_empty() || is_passthrough_url(s) {
        return None;
    }

    // Reject pure-dot sequences like `.`, `...`, `....` upfront so peeling never turns `...` into `..`.
    if s.chars().all(|c| c == '.') && !(s == ".." && allow_bare_dotdot) {
        return None;
    }

    // A. `file://` URL
    if let Some((path, mut loc, matched_len)) = try_resolve_file_url(s) {
        if loc.line.is_none() {
            loc.line = override_line;
        }
        let kind = classify_path(&path);
        let display = format_display(&path, ctx, loc.line, loc.column, loc.anchor.as_deref());
        return Some(ResolvedWithRange {
            target: ResolvedTarget {
                raw: s[..matched_len].to_string(),
                path,
                kind,
                line: loc.line,
                column: loc.column,
                anchor: loc.anchor,
                display,
                span_utf16: None,
            },
            start: 0,
            end: matched_len,
        });
    }

    // B. Layered peeling:
    //    Core principle: always test exact raw name first (so real files like `foo.` match verbatim),
    //    then test location/anchor suffix, then peel trailing punctuation one char at a time.
    let mut cur = s;
    let mut peeled = false;
    loop {
        if cur.is_empty() {
            break;
        }

        let effective_allow_dotdot = allow_bare_dotdot && !peeled;

        // B1. Exact match as-is (raw or unescaped shell spaces)
        if let Some(found) = try_resolve_exact_or_unescaped(cur, ctx, effective_allow_dotdot) {
            let loc = LocationSuffix {
                line: override_line,
                column: None,
                anchor: None,
            };
            let kind = classify_path(&found);
            let display = format_display(&found, ctx, loc.line, loc.column, loc.anchor.as_deref());
            return Some(ResolvedWithRange {
                target: ResolvedTarget {
                    raw: cur.to_string(),
                    path: found,
                    kind,
                    line: loc.line,
                    column: loc.column,
                    anchor: loc.anchor,
                    display,
                    span_utf16: None,
                },
                start: 0,
                end: cur.len(),
            });
        }

        // B2. Parse location/anchor suffix and test base path
        let (base, mut loc) = parse_location_suffix(cur);
        if base.len() < cur.len() {
            if let Some(found) = try_resolve_exact_or_unescaped(base, ctx, effective_allow_dotdot) {
                if loc.line.is_none() {
                    loc.line = override_line;
                }
                // Trim trailing punctuation from matched span if anchor or trailing colon had it
                let effective_end = compute_effective_end(cur, &loc);
                let kind = classify_path(&found);
                let display =
                    format_display(&found, ctx, loc.line, loc.column, loc.anchor.as_deref());
                return Some(ResolvedWithRange {
                    target: ResolvedTarget {
                        raw: cur[..effective_end].to_string(),
                        path: found,
                        kind,
                        line: loc.line,
                        column: loc.column,
                        anchor: loc.anchor,
                        display,
                        span_utf16: None,
                    },
                    start: 0,
                    end: effective_end,
                });
            }
        }

        // B3. Peel one trailing punctuation char (or trailing CJK prose char if not after `#`)
        let last = cur.chars().next_back()?;
        if is_trailing_peelable_punct(last) {
            cur = &cur[..cur.len() - last.len_utf8()];
            peeled = true;
            continue;
        }
        // If text glued CJK prose right after an ASCII path/extension (e.g. `./src/main.rs看看` or `./文档/设计方案.md看看`),
        // peel trailing CJK characters only if the final path segment still contains ASCII chars (never peel into a parent dir!).
        if is_cjk_char(last) && !cur.contains('#') {
            let tail_segment = cur.rsplit('/').next().unwrap_or(cur);
            if tail_segment.bytes().any(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b':') {
                cur = &cur[..cur.len() - last.len_utf8()];
                peeled = true;
                continue;
            }
            // Also handle CJK prose following a CJK punctuation delimiter (e.g. `/abs/文档，期间保留了`).
            if let Some(delim_idx) = cur.find(|c: char| matches!(c, '，' | '。' | '、' | '；' | '！' | '？')) {
                if delim_idx > 0 {
                    cur = &cur[..delim_idx];
                    peeled = true;
                    continue;
                }
            }
        }
        break;
    }

    None
}

fn try_resolve_exact_or_unescaped(
    candidate: &str,
    ctx: &ResolveContext,
    allow_bare_dotdot: bool,
) -> Option<PathBuf> {
    if let Some(found) = resolve_existing_fs_path(candidate, ctx, allow_bare_dotdot) {
        return Some(found);
    }
    if let Some(unescaped) = unescape_shell_path(candidate) {
        if let Some(found) = resolve_existing_fs_path(&unescaped, ctx, allow_bare_dotdot) {
            return Some(found);
        }
    }
    None
}

fn compute_effective_end(cur: &str, loc: &LocationSuffix) -> usize {
    if loc.anchor.is_some() {
        let trimmed = trim_anchor_trailing_punct(cur);
        return trimmed.len();
    }
    if cur.ends_with(':') && loc.line.is_some() {
        return cur.len() - 1;
    }
    cur.len()
}

fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x4E00..=0x9FFF
            | 0x3400..=0x4DBF
            | 0xF900..=0xFAFF
            | 0x20000..=0x2A6DF
            | 0x3040..=0x30FF
            | 0xAC00..=0xD7AF
    )
}
