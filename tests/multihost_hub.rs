use rexkit::config::Config;
use rexkit::hub::server::validate_loopback_addr;
use rexkit::hub::{
    DeliveryStatus, FocusRequest, GateCreateRequest, GateResolveRequest, HubServerOptions,
    HubService, HubStore, InspectDepth, InspectRequest, ListFilter, MailCheckRequest,
    MailSendRequest, PatrolRequest, RemoteHubClient, RunCreateRequest, SendRequest, SpawnRequest,
    TaskCreateRequest, start_hub_server,
};
use rexkit::rex_client::RexClient;
use rusqlite::Connection;
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// Create a mock `rex` CLI script that supports both local (no `-S`) and remote (`-S devbox-nl`)
/// invocations, plus an unreachable host (`-S offline-host`) to verify graceful fallback.
/// All mutating calls (input, focus, window new) are logged to `log_file`.
fn create_multihost_mock_rex(dir: &Path) -> (PathBuf, PathBuf) {
    let script_path = dir.join("mock-rex");
    let log_path = dir.join("rex-calls.log");
    let script = format!(
        r#"#!/bin/sh
LOG="{}"
HOST="local"
if [ "$1" = "-S" ]; then
    HOST="$2"
    shift 2
fi
echo "HOST=$HOST ARGS=$*" >> "$LOG"

if [ "$HOST" = "offline-host" ]; then
    echo "connection refused: offline-host" >&2
    exit 1
fi

case "$1" in
    hosts)
        if [ "$2" = "--json" ]; then
            cat <<'EOF'
{{
  "home": {{ "label": "", "this_machine": true, "reached": true }},
  "hosts": [
    {{
      "host": {{
        "id": "host:1",
        "label": "devbox-nl",
        "endpoints": ["https://devbox-nl-rex.egret-qilin.ts.net"],
        "host_id": "11111111-2222-3333-4444-555555555555",
        "updated_at": "2026-12-31T19:00:00Z"
      }},
      "from": "home",
      "held": false
    }},
    {{
      "host": {{
        "id": "host:2",
        "label": "offline-host",
        "endpoints": ["https://offline.egret-qilin.ts.net:7297"],
        "host_id": "99999999-8888-7777-6666-555555555555"
      }},
      "from": "home",
      "held": false
    }}
  ],
  "warnings": []
}}
EOF
            exit 0
        fi
        printf "LABEL\tENDPOINTS\tSOURCE\ndevbox-nl\thttps://devbox-nl-rex.egret-qilin.ts.net\tstored\n"
        exit 0
        ;;
    whoami)
        if [ "$HOST" = "devbox-nl" ]; then
            echo '{{"session_id":"session:remote-1","window_id":"window:r1","block_id":"block:remote-worker-1","host_id":"11111111-2222-3333-4444-555555555555"}}'
        else
            echo '{{"session_id":"session:local-1","window_id":"window:l1","block_id":"block:local-lead-1","host_id":"2f50d3f8-ca57-41e3-8616-b8954c86c072"}}'
        fi
        exit 0
        ;;
    list)
        if [ "$HOST" = "devbox-nl" ]; then
            echo '{{"sessions":[{{"session_id":"session:remote-1","label":"devbox"}}]}}'
        else
            echo '{{"sessions":[{{"session_id":"session:local-1","label":"main"}}]}}'
        fi
        exit 0
        ;;
    session)
        if [ "$2" = "inspect" ]; then
            if [ "$HOST" = "devbox-nl" ]; then
                echo '{{"session_id":"session:remote-1","label":"devbox","active_window_id":"window:r1","windows":[{{"window_id":"window:r1","label":"nl-worker","focused_block_id":"block:remote-worker-1","layers":[{{"layer_id":"layer:r1","kind":"tile","blocks":[{{"block_id":"block:remote-worker-1","label":"nl-worker","flavor":"com.superlogical.terminal.shell"}}]}}]}}]}}'
            else
                echo '{{"session_id":"session:local-1","label":"main","active_window_id":"window:l1","windows":[{{"window_id":"window:l1","label":"lead","focused_block_id":"block:local-lead-1","layers":[{{"layer_id":"layer:l1","kind":"tile","blocks":[{{"block_id":"block:local-lead-1","label":"lead","flavor":"com.superlogical.terminal.shell"}}]}}]}}]}}'
            fi
            exit 0
        fi
        ;;
    block)
        if [ "$2" = "call" ]; then
            # args: block call -s <sid> -b <bid> <method> <json>
            METHOD="$7"
            case "$METHOD" in
                process)
                    if [ "$HOST" = "devbox-nl" ]; then
                        echo '{{"foreground":{{"pid":4242,"name":"claude","path":"/usr/local/bin/claude","cwd":"/data/remote-project"}},"ancestors":[]}}'
                    else
                        echo '{{"foreground":{{"pid":1234,"name":"claude","path":"/usr/local/bin/claude","cwd":"/tmp"}},"ancestors":[]}}'
                    fi
                    exit 0
                    ;;
                program_status)
                    echo '{{"records":[{{"state":"idle","app":"claude","updated_at":"2026-12-31T19:55:00Z"}}]}}'
                    exit 0
                    ;;
                program_resume_records)
                    echo '{{"records":[]}}'
                    exit 0
                    ;;
                title)
                    echo '{{"title":"claude"}}'
                    exit 0
                    ;;
                pwd)
                    if [ "$HOST" = "devbox-nl" ]; then
                        echo '{{"pwd":"/data/remote-project"}}'
                    else
                        echo '{{"pwd":"/tmp"}}'
                    fi
                    exit 0
                    ;;
                format)
                    if [ "$HOST" = "devbox-nl" ]; then
                        printf '%s\n' '{{"text":"remote-screen-banner\n❯ "}}'
                    else
                        printf '%s\n' '{{"text":"local-screen-banner\n❯ "}}'
                    fi
                    exit 0
                    ;;
                input)
                    echo '{{"ok":true}}'
                    exit 0
                    ;;
            esac
        elif [ "$2" = "rename" ]; then
            echo '{{"ok":true}}'
            exit 0
        fi
        ;;
    focus)
        echo '{{"ok":true}}'
        exit 0
        ;;
    client)
        echo '{{"clients":[]}}'
        exit 0
        ;;
    window)
        if [ "$2" = "new" ]; then
            echo '{{"window_id":"window:new-1","block_ids":["block:new-1"]}}'
            exit 0
        fi
        ;;
esac
echo "unhandled mock-rex args: $*" >&2
exit 1
"#,
        log_path.display()
    );
    fs::write(&script_path, script).unwrap();
    let mut perms = fs::metadata(&script_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_path, perms).unwrap();
    (script_path, log_path)
}

#[test]
fn multihost_rex_client_args_and_hosts_parsing() {
    let local = RexClient::with_binary(PathBuf::from("/usr/bin/rex"));
    assert!(!local.is_remote());
    assert_eq!(local.host_name(), "local");
    assert_eq!(local.build_command_args(&["list", "--json"]), vec!["list", "--json"]);

    let same_local = local.for_host(Some("local"));
    assert!(!same_local.is_remote());
    assert_eq!(same_local.host_name(), "local");

    let remote = local.for_host(Some("devbox-nl"));
    assert!(remote.is_remote());
    assert_eq!(remote.host_name(), "devbox-nl");
    assert_eq!(
        remote.build_command_args(&["list", "--json"]),
        vec!["-S", "devbox-nl", "list", "--json"]
    );

    let json_hosts = RexClient::parse_hosts_json(
        r#"{
            "home": { "label": "", "this_machine": true },
            "hosts": [
                {
                    "host": {
                        "id": "host:abc",
                        "label": "devbox-nl",
                        "endpoints": ["https://devbox-nl-rex.egret-qilin.ts.net"],
                        "host_id": "uuid-devbox"
                    },
                    "from": "home",
                    "held": false
                }
            ]
        }"#,
    )
    .unwrap();
    assert_eq!(json_hosts.len(), 1);
    assert_eq!(json_hosts[0].label, "devbox-nl");
    assert_eq!(json_hosts[0].host_id.as_deref(), Some("uuid-devbox"));
    assert_eq!(
        json_hosts[0].endpoints,
        vec!["https://devbox-nl-rex.egret-qilin.ts.net"]
    );

    let table_hosts = RexClient::parse_hosts_table(
        "LABEL       ENDPOINTS                                    SOURCE\n\
         devbox-nl   https://devbox-nl-rex.egret-qilin.ts.net     stored\n\
         mac-studio  ssh://builder@mac-studio.ts.net              stored\n",
    );
    assert_eq!(table_hosts.len(), 2);
    assert_eq!(table_hosts[0].label, "devbox-nl");
    assert_eq!(table_hosts[1].label, "mac-studio");
}

#[test]
fn sqlite_migration_adds_host_column_safely_and_preserves_legacy_rows() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("legacy-hub.db");

    // Create a legacy DB without `host` columns on any of the 5 tables
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "
            CREATE TABLE conversations (
                block_id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                session_label TEXT NOT NULL,
                window_id TEXT NOT NULL,
                window_label TEXT NOT NULL,
                label TEXT NOT NULL,
                engine TEXT NOT NULL,
                state TEXT NOT NULL,
                state_reason TEXT NOT NULL,
                cwd TEXT,
                session_file TEXT,
                summary_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            INSERT INTO conversations VALUES (
                'block:legacy-1', 'session:1', 'main', 'window:1', 'dev', 'dev',
                'claude', 'idle', 'ok', '/tmp', NULL, '{}', '2026-12-30T00:00:00Z'
            );
            CREATE TABLE orch_dispatches (
                id TEXT PRIMARY KEY,
                run_id TEXT NOT NULL,
                task_id TEXT NOT NULL,
                agent TEXT NOT NULL,
                model TEXT,
                label TEXT NOT NULL,
                session_id TEXT,
                block_id TEXT,
                worktree_path TEXT,
                branch TEXT,
                status TEXT NOT NULL,
                preamble TEXT NOT NULL,
                outcome TEXT,
                result_body TEXT,
                files_modified_json TEXT NOT NULL DEFAULT '[]',
                archive_output TEXT,
                created_at TEXT NOT NULL,
                finished_at TEXT
            );
            INSERT INTO orch_dispatches (id, run_id, task_id, agent, label, status, preamble, created_at)
            VALUES ('disp_1', 'run_1', 'task_1', 'claude', 'w1', 'running', 'go', '2026-12-30T00:00:00Z');
            CREATE TABLE desk_roles (
                name TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                block_id TEXT UNIQUE NOT NULL,
                epoch INTEGER NOT NULL DEFAULT 1,
                kind TEXT NOT NULL,
                note TEXT NOT NULL,
                version TEXT NOT NULL,
                acknowledged TEXT,
                receipt TEXT
            );
            INSERT INTO desk_roles (name, session_id, block_id, kind, note, version)
            VALUES ('lead', 'session:1', 'block:legacy-1', 'lead', 'main', 'v1');
            CREATE TABLE desk_work (
                task_id TEXT PRIMARY KEY,
                project TEXT NOT NULL,
                outcome TEXT NOT NULL,
                owner TEXT NOT NULL,
                next_owner TEXT,
                state TEXT NOT NULL,
                before_pause TEXT,
                revision INTEGER NOT NULL,
                candidate TEXT NOT NULL,
                waiting TEXT,
                evidence TEXT,
                terminal TEXT NOT NULL,
                resource TEXT
            );
            INSERT INTO desk_work (task_id, project, outcome, owner, state, revision, candidate, terminal)
            VALUES ('work_1', 'p1', 'o1', 'lead', 'queued', 0, 'c1', 'report');
            CREATE TABLE desk_transfer (
                name TEXT PRIMARY KEY,
                epoch INTEGER NOT NULL,
                target TEXT UNIQUE NOT NULL,
                session_id TEXT NOT NULL,
                packet TEXT NOT NULL,
                ready TEXT,
                seen INTEGER
            );
            ",
        )
        .unwrap();
    }

    // Open with HubStore -> triggers safe ALTER TABLE migrations
    let store = HubStore::open(&db_path).unwrap();

    // Verify every migrated row got host = 'local'
    let conn = Connection::open(&db_path).unwrap();
    let conv_host: String = conn
        .query_row(
            "SELECT host FROM conversations WHERE block_id = 'block:legacy-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(conv_host, "local");

    let disp_host: String = conn
        .query_row(
            "SELECT host FROM orch_dispatches WHERE id = 'disp_1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(disp_host, "local");

    let role_host: String = conn
        .query_row(
            "SELECT host FROM desk_roles WHERE name = 'lead'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(role_host, "local");

    let work_host: String = conn
        .query_row(
            "SELECT host FROM desk_work WHERE task_id = 'work_1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(work_host, "local");

    // Verify host_capabilities CRUD
    let saved = store
        .set_host_capabilities(
            "devbox-nl",
            &["linux-96c".to_string(), "docker".to_string()],
            Some("Netherlands 96-core server"),
        )
        .unwrap();
    assert_eq!(saved.host, "devbox-nl");
    assert_eq!(saved.capabilities, vec!["linux-96c", "docker"]);
    let fetched = store.get_host_capabilities("devbox-nl").unwrap().unwrap();
    assert_eq!(fetched.notes.as_deref(), Some("Netherlands 96-core server"));
    assert_eq!(store.list_host_capabilities().unwrap().len(), 1);
}

#[test]
fn multihost_discovery_inspect_patrol_and_cross_host_routing() {
    let dir = TempDir::new().unwrap();
    let (mock_rex, log_path) = create_multihost_mock_rex(dir.path());
    let db_path = dir.path().join("hub.db");
    let rex = RexClient::with_binary(mock_rex);

    let mut cfg = Config::default();
    cfg.hub
        .host_capabilities
        .insert("local".to_string(), vec!["ego-browser".to_string()]);
    cfg.hub
        .host_capabilities
        .insert("devbox-nl".to_string(), vec!["linux-96c".to_string()]);

    let svc = HubService::with_overrides(
        rex,
        cfg,
        db_path,
        rexkit::hub::EngineLogRoots::default(),
    )
    .unwrap();

    // 1. list_hosts merges rex hosts + config capabilities
    let hosts = svc.list_hosts().unwrap();
    assert!(hosts.iter().any(|h| h.label == "local" && h.capabilities.contains(&"ego-browser".to_string())));
    assert!(hosts.iter().any(|h| h.label == "devbox-nl" && h.capabilities.contains(&"linux-96c".to_string())));

    // 2. list --host devbox-nl
    let remote_list = svc
        .list(ListFilter {
            host: Some("devbox-nl".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(remote_list.total, 1);
    assert_eq!(remote_list.conversations[0].host, "devbox-nl");
    assert_eq!(remote_list.conversations[0].block_id, "block:remote-worker-1");
    assert_eq!(remote_list.conversations[0].cwd.as_deref(), Some("/data/remote-project"));

    // 3. list --all-hosts aggregates local + devbox-nl and skips offline-host gracefully
    let all_list = svc
        .list(ListFilter {
            all_hosts: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(all_list.total, 2);
    assert!(all_list.conversations.iter().any(|c| c.host == "local"));
    assert!(all_list.conversations.iter().any(|c| c.host == "devbox-nl"));

    // 4. inspect --host devbox-nl uses terminal_format + program_status cleanly without local lsof/JSONL
    let inspected = svc
        .inspect(InspectRequest {
            target: "nl-worker".into(),
            session: None,
            host: Some("devbox-nl".into()),
            depth: InspectDepth::RawScreen,
            turns: None,
        })
        .unwrap();
    assert_eq!(inspected.conversation.host, "devbox-nl");
    assert!(
        inspected
            .raw_screen
            .as_deref()
            .unwrap_or_default()
            .contains("remote-screen-banner")
    );

    // 5. patrol --all-hosts
    let patrol = svc
        .patrol(PatrolRequest {
            all_hosts: true,
            ..Default::default()
        })
        .unwrap();
    assert!(patrol.total_watched >= 1);

    // 6. Cross-host send automatically resolves cached `nl-worker` -> `devbox-nl` without explicit --host!
    let delivery = svc
        .send(SendRequest {
            target: "nl-worker".into(),
            message: "ping remote worker".into(),
            session: None,
            host: None,
            wait_approval_secs: 0,
            wait_typing_secs: 0,
            force: true,
            timeout_secs: Some(4),
        })
        .unwrap();
    assert_eq!(delivery.host, "devbox-nl");
    assert!(matches!(
        delivery.status,
        DeliveryStatus::Delivered | DeliveryStatus::Queued
    ));

    // 7. Remote spawn & focus pass `-S devbox-nl`
    let spawned = svc
        .spawn(SpawnRequest {
            label: "nl-new".into(),
            cwd: PathBuf::from("/data/nonexistent-locally"),
            engine: "claude".into(),
            session: Some("session:remote-1".into()),
            host: Some("devbox-nl".into()),
            prompt: None,
            task_file: None,
            focus: false,
            resume: None,
        })
        .unwrap();
    assert_eq!(spawned.host, "devbox-nl");
    assert!(spawned.ok);

    let focused = svc
        .focus(FocusRequest {
            target: "nl-worker".into(),
            session: None,
            host: Some("devbox-nl".into()),
        })
        .unwrap();
    assert_eq!(focused.host, "devbox-nl");
    assert!(focused.ok);

    let log = fs::read_to_string(&log_path).unwrap();
    assert!(log.contains("HOST=devbox-nl ARGS=block call -s session:remote-1 -b block:remote-worker-1 input"));
    assert!(log.contains("HOST=devbox-nl ARGS=window new -s session:remote-1 nl-new"));
    assert!(log.contains("HOST=devbox-nl ARGS=focus -s session:remote-1 block:remote-worker-1"));
}

#[test]
fn hub_serve_and_satellite_client_roundtrip_with_remote_actor_identity() {
    // 1. Loopback-only enforcement
    assert!(validate_loopback_addr("127.0.0.1:7298").is_ok());
    assert!(validate_loopback_addr("localhost:7298").is_ok());
    assert!(validate_loopback_addr("0.0.0.0:7298").is_err());

    let dir = TempDir::new().unwrap();
    let (mock_rex, _) = create_multihost_mock_rex(dir.path());
    let db_path = dir.path().join("authoritative-hub.db");
    let rex = RexClient::with_binary(mock_rex);

    let auth_svc = HubService::with_overrides(
        rex.clone(),
        Config::default(),
        db_path.clone(),
        rexkit::hub::EngineLogRoots::default(),
    )
    .unwrap();

    // Start authoritative hub server on ephemeral loopback port
    let server = start_hub_server(
        auth_svc,
        HubServerOptions {
            listen: "127.0.0.1:0".to_string(),
            allowed_logins: Vec::new(),
        },
    )
    .unwrap();

    // Satellite client acting as local lead
    let lead_client = HubService::with_overrides(
        rex.clone(),
        Config::default(),
        dir.path().join("unused-satellite-1.db"),
        rexkit::hub::EngineLogRoots::default(),
    )
    .unwrap()
    .with_remote_client(
        RemoteHubClient::new(server.url())
            .with_identity(Some("local".into()), Some("block:local-lead-1".into())),
    );

    // Satellite client acting as remote worker on devbox-nl
    let remote_worker_client = HubService::with_overrides(
        rex.clone(),
        Config::default(),
        dir.path().join("unused-satellite-2.db"),
        rexkit::hub::EngineLogRoots::default(),
    )
    .unwrap()
    .with_remote_client(
        RemoteHubClient::new(server.url())
            .with_identity(Some("devbox-nl".into()), Some("block:remote-worker-1".into())),
    );

    // Satellite client with mismatched host trying to spoof remote worker's block_id
    let spoofed_client = HubService::with_overrides(
        rex.clone(),
        Config::default(),
        dir.path().join("unused-satellite-3.db"),
        rexkit::hub::EngineLogRoots::default(),
    )
    .unwrap()
    .with_remote_client(
        RemoteHubClient::new(server.url())
            .with_identity(Some("wrong-host".into()), Some("block:remote-worker-1".into())),
    );

    // Round-trip: host capabilities
    let cap_rec = lead_client
        .set_host_capabilities("devbox-nl", &["linux-96c".into()], Some("remote box"))
        .unwrap();
    assert_eq!(cap_rec.host, "devbox-nl");
    let hosts = remote_worker_client.list_hosts().unwrap();
    assert!(
        hosts
            .iter()
            .any(|h| h.label == "devbox-nl" && h.capabilities.contains(&"linux-96c".to_string()))
    );

    // Round-trip: list --all-hosts from satellite
    let list = remote_worker_client
        .list(ListFilter {
            all_hosts: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(list.total, 2);

    // Round-trip: desk init (lead on local) + register remote worker on devbox-nl
    let init_res = lead_client
        .desk(
            "init",
            json!({
                "name": "总控",
                "target": "block:local-lead-1",
                "note": "hub lead",
                "version": "v1"
            }),
            false,
        )
        .unwrap();
    assert_eq!(init_res["registered"], true);

    let reg_res = lead_client
        .desk(
            "register",
            json!({
                "name": "nl-dev",
                "target": "block:remote-worker-1",
                "host": "devbox-nl",
                "kind": "standing",
                "note": "remote linux builder",
                "version": "v1"
            }),
            false,
        )
        .unwrap();
    assert_eq!(reg_res["host"], "devbox-nl");
    assert_eq!(reg_res["registered"], true);

    // Remote worker calls `desk who` and `desk ack` transparently via HTTP!
    let who = remote_worker_client.desk("who", json!({}), false).unwrap();
    assert_eq!(who["status"], "worker");
    assert_eq!(who["name"], "nl-dev");
    assert_eq!(who["host"], "devbox-nl");

    // Spoofed host header is rejected by (host, block_id) actor check!
    let spoof_err = spoofed_client.desk("who", json!({}), false);
    assert!(spoof_err.is_err());

    let ack = remote_worker_client
        .desk(
            "ack",
            json!({
                "name": "nl-dev",
                "epoch": 1,
                "version": "v1",
                "summary": "remote worker ready"
            }),
            false,
        )
        .unwrap();
    assert_eq!(ack["received"], "nl-dev");

    // Round-trip: board from satellite
    let board = lead_client.desk("board", json!({}), false).unwrap();
    assert_eq!(board["enabled"], true);
    let roles = board["roles"].as_array().unwrap();
    assert!(roles.iter().any(|r| r["name"] == "nl-dev" && r["host"] == "devbox-nl"));

    // Round-trip: cross-host tell via role name `nl-dev` through authoritative hub
    let tell_res = lead_client
        .send(SendRequest {
            target: "nl-dev".into(),
            message: "hello from authoritative hub".into(),
            session: None,
            host: None,
            wait_approval_secs: 0,
            wait_typing_secs: 0,
            force: false,
            timeout_secs: Some(4),
        })
        .unwrap();
    assert_eq!(tell_res.host, "devbox-nl");
    assert_eq!(tell_res.block_id.as_deref(), Some("block:remote-worker-1"));

    // Round-trip: run / task / mail / gate over HTTP (zero SQLite split-brain!)
    let run = lead_client
        .run_create(RunCreateRequest {
            objective: "Cross-host build".into(),
            coordinator_block_id: Some("block:local-lead-1".into()),
            coordinator_session_id: Some("session:local-1".into()),
        })
        .unwrap();
    let task = lead_client
        .task_create(TaskCreateRequest {
            run_id: run.id.clone(),
            title: "Build on devbox-nl".into(),
            spec: "cargo build".into(),
            depends_on: vec![],
        })
        .unwrap();
    let _mail = lead_client
        .mail_send(MailSendRequest {
            to: "nl-dev".into(),
            subject: "Start".into(),
            body: "Please run build".into(),
            msg_type: Some("status".into()),
            run_id: Some(run.id.clone()),
            from_addr: None,
            task_id: Some(task.id.clone()),
            dispatch_id: None,
            wake: false,
        })
        .unwrap();
    let inbox = remote_worker_client
        .mail_check(MailCheckRequest {
            run_id: None,
            to_addr: None,
            peek: true,
            all: false,
            wait_secs: 0,
        })
        .unwrap();
    assert_eq!(inbox.count, 1);
    assert_eq!(inbox.messages[0].subject, "Start");

    let gate = lead_client
        .gate_create(GateCreateRequest {
            run_id: Some(run.id.clone()),
            task_id: Some(task.id.clone()),
            dispatch_id: None,
            question: "Deploy?".into(),
            options: vec!["yes".into(), "no".into()],
        })
        .unwrap();
    let resolved = lead_client
        .gate_resolve(GateResolveRequest {
            gate_id: gate.id.clone(),
            resolution: "yes".into(),
            resolved_by: None,
        })
        .unwrap();
    assert_eq!(resolved.status, "resolved");

    server.stop();
}

#[test]
fn hub_serve_enforces_tailscale_user_login_allowlist() {
    let dir = TempDir::new().unwrap();
    let (mock_rex, _) = create_multihost_mock_rex(dir.path());
    let db_path = dir.path().join("auth-hub.db");
    let rex = RexClient::with_binary(mock_rex);

    let auth_svc = HubService::with_overrides(
        rex.clone(),
        Config::default(),
        db_path,
        rexkit::hub::EngineLogRoots::default(),
    )
    .unwrap();

    let server = start_hub_server(
        auth_svc,
        HubServerOptions {
            listen: "127.0.0.1:0".to_string(),
            allowed_logins: vec!["xiaobai@sup-any.org".to_string()],
        },
    )
    .unwrap();

    let client = RemoteHubClient::new(server.url());
    // Without Tailscale-User-Login header -> forbidden
    let err = client.get::<serde_json::Value>("/api/v1/hosts");
    assert!(err.is_err());
    assert!(err.unwrap_err().to_string().contains("forbidden"));

    // Health endpoint stays accessible
    let health = client.get::<serde_json::Value>("/health").unwrap();
    assert_eq!(health["status"], "ok");

    server.stop();
}

#[test]
fn unbound_pane_can_tell_lead_with_provenance_but_cannot_manage_or_tell_workers() {
    let dir = TempDir::new().unwrap();
    let (mock_rex, _) = create_multihost_mock_rex(dir.path());
    let db_path = dir.path().join("unbound-lead-hub.db");
    let rex = RexClient::with_binary(mock_rex);

    let auth_svc = HubService::with_overrides(
        rex.clone(),
        Config::default(),
        db_path,
        rexkit::hub::EngineLogRoots::default(),
    )
    .unwrap();

    let server = start_hub_server(
        auth_svc,
        HubServerOptions {
            listen: "127.0.0.1:0".to_string(),
            allowed_logins: Vec::new(),
        },
    )
    .unwrap();

    let lead_client = HubService::with_overrides(
        rex.clone(),
        Config::default(),
        dir.path().join("u1.db"),
        rexkit::hub::EngineLogRoots::default(),
    )
    .unwrap()
    .with_remote_client(
        RemoteHubClient::new(server.url())
            .with_identity(Some("local".into()), Some("block:local-lead-1".into())),
    );

    // Unbound pane on devbox-nl (e.g. newly opened or reopened window)
    let unbound_remote_client = HubService::with_overrides(
        rex.clone(),
        Config::default(),
        dir.path().join("u2.db"),
        rexkit::hub::EngineLogRoots::default(),
    )
    .unwrap()
    .with_remote_client(
        RemoteHubClient::new(server.url())
            .with_identity(Some("devbox-nl".into()), Some("block:fresh-unbound-999".into())),
    );

    // Init desk with lead `调度台` and a standing worker `nl-dev`
    lead_client
        .desk(
            "init",
            json!({
                "name": "调度台",
                "target": "block:local-lead-1",
                "note": "lead",
                "version": "v1"
            }),
            false,
        )
        .unwrap();
    lead_client
        .desk(
            "register",
            json!({
                "name": "nl-dev",
                "target": "block:remote-worker-1",
                "host": "devbox-nl",
                "kind": "standing",
                "note": "worker",
                "version": "v1"
            }),
            false,
        )
        .unwrap();

    // 1. `desk who` on unbound pane returns structured hint
    let who = unbound_remote_client.desk("who", json!({}), false).unwrap();
    assert_eq!(who["status"], "unbound");
    assert_eq!(who["hint"]["can_tell_lead"], true);
    assert_eq!(who["hint"]["lead"], "调度台");

    // 2. Unbound pane CAN send/tell TO active lead (`调度台`), tagged with provenance!
    let res = unbound_remote_client
        .send(SendRequest {
            target: "调度台".into(),
            message: "report from new remote pane".into(),
            session: None,
            host: None,
            wait_approval_secs: 0,
            wait_typing_secs: 0,
            force: false,
            timeout_secs: Some(4),
        })
        .unwrap();
    assert_eq!(res.host, "local");
    assert_eq!(res.block_id.as_deref(), Some("block:local-lead-1"));
    assert!(matches!(
        res.status,
        DeliveryStatus::Delivered | DeliveryStatus::Queued
    ));
    let delivered = res.delivered_text.as_deref().unwrap_or_default();
    assert!(
        delivered.contains("[from unbound host=devbox-nl block=block:fresh-unbound-999]"),
        "expected provenance tag, got: {delivered}"
    );
    assert!(delivered.contains("report from new remote pane"));

    // 3. Unbound pane is STILL rejected when sending to a non-lead worker role (`nl-dev`)
    let err_worker = unbound_remote_client.send(SendRequest {
        target: "nl-dev".into(),
        message: "unauthorized command to worker".into(),
        session: None,
        host: None,
        wait_approval_secs: 0,
        wait_typing_secs: 0,
        force: false,
        timeout_secs: Some(4),
    });
    assert!(err_worker.is_err());
    let msg = err_worker.unwrap_err().to_string();
    assert!(
        msg.contains("unbound") && msg.contains("调度台"),
        "expected clear hint in rejection, got: {msg}"
    );

    // 4. Unbound pane is STILL rejected when attempting manage=true operations
    let err_manage = unbound_remote_client.run_create(RunCreateRequest {
        objective: "unauthorized run".into(),
        coordinator_block_id: None,
        coordinator_session_id: None,
    });
    assert!(err_manage.is_err());

    let err_dispatch = unbound_remote_client.dispatch(rexkit::hub::DispatchRequest {
        target: "调度台".into(),
        task_file: None,
        task: Some("unauthorized dispatch".into()),
        from_label: None,
        session: None,
        host: None,
        swarm: false,
        reply_file: None,
        wait_approval_secs: 0,
        wait_typing_secs: 0,
    });
    assert!(err_dispatch.is_err());

    // 5. Regression: a seated role with a spoofed X-Rex-Host is NOT unbound and MUST be rejected
    // even when trying to send to `调度台`!
    let spoofed_seated_client = HubService::with_overrides(
        rex.clone(),
        Config::default(),
        dir.path().join("u3.db"),
        rexkit::hub::EngineLogRoots::default(),
    )
    .unwrap()
    .with_remote_client(
        RemoteHubClient::new(server.url())
            .with_identity(Some("wrong-host".into()), Some("block:remote-worker-1".into())),
    );
    let err_spoof_send = spoofed_seated_client.send(SendRequest {
        target: "调度台".into(),
        message: "spoofed seated role trying to bypass check_actor".into(),
        session: None,
        host: None,
        wait_approval_secs: 0,
        wait_typing_secs: 0,
        force: false,
        timeout_secs: Some(4),
    });
    assert!(err_spoof_send.is_err());
    assert!(
        err_spoof_send
            .unwrap_err()
            .to_string()
            .contains("调用方主机"),
        "expected host mismatch rejection for spoofed seated role"
    );

    server.stop();
}
