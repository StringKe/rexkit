#![cfg(unix)]

use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use tempfile::TempDir;

const REX: &str = r#"#!/bin/sh
set -eu
PATH=/usr/bin:/bin
cd "$(dirname "$0")"
case "$1 $2" in
"list --json") printf '{"sessions":[{"session_id":"session:t"}]}' ;;
"session inspect")
  printf '{"session_id":"session:t","windows":['
  sep=""
  for f in panes/*; do
    [ -f "$f" ] || continue
    n=${f#panes/}
    printf '%s{"window_id":"window:%s","label":"w-%s","layers":[{"layer_id":"main","blocks":[{"block_id":"block:%s","label":"%s"}]}]}' "$sep" "$n" "$n" "$n" "$n"
    sep=,
  done
  printf ']}' ;;
"block call")
  n=${6#block:}
  [ -f "panes/$n" ] || exit 9
  read -r pid id < "panes/$n"
  case "$7" in
  process)
    if [ "$pid" = 0 ]; then printf '{"foreground":{"pid":1,"name":"zsh","cwd":"/sim"}}'
    else printf '{"foreground":{"pid":%s,"name":"claude","cwd":"/sim"}}' "$pid"; fi ;;
  program_resume_records)
    if [ "$pid" = 0 ]; then printf '{"records":[]}'
    else printf '{"records":[{"chosen":true,"program":"claude","command":["claude","--resume","%s"]}]}' "$id"; fi ;;
  program_status) printf '{"records":[{"state":"idle"}]}' ;;
  title) printf '{"title":"t"}' ;;
  format) printf '{"text":"❯ "}' ;;
  input) printf '%s\n' "$n" >> inputs; printf '{}' ;;
  *) exit 10 ;;
  esac ;;
"window new") printf '%s\n' "$*" >> launches; printf '{"window_id":"window:x","block_ids":["block:x"]}' ;;
"block rename") printf '{}' ;;
"whoami --json") printf '{"session_id":"session:t","block_id":"block:x"}' ;;
*) exit 11 ;;
esac
"#;

struct Desk {
    dir: TempDir,
    procs: Vec<(String, Child)>,
}

impl Drop for Desk {
    fn drop(&mut self) {
        for (_, p) in &mut self.procs {
            let _ = p.kill();
            let _ = p.wait();
        }
    }
}

impl Desk {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("panes")).unwrap();
        fs::create_dir_all(dir.path().join(".config/rexkit")).unwrap();
        fs::write(dir.path().join("config.toml"), "").unwrap();
        let rex = dir.path().join("fixture-rex");
        fs::write(&rex, REX).unwrap();
        fs::set_permissions(&rex, fs::Permissions::from_mode(0o700)).unwrap();
        let mut d = Self {
            dir,
            procs: Vec::new(),
        };
        d.open("lead", "sess-lead");
        d.open("work", "sess-work");
        let all = d.cli(
            "lead",
            &["identify"],
            json!({"targets":["block:lead","block:work"]}),
        );
        d.write_scope(&all);
        fs::write(d.config("scope.required"), "required").unwrap();
        d.ok(
            "lead",
            "init",
            json!({"name":"总控","target":"block:lead","version":"1","note":"n"}),
        );
        d.ok(
            "lead",
            "register",
            json!({"name":"开发","target":"block:work","version":"1","note":"n","kind":"standing"}),
        );
        d.ok(
            "work",
            "ack",
            json!({"name":"开发","epoch":1,"version":"1","summary":"已读"}),
        );
        d.ok(
            "lead",
            "ack",
            json!({"name":"总控","epoch":1,"version":"1","summary":"已读"}),
        );
        d.ok("lead", "seal", json!({}));
        d
    }
    fn config(&self, name: &str) -> PathBuf {
        self.dir.path().join(".config/rexkit").join(name)
    }
    fn scope(&self) -> Value {
        serde_json::from_slice(&fs::read(self.config("scope.json")).unwrap()).unwrap()
    }
    fn write_scope(&self, v: &Value) {
        fs::write(self.config("scope.json"), v.to_string()).unwrap();
    }
    fn open(&mut self, pane: &str, id: &str) {
        self.open_with(pane, id, &[]);
    }
    fn open_with(&mut self, pane: &str, id: &str, extra: &[&str]) {
        let child = Command::new("/bin/sh")
            .args(["-c", "read line", "claude"])
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        fs::write(
            self.dir.path().join("panes").join(pane),
            format!("{} {id}\n", child.id()),
        )
        .unwrap();
        self.procs.push((pane.into(), child));
    }
    fn kill(&mut self, pane: &str) {
        for (_, p) in self.procs.iter_mut().filter(|(n, _)| n == pane) {
            p.kill().unwrap();
            p.wait().unwrap();
        }
        self.procs.retain(|(n, _)| n != pane);
    }
    fn close(&mut self, pane: &str) {
        self.kill(pane);
        fs::remove_file(self.dir.path().join("panes").join(pane)).unwrap();
    }
    fn command(&self, actor: &str) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_rexkit"));
        c.env("HOME", self.dir.path())
            .env_remove("REXKIT_SCOPE_FILE")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env("REX_BIN", self.dir.path().join("fixture-rex"))
            .env("REX_BLOCK", format!("block:{actor}"))
            .env("REXKIT_CONFIG", self.dir.path().join("config.toml"))
            .env("REXKIT_DATA_DIR", self.dir.path().join("db"));
        c
    }
    fn hub(&self, actor: &str, args: &[&str]) -> Result<String, String> {
        let o = self.command(actor).arg("hub").args(args).output().unwrap();
        if o.status.success() {
            Ok(String::from_utf8(o.stdout).unwrap())
        } else {
            Err(String::from_utf8(o.stderr).unwrap())
        }
    }
    fn run(&self, actor: &str, op: &str, d: Value) -> Result<Value, String> {
        self.hub(actor, &["desk", op, "--json", "--data", &d.to_string()])
            .map(|s| serde_json::from_str(&s).unwrap())
    }
    fn cli(&self, actor: &str, op: &[&str], d: Value) -> Value {
        self.run(actor, op[0], d).unwrap()
    }
    fn ok(&self, actor: &str, op: &str, d: Value) -> Value {
        self.run(actor, op, d).unwrap()
    }
    fn who(&self, actor: &str) -> Value {
        self.ok(actor, "who", json!({}))
    }
    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.dir.path().join("db/hub.db")).unwrap()
    }
}

#[test]
fn restarted_window_keeps_its_role() {
    let mut d = Desk::new();
    d.close("work");
    d.open("work2", "sess-work");
    let who = d.who("work2");
    assert_eq!(who["name"], "开发", "{who}");
    assert_eq!(who["status"], "worker");
    assert_eq!(who["epoch"], 1);
    assert_eq!(who["rebound"]["from"], "block:work");
    assert!(d.who("work2").get("rebound").is_none());
    let snap = d.ok("lead", "snapshot", json!({}));
    let role = snap["roles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "开发")
        .unwrap()
        .clone();
    assert_eq!(role["block_id"], "block:work2");
    assert!(role["ack"].is_string());
    let blocks: Vec<_> = d.scope()["allow"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["block_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(blocks, ["block:lead", "block:work2"]);
    let n: i64 = d
        .db()
        .query_row(
            "SELECT count(*) FROM desk_changes WHERE op='rebind'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 1);
}

#[test]
fn restarted_lead_writes_first_and_same_pane_restart_works() {
    let mut d = Desk::new();
    d.close("lead");
    d.open("lead2", "sess-lead");
    d.ok(
        "lead2",
        "limits",
        json!({"global_limit":4,"project_limit":2}),
    );
    assert_eq!(d.who("lead2")["status"], "lead");
    d.kill("lead2");
    d.open("lead2", "sess-lead");
    let who = d.who("lead2");
    assert_eq!(who["status"], "lead");
    assert_eq!(who["rebound"]["to"], "block:lead2");
}

#[test]
fn message_to_restarted_role_reaches_new_window() {
    let mut d = Desk::new();
    d.close("work");
    d.open("work2", "sess-work");
    let _ = d.hub("lead", &["tell", "开发", "你好", "--json"]);
    assert_eq!(d.who("work2")["name"], "开发");
    assert!(d.who("work2").get("rebound").is_none(), "投递时应已接续");
    let sent = fs::read_to_string(d.dir.path().join("inputs")).unwrap_or_default();
    assert!(
        sent.lines().count() > 0 && sent.lines().all(|l| l == "work2"),
        "{sent}"
    );
}

#[test]
fn rebinding_requires_the_original_to_be_gone_and_unique() {
    let mut d = Desk::new();
    d.open("copy", "sess-work");
    let who = d.who("copy");
    assert_eq!(who["status"], "unbound");
    assert!(
        who["rebind_error"].as_str().unwrap().contains("仍在运行"),
        "{who}"
    );
    assert_eq!(d.who("work")["name"], "开发");
    d.close("work");
    d.open("copy2", "sess-work");
    assert!(
        d.who("copy")["rebind_error"]
            .as_str()
            .unwrap()
            .contains("另有在线窗格")
    );
    d.close("copy2");
    d.close("copy");
    d.open("other", "sess-else");
    assert_eq!(d.who("other")["status"], "unbound");
    assert!(d.who("other").get("rebind_error").is_none());
    d.open_with("fork", "sess-work", &["--fork-session"]);
    assert!(
        d.who("fork")["rebind_error"]
            .as_str()
            .unwrap()
            .contains("分叉")
    );
}

#[test]
fn replaced_holder_cannot_return_after_handover() {
    let mut d = Desk::new();
    d.open("next", "sess-next");
    d.ok("lead", "attach", json!({"target":"block:next"}));
    let p = d.ok(
        "lead",
        "prepare",
        json!({"name":"开发","target":"block:next","epoch":1,"packet":"p","safe":true}),
    );
    let r = d.ok(
        "next",
        "ready",
        json!({"name":"开发","epoch":1,"version":"1","packet":"p","summary":"s","seen":p["seq"]}),
    );
    d.ok("lead","switch",json!({"name":"开发","epoch":1,"packet":"p","reviewed":true,"quiescent":true,"proof":"x","seen":r["seq"]}));
    d.close("work");
    d.open("work2", "sess-work");
    assert_eq!(d.who("work2")["status"], "unbound");
    assert_eq!(d.who("next")["epoch"], 2);
}

#[test]
fn interrupted_rebind_heals_on_next_call() {
    let mut d = Desk::new();
    let old_scope = d.scope();
    d.close("work");
    d.open("work2", "sess-work");
    d.who("work2");
    d.write_scope(&old_scope);
    let who = d.who("work2");
    assert_eq!(who["name"], "开发", "{who}");
    assert_eq!(d.scope()["allow"].as_array().unwrap().len(), 2);
}

#[test]
fn hand_edited_scope_still_rebinds_from_history() {
    let mut d = Desk::new();
    d.close("work");
    d.open("work2", "sess-work");
    let fresh = d.ok(
        "lead",
        "identify",
        json!({"targets":["block:lead","block:work2"]}),
    );
    d.write_scope(&fresh);
    assert_eq!(d.who("work2")["name"], "开发");
}

#[test]
fn lead_can_assign_a_window_without_session_evidence() {
    let mut d = Desk::new();
    d.open("new", "sess-new");
    let req = json!({"name":"开发","target":"block:new","epoch":1,"safe":true,"proof":"旧窗已关"});
    assert!(d.run("lead", "rebind", req.clone()).is_err());
    assert!(d.run("new", "rebind", req.clone()).is_err());
    d.close("work");
    assert!(d.run("new", "rebind", json!({})).is_err());
    d.ok("lead", "rebind", req);
    let who = d.who("new");
    assert_eq!((&who["name"], &who["epoch"]), (&json!("开发"), &json!(2)));
}

#[test]
fn one_bad_entry_is_isolated_and_repairable() {
    let mut d = Desk::new();
    d.open("third", "sess-third");
    let mut scope = d.scope();
    let mut bad = d.ok("lead", "identify", json!({"targets":["block:third"]}))["allow"][0].clone();
    bad["session_file"] = "/sim/wrong.jsonl".into();
    scope["allow"].as_array_mut().unwrap().insert(1, bad);
    d.write_scope(&scope);
    let who = d.who("lead");
    assert_eq!(who["status"], "lead");
    let i = &who["scope_issues"][0];
    assert_eq!(
        (&i["entry"], &i["field"]),
        (&json!(1), &json!("session_file"))
    );
    assert_eq!(i["block_id"], "block:third");
    assert!(
        i["reason"].as_str().unwrap().contains("sess-third.jsonl"),
        "{i}"
    );
    let listed: Value = serde_json::from_str(&d.hub("lead", &["ls", "--json"]).unwrap()).unwrap();
    assert_eq!(listed["total"], 2);
    assert!(d.hub("lead", &["inspect", "block:third"]).is_err());

    d.open("four", "sess-four");
    d.ok("lead", "attach", json!({"target":"block:four"}));
    assert_eq!(d.scope()["allow"].as_array().unwrap().len(), 4);

    let before = fs::read(d.config("scope.json")).unwrap();
    d.hub("lead", &["scope", "repair", "--preview"]).unwrap();
    assert_eq!(fs::read(d.config("scope.json")).unwrap(), before);
    let done: Value = serde_json::from_str(&d.hub("lead", &["scope", "repair"]).unwrap()).unwrap();
    assert_eq!(fs::read(done["backup"].as_str().unwrap()).unwrap(), before);
    assert!(d.who("lead").get("scope_issues").is_none());
    assert_eq!(d.scope()["allow"].as_array().unwrap().len(), 3);
}

#[test]
fn damaged_entry_or_file_falls_back_to_last_good_version() {
    let d = Desk::new();
    let good = fs::read_to_string(d.config("scope.json")).unwrap();
    let mut scope = d.scope();
    scope["allow"][0]["pid"] = "oops".into();
    d.write_scope(&scope);
    let who = d.who("lead");
    assert_eq!(who["status"], "lead");
    assert_eq!(who["scope_issues"][0]["field"], "pid");
    for text in [&good[..good.len() / 2], "", "[]", "{\"allow\":{}}"] {
        fs::write(d.config("scope.json"), text).unwrap();
        assert_eq!(d.who("lead")["status"], "lead", "{text}");
        assert_eq!(d.who("work")["status"], "worker");
    }
    fs::remove_file(d.config("scope.json")).unwrap();
    assert_eq!(d.who("lead")["status"], "lead");
    d.hub("lead", &["scope", "repair"]).unwrap();
    assert_eq!(d.scope()["allow"].as_array().unwrap().len(), 2);

    fs::remove_dir_all(d.config("scope.history")).unwrap();
    fs::write(d.config("scope.json"), "{\"allow\":[}").unwrap();
    let err = d.run("lead", "who", json!({})).unwrap_err();
    assert!(
        err.contains("第 1 行") && err.contains("scope check"),
        "{err}"
    );
}

#[test]
fn history_never_overrides_process_identity() {
    let mut d = Desk::new();
    d.kill("work");
    d.open("work", "sess-stranger");
    let mut scope = d.scope();
    scope["allow"][1]["pid"] = "oops".into();
    d.write_scope(&scope);
    assert!(d.run("work", "who", json!({})).is_err());
    assert_eq!(d.who("lead")["status"], "lead");
}

#[test]
fn spawn_trusts_the_folder_before_launch() {
    let d = Desk::new();
    let repo = d.dir.path().join("code/repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let repo = fs::canonicalize(repo).unwrap();
    let parent = repo.parent().unwrap().to_string_lossy().to_string();
    let file = d.dir.path().join(".claude.json");
    let start =
        json!({"numStartups":7,"projects":{parent:{"hasTrustDialogAccepted":true,"keep":1}}});
    fs::write(&file, start.to_string()).unwrap();
    let read = || serde_json::from_slice::<Value>(&fs::read(&file).unwrap()).unwrap();
    let cwd = repo.to_string_lossy().to_string();
    d.hub("lead", &["spawn", "a", "--cwd", &cwd]).unwrap();
    assert_eq!(read(), start, "未选择跳过确认时不写信任");
    fs::write(
        d.dir.path().join("config.toml"),
        "[hub]\nskip_permission_prompts = true\n",
    )
    .unwrap();
    d.hub("lead", &["spawn", "a", "--cwd", &cwd, "--resume", "sess-a"])
        .unwrap();
    let mut want = start.clone();
    want["projects"][&cwd]["hasTrustDialogAccepted"] = true.into();
    assert_eq!(read(), want);
    assert!(!d.dir.path().join(".claude.json.lock").exists());
    let launches = fs::read_to_string(d.dir.path().join("launches")).unwrap();
    assert!(launches.lines().last().unwrap().contains("--resume sess-a"));
    assert!(
        d.hub("lead", &["trust", d.dir.path().to_str().unwrap()])
            .is_err()
    );
    assert_eq!(read(), want);
    fs::write(&file, "{broken").unwrap();
    d.hub("lead", &["spawn", "a", "--cwd", &cwd]).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "{broken");
}
