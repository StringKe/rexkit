use super::*;
use crate::hub::scope::Binding;
use crate::rex_client::{FlatBlock, RexClient};
use std::process::Command;

/// 确认登记过的进程已退出，或该进程号已属于另一个进程。
pub(super) fn ensure_exited(pid: u32, stamp: Option<&str>) -> Result<()> {
    let ps = Command::new("/bin/ps")
        .env("LC_ALL", "C")
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        .output()?;
    let current = String::from_utf8(ps.stdout)?;
    let current = current.trim();
    ensure!(
        (ps.status.code() == Some(1) && current.is_empty() && ps.stderr.is_empty())
            || (ps.status.success()
                && !current.is_empty()
                && stamp.is_some_and(|s| s.trim() != current)),
        "原进程 {pid} 仍在运行或状况未明"
    );
    Ok(())
}

pub(super) fn ensure_no_agent(rex: &RexClient, layout: &[FlatBlock], bid: &str) -> Result<()> {
    if let Some(b) = layout.iter().find(|b| b.block_id == bid) {
        let process = rex.terminal_process(&b.session_id, bid)?;
        ensure!(
            scope::process_identity(&process).is_none(),
            "原窗格有另一在运行的 AI，需先核查"
        );
    }
    Ok(())
}

fn forked(pid: u32) -> Result<bool> {
    let ps = Command::new("/bin/ps")
        .args(["-ww", "-p", &pid.to_string(), "-o", "command="])
        .output()?;
    ensure!(ps.status.success(), "无法核实新进程的启动参数");
    Ok(String::from_utf8_lossy(&ps.stdout)
        .split_whitespace()
        .any(|a| a == "--fork-session" || a == "fork"))
}

fn live_session(
    rex: &RexClient,
    b: &FlatBlock,
) -> Option<(super::super::discovery::Engine, String)> {
    let process = rex.terminal_process(&b.session_id, &b.block_id).ok()?;
    let (engine, _) = scope::process_identity(&process)?;
    let records = rex
        .terminal_resume_records(&b.session_id, &b.block_id)
        .ok()?;
    Some((engine, scope::selected_session(&records.records, engine)?))
}

struct Seat {
    name: String,
    old: String,
    epoch: i64,
}

/// 用旧绑定记录里的引擎会话找出新窗格应接续的角色。没有对应角色时返回 None。
fn evidence(
    db: &Connection,
    known: &std::collections::HashMap<String, Binding>,
    new: &Binding,
) -> Result<Option<(Seat, Binding)>> {
    let Some(id) = new.engine_session_id.as_deref() else {
        return Ok(None);
    };
    let mut found: Vec<(Seat, Binding)> = Vec::new();
    for b in known.values() {
        if b.engine != new.engine
            || b.engine_session_id.as_deref() != Some(id)
            || (b.block_id == new.block_id
                && b.pid == new.pid
                && b.process_started_at == new.process_started_at)
        {
            continue;
        }
        let row = db
            .query_row(
                "SELECT r.name,r.block_id,r.epoch FROM desk_roles r JOIN desk_alias a USING(name)
                 WHERE a.alias=?1 AND r.block_id IN (?1,?2)",
                [&b.block_id, &new.block_id],
                |r| {
                    Ok(Seat {
                        name: r.get(0)?,
                        old: r.get(1)?,
                        epoch: r.get(2)?,
                    })
                },
            )
            .optional()?;
        if let Some(seat) = row {
            found.push((seat, b.clone()));
        }
    }
    let Some((seat, binding)) = found.pop() else {
        return Ok(None);
    };
    ensure!(
        found.iter().all(|(s, _)| s.name == seat.name),
        "同一引擎会话对应多个角色，请由调度台用 desk rebind 指定"
    );
    for (_, b) in &found {
        ensure_exited(b.pid, b.process_started_at.as_deref())?;
    }
    Ok(Some((seat, binding)))
}

fn free(db: &Connection, seat: &Seat, bid: &str) -> Result<()> {
    ensure!(
        super::seat(db, bid)?.is_none_or(|(name, _, _, _)| name == seat.name)
            && !db.query_row(
                "SELECT EXISTS(SELECT 1 FROM desk_transfer WHERE target=?1 UNION ALL
                 SELECT 1 FROM orch_dispatches WHERE block_id=?1 AND status='running')",
                [bid],
                |r| r.get::<_, bool>(0)
            )?,
        "新窗格已有其他职责、候选或派发"
    );
    if let Some(owner) = route(db, bid)? {
        ensure!(owner == seat.old, "新窗格属于其他角色的历史地址");
    }
    Ok(())
}

fn move_seat(
    svc: &HubService,
    seat: &Seat,
    binding: &Value,
    actor: &str,
    details: Value,
    takeover: bool,
) -> Result<Value> {
    let bid = required(binding, "block_id")?;
    let sid = required(binding, "session_id")?;
    let mut db = svc.open_store()?;
    let tx = db
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    free(&tx, seat, bid)?;
    let moved = tx.execute(
        "UPDATE desk_roles SET block_id=?1,session_id=?2 WHERE name=?3 AND epoch=?4 AND block_id=?5",
        params![bid, sid, seat.name, seat.epoch, seat.old],
    )?;
    ensure!(moved == 1, "角色已被转移");
    if takeover {
        tx.execute(
            "UPDATE desk_roles SET epoch=epoch+1,acknowledged=NULL,receipt=NULL WHERE name=?1",
            [&seat.name],
        )?;
    }
    bind_alias(&tx, bid, &seat.name)?;
    let runs = orchestration::rebind_coordinator(&tx, &seat.old, bid, sid)?;
    let mail = tx.execute(
        "UPDATE orch_messages SET to_addr=?1 WHERE acked_at IS NULL
         AND to_addr IN (SELECT alias FROM desk_alias WHERE name=?2) AND to_addr<>?1",
        params![bid, seat.name],
    )?;
    if !takeover {
        tx.execute(
            "UPDATE OR IGNORE desk_receipts SET actor=?1 WHERE actor=?2",
            [bid, seat.old.as_str()],
        )?;
    }
    let seq = record(&tx, actor, "rebind", &seat.name, &details)?;
    let rex = svc.rex_client();
    scope_file::edit(
        false,
        |list| {
            list.retain(|v| {
                v["block_id"] != bid
                    && v["block_id"] != seat.old
                    && !(v["engine"] == binding["engine"]
                        && v["engine_session_id"].is_string()
                        && v["engine_session_id"] == binding["engine_session_id"])
            });
            list.push(binding.clone());
            Ok(())
        },
        |next| {
            next.verify(rex, sid, bid)?;
            tx.commit()?;
            Ok(())
        },
    )?;
    Ok(json!({"name":seat.name,"from":seat.old,"to":bid,
        "epoch":seat.epoch + i64::from(takeover),"runs":runs,"redirected":mail,"seq":seq}))
}

/// 同一引擎会话换了窗格或进程时接续原角色。没有可接续的角色返回 None，证据不足返回错误。
fn follow(svc: &HubService, layout: &[FlatBlock], block: &FlatBlock) -> Result<Option<Value>> {
    let rex = svc.rex_client();
    let binding = scope::identify(rex, block)?;
    let new: Binding = serde_json::from_value(binding.clone())?;
    let known = scope_file::latest_bindings()?;
    let (seat, old) = {
        let db = HubStore::read_only(svc.db_path())?;
        let Some((seat, old)) = evidence(db.conn(), &known, &new)? else {
            return Ok(None);
        };
        (seat, old)
    };
    ensure_exited(old.pid, old.process_started_at.as_deref())?;
    if old.block_id != new.block_id {
        ensure_no_agent(rex, layout, &old.block_id)?;
    }
    ensure!(!forked(new.pid)?, "新窗格是分叉出的会话，不能接续原角色");
    let id = new.engine_session_id.clone().unwrap_or_default();
    ensure!(
        !layout
            .iter()
            .filter(|b| b.block_id != new.block_id)
            .any(|b| live_session(rex, b).is_some_and(|(e, s)| e == new.engine && s == id)),
        "另有在线窗格打开了同一会话，无法判断由谁接续"
    );
    let details = json!({"from":seat.old,"to":new.block_id,"engine":binding["engine"],
        "engine_session_id":id,"old_pid":old.pid,"new_pid":new.pid,"basis":"same-engine-session"});
    let done = move_seat(svc, &seat, &binding, &new.block_id, details, false)?;
    scope::Scope::load()?.verify(rex, &new.session_id, &new.block_id)?;
    Ok(Some(done))
}

fn enabled(svc: &HubService) -> Result<bool> {
    Ok(svc.db_path().is_file()
        && active(HubStore::read_only(svc.db_path())?.conn())?
        && scope::Scope::load()?.is_restricted())
}

/// 当前窗格重启后接续原角色。
pub(super) fn follow_self(svc: &HubService, explicit: bool) -> Result<Option<Value>> {
    let Ok(actor) = who() else {
        return Ok(None);
    };
    if !enabled(svc)? {
        return Ok(None);
    }
    let rex = svc.rex_client();
    let current = seat(HubStore::read_only(svc.db_path())?.conn(), &actor)?;
    if let Some((_, sid, _, _)) = current
        && scope::Scope::load()?.verify(rex, &sid, &actor).is_ok()
    {
        return Ok(None);
    }
    let layout = rex.list_layout_blocks()?;
    let Some(block) = layout.iter().find(|b| b.block_id == actor) else {
        return Ok(None);
    };
    if !explicit && scope::identify(rex, block).is_err() {
        return Ok(None);
    }
    follow(svc, &layout, block)
}

/// 收件角色的窗格已失效时，找到打开同一会话的新窗格并接续。
pub(super) fn follow_role(svc: &HubService, target: &str) -> Result<Option<Value>> {
    if !enabled(svc)? {
        return Ok(None);
    }
    let rex = svc.rex_client();
    let (bid, sid) = {
        let db = HubStore::read_only(svc.db_path())?;
        let Some(bid) = route(db.conn(), target)? else {
            return Ok(None);
        };
        let sid = seat(db.conn(), &bid)?.context("角色窗格缺失")?.1;
        (bid, sid)
    };
    if scope::Scope::load()?.verify(rex, &sid, &bid).is_ok() {
        return Ok(None);
    }
    let known = scope_file::latest_bindings()?;
    let Some(id) = known.get(&bid).and_then(|b| b.engine_session_id.clone()) else {
        return Ok(None);
    };
    let layout = rex.list_layout_blocks()?;
    let engine = known[&bid].engine;
    let mut matches = layout
        .iter()
        .filter(|b| live_session(rex, b).is_some_and(|(e, s)| e == engine && s == id));
    match (matches.next(), matches.next()) {
        (Some(block), None) => follow(svc, &layout, block),
        (Some(_), Some(_)) => bail!("多个在线窗格打开了 {target} 的会话，无法判断由谁接续"),
        _ => Ok(None),
    }
}

pub(super) fn rebind(svc: &HubService, data: &Value, preview: bool) -> Result<Value> {
    ensure!(!preview, "rebind 不支持预演");
    ensure!(enabled(svc)?, "调度台或纳管范围未启用");
    let Some(name) = data["name"].as_str() else {
        return match follow_self(svc, true)? {
            Some(done) => Ok(json!({"rebound":done})),
            None => {
                let db = HubStore::read_only(svc.db_path())?;
                ensure!(
                    seat(db.conn(), &who()?)?.is_some(),
                    "没有找到本会话曾任职的记录，请由调度台用 desk rebind 传 name、target、epoch、safe、proof 指定"
                );
                Ok(json!({"rebound":null,"message":"当前窗格绑定有效，无需处理"}))
            }
        };
    };
    guard(svc.open_store()?.conn(), true)?;
    let Some(target) = data["target"].as_str() else {
        return Ok(json!({"rebound":follow_role(svc, name)?}));
    };
    let epoch = positive(data, "epoch")?;
    let proof = required(data, "proof")?;
    ensure!(data["safe"] == true, "先核对在途进程和不可中断动作");
    let rex = svc.rex_client();
    let layout = rex.list_layout_blocks()?;
    let block = delivery::resolve_target_from_list(&layout, target)?.context("未找到唯一目标")?;
    ensure!(
        target == block.block_id || target == block.block_label || target == block.window_label,
        "需精确目标"
    );
    let old = {
        let db = HubStore::read_only(svc.db_path())?;
        route(db.conn(), name)?.context("角色不存在")?
    };
    ensure!(old != block.block_id, "目标已是该角色的当前窗格");
    ensure_no_agent(rex, &layout, &old)?;
    match scope_file::latest_bindings()?.get(&old) {
        Some(b) => ensure_exited(b.pid, b.process_started_at.as_deref())?,
        None => ensure!(
            !layout.iter().any(|b| b.block_id == old),
            "原窗格没有登记过的进程身份且仍未关闭"
        ),
    }
    let binding = scope::identify(rex, &block)?;
    let details = json!({"from":old,"to":block.block_id,"basis":"lead","proof":proof});
    let name = {
        let db = HubStore::read_only(svc.db_path())?;
        seat(db.conn(), &old)?.context("角色窗格缺失")?.0
    };
    let seat = Seat { name, old, epoch };
    let done = move_seat(svc, &seat, &binding, &who()?, details, true)?;
    Ok(json!({"rebound":done,"next":"新窗格需先 desk ack 签收"}))
}
