use crate::config::{Config, MarkdownAction, PreviewMode};
use crate::opener::{HitTarget, ResolveContext, dispatch_target_in_context, resolve_input};
use crate::preview::embed::{MermaidLoopExit, run_mermaid_inline_modal};
use crate::preview::watcher::FileWatcher;
use crate::preview::{PreviewOpenOptions, open_markdown_file_with_opts};
use anyhow::{Context, Result};
use chrono::Local;
use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseEventKind,
};
use crossterm::execute;
use crossterm::style::Color;
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use pulldown_cmark::{Alignment, CodeBlockKind, Event as MdEvent, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color as RColor, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, List, ListItem, ListState, Paragraph, Scrollbar,
    ScrollbarOrientation, ScrollbarState,
};
use ratatui::{Frame, Terminal, TerminalOptions, Viewport};
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpanStyle {
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub bold: bool,
    pub italic: bool,
    pub dim: bool,
    pub underline: bool,
    pub strike: bool,
}

impl Default for SpanStyle {
    fn default() -> Self {
        Self {
            fg: None,
            bg: None,
            bold: false,
            italic: false,
            dim: false,
            underline: false,
            strike: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyledSpan {
    pub text: String,
    pub style: SpanStyle,
}

impl StyledSpan {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            style: SpanStyle::default(),
        }
    }

    pub fn styled(text: impl Into<String>, style: SpanStyle) -> Self {
        Self {
            text: text.into(),
            style,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct StyledLine {
    pub spans: Vec<StyledSpan>,
}

impl StyledLine {
    pub fn empty() -> Self {
        Self { spans: Vec::new() }
    }

    pub fn single(text: impl Into<String>, style: SpanStyle) -> Self {
        Self {
            spans: vec![StyledSpan::styled(text, style)],
        }
    }

    pub fn plain_text(&self) -> String {
        let mut s = String::new();
        for sp in &self.spans {
            s.push_str(&sp.text);
        }
        s
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TocEntry {
    pub level: u8,
    pub text: String,
    pub slug: String,
    pub line_idx: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedMermaid {
    pub index: usize,
    pub title: String,
    pub code: String,
    pub line_idx: usize,
}

#[derive(Debug, Clone)]
pub struct RenderedDocument {
    pub lines: Vec<StyledLine>,
    pub toc: Vec<TocEntry>,
    pub mermaid_blocks: Vec<EmbeddedMermaid>,
}

/// Generate a Unicode-friendly heading slug (preserving CJK characters, matching `app.js`).
pub fn slugify_heading(text: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in text.trim().chars() {
        if ch.is_alphanumeric() || ch == '_' {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            last_dash = false;
        } else if (ch.is_whitespace() || ch == '-') && !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

/// Render Markdown into styled terminal lines with GFM tables, task lists, code highlighting,
/// heading TOC, and embedded Mermaid block markers.
pub fn render_markdown_document(markdown: &str, width: usize) -> RenderedDocument {
    let content_width = width.clamp(32, 110);
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_HEADING_ATTRIBUTES);

    let parser = Parser::new_ext(markdown, opts);
    let mut lines: Vec<StyledLine> = Vec::new();
    let mut toc: Vec<TocEntry> = Vec::new();
    let mut mermaid_blocks: Vec<EmbeddedMermaid> = Vec::new();
    let mut slug_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();

    // State trackers
    let mut style_stack: Vec<SpanStyle> = vec![SpanStyle::default()];
    let mut cur_spans: Vec<StyledSpan> = Vec::new();
    let mut in_heading: Option<u8> = None;
    let mut heading_text = String::new();
    let mut blockquote_depth: usize = 0;
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut pending_list_prefix: Option<String> = None;
    let mut pending_task_box: Option<bool> = None;
    let mut in_code_block: Option<String> = None;
    let mut code_buf = String::new();
    let mut link_url_stack: Vec<String> = Vec::new();

    // Table state
    let mut in_table = false;
    let mut table_alignments: Vec<Alignment> = Vec::new();
    let mut table_header: Vec<String> = Vec::new();
    let mut table_rows: Vec<Vec<String>> = Vec::new();
    let mut cur_row: Vec<String> = Vec::new();
    let mut in_table_head = false;
    let mut cur_cell = String::new();
    let mut in_table_cell = false;

    let flush_paragraph = |cur_spans: &mut Vec<StyledSpan>,
                           lines: &mut Vec<StyledLine>,
                           bq_depth: usize,
                           prefix: Option<String>| {
        if cur_spans.is_empty() {
            return;
        }
        let spans = std::mem::take(cur_spans);
        let indent_prefix = build_line_prefix(bq_depth, prefix.as_deref());
        let cont_prefix = build_continuation_prefix(bq_depth, prefix.as_deref());
        let wrapped = wrap_styled_spans(&spans, content_width, &indent_prefix, &cont_prefix);
        lines.extend(wrapped);
    };

    for event in parser {
        match event {
            MdEvent::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    flush_paragraph(&mut cur_spans, &mut lines, blockquote_depth, pending_list_prefix.take());
                    if !lines.is_empty() {
                        lines.push(StyledLine::empty());
                    }
                    let lvl = heading_level_num(level);
                    in_heading = Some(lvl);
                    heading_text.clear();
                    style_stack.push(heading_style(lvl));
                }
                Tag::Paragraph => {}
                Tag::BlockQuote(_) => {
                    flush_paragraph(&mut cur_spans, &mut lines, blockquote_depth, pending_list_prefix.take());
                    blockquote_depth += 1;
                    let mut st = current_style(&style_stack);
                    st.fg = Some(Color::Rgb { r: 166, g: 173, b: 200 });
                    st.italic = true;
                    style_stack.push(st);
                }
                Tag::CodeBlock(kind) => {
                    flush_paragraph(&mut cur_spans, &mut lines, blockquote_depth, pending_list_prefix.take());
                    let lang = match kind {
                        CodeBlockKind::Fenced(l) => l.split_whitespace().next().unwrap_or("").to_string(),
                        CodeBlockKind::Indented => String::new(),
                    };
                    in_code_block = Some(lang);
                    code_buf.clear();
                }
                Tag::List(start) => {
                    flush_paragraph(&mut cur_spans, &mut lines, blockquote_depth, pending_list_prefix.take());
                    list_stack.push(start);
                }
                Tag::Item => {
                    flush_paragraph(&mut cur_spans, &mut lines, blockquote_depth, pending_list_prefix.take());
                    let depth = list_stack.len().saturating_sub(1);
                    let indent = "  ".repeat(depth);
                    let marker = match list_stack.last_mut() {
                        Some(Some(num)) => {
                            let cur = *num;
                            *num += 1;
                            format!("{indent}{cur}. ")
                        }
                        _ => format!("{indent}• "),
                    };
                    pending_list_prefix = Some(marker);
                    pending_task_box = None;
                }
                Tag::Emphasis => {
                    let mut st = current_style(&style_stack);
                    st.italic = true;
                    style_stack.push(st);
                }
                Tag::Strong => {
                    let mut st = current_style(&style_stack);
                    st.bold = true;
                    style_stack.push(st);
                }
                Tag::Strikethrough => {
                    let mut st = current_style(&style_stack);
                    st.strike = true;
                    st.dim = true;
                    style_stack.push(st);
                }
                Tag::Link { dest_url, .. } => {
                    link_url_stack.push(dest_url.to_string());
                    let mut st = current_style(&style_stack);
                    st.fg = Some(Color::Rgb { r: 100, g: 176, b: 255 });
                    st.underline = true;
                    style_stack.push(st);
                }
                Tag::Image { dest_url, title, .. } => {
                    let label = if title.is_empty() {
                        dest_url.to_string()
                    } else {
                        title.to_string()
                    };
                    cur_spans.push(StyledSpan::styled(
                        format!("[图片: {label}]"),
                        SpanStyle {
                            fg: Some(Color::Rgb { r: 167, g: 139, b: 250 }),
                            italic: true,
                            ..Default::default()
                        },
                    ));
                }
                Tag::Table(aligns) => {
                    flush_paragraph(&mut cur_spans, &mut lines, blockquote_depth, pending_list_prefix.take());
                    in_table = true;
                    table_alignments = aligns;
                    table_header.clear();
                    table_rows.clear();
                }
                Tag::TableHead => {
                    in_table_head = true;
                    cur_row.clear();
                }
                Tag::TableRow => {
                    cur_row.clear();
                }
                Tag::TableCell => {
                    in_table_cell = true;
                    cur_cell.clear();
                }
                _ => {}
            },
            MdEvent::End(tag_end) => match tag_end {
                TagEnd::Heading(_) => {
                    if let Some(lvl) = in_heading.take() {
                        style_stack.pop();
                        let line_idx = lines.len();
                        let clean = heading_text.trim().to_string();
                        let base_slug = slugify_heading(&clean);
                        let base = if base_slug.is_empty() {
                            format!("heading-{}", toc.len() + 1)
                        } else {
                            base_slug
                        };
                        let count = slug_counts.entry(base.clone()).or_insert(0);
                        let slug = if *count == 0 {
                            base
                        } else {
                            format!("{base}-{}", *count)
                        };
                        *count += 1;

                        toc.push(TocEntry {
                            level: lvl,
                            text: clean,
                            slug,
                            line_idx,
                        });

                        let prefix = match lvl {
                            1 => "▌ ",
                            2 => "## ",
                            3 => "### ",
                            _ => "• ",
                        };
                        let mut spans = vec![StyledSpan::styled(prefix, heading_style(lvl))];
                        spans.extend(std::mem::take(&mut cur_spans));
                        lines.extend(wrap_styled_spans(&spans, content_width, "", "  "));

                        if lvl == 1 {
                            lines.push(StyledLine::single(
                                "━".repeat(content_width.min(72)),
                                SpanStyle {
                                    fg: Some(Color::Rgb { r: 64, g: 156, b: 255 }),
                                    dim: true,
                                    ..Default::default()
                                },
                            ));
                        } else if lvl == 2 {
                            lines.push(StyledLine::single(
                                "─".repeat(content_width.min(60)),
                                SpanStyle {
                                    fg: Some(Color::Rgb { r: 90, g: 98, b: 118 }),
                                    dim: true,
                                    ..Default::default()
                                },
                            ));
                        }
                        lines.push(StyledLine::empty());
                    }
                }
                TagEnd::Paragraph => {
                    let prefix = apply_task_prefix(pending_list_prefix.take(), pending_task_box.take());
                    flush_paragraph(&mut cur_spans, &mut lines, blockquote_depth, prefix);
                    if list_stack.is_empty() {
                        lines.push(StyledLine::empty());
                    }
                }
                TagEnd::BlockQuote(_) => {
                    flush_paragraph(&mut cur_spans, &mut lines, blockquote_depth, pending_list_prefix.take());
                    blockquote_depth = blockquote_depth.saturating_sub(1);
                    style_stack.pop();
                    if blockquote_depth == 0 {
                        lines.push(StyledLine::empty());
                    }
                }
                TagEnd::CodeBlock => {
                    let lang = in_code_block.take().unwrap_or_default();
                    let raw = std::mem::take(&mut code_buf);
                    if lang.eq_ignore_ascii_case("mermaid") {
                        let idx = mermaid_blocks.len() + 1;
                        let start_line = lines.len();
                        let title = format!("Mermaid 图表 #{idx}");
                        render_mermaid_callout(&mut lines, idx, &raw, content_width);
                        mermaid_blocks.push(EmbeddedMermaid {
                            index: idx,
                            title,
                            code: raw.trim_end().to_string(),
                            line_idx: start_line,
                        });
                    } else {
                        render_code_block(&mut lines, &lang, &raw, content_width);
                    }
                    lines.push(StyledLine::empty());
                }
                TagEnd::List(_) => {
                    list_stack.pop();
                    if list_stack.is_empty() {
                        lines.push(StyledLine::empty());
                    }
                }
                TagEnd::Item => {
                    let prefix = apply_task_prefix(pending_list_prefix.take(), pending_task_box.take());
                    flush_paragraph(&mut cur_spans, &mut lines, blockquote_depth, prefix);
                }
                TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                    style_stack.pop();
                }
                TagEnd::Link => {
                    style_stack.pop();
                    if let Some(url) = link_url_stack.pop() {
                        if !url.is_empty() && !url.starts_with('#') {
                            cur_spans.push(StyledSpan::styled(
                                format!(" ({url})"),
                                SpanStyle {
                                    fg: Some(Color::Rgb { r: 120, g: 126, b: 144 }),
                                    dim: true,
                                    ..Default::default()
                                },
                            ));
                        }
                    }
                }
                TagEnd::TableCell => {
                    in_table_cell = false;
                    cur_row.push(cur_cell.trim().to_string());
                    cur_cell.clear();
                }
                TagEnd::TableHead => {
                    in_table_head = false;
                    table_header = std::mem::take(&mut cur_row);
                }
                TagEnd::TableRow => {
                    if !in_table_head {
                        table_rows.push(std::mem::take(&mut cur_row));
                    }
                }
                TagEnd::Table => {
                    in_table = false;
                    render_gfm_table(&mut lines, &table_header, &table_rows, &table_alignments, content_width);
                    lines.push(StyledLine::empty());
                }
                _ => {}
            },
            MdEvent::Text(text) => {
                if in_code_block.is_some() {
                    code_buf.push_str(&text);
                } else if in_table_cell {
                    cur_cell.push_str(&text);
                } else {
                    if in_heading.is_some() {
                        heading_text.push_str(&text);
                    }
                    cur_spans.push(StyledSpan::styled(text.to_string(), current_style(&style_stack)));
                }
            }
            MdEvent::Code(code) => {
                if in_table_cell {
                    cur_cell.push('`');
                    cur_cell.push_str(&code);
                    cur_cell.push('`');
                } else {
                    if in_heading.is_some() {
                        heading_text.push_str(&code);
                    }
                    cur_spans.push(StyledSpan::styled(
                        format!(" {code} "),
                        SpanStyle {
                            fg: Some(Color::Rgb { r: 245, g: 194, b: 120 }),
                            bg: Some(Color::Rgb { r: 42, g: 44, b: 54 }),
                            ..Default::default()
                        },
                    ));
                }
            }
            MdEvent::SoftBreak => {
                if in_table_cell {
                    cur_cell.push(' ');
                } else if in_code_block.is_some() {
                    code_buf.push('\n');
                } else {
                    cur_spans.push(StyledSpan::styled(" ", current_style(&style_stack)));
                }
            }
            MdEvent::HardBreak => {
                if in_table_cell {
                    cur_cell.push(' ');
                } else {
                    let prefix = apply_task_prefix(pending_list_prefix.take(), pending_task_box.take());
                    flush_paragraph(&mut cur_spans, &mut lines, blockquote_depth, prefix);
                }
            }
            MdEvent::Rule => {
                flush_paragraph(&mut cur_spans, &mut lines, blockquote_depth, pending_list_prefix.take());
                lines.push(StyledLine::single(
                    "─".repeat(content_width),
                    SpanStyle {
                        fg: Some(Color::Rgb { r: 80, g: 85, b: 100 }),
                        dim: true,
                        ..Default::default()
                    },
                ));
                lines.push(StyledLine::empty());
            }
            MdEvent::TaskListMarker(checked) => {
                pending_task_box = Some(checked);
            }
            MdEvent::Html(html) | MdEvent::InlineHtml(html) => {
                if in_table_cell {
                    cur_cell.push_str(&html);
                } else if in_code_block.is_some() {
                    code_buf.push_str(&html);
                } else {
                    let trimmed = html.trim();
                    if !trimmed.is_empty() {
                        cur_spans.push(StyledSpan::styled(
                            trimmed.to_string(),
                            SpanStyle {
                                fg: Some(Color::Rgb { r: 130, g: 135, b: 150 }),
                                dim: true,
                                ..Default::default()
                            },
                        ));
                    }
                }
            }
            _ => {}
        }
    }

    if in_table && (!table_header.is_empty() || !table_rows.is_empty()) {
        render_gfm_table(&mut lines, &table_header, &table_rows, &table_alignments, content_width);
    }
    flush_paragraph(&mut cur_spans, &mut lines, blockquote_depth, pending_list_prefix.take());

    RenderedDocument {
        lines,
        toc,
        mermaid_blocks,
    }
}

fn current_style(stack: &[SpanStyle]) -> SpanStyle {
    stack.last().cloned().unwrap_or_default()
}

fn heading_level_num(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn heading_style(level: u8) -> SpanStyle {
    let fg = match level {
        1 => Color::Rgb { r: 100, g: 196, b: 255 },
        2 => Color::Rgb { r: 137, g: 180, b: 250 },
        3 => Color::Rgb { r: 196, g: 167, b: 255 },
        _ => Color::Rgb { r: 230, g: 232, b: 240 },
    };
    SpanStyle {
        fg: Some(fg),
        bold: true,
        ..Default::default()
    }
}

fn apply_task_prefix(list_prefix: Option<String>, checked: Option<bool>) -> Option<String> {
    match (list_prefix, checked) {
        (Some(p), Some(true)) => Some(format!("{}[✓] ", p.trim_end_matches("• "))),
        (Some(p), Some(false)) => Some(format!("{}[ ] ", p.trim_end_matches("• "))),
        (p, _) => p,
    }
}

fn build_line_prefix(bq_depth: usize, list_prefix: Option<&str>) -> String {
    let mut s = String::new();
    for _ in 0..bq_depth {
        s.push_str("┃ ");
    }
    if let Some(lp) = list_prefix {
        s.push_str(lp);
    }
    s
}

fn build_continuation_prefix(bq_depth: usize, list_prefix: Option<&str>) -> String {
    let mut s = String::new();
    for _ in 0..bq_depth {
        s.push_str("┃ ");
    }
    if let Some(lp) = list_prefix {
        let w = UnicodeWidthStr::width(lp);
        s.push_str(&" ".repeat(w));
    }
    s
}

fn wrap_styled_spans(
    spans: &[StyledSpan],
    max_width: usize,
    first_prefix: &str,
    cont_prefix: &str,
) -> Vec<StyledLine> {
    let mut result: Vec<StyledLine> = Vec::new();
    let mut cur_line = StyledLine::empty();
    let mut cur_w = 0usize;

    let push_prefix = |line: &mut StyledLine, pfx: &str| -> usize {
        if pfx.is_empty() {
            return 0;
        }
        let color = if pfx.contains("[✓]") {
            Color::Rgb { r: 63, g: 185, b: 80 }
        } else if pfx.contains('┃') {
            Color::Rgb { r: 64, g: 156, b: 255 }
        } else {
            Color::Rgb { r: 140, g: 150, b: 170 }
        };
        line.spans.push(StyledSpan::styled(
            pfx.to_string(),
            SpanStyle {
                fg: Some(color),
                bold: pfx.contains("[✓]"),
                ..Default::default()
            },
        ));
        UnicodeWidthStr::width(pfx)
    };

    cur_w += push_prefix(&mut cur_line, first_prefix);

    for sp in spans {
        let mut buf = String::new();
        for ch in sp.text.chars() {
            if ch == '\n' {
                if !buf.is_empty() {
                    cur_line.spans.push(StyledSpan::styled(std::mem::take(&mut buf), sp.style.clone()));
                }
                result.push(std::mem::take(&mut cur_line));
                cur_w = push_prefix(&mut cur_line, cont_prefix);
                continue;
            }
            let ch_w = UnicodeWidthChar::width(ch).unwrap_or(0);
            if cur_w + ch_w > max_width && cur_w > UnicodeWidthStr::width(cont_prefix) {
                if !buf.is_empty() {
                    cur_line.spans.push(StyledSpan::styled(std::mem::take(&mut buf), sp.style.clone()));
                }
                result.push(std::mem::take(&mut cur_line));
                cur_w = push_prefix(&mut cur_line, cont_prefix);
                if ch == ' ' {
                    continue;
                }
            }
            buf.push(ch);
            cur_w += ch_w;
        }
        if !buf.is_empty() {
            cur_line.spans.push(StyledSpan::styled(buf, sp.style.clone()));
        }
    }

    if !cur_line.spans.is_empty() {
        result.push(cur_line);
    }
    result
}

fn render_code_block(lines: &mut Vec<StyledLine>, lang: &str, raw: &str, width: usize) {
    let border_style = SpanStyle {
        fg: Some(Color::Rgb { r: 85, g: 92, b: 112 }),
        ..Default::default()
    };
    let label = if lang.is_empty() { "code" } else { lang };
    let header_fill = width.saturating_sub(UnicodeWidthStr::width(label) + 5);
    lines.push(StyledLine {
        spans: vec![
            StyledSpan::styled("╭─ ", border_style.clone()),
            StyledSpan::styled(
                label.to_string(),
                SpanStyle {
                    fg: Some(Color::Rgb { r: 137, g: 180, b: 250 }),
                    bold: true,
                    ..Default::default()
                },
            ),
            StyledSpan::styled(format!(" {}", "─".repeat(header_fill)), border_style.clone()),
        ],
    });

    let inner_w = width.saturating_sub(3).max(16);
    for code_line in raw.trim_end_matches('\n').lines() {
        let clipped = truncate_display(code_line, inner_w);
        let mut spans = vec![StyledSpan::styled("│ ", border_style.clone())];
        spans.extend(highlight_code_line(&clipped, lang));
        lines.push(StyledLine { spans });
    }

    lines.push(StyledLine::single(
        format!("╰{}", "─".repeat(width.saturating_sub(1))),
        border_style,
    ));
}

fn highlight_code_line(line: &str, lang: &str) -> Vec<StyledSpan> {
    let trimmed = line.trim_start();
    if trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with("--") {
        return vec![StyledSpan::styled(
            line.to_string(),
            SpanStyle {
                fg: Some(Color::Rgb { r: 120, g: 130, b: 150 }),
                italic: true,
                ..Default::default()
            },
        )];
    }

    let keywords: &[&str] = match lang.to_ascii_lowercase().as_str() {
        "rs" | "rust" => &[
            "fn", "pub", "let", "mut", "struct", "enum", "impl", "use", "mod", "match", "if",
            "else", "for", "while", "return", "async", "await", "const", "type", "trait", "where",
        ],
        "ts" | "tsx" | "js" | "jsx" => &[
            "function", "const", "let", "var", "return", "if", "else", "async", "await", "import",
            "export", "from", "class", "interface", "type", "new", "try", "catch",
        ],
        "py" | "python" => &[
            "def", "class", "import", "from", "return", "if", "elif", "else", "for", "while",
            "with", "as", "try", "except", "async", "await", "None", "True", "False",
        ],
        "sh" | "bash" | "zsh" => &[
            "if", "then", "else", "fi", "for", "do", "done", "case", "esac", "export", "local",
        ],
        _ => &[],
    };

    if keywords.is_empty() {
        return vec![StyledSpan::styled(
            line.to_string(),
            SpanStyle {
                fg: Some(Color::Rgb { r: 218, g: 224, b: 240 }),
                ..Default::default()
            },
        )];
    }

    let mut spans = Vec::new();
    let mut buf = String::new();
    let mut in_quote: Option<char> = None;
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        if let Some(q) = in_quote {
            buf.push(ch);
            if ch == '\\' && i + 1 < chars.len() {
                i += 1;
                buf.push(chars[i]);
            } else if ch == q {
                spans.push(StyledSpan::styled(
                    std::mem::take(&mut buf),
                    SpanStyle {
                        fg: Some(Color::Rgb { r: 166, g: 227, b: 161 }),
                        ..Default::default()
                    },
                ));
                in_quote = None;
            }
            i += 1;
            continue;
        }

        if ch == '"' || ch == '\'' {
            flush_code_tokens(&mut spans, &mut buf, keywords);
            in_quote = Some(ch);
            buf.push(ch);
            i += 1;
            continue;
        }
        buf.push(ch);
        i += 1;
    }

    if in_quote.is_some() {
        spans.push(StyledSpan::styled(
            buf,
            SpanStyle {
                fg: Some(Color::Rgb { r: 166, g: 227, b: 161 }),
                ..Default::default()
            },
        ));
    } else {
        flush_code_tokens(&mut spans, &mut buf, keywords);
    }

    spans
}

fn flush_code_tokens(spans: &mut Vec<StyledSpan>, buf: &mut String, keywords: &[&str]) {
    if buf.is_empty() {
        return;
    }
    let text = std::mem::take(buf);
    let mut cur = String::new();
    let mut cur_is_ident = false;

    let emit = |spans: &mut Vec<StyledSpan>, token: String, is_ident: bool| {
        if token.is_empty() {
            return;
        }
        let fg = if is_ident && keywords.contains(&token.as_str()) {
            Color::Rgb { r: 243, g: 139, b: 168 }
        } else if token.chars().all(|c| c.is_ascii_digit()) {
            Color::Rgb { r: 250, g: 179, b: 135 }
        } else {
            Color::Rgb { r: 218, g: 224, b: 240 }
        };
        spans.push(StyledSpan::styled(
            token,
            SpanStyle {
                fg: Some(fg),
                ..Default::default()
            },
        ));
    };

    for ch in text.chars() {
        let is_id = ch.is_ascii_alphanumeric() || ch == '_';
        if !cur.is_empty() && is_id != cur_is_ident {
            emit(spans, std::mem::take(&mut cur), cur_is_ident);
        }
        cur_is_ident = is_id;
        cur.push(ch);
    }
    emit(spans, cur, cur_is_ident);
}

fn render_mermaid_callout(lines: &mut Vec<StyledLine>, idx: usize, raw: &str, width: usize) {
    let accent = SpanStyle {
        fg: Some(Color::Rgb { r: 196, g: 167, b: 255 }),
        bold: true,
        ..Default::default()
    };
    let border = SpanStyle {
        fg: Some(Color::Rgb { r: 135, g: 105, b: 205 }),
        ..Default::default()
    };
    let header_label = format!("◇ Mermaid 图表 #{idx}  (按 m 渲染图形 · 按 w 独立窗口)");
    let fill = width.saturating_sub(UnicodeWidthStr::width(header_label.as_str()) + 4);
    lines.push(StyledLine {
        spans: vec![
            StyledSpan::styled("╭─ ", border.clone()),
            StyledSpan::styled(header_label, accent),
            StyledSpan::styled(format!(" {}", "─".repeat(fill)), border.clone()),
        ],
    });

    let preview_lines: Vec<&str> = raw.trim().lines().collect();
    let max_show = 6;
    for l in preview_lines.iter().take(max_show) {
        let clipped = truncate_display(l, width.saturating_sub(4));
        lines.push(StyledLine {
            spans: vec![
                StyledSpan::styled("│ ", border.clone()),
                StyledSpan::styled(
                    clipped,
                    SpanStyle {
                        fg: Some(Color::Rgb { r: 195, g: 200, b: 220 }),
                        ..Default::default()
                    },
                ),
            ],
        });
    }
    if preview_lines.len() > max_show {
        lines.push(StyledLine {
            spans: vec![
                StyledSpan::styled("│ ", border.clone()),
                StyledSpan::styled(
                    format!("… 共 {} 行（按 m 用 Kitty 图形协议内嵌渲染）", preview_lines.len()),
                    SpanStyle {
                        fg: Some(Color::Rgb { r: 150, g: 155, b: 175 }),
                        dim: true,
                        ..Default::default()
                    },
                ),
            ],
        });
    }
    lines.push(StyledLine::single(
        format!("╰{}", "─".repeat(width.saturating_sub(1))),
        border,
    ));
}

fn render_gfm_table(
    lines: &mut Vec<StyledLine>,
    header: &[String],
    rows: &[Vec<String>],
    alignments: &[Alignment],
    max_width: usize,
) {
    let col_count = header
        .len()
        .max(rows.iter().map(|r| r.len()).max().unwrap_or(0));
    if col_count == 0 {
        return;
    }

    let mut col_widths = vec![3usize; col_count];
    for (i, h) in header.iter().enumerate() {
        col_widths[i] = col_widths[i].max(UnicodeWidthStr::width(h.as_str()));
    }
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < col_count {
                col_widths[i] = col_widths[i].max(UnicodeWidthStr::width(cell.as_str()));
            }
        }
    }

    // Shrink widest columns proportionally if total table width exceeds viewport
    let overhead = col_count * 3 + 1;
    let max_content_total = max_width.saturating_sub(overhead).max(col_count * 4);
    let mut sum: usize = col_widths.iter().sum();
    while sum > max_content_total {
        if let Some((idx, &w)) = col_widths.iter().enumerate().max_by_key(|(_, w)| **w) {
            if w <= 4 {
                break;
            }
            col_widths[idx] -= 1;
            sum -= 1;
        } else {
            break;
        }
    }

    let border_style = SpanStyle {
        fg: Some(Color::Rgb { r: 95, g: 102, b: 122 }),
        ..Default::default()
    };

    let make_rule = |left: &str, mid: &str, right: &str| -> StyledLine {
        let mut s = String::from(left);
        for (i, &w) in col_widths.iter().enumerate() {
            if i > 0 {
                s.push_str(mid);
            }
            s.push_str(&"─".repeat(w + 2));
        }
        s.push_str(right);
        StyledLine::single(s, border_style.clone())
    };

    let make_row = |cells: &[String], is_header: bool| -> StyledLine {
        let mut spans = Vec::new();
        spans.push(StyledSpan::styled("│", border_style.clone()));
        for i in 0..col_count {
            let text = cells.get(i).map(String::as_str).unwrap_or("");
            let align = alignments.get(i).copied().unwrap_or(Alignment::None);
            let formatted = pad_display(text, col_widths[i], align);
            let cell_style = if is_header {
                SpanStyle {
                    fg: Some(Color::Rgb { r: 137, g: 180, b: 250 }),
                    bold: true,
                    ..Default::default()
                }
            } else {
                SpanStyle::default()
            };
            spans.push(StyledSpan::styled(format!(" {formatted} "), cell_style));
            spans.push(StyledSpan::styled("│", border_style.clone()));
        }
        StyledLine { spans }
    };

    lines.push(make_rule("┌", "┬", "┐"));
    if !header.is_empty() {
        lines.push(make_row(header, true));
        lines.push(make_rule("├", "┼", "┤"));
    }
    for row in rows {
        lines.push(make_row(row, false));
    }
    lines.push(make_rule("└", "┴", "┘"));
}

/// DEC Synchronized Output (mode 2026) frame boundaries for tear-free / flicker-free TUI rendering.
pub const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
pub const SYNC_END: &[u8] = b"\x1b[?2026l";

/// In-memory writer that buffers an entire `ratatui` diff frame so it can be written
/// atomically to stdout in one `write_all` wrapped with DEC 2026 markers.
#[derive(Clone, Default)]
pub struct FrameBufferWriter {
    buf: std::rc::Rc<std::cell::RefCell<Vec<u8>>>,
}

impl FrameBufferWriter {
    fn begin_sync(&self) {
        let mut b = self.buf.borrow_mut();
        b.clear();
        b.extend_from_slice(SYNC_BEGIN);
    }

    fn finish_sync_into_vec(&self) -> Vec<u8> {
        let mut b = self.buf.borrow_mut();
        b.extend_from_slice(SYNC_END);
        std::mem::take(&mut *b)
    }
}

impl Write for FrameBufferWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.borrow_mut().extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Shared `ratatui` terminal wrapper with cell-level double-buffered diffing +
/// atomic DEC Synchronized Output (`\x1b[?2026h` ... `\x1b[?2026l`).
pub struct SyncTerm {
    terminal: Terminal<CrosstermBackend<FrameBufferWriter>>,
    writer: FrameBufferWriter,
}

impl SyncTerm {
    pub fn enter() -> Result<Self> {
        terminal::enable_raw_mode().context("failed to enable raw terminal mode")?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen, EnableMouseCapture, Hide)?;
        let writer = FrameBufferWriter::default();
        let backend = CrosstermBackend::new(writer.clone());
        let terminal = Terminal::new(backend).context("failed to initialize ratatui terminal")?;
        Ok(Self { terminal, writer })
    }

    pub fn size(&self) -> (u16, u16) {
        self.terminal
            .size()
            .map(|s| (s.width, s.height))
            .unwrap_or_else(|_| terminal::size().unwrap_or((100, 32)))
    }

    /// Force a full redraw on the next `draw_sync` (e.g. after returning from an inline Kitty modal).
    pub fn clear(&mut self) -> Result<()> {
        self.terminal.clear()?;
        Ok(())
    }

    /// Render a `ratatui` frame into memory, wrap with DEC 2026 markers, and flush atomically.
    pub fn draw_sync<F>(&mut self, render: F) -> Result<()>
    where
        F: FnOnce(&mut Frame<'_>),
    {
        self.writer.begin_sync();
        self.terminal.draw(render)?;
        let bytes = self.writer.finish_sync_into_vec();
        let stdout = io::stdout();
        let mut lock = stdout.lock();
        lock.write_all(&bytes)?;
        lock.flush()?;
        Ok(())
    }
}

impl Drop for SyncTerm {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = execute!(stdout, Show, DisableMouseCapture, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

/// Render a `ratatui` frame into an in-memory DEC 2026 byte buffer for headless unit tests.
pub fn render_ratatui_sync_frame<F>(width: u16, height: u16, render: F) -> Result<Vec<u8>>
where
    F: FnOnce(&mut Frame<'_>),
{
    let writer = FrameBufferWriter::default();
    let backend = CrosstermBackend::new(writer.clone());
    let mut terminal = Terminal::with_options(
        backend,
        TerminalOptions {
            viewport: Viewport::Fixed(Rect::new(0, 0, width, height)),
        },
    )?;
    writer.begin_sync();
    terminal.draw(render)?;
    Ok(writer.finish_sync_into_vec())
}

/// Fold `\r`, `\n`, `\t`, and control characters into single ASCII spaces so TUI status
/// bars never wrap or break terminal layout on multi-line error messages.
pub fn sanitize_single_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_space = false;
    for ch in text.chars() {
        if matches!(ch, '\r' | '\n' | '\t') || ch.is_control() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else if ch == ' ' {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Format a single-row TUI footer bar (`left_keys` + gap + sanitized `right_status`)
/// strictly bounded to `width` display columns with zero embedded linebreaks.
pub fn format_footer_bar(left_keys: &str, right_status: &str, width: usize) -> String {
    let clean_left = format!(" {}", sanitize_single_line(left_keys));
    let left = truncate_display(&clean_left, width);
    let left_w = UnicodeWidthStr::width(left.as_str());
    let rem = width.saturating_sub(left_w);
    if rem == 0 {
        return left;
    }

    let clean_right = sanitize_single_line(right_status);
    if clean_right.is_empty() {
        return format!("{left}{}", " ".repeat(rem));
    }
    let right_raw = format!(" {clean_right} ");
    let right = truncate_display(&right_raw, rem);
    let right_w = UnicodeWidthStr::width(right.as_str());
    let gap = rem.saturating_sub(right_w);
    format!("{left}{}{right}", " ".repeat(gap))
}

pub fn truncate_display(text: &str, max_cols: usize) -> String {
    if UnicodeWidthStr::width(text) <= max_cols {
        return text.to_string();
    }
    if max_cols == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut w = 0usize;
    let budget = max_cols.saturating_sub(1);
    for ch in text.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw > budget {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

fn pad_display(text: &str, width: usize, align: Alignment) -> String {
    let clipped = truncate_display(text, width);
    let w = UnicodeWidthStr::width(clipped.as_str());
    let pad = width.saturating_sub(w);
    match align {
        Alignment::Right => format!("{}{}", " ".repeat(pad), clipped),
        Alignment::Center => {
            let left = pad / 2;
            let right = pad - left;
            format!("{}{}{}", " ".repeat(left), clipped, " ".repeat(right))
        }
        _ => format!("{}{}", clipped, " ".repeat(pad)),
    }
}

pub fn find_anchor_line(doc: &RenderedDocument, anchor: &str) -> Option<usize> {
    let clean = anchor.trim().trim_start_matches('#');
    if clean.is_empty() {
        return None;
    }
    let slug = slugify_heading(clean);
    doc.toc
        .iter()
        .find(|t| t.slug == clean || t.slug == slug || t.text.eq_ignore_ascii_case(clean))
        .map(|t| t.line_idx)
}

/// Outcome after delegating an embedded sidebar preview to an external editor or standalone window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExternalOpenAction {
    /// External target opened successfully; exit the TUI loop to close the sidebar pane.
    CloseSidebar,
    /// Opening failed; stay in the sidebar and display this error in the footer.
    KeepOpenWithError(String),
}

pub(crate) fn resolve_external_open<T, E: std::fmt::Display>(
    res: std::result::Result<T, E>,
    err_prefix: &str,
) -> ExternalOpenAction {
    match res {
        Ok(_) => ExternalOpenAction::CloseSidebar,
        Err(err) => ExternalOpenAction::KeepOpenWithError(format!("{err_prefix}: {err}")),
    }
}

struct CleanupGuard(Option<PathBuf>);
impl CleanupGuard {
    fn new(path: Option<PathBuf>) -> Self {
        Self(path)
    }

    /// Disarm temp-file deletion when ownership is handed off to the standalone preview window.
    fn keep_on_drop(&mut self) {
        self.0 = None;
    }
}
impl Drop for CleanupGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = fs::remove_file(p);
        }
    }
}

fn handle_markdown_window_open<F, T, E: std::fmt::Display>(
    cleanup_guard: &mut CleanupGuard,
    open_fn: F,
) -> ExternalOpenAction
where
    F: FnOnce() -> std::result::Result<T, E>,
{
    match resolve_external_open(open_fn(), "独立窗口打开失败") {
        ExternalOpenAction::CloseSidebar => {
            cleanup_guard.keep_on_drop();
            ExternalOpenAction::CloseSidebar
        }
        err_action => err_action,
    }
}

/// Interactive embedded Markdown reader (`rexkit embed-view md`) powered by `ratatui`.
pub fn run_embed_markdown(
    path: PathBuf,
    title: Option<String>,
    anchor: Option<String>,
    watch: bool,
    cleanup: bool,
    cfg: Config,
) -> Result<()> {
    let mut cleanup_guard = CleanupGuard::new(if cleanup { Some(path.clone()) } else { None });
    let mut raw_content = fs::read_to_string(&path)
        .with_context(|| format!("failed to read markdown file {}", path.display()))?;
    let display_title = title.unwrap_or_else(|| {
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Markdown")
            .to_string()
    });

    // Optional file hot-reload watcher
    let (watch_tx, watch_rx) = mpsc::channel::<()>();
    let _watcher = if watch && !cleanup {
        let tx = watch_tx.clone();
        FileWatcher::new(Duration::from_millis(120), move |_| {
            let _ = tx.send(());
        })
        .ok()
        .and_then(|w| {
            let _ = w.watch(&path);
            Some(w)
        })
    } else {
        None
    };

    let mut term = SyncTerm::enter()?;
    let (mut cols, mut rows) = term.size();
    let mut show_toc = false;
    let mut toc_selected: usize = 0;
    let mut mermaid_cursor: usize = 0;

    let compute_content_width = |c: u16, toc_open: bool| -> usize {
        let toc_w = if toc_open && c >= 72 { 28 } else { 0 };
        (c as usize).saturating_sub(toc_w + 5).max(32)
    };

    let mut doc = render_markdown_document(&raw_content, compute_content_width(cols, show_toc));
    let mut scroll: usize = anchor
        .as_deref()
        .and_then(|a| find_anchor_line(&doc, a))
        .unwrap_or(0);
    let mut status_msg = if watch && !cleanup {
        format!("监听热重载 · {}", Local::now().format("%H:%M:%S"))
    } else {
        "离线内嵌阅读器".to_string()
    };

    term.draw_sync(|f| {
        render_markdown_ui(f, &doc, &display_title, scroll, show_toc, toc_selected, &status_msg)
    })?;

    loop {
        // Check hot reload notifications
        if watch_rx.try_recv().is_ok() {
            while watch_rx.try_recv().is_ok() {}
            if let Ok(updated) = fs::read_to_string(&path) {
                raw_content = updated;
                doc = render_markdown_document(&raw_content, compute_content_width(cols, show_toc));
                let max_scroll = doc.lines.len().saturating_sub(rows.saturating_sub(4) as usize);
                scroll = scroll.min(max_scroll);
                status_msg = format!("已热重载 {}", Local::now().format("%H:%M:%S"));
                term.draw_sync(|f| {
                    render_markdown_ui(
                        f,
                        &doc,
                        &display_title,
                        scroll,
                        show_toc,
                        toc_selected,
                        &status_msg,
                    )
                })?;
            }
        }

        if !event::poll(Duration::from_millis(80))? {
            continue;
        }

        let body_h = rows.saturating_sub(4) as usize;
        let max_scroll = doc.lines.len().saturating_sub(body_h.max(1));

        match event::read()? {
            Event::Resize(nc, nr) => {
                cols = nc;
                rows = nr;
                doc = render_markdown_document(&raw_content, compute_content_width(cols, show_toc));
                scroll = scroll.min(doc.lines.len().saturating_sub(rows.saturating_sub(4) as usize));
            }
            Event::Mouse(me) => match me.kind {
                MouseEventKind::ScrollDown => scroll = (scroll + 3).min(max_scroll),
                MouseEventKind::ScrollUp => scroll = scroll.saturating_sub(3),
                _ => continue,
            },
            Event::Key(KeyEvent {
                code,
                modifiers,
                kind: KeyEventKind::Press,
                ..
            }) => {
                if modifiers.contains(KeyModifiers::CONTROL) && code == KeyCode::Char('c') {
                    break;
                }
                match code {
                    KeyCode::Char('q') | KeyCode::Esc => {
                        if show_toc {
                            show_toc = false;
                            doc = render_markdown_document(
                                &raw_content,
                                compute_content_width(cols, show_toc),
                            );
                        } else {
                            break;
                        }
                    }
                    KeyCode::Char('j') | KeyCode::Down => {
                        if show_toc && !doc.toc.is_empty() {
                            toc_selected = (toc_selected + 1).min(doc.toc.len() - 1);
                        } else {
                            scroll = (scroll + 1).min(max_scroll);
                        }
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        if show_toc && !doc.toc.is_empty() {
                            toc_selected = toc_selected.saturating_sub(1);
                        } else {
                            scroll = scroll.saturating_sub(1);
                        }
                    }
                    KeyCode::Enter => {
                        if show_toc && let Some(entry) = doc.toc.get(toc_selected) {
                            let target_line = entry.line_idx;
                            let target_slug = entry.slug.clone();
                            scroll = target_line.min(max_scroll);
                            show_toc = false;
                            doc = render_markdown_document(
                                &raw_content,
                                compute_content_width(cols, show_toc),
                            );
                            if let Some(line) = find_anchor_line(&doc, &target_slug) {
                                scroll = line.min(doc.lines.len().saturating_sub(body_h.max(1)));
                            }
                        }
                    }
                    KeyCode::Char(' ') | KeyCode::PageDown => {
                        scroll = (scroll + body_h.saturating_sub(2).max(1)).min(max_scroll);
                    }
                    KeyCode::Char('b') | KeyCode::PageUp => {
                        scroll = scroll.saturating_sub(body_h.saturating_sub(2).max(1));
                    }
                    KeyCode::Char('d') if modifiers.contains(KeyModifiers::CONTROL) => {
                        scroll = (scroll + (body_h / 2).max(1)).min(max_scroll);
                    }
                    KeyCode::Char('u') if modifiers.contains(KeyModifiers::CONTROL) => {
                        scroll = scroll.saturating_sub((body_h / 2).max(1));
                    }
                    KeyCode::Char('g') | KeyCode::Home => scroll = 0,
                    KeyCode::Char('G') | KeyCode::End => scroll = max_scroll,
                    KeyCode::Char('t') => {
                        show_toc = !show_toc;
                        doc = render_markdown_document(
                            &raw_content,
                            compute_content_width(cols, show_toc),
                        );
                    }
                    KeyCode::Char('m') => {
                        if doc.mermaid_blocks.is_empty() {
                            status_msg = "当前文档不含 Mermaid 代码块".into();
                        } else {
                            let idx = mermaid_cursor % doc.mermaid_blocks.len();
                            mermaid_cursor = (idx + 1) % doc.mermaid_blocks.len();
                            let block = &doc.mermaid_blocks[idx];
                            if run_mermaid_inline_modal(&block.code, &block.title, &cfg)?
                                == MermaidLoopExit::OpenedInWindow
                            {
                                break;
                            }
                            let (nc, nr) = term.size();
                            cols = nc;
                            rows = nr;
                            term.clear()?;
                            status_msg = format!("已返回文档（{}）", block.title);
                        }
                    }
                    KeyCode::Char('e') => {
                        if cleanup {
                            status_msg = "内联内容无关联本地文件".into();
                        } else {
                            let mut editor_cfg = cfg.clone();
                            editor_cfg.opener.markdown_action = MarkdownAction::Editor;
                            let cwd = path
                                .parent()
                                .map(|p| p.to_path_buf())
                                .unwrap_or_else(|| PathBuf::from("."));
                            let ctx = ResolveContext::from_cwd(cwd);
                            let raw_p = path.to_string_lossy().to_string();
                            if let Some(HitTarget::Path(target)) = resolve_input(&raw_p, &ctx) {
                                match resolve_external_open(
                                    dispatch_target_in_context(
                                        &target,
                                        false,
                                        &editor_cfg,
                                        None,
                                        None,
                                        false,
                                    ),
                                    "编辑器打开失败",
                                ) {
                                    ExternalOpenAction::CloseSidebar => break,
                                    ExternalOpenAction::KeepOpenWithError(msg) => status_msg = msg,
                                }
                            } else {
                                status_msg = "未找到可编辑的本地文件".into();
                            }
                        }
                    }
                    KeyCode::Char('w') => {
                        let opts = PreviewOpenOptions {
                            mode: Some(PreviewMode::Window),
                            title: Some(display_title.clone()),
                            watch: Some(watch && !cleanup),
                            ..Default::default()
                        };
                        match handle_markdown_window_open(&mut cleanup_guard, || {
                            open_markdown_file_with_opts(&path, anchor.as_deref(), opts, &cfg)
                        }) {
                            ExternalOpenAction::CloseSidebar => break,
                            ExternalOpenAction::KeepOpenWithError(msg) => status_msg = msg,
                        }
                    }
                    _ => continue,
                }
            }
            _ => continue,
        }

        term.draw_sync(|f| {
            render_markdown_ui(f, &doc, &display_title, scroll, show_toc, toc_selected, &status_msg)
        })?;
    }

    Ok(())
}

fn to_ratatui_color(c: Color) -> RColor {
    match c {
        Color::Rgb { r, g, b } => RColor::Rgb(r, g, b),
        Color::Reset => RColor::Reset,
        Color::Black => RColor::Black,
        Color::DarkGrey => RColor::DarkGray,
        Color::Red => RColor::LightRed,
        Color::DarkRed => RColor::Red,
        Color::Green => RColor::LightGreen,
        Color::DarkGreen => RColor::Green,
        Color::Yellow => RColor::LightYellow,
        Color::DarkYellow => RColor::Yellow,
        Color::Blue => RColor::LightBlue,
        Color::DarkBlue => RColor::Blue,
        Color::Magenta => RColor::LightMagenta,
        Color::DarkMagenta => RColor::Magenta,
        Color::Cyan => RColor::LightCyan,
        Color::DarkCyan => RColor::Cyan,
        Color::White => RColor::White,
        Color::Grey => RColor::Gray,
        Color::AnsiValue(v) => RColor::Indexed(v),
    }
}

fn styled_line_to_ratatui(line: &StyledLine) -> Line<'static> {
    let spans: Vec<Span<'static>> = line
        .spans
        .iter()
        .map(|sp| {
            let mut st = Style::default();
            if let Some(fg) = sp.style.fg {
                st = st.fg(to_ratatui_color(fg));
            }
            if let Some(bg) = sp.style.bg {
                st = st.bg(to_ratatui_color(bg));
            }
            if sp.style.bold {
                st = st.add_modifier(Modifier::BOLD);
            }
            if sp.style.italic {
                st = st.add_modifier(Modifier::ITALIC);
            }
            if sp.style.dim {
                st = st.add_modifier(Modifier::DIM);
            }
            if sp.style.underline {
                st = st.add_modifier(Modifier::UNDERLINED);
            }
            if sp.style.strike {
                st = st.add_modifier(Modifier::CROSSED_OUT);
            }
            Span::styled(sp.text.clone(), st)
        })
        .collect();
    Line::from(spans)
}

#[allow(clippy::too_many_arguments)]
fn render_markdown_ui(
    f: &mut Frame<'_>,
    doc: &RenderedDocument,
    title: &str,
    scroll: usize,
    show_toc: bool,
    toc_selected: usize,
    status_msg: &str,
) {
    let area = f.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .split(area);

    let cols_usize = area.width as usize;
    let body_rows = chunks[1].height.saturating_sub(2) as usize;
    let total_lines = doc.lines.len();
    let pct = if total_lines <= body_rows || total_lines == 0 {
        100
    } else {
        ((scroll * 100) / total_lines.saturating_sub(body_rows).max(1)).min(100)
    };

    // Header bar
    let mmd_badge = if doc.mermaid_blocks.is_empty() {
        String::new()
    } else {
        format!(" · ◇{} Mermaid ", doc.mermaid_blocks.len())
    };
    let header_line = format_footer_bar(
        &format!("M  {title}"),
        &format!("{mmd_badge}{pct}%"),
        cols_usize,
    );
    f.render_widget(
        Paragraph::new(header_line).style(
            Style::default()
                .bg(RColor::Rgb(28, 31, 42))
                .fg(RColor::Rgb(235, 240, 255))
                .add_modifier(Modifier::BOLD),
        ),
        chunks[0],
    );

    // Body area (optional TOC sidebar + scrollable Markdown document)
    let doc_area = if show_toc && area.width >= 72 {
        let body_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(28), Constraint::Min(20)])
            .split(chunks[1]);

        let toc_items: Vec<ListItem<'static>> = if doc.toc.is_empty() {
            vec![ListItem::new(Line::styled(
                " （当前文档无标题）",
                Style::default().fg(RColor::Rgb(130, 136, 155)),
            ))]
        } else {
            doc.toc
                .iter()
                .map(|entry| {
                    let indent = " ".repeat((entry.level.saturating_sub(1) as usize).min(4));
                    ListItem::new(Line::raw(format!("{indent}{}", entry.text)))
                })
                .collect()
        };
        let mut toc_state = ListState::default();
        if !doc.toc.is_empty() {
            toc_state.select(Some(toc_selected.min(doc.toc.len() - 1)));
        }
        let toc_list = List::new(toc_items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(RColor::Rgb(88, 166, 255)))
                    .title(" 目录大纲 (Enter) "),
            )
            .highlight_style(
                Style::default()
                    .bg(RColor::Rgb(44, 64, 96))
                    .fg(RColor::Rgb(245, 247, 255))
                    .add_modifier(Modifier::BOLD),
            );
        f.render_stateful_widget(toc_list, body_chunks[0], &mut toc_state);
        body_chunks[1]
    } else {
        chunks[1]
    };

    let visible_lines: Vec<Line<'static>> = doc
        .lines
        .iter()
        .skip(scroll)
        .take(doc_area.height.saturating_sub(2) as usize)
        .map(styled_line_to_ratatui)
        .collect();

    let doc_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(RColor::Rgb(65, 70, 86)));
    f.render_widget(Paragraph::new(visible_lines).block(doc_block), doc_area);

    if total_lines > body_rows {
        let mut sb_state = ScrollbarState::new(total_lines.saturating_sub(body_rows)).position(scroll);
        f.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .thumb_style(Style::default().fg(RColor::Rgb(100, 140, 210))),
            doc_area,
            &mut sb_state,
        );
    }

    // Footer status bar
    let keys = "[j/k] 滚动  [t] 目录  [m] Mermaid  [e] 编辑器  [w] 独立窗口  [q] 关闭";
    let footer = format_footer_bar(keys, status_msg, cols_usize);
    f.render_widget(
        Paragraph::new(footer).style(
            Style::default()
                .bg(RColor::Rgb(24, 26, 34))
                .fg(RColor::Rgb(166, 173, 200)),
        ),
        chunks[2],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_headings_toc_and_cjk_anchors() {
        let md = "# 架构总览\n\n介绍文字。\n\n## 快速开始 Guide\n\n### 核心接口\n";
        let doc = render_markdown_document(md, 80);
        assert_eq!(doc.toc.len(), 3);
        assert_eq!(doc.toc[0].slug, "架构总览");
        assert_eq!(doc.toc[1].slug, "快速开始-guide");
        assert_eq!(doc.toc[2].level, 3);
        assert_eq!(find_anchor_line(&doc, "#架构总览"), Some(doc.toc[0].line_idx));
        assert_eq!(find_anchor_line(&doc, "快速开始-guide"), Some(doc.toc[1].line_idx));
    }

    #[test]
    fn renders_gfm_table_with_box_borders_and_cjk_alignment() {
        let md = "| 引擎 | 状态 | 说明 |\n|---|---|---|\n| Claude | 运行中 | OK |\n| Codex | 空闲 | Done |\n";
        let doc = render_markdown_document(md, 80);
        let all_text: Vec<String> = doc.lines.iter().map(StyledLine::plain_text).collect();
        let top = all_text.iter().find(|l| l.starts_with('┌')).expect("table top border");
        let bot = all_text.iter().find(|l| l.starts_with('└')).expect("table bottom border");
        // All table rows must have identical display width
        assert_eq!(UnicodeWidthStr::width(top.as_str()), UnicodeWidthStr::width(bot.as_str()));
        for row in all_text.iter().filter(|l| l.starts_with('│')) {
            assert_eq!(UnicodeWidthStr::width(row.as_str()), UnicodeWidthStr::width(top.as_str()));
        }
    }

    #[test]
    fn renders_task_lists_and_extracts_embedded_mermaid() {
        let md = "- [x] 完成渲染\n- [ ] 待测\n\n```mermaid\ngraph TD\n  A-->B\n```\n";
        let doc = render_markdown_document(md, 80);
        let joined = doc
            .lines
            .iter()
            .map(StyledLine::plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("[✓] 完成渲染"));
        assert!(joined.contains("[ ] 待测"));
        assert_eq!(doc.mermaid_blocks.len(), 1);
        assert!(doc.mermaid_blocks[0].code.contains("A-->B"));
    }

    #[test]
    fn truncate_display_respects_cjk_width() {
        let s = truncate_display("中文测试标题ABC", 7);
        assert!(UnicodeWidthStr::width(s.as_str()) <= 7);
        assert!(s.ends_with('…'));
    }

    #[test]
    fn sanitize_and_format_footer_bar_folds_multiline_errors_to_single_row() {
        let err = "跳转失败: rex focus failed:\n\tError: unknown shorthand flag: 'b'\r\nUsage: rex focus";
        let clean = sanitize_single_line(err);
        assert!(!clean.contains('\n'));
        assert!(!clean.contains('\r'));
        assert!(!clean.contains('\t'));
        assert!(clean.contains("unknown shorthand flag"));

        let bar = format_footer_bar("[j/k] 选  [q] 关", err, 48);
        assert!(!bar.contains('\n'));
        assert!(!bar.contains('\r'));
        assert!(UnicodeWidthStr::width(bar.as_str()) <= 48);
    }

    #[test]
    fn markdown_sync_frame_wraps_output_with_dec_mode_2026_markers() {
        let doc = render_markdown_document("# Hello\n\nBody text\n", 80);
        let frame = render_ratatui_sync_frame(80, 20, |f| {
            render_markdown_ui(f, &doc, "README.md", 0, false, 0, "ok");
        })
        .unwrap();
        assert!(frame.starts_with(SYNC_BEGIN));
        assert!(frame.ends_with(SYNC_END));
        let text = String::from_utf8_lossy(&frame);
        assert!(text.contains("README.md"));
        assert!(text.contains("Hello"));
    }

    #[test]
    fn external_open_closes_sidebar_on_ok_and_keeps_open_on_err() {
        let ok_action = resolve_external_open::<(), &str>(Ok(()), "编辑器打开失败");
        assert_eq!(ok_action, ExternalOpenAction::CloseSidebar);

        let err_action =
            resolve_external_open::<(), &str>(Err("spawn failed"), "编辑器打开失败");
        assert_eq!(
            err_action,
            ExternalOpenAction::KeepOpenWithError("编辑器打开失败: spawn failed".into())
        );
    }

    #[test]
    fn window_handoff_preserves_inline_temp_file_on_success_and_cleans_on_failure() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "rexkit-tui-md-handoff-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&tmp_dir).unwrap();

        // Case 1: `w` succeeds -> sidebar closes and temp file is preserved for standalone window
        let ok_file = tmp_dir.join("inline-ok.md");
        fs::write(&ok_file, "# Inline OK").unwrap();
        {
            let mut guard = CleanupGuard::new(Some(ok_file.clone()));
            let action = handle_markdown_window_open(&mut guard, || Ok::<(), &str>(()));
            assert_eq!(action, ExternalOpenAction::CloseSidebar);
        }
        assert!(
            ok_file.exists(),
            "inline temp markdown file must remain readable by standalone window after `w`"
        );

        // Case 2: `w` fails -> sidebar stays open and temp file is still cleaned up on later exit
        let err_file = tmp_dir.join("inline-err.md");
        fs::write(&err_file, "# Inline Err").unwrap();
        {
            let mut guard = CleanupGuard::new(Some(err_file.clone()));
            let action = handle_markdown_window_open(&mut guard, || Err::<(), &str>("ipc down"));
            assert_eq!(
                action,
                ExternalOpenAction::KeepOpenWithError("独立窗口打开失败: ipc down".into())
            );
            assert!(
                err_file.exists(),
                "temp file must stay alive while sidebar remains open"
            );
        }
        assert!(
            !err_file.exists(),
            "temp file should still be removed when sidebar later exits via `q`"
        );

        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
