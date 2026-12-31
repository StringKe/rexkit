use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

use super::resolve::{
    is_passthrough_url, parse_location_suffix, resolve_candidate_with_range,
    resolve_missing_candidate_with_range, strip_outer_wrappers, MissingWithRange,
    ResolvedWithRange,
};
use super::utf16::{byte_span_to_utf16_span, utf16_to_byte_offset};
use super::{HitTarget, MissingPathTarget, ResolveContext, ResolvedTarget};

static RE_STANDARD_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b(?:https?|ftp|ftps|ws|wss|ssh)://[^\s<>"'`{}\[\]「」『』【】（）《》〈》，。、；：！？]+|\bmailto:[^\s<>"'`()\[\]{}「」『』【】（）《》〈》，。、；：！？]+"#)
        .expect("valid url regex")
});

static RE_FILE_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)file://[^\s<>"'`{}\[\]「」『』【】（）《》〈》，。、；！？]+"#)
        .expect("valid file url regex")
});

static RE_PYTHON_TRACE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"File\s+["']([^"']+)["']\s*,\s*line\s+(\d+)"#).expect("valid python trace regex")
});

static RE_MD_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"!?\[([^\]]*)\]\(([^)\r\n]+)\)"#).expect("valid markdown link regex")
});

static RE_RUST_ARROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^\s*(?:-->|:::)\s+(.+)$"#).expect("valid rust arrow regex")
});

static RE_MERMAID_OPEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^(\s*(?:[>│]\s*)*(?:(?:[-*+]|\d+\.)\s+)?)(`{3,}|~{3,})\s*mermaid(?:\s+(.*))?$"#)
        .expect("valid mermaid open regex")
});

static RE_MERMAID_TITLE_ATTR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"title\s*=\s*(?:"([^"]+)"|'([^']+)'|(\S+))"#).expect("valid mermaid title regex")
});

#[derive(Debug, Clone)]
struct MermaidBlockSpan {
    code: String,
    title: Option<String>,
    byte_start: usize,
    byte_end: usize,
}

#[derive(Debug, Clone)]
struct PhysicalLine {
    byte_start: usize,
    byte_end: usize, // excludes \r\n or \n
}

#[derive(Debug, Clone)]
struct JoinedLine {
    text: String,
    /// `(joined_start, orig_start, byte_len)` for each physical line segment.
    segments: Vec<(usize, usize, usize)>,
}

impl JoinedLine {
    fn from_physical(orig: &str, lines: &[PhysicalLine]) -> Self {
        let total_len: usize = lines.iter().map(|l| l.byte_end - l.byte_start).sum();
        let mut text = String::with_capacity(total_len);
        let mut segments = Vec::with_capacity(lines.len());
        for l in lines {
            let j_start = text.len();
            let slice = &orig[l.byte_start..l.byte_end];
            if !slice.is_empty() {
                text.push_str(slice);
                segments.push((j_start, l.byte_start, slice.len()));
            }
        }
        Self { text, segments }
    }

    /// Joins physical lines while trimming TUI soft-wrap artifacts:
    /// - Trailing padding whitespace (and matching right-hand box border) on non-last lines
    /// - Leading indentation and optional TUI continuation gutter (`│ `, `> `, `┃ `, `║ `) on non-first lines
    ///
    /// Returns `None` if any continuation line starts with an explicit independent path or list marker
    /// (e.g. `./`, `../`, `~/`, `file://`, `- `) to prevent merging unrelated items across lines.
    fn from_physical_trimmed_wrap(orig: &str, lines: &[PhysicalLine]) -> Option<Self> {
        if lines.len() <= 1 {
            return Some(Self::from_physical(orig, lines));
        }

        let total_len: usize = lines.iter().map(|l| l.byte_end - l.byte_start).sum();
        let mut text = String::with_capacity(total_len);
        let mut segments = Vec::with_capacity(lines.len());

        for (idx, l) in lines.iter().enumerate() {
            let raw_line = &orig[l.byte_start..l.byte_end];
            let mut seg_start = l.byte_start;
            let mut seg_end = l.byte_end;

            if idx > 0 {
                let skip = continuation_prefix_len(raw_line);
                seg_start += skip;
                let cont = &orig[seg_start..seg_end];
                if cont.is_empty() || starts_with_independent_item(cont) {
                    return None;
                }
            }

            if idx + 1 < lines.len() {
                let slice = &orig[seg_start..seg_end];
                let mut trimmed = slice.trim_end_matches([' ', '\t']);
                // If the line is framed by a left box border, also strip a matching right box border.
                if let Some(left_border) = leading_box_border(raw_line) {
                    if let Some(without_right) = trimmed.strip_suffix(left_border) {
                        trimmed = without_right.trim_end_matches([' ', '\t']);
                    }
                }
                seg_end = seg_start + trimmed.len();
                if seg_end <= seg_start {
                    return None;
                }
            }

            let slice = &orig[seg_start..seg_end];
            if !slice.is_empty() {
                let j_start = text.len();
                text.push_str(slice);
                segments.push((j_start, seg_start, slice.len()));
            }
        }

        Some(Self { text, segments })
    }

    fn orig_to_joined(&self, orig_byte: usize) -> Option<usize> {
        for &(j_start, o_start, len) in &self.segments {
            if orig_byte >= o_start && orig_byte < o_start + len {
                return Some(j_start + (orig_byte - o_start));
            }
        }
        None
    }

    fn joined_span_to_orig(&self, j_start: usize, j_end: usize) -> (usize, usize) {
        let orig_start = self.joined_pos_to_orig_start(j_start);
        let orig_end = self.joined_pos_to_orig_end(j_end);
        (orig_start, orig_end.max(orig_start))
    }

    fn joined_pos_to_orig_start(&self, j_pos: usize) -> usize {
        for &(j_start, o_start, len) in &self.segments {
            if j_pos >= j_start && j_pos < j_start + len {
                return o_start + (j_pos - j_start);
            }
        }
        if let Some(&(j_start, o_start, len)) = self.segments.last() {
            if j_pos >= j_start {
                return o_start + len;
            }
        }
        self.segments.first().map(|s| s.1).unwrap_or(0)
    }

    fn joined_pos_to_orig_end(&self, j_pos: usize) -> usize {
        if j_pos == 0 {
            return self.segments.first().map(|s| s.1).unwrap_or(0);
        }
        for &(j_start, o_start, len) in &self.segments {
            if j_pos > j_start && j_pos <= j_start + len {
                return o_start + (j_pos - j_start);
            }
        }
        if let Some(&(_, o_start, len)) = self.segments.last() {
            return o_start + len;
        }
        0
    }
}

fn leading_box_border(line: &str) -> Option<char> {
    let ch = line.trim_start_matches([' ', '\t']).chars().next()?;
    matches!(ch, '│' | '┃' | '║').then_some(ch)
}

fn continuation_prefix_len(s: &str) -> usize {
    let mut rest = s;
    loop {
        let after_ws = rest.trim_start_matches([' ', '\t']);
        if let Some(after_gutter) = after_ws
            .strip_prefix('│')
            .or_else(|| after_ws.strip_prefix('>'))
            .or_else(|| after_ws.strip_prefix('┃'))
            .or_else(|| after_ws.strip_prefix('║'))
        {
            rest = after_gutter;
            continue;
        }
        rest = after_ws;
        break;
    }
    s.len() - rest.len()
}

fn starts_with_independent_item(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    if s.starts_with("./")
        || s.starts_with("../")
        || s.starts_with("~/")
        || lower.starts_with("file://")
        || lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with("ssh://")
    {
        return true;
    }
    // Markdown bullet / numbered list item marker (e.g. `- ./b.md`, `* foo`, `1. bar`)
    if s.starts_with("- ") || s.starts_with("* ") || s.starts_with("+ ") {
        return true;
    }
    let digits = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0 {
        let rest = &s[digits..];
        if rest.starts_with(". ") || rest.starts_with(") ") {
            return true;
        }
    }
    false
}

fn hit_touches_line_boundary(text: &str, phys_lines: &[PhysicalLine], hit: &HitTarget) -> bool {
    let (u16_start, u16_len) = match hit {
        HitTarget::Path(target) => match target.span_utf16 {
            Some(span) => span,
            None => return false,
        },
        HitTarget::MissingPath(missing) => missing.span_utf16,
        _ => return false,
    };
    if u16_len == 0 || phys_lines.len() <= 1 {
        return false;
    }

    let orig_start = utf16_to_byte_offset(text, u16_start);
    let orig_end = utf16_to_byte_offset(text, u16_start + u16_len);
    let start_line = find_line_for_byte(phys_lines, orig_start);
    let end_probe = orig_end.saturating_sub(1).max(orig_start);
    let end_line = find_line_for_byte(phys_lines, end_probe);

    let touches_start = if start_line > 0 {
        let line_start = phys_lines[start_line].byte_start;
        let prefix = &text[line_start..orig_start.max(line_start)];
        continuation_prefix_len(prefix) == prefix.len()
    } else {
        false
    };

    let touches_end = if end_line + 1 < phys_lines.len() {
        let line_end = phys_lines[end_line].byte_end;
        let suffix = &text[orig_end.min(line_end)..line_end];
        let trimmed = suffix.trim_end_matches([' ', '\t']);
        let trimmed = if let Some(border) = leading_box_border(&text[phys_lines[end_line].byte_start..line_end]) {
            trimmed
                .strip_suffix(border)
                .map(|s| s.trim_end_matches([' ', '\t']))
                .unwrap_or(trimmed)
        } else {
            trimmed
        };
        // Either nothing remains after the match on this line, or only glued non-whitespace chars
        // (e.g. a trailing CJK segment peeled during single-line resolution).
        trimmed.is_empty() || !trimmed.chars().any(char::is_whitespace)
    } else {
        false
    };

    touches_start || touches_end
}

fn is_strictly_better_path_hit(cand: &ResolvedTarget, best: &ResolvedTarget) -> bool {
    let cand_depth = cand.path.components().count();
    let best_depth = best.path.components().count();
    let cand_path_len = cand.path.as_os_str().len();
    let best_path_len = best.path.as_os_str().len();

    if cand_depth > best_depth && cand.raw.len() > best.raw.len() {
        return true;
    }
    if cand_path_len > best_path_len && cand.raw.len() > best.raw.len() {
        return true;
    }
    if cand.path == best.path && cand.raw.len() > best.raw.len() {
        let cand_has_loc = cand.line.is_some() || cand.column.is_some() || cand.anchor.is_some();
        let best_has_loc = best.line.is_some() || best.column.is_some() || best.anchor.is_some();
        if cand_has_loc && (!best_has_loc || (cand.column.is_some() && best.column.is_none())) {
            return true;
        }
    }
    false
}

fn is_strictly_better_missing_hit(cand: &MissingPathTarget, best: &MissingPathTarget) -> bool {
    let cand_depth = cand.candidate_path.components().count();
    let best_depth = best.candidate_path.components().count();
    let cand_path_len = cand.candidate_path.as_os_str().len();
    let best_path_len = best.candidate_path.as_os_str().len();

    if cand_depth > best_depth && cand.raw.len() > best.raw.len() {
        return true;
    }
    if cand_path_len > best_path_len && cand.raw.len() > best.raw.len() {
        return true;
    }
    cand.raw.len() > best.raw.len()
}

fn pick_better_hit(current: Option<HitTarget>, candidate: HitTarget) -> Option<HitTarget> {
    match (current, candidate) {
        (None, cand) => Some(cand),
        (Some(HitTarget::Path(best)), HitTarget::Path(cand)) => {
            if is_strictly_better_path_hit(&cand, &best) {
                Some(HitTarget::Path(cand))
            } else {
                Some(HitTarget::Path(best))
            }
        }
        (Some(HitTarget::MissingPath(best)), HitTarget::MissingPath(cand)) => {
            if is_strictly_better_missing_hit(&cand, &best) {
                Some(HitTarget::MissingPath(cand))
            } else {
                Some(HitTarget::MissingPath(best))
            }
        }
        (Some(best), _) => Some(best),
    }
}

/// Detects a path, Mermaid block, or passthrough URL at the given UTF-16 cursor offset.
///
/// Supports terminal soft-wrap rejoining (using `columns` when known, and heuristic neighbor-line
/// joining with optional TUI continuation-indent trimming), CJK/Emoji UTF-16 conversion,
/// quoted/escaped-space paths, Markdown links, Python/Rust diagnostics, and Mermaid fenced blocks.
pub fn detect_at_utf16(
    text: &str,
    utf16_offset: usize,
    columns: Option<usize>,
    ctx: &ResolveContext,
    detect_mermaid: bool,
) -> Option<HitTarget> {
    if text.is_empty() {
        return None;
    }

    let cursor_byte = utf16_to_byte_offset(text, utf16_offset);

    // 1. Check Mermaid fenced code blocks if enabled
    if detect_mermaid {
        for block in find_mermaid_blocks(text) {
            if cursor_byte >= block.byte_start && cursor_byte <= block.byte_end {
                let span_utf16 = byte_span_to_utf16_span(text, block.byte_start, block.byte_end);
                return Some(HitTarget::Mermaid {
                    code: block.code,
                    title: block.title,
                    span_utf16,
                });
            }
        }
    }

    let phys_lines = split_physical_lines(text);
    if phys_lines.is_empty() {
        return None;
    }
    let line_idx = find_line_for_byte(&phys_lines, cursor_byte);

    let mut best_hit: Option<HitTarget> = None;

    // 2. If `columns` is provided, build soft-wrapped logical line around `line_idx`.
    if let Some(cols) = columns.filter(|&c| c > 0) {
        let (group_start, group_end) = soft_wrap_group(text, &phys_lines, line_idx, cols);
        let joined = JoinedLine::from_physical(text, &phys_lines[group_start..=group_end]);
        if let Some(j_cursor) = joined.orig_to_joined(cursor_byte) {
            if let Some(hit) = detect_on_joined_line(text, &joined, j_cursor, ctx) {
                if matches!(hit, HitTarget::PassthroughUrl(_)) {
                    return Some(hit);
                }
                best_hit = pick_better_hit(best_hit, hit);
                if let Some(ref current) = best_hit {
                    if !hit_touches_line_boundary(text, &phys_lines, current) {
                        return best_hit;
                    }
                }
            }
        }
    }

    // 3. Try the current physical line directly.
    if best_hit.is_none() {
        let single = JoinedLine::from_physical(text, &phys_lines[line_idx..=line_idx]);
        if let Some(j_cursor) = single.orig_to_joined(cursor_byte) {
            if let Some(hit) = detect_on_joined_line(text, &single, j_cursor, ctx) {
                if matches!(hit, HitTarget::PassthroughUrl(_)) {
                    return Some(hit);
                }
                best_hit = pick_better_hit(best_hit, hit);
                if let Some(ref current) = best_hit {
                    if !hit_touches_line_boundary(text, &phys_lines, current) {
                        return best_hit;
                    }
                }
            }
        }
    }

    // 4. Heuristic cross-line joining (up to 3 lines):
    //    Runs when single-line failed OR when single-line matched a boundary token (e.g. a parent
    //    directory at line end) that may be a truncated prefix of a deeper wrapped path.
    //    Tries raw join first, then continuation-trimmed join (strips trailing padding & TUI margins).
    let mut candidate_ranges: Vec<(usize, usize)> = Vec::new();
    if line_idx > 0 && line_idx + 1 < phys_lines.len() {
        candidate_ranges.push((line_idx - 1, line_idx + 1));
    }
    if line_idx + 2 < phys_lines.len() {
        candidate_ranges.push((line_idx, line_idx + 2));
    }
    if line_idx >= 2 {
        candidate_ranges.push((line_idx - 2, line_idx));
    }
    if line_idx + 1 < phys_lines.len() {
        candidate_ranges.push((line_idx, line_idx + 1));
    }
    if line_idx > 0 {
        candidate_ranges.push((line_idx - 1, line_idx));
    }

    for (start_l, end_l) in candidate_ranges {
        // Only join adjacent lines if none of the lines in the span is blank.
        if (start_l..=end_l).any(|i| {
            let s = &text[phys_lines[i].byte_start..phys_lines[i].byte_end];
            s.trim().is_empty()
        }) {
            continue;
        }

        // 4a. Raw join
        let raw_joined = JoinedLine::from_physical(text, &phys_lines[start_l..=end_l]);
        if let Some(j_cursor) = raw_joined.orig_to_joined(cursor_byte) {
            if let Some(hit @ HitTarget::Path(_)) =
                detect_on_joined_line(text, &raw_joined, j_cursor, ctx)
            {
                best_hit = pick_better_hit(best_hit, hit);
            }
        }

        // 4b. Trimmed-wrap join (handles TUI continuation indent / `│ ` / `> ` margins / trailing padding)
        if let Some(trim_joined) =
            JoinedLine::from_physical_trimmed_wrap(text, &phys_lines[start_l..=end_l])
        {
            if let Some(j_cursor) = trim_joined.orig_to_joined(cursor_byte) {
                if let Some(hit @ HitTarget::Path(_)) =
                    detect_on_joined_line(text, &trim_joined, j_cursor, ctx)
                {
                    best_hit = pick_better_hit(best_hit, hit);
                }
            }
        }
    }

    best_hit
}

/// Detects an existing path, Mermaid block, passthrough URL, or (only when none of those match)
/// a high-confidence non-existent local filesystem path (`HitTarget::MissingPath`) at `utf16_offset`.
///
/// Reuses the exact same soft-wrap, continuation-trimmed cross-line joining, and token extraction
/// rules as `detect_at_utf16` while strictly rejecting prose, slash commands, bare domains,
/// dates, fractions, and generic two-word slashes.
pub fn detect_at_utf16_with_missing(
    text: &str,
    utf16_offset: usize,
    columns: Option<usize>,
    ctx: &ResolveContext,
    detect_mermaid: bool,
) -> Option<HitTarget> {
    if let Some(hit) = detect_at_utf16(text, utf16_offset, columns, ctx, detect_mermaid) {
        return Some(hit);
    }
    if text.is_empty() {
        return None;
    }

    let cursor_byte = utf16_to_byte_offset(text, utf16_offset);
    let phys_lines = split_physical_lines(text);
    if phys_lines.is_empty() {
        return None;
    }
    let line_idx = find_line_for_byte(&phys_lines, cursor_byte);

    let mut best_missing: Option<HitTarget> = None;

    // 1. Exact column soft-wrap group
    if let Some(cols) = columns.filter(|&c| c > 0) {
        let (group_start, group_end) = soft_wrap_group(text, &phys_lines, line_idx, cols);
        let joined = JoinedLine::from_physical(text, &phys_lines[group_start..=group_end]);
        if let Some(j_cursor) = joined.orig_to_joined(cursor_byte) {
            if let Some(hit) = detect_missing_on_joined_line(text, &joined, j_cursor, ctx) {
                best_missing = pick_better_hit(best_missing, hit);
                if let Some(ref current) = best_missing {
                    if !hit_touches_line_boundary(text, &phys_lines, current) {
                        return best_missing;
                    }
                }
            }
        }
    }

    // 2. Single physical line
    if best_missing.is_none() {
        let single = JoinedLine::from_physical(text, &phys_lines[line_idx..=line_idx]);
        if let Some(j_cursor) = single.orig_to_joined(cursor_byte) {
            if let Some(hit) = detect_missing_on_joined_line(text, &single, j_cursor, ctx) {
                best_missing = pick_better_hit(best_missing, hit);
                if let Some(ref current) = best_missing {
                    if !hit_touches_line_boundary(text, &phys_lines, current) {
                        return best_missing;
                    }
                }
            }
        }
    }

    // 3. Heuristic cross-line joining (up to 3 lines), trying raw join then continuation-trimmed join
    let mut candidate_ranges: Vec<(usize, usize)> = Vec::new();
    if line_idx > 0 && line_idx + 1 < phys_lines.len() {
        candidate_ranges.push((line_idx - 1, line_idx + 1));
    }
    if line_idx + 2 < phys_lines.len() {
        candidate_ranges.push((line_idx, line_idx + 2));
    }
    if line_idx >= 2 {
        candidate_ranges.push((line_idx - 2, line_idx));
    }
    if line_idx + 1 < phys_lines.len() {
        candidate_ranges.push((line_idx, line_idx + 1));
    }
    if line_idx > 0 {
        candidate_ranges.push((line_idx - 1, line_idx));
    }

    for (start_l, end_l) in candidate_ranges {
        if (start_l..=end_l).any(|i| {
            let s = &text[phys_lines[i].byte_start..phys_lines[i].byte_end];
            s.trim().is_empty()
        }) {
            continue;
        }

        let raw_joined = JoinedLine::from_physical(text, &phys_lines[start_l..=end_l]);
        if let Some(j_cursor) = raw_joined.orig_to_joined(cursor_byte) {
            if let Some(hit) = detect_missing_on_joined_line(text, &raw_joined, j_cursor, ctx) {
                best_missing = pick_better_hit(best_missing, hit);
            }
        }

        if let Some(trim_joined) =
            JoinedLine::from_physical_trimmed_wrap(text, &phys_lines[start_l..=end_l])
        {
            if let Some(j_cursor) = trim_joined.orig_to_joined(cursor_byte) {
                if let Some(hit) = detect_missing_on_joined_line(text, &trim_joined, j_cursor, ctx)
                {
                    best_missing = pick_better_hit(best_missing, hit);
                }
            }
        }
    }

    best_missing
}

/// Directly parses a single user/CLI input string (path, line/col, anchor, `file://`,
/// Python/Rust diagnostic line, Markdown link, or passthrough URL).
pub fn resolve_input(raw: &str, ctx: &ResolveContext) -> Option<HitTarget> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if is_passthrough_url(trimmed) {
        return Some(HitTarget::PassthroughUrl(trimmed.to_string()));
    }

    // Python `File "/a/b.py", line 42`
    if let Some(caps) = RE_PYTHON_TRACE.captures(trimmed) {
        let p = caps.get(1).unwrap().as_str();
        let line = caps.get(2).and_then(|m| m.as_str().parse::<u32>().ok());
        if let Some(res) = resolve_candidate_with_range(p, ctx, line, true) {
            return Some(HitTarget::Path(res.target));
        }
    }

    // Rust `--> src/main.rs:42:13`
    if let Some(caps) = RE_RUST_ARROW.captures(trimmed) {
        let rest = caps.get(1).unwrap().as_str().trim();
        if let Some(res) = resolve_candidate_with_range(rest, ctx, None, true) {
            return Some(HitTarget::Path(res.target));
        }
    }

    // Markdown link `[text](target)` or `![alt](target)`
    if let Some(caps) = RE_MD_LINK.captures(trimmed) {
        let full = caps.get(0).unwrap();
        if full.start() == 0 && full.end() == trimmed.len() {
            let target_raw = extract_md_link_target(caps.get(2).unwrap().as_str());
            if is_passthrough_url(target_raw) {
                return Some(HitTarget::PassthroughUrl(target_raw.to_string()));
            }
            if let Some(res) = resolve_candidate_with_range(target_raw, ctx, None, true) {
                return Some(HitTarget::Path(res.target));
            }
        }
    }

    // Standard path resolution (allow bare `..` for direct CLI input)
    resolve_candidate_with_range(trimmed, ctx, None, true).map(|r| HitTarget::Path(r.target))
}

/// Resolves a direct CLI/MCP input that is a non-existent absolute path (e.g. an SSH remote
/// path). Relative missing paths are left to the existing `resolve_input` contract.
pub fn resolve_missing_absolute_input(
    raw: &str,
    ctx: &ResolveContext,
) -> Option<MissingPathTarget> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (base_raw, _) = parse_location_suffix(trimmed);
    let base = base_raw.trim();
    if !base.starts_with('/') || base.starts_with("//") {
        return None;
    }
    resolve_missing_candidate_with_range(trimmed, ctx).map(|r| r.target)
}

/// Scans an entire terminal buffer and returns all valid, deduplicated resolved paths
/// in order of first appearance.
pub fn scan_paths(text: &str, ctx: &ResolveContext) -> Vec<ResolvedTarget> {
    let mut results: Vec<ResolvedTarget> = Vec::new();
    let mut seen: HashSet<(std::path::PathBuf, Option<u32>, Option<u32>, Option<String>)> =
        HashSet::new();

    let mut push_target = |mut target: ResolvedTarget, orig_start: usize, orig_end: usize| {
        let key = (
            target.path.clone(),
            target.line,
            target.column,
            target.anchor.clone(),
        );
        if seen.insert(key) {
            target.span_utf16 = Some(byte_span_to_utf16_span(text, orig_start, orig_end));
            results.push(target);
        }
    };

    for phys in split_physical_lines(text) {
        let line = &text[phys.byte_start..phys.byte_end];
        if line.trim().is_empty() {
            continue;
        }

        // Track byte ranges already consumed by structured extractors (Python / MD / URLs / quotes)
        let mut consumed: Vec<(usize, usize)> = Vec::new();

        // 1. Skip standard URLs so we don't try resolving URL path fragments as local paths
        for m in RE_STANDARD_URL.find_iter(line) {
            let (s, e) = trim_url_match(line, m.start(), m.end());
            consumed.push((s, e));
        }

        // 2. Python `File "...", line N`
        for caps in RE_PYTHON_TRACE.captures_iter(line) {
            let full = caps.get(0).unwrap();
            let p_match = caps.get(1).unwrap();
            let line_num = caps.get(2).and_then(|m| m.as_str().parse::<u32>().ok());
            if let Some(res) = resolve_candidate_with_range(p_match.as_str(), ctx, line_num, false)
            {
                let o_start = phys.byte_start + p_match.start() + res.start;
                let o_end = phys.byte_start + p_match.start() + res.end;
                push_target(res.target, o_start, o_end);
                consumed.push((full.start(), full.end()));
            }
        }

        // 3. Markdown links `!?[...](target)`
        for caps in RE_MD_LINK.captures_iter(line) {
            let t_match = caps.get(2).unwrap();
            let target_raw = extract_md_link_target(t_match.as_str());
            if is_passthrough_url(target_raw) {
                consumed.push((t_match.start(), t_match.end()));
                continue;
            }
            if let Some(res) = resolve_candidate_with_range(target_raw, ctx, None, false) {
                let inner_offset = t_match.as_str().find(target_raw).unwrap_or(0);
                let o_start = phys.byte_start + t_match.start() + inner_offset + res.start;
                let o_end = phys.byte_start + t_match.start() + inner_offset + res.end;
                push_target(res.target, o_start, o_end);
                consumed.push((t_match.start(), t_match.end()));
            }
        }

        // 4. `file://` URLs
        for m in RE_FILE_URL.find_iter(line) {
            if overlaps_any(&consumed, m.start(), m.end()) {
                continue;
            }
            if let Some(res) = resolve_candidate_with_range(m.as_str(), ctx, None, false) {
                let o_start = phys.byte_start + m.start() + res.start;
                let o_end = phys.byte_start + m.start() + res.end;
                push_target(res.target, o_start, o_end);
                consumed.push((m.start(), m.start() + res.end));
            }
        }

        // 5. Quoted spans (handles paths containing spaces)
        for (q_start, q_end) in find_quoted_spans(line) {
            if overlaps_any(&consumed, q_start, q_end) {
                continue;
            }
            let slice = &line[q_start..q_end];
            if let Some(res) = resolve_candidate_with_range(slice, ctx, None, false) {
                let o_start = phys.byte_start + q_start + res.start;
                let o_end = phys.byte_start + q_start + res.end;
                push_target(res.target, o_start, o_end);
                consumed.push((q_start, q_end));
            }
        }

        // 6. Escaped-space tokens
        for (e_start, e_end) in find_escaped_space_tokens(line) {
            if overlaps_any(&consumed, e_start, e_end) {
                continue;
            }
            let slice = &line[e_start..e_end];
            if let Some(res) = resolve_candidate_with_range(slice, ctx, None, false) {
                let o_start = phys.byte_start + e_start + res.start;
                let o_end = phys.byte_start + e_start + res.end;
                push_target(res.target, o_start, o_end);
                consumed.push((e_start, e_end));
            }
        }

        // 7. General delimiter-split tokens
        for (t_start, t_end) in tokenize_line(line) {
            if overlaps_any(&consumed, t_start, t_end) {
                continue;
            }
            let tok = &line[t_start..t_end];
            if !is_scan_worthy_token(tok) {
                continue;
            }
            if let Some(res) = resolve_candidate_with_range(tok, ctx, None, false) {
                let o_start = phys.byte_start + t_start + res.start;
                let o_end = phys.byte_start + t_start + res.end;
                push_target(res.target, o_start, o_end);
            }
        }
    }

    results
}

/// Extracts all fenced `mermaid` code blocks from `text` (supporting list/blockquote indentation).
pub fn extract_mermaid_blocks(text: &str) -> Vec<String> {
    find_mermaid_blocks(text)
        .into_iter()
        .map(|b| b.code)
        .collect()
}

fn find_mermaid_blocks(text: &str) -> Vec<MermaidBlockSpan> {
    let lines = split_physical_lines(text);
    let mut blocks = Vec::new();
    let mut i = 0usize;

    while i < lines.len() {
        let line_str = &text[lines[i].byte_start..lines[i].byte_end];
        if let Some(caps) = RE_MERMAID_OPEN.captures(line_str) {
            let prefix = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let fence = caps.get(2).unwrap().as_str();
            let info_rest = caps.get(3).map(|m| m.as_str().trim()).unwrap_or("");
            let fence_char = fence.chars().next().unwrap();
            let fence_len = fence.len();
            let quote_depth = prefix.chars().filter(|&c| c == '>' || c == '│').count();

            let mut j = i + 1;
            let mut closed = false;
            while j < lines.len() {
                let cur_line = &text[lines[j].byte_start..lines[j].byte_end];
                let stripped = strip_quote_prefix(cur_line, quote_depth).trim();
                if stripped.len() >= fence_len
                    && stripped.chars().all(|c| c == fence_char)
                {
                    closed = true;
                    break;
                }
                j += 1;
            }

            if closed {
                let raw_inner: Vec<String> = ((i + 1)..j)
                    .map(|k| {
                        let raw_l = &text[lines[k].byte_start..lines[k].byte_end];
                        strip_quote_prefix(raw_l, quote_depth).to_string()
                    })
                    .collect();
                let code = dedent_lines(&raw_inner);
                let title = extract_mermaid_title(info_rest, &code);
                blocks.push(MermaidBlockSpan {
                    code,
                    title,
                    byte_start: lines[i].byte_start,
                    byte_end: lines[j].byte_end,
                });
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }

    blocks
}

fn strip_quote_prefix(line: &str, quote_depth: usize) -> &str {
    if quote_depth == 0 {
        return line;
    }
    let mut rest = line;
    for _ in 0..quote_depth {
        let trimmed = rest.trim_start_matches([' ', '\t']);
        if let Some(after) = trimmed.strip_prefix('>').or_else(|| trimmed.strip_prefix('│')) {
            rest = after.strip_prefix(' ').unwrap_or(after);
        } else {
            break;
        }
    }
    rest
}

fn dedent_lines(lines: &[String]) -> String {
    let min_indent = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start_matches([' ', '\t']).len())
        .min()
        .unwrap_or(0);

    let dedented: Vec<&str> = lines
        .iter()
        .map(|l| {
            if l.trim().is_empty() {
                ""
            } else {
                &l[min_indent.min(l.len())..]
            }
        })
        .collect();

    dedented.join("\n").trim_matches('\n').to_string()
}

fn extract_mermaid_title(info_rest: &str, code: &str) -> Option<String> {
    if !info_rest.is_empty() {
        if let Some(caps) = RE_MERMAID_TITLE_ATTR.captures(info_rest) {
            let t = caps
                .get(1)
                .or_else(|| caps.get(2))
                .or_else(|| caps.get(3))
                .map(|m| m.as_str().trim())
                .unwrap_or("");
            if !t.is_empty() {
                return Some(t.to_string());
            }
        } else {
            return Some(info_rest.to_string());
        }
    }

    // Check Mermaid YAML frontmatter:
    // ---
    // title: My Diagram
    // ---
    let mut code_lines = code.lines();
    if code_lines.next().map(str::trim) == Some("---") {
        for l in code_lines {
            let t = l.trim();
            if t == "---" {
                break;
            }
            if let Some(rest) = t.strip_prefix("title:") {
                let title = rest.trim().trim_matches('"').trim_matches('\'').trim();
                if !title.is_empty() {
                    return Some(title.to_string());
                }
            }
        }
    }

    None
}

fn detect_on_joined_line(
    orig_text: &str,
    joined: &JoinedLine,
    j_cursor: usize,
    ctx: &ResolveContext,
) -> Option<HitTarget> {
    let line = &joined.text;
    if line.is_empty() {
        return None;
    }

    // 1. Standard passthrough URLs (`http(s)://`, `mailto:`, `ssh://`, etc.)
    for m in RE_STANDARD_URL.find_iter(line) {
        let (s, e) = trim_url_match(line, m.start(), m.end());
        if cursor_in_span(j_cursor, s, e) {
            return Some(HitTarget::PassthroughUrl(line[s..e].to_string()));
        }
    }

    // 2. Python traceback: `File "/a/b.py", line 42`
    for caps in RE_PYTHON_TRACE.captures_iter(line) {
        let full = caps.get(0).unwrap();
        if cursor_in_span(j_cursor, full.start(), full.end()) {
            let p_match = caps.get(1).unwrap();
            let line_num = caps.get(2).and_then(|m| m.as_str().parse::<u32>().ok());
            if let Some(res) = resolve_candidate_with_range(p_match.as_str(), ctx, line_num, false)
            {
                let j_s = p_match.start() + res.start;
                let j_e = p_match.start() + res.end;
                return Some(finalize_path_hit(orig_text, joined, res, j_s, j_e));
            }
        }
    }

    // 3. Markdown links & images: `[text](target)` / `![alt](target)`
    for caps in RE_MD_LINK.captures_iter(line) {
        let full = caps.get(0).unwrap();
        if cursor_in_span(j_cursor, full.start(), full.end()) {
            let t_match = caps.get(2).unwrap();
            let target_raw = extract_md_link_target(t_match.as_str());
            if is_passthrough_url(target_raw) {
                return Some(HitTarget::PassthroughUrl(target_raw.to_string()));
            }
            if let Some(res) = resolve_candidate_with_range(target_raw, ctx, None, false) {
                let inner_offset = t_match.as_str().find(target_raw).unwrap_or(0);
                let (j_s, j_e) = if cursor_in_span(j_cursor, t_match.start(), t_match.end()) {
                    (
                        t_match.start() + inner_offset + res.start,
                        t_match.start() + inner_offset + res.end,
                    )
                } else {
                    (full.start(), full.end())
                };
                return Some(finalize_path_hit(orig_text, joined, res, j_s, j_e));
            }
        }
    }

    // 4. `file://` URLs
    for m in RE_FILE_URL.find_iter(line) {
        if cursor_in_span(j_cursor, m.start(), m.end()) {
            if let Some(res) = resolve_candidate_with_range(m.as_str(), ctx, None, false) {
                let j_s = m.start() + res.start;
                let j_e = m.start() + res.end;
                if cursor_in_span(j_cursor, j_s, j_e) {
                    return Some(finalize_path_hit(orig_text, joined, res, j_s, j_e));
                }
            }
        }
    }

    // 5. Quoted spans (supports spaces inside quotes, plus optional `:line:col` after closing quote)
    for (q_start, q_end) in find_quoted_spans(line) {
        // Check if `:line:col` follows immediately after the closing quote
        let ext_end = extend_with_trailing_location(line, q_end);
        if cursor_in_span(j_cursor, q_start, ext_end) {
            if ext_end > q_end {
                let (inner_s, inner_e) = strip_outer_wrappers(&line[q_start..q_end]);
                let combined = format!(
                    "{}{}",
                    &line[q_start + inner_s..q_start + inner_e],
                    &line[q_end..ext_end]
                );
                if let Some(res) = resolve_candidate_with_range(&combined, ctx, None, false) {
                    return Some(finalize_path_hit(orig_text, joined, res, q_start, ext_end));
                }
            }
            let slice = &line[q_start..q_end];
            if let Some(res) = resolve_candidate_with_range(slice, ctx, None, false) {
                let j_s = q_start + res.start;
                let j_e = q_start + res.end;
                return Some(finalize_path_hit(orig_text, joined, res, j_s, j_e));
            }
        }
    }

    // 6. Escaped-space tokens (`./my\ dir/a\ b.txt`)
    for (e_start, e_end) in find_escaped_space_tokens(line) {
        if cursor_in_span(j_cursor, e_start, e_end) {
            let slice = &line[e_start..e_end];
            if let Some(res) = resolve_candidate_with_range(slice, ctx, None, false) {
                let j_s = e_start + res.start;
                let j_e = e_start + res.end;
                if cursor_in_span(j_cursor, j_s, j_e) {
                    return Some(finalize_path_hit(orig_text, joined, res, j_s, j_e));
                }
            }
        }
    }

    // 7. General token at cursor
    for (t_start, t_end) in tokenize_line(line) {
        if cursor_in_span(j_cursor, t_start, t_end) {
            let tok = &line[t_start..t_end];
            // Avoid hijacking single-letter bare prose tokens (e.g. `A`, `I`, `a`) in free text,
            // while still allowing `~` and explicitly prefixed paths like `./a`.
            let (ws, we) = strip_outer_wrappers(tok);
            let bare = &tok[ws..we];
            if bare.len() == 1 && bare.as_bytes()[0].is_ascii_alphanumeric() {
                break;
            }
            if let Some(res) = resolve_candidate_with_range(tok, ctx, None, false) {
                let j_s = t_start + res.start;
                let j_e = t_start + res.end;
                // Accept if cursor is within the resolved path span (or on its CLI flag prefix)
                let is_cli_flag_token = tok.contains('=')
                    || (tok.starts_with('-') && tok.len() >= 3 && tok.as_bytes()[1].is_ascii_alphabetic());
                if cursor_in_span(j_cursor, j_s, j_e) || is_cli_flag_token {
                    return Some(finalize_path_hit(orig_text, joined, res, j_s, j_e));
                }
            }
            break;
        }
    }

    None
}

fn finalize_path_hit(
    orig_text: &str,
    joined: &JoinedLine,
    mut res: ResolvedWithRange,
    j_start: usize,
    j_end: usize,
) -> HitTarget {
    let (orig_start, orig_end) = joined.joined_span_to_orig(j_start, j_end);
    res.target.span_utf16 = Some(byte_span_to_utf16_span(orig_text, orig_start, orig_end));
    HitTarget::Path(res.target)
}

fn finalize_missing_hit(
    orig_text: &str,
    joined: &JoinedLine,
    mut res: MissingWithRange,
    j_start: usize,
    j_end: usize,
) -> HitTarget {
    let (orig_start, orig_end) = joined.joined_span_to_orig(j_start, j_end);
    res.target.span_utf16 = byte_span_to_utf16_span(orig_text, orig_start, orig_end);
    HitTarget::MissingPath(res.target)
}

fn detect_missing_on_joined_line(
    orig_text: &str,
    joined: &JoinedLine,
    j_cursor: usize,
    ctx: &ResolveContext,
) -> Option<HitTarget> {
    let line = &joined.text;
    if line.is_empty() {
        return None;
    }

    // Never treat a standard passthrough URL as a missing local path.
    for m in RE_STANDARD_URL.find_iter(line) {
        let (s, e) = trim_url_match(line, m.start(), m.end());
        if cursor_in_span(j_cursor, s, e) {
            return None;
        }
    }

    // 1. Markdown links & images: `[text](target)` / `![alt](target)`
    for caps in RE_MD_LINK.captures_iter(line) {
        let full = caps.get(0).unwrap();
        if cursor_in_span(j_cursor, full.start(), full.end()) {
            let t_match = caps.get(2).unwrap();
            let target_raw = extract_md_link_target(t_match.as_str());
            if is_passthrough_url(target_raw) {
                return None;
            }
            if let Some(res) = resolve_missing_candidate_with_range(target_raw, ctx) {
                let inner_offset = t_match.as_str().find(target_raw).unwrap_or(0);
                let (j_s, j_e) = if cursor_in_span(j_cursor, t_match.start(), t_match.end()) {
                    (
                        t_match.start() + inner_offset + res.start,
                        t_match.start() + inner_offset + res.end,
                    )
                } else {
                    (full.start(), full.end())
                };
                return Some(finalize_missing_hit(orig_text, joined, res, j_s, j_e));
            }
        }
    }

    // 2. `file://` URLs
    for m in RE_FILE_URL.find_iter(line) {
        if cursor_in_span(j_cursor, m.start(), m.end()) {
            if let Some(res) = resolve_missing_candidate_with_range(m.as_str(), ctx) {
                let j_s = m.start() + res.start;
                let j_e = m.start() + res.end;
                if cursor_in_span(j_cursor, j_s, j_e) {
                    return Some(finalize_missing_hit(orig_text, joined, res, j_s, j_e));
                }
            }
        }
    }

    // 3. Quoted spans
    for (q_start, q_end) in find_quoted_spans(line) {
        let ext_end = extend_with_trailing_location(line, q_end);
        if cursor_in_span(j_cursor, q_start, ext_end) {
            if ext_end > q_end {
                let (inner_s, inner_e) = strip_outer_wrappers(&line[q_start..q_end]);
                let combined = format!(
                    "{}{}",
                    &line[q_start + inner_s..q_start + inner_e],
                    &line[q_end..ext_end]
                );
                if let Some(res) = resolve_missing_candidate_with_range(&combined, ctx) {
                    return Some(finalize_missing_hit(orig_text, joined, res, q_start, ext_end));
                }
            }
            let slice = &line[q_start..q_end];
            if let Some(res) = resolve_missing_candidate_with_range(slice, ctx) {
                let j_s = q_start + res.start;
                let j_e = q_start + res.end;
                return Some(finalize_missing_hit(orig_text, joined, res, j_s, j_e));
            }
        }
    }

    // 4. Escaped-space tokens
    for (e_start, e_end) in find_escaped_space_tokens(line) {
        if cursor_in_span(j_cursor, e_start, e_end) {
            let slice = &line[e_start..e_end];
            if let Some(res) = resolve_missing_candidate_with_range(slice, ctx) {
                let j_s = e_start + res.start;
                let j_e = e_start + res.end;
                if cursor_in_span(j_cursor, j_s, j_e) {
                    return Some(finalize_missing_hit(orig_text, joined, res, j_s, j_e));
                }
            }
        }
    }

    // 5. General token at cursor
    for (t_start, t_end) in tokenize_line(line) {
        if cursor_in_span(j_cursor, t_start, t_end) {
            let tok = &line[t_start..t_end];
            if let Some(res) = resolve_missing_candidate_with_range(tok, ctx) {
                let j_s = t_start + res.start;
                let j_e = t_start + res.end;
                let is_cli_flag_token = tok.contains('=')
                    || (tok.starts_with('-')
                        && tok.len() >= 3
                        && tok.as_bytes()[1].is_ascii_alphabetic());
                if cursor_in_span(j_cursor, j_s, j_e) || is_cli_flag_token {
                    return Some(finalize_missing_hit(orig_text, joined, res, j_s, j_e));
                }
            }
            break;
        }
    }

    None
}

fn cursor_in_span(cursor: usize, start: usize, end: usize) -> bool {
    if start >= end {
        return false;
    }
    cursor >= start && cursor < end
}

fn extract_md_link_target(raw_inside_parens: &str) -> &str {
    let trimmed = raw_inside_parens.trim();
    // Angle-bracket destination: `(<path with spaces> "title")`
    if let Some(after_open) = trimmed.strip_prefix('<') {
        if let Some(close_idx) = after_open.find('>') {
            return &after_open[..close_idx];
        }
    }
    // Strip optional title after whitespace: `(target "title")` or `(target 'title')`
    if let Some(ws_idx) = trimmed.find(|c: char| c.is_whitespace()) {
        let rest = trimmed[ws_idx..].trim_start();
        if rest.starts_with('"') || rest.starts_with('\'') || rest.starts_with('(') {
            return &trimmed[..ws_idx];
        }
    }
    trimmed
}

fn trim_url_match(line: &str, start: usize, mut end: usize) -> (usize, usize) {
    // Strip trailing sentence punctuation and unmatched closing parens.
    while end > start {
        let slice = &line[start..end];
        let last = slice.chars().next_back().unwrap();
        if matches!(last, '.' | ',' | ';' | ':' | '!' | '?') {
            end -= last.len_utf8();
            continue;
        }
        if last == ')' {
            let opens = slice.chars().filter(|&c| c == '(').count();
            let closes = slice.chars().filter(|&c| c == ')').count();
            if closes > opens {
                end -= 1;
                continue;
            }
        }
        break;
    }
    (start, end)
}

fn extend_with_trailing_location(line: &str, quote_end: usize) -> usize {
    let rest = &line[quote_end..];
    if !rest.starts_with(':') {
        return quote_end;
    }
    let mut len = 0usize;
    for (idx, ch) in rest.char_indices() {
        if ch == ':' || ch.is_ascii_digit() || ch == '-' {
            len = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    if len > 1 { quote_end + len } else { quote_end }
}

fn find_quoted_spans(line: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\'' || b == b'`' {
            let quote = b;
            let start = i;
            i += 1;
            let mut found_end = None;
            while i < bytes.len() {
                if bytes[i] == b'\\' && quote != b'`' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    found_end = Some(i + 1);
                    i += 1;
                    break;
                }
                i += 1;
            }
            if let Some(end) = found_end {
                if end > start + 2 {
                    spans.push((start, end));
                }
            }
        } else {
            i += 1;
        }
    }
    spans
}

fn find_escaped_space_tokens(line: &str) -> Vec<(usize, usize)> {
    if !line.contains("\\ ") {
        return Vec::new();
    }
    let mut spans = Vec::new();
    let mut i = 0usize;
    let bytes = line.as_bytes();
    while i < bytes.len() {
        // Skip delimiters
        let ch = line[i..].chars().next().unwrap();
        if is_hard_delimiter(ch, 0) {
            i += ch.len_utf8();
            continue;
        }
        let start = i;
        let mut has_escaped_space = false;
        let mut paren_depth = 0usize;
        while i < bytes.len() {
            if i + 1 < bytes.len() && bytes[i] == b'\\' && bytes[i + 1] == b' ' {
                has_escaped_space = true;
                i += 2;
                continue;
            }
            let c = line[i..].chars().next().unwrap();
            if c == '(' {
                paren_depth += 1;
            } else if c == ')' {
                paren_depth = paren_depth.saturating_sub(1);
            } else if is_hard_delimiter(c, paren_depth) {
                break;
            }
            i += c.len_utf8();
        }
        if has_escaped_space && i > start {
            spans.push((start, i));
        }
    }
    spans
}

fn tokenize_line(line: &str) -> Vec<(usize, usize)> {
    let mut tokens = Vec::new();
    let mut i = 0usize;
    let len = line.len();

    while i < len {
        let ch = line[i..].chars().next().unwrap();
        if is_hard_delimiter(ch, 0) {
            i += ch.len_utf8();
            continue;
        }
        let start = i;
        let mut paren_depth = 0usize;
        while i < len {
            let c = line[i..].chars().next().unwrap();
            if c == '(' {
                paren_depth += 1;
                i += 1;
                continue;
            }
            if c == ')' {
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
                continue;
            }
            if is_hard_delimiter(c, paren_depth) {
                break;
            }
            i += c.len_utf8();
        }
        if i > start {
            tokens.push((start, i));
        }
    }

    tokens
}

fn is_hard_delimiter(c: char, paren_depth: usize) -> bool {
    if c.is_whitespace() {
        return true;
    }
    if c == ',' && paren_depth > 0 {
        return false;
    }
    matches!(
        c,
        '"' | '\''
            | '`'
            | '<'
            | '>'
            | '['
            | ']'
            | '{'
            | '}'
            | ';'
            | ','
            | '「'
            | '」'
            | '『'
            | '』'
            | '【'
            | '】'
            | '（'
            | '）'
            | '《'
            | '》'
            | '〈'
            | '〉'
            | '“'
            | '”'
            | '‘'
            | '’'
            | '、'
            | '，'
            | '。'
            | '；'
            | '：'
            | '！'
            | '？'
            | '|'
            | '│'
    )
}

fn is_scan_worthy_token(tok: &str) -> bool {
    let (s, e) = strip_outer_wrappers(tok);
    let inner = &tok[s..e];
    if inner.is_empty() {
        return false;
    }
    if inner == "~" || inner.contains('/') || inner.contains('=') {
        return true;
    }
    // Bare filename with dot extension (e.g. `Cargo.toml`, `.gitignore`, `README.md`)
    if inner.contains('.') && inner.len() >= 2 && !inner.chars().all(|c| c == '.') {
        return true;
    }
    // Well-known extensionless project files
    let lower = inner.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "makefile"
            | "dockerfile"
            | "justfile"
            | "procfile"
            | "gemfile"
            | "rakefile"
            | "brewfile"
            | "readme"
            | "license"
            | "changelog"
    )
}

fn overlaps_any(spans: &[(usize, usize)], start: usize, end: usize) -> bool {
    spans.iter().any(|&(s, e)| start < e && end > s)
}

fn split_physical_lines(text: &str) -> Vec<PhysicalLine> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            let end = if i > start && bytes[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            lines.push(PhysicalLine {
                byte_start: start,
                byte_end: end,
            });
            start = i + 1;
        }
        i += 1;
    }
    if start <= bytes.len() {
        let end = if bytes.len() > start && bytes[bytes.len() - 1] == b'\r' {
            bytes.len() - 1
        } else {
            bytes.len()
        };
        lines.push(PhysicalLine {
            byte_start: start,
            byte_end: end,
        });
    }
    lines
}

fn find_line_for_byte(lines: &[PhysicalLine], byte_offset: usize) -> usize {
    for (idx, l) in lines.iter().enumerate() {
        if byte_offset <= l.byte_end {
            return idx;
        }
    }
    lines.len().saturating_sub(1)
}

fn soft_wrap_group(
    text: &str,
    lines: &[PhysicalLine],
    line_idx: usize,
    columns: usize,
) -> (usize, usize) {
    let mut start = line_idx;
    while start > 0 {
        let prev = &text[lines[start - 1].byte_start..lines[start - 1].byte_end];
        let cur = &text[lines[start].byte_start..lines[start].byte_end];
        if is_soft_wrapped_pair(prev, cur, columns) {
            start -= 1;
        } else {
            break;
        }
    }

    let mut end = line_idx;
    while end + 1 < lines.len() {
        let cur = &text[lines[end].byte_start..lines[end].byte_end];
        let next = &text[lines[end + 1].byte_start..lines[end + 1].byte_end];
        if is_soft_wrapped_pair(cur, next, columns) {
            end += 1;
        } else {
            break;
        }
    }

    (start, end)
}

fn is_soft_wrapped_pair(prev: &str, next: &str, columns: usize) -> bool {
    if prev.is_empty() || next.is_empty() {
        return false;
    }
    let width = terminal_display_width(prev);
    if width >= columns {
        return true;
    }
    // A wide (2-cell) character at the start of `next` can force a wrap when `prev` is at `columns - 1`.
    if width + 1 == columns {
        if let Some(first_next) = next.chars().next() {
            if char_display_width(first_next) == 2 {
                return true;
            }
        }
    }
    false
}

fn terminal_display_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}

fn char_display_width(c: char) -> usize {
    let cp = c as u32;
    if cp < 0x20 || (0x7F..0xA0).contains(&cp) {
        return 0;
    }
    // Combining marks / variation selectors / zero-width joiner
    if matches!(
        cp,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200B..=0x200F
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
    ) {
        return 0;
    }
    // East Asian Wide / Fullwidth + common Emoji ranges
    if matches!(
        cp,
        0x1100..=0x115F
            | 0x2329..=0x232A
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD
    ) {
        return 2;
    }
    1
}
