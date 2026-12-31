#![cfg(unix)]

use rexkit::config::Config;
use rexkit::hub::scope::{Scope, identify};
use rexkit::hub::sessions::{parse_claude_jsonl, parse_codex_rollout};
use rexkit::hub::{
    HistoryResumeRequest, HistorySearchRequest, HubService, InspectDepth, InspectRequest,
    InterventionsRequest, ListFilter, PatrolRequest,
};
use rexkit::rex_client::RexClient;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::fs::{self, FileTimes, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::UNIX_EPOCH;
use tempfile::TempDir;

fn executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn isolated(test: &str, scenario: fn(&Path)) {
    if let Some(home) = std::env::var_os("REXKIT_TEST_ROOT") {
        let root = PathBuf::from(home);
        assert_eq!(std::env::var_os("HOME").unwrap(), root);
        assert!(root.join("fixture-rex").is_file());
        scenario(&root);
        return;
    }
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let rex = root.join("fixture-rex");
    executable(
        &root.join("ps"),
        "#!/bin/sh\nprintf 'Mon Apr 20 10:10:00 2026\\n'\n",
    );
    executable(&root.join("lsof"), "#!/bin/sh\nexit 1\n");
    executable(
        &rex,
        r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$HOME/calls"
case "$1 $2" in
"list --json") printf '{"sessions":[{"session_id":"session:a","label":"A"},{"session_id":"session:b","label":"B"}]}' ;;
"session inspect")
    case "$3" in
    session:a) printf '{"session_id":"session:a","windows":[{"window_id":"window:mixed","label":"PRIVATE_WINDOW","layers":[{"layer_id":"main","blocks":[{"block_id":"block:a","label":"work-a"},{"block_id":"block:private","label":"PRIVATE_LABEL"}]}]}]}' ;;
    session:b) printf '{"session_id":"session:b","windows":[{"window_id":"window:b","layers":[{"layer_id":"main","blocks":[{"block_id":"block:b","label":"work-b"}]}]}]}' ;;
    *) exit 8 ;;
    esac ;;
"block call")
    case "$6" in
    block:a) id=a; pid=41001 ;;
    block:b) [ ! -f "$HOME/offline-b" ] || exit 7; id=b; pid=41002 ;;
    *) printf 'PRIVATE_CONTENT'; exit 9 ;;
    esac
    [ ! -f "$HOME/restarted" ] || pid=49000
    [ ! -f "$HOME/reused" ] || id=private
    case "$7" in
    process) printf '{"foreground":{"pid":%s,"name":"claude","cwd":"/simulated"}}' "$pid" ;;
    program_resume_records)
        if [ -f "$HOME/no-record" ]; then printf '{"records":[]}'; else
        printf '{"records":[{"chosen":true,"program":"claude","command":["claude","--resume","%s"]}]}' "$id"; fi ;;
    format) printf '{"text":"work-%s"}' "$id" ;;
    title) printf '{"title":"work-%s"}' "$id" ;;
    program_status) printf '{"records":[]}' ;;
    *) exit 10 ;;
    esac ;;
*) exit 11 ;;
esac
"#,
    );
    let result = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env_clear()
        .env("PATH", root)
        .env("HOME", root)
        .env("REXKIT_TEST_ROOT", root)
        .env("REXKIT_DATA_DIR", root.join("data"))
        .env("REXKIT_SCOPE_FILE", root.join("scope.json"))
        .env("REX_BIN", &rex)
        .env("REX_BLOCK", "block:self")
        .current_dir(root)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        result.status.success() && stdout.contains("1 passed"),
        "{}\n{}",
        stdout,
        String::from_utf8_lossy(&result.stderr)
    );
}

fn log_path(root: &Path, id: &str) -> PathBuf {
    root.join(format!(".claude/projects/-simulated/{id}.jsonl"))
}

fn entry(root: &Path, id: &str) -> Value {
    json!({
        "session_id": format!("session:{id}"), "block_id": format!("block:{id}"),
        "engine": "claude", "pid": if id == "a" {41001} else {41002},
        "engine_session_id": id, "session_file": log_path(root, id),
    })
}

fn configure(root: &Path, entries: Vec<Value>) {
    fs::write(
        root.join("scope.json"),
        json!({"allow":entries}).to_string(),
    )
    .unwrap();
}

fn user(time: &str, text: &str) -> Value {
    json!({"type":"user","timestamp":time,"message":{"role":"user","content":text}})
}

fn append(path: &Path, event: Value) {
    let mut out = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(out, "{event}").unwrap();
}

fn fixture(root: &Path) -> HubService {
    fs::create_dir_all(log_path(root, "a").parent().unwrap()).unwrap();
    append(
        &log_path(root, "a"),
        user("2026-01-02T09:00:00Z", "permitted"),
    );
    append(
        &log_path(root, "b"),
        user("2026-01-02T08:00:00Z", "second project"),
    );
    append(
        &log_path(root, "private"),
        user("2026-01-02T10:00:00Z", "PRIVATE_CONTENT"),
    );
    configure(root, vec![entry(root, "a")]);
    HubService::new(Config::default()).unwrap()
}

fn mcp(name: &str, arguments: Value, is_error: bool) -> String {
    let request = json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":name,"arguments":arguments}});
    let reply = rexkit::mcp::handle_raw_line(&request.to_string(), &Config::default()).unwrap();
    assert_eq!(reply["result"]["isError"], is_error, "{reply}");
    assert!(!reply.to_string().contains("PRIVATE_"), "{reply}");
    reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string()
}

fn cli(args: &[&str], success: bool) -> Value {
    let child = Command::new(env!("CARGO_BIN_EXE_rexkit"))
        .arg("hub")
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&child.stdout);
    let stderr = String::from_utf8_lossy(&child.stderr);
    assert_eq!(
        child.status.success(),
        success,
        "{args:?} {stdout} {stderr}"
    );
    assert!(
        !stdout.contains("PRIVATE_") && !stderr.contains("PRIVATE_"),
        "{args:?}"
    );
    if success {
        serde_json::from_slice(&child.stdout).unwrap()
    } else {
        Value::Null
    }
}

#[test]
fn scope_precedes_screen_cache_history_and_mcp() {
    isolated("scope_precedes_screen_cache_history_and_mcp", |root| {
        let svc = fixture(root);
        let private = log_path(root, "private");
        let allowed = log_path(root, "a");
        fs::File::open(&allowed)
            .unwrap()
            .set_times(FileTimes::new().set_accessed(UNIX_EPOCH))
            .unwrap();
        fs::File::open(&private)
            .unwrap()
            .set_times(FileTimes::new().set_accessed(UNIX_EPOCH))
            .unwrap();
        let before = fs::metadata(&private).unwrap().accessed().unwrap();
        let listed = svc.list(ListFilter::default()).unwrap();
        assert!(fs::metadata(&allowed).unwrap().accessed().unwrap() > before);
        assert_eq!(listed.total, 1);
        assert_eq!(
            listed.conversations[0].last_user_message.as_deref(),
            Some("permitted")
        );
        assert!(!serde_json::to_string(&listed).unwrap().contains("PRIVATE_"));
        let mut stale = listed.conversations[0].clone();
        stale.last_user_message = Some("PRIVATE_CACHE".into());
        drop(svc.open_store().unwrap());
        let db = Connection::open(svc.db_path()).unwrap();
        db.execute("INSERT INTO conversations (block_id,host,session_id,session_label,window_id,window_label,label,engine,state,state_reason,cwd,session_file,summary_json,updated_at) VALUES ('block:a','local','session:a','A','w','win','a','claude','idle','old',NULL,NULL,?1,'old')",
            params![serde_json::to_string(&stale).unwrap()]).unwrap();
        db.execute("INSERT INTO events (timestamp,event_type,payload_json) VALUES ('old','old','\"PRIVATE_EVENT\"')", []).unwrap();
        db.execute("INSERT INTO session_history VALUES ('private','claude','hidden',0,0,NULL,NULL,NULL,'PRIVATE_HISTORY','secret',1,'old','old')", []).unwrap();
        db.execute("INSERT INTO orch_runs (id,objective,status,created_at,updated_at) VALUES ('old','PRIVATE_RUN','active','old','old')", []).unwrap();
        assert_eq!(svc.cached_dashboard_snapshot(None).unwrap().total, 0);
        assert!(
            svc.open_store()
                .unwrap()
                .recent_events(10, None)
                .unwrap()
                .is_empty()
        );
        assert!(
            svc.open_store()
                .unwrap()
                .list_cached_conversations()
                .unwrap()
                .is_empty()
        );
        let dashboard = svc.dashboard_snapshot().unwrap();
        assert_eq!(dashboard.total, 1);
        assert!(
            !serde_json::to_string(&dashboard)
                .unwrap()
                .contains("PRIVATE_")
        );
        assert!(
            svc.inspect(InspectRequest {
                target: "block:private".into(),
                session: None,
                host: None,
                depth: InspectDepth::RawScreen,
                turns: None
            })
            .is_err()
        );
        assert!(parse_claude_jsonl(&private, "", Some("block:a"), &[]).is_err());
        assert!(
            svc.history_resume(HistoryResumeRequest {
                session_id: "private".into(),
                in_split: false,
                target_session: None
            })
            .is_err()
        );
        let search = HistorySearchRequest {
            query: "".into(),
            agent: None,
            repo_filter: None,
            limit: None,
            refresh: false,
        };
        assert_eq!(svc.history_search(search.clone()).unwrap().indexed_total, 0);
        let live = svc
            .history_search(HistorySearchRequest {
                refresh: true,
                ..search
            })
            .unwrap();
        assert_eq!(live.indexed_total, 1);
        assert_eq!(live.results[0].first_prompt, "permitted");
        assert!(mcp("hub_list", json!({}), false).contains("permitted"));
        assert!(
            mcp(
                "hub_inspect",
                json!({"target":"block:a","depth":"raw_screen"}),
                false
            )
            .contains("permitted")
        );
        mcp(
            "hub_inspect",
            json!({"target":"block:private","depth":"raw_screen"}),
            true,
        );
        mcp("hub_patrol", json!({}), false);
        mcp("hub_user_interventions", json!({}), false);
        mcp("hub_history_search", json!({"refresh":false}), false);
        mcp("hub_history_search", json!({"refresh":true}), false);
        mcp("hub_history_resume", json!({"session_id":"private"}), true);
        assert_eq!(cli(&["ls", "--exclude-shell"], true)["total"], 1);
        assert_eq!(cli(&["ls", "--session", "session:b"], true)["total"], 0);
        assert_eq!(
            cli(&["inspect", "block:a", "--depth", "raw_screen"], true)["raw_screen"],
            "work-a"
        );
        cli(
            &["inspect", "block:private", "--depth", "raw_screen"],
            false,
        );
        assert_eq!(cli(&["patrol"], true)["user_interventions"]["count"], 1);
        assert_eq!(
            cli(
                &["interventions", "--advance", "--consumer", "bridge"],
                true
            )["count"],
            1
        );
        let repeated: Value = serde_json::from_str(&mcp(
            "hub_user_interventions",
            json!({"consumer":"bridge"}),
            false,
        ))
        .unwrap();
        assert_eq!(repeated["count"], 0);
        assert_eq!(fs::metadata(&private).unwrap().accessed().unwrap(), before);
        let calls = fs::read_to_string(root.join("calls")).unwrap();
        assert!(
            !calls.contains("block:private") && !calls.contains("block:b"),
            "{calls}"
        );
        for table in ["events", "conversations", "session_history"] {
            let count: i64 = db
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 1);
        }
        assert!(
            db.query_row("SELECT summary_json FROM conversations", [], |r| r
                .get::<_, String>(0))
                .unwrap()
                .contains("PRIVATE_CACHE")
        );
    });
}

#[test]
fn retired_recipient_cannot_advance_current_patrol() {
    isolated("retired_recipient_cannot_advance_current_patrol", |root| {
        let svc = fixture(root);
        drop(svc.open_store().unwrap());
        let db = Connection::open(svc.db_path()).unwrap();
        db.execute_batch(
            "CREATE TABLE desk_config(installer TEXT, lead TEXT);
             INSERT INTO desk_config VALUES ('block:other','lead');
             CREATE TABLE desk_roles(name TEXT, session_id TEXT, epoch INTEGER, block_id TEXT);",
        )
        .unwrap();
        let outcome = svc.user_interventions(InterventionsRequest {
            advance_cursor: true,
            ..Default::default()
        });
        assert!(outcome.is_err());
        for table in [
            "intervention_sources",
            "intervention_cursors",
            "seen_interventions",
        ] {
            let count: i64 = db
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, 0);
        }
        let result = svc
            .user_interventions(InterventionsRequest::default())
            .unwrap();
        assert_eq!(result.count, 1);
    });
}

#[test]
fn scope_fails_closed_on_bad_config_reuse_and_missing_session() {
    isolated(
        "scope_fails_closed_on_bad_config_reuse_and_missing_session",
        |root| {
            assert!(Scope::load().is_err());
            let svc = fixture(root);
            let history = root.join("scope.history");
            for invalid in ["", "{}", "null", "{\"allow\":{}}"] {
                let _ = fs::remove_dir_all(&history);
                fs::write(root.join("scope.json"), invalid).unwrap();
                assert!(svc.list(ListFilter::default()).is_err());
                assert!(svc.cached_dashboard_snapshot(None).is_err());
            }
            for isolated in [
                "{\"allow\":[],\"other\":1}",
                "{\"allow\":[{\"block_id\":\"*\"}]}",
            ] {
                fs::write(root.join("scope.json"), isolated).unwrap();
                assert_eq!(Scope::load().unwrap().issues().len(), 1);
                assert_eq!(svc.list(ListFilter::default()).unwrap().total, 0);
            }
            let mut wrong = entry(root, "a");
            wrong["session_file"] = json!(log_path(root, "private"));
            configure(root, vec![wrong]);
            assert_eq!(Scope::load().unwrap().issues()[0].field, "session_file");
            assert_eq!(svc.list(ListFilter::default()).unwrap().total, 0);
            configure(root, vec![entry(root, "a"), entry(root, "a")]);
            assert_eq!(Scope::load().unwrap().issues()[0].field, "block_id");
            assert!(Scope::load().unwrap().allows("session:a", "block:a"));
            configure(root, vec![]);
            assert_eq!(svc.list(ListFilter::default()).unwrap().total, 0);
            configure(root, vec![entry(root, "a")]);
            for flag in ["restarted", "reused"] {
                fs::write(root.join(flag), "").unwrap();
                assert_eq!(svc.list(ListFilter::default()).unwrap().total, 0);
                assert_eq!(
                    svc.user_interventions(InterventionsRequest::default())
                        .unwrap()
                        .gaps
                        .len(),
                    1
                );
                fs::remove_file(root.join(flag)).unwrap();
            }
            let calls = fs::read_to_string(root.join("calls")).unwrap();
            assert!(
                !calls.contains("format")
                    && !calls.contains("title")
                    && !calls.contains("program_status")
            );
            fs::write(root.join("no-record"), "").unwrap();
            let rex = RexClient::new();
            let block = rex.list_layout_blocks().unwrap().remove(0);
            let metadata = identify(&rex, &block).unwrap();
            assert_eq!(metadata["pid"], 41001);
            assert!(metadata.get("engine_session_id").is_none());
            assert!(metadata.get("session_file").is_none());
            assert!(metadata["process_started_at"].is_string());
            configure(root, vec![metadata]);
            let list = svc.list(ListFilter::default()).unwrap();
            assert_eq!(list.total, 1);
            assert!(list.conversations[0].last_user_message.is_none());
            let page = svc
                .user_interventions(InterventionsRequest {
                    advance_cursor: true,
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(page.gaps.len(), 1);
            assert!(page.cursor_advanced_to.is_none());
        },
    );
}

#[test]
fn continuous_reads_preserve_middle_pause_ids_pages_and_late_entries() {
    isolated(
        "continuous_reads_preserve_middle_pause_ids_pages_and_late_entries",
        |root| {
            let svc = fixture(root);
            let log = log_path(root, "a");
            let req = InterventionsRequest {
                consumer: "reader".into(),
                limit: Some(1),
                advance_cursor: true,
                ..Default::default()
            };
            let first = svc.user_interventions(req.clone()).unwrap();
            assert_eq!(first.count, 1);
            assert!(!first.has_more);
            assert!(first.gaps.is_empty(), "{:?}", first.gaps);
            let initial_id = first.interventions[0].id.clone();
            let initial_size = fs::metadata(&log).unwrap().len();
            assert!(initial_id.contains(":file:") && initial_id.ends_with(":0"));
            let padding = json!({"type":"system","data":"z".repeat(16*1024)});
            for _ in 0..16 {
                append(&log, padding.clone());
            }
            let mut pause = user("2026-01-02T13:01:00+04:00", "先别推，测试继续");
            pause["uuid"] = json!("stop-1");
            append(&log, pause.clone());
            append(&log, pause.clone());
            pause["uuid"] = json!("stop-2");
            append(&log, pause);
            for _ in 0..140 {
                append(&log, padding.clone());
            }
            append(&log, user("2026-01-02T09:02:00Z", "tail"));
            append(&log, user("2026-01-02T09:04:00Z", "【来自 测试】允许"));
            let peek = svc
                .user_interventions(InterventionsRequest {
                    advance_cursor: false,
                    limit: None,
                    ..req.clone()
                })
                .unwrap();
            assert_eq!(peek.count, 3, "{:?}", peek.gaps);
            assert_eq!(peek.interventions[0].text, "先别推，测试继续");
            assert_eq!(peek.interventions[2].text, "tail");
            assert!(peek.cursor_advanced_to.is_none());
            let zero = svc
                .user_interventions(InterventionsRequest {
                    limit: Some(0),
                    ..req.clone()
                })
                .unwrap();
            assert!(zero.has_more && zero.count == 0 && zero.cursor_advanced_to.is_none());
            let mut read = Vec::new();
            let db = Connection::open(svc.db_path()).unwrap();
            for expected in [true, true, false] {
                let page = svc.user_interventions(req.clone()).unwrap();
                assert_eq!(page.count, 1, "{:?}", page.gaps);
                assert_eq!(page.has_more, expected);
                assert_eq!(
                    page.cursor_advanced_to.as_ref(),
                    Some(&page.interventions[0].timestamp)
                );
                read.push(page.interventions[0].id.clone());
                let snapshot: String = db
                    .query_row("SELECT snapshot FROM intervention_sources", [], |r| {
                        r.get(0)
                    })
                    .unwrap();
                let offset = serde_json::from_str::<Value>(&snapshot).unwrap()["resume_offset"]
                    .as_u64()
                    .unwrap();
                assert_eq!(
                    offset,
                    if expected {
                        initial_size
                    } else {
                        fs::metadata(&log).unwrap().len()
                    }
                );
            }
            assert!(read[0].ends_with("id:stop-1"));
            assert!(read[1].ends_with("id:stop-2"));
            let fast = parse_claude_jsonl(&log, "", Some("block:a"), &[]).unwrap();
            assert_eq!(fast.user_messages[0].id, initial_id);
            assert_eq!(fast.user_messages.last().unwrap().id, read[2]);
            assert!(
                fast.user_messages
                    .iter()
                    .all(|m| m.text != "先别推，测试继续")
            );
            let patrol = svc
                .patrol(PatrolRequest {
                    advance_cursor: true,
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(patrol.user_interventions.count, 4);
            assert!(
                !svc.list(ListFilter::default()).unwrap().conversations[0].has_new_intervention
            );
            let filtered = svc
                .user_interventions(InterventionsRequest {
                    consumer: "other".into(),
                    since: Some("2026-01-02T04:01:00-05:00".into()),
                    limit: None,
                    ..req.clone()
                })
                .unwrap();
            assert_eq!(filtered.count, 3);
            let previous = svc
                .user_interventions(InterventionsRequest {
                    consumer: "other".into(),
                    ..req.clone()
                })
                .unwrap();
            assert_eq!(previous.count, 1);
            assert_eq!(previous.interventions[0].id, initial_id);
            append(&log, user("2026-01-01T23:00:00Z", "late event"));
            assert!(svc.list(ListFilter::default()).unwrap().conversations[0].has_new_intervention);
            let late = svc.user_interventions(req.clone()).unwrap();
            assert_eq!(late.interventions[0].text, "late event");
            let empty = svc.user_interventions(req.clone()).unwrap();
            assert!(
                empty.cursor_advanced_to.is_none() && empty.count == 0 && empty.gaps.is_empty()
            );
            configure(root, vec![entry(root, "a"), entry(root, "b")]);
            let project_b = svc
                .user_interventions(InterventionsRequest {
                    session: Some("session:b".into()),
                    ..req.clone()
                })
                .unwrap();
            assert_eq!(project_b.count, 1);
            assert_eq!(project_b.interventions[0].text, "second project");
            assert_eq!(svc.user_interventions(req).unwrap().count, 0);
        },
    );
}

#[test]
fn moving_an_existing_block_does_not_replay_consumed_user_input() {
    isolated(
        "moving_an_existing_block_does_not_replay_consumed_user_input",
        |root| {
            let svc = fixture(root);
            let read = |consumer: &str| {
                svc.user_interventions(InterventionsRequest {
                    consumer: consumer.into(),
                    advance_cursor: true,
                    ..Default::default()
                })
                .unwrap()
            };
            let first = read("reader");
            assert!(first.gaps.is_empty());
            assert_eq!(first.count, 1);
            let path = root.join("fixture-rex");
            let script = fs::read_to_string(&path).unwrap();
            executable(&path, &script.replace("session:a", "session:moved"));
            let mut binding = entry(root, "a");
            binding["session_id"] = json!("session:moved");
            configure(root, vec![binding]);
            append(
                &log_path(root, "a"),
                user("2026-01-02T08:00:00Z", "先暂停版本发布"),
            );
            let next = read("reader");
            assert!(next.gaps.is_empty());
            assert_eq!(next.count, 1);
            assert_eq!(next.interventions[0].text, "先暂停版本发布");
            assert_eq!(read("reader").count, 0);
            assert_eq!(read("independent").count, 2);
            executable(&path, &script);
            configure(root, vec![entry(root, "a")]);
            assert_eq!(read("reader").count, 0);
        },
    );
}

#[test]
fn failing_source_keeps_its_checkpoint_while_healthy_source_advances() {
    isolated(
        "failing_source_keeps_its_checkpoint_while_healthy_source_advances",
        |root| {
            let svc = fixture(root);
            configure(root, vec![entry(root, "a"), entry(root, "b")]);
            let req = InterventionsRequest {
                consumer: "reader".into(),
                advance_cursor: true,
                ..Default::default()
            };
            assert_eq!(svc.user_interventions(req.clone()).unwrap().count, 2);
            let db = Connection::open(svc.db_path()).unwrap();
            let progress = |block: &str| {
                db.query_row(
                    "SELECT s.snapshot, c.last_timestamp, COUNT(m.intervention_id)
                     FROM intervention_sources s JOIN intervention_cursors c ON c.consumer=s.source
                     JOIN seen_interventions m ON m.consumer=s.source
                     WHERE json_extract(s.source,'$[1]')=?1 GROUP BY s.source",
                    [block],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, usize>(2)?,
                        ))
                    },
                )
                .unwrap()
            };
            let before_b = progress("block:b");
            let a = log_path(root, "a");
            let b = log_path(root, "b");
            fs::write(root.join("offline-b"), "").unwrap();
            append(&a, user("2026-01-02T09:10:00Z", "a1"));
            append(&a, user("2026-01-02T09:11:00Z", "a2"));
            append(&b, user("2026-01-02T08:10:00Z", "先别推"));
            for (i, text) in ["a1", "a2"].iter().enumerate() {
                let page = svc
                    .user_interventions(InterventionsRequest {
                        limit: Some(1),
                        ..req.clone()
                    })
                    .unwrap();
                assert_eq!(page.count, 1);
                assert_eq!(&page.interventions[0].text, text);
                assert_eq!(page.has_more, i == 0);
                assert!(page.gaps.iter().any(|g| g.contains("block:b")));
                assert!(page.cursor_advanced_to.is_some());
                assert_eq!(progress("block:a").2, i + 2);
                assert_eq!(progress("block:b"), before_b);
            }
            let patrol = || {
                svc.patrol(PatrolRequest {
                    consumer: req.consumer.clone(),
                    advance_cursor: true,
                    auto_approve: true,
                    ..Default::default()
                })
                .unwrap()
            };
            let lists = || {
                fs::read_to_string(root.join("calls"))
                    .unwrap()
                    .matches("list --json")
                    .count()
            };
            let previous_lists = lists();
            let empty = patrol();
            assert_eq!(empty.user_interventions.count, 0);
            assert_eq!(empty.user_interventions.gaps.len(), 1);
            assert!(empty.auto_approved.is_empty());
            assert_eq!(lists(), previous_lists + 1);
            fs::remove_file(root.join("offline-b")).unwrap();
            let unbroken = fs::read(&b).unwrap();
            fs::write(&b, "").unwrap();
            append(&a, user("2026-01-02T09:12:00Z", "a3"));
            let partial = patrol();
            assert!(
                partial
                    .user_interventions
                    .gaps
                    .iter()
                    .any(|g| g.contains("截断"))
            );
            assert_eq!(partial.user_interventions.count, 1);
            assert_eq!(partial.user_interventions.interventions[0].text, "a3");
            assert_eq!(progress("block:a").2, 4);
            assert_eq!(progress("block:b"), before_b);
            fs::write(&b, unbroken).unwrap();
            let restored = svc.user_interventions(req.clone()).unwrap();
            assert!(restored.gaps.is_empty());
            assert_eq!(restored.count, 1);
            assert_eq!(restored.interventions[0].text, "先别推");
            assert_eq!(progress("block:b").2, 2);
            let good_snapshot = progress("block:b").0;
            let repair = "UPDATE intervention_sources SET snapshot=?1 WHERE json_extract(source,'$[1]')='block:b'";
            db.execute(repair, ["invalid"]).unwrap();
            append(&a, user("2026-01-02T09:13:00Z", "a4"));
            append(&b, user("2026-01-02T08:11:00Z", "不要发布"));
            let damaged = patrol();
            assert_eq!(damaged.user_interventions.count, 1);
            assert_eq!(damaged.user_interventions.interventions[0].text, "a4");
            assert!(
                damaged
                    .user_interventions
                    .gaps
                    .iter()
                    .any(|g| g.contains("记录损坏"))
            );
            assert_eq!(progress("block:b").0, "invalid");
            db.execute(repair, [good_snapshot]).unwrap();
            let recovered = svc.user_interventions(req.clone()).unwrap();
            assert_eq!(recovered.count, 1);
            assert_eq!(recovered.interventions[0].text, "不要发布");
            assert_eq!(svc.user_interventions(req).unwrap().count, 0);
        },
    );
}

#[test]
fn default_scope_can_restrict_and_unconfigured_cli_preserves_legacy_behavior() {
    isolated(
        "default_scope_can_restrict_and_unconfigured_cli_preserves_legacy_behavior",
        |root| {
            let _svc = fixture(root);
            let list = || {
                let result = Command::new(env!("CARGO_BIN_EXE_rexkit"))
                    .args(["hub", "ls", "--session", "session:b", "--json"])
                    .env_remove("REXKIT_SCOPE_FILE")
                    .output()
                    .unwrap();
                assert!(
                    result.status.success(),
                    "{}",
                    String::from_utf8_lossy(&result.stderr)
                );
                serde_json::from_slice::<Value>(&result.stdout).unwrap()
            };
            assert_eq!(list()["total"], 1);
            let dir = root.join(".config/rexkit");
            fs::create_dir_all(&dir).unwrap();
            fs::copy(root.join("scope.json"), dir.join("scope.json")).unwrap();
            assert_eq!(list()["total"], 0);
            fs::write(dir.join("scope.required"), b"required").unwrap();
            fs::remove_file(dir.join("scope.json")).unwrap();
            assert_eq!(list()["total"], 0);
            fs::remove_dir_all(dir.join("scope.history")).unwrap();
            let missing = Command::new(env!("CARGO_BIN_EXE_rexkit"))
                .args(["hub", "ls", "--session", "session:b", "--json"])
                .env_remove("REXKIT_SCOPE_FILE")
                .output()
                .unwrap();
            assert!(!missing.status.success());
            assert!(String::from_utf8_lossy(&missing.stderr).contains("没有可回退的有效版本"));
        },
    );
}

#[test]
fn damaged_truncated_rotated_and_rewritten_logs_require_reconciliation() {
    isolated(
        "damaged_truncated_rotated_and_rewritten_logs_require_reconciliation",
        |root| {
            let svc = fixture(root);
            let log = log_path(root, "a");
            let req = InterventionsRequest {
                advance_cursor: true,
                ..Default::default()
            };
            let confirmed = svc.user_interventions(req.clone()).unwrap();
            assert_eq!(confirmed.count, 1);
            let original = fs::read_to_string(&log).unwrap();
            let assert_gap = |needle: &str| {
                let page = svc.user_interventions(req.clone()).unwrap();
                assert!(
                    page.gaps.iter().any(|g| g.contains(needle)),
                    "{:?}",
                    page.gaps
                );
                assert!(page.cursor_advanced_to.is_none());
            };
            fs::write(&log, format!("{original}{{\"type\":")).unwrap();
            assert_gap("尚未写完");
            fs::write(&log, &original).unwrap();
            append(
                &log,
                json!({"type":"user","message":{"content":{"unknown":true}}}),
            );
            assert_gap("插话格式不完整");
            fs::write(&log, &original).unwrap();
            append(&log, user("2026-01-02T11:12:00", "missing timezone"));
            assert_gap("插话时间不完整");
            fs::write(&log, original.replace("permitted", "rewritten")).unwrap();
            assert_gap("已读部分");
            fs::write(&log, "").unwrap();
            assert_gap("截断");
            fs::write(&log, &original).unwrap();
            append(&log, user("2026-01-02T09:00:01Z", "recovered"));
            let recovered = svc.user_interventions(req.clone()).unwrap();
            assert_eq!(recovered.count, 1);
            assert_eq!(recovered.interventions[0].text, "recovered");
            fs::rename(&log, log.with_extension("old")).unwrap();
            fs::write(&log, original).unwrap();
            assert_gap("轮换");
            fs::remove_file(&log).unwrap();
            std::os::unix::fs::symlink(log_path(root, "private"), &log).unwrap();
            assert_gap("没有可核实");
            assert!(
                svc.list(ListFilter::default()).unwrap().conversations[0]
                    .last_user_message
                    .is_none()
            );
        },
    );
}

#[test]
fn codex_distinguishes_repeated_inputs_from_dual_recording() {
    isolated(
        "codex_distinguishes_repeated_inputs_from_dual_recording",
        |root| {
            let log = root.join(".codex/sessions/rollout-stamp-example.jsonl");
            fs::create_dir_all(log.parent().unwrap()).unwrap();
            append(
                &log,
                json!({"type":"session_meta","payload":{"id":"example"}}),
            );
            let event = json!({"type":"event_msg","timestamp":"2026-01-02T14:00:00+04:00","payload":{"type":"user_message","message":"repeat"}});
            let response = json!({"type":"response_item","timestamp":"2026-01-02T10:00:00Z","payload":{"role":"user","type":"message","content":[{"text":"repeat"}]}});
            for _ in 0..2 {
                append(&log, event.clone());
                append(&log, response.clone());
            }
            append(&log, response.clone());
            append(&log, response);
            configure(
                root,
                vec![
                    json!({"session_id":"session:a","block_id":"block:a","engine":"codex","pid":41001,"engine_session_id":"example","session_file":log}),
                ],
            );
            let parsed = parse_codex_rollout(&log, "", Some("block:a"), &[]).unwrap();
            assert_eq!(parsed.user_messages.len(), 4);
            let ids: std::collections::HashSet<_> =
                parsed.user_messages.iter().map(|m| &m.id).collect();
            assert_eq!(ids.len(), 4);
        },
    );
}
