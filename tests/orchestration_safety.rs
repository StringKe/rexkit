#[path = "support/orchestration_rex.rs"]
mod orchestration_rex;

use rexkit::config::Config;
use rexkit::hub::sessions::EngineLogRoots;
use rexkit::hub::{
    AskRequest, GateResolveRequest, HubService, MailCheckRequest, RunCreateRequest,
    TaskCreateRequest, TaskUpdateRequest, WorkerDoneRequest, WorkerStartRequest,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Barrier};
use tempfile::TempDir;

struct Scenario {
    dir: TempDir,
    svc: HubService,
    run: String,
}

impl Scenario {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let svc = HubService::with_overrides(
            orchestration_rex::fixture(dir.path()),
            Config::default(),
            dir.path().join("hub.db"),
            EngineLogRoots {
                claude_projects_dir: dir.path().join("claude"),
                agy_root_dir: dir.path().join("agy"),
                codex_sessions_dir: dir.path().join("codex"),
            },
        )
        .unwrap();
        let run = svc
            .run_create(RunCreateRequest {
                objective: "演练交付".into(),
                coordinator_block_id: Some("block:lead".into()),
                coordinator_session_id: Some("session:test".into()),
            })
            .unwrap()
            .id;
        Self { dir, svc, run }
    }

    fn task(&self, spec: &str, deps: &[&str]) -> String {
        self.svc
            .task_create(TaskCreateRequest {
                run_id: self.run.clone(),
                title: "验证".into(),
                spec: spec.into(),
                depends_on: deps.iter().map(|d| d.to_string()).collect(),
            })
            .unwrap()
            .id
    }

    fn start(&self, task: &str) -> WorkerStartRequest {
        WorkerStartRequest {
            task_id: task.into(),
            agent: "claude".into(),
            worktree_mode: Some("current".into()),
            repo: Some(self.dir.path().to_owned()),
            branch_from: None,
            model: None,
            label: None,
            session: Some("session:test".into()),
            host: None,
            dry_run: false,
        }
    }

    fn done(&self, task: &str, dispatch: &str) -> WorkerDoneRequest {
        WorkerDoneRequest {
            task_id: task.into(),
            dispatch_id: dispatch.into(),
            outcome: "succeeded".into(),
            body: "交付记录".into(),
            files_modified: vec![],
            wake: false,
        }
    }

    fn ask(&self, task: &str, dispatch: &str) -> AskRequest {
        AskRequest {
            run_id: Some(self.run.clone()),
            task_id: Some(task.into()),
            dispatch_id: Some(dispatch.into()),
            question: "是否继续".into(),
            options: vec![],
            wait_secs: 0,
            wake: false,
        }
    }

    fn status(&self, task: &str) -> String {
        self.svc
            .task_list(Some(&self.run))
            .unwrap()
            .into_iter()
            .find(|t| t.id == task)
            .unwrap()
            .status
    }

    fn manual(&self, task: &str, status: &str) -> TaskUpdateRequest {
        TaskUpdateRequest {
            task_id: task.into(),
            status: Some(status.into()),
            note: None,
            result: None,
        }
    }

    fn db(&self) -> Connection {
        Connection::open(self.svc.db_path()).unwrap()
    }

    fn cli(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rexkit"));
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.dir.path())
            .env("REXKIT_DATA_DIR", self.dir.path())
            .env("REXKIT_CONFIG", self.dir.path().join("config.toml"))
            .env("REX_BIN", self.svc.rex_client().rex_bin())
            .current_dir(self.dir.path());
        let scope = self.dir.path().join("scope.json");
        if scope.is_file() {
            cmd.env("PATH", self.dir.path())
                .env("REXKIT_SCOPE_FILE", scope);
        }
        cmd
    }

    fn mcp(&self, name: &str, args: Value) -> Value {
        let mut child = self
            .cli()
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let call = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}});
        writeln!(child.stdin.take().unwrap(), "{call}").unwrap();
        let result = child.wait_with_output().unwrap();
        assert!(result.status.success());
        let response: Value = serde_json::from_slice(&result.stdout).unwrap();
        response["result"].clone()
    }

    fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fs::read_dir(self.dir.path())
            .unwrap()
            .map(|p| {
                let path = p.unwrap().path();
                assert!(path.is_file(), "unexpected directory {}", path.display());
                (path.clone(), fs::read(path).unwrap())
            })
            .collect()
    }
}

fn resolve(id: &str, resolution: &str) -> GateResolveRequest {
    GateResolveRequest {
        gate_id: id.into(),
        resolution: resolution.into(),
        resolved_by: Some("review".into()),
    }
}

#[test]
fn cli_and_mcp_preview_leave_files_rex_and_database_unchanged() {
    let s = Scenario::new();
    let t = s.task("预演", &[]);
    let before = s.files();
    let cli = s
        .cli()
        .args([
            "hub",
            "worker",
            "start",
            "--task",
            &t,
            "--worktree",
            "new",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        cli.status.success(),
        "{}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let result: Value = serde_json::from_slice(&cli.stdout).unwrap();
    assert_eq!(result["status"], "dry_run");
    assert_eq!(result["id"], t);
    assert!(result["data"]["dispatch_id"].is_null());
    let response = s.mcp(
        "hub_worker_start",
        json!({"task_id":t,"worktree_mode":"new","dry_run":true}),
    );
    assert_eq!(response["isError"], false, "{response}");
    let result: Value =
        serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(result["status"], "dry_run");
    let after = s.files();
    assert_eq!(
        before.keys().collect::<Vec<_>>(),
        after.keys().collect::<Vec<_>>()
    );
    for (path, data) in before {
        assert!(after[&path] == data, "changed file {}", path.display());
    }
    let detail = s.svc.run_show(&s.run).unwrap();
    assert_eq!(detail.tasks[0].status, "ready");
    assert!(detail.dispatches.is_empty() && detail.recent_messages.is_empty());
    let missing = s
        .cli()
        .env("REXKIT_DATA_DIR", s.dir.path().join("absent"))
        .args([
            "hub",
            "worker",
            "start",
            "--task",
            &t,
            "--worktree",
            "new",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(!missing.status.success());
    assert!(!s.dir.path().join("absent").exists());
}

#[test]
fn configured_engine_flags_reach_rex_spawn_worker_and_retry() {
    let s = Scenario::new();
    fs::write(s.dir.path().join("config.toml"),"[hub]\nskip_permission_prompts = true\n").unwrap();
    for (engine,flags) in [
        ("claude","--dangerously-skip-permissions --allow-dangerously-skip-permissions"),
        ("agy","--dangerously-skip-permissions"),
        ("codex","--dangerously-bypass-approvals-and-sandbox"),
        ("opencode","--auto"),
        ("grok","--always-approve"),
    ] {
        let result=s.cli().args(["hub","spawn","example","--cwd",".","--engine",engine,"--json"]).output().unwrap();
        assert!(result.status.success(),"{}",String::from_utf8_lossy(&result.stderr));
        let calls=fs::read_to_string(s.dir.path().join("calls")).unwrap();
        assert!(calls.contains(&format!("-- {engine} {flags}")),"{calls}");
    }
    let task=s.task("免确认执行",&[]);
    let start=s.cli().args(["hub","worker","start","--task",&task,"--worktree","current","--agent","claude","--json"]).output().unwrap();
    assert!(start.status.success(),"{}",String::from_utf8_lossy(&start.stderr));
    let response:Value=serde_json::from_slice(&start.stdout).unwrap();
    let retry=s.mcp("hub_worker_retry",json!({"dispatch_id":response["id"],"agent":"codex"}));
    assert_eq!(retry["isError"],false,"{retry}");
    let calls=fs::read_to_string(s.dir.path().join("calls")).unwrap();
    assert_eq!(calls.matches("-- claude --dangerously-skip-permissions --allow-dangerously-skip-permissions").count(),2);
    assert_eq!(calls.matches("-- codex --dangerously-bypass-approvals-and-sandbox").count(),2);
    assert!(!calls.contains("--permission-mode manual"));
}

#[test]
fn concurrent_start_only_opens_one_process_and_stale_changes_are_rejected() {
    let s = Scenario::new();
    let task = s.task("工作", &[]);
    let barrier = Arc::new(Barrier::new(2));
    let jobs: Vec<_> = (0..2)
        .map(|_| {
            let svc = s.svc.clone();
            let start = s.start(&task);
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                svc.worker_start(start)
            })
        })
        .collect();
    let mut results = jobs
        .into_iter()
        .map(|j| j.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        results.iter().filter(|r| r.is_ok()).count(),
        1,
        "{results:?}"
    );
    assert_eq!(fs::read_to_string(s.dir.path().join("count")).unwrap(), "1");
    let first = results.drain(..).find_map(Result::ok).unwrap().id;
    assert!(s.svc.task_update(s.manual(&task, "completed")).is_err());
    let second = s.svc.worker_retry(&first, Some("codex".into())).unwrap().id;
    let log = fs::read_to_string(s.dir.path().join("calls")).unwrap();
    assert!(!log.contains("--dangerously-"));
    assert!(s.svc.worker_retry(&first, None).is_err());
    assert!(s.svc.worker_stop(&first).is_err());
    assert!(s.svc.worker_release(&first).is_err());
    assert!(s.svc.worker_done(s.done(&task, &first)).is_err());
    assert!(s.svc.ask(s.ask(&task, &first)).is_err());
    assert!(
        s.svc
            .ask(AskRequest {
                dispatch_id: None,
                ..s.ask(&task, &first)
            })
            .is_err()
    );
    assert_eq!(log, fs::read_to_string(s.dir.path().join("calls")).unwrap());
    assert_eq!(s.svc.worker_show(&second).unwrap().status, "running");
    assert_eq!(s.status(&task), "dispatched");
    assert!(s.svc.gate_list(Some(&s.run), true).unwrap().is_empty());
    let count: i64 = s
        .db()
        .query_row(
            "SELECT count(*) FROM events WHERE event_type='stale_worker_done'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn unidentified_start_does_not_claim_success_or_replay() {
    let s = Scenario::new();
    let task = s.task("工作", &[]);
    fs::write(s.dir.path().join("missing-id"), "").unwrap();
    let err = s.svc.worker_start(s.start(&task)).unwrap_err();
    assert!(err.to_string().contains("UNKNOWN"));
    assert!(s.svc.worker_start(s.start(&task)).is_err());
    let detail = s.svc.run_show(&s.run).unwrap();
    assert_eq!(detail.tasks[0].status, "blocked");
    assert_eq!(detail.dispatches[0].status, "starting");
    assert!(detail.recent_messages.is_empty());
    let id = &detail.dispatches[0].id;
    assert!(s.svc.worker_retry(id, None).is_err());
    assert!(s.svc.worker_stop(id).is_err());
    assert_eq!(fs::read_to_string(s.dir.path().join("count")).unwrap(), "1");
}

#[test]
fn moved_process_unsent_input_or_unconfirmed_close_preserves_the_assignment() {
    let s = Scenario::new();
    let task = s.task("工作", &[]);
    let dispatch = s.svc.worker_start(s.start(&task)).unwrap().id;
    for flag in ["changed-process", "draft", "reject-close", "ignore-close"] {
        let path = s.dir.path().join(flag);
        fs::write(&path, "").unwrap();
        assert!(s.svc.worker_retry(&dispatch, None).is_err(), "{flag}");
        assert_eq!(s.status(&task), "dispatched");
        assert_eq!(s.svc.worker_show(&dispatch).unwrap().status, "running");
        assert_eq!(fs::read_to_string(s.dir.path().join("count")).unwrap(), "1");
        fs::remove_file(path).unwrap();
    }
    s.svc.worker_stop(&dispatch).unwrap();
    assert_eq!(s.status(&task), "ready");
    assert!(s.svc.worker_stop(&dispatch).is_err());
    let next = s.svc.worker_retry(&dispatch, None).unwrap();
    assert_ne!(next.id, dispatch);
}

#[test]
fn gate_locks_manual_completion_dispatch_and_downstream_until_resolved() {
    let s = Scenario::new();
    let task = s.task("工作", &[]);
    let next = s.task("下游", &[&task]);
    let id = s.svc.worker_start(s.start(&task)).unwrap().id;
    let mut wrong = s.ask(&task, &id);
    wrong.run_id = Some("unrelated".into());
    assert!(s.svc.ask(wrong).is_err());
    assert!(s.svc.ask(s.ask(&next, &id)).is_err());
    let gate = s
        .svc
        .ask(AskRequest {
            run_id: None,
            task_id: None,
            ..s.ask(&task, &id)
        })
        .unwrap()
        .gate;
    assert_eq!(gate.task_id.as_deref(), Some(task.as_str()));
    assert_eq!(gate.run_id.as_deref(), Some(s.run.as_str()));
    assert!(s.svc.worker_done(s.done(&task, &id)).is_err());
    assert!(s.svc.worker_retry(&id, None).is_err());
    assert!(s.svc.task_update(s.manual(&task, "completed")).is_err());
    assert!(s.svc.task_update(s.manual(&next, "ready")).is_err());
    assert!(s.svc.task_update(s.manual(&next, "completed")).is_err());
    assert_eq!(s.status(&task), "blocked");
    assert_eq!(s.status(&next), "pending");
    s.svc.gate_resolve(resolve(&gate.id, "同意")).unwrap();
    s.svc.worker_done(s.done(&task, &id)).unwrap();
    assert_eq!(s.status(&next), "ready");
    let msg = s
        .svc
        .mail_check(MailCheckRequest {
            run_id: Some(s.run.clone()),
            to_addr: None,
            peek: false,
            all: false,
            wait_secs: 0,
        })
        .unwrap();
    assert_eq!(msg.count, 2);
    assert!(
        msg.messages
            .iter()
            .all(|m| m.to_addr == format!("run:{}", s.run) && m.acked_at.is_some())
    );
    let replies = s
        .svc
        .mail_check(MailCheckRequest {
            run_id: None,
            to_addr: Some(format!("dispatch:{id}")),
            peek: true,
            all: false,
            wait_secs: 0,
        })
        .unwrap();
    assert_eq!(replies.count, 2);
    assert_eq!(replies.messages[1].body, "同意");
}

#[test]
fn independent_acceptance_requires_current_version_each_check_and_authorization() {
    let s = Scenario::new();
    let spec = json!({"acceptance":{"version":"v1","checks":["提交","读回"],"authorization_required":true}});
    let task = s.task(&spec.to_string(), &[]);
    let next = s.task("发布", &[&task]);
    assert!(s.svc.task_update(s.manual(&task, "completed")).is_err());
    let first = s.svc.worker_start(s.start(&task)).unwrap().id;
    let report = s.svc.worker_done(s.done(&task, &first)).unwrap();
    assert_eq!(report.status, "blocked");
    let data = report.data.unwrap();
    assert_eq!(data["unlocked_tasks"], json!([]));
    let gate = data["acceptance_gate_id"].as_str().unwrap();
    assert!(s.svc.worker_release(&first).is_err());
    assert!(s.svc.worker_retry(&first, None).is_err());
    assert!(s.svc.task_update(s.manual(&task, "completed")).is_err());
    assert_eq!(s.status(&next), "pending");
    let mut accept = json!({"decision":"accept","version":"v1","evidence":{"提交":"证明甲","读回":"证明乙"},"authorization":"授权原文"});
    for (pointer, bad) in [
        ("/version", "v0"),
        ("/evidence/读回", " "),
        ("/authorization", ""),
    ] {
        let mut wrong = accept.clone();
        *wrong.pointer_mut(pointer).unwrap() = json!(bad);
        assert!(
            s.svc
                .gate_resolve(resolve(gate, &wrong.to_string()))
                .is_err()
        );
        assert_eq!(s.status(&next), "pending");
    }
    let self_review = GateResolveRequest {
        resolved_by: Some(first.clone()),
        ..resolve(gate, &accept.to_string())
    };
    assert!(s.svc.gate_resolve(self_review).is_err());
    let reject = json!({"decision":"reject","reason":"需重测"});
    s.svc
        .gate_resolve(resolve(gate, &reject.to_string()))
        .unwrap();
    assert_eq!(s.status(&task), "failed");
    let second = s.svc.worker_retry(&first, None).unwrap().id;
    assert!(
        s.svc
            .gate_resolve(resolve(gate, &accept.to_string()))
            .unwrap()
            .conflict
    );
    assert_eq!(s.status(&task), "dispatched");
    let report = s.svc.worker_done(s.done(&task, &second)).unwrap();
    let data = report.data.unwrap();
    let current = data["acceptance_gate_id"].as_str().unwrap();
    assert_ne!(current, gate);
    accept["evidence"]["读回"] = json!("复验凭据");
    let accepted = s
        .svc
        .gate_resolve(resolve(current, &accept.to_string()))
        .unwrap();
    assert_eq!(accepted.unlocked_tasks, vec![next.clone()]);
    assert_eq!(s.status(&task), "completed");
    assert_eq!(s.status(&next), "ready");
    assert_eq!(
        s.svc
            .gate_resolve(resolve(current, &accept.to_string()))
            .unwrap()
            .status,
        "already_resolved"
    );
    assert!(s.svc.worker_retry(&first, None).is_err());
    assert!(s.svc.worker_retry(&second, None).is_err());
}

#[test]
fn failing_mail_insert_rolls_back_question_and_worker_result() {
    let s = Scenario::new();
    let task = s.task("工作", &[]);
    let id = s.svc.worker_start(s.start(&task)).unwrap().id;
    let db = s.db();
    db.execute_batch("CREATE TRIGGER fail_mail BEFORE INSERT ON orch_messages BEGIN SELECT RAISE(ABORT, 'mail unavailable'); END;").unwrap();
    assert!(s.svc.ask(s.ask(&task, &id)).is_err());
    assert!(s.svc.gate_list(Some(&s.run), true).unwrap().is_empty());
    assert!(s.svc.worker_done(s.done(&task, &id)).is_err());
    assert_eq!(s.status(&task), "dispatched");
    assert_eq!(s.svc.worker_show(&id).unwrap().status, "running");
    db.execute_batch("DROP TRIGGER fail_mail").unwrap();
    let report = s
        .svc
        .worker_done(WorkerDoneRequest {
            outcome: "failed".into(),
            ..s.done(&task, &id)
        })
        .unwrap();
    assert!(!report.ok);
    assert_eq!(s.status(&task), "failed");
    assert!(s.svc.worker_done(s.done(&task, &id)).is_err());
    let next = s.svc.worker_retry(&id, None).unwrap().id;
    assert_eq!(
        s.svc.worker_done(s.done(&task, &next)).unwrap().status,
        "completed"
    );
    assert_eq!(s.svc.run_show(&s.run).unwrap().run.status, "completed");
}

#[test]
fn cli_and_mcp_share_one_acceptance_gate_and_cannot_bypass_it() {
    let s = Scenario::new();
    let t = s.task(r#"{"acceptance":{"version":"v1","checks":["读回"]}}"#, &[]);
    let next = s.task("下游", &[&t]);
    let worker = s
        .cli()
        .args([
            "hub",
            "worker",
            "start",
            "--task",
            &t,
            "--session",
            "session:test",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        worker.status.success(),
        "{}",
        String::from_utf8_lossy(&worker.stderr)
    );
    let worker: Value = serde_json::from_slice(&worker.stdout).unwrap();
    let done=s.mcp("hub_worker_done",json!({"task_id":t,"dispatch_id":worker["id"],"outcome":"succeeded","body":"候选 v1","wake":false}));
    assert_eq!(done["isError"], false, "{done}");
    let receipt: Value =
        serde_json::from_str(done["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(receipt["status"], "blocked");
    let gate = receipt["data"]["acceptance_gate_id"].as_str().unwrap();
    let bypass = s
        .cli()
        .args([
            "hub",
            "task",
            "update",
            &t,
            "--status",
            "completed",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!bypass.status.success());
    let wrong = s.mcp(
        "hub_gate_resolve",
        json!({"gate_id":gate,"resolved_by":"review","resolution":"yes"}),
    );
    assert_eq!(wrong["isError"], true);
    assert_eq!(s.status(&next), "pending");
    let decision = json!({"decision":"accept","version":"v1","evidence":{"读回":"记录甲"}});
    let approved = s
        .cli()
        .args([
            "hub",
            "gate",
            "resolve",
            gate,
            "--resolution",
            &decision.to_string(),
            "--by",
            "review",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        approved.status.success(),
        "{}",
        String::from_utf8_lossy(&approved.stderr)
    );
    let approved: Value = serde_json::from_slice(&approved.stdout).unwrap();
    assert_eq!(approved["unlocked_tasks"], json!([next]));
    let stored: String = s
        .db()
        .query_row("SELECT status FROM orch_tasks WHERE id=?1", [&next], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(stored, "ready");
}

#[test]
fn stale_legacy_gate_cannot_change_a_reassigned_task_or_emit_an_answer() {
    let s = Scenario::new();
    let task = s.task("工作", &[]);
    let first = s.svc.worker_start(s.start(&task)).unwrap().id;
    let second = s.svc.worker_retry(&first, None).unwrap().id;
    let current = s.svc.ask(s.ask(&task, &second)).unwrap().gate;
    let db = s.db();
    db.execute(
        "INSERT INTO orch_gates(id,run_id,task_id,dispatch_id,question,status,created_at)
        VALUES ('legacy',?1,?2,?3,'old','open','t')",
        rusqlite::params![s.run, task, first],
    )
    .unwrap();
    assert!(s.svc.gate_resolve(resolve("legacy", "yes")).is_err());
    assert_eq!(s.status(&task), "blocked");
    assert_eq!(s.svc.worker_show(&second).unwrap().status, "running");
    assert!(
        s.svc
            .gate_list(Some(&s.run), true)
            .unwrap()
            .iter()
            .any(|g| g.id == current.id)
    );
    let answers: i64 = db
        .query_row(
            "SELECT count(*) FROM orch_messages WHERE msg_type='answer'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(answers, 0);
}

impl Scenario {
    fn invoke(&self, actor: &str, args: &[&str]) -> Result<Value, String> {
        let output = self
            .cli()
            .env("REX_BLOCK", actor)
            .arg("hub")
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        if output.status.success() {
            Ok(serde_json::from_slice(&output.stdout).unwrap())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).into_owned())
        }
    }

    fn desk(&self, actor: &str, op: &str, data: Value) -> Result<Value, String> {
        self.invoke(actor, &["desk", op, "--data", &data.to_string()])
    }

    fn enable_desk(&self) {
        for name in ["lead", "next", "side"] {
            fs::write(self.dir.path().join(format!("worker-{name}")), "claude").unwrap();
        }
        self.desk("block:bootstrap","init",
            json!({"name":"desk","aliases":["former"],"target":"block:lead","version":"1","note":"协作入口"})).unwrap();
        self.desk("block:bootstrap","register",
            json!({"name":"side","target":"block:side","kind":"standing","version":"1","note":"独立职责"})).unwrap();
    }

    fn spawn(&self, task: &str) -> Value {
        let started = self
            .invoke(
                "block:lead",
                &[
                    "worker",
                    "start",
                    "--task",
                    task,
                    "--session",
                    "session:test",
                ],
            )
            .unwrap();
        started["data"].clone()
    }

    fn acknowledge(&self, actor: &str, message: &Value) {
        self.desk(actor, "receive", json!({"id":message["id"]}))
            .unwrap();
        self.desk(
            actor,
            "process",
            json!({"id":message["id"],"note":"已核实本次派发和交付"}),
        )
        .unwrap();
    }
}

#[test]
fn last_worker_finishes_during_transfer_and_only_successor_receives_archived_run_mail() {
    let s = Scenario::new();
    let task = s.task("单项任务", &[]);
    let unrelated = s
        .svc
        .run_create(RunCreateRequest {
            objective: "无关存量".into(),
            coordinator_block_id: Some("block:unrelated".into()),
            coordinator_session_id: Some("session:test".into()),
        })
        .unwrap()
        .id;
    let private = s
        .svc
        .mail_send(rexkit::hub::MailSendRequest {
            to: format!("run:{unrelated}"),
            subject: "不相关".into(),
            body: "private".into(),
            msg_type: None,
            run_id: Some(unrelated.clone()),
            from_addr: None,
            task_id: None,
            dispatch_id: None,
            wake: false,
        })
        .unwrap()
        .delivered_ids[0];
    let direct = ["block:lead", "former"].map(|to| {
        s.svc
            .mail_send(rexkit::hub::MailSendRequest {
                to: to.into(),
                subject: "原负责人未处理邮件".into(),
                body: format!("发往 {to}"),
                msg_type: None,
                run_id: Some(s.run.clone()),
                from_addr: None,
                task_id: Some(task.clone()),
                dispatch_id: None,
                wake: false,
            })
            .unwrap()
            .delivered_ids[0]
    });
    s.enable_desk();
    let worker = s.spawn(&task);
    let dispatch = worker["dispatch_id"].as_str().unwrap();
    let actor = worker["block_id"].as_str().unwrap();
    let assignment = s
        .invoke(
            actor,
            &["mail", "check", "--to", &format!("dispatch:{dispatch}")],
        )
        .unwrap();
    s.acknowledge(actor, &assignment["messages"][0]);
    let prepare = s
        .desk(
            "block:bootstrap",
            "prepare",
            json!({"name":"desk","target":"block:next","epoch":1,"packet":"packet","safe":true}),
        )
        .unwrap();
    s.invoke(
        actor,
        &[
            "worker",
            "done",
            "--task",
            &task,
            "--dispatch",
            dispatch,
            "--body",
            "已完成单项任务",
            "--no-wake",
        ],
    )
    .unwrap();
    let archive = || {
        s.db().query_row(
        "SELECT status, coordinator_block_id,coordinator_session_id,updated_at FROM orch_runs WHERE id=?1",
        [&s.run],|r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?))
    ).unwrap()
    };
    let closed = archive();
    assert_eq!(closed.0, "completed");
    assert_eq!(closed.1, "block:lead");
    let mut ready = json!({"name":"desk","epoch":1,"version":"1","packet":"packet","summary":"最终报告待签收","seen":prepare["seq"]});
    assert!(s.desk("block:next", "ready", ready.clone()).is_err());
    ready["seen"] = s.desk("block:next", "who", json!({})).unwrap()["seq"].clone();
    let proof = s.desk("block:next", "ready", ready).unwrap();
    let switched=s.desk("block:bootstrap","switch",
        json!({"name":"desk","epoch":1,"packet":"packet","reviewed":true,"quiescent":true,"proof":"交接核对完毕","seen":proof["seq"]})).unwrap();
    assert_eq!(switched["runs"], 0);
    assert_eq!(archive(), closed);
    let address = format!("run:{}", s.run);
    let messages = s
        .invoke("block:next", &["mail", "check", "--run", &s.run])
        .unwrap();
    assert_eq!(messages["count"], 1);
    let report = &messages["messages"][0];
    assert_eq!(report["to_addr"], address);
    assert_eq!(report["body"], "已完成单项任务");
    assert_eq!(report["from_addr"], format!("dispatch:{dispatch}"));
    let snapshot = s.desk("block:next", "snapshot", json!({})).unwrap();
    let unread = snapshot["unread"].as_array().unwrap();
    assert!(unread.iter().any(|m| m["id"] == report["id"]));
    assert!(unread.iter().all(|m| m["id"] != private));
    assert!(
        s.invoke("block:next", &["mail", "check", "--run", &unrelated])
            .is_err()
    );
    assert!(
        s.desk("block:next", "receive", json!({"id":private}))
            .is_err()
    );
    for unauthorized in ["block:side", "block:lead"] {
        assert!(
            s.invoke(unauthorized, &["mail", "check", "--to", &address])
                .is_err()
        );
        assert!(
            s.desk(unauthorized, "receive", json!({"id":report["id"]}))
                .is_err()
        );
    }
    let transferred = s
        .invoke(
            "block:next",
            &["mail", "check", "--to", "former", "--run", &s.run],
        )
        .unwrap();
    assert_eq!(transferred["count"], 2);
    for (id, message) in direct
        .iter()
        .zip(transferred["messages"].as_array().unwrap())
    {
        assert_eq!(message["id"], *id);
        assert_eq!(message["to_addr"], "block:next");
        assert!(unread.iter().any(|m| m["id"] == *id));
        assert!(s.desk("block:lead", "receive", json!({"id":id})).is_err());
        s.acknowledge("block:next", message);
    }
    s.acknowledge("block:next", report);
    assert_eq!(
        s.invoke("block:next", &["mail", "check", "--to", &address])
            .unwrap()["count"],
        0
    );
    assert_eq!(archive(), closed);
}

#[test]
fn timed_out_ask_replies_belong_only_to_the_current_worker() {
    let s = Scenario::new();
    let task = s.task("等待问题答复", &[]);
    let other = s.task("另一个任务", &[]);
    s.enable_desk();
    let worker = s.spawn(&task);
    let another = s.spawn(&other);
    let actor = worker["block_id"].as_str().unwrap();
    let dispatch = worker["dispatch_id"].as_str().unwrap();
    let address = format!("dispatch:{dispatch}");
    let question = s
        .invoke(
            actor,
            &[
                "ask",
                "--task",
                &task,
                "--dispatch",
                dispatch,
                "--question",
                "是否继续",
                "--wait",
                "1",
                "--no-wake",
            ],
        )
        .unwrap();
    assert_eq!(question["resolved"], false);
    assert!(
        question["next_command"]
            .as_str()
            .unwrap()
            .contains(&address)
    );
    let gate = question["gate"]["id"].as_str().unwrap();
    s.invoke(
        "block:lead",
        &["gate", "resolve", gate, "--resolution", "可以继续"],
    )
    .unwrap();
    let inbox = || s.invoke(actor, &["mail", "check", "--to", &address]);
    let messages = inbox().unwrap();
    assert_eq!(messages["peek"], true);
    let answer = messages["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["msg_type"] == "answer")
        .unwrap();
    assert_eq!(answer["body"], "可以继续");
    for other in [
        another["block_id"].as_str().unwrap(),
        "block:side",
        "block:lead",
    ] {
        assert!(
            s.invoke(other, &["mail", "check", "--to", &address])
                .is_err()
        );
        assert!(
            s.desk(other, "receive", json!({"id":answer["id"]}))
                .is_err()
        );
    }
    s.acknowledge(actor, answer);
    assert_eq!(inbox().unwrap()["count"], 1);
    let unprocessed = &messages["messages"][0]["id"];
    let done = || {
        s.invoke(
            actor,
            &[
                "worker",
                "done",
                "--task",
                &task,
                "--dispatch",
                dispatch,
                "--body",
                "已核对答复",
                "--no-wake",
            ],
        )
    };
    let send = |to: &str| {
        s.invoke(
            "block:lead",
            &["mail", "send", "--to", to, "--body", "补充事项"],
        )
    };
    assert!(done().unwrap_err().contains("未处理"));
    s.desk(actor, "receive", json!({"id":unprocessed})).unwrap();
    assert!(done().unwrap_err().contains("未处理"));
    s.desk(
        actor,
        "process",
        json!({"id":unprocessed,"note":"完成签收"}),
    )
    .unwrap();
    for to in [&address[..], actor] {
        let mail = send(to).unwrap();
        let pending = done().unwrap_err();
        assert!(pending.contains("未处理"), "{pending}");
        let current = s.invoke(actor, &["mail", "check", "--to", to]).unwrap();
        assert_eq!(current["messages"][0]["id"], mail["delivered_ids"][0]);
        s.acknowledge(actor, &current["messages"][0]);
    }
    assert_eq!(done().unwrap()["status"], "completed");
    for to in [&address[..], actor, "1"] {
        assert!(send(to).is_err(), "expired address {to}");
    }
    assert!(
        s.invoke(
            "block:lead",
            &[
                "mail",
                "send",
                "--to",
                "side",
                "--dispatch",
                dispatch,
                "--body",
                "迟到追加"
            ]
        )
        .is_err()
    );
    assert!(inbox().is_err());
    assert!(s.desk(actor, "receive", json!({"id":unprocessed})).is_err());
    assert!(
        s.desk(actor, "process", json!({"id":unprocessed,"note":"过期"}))
            .is_err()
    );
}

impl Scenario {
    fn scope(&self) -> Value {
        serde_json::from_slice(&fs::read(self.dir.path().join("scope.json")).unwrap()).unwrap()
    }

    fn worker_input(&self, time: &str, text: &str) {
        let log = self.dir.path().join(".claude/projects/-simulated/1.jsonl");
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        let mut out = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .unwrap();
        writeln!(
            out,
            "{}",
            json!({"type":"user","timestamp":time,"message":{"role":"user","content":text}})
        )
        .unwrap();
    }

    fn finished_managed_dispatch(&self) -> String {
        let task = self.task("需要核实最后一条插话", &[]);
        self.enable_desk();
        fs::write(self.dir.path().join("scope.json"),json!({"allow":[{
            "session_id":"session:test","block_id":"block:lead","engine":"claude","pid":40000,"engine_session_id":"lead"
        }]}).to_string()).unwrap();
        self.worker_input("2026-01-01T00:00:00Z", "仅验证当前任务");
        let worker = self.spawn(&task);
        let dispatch = worker["dispatch_id"].as_str().unwrap();
        let actor = worker["block_id"].as_str().unwrap();
        let scope = self.scope();
        assert_eq!(scope["allow"][1]["block_id"], actor);
        assert!(scope["allow"][1]["session_file"].is_string(), "{scope}");
        assert!(
            self.invoke("block:lead", &["worker", "stop", dispatch])
                .is_err()
        );
        assert!(
            self.invoke("block:lead", &["worker", "retry", dispatch])
                .is_err()
        );
        let mail = self
            .invoke(
                actor,
                &["mail", "check", "--to", &format!("dispatch:{dispatch}")],
            )
            .unwrap();
        self.acknowledge(actor, &mail["messages"][0]);
        self.invoke(
            actor,
            &[
                "worker",
                "done",
                "--task",
                &task,
                "--dispatch",
                dispatch,
                "--body",
                "提交交付记录",
                "--no-wake",
            ],
        )
        .unwrap();
        let reports = self
            .invoke("block:lead", &["mail", "check", "--run", &self.run])
            .unwrap();
        let report = &reports["messages"][0];
        let before = self
            .invoke("block:lead", &["worker", "release", dispatch])
            .unwrap_err();
        assert!(before.contains("最终回报"), "{before}");
        self.acknowledge("block:lead", report);
        let missing = self
            .invoke("block:lead", &["worker", "release", dispatch])
            .unwrap_err();
        assert!(missing.contains("插话读取进度"), "{missing}");
        let peek = self
            .invoke("block:lead", &["interventions", "--advance"])
            .unwrap();
        assert_eq!(peek["count"], 1, "{peek}");
        dispatch.to_string()
    }
}

#[test]
fn managed_release_requires_processed_report_and_tail_before_removing_only_its_worker() {
    let s = Scenario::new();
    let dispatch = s.finished_managed_dispatch();
    let scope = s.scope();
    let release = || s.invoke("block:lead", &["worker", "release", &dispatch]);
    let status = || {
        s.db()
            .query_row(
                "SELECT status FROM orch_dispatches WHERE id=?1",
                [&dispatch],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
    };
    for marker in ["changed-process", "draft", "queued", "ignore-close"] {
        let path = s.dir.path().join(marker);
        fs::write(&path, "").unwrap();
        assert!(release().is_err(), "{marker}");
        fs::remove_file(path).unwrap();
        assert_eq!(scope, s.scope());
        assert!(s.dir.path().join("worker-1").is_file());
        assert_eq!(status(), "completed");
    }
    assert_eq!(release().unwrap()["status"], "released");
    assert_eq!(s.scope()["allow"], json!([scope["allow"][0]]));
    assert!(s.dir.path().join("closed-1").is_file());
    assert_eq!(status(), "released");
}

#[test]
fn managed_release_preserves_late_input_even_after_cursor_advance() {
    let s = Scenario::new();
    let dispatch = s.finished_managed_dispatch();
    let scope = s.scope();
    let input = json!({"type":"user","timestamp":"2025-01-01T00:00:00Z",
                     "message":{"role":"user","content":"继续保留当前工作"}});
    fs::write(s.dir.path().join("inject"), format!("{input}\n")).unwrap();
    let release = || {
        s.invoke("block:lead", &["worker", "release", &dispatch])
            .unwrap_err()
    };
    let late = release();
    assert!(late.contains("尾部"), "{late}");
    let read = s
        .invoke("block:lead", &["interventions", "--advance"])
        .unwrap();
    assert_eq!(read["count"], 1);
    let late = release();
    assert!(late.contains("新插话"), "{late}");
    assert_eq!(s.scope(), scope);
    assert!(s.dir.path().join("worker-1").is_file());
    assert!(
        !fs::read_to_string(s.dir.path().join("calls"))
            .unwrap()
            .contains("block.close")
    );
}

#[test]
fn mail_wake_tracks_role_for_bare_id_and_live_labels_across_transfer() {
    let s = Scenario::new();
    let rex = s.dir.path().join("fixture-rex");
    fs::rename(&rex, s.dir.path().join("base-rex")).unwrap();
    fs::write(&rex,r#"#!/bin/sh
set -eu
cd "$(dirname "$0")"
case "$1 $2" in
"session inspect")
    ./base-rex "$@" | sed 's/"block_id":"block:lead"/"block_id":"block:lead","label":"old-console"/g; s/"block_id":"block:next"/"block_id":"block:next","label":"new-console"/g'
    ;;
"block call")
    case "$7" in
    input)
        case "${8:-}" in
        *'"paste"'*) printf '%s\n' "$6" >> wakes ;;
        esac
        printf '{"ok":true}' ;;
    format) printf '{"text":"❯ "}' ;;
    *) exec ./base-rex "$@" ;;
    esac ;;
*) exec ./base-rex "$@" ;;
esac
"#).unwrap();
    fs::set_permissions(
        &rex,
        fs::metadata(s.dir.path().join("base-rex"))
            .unwrap()
            .permissions(),
    )
    .unwrap();
    s.enable_desk();
    fs::write(s.dir.path().join("worker-free"), "claude").unwrap();
    let send = |to: &str| {
        s.invoke(
            "block:side",
            &["mail", "send", "--to", to, "--body", "交接信息", "--wake"],
        )
    };
    s.desk(
        "block:bootstrap",
        "prepare",
        json!({"name":"desk","target":"block:next","epoch":1,"packet":"packet","safe":true}),
    )
    .unwrap();
    let pre = send("lead").unwrap();
    assert_eq!(pre["resolved_recipients"], json!(["block:lead"]));
    assert_eq!(pre["woken_blocks"], json!([]));
    for invalid in [
        "next",
        "new-console",
        "block:next",
        "block:free",
        "missing",
        "run:missing",
        "dispatch:missing",
    ] {
        assert!(send(invalid).is_err(), "{invalid}");
    }
    assert!(!s.dir.path().join("wakes").exists());
    let seq = s.desk("block:next", "who", json!({})).unwrap()["seq"].clone();
    let ready=s.desk("block:next","ready",
        json!({"name":"desk","epoch":1,"version":"1","packet":"packet","summary":"可接管","seen":seq})).unwrap();
    s.desk("block:bootstrap","switch",
        json!({"name":"desk","epoch":1,"packet":"packet","reviewed":true,"quiescent":true,"proof":"核对完毕","seen":ready["seq"]})).unwrap();
    for to in ["lead", "old-console", "next", "new-console"] {
        let result = send(to).unwrap();
        assert_eq!(result["resolved_recipients"], json!(["block:next"]), "{to}");
        assert_eq!(result["woken_blocks"], json!(["block:next"]), "{to}");
    }
    let wakes = fs::read_to_string(s.dir.path().join("wakes")).unwrap();
    assert_eq!(wakes.lines().collect::<Vec<_>>(), vec!["block:next"; 4]);
    let inbox = s.invoke("block:next", &["mail", "check"]).unwrap();
    assert_eq!(inbox["count"], 5);
    assert_eq!(inbox["messages"][0]["id"], pre["delivered_ids"][0]);
}
