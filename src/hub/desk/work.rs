use super::*;
use serde::Deserialize;
use uuid::Uuid;

#[derive(Deserialize)]
struct Item {
    task_id: String,
    project: String,
    owner: String,
    next_owner: Option<String>,
    state: String,
    revision: i64,
    candidate: String,
    waiting: Option<String>,
    evidence: Option<String>,
    terminal: String,
    resource: Option<String>,
    before_pause: Option<String>,
    spec: Value,
    depends_on: Vec<String>,
}
const SELECT:&str="SELECT json_object('task_id',w.task_id,'project',w.project,'outcome',w.outcome,'owner',w.owner,'next_owner',w.next_owner,
    'host',w.host,'state',w.state,'revision',w.revision,'candidate',w.candidate,'waiting',w.waiting,'evidence',w.evidence,
    'terminal',w.terminal,'resource',w.resource,'before_pause',w.before_pause,'spec',json(t.spec),
    'depends_on',json(t.depends_on_json),'title',t.title,'updated_at',t.updated_at,'created_at',t.created_at)
    FROM desk_work w JOIN orch_tasks t ON w.task_id=t.id ";

fn get(db: &Connection, key: &str) -> Result<Item> {
    let json: String = db
        .query_row(&format!("{SELECT} WHERE w.task_id=?1"), [key], |r| r.get(0))
        .context("未找到任务")?;
    Ok(serde_json::from_str(&json)?)
}

fn save(tx: &Transaction<'_>, item: &Item) -> Result<Value> {
    let id = &item.task_id;
    let rev = item.revision;
    let status = match item.state.as_str() {
        "done" => "completed",
        "cancelled" => "failed",
        "queued" => "pending",
        "doing" => "dispatched",
        _ => "blocked",
    };
    let n=tx.execute("UPDATE desk_work SET owner=?1,next_owner=?2,state=?3,revision=revision+1,candidate=?4,waiting=?5,
        evidence=?6,resource=?7,before_pause=?8 WHERE task_id=?9 AND revision=?10",
        params![item.owner,item.next_owner,item.state,item.candidate,item.waiting,item.evidence,item.resource,item.before_pause,id,rev])?;
    ensure!(n == 1, "任务版本已变化");
    let now = clock();
    tx.execute("UPDATE orch_tasks SET status=?1,updated_at=?2,note=?3,spec=?4,depends_on_json=?5,result_json=?6 WHERE id=?7",
        params![status,now,item.waiting,item.spec.to_string(),json!(item.depends_on).to_string(),item.evidence.as_ref().map(|e|json!({"evidence":e,"candidate":item.candidate}).to_string()),id])?;
    tx.execute("UPDATE orch_runs SET updated_at=?1,status=CASE WHEN EXISTS(SELECT 1 FROM desk_work w JOIN orch_tasks t ON w.task_id=t.id
        WHERE t.run_id=orch_runs.id AND w.state NOT IN ('done','cancelled')) THEN 'active' ELSE 'completed' END
        WHERE id=(SELECT run_id FROM orch_tasks WHERE id=?2)",params![now,id])?;
    Ok(
        json!({"task_id":id,"state":item.state,"revision":rev+1,"owner":item.owner,"next_owner":item.next_owner}),
    )
}

fn requirements(data: &Value) -> Result<Value> {
    let spec = &data["spec"];
    for k in ["goal", "source", "limits", "acceptance", "next"] {
        required(spec, k)?;
    }
    if let Some(path) = spec.get("checkpoints") {
        let steps = path.as_array().context("门禁必须是按真实入口排序的数组")?;
        ensure!(
            !steps.is_empty()
                && steps
                    .iter()
                    .all(|v| v.as_str().is_some_and(|s| !s.trim().is_empty())),
            "门禁需要名称"
        );
    }
    Ok(spec.clone())
}

fn create(tx: &Transaction<'_>, op: &str, d: &Value) -> Result<Value> {
    let project = required(d, "project")?;
    let result = required(d, "outcome")?;
    if let Some(id) = tx
        .query_row(
            "SELECT task_id FROM desk_work WHERE project=?1 AND outcome=?2",
            [project, result],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    {
        let current = get(tx, &id)?;
        return Ok(
            json!({"task_id":id,"duplicate":true,"owner":current.owner,"revision":current.revision,"state":current.state}),
        );
    }
    let owner = required(d, "owner")?;
    exists(tx, owner)?;
    let mut spec = requirements(d)?;
    spec.as_object_mut()
        .context("任务书应为对象")?
        .remove("submitted_by");
    let endpoint = required(d, "terminal")?;
    ensure!(
        matches!(endpoint, "report" | "merge" | "release"),
        "完成条件应为 report、merge 或 release"
    );
    let state = if op == "adopt" {
        required(d, "state")?
    } else {
        "queued"
    };
    ensure!(
        matches!(
            state,
            "doing" | "queued" | "waiting" | "review" | "release" | "verify" | "paused"
        ),
        "不允许直接认领已结束状态"
    );
    if matches!(state, "waiting" | "paused") {
        required(d, "waiting")?;
    }
    if matches!(state, "release" | "verify") {
        required(d, "evidence")?;
    }
    if state == "review" && spec["independent"] == true {
        let source: String = tx.query_row(
            "SELECT block_id FROM desk_roles WHERE name=?1",
            [owner],
            |r| r.get(0),
        )?;
        spec["submitted_by"] = source.into();
    }
    let lead = lead(tx)?;
    let (sid, bid): (String, String) = tx.query_row(
        "SELECT session_id,block_id FROM desk_roles WHERE name=?1",
        [lead],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let run = format!("desk:{project}");
    let id = format!("work_{}", Uuid::new_v4().simple());
    let now = clock();
    tx.execute("INSERT INTO orch_runs(id,objective,status,coordinator_block_id,coordinator_session_id,created_at,updated_at) VALUES(?1,?2,'active',?3,?4,?5,?5)
        ON CONFLICT(id) DO UPDATE SET status='active',updated_at=excluded.updated_at",params![run,project,bid,sid,now])?;
    tx.execute("INSERT INTO orch_tasks(id,run_id,title,spec,status,created_at,updated_at) VALUES(?1,?2,?3,?4,'pending',?5,?5)",
        params![id,run,required(d,"title")?,spec.to_string(),now])?;
    let work_host = d["host"]
        .as_str()
        .map(|h| normalize_host_label(Some(h)))
        .unwrap_or_else(|| {
            tx.query_row(
                "SELECT host FROM desk_roles WHERE name=?1",
                [owner],
                |r| r.get::<_, String>(0),
            )
            .unwrap_or_else(|_| "local".to_string())
        });
    tx.execute("INSERT INTO desk_work(task_id,project,outcome,owner,host,state,revision,candidate,waiting,terminal,evidence,before_pause)
        VALUES(?1,?2,?3,?4,?5,?6,0,?7,?8,?9,?10,?11)",params![id,project,result,owner,work_host,state,required(d,"candidate")?,d["waiting"].as_str(),endpoint,d["evidence"].as_str(),(state=="paused").then_some("queued")])?;
    let mut item = get(tx, &id)?;
    if let Some(deps) = d.get("depends_on") {
        ensure!(state == "queued", "只给未启动任务新增依赖");
        set_deps(tx, &mut item, deps)?;
    }
    save(tx, &item)
}

fn exists(db: &Connection, name: &str) -> Result<()> {
    ensure!(
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM desk_roles WHERE name=?1)",
            [name],
            |r| r.get::<_, bool>(0)
        )?,
        "接收角色未登记"
    );
    Ok(())
}

fn set_deps(db: &Connection, item: &mut Item, v: &Value) -> Result<()> {
    let deps: Vec<String> = serde_json::from_value(v.clone())?;
    for dep in &deps {
        get(db, dep)?;
        let cycle:bool=db.query_row("WITH RECURSIVE reach(id) AS (VALUES(?1) UNION SELECT j.value FROM reach r JOIN orch_tasks t ON t.id=r.id,json_each(t.depends_on_json) j)
             SELECT EXISTS(SELECT 1 FROM reach WHERE id=?2)",params![dep,item.task_id],|r|r.get(0))?;
        ensure!(!cycle, "循环依赖 {} 与 {}", item.task_id, dep);
    }
    item.depends_on = deps;
    Ok(())
}

fn capacity(db: &Connection, item: &Item, resource: Option<&str>) -> Result<()> {
    for dep in &item.depends_on {
        ensure!(get(db, dep)?.state == "done", "等待前置任务通过验收 {dep}");
    }
    let (global, project): (i64, i64) = db.query_row(
        "SELECT global_limit,project_limit FROM desk_config",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (used,local):(i64,i64)=db.query_row("SELECT count(*),count(*) FILTER (WHERE project=?1) FROM desk_work WHERE state='doing' AND task_id<>?2",
        params![item.project,item.task_id],|r|Ok((r.get(0)?,r.get(1)?)))?;
    ensure!(
        used < global && local < project,
        "开发名额已满。全局 {used}/{global}，本项目 {local}/{project}"
    );
    if let Some(slot) = resource {
        let holder: Option<String> = db
            .query_row(
                "SELECT owner FROM desk_work WHERE resource=?1 AND task_id<>?2",
                params![slot, item.task_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(holder) = holder {
            bail!("资源 {slot} 由 {holder} 持有，先核实真实进程和释放条件");
        }
    }
    Ok(())
}

fn unfinished(db: &Connection, id: &str) -> Result<bool> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM desk_effects WHERE task_id=?1 AND state IN ('started','unknown'))",
        [id],|r|r.get(0))?)
}

pub(super) fn change(tx: &Transaction<'_>, op: &str, d: &Value, actor: &str) -> Result<Value> {
    if matches!(op, "create" | "adopt") {
        return create(tx, op, d);
    }
    let role = seat(tx, actor)?.map(|s| s.0);
    let key = required(d, "task_id")?;
    let mut item = get(tx, key)?;
    let admin = installer(tx, actor)? || role.as_ref() == Some(&lead(tx)?);
    let receiver = op == "claim" && role.is_some() && role == item.next_owner;
    ensure!(
        admin || receiver || role.as_deref() == Some(&item.owner),
        "仅当前负责人可更新"
    );
    if op != "pause" {
        ensure!(
            positive(d, "revision")? == item.revision,
            "任务已变化，先读取最新决定"
        );
    }
    if item.state == "paused" {
        ensure!(
            matches!(op, "resume" | "cancel-task" | "effect" | "pause"),
            "任务已暂停"
        );
    }
    if matches!(item.state.as_str(), "done" | "cancelled") {
        ensure!(op == "reopen", "任务已结束");
    }
    if let Some(next) = d.get("next") {
        ensure!(
            next.as_str().is_some_and(|s| !s.trim().is_empty()),
            "下一步为空"
        );
        item.spec["next"] = next.clone();
    }
    match op {
        "depend" => {
            ensure!(item.state == "queued", "只能调整排队任务的依赖");
            set_deps(tx, &mut item, &d["depends_on"])?;
        }
        "pause" => {
            if item.state != "paused" {
                item.before_pause = Some(item.state.clone());
            }
            item.state = "paused".into();
            item.waiting = Some(required(d, "reason")?.into());
            item.spec["pause_source"] = required(d, "source")?.into();
        }
        "resume" => {
            ensure!(item.state == "paused", "任务未暂停");
            item.spec["resume_source"] = required(d, "source")?.into();
            item.state = item.before_pause.take().unwrap_or_else(|| "queued".into());
            item.waiting = if item.state == "waiting" {
                Some(required(d, "waiting")?.into())
            } else {
                None
            };
        }
        "revise" | "reopen" => {
            ensure!(
                (op == "reopen") == matches!(item.state.as_str(), "done" | "cancelled"),
                "先核对当前状态"
            );
            ensure!(!unfinished(tx, key)?, "外部结果未知，不能重发");
            item.spec = requirements(d)?;
            item.candidate = required(d, "candidate")?.into();
            item.state = "queued".into();
            item.evidence = None;
            item.waiting = None;
            item.next_owner = None;
        }
        "start" => {
            ensure!(
                matches!(item.state.as_str(), "queued" | "waiting"),
                "任务已启动或尚未处理原验收"
            );
            let slot = d["resource"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or(item.resource.as_deref());
            ensure!(
                item.resource.is_none() || item.resource.as_deref() == slot,
                "须先核实旧资源已释放"
            );
            capacity(tx, &item, slot)?;
            item.resource = slot.map(String::from);
            item.state = "doing".into();
            item.waiting = None;
        }
        "unlock" => {
            ensure!(item.resource.is_some(), "没有持有资源");
            required(d, "proof")?;
            item.resource = None;
        }
        "wait" => {
            ensure!(
                matches!(item.state.as_str(), "queued" | "doing" | "waiting"),
                "保留验收阶段，用 note 记录等待条件"
            );
            item.state = "waiting".into();
            item.waiting = Some(required(d, "reason")?.into());
            required(d, "next")?;
        }
        "note" => {
            required(d, "next")?;
            if item.state != "waiting" || d.get("reason").is_some() {
                item.waiting = d["reason"].as_str().map(String::from);
            }
        }
        "offer" => {
            let to = required(d, "to")?;
            exists(tx, to)?;
            ensure!(
                to != item.owner && item.next_owner.is_none(),
                "不可转交给自己或覆盖未签收交接"
            );
            item.next_owner = Some(to.into());
            required(d, "next")?;
        }
        "claim" => {
            ensure!(receiver, "由接收者本人确认");
            item.owner = item.next_owner.take().context("没有待接收事项")?;
            required(d, "next")?;
        }
        "submit" => {
            ensure!(
                item.state == "doing" && item.resource.is_none(),
                "需要已启动且核实资源释放"
            );
            item.evidence = Some(required(d, "evidence")?.into());
            item.candidate = required(d, "candidate")?.into();
            item.spec["submitted_by"] = actor.into();
            item.state = "review".into();
        }
        "reject" => {
            ensure!(item.state == "review", "当前没有待复核交付");
            for k in ["entry", "evidence", "impact", "retest"] {
                required(d, k)?;
            }
            ensure!(
                required(d, "candidate")? == item.candidate && d["reachable"] == true,
                "未证实当前候选在真实路径上可达，不能退回开发"
            );
            if let Some(steps) = item.spec["checkpoints"].as_array() {
                let path = d["path"].as_array().context("缺少完整业务路径")?;
                ensure!(path.len() == steps.len(), "仅复现部分门禁不能退回开发");
                for (step, sample) in steps.iter().zip(path) {
                    ensure!(
                        sample["name"] == *step && sample["reached"] == true,
                        "入口未到达该门禁"
                    );
                    required(sample, "evidence")?;
                }
            }
            item.state = "queued".into();
            item.waiting = Some(required(d, "impact")?.into());
            item.evidence = None;
        }
        "accept" | "published" | "verify" => {
            ensure!(
                item.candidate == required(d, "candidate")?,
                "候选变化，旧验收不可复用"
            );
            ensure!(
                item.next_owner.is_none() && item.resource.is_none(),
                "交接未签收或仍持有资源"
            );
            ensure!(!unfinished(tx, key)?, "外部结果未核实");
            ensure!(
                !tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM orch_gates WHERE task_id=?1 AND status='open')",
                    [key],
                    |r| r.get::<_, bool>(0)
                )?,
                "存在未决问题"
            );
            for dep in &item.depends_on {
                ensure!(get(tx, dep)?.state == "done", "前置验收已变化");
            }
            let evidence = required(d, "evidence")?;
            match (item.state.as_str(), op) {
                ("review", "accept") => {
                    if item.spec["independent"] == true {
                        ensure!(
                            item.spec["submitted_by"]
                                .as_str()
                                .is_some_and(|a| a != actor),
                            "需要独立复核"
                        );
                    }
                    if item.terminal == "merge" {
                        required(d, "merged")?;
                    }
                    item.state = if item.terminal == "release" {
                        "release"
                    } else {
                        "done"
                    }
                    .into();
                }
                ("release", "published") => {
                    required(d, "authorization_source")?;
                    item.state = "verify".into();
                }
                ("verify", "verify") => {
                    required(d, "observed")?;
                    item.state = "done".into();
                }
                _ => bail!("阶段不符，开发、验收、发布、读回分别确认"),
            }
            item.evidence = Some(evidence.into());
            item.waiting = None;
        }
        "cancel-task" => {
            ensure!(
                !unfinished(tx, key)? && item.resource.is_none(),
                "先核对正在执行的动作和占用"
            );
            item.state = "cancelled".into();
            item.waiting = Some(required(d, "reason")?.into());
            required(d, "source")?;
        }
        "effect" => {
            let reference = required(d, "reference")?;
            let state = required(d, "result")?;
            let kind = required(d, "kind")?;
            let evidence = required(d, "evidence")?;
            ensure!(
                matches!(state, "started" | "unknown" | "confirmed" | "failed"),
                "未知执行状态"
            );
            let prev: Option<(String, String, String)> = tx
                .query_row(
                    "SELECT task_id,state,kind FROM desk_effects WHERE reference=?1",
                    [reference],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            if let Some((tid, before, k)) = prev {
                ensure!(
                    tid == key
                        && k == kind
                        && !matches!(before.as_str(), "confirmed" | "failed")
                        && state != "started",
                    "禁止重复登记、覆盖终态或跨任务复用"
                );
            } else {
                ensure!(
                    state != "started" || item.state != "paused",
                    "暂停期间禁止发起"
                );
            }
            tx.execute("INSERT INTO desk_effects(reference,task_id,kind,state,evidence) VALUES(?1,?2,?3,?4,?5)
                ON CONFLICT(reference) DO UPDATE SET state=excluded.state,evidence=excluded.evidence",
                params![reference,key,kind,state,evidence])?;
        }
        _ => bail!("不支持的调度台操作 {op}"),
    }
    if matches!(item.state.as_str(), "done" | "cancelled") {
        item.spec["next"] = if item.state == "done" {
            "已完成"
        } else {
            "已取消"
        }
        .into();
        item.waiting = None;
    }
    save(tx, &item)
}

pub(super) fn board(
    db: &Connection,
    result: &mut Value,
    filter: Option<&str>,
    all: bool,
) -> Result<()> {
    let mut stmt=db.prepare(&format!("{SELECT} WHERE (?1 IS NULL OR w.owner=?1 OR w.next_owner=?1) AND (?2 OR w.state NOT IN ('cancelled','done'))
        ORDER BY w.next_owner IS NULL,w.state NOT IN ('paused','waiting','review'),t.created_at,t.id"))?;
    let mut rows = stmt.query(params![filter, all])?;
    let mut items = vec![];
    while let Some(row) = rows.next()? {
        let mut item: Value = serde_json::from_str(&row.get::<_, String>(0)?)?;
        let id = required(&item, "task_id")?;
        let mut s=db.prepare("SELECT reference,kind,state FROM desk_effects WHERE task_id=?1 AND state IN ('unknown','started') ORDER BY reference")?;
        let unknown=s.query_map([id],|r|Ok(json!({"id":r.get::<_,String>(0)?,"kind":r.get::<_,String>(1)?,"state":r.get::<_,String>(2)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
        item["unconfirmed"] = unknown.into();
        items.push(item);
    }
    result["tasks"] = items.into();
    result["limits"] = db.query_row(
        "SELECT global_limit,project_limit FROM desk_config",
        [],
        |r| Ok(json!({"global":r.get::<_,i64>(0)?,"project":r.get::<_,i64>(1)?})),
    )?;
    Ok(())
}
