use crate::config::{Config, PreviewMode};
use crate::hub::{DiffAnnotation, DiffFile, DiffSnapshot, HubService};
use crate::preview::tui_md::truncate_display;
use crate::preview::{PreviewOpenOptions, open_diff_review_with_opts};
use anyhow::{Context, Result};
use chrono::Local;
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseEventKind,
};
use crossterm::execute;
use crossterm::style::{
    Attribute, Color, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor,
};
use crossterm::terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::time::Duration;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffFocus {
    Files,
    Hunks,
}

#[derive(Debug, Clone)]
struct RenderedDiffRow {
    fg: Color,
    bg: Option<Color>,
    bold: bool,
    text: String,
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode().context("failed to enable raw terminal mode")?;
        let mut out = io::stdout();
        execute!(out, EnterAlternateScreen, EnableMouseCapture, Hide)?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut out = io::stdout();
        let _ = execute!(out, Show, DisableMouseCapture, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

/// Interactive embedded terminal color Diff viewer (`rexkit embed-view diff`).
/// Press `w` to pop out the full WKWebView line-annotation & batch-send window.
pub fn run_embed_diff(
    path: PathBuf,
    base_ref: Option<String>,
    target_agent: Option<String>,
    title: Option<String>,
    cfg: Config,
) -> Result<()> {
    let path_str = path.to_string_lossy().into_owned();
    let display_title = title.unwrap_or_else(|| {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Diff");
        format!("Diff · {name}")
    });

    let load_snapshot = || -> Result<DiffSnapshot> {
        let svc = HubService::new(cfg.clone())?;
        svc.diff_collect(&path_str, base_ref.as_deref())
    };

    let _term = TerminalGuard::enter()?;
    let (mut cols, mut rows) = terminal::size().unwrap_or((110, 34));

    let mut snapshot = load_snapshot();
    let mut selected_file: usize = 0;
    let mut scroll: usize = 0;
    let mut focus = DiffFocus::Files;
    let mut status_msg = format!("已加载 {}", Local::now().format("%H:%M:%S"));

    draw_diff_screen(
        snapshot.as_ref().ok(),
        snapshot.as_ref().err().map(|e| e.to_string()).as_deref(),
        &display_title,
        selected_file,
        scroll,
        focus,
        &status_msg,
        cols,
        rows,
    )?;

    loop {
        if !event::poll(Duration::from_millis(80))? {
            continue;
        }
        let file_count = snapshot.as_ref().map(|s| s.files.len()).unwrap_or(0);
        let current_rows_len = snapshot
            .as_ref()
            .ok()
            .and_then(|s| s.files.get(selected_file).map(|f| build_diff_rows(f, &s.annotations).len()))
            .unwrap_or(0);
        let body_h = rows.saturating_sub(2) as usize;
        let max_scroll = current_rows_len.saturating_sub(body_h.max(1));

        match event::read()? {
            Event::Resize(nc, nr) => {
                cols = nc;
                rows = nr;
            }
            Event::Mouse(me) => match me.kind {
                MouseEventKind::ScrollDown => {
                    if focus == DiffFocus::Files && file_count > 0 {
                        selected_file = (selected_file + 1).min(file_count - 1);
                        scroll = 0;
                    } else {
                        scroll = (scroll + 3).min(max_scroll);
                    }
                }
                MouseEventKind::ScrollUp => {
                    if focus == DiffFocus::Files && file_count > 0 {
                        selected_file = selected_file.saturating_sub(1);
                        scroll = 0;
                    } else {
                        scroll = scroll.saturating_sub(3);
                    }
                }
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
                    KeyCode::Char('q') | KeyCode::Esc => break,
                    KeyCode::Tab => {
                        focus = match focus {
                            DiffFocus::Files => DiffFocus::Hunks,
                            DiffFocus::Hunks => DiffFocus::Files,
                        };
                    }
                    KeyCode::Char('h') | KeyCode::Left => focus = DiffFocus::Files,
                    KeyCode::Char('l') | KeyCode::Right | KeyCode::Enter => {
                        focus = DiffFocus::Hunks;
                    }
                    KeyCode::Char('j') | KeyCode::Down => {
                        if focus == DiffFocus::Files && file_count > 0 {
                            selected_file = (selected_file + 1).min(file_count - 1);
                            scroll = 0;
                        } else {
                            scroll = (scroll + 1).min(max_scroll);
                        }
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        if focus == DiffFocus::Files && file_count > 0 {
                            selected_file = selected_file.saturating_sub(1);
                            scroll = 0;
                        } else {
                            scroll = scroll.saturating_sub(1);
                        }
                    }
                    KeyCode::Char(' ') | KeyCode::PageDown => {
                        scroll = (scroll + body_h.saturating_sub(2).max(1)).min(max_scroll);
                    }
                    KeyCode::Char('b') | KeyCode::PageUp => {
                        scroll = scroll.saturating_sub(body_h.saturating_sub(2).max(1));
                    }
                    KeyCode::Char('r') => {
                        snapshot = load_snapshot();
                        let fc = snapshot.as_ref().map(|s| s.files.len()).unwrap_or(0);
                        if fc == 0 {
                            selected_file = 0;
                        } else {
                            selected_file = selected_file.min(fc - 1);
                        }
                        scroll = 0;
                        status_msg = format!("已刷新 {}", Local::now().format("%H:%M:%S"));
                    }
                    KeyCode::Char('w') => {
                        let opts = PreviewOpenOptions {
                            mode: Some(PreviewMode::Window),
                            title: Some(display_title.clone()),
                            ..Default::default()
                        };
                        match open_diff_review_with_opts(
                            &path,
                            base_ref.as_deref(),
                            target_agent.as_deref(),
                            opts,
                            &cfg,
                        ) {
                            Ok(_) => status_msg = "已在独立 WKWebView 窗口打开行级批注器".into(),
                            Err(err) => status_msg = format!("打开批注窗失败: {err}"),
                        }
                    }
                    _ => continue,
                }
            }
            _ => continue,
        }

        draw_diff_screen(
            snapshot.as_ref().ok(),
            snapshot.as_ref().err().map(|e| e.to_string()).as_deref(),
            &display_title,
            selected_file,
            scroll,
            focus,
            &status_msg,
            cols,
            rows,
        )?;
    }

    Ok(())
}

fn build_diff_rows(file: &DiffFile, annotations: &[DiffAnnotation]) -> Vec<RenderedDiffRow> {
    let mut rows = Vec::new();
    let file_anns: Vec<&DiffAnnotation> = annotations
        .iter()
        .filter(|a| a.file_path == file.path)
        .collect();

    if file.is_binary {
        rows.push(RenderedDiffRow {
            fg: Color::Rgb { r: 166, g: 173, b: 200 },
            bg: None,
            bold: false,
            text: "  [二进制文件变更，跳过逐行展示]".into(),
        });
        return rows;
    }

    if file.hunks.is_empty() {
        rows.push(RenderedDiffRow {
            fg: Color::Rgb { r: 140, g: 146, b: 165 },
            bg: None,
            bold: false,
            text: "  （无文本行差异）".into(),
        });
        return rows;
    }

    for hunk in &file.hunks {
        rows.push(RenderedDiffRow {
            fg: Color::Rgb { r: 180, g: 162, b: 255 },
            bg: Some(Color::Rgb { r: 30, g: 32, b: 44 }),
            bold: true,
            text: format!(" {}", hunk.header),
        });

        for line in &hunk.lines {
            let old_s = line
                .old_line
                .map(|n| format!("{n:>4}"))
                .unwrap_or_else(|| "    ".into());
            let new_s = line
                .new_line
                .map(|n| format!("{n:>4}"))
                .unwrap_or_else(|| "    ".into());

            let (prefix, fg, bg) = match line.kind.as_str() {
                "add" | "added" | "+" => (
                    "+",
                    Color::Rgb { r: 142, g: 235, b: 160 },
                    Some(Color::Rgb { r: 22, g: 46, b: 30 }),
                ),
                "del" | "delete" | "deleted" | "remove" | "-" => (
                    "-",
                    Color::Rgb { r: 255, g: 148, b: 148 },
                    Some(Color::Rgb { r: 54, g: 24, b: 28 }),
                ),
                _ => (" ", Color::Rgb { r: 210, g: 215, b: 230 }, None),
            };

            rows.push(RenderedDiffRow {
                fg,
                bg,
                bold: false,
                text: format!("{old_s} {new_s} {prefix} {}", line.content),
            });

            if let Some(new_ln) = line.new_line {
                for ann in file_anns.iter().filter(|a| a.end_line == new_ln) {
                    let badge = if ann.resolved { "已解决" } else { "批注" };
                    let color = if ann.resolved {
                        Color::Rgb { r: 110, g: 180, b: 120 }
                    } else {
                        Color::Rgb { r: 240, g: 170, b: 60 }
                    };
                    let range = if ann.start_line == ann.end_line {
                        format!("L{}", ann.start_line)
                    } else {
                        format!("L{}-L{}", ann.start_line, ann.end_line)
                    };
                    rows.push(RenderedDiffRow {
                        fg: color,
                        bg: Some(Color::Rgb { r: 42, g: 36, b: 24 }),
                        bold: !ann.resolved,
                        text: format!("          [{badge} #{id} {range}] {}", ann.comment, id = ann.id),
                    });
                }
            }
        }
    }

    rows
}

fn file_status_badge(status: &str) -> (&'static str, Color) {
    match status.to_ascii_lowercase().as_str() {
        "added" | "a" | "untracked" | "?" => ("A", Color::Rgb { r: 63, g: 185, b: 80 }),
        "deleted" | "d" => ("D", Color::Rgb { r: 248, g: 81, b: 73 }),
        "renamed" | "r" => ("R", Color::Rgb { r: 167, g: 139, b: 250 }),
        _ => ("M", Color::Rgb { r: 240, g: 160, b: 32 }),
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_diff_screen(
    snapshot: Option<&DiffSnapshot>,
    err_msg: Option<&str>,
    title: &str,
    selected_file: usize,
    scroll: usize,
    focus: DiffFocus,
    status_msg: &str,
    cols: u16,
    rows: u16,
) -> Result<()> {
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    let cols_u = cols as usize;
    let body_rows = rows.saturating_sub(2) as usize;

    // Header
    execute!(
        out,
        MoveTo(0, 0),
        SetBackgroundColor(Color::Rgb { r: 28, g: 31, b: 42 }),
        SetForegroundColor(Color::Rgb { r: 235, g: 240, b: 255 }),
        SetAttribute(Attribute::Bold)
    )?;
    let header_text = if let Some(s) = snapshot {
        let open_anns = s.annotations.iter().filter(|a| !a.resolved).count();
        format!(
            " ± {title}  ({} vs {})  {} 文件  +{} -{}  批注:{} ",
            s.branch.as_deref().unwrap_or("HEAD"),
            s.base_ref,
            s.files.len(),
            s.total_additions,
            s.total_deletions,
            open_anns
        )
    } else {
        format!(" ± {title} ")
    };
    let clipped_h = truncate_display(&header_text, cols_u);
    let pad_h = cols_u.saturating_sub(UnicodeWidthStr::width(clipped_h.as_str()));
    write!(out, "{clipped_h}{}", " ".repeat(pad_h))?;
    execute!(out, SetAttribute(Attribute::Reset), ResetColor)?;

    for r in 0..body_rows {
        execute!(out, MoveTo(0, (r + 1) as u16), Clear(ClearType::CurrentLine))?;
    }

    if let Some(err) = err_msg {
        execute!(
            out,
            MoveTo(2, 2),
            SetForegroundColor(Color::Rgb { r: 248, g: 81, b: 73 }),
            SetAttribute(Attribute::Bold)
        )?;
        write!(out, "无法加载 Diff: {}", truncate_display(err, cols_u.saturating_sub(16)))?;
        execute!(out, SetAttribute(Attribute::Reset), ResetColor)?;
    } else if let Some(snap) = snapshot {
        if snap.files.is_empty() {
            execute!(
                out,
                MoveTo(2, 2),
                SetForegroundColor(Color::Rgb { r: 140, g: 148, b: 168 })
            )?;
            write!(out, "当前工作区相对 {} 无变更文件", snap.base_ref)?;
            execute!(out, ResetColor)?;
        } else {
            let left_w = if cols >= 92 {
                ((cols_u * 32) / 100).clamp(26, 42)
            } else {
                0
            };
            let right_x = if left_w > 0 { left_w + 1 } else { 0 };
            let right_w = cols_u.saturating_sub(right_x);

            if left_w > 0 {
                let list_scroll = if selected_file >= body_rows {
                    selected_file + 1 - body_rows
                } else {
                    0
                };
                for (i, file) in snap.files.iter().skip(list_scroll).take(body_rows).enumerate() {
                    let abs_idx = list_scroll + i;
                    let is_sel = abs_idx == selected_file;
                    execute!(out, MoveTo(0, (i + 1) as u16))?;
                    if is_sel {
                        let bg = if focus == DiffFocus::Files {
                            Color::Rgb { r: 42, g: 56, b: 84 }
                        } else {
                            Color::Rgb { r: 34, g: 38, b: 50 }
                        };
                        execute!(out, SetBackgroundColor(bg))?;
                    }
                    let (st_ch, st_col) = file_status_badge(&file.status);
                    let ann_cnt = snap
                        .annotations
                        .iter()
                        .filter(|a| a.file_path == file.path && !a.resolved)
                        .count();
                    let stats = if ann_cnt > 0 {
                        format!(" +{}/-{} [{}]", file.additions, file.deletions, ann_cnt)
                    } else {
                        format!(" +{}/-{}", file.additions, file.deletions)
                    };
                    execute!(out, SetForegroundColor(st_col), SetAttribute(Attribute::Bold))?;
                    write!(out, " {st_ch} ")?;
                    execute!(out, SetAttribute(Attribute::Reset))?;
                    if is_sel {
                        let bg = if focus == DiffFocus::Files {
                            Color::Rgb { r: 42, g: 56, b: 84 }
                        } else {
                            Color::Rgb { r: 34, g: 38, b: 50 }
                        };
                        execute!(out, SetBackgroundColor(bg), SetForegroundColor(Color::Rgb { r: 245, g: 247, b: 255 }))?;
                    } else {
                        execute!(out, SetForegroundColor(Color::Rgb { r: 210, g: 215, b: 230 }))?;
                    }
                    let rem = left_w.saturating_sub(3);
                    let line_txt = format!("{}{}", file.path, stats);
                    let clipped = truncate_display(&line_txt, rem);
                    let pad = rem.saturating_sub(UnicodeWidthStr::width(clipped.as_str()));
                    write!(out, "{clipped}{}", " ".repeat(pad))?;
                    execute!(out, ResetColor)?;
                }

                for r in 0..body_rows {
                    execute!(
                        out,
                        MoveTo(left_w as u16, (r + 1) as u16),
                        SetForegroundColor(Color::Rgb { r: 65, g: 70, b: 86 })
                    )?;
                    write!(out, "│")?;
                    execute!(out, ResetColor)?;
                }
            }

            if let Some(cur_file) = snap.files.get(selected_file) {
                let diff_rows = build_diff_rows(cur_file, &snap.annotations);
                for (i, row) in diff_rows.iter().skip(scroll).take(body_rows).enumerate() {
                    execute!(out, MoveTo(right_x as u16, (i + 1) as u16))?;
                    if let Some(bg) = row.bg {
                        execute!(out, SetBackgroundColor(bg))?;
                    }
                    execute!(out, SetForegroundColor(row.fg))?;
                    if row.bold {
                        execute!(out, SetAttribute(Attribute::Bold))?;
                    }
                    let clipped = truncate_display(&row.text, right_w);
                    let pad = right_w.saturating_sub(UnicodeWidthStr::width(clipped.as_str()));
                    write!(out, "{clipped}{}", " ".repeat(pad))?;
                    execute!(out, SetAttribute(Attribute::Reset), ResetColor)?;
                }
            }
        }
    }

    // Footer
    execute!(
        out,
        MoveTo(0, rows.saturating_sub(1)),
        Clear(ClearType::CurrentLine),
        SetBackgroundColor(Color::Rgb { r: 24, g: 26, b: 34 }),
        SetForegroundColor(Color::Rgb { r: 166, g: 173, b: 200 })
    )?;
    let keys = " [Tab] 切栏  [j/k] 滚动  [r] 刷新  [w] 独立窗行级批注与回传  [q] 关闭";
    let right_f = format!(" {status_msg} ");
    let fill_f = cols_u.saturating_sub(
        UnicodeWidthStr::width(keys) + UnicodeWidthStr::width(right_f.as_str()),
    );
    write!(
        out,
        "{}{}{}",
        truncate_display(keys, cols_u),
        " ".repeat(fill_f),
        truncate_display(&right_f, cols_u.saturating_sub(UnicodeWidthStr::width(keys)))
    )?;
    execute!(out, ResetColor)?;
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::{DiffHunk, DiffLine};

    #[test]
    fn build_diff_rows_injects_annotations_after_target_end_line() {
        let file = DiffFile {
            path: "src/main.rs".into(),
            status: "modified".into(),
            additions: 1,
            deletions: 0,
            is_binary: false,
            hunks: vec![DiffHunk {
                header: "@@ -1,2 +1,3 @@".into(),
                old_start: 1,
                new_start: 1,
                lines: vec![
                    DiffLine {
                        kind: "context".into(),
                        old_line: Some(1),
                        new_line: Some(1),
                        content: "fn main() {".into(),
                    },
                    DiffLine {
                        kind: "add".into(),
                        old_line: None,
                        new_line: Some(2),
                        content: "    println!(\"hi\");".into(),
                    },
                ],
            }],
        };
        let anns = vec![DiffAnnotation {
            id: 7,
            repo_root: "/tmp/repo".into(),
            file_path: "src/main.rs".into(),
            start_line: 2,
            end_line: 2,
            comment: "改用 tracing".into(),
            resolved: false,
            created_at: "2026-12-22T00:00:00Z".into(),
        }];

        let rows = build_diff_rows(&file, &anns);
        assert_eq!(rows.len(), 4);
        assert!(rows[0].text.contains("@@ -1,2 +1,3 @@"));
        assert!(rows[2].text.contains("+     println!"));
        assert!(rows[3].text.contains("[批注 #7 L2] 改用 tracing"));
    }
}
