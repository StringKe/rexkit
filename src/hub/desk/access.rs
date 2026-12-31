use super::*;
use crate::rex_client::RexClient;

pub(crate) fn attach_worker(rex: &RexClient, sid: &str, bid: &str) -> Result<()> {
    let policy = scope::Scope::load()?;
    if !policy.is_restricted() {
        return Ok(());
    }
    let b = rex
        .list_layout_blocks()?
        .into_iter()
        .find(|b| b.block_id == bid && b.session_id == sid)
        .context("未能确认指定工作窗格")?;
    let binding = scope::identify(rex, &b)?;
    scope_file::edit(
        false,
        |list| {
            if let Some(old) = list.iter_mut().find(|e| e["block_id"] == bid) {
                ensure!(
                    old["pid"] == binding["pid"]
                        && old["process_started_at"] == binding["process_started_at"]
                        && old["engine"] == binding["engine"]
                        && (old.get("engine_session_id").is_none()
                            || old["engine_session_id"] == binding["engine_session_id"]),
                    "绑定进程已变化，不能静默继承"
                );
                if !(policy.allows(sid, bid) && old.get("session_file").is_some()) {
                    *old = binding;
                }
            } else {
                ensure!(
                    !list
                        .iter()
                        .any(|v| v.get("session_file").is_some()
                            && v["session_file"] == binding["session_file"]),
                    "引擎会话已绑定"
                );
                list.push(binding);
            }
            Ok(())
        },
        |next| next.verify(rex, sid, bid),
    )?;
    scope::Scope::load()?.verify(rex, sid, bid)
}

pub(crate) fn detach_worker(rex: &RexClient, sid: &str, bid: &str) -> Result<()> {
    if !scope::Scope::load()?.is_restricted() {
        return Ok(());
    }
    scope_file::edit(
        false,
        |list| {
            let before = list.len();
            list.retain(|v| v["block_id"] != bid || v["session_id"] != sid);
            ensure!(list.len() < before, "原绑定不存在或已迁组");
            ensure!(
                !rex.list_layout_blocks()?.iter().any(|b| b.block_id == bid),
                "窗格仍在运行或已迁组，禁止移除"
            );
            Ok(())
        },
        |_| Ok(()),
    )?;
    Ok(())
}

pub(super) fn detach(svc: &HubService, data: &Value, preview: bool) -> Result<Value> {
    let mut db = HubStore::read_only(svc.db_path())?;
    let tx = db.conn_mut().transaction()?;
    ensure!(active(&tx)?, "调度台未启用");
    guard(&tx, true)?;
    let bid = required(data, "target")?;
    let sid = required(data, "session_id")?;
    required(data, "proof")?;
    ensure!(data["tail_checked"] == true, "请先核实尾部消息和未确认操作");
    ensure!(seat(&tx, bid)?.is_none() && !installer(&tx, bid)? &&
        !tx.query_row("SELECT EXISTS(SELECT 1 FROM desk_transfer WHERE target=?1 UNION ALL SELECT 1 FROM orch_dispatches WHERE block_id=?1 AND status='running')",[bid],|r|r.get::<_,bool>(0))?, "在岗、候选或派发中的实例不可移除");
    ensure!(
        scope::Scope::load()?.allows(sid, bid)
            && !svc
                .rex_client()
                .list_layout_blocks()?
                .iter()
                .any(|b| b.block_id == bid),
        "原窗格未关闭或已迁组"
    );
    if !preview {
        detach_worker(svc.rex_client(), sid, bid)?;
    }
    Ok(json!({"detached":!preview,"preview":preview}))
}

pub(super) fn attach(svc: &HubService, data: &Value, preview: bool) -> Result<Value> {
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
    ensure!(active(&tx)?, "须先完成初始化");
    guard(&tx, true)?;
    let name = required(data, "target")?;
    let blocks = svc.rex_client().list_layout_blocks()?;
    let b = delivery::resolve_target_from_list(&blocks, name)?.context("未找到唯一目标")?;
    ensure!(
        name == b.block_id || name == b.block_label || name == b.window_label,
        "需精确目标"
    );
    let identity = scope::identify(svc.rex_client(), &b)?;
    if preview {
        return Ok(json!({"preview":true,"identity":identity}));
    }
    ensure!(
        scope::Scope::load()?.is_restricted(),
        "需先建立本机 scope.json"
    );
    attach_worker(svc.rex_client(), &b.session_id, &b.block_id)?;
    if let Some((role, sid, _, _)) = seat(&tx, &b.block_id)?
        && sid != b.session_id
    {
        tx.execute(
            "UPDATE desk_roles SET session_id=?1 WHERE block_id=?2",
            params![b.session_id, b.block_id],
        )?;
        tx.execute("UPDATE orch_runs SET coordinator_session_id=?1 WHERE coordinator_block_id=?2 AND status='active'",params![b.session_id,b.block_id])?;
        record(
            &tx,
            &who()?,
            "move",
            &role,
            &json!({"from":sid,"to":b.session_id}),
        )?;
    }
    tx.commit()?;
    Ok(json!({"attached":true,"target":name,"verified":true}))
}

pub fn render_board(view: &Value) -> String {
    use std::fmt::Write;
    let mut output = format!(
        "{}   变更 #{}   开发上限 {}/{}（全局/项目）\n",
        view["lead"].as_str().unwrap_or("调度台"),
        view["seq"],
        view["limits"]["global"],
        view["limits"]["project"]
    );
    if let Some(roles) = view["roles"].as_array() {
        let pending = roles
            .iter()
            .filter(|v| v["ack"].is_null())
            .filter_map(|v| v["name"].as_str())
            .collect::<Vec<_>>();
        if !pending.is_empty() {
            let _ = writeln!(output, "尚未签收工作方式    {}", pending.join("、"));
        }
    }
    let Some(items) = view["tasks"].as_array() else {
        return output;
    };
    for (group, title) in [
        "需决定或签收",
        "受阻或暂停",
        "待验收或读回",
        "正在交付",
        "排队",
        "已结束",
    ]
    .iter()
    .enumerate()
    {
        let mut heading = false;
        for item in items {
            let stage = item["state"].as_str().unwrap_or("");
            let bucket = match stage {
                "done" | "cancelled" => 5,
                _ if item["next_owner"].is_string()
                    || item["unconfirmed"]
                        .as_array()
                        .is_some_and(|v| !v.is_empty()) =>
                {
                    0
                }
                "waiting" | "paused" => 1,
                "review" | "verify" => 2,
                "queued" => 4,
                _ => 3,
            };
            if bucket != group {
                continue;
            }
            if !heading {
                let _ = writeln!(output, "\n{title}");
                heading = true;
            }
            let label = match stage {
                "doing" => "执行",
                "review" => "验收",
                "paused" => "暂停",
                "waiting" => "等待",
                "release" => "待发布",
                "verify" => "待核",
                "done" => "完成",
                "cancelled" => "取消",
                "queued" => "排队",
                _ => stage,
            };
            let _ = writeln!(
                output,
                "  [{}] {} · {}   {}",
                item["project"].as_str().unwrap_or_default(),
                item["title"].as_str().unwrap_or_default(),
                item["owner"].as_str().unwrap_or_default(),
                label
            );
            if let Some(name) = item["next_owner"].as_str() {
                let _ = writeln!(output, "    等 {name} 签收");
            }
            if let Some(reason) = item["waiting"].as_str() {
                let _ = writeln!(output, "    {reason}");
            }
            let _ = writeln!(
                output,
                "    下一步  {}",
                item["spec"]["next"].as_str().unwrap_or_default()
            );
        }
    }
    output
}
