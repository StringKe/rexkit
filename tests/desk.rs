#![cfg(unix)]
#[path = "support/orchestration_rex.rs"]
mod fake;

use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    process::{Command, Stdio},
};
use tempfile::TempDir;

struct Fixture(TempDir);

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        fake::fixture(tmp.path());
        for name in ["old", "new", "worker", "observer", "third"] {
            fs::write(tmp.path().join(format!("worker-{name}")), "dummy").unwrap();
        }
        Self(tmp)
    }
    fn cmd(&self, actor: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rexkit"));
        cmd.env("HOME", self.0.path())
            .env_remove("REXKIT_SCOPE_FILE")
            .env("REX_BIN", self.0.path().join("fixture-rex"))
            .env("REX_BLOCK", format!("block:{actor}"))
            .env("REXKIT_CONFIG", self.0.path().join("config.toml"))
            .env("REXKIT_DATA_DIR", self.0.path().join("db"));
        cmd
    }
    fn run(&self, actor: &str, op: &str, d: Value) -> std::result::Result<Value, String> {
        let output = self
            .cmd(actor)
            .args(["hub", "desk", op, "--json", "--data", &d.to_string()])
            .output()
            .unwrap();
        if output.status.success() {
            Ok(serde_json::from_slice(&output.stdout).unwrap())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).into())
        }
    }
    fn go(&self, actor: &str, op: &str, d: Value) -> Value {
        self.run(actor, op, d).unwrap()
    }
    fn seed(&self) {
        self.go("installer", "init", Self::init());
        for name in ["worker", "observer"] {
            self.go("installer","register",json!({"target":format!("block:{name}"),"name":name,"version":"1","kind":"temporary","note":"验证"}));
        }
    }
    fn init() -> Value {
        json!({"name":"desk","aliases":["former"],"target":"block:old","version":"1","note":"接手验证"})
    }
    fn task(&self, k: &str) -> Value {
        self.go("old","create",json!({"project":"demo","outcome":k,"owner":"worker","title":"本地样例","candidate":"v0","terminal":"release",
     "spec":{"goal":"保存后下游可见","source":"测试输入","limits":"虚构样本","acceptance":"读回","next":"验证首次打开"}}))
    }
}

#[test]
fn inactive_process_cannot_borrow_installer_or_lead_role() {
    let f = Fixture::new();
    f.seed();
    assert_eq!(f.go("installer", "who", json!({}))["status"], "installer");
    let dir = f.0.path().join(".config/rexkit");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("scope.json"), br#"{"allow":[]}"#).unwrap();
    for actor in ["installer", "old", "worker"] {
        assert!(f.run(actor, "who", json!({})).is_err());
        assert!(f.run(actor, "board", json!({})).is_err());
        assert!(
            f.run(actor, "limits", json!({"global_limit":9,"project_limit":9}))
                .is_err()
        );
    }
}

#[test]
fn preview_does_not_create_files_and_mcp_follows_cli() {
    let f = Fixture::new();
    let o = f
        .cmd("installer")
        .args([
            "hub",
            "desk",
            "init",
            "--data",
            &Fixture::init().to_string(),
            "--preview",
        ])
        .output()
        .unwrap();
    assert!(o.status.success(), "{:?}", o.stderr);
    assert!(!f.0.path().join("db").exists());
    f.seed();
    let task = f.task("one");
    let db = f.0.path().join("db/hub.db");
    let before = fs::read(&db).unwrap();
    let mut mcp = f
        .cmd("worker")
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let req = json!({"id":1,"jsonrpc":"2.0","method":"tools/call","params":{"name":"hub_desk","arguments":{
     "action":"start","data":{"task_id":task["task_id"],"revision":1},"preview":true}}});
    writeln!(mcp.stdin.take().unwrap(), "{req}").unwrap();
    let out = mcp.wait_with_output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        out.status.success() && text.contains("doing") && text.contains("preview"),
        "{text}"
    );
    assert_eq!(fs::read(&db).unwrap(), before);
    assert_eq!(
        f.go("worker", "board", json!({}))["tasks"][0]["state"],
        "queued"
    );
}

#[test]
fn one_owner_review_acceptance_and_final_readback() {
    let f = Fixture::new();
    f.seed();
    let t = f.task("save");
    let id = &t["task_id"];
    assert_eq!(f.task("save")["duplicate"], true);
    assert!(
        f.run("observer", "start", json!({"task_id":id,"revision":1}))
            .is_err()
    );
    let start = json!({"task_id":id,"revision":1,"request_id":"unique","resource":"db-heavy"});
    f.go("worker", "start", start.clone());
    assert_eq!(f.go("worker", "start", start)["replayed"], true);
    assert!(
        f.run(
            "worker",
            "submit",
            json!({"task_id":id,"revision":2,"candidate":"v1","evidence":"test"})
        )
        .is_err()
    );
    f.go(
        "worker",
        "unlock",
        json!({"task_id":id,"revision":2,"proof":"进程已结束"}),
    );
    f.go(
        "worker",
        "submit",
        json!({"task_id":id,"revision":3,"candidate":"v1","evidence":"录屏"}),
    );
    assert!(
        f.run(
            "old",
            "reject",
            json!({"task_id":id,"revision":4,"impact":"后两关的猜测"})
        )
        .is_err()
    );
    assert!(
        f.run(
            "old",
            "accept",
            json!({"task_id":id,"revision":4,"candidate":"v0","evidence":"旧证据"})
        )
        .is_err()
    );
    f.go(
        "old",
        "accept",
        json!({"task_id":id,"revision":4,"candidate":"v1","evidence":"首次进入和保存通过"}),
    );
    f.go(
        "worker",
        "offer",
        json!({"task_id":id,"revision":5,"to":"observer","next":"负责读回"}),
    );
    assert!(
        f.run(
            "old",
            "claim",
            json!({"task_id":id,"revision":6,"next":"接收"})
        )
        .is_err()
    );
    let offered = f.go("observer", "board", json!({}));
    assert_eq!(offered["tasks"][0]["owner"], "worker");
    f.go(
        "observer",
        "claim",
        json!({"task_id":id,"revision":6,"next":"检查下游"}),
    );
    let publish = json!({"task_id":id,"revision":7,"candidate":"v1","authorization_source":"虚构","evidence":"平台回执"});
    assert!(f.run("worker", "published", publish.clone()).is_err());
    assert_eq!(f.go("observer", "published", publish)["state"], "verify");
    let mut read = json!({"task_id":id,"revision":8,"candidate":"v1","evidence":"下游结果"});
    assert!(f.run("observer", "verify", read.clone()).is_err());
    read["observed"] = "已读回".into();
    assert_eq!(f.go("observer", "verify", read)["state"], "done");
    assert_eq!(f.go("old", "board", json!({}))["tasks"], json!([]));
}

#[test]
fn reject_requires_all_declared_steps_on_a_real_path() {
    let f = Fixture::new();
    f.seed();
    let names = ["来源", "租户", "配置版本", "参数", "签名规则"];
    let t=f.go("old","adopt",json!({"project":"demo","outcome":"业务入口","title":"真实复核","state":"review",
        "candidate":"v1","terminal":"report","owner":"worker","spec":{"goal":"签名判定","limits":"模拟","source":"样例","next":"复核","acceptance":"按入口复核","checkpoints":names}}));
    let path = names
        .iter()
        .map(|n| json!({"name":n,"reached":true,"evidence":format!("样例记录 {n}")}))
        .collect::<Vec<_>>();
    let mut d = json!({"task_id":t["task_id"],"revision":1,"entry":"支持的旧入口","evidence":"完整执行记录","candidate":"v1","impact":"误拒绝","retest":"旧版首次尝试","reachable":true,"path":path[3..].to_vec()});
    assert!(f.run("old", "reject", d.clone()).is_err());
    d["path"] = json!(path);
    d["path"][2]["reached"] = false.into();
    assert!(f.run("old", "reject", d.clone()).is_err());
    d["path"][2]["reached"] = true.into();
    d["reachable"] = false.into();
    assert!(f.run("old", "reject", d.clone()).is_err());
    d["reachable"] = true.into();
    assert_eq!(f.go("old", "reject", d)["state"], "queued");
}

#[test]
fn handover_rejects_stale_instances_and_keeps_late_input() {
    let f = Fixture::new();
    f.seed();
    let id = f.task("handover")["task_id"].clone();
    let prepare =
        json!({"name":"desk","target":"block:new","epoch":1,"packet":"sheet1","safe":true});
    let freeze = f.go("installer", "prepare", prepare);
    let candidate = f.go("new", "who", json!({}));
    assert_eq!(candidate["handoff"]["packet"], "sheet1");
    assert_eq!(candidate["handoff"]["version"], "1");
    assert_eq!(candidate["handoff"]["current"], false);
    assert!(f.go("worker", "who", json!({})).get("handoff").is_none());
    assert!(f.go("third", "who", json!({})).get("handoff").is_none());
    assert!(
        f.run("old", "limits", json!({"global_limit":1,"project_limit":1}))
            .is_err()
    );
    let ready = json!({"name":"desk","epoch":1,"version":"1","packet":"sheet1","summary":"未结束、禁令、未知","seen":freeze["seq"]});
    assert!(f.run("third", "ready", ready.clone()).is_err());
    let review = f.go("new", "ready", ready);
    let frozen = f.go("old", "who", json!({}));
    assert_eq!(frozen["status"], "frozen");
    assert_eq!(frozen["handoff"]["ready"], "未结束、禁令、未知");
    assert_eq!(frozen["handoff"]["current"], true);
    assert_eq!(frozen["seq"], review["seq"]);
    let pause = f.go(
        "worker",
        "pause",
        json!({"task_id":id,"source":"本人","reason":"先不要推"}),
    );
    let mut switch = json!({"name":"desk","epoch":1,"packet":"sheet1","reviewed":true,"quiescent":true,"proof":"已停派","seen":review["seq"]});
    assert_eq!(f.go("old", "who", json!({}))["handoff"]["current"], false);
    assert_eq!(f.go("new", "who", json!({}))["handoff"]["current"], false);
    assert!(f.run("installer", "switch", switch.clone()).is_err());
    let ready=f.go("new","ready",json!({"name":"desk","epoch":1,"version":"1","packet":"sheet1","summary":"暂停推送","seen":pause["seq"]}));
    switch["seen"] = ready["seq"].clone();
    assert_eq!(f.go("installer", "switch", switch.clone())["epoch"], 2);
    assert_eq!(f.go("old", "who", json!({}))["status"], "fallback");
    assert!(f.run("installer", "switch", switch).is_err());
    f.go("new", "seal", json!({}));
    for actor in ["old", "installer", "third"] {
        assert!(
            f.run(
                actor,
                "resume",
                json!({"task_id":id,"revision":2,"source":"过期"})
            )
            .is_err()
        );
        for args in [
            &["hub", "tell", "former", "test"][..],
            &["hub", "close", "block:worker"][..],
            &["hub", "dispatch", "block:worker", "--task", "bad"][..],
        ] {
            assert!(!f.cmd(actor).args(args).output().unwrap().status.success());
        }
    }
    let snap = f.go("new", "snapshot", json!({}));
    assert_eq!(snap["tasks"][0]["state"], "paused");
    assert_eq!(snap["tasks"][0]["waiting"], "先不要推");
    let cancel = f.go(
        "new",
        "prepare",
        json!({"name":"desk","target":"block:old","packet":"sheet2","epoch":2,"safe":true}),
    );
    assert_eq!(cancel["epoch"], 2);
    f.go("new", "cancel", json!({"name":"desk","epoch":2}));
    assert_eq!(f.go("new", "who", json!({}))["status"], "lead");
    let prepared = f.go(
        "new",
        "prepare",
        json!({"name":"desk","target":"block:old","packet":"sheet3","epoch":2,"safe":true}),
    );
    let accepted=f.go("old","ready",json!({"name":"desk","epoch":2,"version":"1","packet":"sheet3","summary":"原暂停生效","seen":prepared["seq"]}));
    let check = f.go("new", "who", json!({}));
    assert_eq!(check["handoff"]["ready"], "原暂停生效");
    assert_eq!(check["handoff"]["current"], true);
    assert_eq!(check["seq"], accepted["seq"]);
    assert_eq!(f.go("new","switch",json!({"name":"desk","epoch":2,"packet":check["handoff"]["packet"],"reviewed":true,"quiescent":true,"proof":"新实例停派","seen":check["seq"]}))["epoch"],3);
    assert!(f.go("new", "who", json!({})).get("handoff").is_none());
    assert_eq!(
        f.go("old", "board", json!({}))["tasks"][0]["waiting"],
        "先不要推"
    );
}

#[test]
fn dependencies_slots_and_unknown_effects() {
    let f = Fixture::new();
    f.seed();
    let a = f.task("a")["task_id"].clone();
    let b = f.task("b")["task_id"].clone();
    let c = f.task("c")["task_id"].clone();
    f.go(
        "old",
        "depend",
        json!({"task_id":a,"revision":1,"depends_on":[b]}),
    );
    assert!(
        f.run(
            "old",
            "depend",
            json!({"task_id":b,"revision":1,"depends_on":[a]})
        )
        .is_err()
    );
    assert!(
        f.run("worker", "start", json!({"task_id":a,"revision":2}))
            .is_err()
    );
    f.go(
        "worker",
        "start",
        json!({"task_id":b,"revision":1,"resource":"shared"}),
    );
    assert!(
        f.run(
            "worker",
            "start",
            json!({"task_id":c,"revision":1,"resource":"shared"})
        )
        .is_err()
    );
    f.go("old", "limits", json!({"global_limit":1,"project_limit":1}));
    assert!(
        f.run("worker", "start", json!({"task_id":c,"revision":1}))
            .is_err()
    );
    let effect = json!({"task_id":b,"revision":2,"reference":"invoice-1","kind":"simulated","result":"unknown","evidence":"中断"});
    f.go("worker", "effect", effect.clone());
    let mut dup = effect.clone();
    dup["task_id"] = c.clone();
    dup["revision"] = 1.into();
    assert!(f.run("worker", "effect", dup).is_err());
    f.go(
        "worker",
        "unlock",
        json!({"task_id":b,"revision":3,"proof":"已核对"}),
    );
    assert!(
        f.run(
            "old",
            "cancel-task",
            json!({"task_id":b,"revision":4,"source":"演练","reason":"结束"})
        )
        .is_err()
    );
    let mut got = effect;
    got["revision"] = 4.into();
    got["result"] = "confirmed".into();
    got["evidence"] = "查到平台回执".into();
    f.go("worker", "effect", got.clone());
    got["revision"] = 5.into();
    assert!(f.run("worker", "effect", got).is_err());
}

#[test]
fn mail_alias_and_distinct_receipts() {
    let f = Fixture::new();
    f.seed();
    let out = f
        .cmd("worker")
        .args([
            "hub",
            "mail",
            "send",
            "--to",
            "former",
            "--subject",
            "note",
            "--body",
            "body",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mail: Value = serde_json::from_slice(&out.stdout).unwrap();
    let id = &mail["delivered_ids"][0];
    let get = || f.go("old", "snapshot", json!({}))["unread"].clone();
    assert_eq!(get()[0]["to"], "block:old");
    assert!(f.run("worker", "receive", json!({"id":id})).is_err());
    assert!(
        f.run("old", "process", json!({"id":id,"note":"未经签收"}))
            .is_err()
    );
    f.go("old", "receive", json!({"id":id}));
    assert_eq!(&get()[0]["id"], id);
    f.go("old", "process", json!({"id":id,"note":"核对完毕"}));
    assert_eq!(get(), json!([]));
}
