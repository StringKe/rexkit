use super::*;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyModifiers, MouseEventKind,
};
use ratatui::{
    prelude::*,
    widgets::{Paragraph, Wrap},
};
use std::io::{self, IsTerminal};

pub(super) fn authorize(svc: &HubService, data: &Value, preview: bool) -> Result<Value> {
    let target = required(data, "target")?;
    let mut db = if preview {
        HubStore::read_only(svc.db_path())?
    } else {
        svc.open_store()?
    };
    let tx = db.conn_mut().transaction_with_behavior(if preview {
        TransactionBehavior::Deferred
    } else {
        TransactionBehavior::Immediate
    })?;
    ensure!(active(&tx)?, "未启用");
    guard(&tx, true)?;
    let row = delivery::resolve_target_from_list(&svc.rex_client().list_layout_blocks()?, target)?
        .context("未找到显示窗口")?;
    ensure!(
        row.block_id == target || row.block_label == target || row.window_label == target,
        "请指定唯一显示窗口"
    );
    let p = svc
        .rex_client()
        .terminal_process(&row.session_id, &row.block_id)?;
    let view = p.foreground.or(p.child).context("看板进程未就绪")?;
    ensure!(
        view.name == "rexkit" || view.path.ends_with("/rexkit"),
        "仅能指定 RexKit 看板进程"
    );
    if !preview {
        tx.execute(
            "INSERT OR REPLACE INTO desk_display(id,block_id,pid,session_id) VALUES(1,?1,?2,?3)",
            params![row.block_id, view.pid, row.session_id],
        )?;
        record(&tx, &who()?, "display", "desk", data)?;
        tx.commit()?;
    }
    Ok(json!({"preview":preview,"display":!preview,"pid":view.pid}))
}

fn text(v: &Value) -> String {
    v.as_str()
        .unwrap_or("—")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}
fn label(item: &Value) -> (&'static str, Color) {
    if item["next_owner"].is_string() {
        return ("待接收", Color::LightYellow);
    }
    if item["unconfirmed"]
        .as_array()
        .is_some_and(|a| !a.is_empty())
    {
        return ("待查实", Color::LightRed);
    }
    match item["state"].as_str().unwrap_or_default() {
        "paused" => ("已暂停", Color::LightRed),
        "waiting" => ("等条件", Color::Yellow),
        "review" => ("待验收", Color::Cyan),
        "release" => ("待发布", Color::Cyan),
        "verify" => ("待读回", Color::LightCyan),
        "doing" => ("进行中", Color::Green),
        "queued" => ("排队中", Color::Gray),
        "cancelled" => ("已取消", Color::DarkGray),
        "done" => ("已完成", Color::DarkGray),
        _ => ("待核实", Color::LightRed),
    }
}

fn draw(f: &mut Frame<'_>, view: &Value, index: usize, offset: usize, detail: bool, note: &str) {
    let area = f.area();
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(area);
    let items = view["tasks"]
        .as_array()
        .map(|v| v.as_slice())
        .unwrap_or_default();
    let hand = items.iter().filter(|i| i["next_owner"].is_string()).count();
    let active = items.iter().filter(|i| i["state"] == "doing").count();
    let titles = vec![
        Line::from(vec![
            Span::styled(
                "  工作进度  ",
                Style::new().bg(Color::Cyan).fg(Color::Black).bold(),
            ),
            Span::styled(
                format!(
                    "   {} 项    {} 待签收    {} 开发中   上限 {} / {}    变更 #{}",
                    items.len(),
                    hand,
                    active,
                    view["limits"]["global"],
                    view["limits"]["project"],
                    view["seq"]
                ),
                Style::new().fg(Color::Gray),
            ),
        ]),
        Line::from(format!("  {note}")).fg(Color::LightYellow),
    ];
    f.render_widget(Paragraph::new(titles), header);
    if detail && index < items.len() {
        let i = &items[index];
        let mut lines = vec![
            Line::from(format!(
                "  {}   ·   {}   ·   {}",
                text(&i["project"]),
                text(&i["title"]),
                label(i).0
            ))
            .fg(Color::Cyan)
            .bold(),
        ];
        for (key, v) in [
            ("负责人", &i["owner"]),
            ("交给", &i["next_owner"]),
            ("下一步", &i["spec"]["next"]),
            ("等待", &i["waiting"]),
            ("候选", &i["candidate"]),
            ("验收", &i["spec"]["acceptance"]),
            ("限制", &i["spec"]["limits"]),
            ("证据", &i["evidence"]),
            ("来源", &i["spec"]["source"]),
            ("任务号", &i["task_id"]),
        ] {
            if v.is_string() {
                lines.push(Line::from(vec![
                    Span::styled(format!("  {key}  "), Style::new().fg(Color::DarkGray)),
                    Span::raw(text(v)),
                ]));
            }
        }
        f.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .scroll((offset as u16, 0)),
            body,
        );
    } else {
        let mut lines = vec![];
        for (n, i) in items
            .iter()
            .enumerate()
            .skip(offset)
            .take(body.height as usize)
        {
            let (title, color) = label(i);
            let mut row = Line::from(vec![
                Span::styled(format!("  {title}  "), Style::new().fg(color)),
                Span::raw(format!("{}   {}", text(&i["project"]), text(&i["title"]))),
                Span::styled(
                    format!("    {}", text(&i["owner"])),
                    Style::new().fg(Color::Gray),
                ),
            ]);
            if n == index {
                row = row.style(Style::new().bg(Color::Rgb(40, 64, 83)).bold())
            }
            lines.push(row);
        }
        f.render_widget(Paragraph::new(lines), body);
    }
    let help = if detail {
        "  Esc 返回    ↑↓ 滚动    f 前往负责人    r 刷新    q 退出"
    } else {
        "  ↑↓ 选择    回车或点击查看    f 前往负责人    r 刷新    a 含已结束    q 退出"
    };
    f.render_widget(
        Paragraph::new(help).fg(Color::Black).bg(Color::Gray),
        footer,
    );
}

impl HubService {
    fn display_view(&self, all: bool, focus: Option<&str>) -> Result<Value> {
        let mut store = HubStore::read_only(self.db_path())?;
        let tx = store.conn_mut().transaction()?;
        ensure!(active(&tx)?, "等待启用");
        ensure!(
            tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM desk_display WHERE block_id=?1 AND pid=?2)",
                params![who()?, std::process::id()],
                |r| r.get::<_, bool>(0)
            )?,
            "等待调度台绑定看板进程。完成后按 r 刷新"
        );
        if let Some(id) = focus {
            let (sid,bid):(String,String)=tx.query_row("SELECT session_id,block_id FROM desk_roles r JOIN desk_work w ON w.owner=r.name WHERE w.task_id=?1",[id],|r|Ok((r.get(0)?,r.get(1)?)))?;
            scope::Scope::load()?.verify(self.rex_client(), &sid, &bid)?;
            self.rex_client().focus_block(&sid, &bid)?;
        }
        let mut result = json!({"seq":watermark(&tx)?});
        work::board(&tx, &mut result, None, all)?;
        Ok(result)
    }
    pub fn desk_screen(&self) -> Result<()> {
        ensure!(
            io::stdout().is_terminal() && io::stdin().is_terminal(),
            "需要交互终端"
        );
        let mut terminal = ratatui::try_init()?;
        let result = (|| -> Result<()> {
            crossterm::execute!(io::stdout(), EnableMouseCapture)?;
            let (mut index, mut detail, mut all, mut scroll) = (0usize, false, false, 0usize);
            let mut note = String::new();
            let mut focus = None::<String>;
            loop {
                let view = match self.display_view(all, focus.take().as_deref()) {
                    Ok(v) => v,
                    Err(e) => {
                        note = e.to_string();
                        json!({})
                    }
                };
                let items = view["tasks"]
                    .as_array()
                    .map(|v| v.as_slice())
                    .unwrap_or_default();
                index = index.min(items.len().saturating_sub(1));
                let height = terminal.size()?.height.saturating_sub(3).max(1) as usize;
                let top = if detail {
                    scroll
                } else {
                    index / height * height
                };
                terminal.draw(|f| draw(f, &view, index, top, detail, &note))?;
                note.clear();
                let code = match event::read()? {
                    Event::Key(key)
                        if key.modifiers.contains(KeyModifiers::CONTROL)
                            && key.code == KeyCode::Char('c') =>
                    {
                        break;
                    }
                    Event::Key(key) if key.kind != event::KeyEventKind::Release => key.code,
                    Event::Mouse(m) => match m.kind {
                        MouseEventKind::Down(_)
                            if !detail && m.row >= 2 && (m.row as usize) < height + 2 =>
                        {
                            let n = top + m.row as usize - 2;
                            if n < items.len() {
                                index = n;
                                detail = true;
                                scroll = 0;
                            }
                            continue;
                        }
                        MouseEventKind::ScrollUp => KeyCode::Up,
                        MouseEventKind::ScrollDown => KeyCode::Down,
                        _ => continue,
                    },
                    _ => continue,
                };
                match code {
                    KeyCode::Char('q') => break,
                    KeyCode::Char('a') => {
                        all = !all;
                        detail = false;
                        index = 0;
                    }
                    KeyCode::Char('f') if index < items.len() => {
                        focus = Some(text(&items[index]["task_id"]))
                    }
                    KeyCode::Esc => detail = false,
                    KeyCode::Enter => {
                        detail = !detail;
                        scroll = 0;
                    }
                    KeyCode::Down if detail => scroll = (scroll + 1).min(100),
                    KeyCode::Up if detail => scroll = scroll.saturating_sub(1),
                    KeyCode::Down => index += 1,
                    KeyCode::Up => index = index.saturating_sub(1),
                    _ => {}
                }
            }
            Ok(())
        })();
        let _ = crossterm::execute!(io::stdout(), DisableMouseCapture);
        ratatui::restore();
        result
    }
}
