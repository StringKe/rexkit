use super::*;
use std::io::{self, IsTerminal};

fn check_offline(svc: &HubService, old: &str) -> Result<()> {
    ensure!(
        scope::Scope::load()?.is_restricted(),
        "缺少可核验的原始纳管记录"
    );
    let known = scope_file::latest_bindings()?;
    let binding = known.get(old).context("原入口身份缺失")?;
    let stamp = binding
        .process_started_at
        .as_deref()
        .context("缺少 process_started_at")?;
    reseat::ensure_exited(binding.pid, Some(stamp))
        .context("原入口仍在运行或进程状况未明，不能应急更替")?;
    reseat::ensure_no_agent(svc.rex_client(), &svc.rex_client().list_layout_blocks()?, old)
}

pub(super) fn recover(svc: &HubService, data: &mut Value, preview: bool) -> Result<Value> {
    let name = required(data, "name")?.to_string();
    let epoch = positive(data, "epoch")?;
    let phase = required(data, "stage")?.to_string();
    ensure!(
        matches!(phase.as_str(), "prepare" | "cancel" | "switch"),
        "恢复阶段无效"
    );
    let actor = who()?;
    let mut db = if preview {
        HubStore::read_only(svc.db_path())?
    } else {
        svc.open_store()?
    };
    let tx = db.conn_mut().transaction()?;
    ensure!(active(&tx)? && name == lead(&tx)?, "仅用于唯一入口异常退出");
    let old: String = tx
        .query_row(
            "SELECT block_id FROM desk_roles WHERE name=?1 AND epoch=?2",
            params![name, epoch],
            |r| r.get(0),
        )
        .context("原任职序号不符")?;
    check_offline(svc, &old)?;
    let layout = svc.rex_client().list_layout_blocks()?;
    let op = layout
        .iter()
        .find(|b| b.block_id == actor)
        .context("请在本机独立的 Rex shell 中操作")?;
    ensure!(
        seat(&tx, &actor)?.is_none()
            && route(&tx, &actor)?.is_none()
            && scope::process_identity(&svc.rex_client().terminal_process(&op.session_id, &actor)?)
                .is_none(),
        "应急恢复只限本人独立终端，禁止会话自授权"
    );
    let packet = if phase == "prepare" {
        let target = required(data, "target")?;
        let b = delivery::resolve_target_from_list(&layout, target)?.context("候选未找到")?;
        ensure!(
            b.block_id != actor
                && (b.block_id == target || b.block_label == target || b.window_label == target),
            "请用唯一精确候选"
        );
        let _ = scope::identify(svc.rex_client(), &b)?;
        data["session_id"] = b.session_id.into();
        data["block_id"] = b.block_id.into();
        required(data, "packet")?.to_string()
    } else {
        tx.query_row(
            "SELECT packet FROM desk_transfer WHERE name=?1",
            [&name],
            |r| r.get(0),
        )?
    };
    let ready: Option<String> = tx
        .query_row(
            "SELECT ready FROM desk_transfer WHERE name=?1",
            [&name],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let seq = watermark(&tx)?;
    if preview {
        return Ok(
            json!({"preview":true,"stage":phase,"packet":packet,"ready":ready,"seq":seq,"epoch":epoch,"name":name}),
        );
    }
    required(data, "proof")?;
    ensure!(data["seen"].as_i64() == Some(seq), "请先预演并核最新序号");
    tx.commit()?;
    ensure!(
        io::stdin().is_terminal() && io::stderr().is_terminal(),
        "应急更替需要本人从独立交互终端核准"
    );
    let check = uuid::Uuid::new_v4().simple().to_string();
    let word = &check[..8];
    eprintln!(
        "请本人确认 {name} 第 {epoch} 任已离线，执行 {phase}，交接 {packet}。输入 {word} 确认"
    );
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    ensure!(answer.trim() == word, "已取消");
    let tx = db
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure!(watermark(&tx)? == seq, "确认期间有变更，请重新核实");
    check_offline(svc, &old)?;
    if phase == "prepare" {
        let sid = required(data, "session_id")?;
        let bid = required(data, "block_id")?;
        ensure!(
            seat(&tx, bid)?.is_none() && data["safe"] == true,
            "候选非空闲或未核实在途"
        );
        attach_worker(svc.rex_client(), sid, bid)?;
    }
    let mut result = role_change(&tx, &phase, data, &actor)?;
    let seq = record(&tx, &actor, &format!("recover-{phase}"), &name, data)?;
    result["seq"] = seq.into();
    tx.commit()?;
    Ok(result)
}
