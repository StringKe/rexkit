mod access;
mod recovery;
mod reseat;
mod screen;
mod work;
pub use access::render_board;
pub(crate) use access::{attach_worker, detach_worker};

use super::{HubService, HubStore, delivery, orchestration, scope, scope_file};
use crate::rex_client::RexClient;
use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActorIdentity {
    pub host: String,
    pub block_id: String,
}

thread_local! {
    static ACTOR_OVERRIDE: RefCell<Option<(Option<String>, Option<String>)>> = const { RefCell::new(None) };
}

struct ActorOverrideGuard {
    prev: Option<(Option<String>, Option<String>)>,
}

impl Drop for ActorOverrideGuard {
    fn drop(&mut self) {
        ACTOR_OVERRIDE.with(|cell| {
            *cell.borrow_mut() = self.prev.take();
        });
    }
}

/// Scoped override of the current actor's `(host, block_id)` used by `hub serve`
/// so remote callers authenticated via `X-Rex-Host` / `X-Rex-Block` are first-class actors.
pub(crate) fn with_actor_override<F, R>(host: Option<String>, block_id: Option<String>, f: F) -> R
where
    F: FnOnce() -> R,
{
    let prev = ACTOR_OVERRIDE.with(|cell| cell.borrow_mut().replace((host, block_id)));
    let _guard = ActorOverrideGuard { prev };
    f()
}

pub(crate) fn normalize_host_label(raw: Option<&str>) -> String {
    raw.map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"))
        .map(ToString::to_string)
        .unwrap_or_else(|| "local".to_string())
}

pub(crate) fn hosts_match(registered: &str, caller: &str) -> bool {
    normalize_host_label(Some(registered)) == normalize_host_label(Some(caller))
}

pub(crate) fn current_actor_override() -> Option<(Option<String>, Option<String>)> {
    ACTOR_OVERRIDE.with(|cell| cell.borrow().clone())
}

pub(crate) fn who_identity() -> Result<ActorIdentity> {
    if let Some((ov_host, ov_block)) = current_actor_override() {
        let block_id = ov_block
            .filter(|s| s.starts_with("block:") && s.len() > 6)
            .context("此操作需要可核验的 Rex 窗格（请通过 X-Rex-Block 传入有效 block_id）")?;
        let host = normalize_host_label(ov_host.as_deref());
        return Ok(ActorIdentity { host, block_id });
    }
    let block_id = std::env::var("REX_BLOCK")
        .ok()
        .filter(|s| s.starts_with("block:") && s.len() > 6)
        .context("此操作需要可核验的 Rex 窗格。共享 MCP 未带窗格身份时请在本人窗格使用 CLI")?;
    let host_env = std::env::var("REX_HOST")
        .ok()
        .or_else(|| std::env::var("REXKIT_HOST").ok());
    let host = normalize_host_label(host_env.as_deref());
    Ok(ActorIdentity { host, block_id })
}

fn who() -> Result<String> {
    who_identity().map(|a| a.block_id)
}

pub(crate) fn active(db: &Connection) -> Result<bool> {
    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='desk_config')",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(false);
    }
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM desk_config)", [], |r| r.get(0))?)
}

pub(crate) fn ensure_unmanaged(db: &Connection, task_id: &str) -> Result<()> {
    if active(db)? {
        ensure!(
            !db.query_row(
                "SELECT EXISTS(SELECT 1 FROM desk_work WHERE task_id=?1)",
                [task_id],
                |r| r.get::<_, bool>(0)
            )?,
            "任务已纳入调度台，请用 hub desk 变更或交接，禁止重复派发"
        );
    }
    Ok(())
}

fn installer(db: &Connection, actor: &str) -> Result<bool> {
    let is_installer: bool = db.query_row(
        "SELECT COALESCE(installer=?1,0) FROM desk_config",
        [actor],
        |r| r.get(0),
    )?;
    if is_installer {
        scope::Scope::load()?.verify_actor(actor)?;
    }
    Ok(is_installer)
}

fn seat(db: &Connection, actor: &str) -> Result<Option<(String, String, i64, String)>> {
    Ok(db
        .query_row(
            "SELECT name,session_id,epoch,host FROM desk_roles WHERE block_id=?1",
            [actor],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?)
}

fn lead(db: &Connection) -> Result<String> {
    Ok(db.query_row("SELECT lead FROM desk_config", [], |r| r.get(0))?)
}

fn check_actor(db: &Connection, actor: &ActorIdentity, manage: bool) -> Result<()> {
    if !active(db)? || installer(db, &actor.block_id)? {
        return Ok(());
    }
    let Some((role, sid, _, role_host)) = seat(db, &actor.block_id)? else {
        if !manage && let Some((sid, disp_host)) = db.query_row(
          "SELECT d.session_id, d.host FROM orch_dispatches d JOIN orch_tasks t ON d.id=t.active_dispatch_id WHERE d.block_id=?1 AND d.status='running'",
          [&actor.block_id],|r|Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?))).optional()?{
            ensure!(hosts_match(&disp_host, &actor.host), "调用方主机与派发主机不匹配");
            return scope::Scope::load()?.verify(&RexClient::with_host(Some(&disp_host)),&sid,&actor.block_id);
        }
        let primary = lead(db).unwrap_or_else(|_| "调度台".to_string());
        bail!(
            "非当前任职窗格（host={}, block={}, status=unbound），拒绝已交接、候选或未知实例执行{}；若需向调度台回报请用 `rexkit hub tell {} \"<内容>\"`，若窗格已重开请由调度台执行 `rexkit hub desk rebind <角色名>`",
            actor.host,
            actor.block_id,
            if manage { "管理操作" } else { "对非调度台的操作" },
            primary
        );
    };
    ensure!(
        hosts_match(&role_host, &actor.host),
        "调用方主机（{}）与角色任职主机（{}）不匹配",
        actor.host,
        role_host
    );
    ensure!(!manage || role == lead(db)?, "仅当前调度台可管理");
    let frozen: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM desk_transfer WHERE name=?1)",
        [&role],
        |r| r.get(0),
    )?;
    ensure!(!frozen, "交接期间暂停该角色的写操作");
    let sc = scope::Scope::load()?;
    sc.verify(&RexClient::with_host(Some(&role_host)), &sid, &actor.block_id)?;
    Ok(())
}

pub(crate) fn is_genuinely_unbound(db: &Connection, actor_block: &str) -> Result<bool> {
    if !active(db)? {
        return Ok(false);
    }
    if seat(db, actor_block)?.is_some() || installer(db, actor_block)? {
        return Ok(false);
    }
    let is_candidate: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM desk_transfer WHERE target=?1)",
        [actor_block],
        |r| r.get(0),
    )?;
    if is_candidate {
        return Ok(false);
    }
    Ok(route(db, actor_block)?.is_none())
}

pub(crate) fn is_lead_target(db: &Connection, target: &str) -> Result<bool> {
    if !active(db)? {
        return Ok(false);
    }
    let primary = lead(db)?;
    let resolved_name: Option<String> = db
        .query_row(
            "SELECT name FROM desk_roles WHERE name=COALESCE((SELECT name FROM desk_alias WHERE alias=?1),?1)",
            [target],
            |r| r.get(0),
        )
        .optional()?;
    Ok(resolved_name.as_deref() == Some(primary.as_str()))
}

pub(crate) fn guard(db: &Connection, manage: bool) -> Result<()> {
    if active(db)? {
        check_actor(db, &who_identity()?, manage)?;
    }
    Ok(())
}

pub(crate) fn route_with_host(db: &Connection, target: &str) -> Result<Option<(String, String)>> {
    if !active(db)? {
        return Ok(None);
    }
    Ok(db
        .query_row(
            "SELECT host, block_id FROM desk_roles WHERE name=COALESCE((SELECT name FROM desk_alias WHERE alias=?1),?1)",
            [target],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

pub(crate) fn route(db: &Connection, target: &str) -> Result<Option<String>> {
    Ok(route_with_host(db, target)?.map(|(_, bid)| bid))
}

/// Returns `(optional_lease_tx, optional_unbound_caller_provenance)`.
/// Always allows any valid Rex pane (including `unbound` panes on any host) to send/tell TO the
/// active `lead` (`调度台`) when `manage == false`, while still blocking `unbound` panes from
/// managing (`manage == true`) or sending to non-lead implementation windows.
pub(crate) fn outgoing<'a>(
    store: &'a mut HubStore,
    target: &mut String,
    session: &mut Option<String>,
    host: &mut Option<String>,
    manage: bool,
    force: bool,
) -> Result<(Option<Transaction<'a>>, Option<ActorIdentity>)> {
    if !active(store.conn())? {
        return Ok((None, None));
    }
    ensure!(!force, "已纳管窗口不允许强制覆盖输入");
    let tx = store
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let actor = who_identity()?;
    let mut unbound_provenance: Option<ActorIdentity> = None;

    if let Err(err) = check_actor(&tx, &actor, manage) {
        if !manage
            && is_lead_target(&tx, target)?
            && is_genuinely_unbound(&tx, &actor.block_id)?
        {
            // Genuinely unbound Rex pane reporting to the active lead (`调度台`): allowed with provenance.
            unbound_provenance = Some(actor.clone());
        } else {
            return Err(err);
        }
    }

    let mut current = route_with_host(&tx, target)?;
    if current.is_none() {
        let rex = RexClient::with_host(host.as_deref());
        let block = delivery::resolve_target_block(&rex, target, session.as_deref())?
            .context("未找到唯一在岗目标")?;
        current = route_with_host(&tx, &block.block_id)?;
        *target = block.block_id;
    }
    let candidate_host: Option<String> = tx
        .query_row(
            "SELECT host FROM desk_transfer WHERE target=?1",
            [&*target],
            |r| r.get(0),
        )
        .optional()?;
    ensure!(
        !(installer(&tx, target)? && seat(&tx, target)?.is_none()),
        "实施窗口不接收业务回报，请直接投给当前调度台"
    );
    if let Some(cand_host) = candidate_host {
        guard(&tx, true)?;
        ensure!(!manage, "候选只可接收交接说明");
        if host.is_none() && cand_host != "local" {
            *host = Some(cand_host);
        }
    } else if let Some((role_host, bid)) = current {
        let frozen:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM desk_transfer t JOIN desk_roles r USING(name) WHERE r.block_id=?1)",[&bid],|r|r.get(0))?;
        ensure!(
            !frozen,
            "角色交接中，请用 hub mail send 留下邮件，不要回到旧窗格"
        );
        *target = bid;
        *session = None;
        if host.is_none() && role_host != "local" {
            *host = Some(role_host);
        }
    }
    Ok((Some(tx), unbound_provenance))
}

fn required<'a>(data: &'a Value, field: &str) -> Result<&'a str> {
    data[field]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .with_context(|| format!("缺少 {field}"))
}

fn positive(data: &Value, field: &str) -> Result<i64> {
    data[field]
        .as_i64()
        .filter(|v| *v > 0)
        .with_context(|| format!("需要正整数 {field}"))
}

fn clock() -> String {
    Utc::now().to_rfc3339()
}

fn record(db: &Connection, actor: &str, action: &str, key: &str, data: &Value) -> Result<i64> {
    db.execute(
        "INSERT INTO desk_changes(at,actor,op,subject,details) VALUES (?1,?2,?3,?4,?5)",
        params![clock(), actor, action, key, data.to_string()],
    )?;
    Ok(db.last_insert_rowid())
}

fn watermark(db: &Connection) -> Result<i64> {
    Ok(
        db.query_row("SELECT COALESCE(max(seq),0) FROM desk_changes", [], |r| {
            r.get(0)
        })?,
    )
}

fn bind_alias(db: &Connection, alias: &str, role: &str) -> Result<()> {
    ensure!(!alias.trim().is_empty(), "别名为空");
    let n = db.execute(
        "INSERT INTO desk_alias(alias,name) VALUES(?1,?2)
        ON CONFLICT(alias) DO UPDATE SET name=excluded.name WHERE name=excluded.name",
        [alias, role],
    )?;
    ensure!(n == 1, "收件地址已绑定其他角色");
    Ok(())
}

fn register(db: &Connection, data: &Value, is_lead: bool) -> Result<Value> {
    let name = required(data, "name")?;
    let sid = required(data, "session_id")?;
    let bid = required(data, "block_id")?;
    let version = required(data, "version")?;
    let host = normalize_host_label(data["host"].as_str());
    scope::Scope::load()?.verify(&RexClient::with_host(Some(&host)), sid, bid)?;
    let kind = if is_lead {
        "lead"
    } else {
        required(data, "kind")?
    };
    ensure!(
        is_lead || matches!(kind, "temporary" | "standing"),
        "角色类型无效"
    );
    ensure!(
        name.len() <= 160 && !name.contains(['\n', '\r', ':', '@']) && !name.starts_with('-'),
        "角色名称无效"
    );
    ensure!(
        !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM desk_transfer WHERE target=?1)",
            [bid],
            |r| r.get::<_, bool>(0)
        )?,
        "候选窗格已被占用"
    );
    let n=db.execute("INSERT INTO desk_roles(name,host,session_id,block_id,kind,note,version) VALUES(?1,?2,?3,?4,?5,?6,?7)
         ON CONFLICT(name) DO UPDATE SET host=excluded.host,session_id=excluded.session_id,note=excluded.note,kind=excluded.kind,
         acknowledged=CASE WHEN version=excluded.version THEN acknowledged END,receipt=CASE WHEN version=excluded.version THEN receipt END,version=excluded.version
         WHERE block_id=excluded.block_id AND kind=excluded.kind",
         params![name,host,sid,bid,kind,required(data,"note")?,version])?;
    ensure!(
        n == 1,
        "同名角色已在岗，不能覆盖，使用 prepare 和 switch 办理交接"
    );
    for alias in [name, bid] {
        bind_alias(db, alias, name)?;
    }
    if let Some(aliases) = data["aliases"].as_array() {
        for alias in aliases {
            let a = alias.as_str().context("别名须为文字")?;
            ensure!(!a.contains([':', '@', '\n', '\r']), "保留地址不可用作别名");
            bind_alias(db, a, name)?;
        }
    }
    Ok(json!({"name":name,"host":host,"kind":kind,"version":version,"registered":true}))
}

fn read_view(db: &Connection, actor_id: &ActorIdentity, op: &str, input: &Value) -> Result<Value> {
    if !active(db)? {
        return Ok(json!({"enabled":false}));
    }
    let actor = actor_id.block_id.as_str();
    let own = seat(db, actor)?;
    let primary = lead(db)?;
    let is_lead = own.as_ref().is_some_and(|s| s.0 == primary);
    let admin = installer(db, actor)? || is_lead;
    let pending: Option<(String, String, i64, String)> = db
        .query_row(
            "SELECT name,session_id,epoch,host FROM desk_transfer WHERE target=?1",
            [actor],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let role = own.as_ref().or(pending.as_ref());
    if let Some((_, sid, _, role_host)) = role {
        ensure!(
            hosts_match(role_host, &actor_id.host),
            "调用方主机（{}）与角色任职主机（{}）不匹配",
            actor_id.host,
            role_host
        );
        scope::Scope::load()?.verify(&RexClient::with_host(Some(role_host)), sid, actor)?;
    }
    if op == "who" {
        let frozen:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM desk_transfer t JOIN desk_roles r USING(name) WHERE r.block_id=?1)",[actor],|r|r.get(0))?;
        let status = if frozen {
            "frozen"
        } else if pending.is_some() {
            "candidate"
        } else if is_lead {
            "lead"
        } else if admin {
            "installer"
        } else if own.is_some() {
            "worker"
        } else if route(db, actor)?.is_some() {
            "fallback"
        } else {
            "unbound"
        };
        let seq = watermark(db)?;
        let mut result = json!({"enabled":true,"status":status,"host":actor_id.host,"block_id":actor,"name":role.map(|s|&s.0),"epoch":role.map(|s|s.2),"lead":primary,"seq":seq});
        if status == "unbound" {
            let mut stale_roles = Vec::new();
            if let Ok(mut stmt) = db.prepare("SELECT name, host, block_id, epoch FROM desk_roles")
                && let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                })
            {
                let live_blocks: Option<std::collections::HashSet<String>> =
                    RexClient::with_host(Some(&actor_id.host))
                        .list_layout_blocks()
                        .ok()
                        .map(|list| list.into_iter().map(|b| b.block_id).collect());
                for (rname, rhost, rbid, repoch) in rows.flatten() {
                    if hosts_match(&rhost, &actor_id.host)
                        && live_blocks
                            .as_ref()
                            .is_some_and(|set| !set.contains(&rbid))
                    {
                        stale_roles.push(json!({
                            "name": rname,
                            "host": rhost,
                            "stale_block_id": rbid,
                            "epoch": repoch,
                        }));
                    }
                }
            }
            let suggested = stale_roles.first().and_then(|s| s["name"].as_str()).map(|rname| {
                format!("rexkit hub desk rebind {rname}")
            });
            result["hint"] = json!({
                "message": format!(
                    "当前窗格未绑定角色（unbound）；可直接向调度台回报（rexkit hub tell {primary} \"<内容>\"），若原角色窗格已关闭/重开请由调度台执行 rebind"
                ),
                "can_tell_lead": true,
                "lead": primary,
                "stale_roles": stale_roles,
                "suggested_command": suggested,
            });
        }
        if (frozen || pending.is_some())
            && let Some((name, _, epoch, _)) = role
        {
            result["handoff"] = db.query_row(
                "SELECT t.packet, r.version, t.ready, t.seen FROM desk_transfer t
                 JOIN desk_roles r USING(name,epoch) WHERE t.name=?1 AND t.epoch=?2
                 AND (r.block_id=?3 OR t.target=?3)",
                params![name, epoch, actor],
                |r| {
                    let ready: Option<String> = r.get(2)?;
                    let seen: Option<i64> = r.get(3)?;
                    let current = ready.is_some() && seen == Some(seq - 1);
                    Ok(
                        json!({"packet":r.get::<_, String>(0)?,"version":r.get::<_, String>(1)?,
                        "ready":ready,"seen":seen,"current":current}),
                    )
                },
            )?;
        }
        return Ok(result);
    }
    ensure!(admin || own.is_some(), "请在已纳管的在岗窗口查询");
    let filter = if admin {
        input["owner"].as_str()
    } else {
        own.as_ref().map(|s| s.0.as_str())
    };
    if op == "log" {
        let key = required(input, "key")?;
        ensure!(
            admin
                || db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM desk_work WHERE task_id=?1 AND owner=?2)",
                    params![key, filter],
                    |r| r.get::<_, bool>(0)
                )?,
            "无权访问此记录"
        );
        let mut s=db.prepare("SELECT seq,at,op,details FROM desk_changes WHERE subject=?1 AND seq>?2 ORDER BY seq LIMIT 200")?;
        let rows=s.query_map(params![key,input["since"].as_i64().unwrap_or(0)],|r|Ok(json!({"seq":r.get::<_,i64>(0)?,"at":r.get::<_,String>(1)?,"event":r.get::<_,String>(2)?,"detail":r.get::<_,String>(3)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
        return Ok(json!(rows));
    }
    let mut s=db.prepare("SELECT r.name,r.kind,r.epoch,r.note,r.version,r.acknowledged,r.receipt,t.packet,t.ready,r.session_id,r.block_id,t.seen,r.host FROM desk_roles r LEFT JOIN desk_transfer t USING(name) WHERE ?1 IS NULL OR r.name=?1 ORDER BY r.kind,r.name")?;
    let roles=s.query_map([filter],|r|{
        let mut role=json!({"name":r.get::<_,String>(0)?,"host":r.get::<_,String>(12)?,"kind":r.get::<_,String>(1)?,"epoch":r.get::<_,i64>(2)?,"note":r.get::<_,String>(3)?,"version":r.get::<_,String>(4)?,"ack":r.get::<_,Option<String>>(5)?,"receipt":r.get::<_,Option<String>>(6)?,"transfer":r.get::<_,Option<String>>(7)?,"ready":r.get::<_,Option<String>>(8)?,"seen":r.get::<_,Option<i64>>(11)?});
        if admin && op=="snapshot" {role["session_id"]=r.get::<_,String>(9)?.into();role["block_id"]=r.get::<_,String>(10)?.into();}
        Ok(role)
    })?.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut result = json!({"enabled":true,"lead":primary,"seq":watermark(db)?,"roles":roles});
    if op != "roles" {
        work::board(
            db,
            &mut result,
            filter,
            op == "snapshot" || input["all"] == true,
        )?;
    }
    if op == "snapshot" && admin {
        let mut s=db.prepare("SELECT m.id,m.to_addr,m.msg_type,m.created_at FROM orch_messages m WHERE m.acked_at IS NULL AND (m.to_addr IN (SELECT alias FROM desk_alias) OR m.run_id IN (SELECT id FROM orch_runs WHERE coordinator_block_id IN (SELECT alias FROM desk_alias)) OR m.to_addr IN (SELECT 'run:'||id FROM orch_runs WHERE coordinator_block_id IN (SELECT alias FROM desk_alias))) ORDER BY m.id")?;
        result["unread"]=Value::Array(s.query_map([],|r|Ok(json!({"id":r.get::<_,i64>(0)?,"to":r.get::<_,String>(1)?,"type":r.get::<_,String>(2)?,"at":r.get::<_,String>(3)?})))?.collect::<rusqlite::Result<Vec<_>>>()?);
        let mut s=db.prepare("SELECT id FROM orch_gates WHERE status='open' AND run_id IN (SELECT id FROM orch_runs WHERE coordinator_block_id IN (SELECT alias FROM desk_alias))")?;
        result["open_gates"] = json!(
            s.query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        );
    }
    Ok(result)
}

fn role_change(tx: &Transaction<'_>, op: &str, data: &Value, actor: &str) -> Result<Value> {
    let name = required(data, "name")?;
    let (epoch, old, version): (i64, String, String) = tx.query_row(
        "SELECT epoch,block_id,version FROM desk_roles WHERE name=?1",
        [name],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    ensure!(
        positive(data, "epoch")? == epoch,
        "任职序号已改变，先核对当前身份"
    );
    if op == "ack" {
        ensure!(
            actor == old && required(data, "version")? == version,
            "收件人或工作流版本不符"
        );
        tx.execute(
            "UPDATE desk_roles SET acknowledged=?1,receipt=?2 WHERE name=?3",
            params![clock(), required(data, "summary")?, name],
        )?;
        return Ok(json!({"received":name,"epoch":epoch,"version":version}));
    }
    if op == "prepare" {
        let to = required(data, "block_id")?;
        let target_host = normalize_host_label(data["host"].as_str());
        scope::Scope::load()?.verify(
            &RexClient::with_host(Some(&target_host)),
            required(data, "session_id")?,
            to,
        )?;
        ensure!(
            seat(tx, to)?.is_none() && !installer(tx, to)? && to != old,
            "候选必须是独立空闲窗格"
        );
        if let Some(known) = route(tx, to)? {
            ensure!(known == old, "候选属于其他角色的历史地址");
        }
        ensure!(data["safe"] == true, "先核对在途进程、旧巡视和不可中断动作");
        tx.execute(
            "INSERT INTO desk_transfer(name,epoch,host,target,session_id,packet) VALUES(?1,?2,?3,?4,?5,?6)",
            params![
                name,
                epoch,
                target_host,
                to,
                required(data, "session_id")?,
                required(data, "packet")?
            ],
        )?;
        return Ok(json!({"frozen":name,"epoch":epoch,"host":target_host}));
    }
    let (new,sid,packet,ready,seen,target_host):(String,String,String,Option<String>,Option<i64>,String)=tx.query_row(
        "SELECT target,session_id,packet,ready,seen,host FROM desk_transfer WHERE name=?1 AND epoch=?2",
        params![name,epoch],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?)))?;
    if op == "cancel" {
        tx.execute("DELETE FROM desk_transfer WHERE name=?1", [name])?;
        return Ok(json!({"restored":name,"epoch":epoch}));
    }
    ensure!(required(data, "packet")? == packet, "交接版本已变");
    if op == "ready" {
        ensure!(
            actor == new && required(data, "version")? == version,
            "仅候选本人可核对当前工作流"
        );
        scope::Scope::load()?.verify(&RexClient::with_host(Some(&target_host)), &sid, actor)?;
        let seq = watermark(tx)?;
        ensure!(
            data["seen"].as_i64() == Some(seq),
            "请补读交接期间的新决定并核对最新 seq"
        );
        tx.execute(
            "UPDATE desk_transfer SET ready=?1,seen=?2 WHERE name=?3",
            params![required(data, "summary")?, seq, name],
        )?;
        return Ok(json!({"ready":name,"through":seq}));
    }
    ensure!(
        op == "switch" && ready.is_some() && data["reviewed"] == true && data["quiescent"] == true,
        "需候选复述、独立核验和旧实例停派证据"
    );
    required(data, "proof")?;
    let current = watermark(tx)?;
    ensure!(
        data["seen"].as_i64() == Some(current) && seen.is_some_and(|x| x + 1 == current),
        "复述后有新的变化，必须先补读并再次 ready"
    );
    scope::Scope::load()?.verify(&RexClient::with_host(Some(&target_host)), &sid, &new)?;
    let affected=tx.execute("UPDATE desk_roles SET block_id=?1,session_id=?2,host=?3,epoch=epoch+1,acknowledged=?4,receipt=?5 WHERE name=?6 AND epoch=?7 AND block_id=?8",
        params![new,sid,target_host,clock(),ready,name,epoch,old])?;
    ensure!(affected == 1, "角色已被转移");
    bind_alias(tx, &new, name)?;
    let runs = orchestration::rebind_coordinator(tx, &old, &new, &sid)?;
    let mail=tx.execute("UPDATE orch_messages SET to_addr=?1 WHERE acked_at IS NULL AND to_addr IN (SELECT alias FROM desk_alias WHERE name=?2) AND to_addr<>?1",
        params![new,name])?;
    tx.execute("DELETE FROM desk_transfer WHERE name=?1", [name])?;
    Ok(json!({"switched":name,"host":target_host,"epoch":epoch+1,"runs":runs,"redirected":mail}))
}

fn mutate(tx: &Transaction<'_>, op: &str, data: &Value, actor_id: &ActorIdentity) -> Result<Value> {
    let actor = actor_id.block_id.as_str();
    if op == "init" {
        ensure!(!active(tx)?, "调度台已启用，拒绝覆盖");
        scope::Scope::load()?.verify_actor(actor)?;
        tx.execute("INSERT INTO desk_config(id,lead,installer,global_limit,project_limit) VALUES(1,?1,?2,?3,?4)",
          params![required(data,"name")?,actor,data["global_limit"].as_i64().unwrap_or(3),data["project_limit"].as_i64().unwrap_or(2)])?;
        return register(tx, data, true);
    }
    ensure!(active(tx)?, "未初始化调度台");
    let admin = matches!(
        op,
        "register"
            | "seal"
            | "switch"
            | "cancel"
            | "prepare"
            | "adopt"
            | "create"
            | "resume"
            | "revise"
            | "depend"
            | "cancel-task"
            | "reopen"
            | "retire"
            | "limits"
    );
    if op == "switch" || op == "cancel" {
        let name = required(data, "name")?;
        let old = seat(tx, actor)?;
        if let Some((_, sid, _, role_host)) = &old {
            scope::Scope::load()?.verify(&RexClient::with_host(Some(role_host)), sid, actor)?;
        }
        ensure!(
            installer(tx, actor)?
                || old.is_some_and(|(r, _, _, _)| r == lead(tx).unwrap_or_default()
                    && (name == r || check_actor(tx, actor_id, true).is_ok())),
            "交接需原调度台或实施者核准"
        );
    } else if op != "ready" {
        check_actor(tx, actor_id, admin)?;
    }
    match op {
        "register" => register(tx, data, false),
        "ack" | "prepare" | "cancel" | "ready" | "switch" => role_change(tx, op, data, actor),
        "seal" => {
            ensure!(
                tx.query_row("SELECT count(*) FROM desk_transfer", [], |r| r
                    .get::<_, i64>(0))?
                    == 0,
                "仍有交接中角色"
            );
            ensure!(tx.query_row("SELECT EXISTS(SELECT 1 FROM desk_roles WHERE kind='lead' AND acknowledged IS NOT NULL)",[],|r|r.get::<_,bool>(0))?,"调度台尚未签收");
            tx.execute("UPDATE desk_config SET installer=NULL", [])?;
            Ok(json!({"sealed":true}))
        }
        "retire" => {
            let name = required(data, "name")?;
            let removed=tx.execute("DELETE FROM desk_roles WHERE name=?1 AND kind='temporary' AND epoch=?2
                 AND NOT EXISTS(SELECT 1 FROM desk_work WHERE (owner=?1 OR next_owner=?1) AND state NOT IN ('done','cancelled'))
                 AND NOT EXISTS(SELECT 1 FROM desk_transfer WHERE name=?1)
                 AND NOT EXISTS(SELECT 1 FROM orch_messages WHERE acked_at IS NULL AND to_addr IN (SELECT alias FROM desk_alias WHERE name=?1))",
                 params![name,positive(data,"epoch")?])?;
            ensure!(removed == 1, "仅能结束无在途任务、无未读的临时角色");
            tx.execute("DELETE FROM desk_alias WHERE name=?1", [name])?;
            Ok(json!({"retired":name,"terminal_closed":false}))
        }
        "limits" => {
            tx.execute(
                "UPDATE desk_config SET global_limit=?1,project_limit=?2",
                params![
                    positive(data, "global_limit")?,
                    positive(data, "project_limit")?
                ],
            )?;
            Ok(data.clone())
        }
        "receive" | "process" => {
            let id = positive(data, "id")?;
            let dest: String =
                tx.query_row("SELECT to_addr FROM orch_messages WHERE id=?1", [id], |r| {
                    r.get(0)
                })?;
            let mine = orchestration::owns_address(tx, actor, &dest)?;
            ensure!(mine, "不能替其他角色签收");
            if op == "receive" {
                tx.execute(
                    "INSERT OR IGNORE INTO desk_mail(id,received) VALUES(?1,?2)",
                    params![id, clock()],
                )?;
            } else {
                ensure!(tx.execute("UPDATE desk_mail SET processed=?1,note=?2 WHERE id=?3 AND received IS NOT NULL AND processed IS NULL",
                    params![clock(),required(data,"note")?,id])?==1,"先签收且只处理一次");
                tx.execute(
                    "UPDATE orch_messages SET acked_at=?1 WHERE id=?2",
                    params![clock(), id],
                )?;
            }
            Ok(json!({"id":id,"state":op}))
        }
        _ => work::change(tx, op, data, actor),
    }
}

fn write(store: &mut HubStore, op: &str, data: &Value, actor_id: &ActorIdentity) -> Result<Value> {
    let actor = actor_id.block_id.as_str();
    let tx = store
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    if op == "init" {
        tx.execute_batch(include_str!("schema.sql"))?;
    }
    ensure!(active(&tx)? || op == "init", "请先初始化调度台");
    let payload = json!({"op":op,"data":data}).to_string();
    let key = data["request_id"].as_str();
    if let Some(key) = key {
        ensure!(!key.is_empty(), "request_id 不能为空");
        if let Some((old, result)) = tx
            .query_row(
                "SELECT payload,result FROM desk_receipts WHERE actor=?1 AND request_id=?2",
                [actor, key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        {
            ensure!(old == payload, "请求编号已用于不同操作");
            let mut res: Value = serde_json::from_str(&result)?;
            res["replayed"] = true.into();
            return Ok(res);
        }
    }
    let mut answer = mutate(&tx, op, data, actor_id)?;
    let subject = answer["task_id"]
        .as_str()
        .or_else(|| data["name"].as_str())
        .unwrap_or("desk");
    let seq = record(&tx, actor, op, subject, data)?;
    answer["seq"] = seq.into();
    if let Some(key) = key {
        tx.execute(
            "INSERT INTO desk_receipts(actor,request_id,payload,result) VALUES(?1,?2,?3,?4)",
            params![actor, key, payload, answer.to_string()],
        )?;
    }
    tx.commit()?;
    Ok(answer)
}

impl HubService {
    pub(crate) fn authorized(&self, manage: bool) -> Result<HubStore> {
        let store = self.open_store()?;
        if let Err(cause) = guard(store.conn(), manage) {
            self.follow_or(cause)?;
            guard(store.conn(), manage)?;
        }
        Ok(store)
    }

    fn follow_or(&self, cause: anyhow::Error) -> Result<Value> {
        match reseat::follow_self(self, false) {
            Ok(Some(done)) => Ok(done),
            Ok(None) => Err(cause),
            Err(reason) => bail!("{cause}。未能自动接续原角色：{reason}"),
        }
    }

    /// 投递前确认收件角色的窗格仍有效，已重启则先接续到新窗格。
    pub(crate) fn follow_recipient(&self, target: &str) -> Result<()> {
        reseat::follow_role(self, target).map(|_| ())
    }

    pub fn desk(&self, op: &str, data: Value, preview: bool) -> Result<Value> {
        ensure!(data.is_object(), "参数必须为 JSON 对象");
        if let Some(remote) = self.remote_client() {
            return remote.post(
                "/api/v1/desk",
                &json!({
                    "action": op,
                    "data": data,
                    "preview": preview,
                }),
            );
        }
        if op == "rebind" {
            return reseat::rebind(self, &data, preview);
        }
        if preview
            || matches!(
                op,
                "recover" | "display" | "attach" | "detach" | "identify" | "init"
            )
        {
            return self.desk_once(op, data, preview);
        }
        let (mut result, rebound) = match self.desk_once(op, data.clone(), false) {
            Ok(view) if op == "who" && view["status"] == "unbound" => {
                match reseat::follow_self(self, false) {
                    Ok(Some(done)) => (self.desk_once(op, data, false)?, Some(done)),
                    Ok(None) => (view, None),
                    Err(reason) => {
                        let mut view = view;
                        view["rebind_error"] = reason.to_string().into();
                        (view, None)
                    }
                }
            }
            Ok(view) => (view, None),
            Err(cause) => {
                let done = self.follow_or(cause)?;
                (self.desk_once(op, data, false)?, Some(done))
            }
        };
        if op == "who" {
            if let Some(done) = rebound {
                result["rebound"] = done;
            }
            let policy = scope::Scope::load()?;
            if !policy.issues().is_empty() {
                result["scope_issues"] = serde_json::to_value(policy.issues())?;
                result["scope_fix"] = "rexkit hub scope repair".into();
            }
        }
        Ok(result)
    }

    fn desk_once(&self, op: &str, mut data: Value, preview: bool) -> Result<Value> {
        if op == "recover" {
            return recovery::recover(self, &mut data, preview);
        }
        if op == "display" {
            return screen::authorize(self, &data, preview);
        }
        if op == "attach" {
            return access::attach(self, &data, preview);
        }
        if op == "detach" {
            return access::detach(self, &data, preview);
        }
        if op == "identify" {
            let blocks = self.rex_client().list_layout_blocks()?;
            let names = data["targets"]
                .as_array()
                .context("需明确给出 targets 列表，不接受通配符")?;
            let mut allow = Vec::new();
            for n in names {
                let name = n.as_str().context("目标应为字符串")?;
                let block = delivery::resolve_target_from_list(&blocks, name)?
                    .context("指定窗格不在当前布局")?;
                ensure!(
                    block.block_id == name
                        || block.block_label == name
                        || block.window_label == name,
                    "需要精确名称或完整地址"
                );
                allow.push(scope::identify(self.rex_client(), &block)?);
            }
            return Ok(json!({"allow":allow}));
        }
        let actor_id = who_identity()?;
        if matches!(op, "who" | "board" | "roles" | "snapshot" | "log") {
            if !self.db_path().exists() {
                return Ok(json!({"enabled":false}));
            }
            let mut db = HubStore::read_only(self.db_path())?;
            let tx = db.conn_mut().transaction()?;
            return read_view(&tx, &actor_id, op, &data);
        }
        if matches!(op, "init" | "register" | "prepare") {
            let target = required(&data, "target")?;
            let target_rex = self.rex_client().for_host(data["host"].as_str());
            let block = delivery::resolve_target_block(
                &target_rex,
                target,
                data["session"].as_str(),
            )?
            .context("未找到获准的目标")?;
            ensure!(
                block.block_id == target
                    || block.block_label == target
                    || block.window_label == target,
                "需要精确名称或地址"
            );
            data["session_id"] = block.session_id.into();
            data["block_id"] = block.block_id.into();
            if data.get("host").and_then(|v| v.as_str()).is_none() {
                data["host"] = target_rex.host_name().into();
            }
        }
        if preview {
            let mut memory = HubStore::open_in_memory()?;
            if self.db_path().is_file() {
                let source = HubStore::read_only(self.db_path())?;
                rusqlite::backup::Backup::new(source.conn(), memory.conn_mut())?
                    .run_to_completion(256, Duration::from_millis(5), None)?;
            }
            return Ok(json!({"preview":true,"plan":write(&mut memory,op,&data,&actor_id)?}));
        }
        write(&mut self.open_store()?, op, &data, &actor_id)
    }
}
