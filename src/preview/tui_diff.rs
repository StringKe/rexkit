use crate::config::{Config, PreviewMode};
use crate::hub::{DiffAnnotation, DiffFile, DiffSnapshot, HubService};
use crate::preview::tui_md::{
    ExternalOpenAction, SyncTerm, format_footer_bar, resolve_external_open,
};
use crate::preview::{PreviewOpenOptions, open_diff_review_with_opts};
use anyhow::Result;
use chrono::Local;
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, List, ListItem, ListState, Paragraph, Scrollbar,
    ScrollbarOrientation, ScrollbarState,
};
use std::path::PathBuf;
use std::time::Duration;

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

/// Interactive embedded terminal color Diff viewer (`rexkit embed-view diff`) powered by `ratatui`.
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

    let mut term = SyncTerm::enter()?;
    let (mut _cols, mut rows) = term.size();

    let mut snapshot = load_snapshot();
    let mut selected_file: usize = 0;
    let mut scroll: usize = 0;
    let mut focus = DiffFocus::Files;
    let mut status_msg = format!("已加载 {}", Local::now().format("%H:%M:%S"));

    term.draw_sync(|f| {
        render_diff_ui(
            f,
            snapshot.as_ref().ok(),
            snapshot.as_ref().err().map(|e| e.to_string()).as_deref(),
            &display_title,
            selected_file,
            scroll,
            focus,
            &status_msg,
        );
    })?;

    loop {
        if !event::poll(Duration::from_millis(80))? {
            continue;
        }
        let file_count = snapshot.as_ref().map(|s| s.files.len()).unwrap_or(0);
        let current_rows_len = snapshot
            .as_ref()
            .ok()
            .and_then(|s| {
                s.files
                    .get(selected_file)
                    .map(|f| build_diff_rows(f, &s.annotations).len())
            })
            .unwrap_or(0);
        let body_h = rows.saturating_sub(4) as usize;
        let max_scroll = current_rows_len.saturating_sub(body_h.max(1));

        match event::read()? {
            Event::Resize(nc, nr) => {
                _cols = nc;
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
                        selected_file = if fc == 0 {
                            0
                        } else {
                            selected_file.min(fc - 1)
                        };
                        scroll = 0;
                        status_msg = format!("已刷新 {}", Local::now().format("%H:%M:%S"));
                    }
                    KeyCode::Char('w') => {
                        let opts = PreviewOpenOptions {
                            mode: Some(PreviewMode::Window),
                            title: Some(display_title.clone()),
                            ..Default::default()
                        };
                        match resolve_external_open(
                            open_diff_review_with_opts(
                                &path,
                                base_ref.as_deref(),
                                target_agent.as_deref(),
                                opts,
                                &cfg,
                            ),
                            "打开批注窗失败",
                        ) {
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
            render_diff_ui(
                f,
                snapshot.as_ref().ok(),
                snapshot.as_ref().err().map(|e| e.to_string()).as_deref(),
                &display_title,
                selected_file,
                scroll,
                focus,
                &status_msg,
            );
        })?;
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
            fg: Color::Rgb(166, 173, 200),
            bg: None,
            bold: false,
            text: "  [二进制文件变更，跳过逐行展示]".into(),
        });
        return rows;
    }

    if file.hunks.is_empty() {
        rows.push(RenderedDiffRow {
            fg: Color::Rgb(140, 146, 165),
            bg: None,
            bold: false,
            text: "  （无文本行差异）".into(),
        });
        return rows;
    }

    for hunk in &file.hunks {
        rows.push(RenderedDiffRow {
            fg: Color::Rgb(180, 162, 255),
            bg: Some(Color::Rgb(30, 32, 44)),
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
                    Color::Rgb(142, 235, 160),
                    Some(Color::Rgb(22, 46, 30)),
                ),
                "del" | "delete" | "deleted" | "remove" | "-" => (
                    "-",
                    Color::Rgb(255, 148, 148),
                    Some(Color::Rgb(54, 24, 28)),
                ),
                _ => (" ", Color::Rgb(210, 215, 230), None),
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
                        Color::Rgb(110, 180, 120)
                    } else {
                        Color::Rgb(240, 170, 60)
                    };
                    let range = if ann.start_line == ann.end_line {
                        format!("L{}", ann.start_line)
                    } else {
                        format!("L{}-L{}", ann.start_line, ann.end_line)
                    };
                    rows.push(RenderedDiffRow {
                        fg: color,
                        bg: Some(Color::Rgb(42, 36, 24)),
                        bold: !ann.resolved,
                        text: format!(
                            "          [{badge} #{id} {range}] {}",
                            ann.comment,
                            id = ann.id
                        ),
                    });
                }
            }
        }
    }

    rows
}

fn file_status_badge(status: &str) -> (&'static str, Color) {
    match status.to_ascii_lowercase().as_str() {
        "added" | "a" | "untracked" | "?" => ("A", Color::Rgb(63, 185, 80)),
        "deleted" | "d" => ("D", Color::Rgb(248, 81, 73)),
        "renamed" | "r" => ("R", Color::Rgb(167, 139, 250)),
        _ => ("M", Color::Rgb(240, 160, 32)),
    }
}

#[allow(clippy::too_many_arguments)]
fn render_diff_ui(
    f: &mut Frame<'_>,
    snapshot: Option<&DiffSnapshot>,
    err_msg: Option<&str>,
    title: &str,
    selected_file: usize,
    scroll: usize,
    focus: DiffFocus,
    status_msg: &str,
) {
    let area = f.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(4),
            Constraint::Length(1),
        ])
        .split(area);

    // Header
    let header_text = if let Some(s) = snapshot {
        let open_anns = s.annotations.iter().filter(|a| !a.resolved).count();
        format!(
            "± {title}  ({} vs {})  {} 文件  +{} -{}  批注:{}",
            s.branch.as_deref().unwrap_or("HEAD"),
            s.base_ref,
            s.files.len(),
            s.total_additions,
            s.total_deletions,
            open_anns
        )
    } else {
        format!("± {title}")
    };
    f.render_widget(
        Paragraph::new(format_footer_bar(&header_text, "", area.width as usize)).style(
            Style::default()
                .bg(Color::Rgb(28, 31, 42))
                .fg(Color::Rgb(235, 240, 255))
                .add_modifier(Modifier::BOLD),
        ),
        chunks[0],
    );

    if let Some(err) = err_msg {
        f.render_widget(
            Paragraph::new(Line::styled(
                format!(" 无法加载 Diff: {err}"),
                Style::default()
                    .fg(Color::Rgb(248, 81, 73))
                    .add_modifier(Modifier::BOLD),
            ))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(Color::Rgb(248, 81, 73))),
            ),
            chunks[1],
        );
    } else if let Some(snap) = snapshot {
        if snap.files.is_empty() {
            f.render_widget(
                Paragraph::new(format!(" 当前工作区相对 {} 无变更文件", snap.base_ref))
                    .style(Style::default().fg(Color::Rgb(140, 148, 168)))
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .border_type(BorderType::Rounded)
                            .border_style(Style::default().fg(Color::Rgb(65, 70, 86))),
                    ),
                chunks[1],
            );
        } else {
            let hunks_area = if area.width >= 92 {
                let body_chunks = Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([Constraint::Percentage(32), Constraint::Percentage(68)])
                    .split(chunks[1]);

                let items: Vec<ListItem<'static>> = snap
                    .files
                    .iter()
                    .map(|file| {
                        let (st_ch, st_col) = file_status_badge(&file.status);
                        let ann_cnt = snap
                            .annotations
                            .iter()
                            .filter(|a| a.file_path == file.path && !a.resolved)
                            .count();
                        let mut spans = vec![
                            Span::styled(
                                format!("{st_ch} "),
                                Style::default().fg(st_col).add_modifier(Modifier::BOLD),
                            ),
                            Span::raw(file.path.clone()),
                            Span::styled(
                                format!(" +{}", file.additions),
                                Style::default().fg(Color::Rgb(63, 185, 80)),
                            ),
                            Span::styled(
                                format!("/-{}", file.deletions),
                                Style::default().fg(Color::Rgb(248, 81, 73)),
                            ),
                        ];
                        if ann_cnt > 0 {
                            spans.push(Span::styled(
                                format!(" [{ann_cnt}]"),
                                Style::default().fg(Color::Rgb(240, 160, 32)),
                            ));
                        }
                        ListItem::new(Line::from(spans))
                    })
                    .collect();

                let mut list_state = ListState::default();
                list_state.select(Some(selected_file.min(snap.files.len() - 1)));
                let file_border = if focus == DiffFocus::Files {
                    Color::Rgb(88, 166, 255)
                } else {
                    Color::Rgb(65, 70, 86)
                };
                let file_list = List::new(items)
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .border_type(BorderType::Rounded)
                            .border_style(Style::default().fg(file_border))
                            .title(format!(" 变更文件 ({}) ", snap.files.len())),
                    )
                    .highlight_style(
                        Style::default()
                            .bg(if focus == DiffFocus::Files {
                                Color::Rgb(42, 56, 84)
                            } else {
                                Color::Rgb(34, 38, 50)
                            })
                            .fg(Color::Rgb(245, 247, 255))
                            .add_modifier(Modifier::BOLD),
                    );
                f.render_stateful_widget(file_list, body_chunks[0], &mut list_state);
                body_chunks[1]
            } else {
                chunks[1]
            };

            if let Some(cur_file) = snap.files.get(selected_file) {
                let diff_rows = build_diff_rows(cur_file, &snap.annotations);
                let total_rows = diff_rows.len();
                let view_h = hunks_area.height.saturating_sub(2) as usize;
                let lines: Vec<Line<'static>> = diff_rows
                    .iter()
                    .skip(scroll)
                    .take(view_h)
                    .map(|row| {
                        let mut st = Style::default().fg(row.fg);
                        if let Some(bg) = row.bg {
                            st = st.bg(bg);
                        }
                        if row.bold {
                            st = st.add_modifier(Modifier::BOLD);
                        }
                        Line::styled(row.text.clone(), st)
                    })
                    .collect();

                let hunk_border = if focus == DiffFocus::Hunks {
                    Color::Rgb(88, 166, 255)
                } else {
                    Color::Rgb(65, 70, 86)
                };
                f.render_widget(
                    Paragraph::new(lines).block(
                        Block::default()
                            .borders(Borders::ALL)
                            .border_type(BorderType::Rounded)
                            .border_style(Style::default().fg(hunk_border))
                            .title(format!(" {} ", cur_file.path)),
                    ),
                    hunks_area,
                );

                if total_rows > view_h {
                    let mut sb = ScrollbarState::new(total_rows.saturating_sub(view_h)).position(scroll);
                    f.render_stateful_widget(
                        Scrollbar::new(ScrollbarOrientation::VerticalRight)
                            .thumb_style(Style::default().fg(Color::Rgb(100, 140, 210))),
                        hunks_area,
                        &mut sb,
                    );
                }
            }
        }
    }

    // Footer
    let keys = "[Tab] 切栏  [j/k] 滚动  [r] 刷新  [w] 独立窗口  [q] 关闭";
    f.render_widget(
        Paragraph::new(format_footer_bar(keys, status_msg, area.width as usize)).style(
            Style::default()
                .bg(Color::Rgb(24, 26, 34))
                .fg(Color::Rgb(166, 173, 200)),
        ),
        chunks[2],
    );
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

    #[test]
    fn diff_sync_frame_wraps_output_with_dec_mode_2026_markers() {
        use crate::preview::tui_md::{SYNC_BEGIN, SYNC_END, render_ratatui_sync_frame};

        let frame = render_ratatui_sync_frame(90, 22, |f| {
            render_diff_ui(f, None, Some("boom"), "Diff", 0, 0, DiffFocus::Files, "ok");
        })
        .unwrap();
        assert!(frame.starts_with(SYNC_BEGIN));
        assert!(frame.ends_with(SYNC_END));
        let s = String::from_utf8_lossy(&frame);
        assert!(s.contains("boom"));
    }
}
