use rexkit::hub::delivery::{
    DispatchRequest, build_dispatch_prompt, derive_reply_path, prepare_dispatch_files,
    resolve_target_from_list,
};
use rexkit::hub::discovery::{
    ConversationState, ConversationSummary, Engine, OscStatus, classify_state,
    detect_engine_from_signals, extract_resume_session_id, is_screen_busy, is_screen_confirming,
    is_screen_prompt_empty, is_screen_queued,
};
use rexkit::hub::layout::{build_spawn_command, parse_groups_file};
use rexkit::hub::sessions::{
    InspectDepth, UserIntervention, build_inspect_response, encode_claude_project_dir,
    extract_agy_conversation_uuids, parse_agy_transcript, parse_claude_jsonl, parse_codex_rollout,
    resolve_agy_session_file, resolve_claude_session_file, resolve_codex_session_file,
    strip_user_request_tags,
};
use rexkit::hub::store::HubStore;
use rexkit::rex_client::{FlatBlock, ProcessInfo, ResumeRecord, TerminalProcess};
use std::fs;
use std::path::PathBuf;
use tempfile::TempDir;

fn sample_summary(block_id: &str, label: &str, engine: Engine, state: ConversationState) -> ConversationSummary {
    ConversationSummary {
        session_id: "session:demo".to_string(),
        session_label: "demo".to_string(),
        window_id: "window:1".to_string(),
        window_label: label.to_string(),
        block_id: block_id.to_string(),
        label: label.to_string(),
        flavor: "com.superlogical.terminal.shell".to_string(),
        is_grouped: false,
        is_active_window: false,
        is_focused: false,
        engine,
        state,
        state_reason: "test".to_string(),
        pid: Some(12345),
        candidate_pids: vec![12345],
        process_name: Some(engine.as_str().to_string()),
        cwd: Some("/tmp/demo-repo".to_string()),
        terminal_title: Some(label.to_string()),
        osc_status: None,
        resume_session_id: None,
        session_file: None,
        git: None,
        model: None,
        last_user_message: None,
        last_assistant_summary: None,
        last_activity_at: None,
        screen_tail_hint: None,
    }
}

// ---------------------------------------------------------------------------
// 1. State Machine Priority: AwaitingApproval > Error > Working > Idle > Unknown
// ---------------------------------------------------------------------------

#[test]
fn state_machine_priority_approval_beats_error_and_working() {
    let osc_working = OscStatus {
        state: "working".to_string(),
        msg: Some("Running tool".to_string()),
        ..Default::default()
    };
    let screen = "API Error: 529 overloaded_error\nWorking (12s • esc to interrupt)\nDo you want to proceed? [y/n]\n";
    let (state, reason) = classify_state(Some(&osc_working), screen, Engine::Claude);
    assert_eq!(state, ConversationState::AwaitingApproval, "reason={reason}");

    let osc_blocked = OscStatus {
        state: "blocked".to_string(),
        msg: Some("needs permission".to_string()),
        ..Default::default()
    };
    let (state2, _) = classify_state(Some(&osc_blocked), "API Error: 429 rate_limit_error", Engine::Claude);
    assert_eq!(state2, ConversationState::AwaitingApproval);
}

#[test]
fn state_machine_priority_error_beats_working_and_idle() {
    let osc_working = OscStatus {
        state: "working".to_string(),
        ..Default::default()
    };
    let screen = "esc to interrupt\nAPI Error: 429 rate_limit_error\n❯ \n";
    let (state, _) = classify_state(Some(&osc_working), screen, Engine::Claude);
    assert_eq!(state, ConversationState::Error);

    let osc_error = OscStatus {
        state: "error".to_string(),
        msg: Some("safeguards flagged".to_string()),
        ..Default::default()
    };
    let (state2, _) = classify_state(Some(&osc_error), "❯ ", Engine::Claude);
    assert_eq!(state2, ConversationState::Error);
}

#[test]
fn state_machine_priority_working_beats_idle() {
    let osc_done = OscStatus {
        state: "done".to_string(),
        ..Default::default()
    };
    let screen = "Working (4s • esc to cancel)\n❯ \n";
    let (state, _) = classify_state(Some(&osc_done), screen, Engine::Codex);
    assert_eq!(state, ConversationState::Working);

    let osc_working = OscStatus {
        state: "working".to_string(),
        ..Default::default()
    };
    let (state2, _) = classify_state(Some(&osc_working), "❯ ", Engine::Agy);
    assert_eq!(state2, ConversationState::Working);
}

#[test]
fn state_machine_idle_and_screen_helpers() {
    assert!(is_screen_confirming("Allow once or Allow always?"));
    assert!(is_screen_confirming("Press enter to confirm"));
    assert!(is_screen_busy("Working (10s • esc to interrupt)"));
    assert!(is_screen_queued("Messages to be submitted after next tool call"));
    assert!(is_screen_queued("Queued follow-up inputs"));
    assert!(is_screen_prompt_empty("❯ "));
    assert!(is_screen_prompt_empty("› Ask Codex to do anything"));
    assert!(is_screen_prompt_empty("  > "));
    assert!(!is_screen_prompt_empty("❯ still typing something"));

    let (st_idle, _) = classify_state(None, "done 14:22\n❯ ", Engine::Claude);
    assert_eq!(st_idle, ConversationState::Idle);

    let (st_shell, _) = classify_state(None, "user@host repo %", Engine::Shell);
    assert_eq!(st_shell, ConversationState::Idle);
}

// ---------------------------------------------------------------------------
// 2. Engine Detection & Resume Record Parsing
// ---------------------------------------------------------------------------

#[test]
fn engine_detection_checks_ancestors_and_extracts_resume_id() {
    // Foreground is `cargo`, while `agy` is in ancestors -> must detect Engine::Agy with agy's PID!
    let proc = TerminalProcess {
        foreground: Some(ProcessInfo {
            pid: 9999,
            name: "cargo".to_string(),
            path: "/usr/local/bin/cargo".to_string(),
            invoked_path: None,
            argv0: None,
            cwd: Some("/tmp/project".to_string()),
        }),
        child: Some(ProcessInfo {
            pid: 2000,
            name: "zsh".to_string(),
            path: "/bin/zsh".to_string(),
            invoked_path: None,
            argv0: None,
            cwd: Some("/tmp/project".to_string()),
        }),
        ancestors: vec![ProcessInfo {
            pid: 5555,
            name: "agy".to_string(),
            path: "/opt/homebrew/bin/agy".to_string(),
            invoked_path: None,
            argv0: None,
            cwd: Some("/tmp/project".to_string()),
        }],
        ..Default::default()
    };

    let (eng, pid, name, candidates) = detect_engine_from_signals(Some(&proc), None, &[], None, "");
    assert_eq!(eng, Engine::Agy);
    assert_eq!(pid, Some(5555));
    assert_eq!(name.as_deref(), Some("agy"));
    assert_eq!(candidates[0], 5555);

    let records = vec![
        ResumeRecord {
            program: Some("claude".to_string()),
            cwd: Some("/tmp/project".to_string()),
            reported_at: Some("2026-01-01T00:00:00Z".to_string()),
            command: vec![
                "claude".to_string(),
                "--resume".to_string(),
                "11111111-2222-3333-4444-555555555555".to_string(),
            ],
            chosen: Some(true),
        },
    ];
    assert_eq!(
        extract_resume_session_id(&records).as_deref(),
        Some("11111111-2222-3333-4444-555555555555")
    );
}

// ---------------------------------------------------------------------------
// 3. Claude Code JSONL Parsing & Noise Filtering
// ---------------------------------------------------------------------------

#[test]
fn claude_jsonl_binding_and_noise_filtering() {
    let dir = TempDir::new().unwrap();
    let cwd = "/tmp/demo.repo/app";
    let encoded = encode_claude_project_dir(cwd);
    let proj_dir = dir.path().join(&encoded);
    fs::create_dir_all(&proj_dir).unwrap();

    let uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let jsonl = proj_dir.join(format!("{uuid}.jsonl"));
    let content = [
        r#"{"type":"user","isMeta":true,"timestamp":"2026-05-01T10:00:00Z","sessionId":"aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee","cwd":"/tmp/demo.repo/app","agentName":"worker-a","message":{"role":"user","content":"Meta injection should be ignored"}}"#,
        r#"{"type":"user","isMeta":false,"timestamp":"2026-05-01T10:00:01Z","message":{"role":"user","content":"<command-name>/clear</command-name>"}}"#,
        r#"{"type":"user","isMeta":false,"timestamp":"2026-05-01T10:00:02Z","message":{"role":"user","content":"[Cross-session message from coordinator] ignore me"}}"#,
        r#"{"type":"user","isMeta":false,"timestamp":"2026-05-01T10:00:03Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}"#,
        r#"{"type":"user","isMeta":false,"timestamp":"2026-05-01T10:01:00Z","message":{"role":"user","content":"请先排查登录超时的问题"}}"#,
        r#"{"type":"assistant","timestamp":"2026-05-01T10:01:20Z","message":{"model":"claude-opus-4-6","usage":{"input_tokens":1200,"output_tokens":340},"content":[{"type":"text","text":"已修复并提交 commit 9f8e7d6c，重试策略改为指数退避。"}]}}"#,
        r#"{"type":"queue-operation","operation":"enqueue","timestamp":"2026-05-01T10:02:00Z","content":"顺便补一个单测覆盖超时分支"}"#,
        r#"{"type":"user","isMeta":false,"timestamp":"2026-05-01T10:03:00Z","message":{"role":"user","content":[{"type":"image","source":{"type":"base64"}},{"type":"text","text":"看下这张报错截图"}]}}"#,
        r#"{"type":"user","isMeta":false,"timestamp":"2026-05-01T10:04:00Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","is_error":true,"content":"cargo test failed: assertion failed"}]}}"#,
    ]
    .join("\n");
    fs::write(&jsonl, content).unwrap();

    let resolved = resolve_claude_session_file(
        Some(cwd),
        Some(uuid),
        Some("worker-a"),
        &[],
        dir.path(),
    )
    .expect("should resolve claude jsonl via resume uuid");
    assert_eq!(resolved, jsonl);

    let parsed = parse_claude_jsonl(&jsonl, "fallback", Some("block:1"), &[]).unwrap();
    assert_eq!(parsed.agent_name.as_deref(), Some("worker-a"));
    assert_eq!(parsed.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(parsed.input_tokens, Some(1200));
    assert_eq!(parsed.output_tokens, Some(340));
    assert_eq!(parsed.detected_commits, vec!["9f8e7d6c".to_string()]);
    assert_eq!(parsed.errors.len(), 1);
    assert!(parsed.errors[0].contains("cargo test failed"));

    // Only the 3 real user inputs should survive filtering
    assert_eq!(parsed.user_messages.len(), 3);
    assert_eq!(parsed.user_messages[0].text, "请先排查登录超时的问题");
    assert!(!parsed.user_messages[0].is_queued);
    assert_eq!(parsed.user_messages[1].text, "顺便补一个单测覆盖超时分支");
    assert!(parsed.user_messages[1].is_queued);
    assert_eq!(parsed.user_messages[2].text, "看下这张报错截图");
}

// ---------------------------------------------------------------------------
// 4. Antigravity (`agy`) Multi-DB Disambiguation & Transcript Parsing
// ---------------------------------------------------------------------------

#[test]
fn agy_disambiguates_main_session_from_subagent_and_strips_user_request_tags() {
    let dir = TempDir::new().unwrap();
    let main_uuid = "11111111-1111-4111-8111-111111111111";
    let sub_uuid = "22222222-2222-4222-8222-222222222222";

    let main_log = dir
        .path()
        .join("brain")
        .join(main_uuid)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    let sub_log = dir
        .path()
        .join("brain")
        .join(sub_uuid)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    fs::create_dir_all(main_log.parent().unwrap()).unwrap();
    fs::create_dir_all(sub_log.parent().unwrap()).unwrap();

    // Main session: has USER_EXPLICIT + <USER_REQUEST> wrapper + PLANNER_RESPONSE
    let main_content = [
        r#"{"step_index":0,"source":"SYSTEM_SDK","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-05-01T09:00:00Z","content":"SessionStart hook"}"#,
        r#"{"step_index":1,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-05-01T09:00:05Z","content":"<USER_REQUEST>\n实现 Markdown 预览器的实时热重载\n</USER_REQUEST>"}"#,
        r#"{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-05-01T09:01:00Z","model":"gemini-4-neon-high","input_tokens":5000,"output_tokens":420,"response":"已完成热重载实现，提交 commit a1b2c3d。"}"#,
        r#"{"step_index":3,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-05-01T09:05:00Z","content":"<USER_REQUEST>顺便把滚动位置保持住</USER_REQUEST>"}"#,
    ]
    .join("\n");
    fs::write(&main_log, main_content).unwrap();

    // Subagent session: only SYSTEM messages (no USER_EXPLICIT), referencing main_uuid as sender
    let sub_content = [
        format!(
            r#"{{"step_index":0,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-05-01T09:00:10Z","content":"[Message] sender={main_uuid} You are a helper worker"}}"#
        ),
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-05-01T09:00:30Z","model":"gemini-4-neon-high","response":"helper done"}"#.to_string(),
    ]
    .join("\n");
    fs::write(&sub_log, sub_content).unwrap();

    // Even when lsof ONLY observes the active subagent's DB (main DB temporarily closed),
    // parent-UUID chasing resolves back to the main coordinator transcript!
    let only_sub_open = vec![dir
        .path()
        .join("conversations")
        .join(format!("{sub_uuid}.db"))];
    let chased = resolve_agy_session_file(&only_sub_open, dir.path(), None, None)
        .expect("should chase sender=<main_uuid> back to main transcript");
    assert_eq!(chased, main_log);

    let open_files = vec![
        dir.path()
            .join("conversations")
            .join(format!("{sub_uuid}.db-wal")),
        dir.path()
            .join("conversations")
            .join(format!("{main_uuid}.db")),
        dir.path()
            .join("conversations")
            .join(format!("{main_uuid}.db-shm")),
    ];
    let uuids = extract_agy_conversation_uuids(&open_files);
    assert_eq!(uuids.len(), 2);

    let chosen = resolve_agy_session_file(
        &open_files,
        dir.path(),
        Some("Markdown 预览器"),
        None,
    )
    .expect("should pick main agy transcript");
    assert_eq!(chosen, main_log);

    assert_eq!(
        strip_user_request_tags("prefix <USER_REQUEST>\nhello world\n</USER_REQUEST> suffix"),
        "hello world"
    );

    let parsed = parse_agy_transcript(&main_log, "agy-dev", Some("block:agy"), &[]).unwrap();
    assert!(parsed.has_user_explicit);
    assert_eq!(parsed.model.as_deref(), Some("gemini-4-neon-high"));
    assert_eq!(parsed.input_tokens, Some(5000));
    assert_eq!(parsed.output_tokens, Some(420));
    assert_eq!(parsed.user_messages.len(), 2);
    assert_eq!(parsed.user_messages[0].text, "实现 Markdown 预览器的实时热重载");
    assert_eq!(parsed.user_messages[1].text, "顺便把滚动位置保持住");
    assert_eq!(parsed.detected_commits, vec!["a1b2c3d".to_string()]);
}

// ---------------------------------------------------------------------------
// 5. Codex Rollout Parsing & CWD Fallback Binding
// ---------------------------------------------------------------------------

#[test]
fn codex_rollout_binding_and_parsing() {
    let dir = TempDir::new().unwrap();
    let repo_dir = dir.path().join("repo-x");
    fs::create_dir_all(&repo_dir).unwrap();
    let repo_str = repo_dir.to_string_lossy().into_owned();

    let day_dir = dir.path().join("sessions").join("2026").join("05").join("01");
    fs::create_dir_all(&day_dir).unwrap();
    let rollout = day_dir.join("rollout-2026-05-01T10-00-00-abcd1234.jsonl");

    let content = [
        format!(
            r#"{{"timestamp":"2026-05-01T10:00:00Z","type":"session_meta","payload":{{"id":"codex-sess-1","cwd":"{repo_str}","model":"gpt-5.3-codex"}}}}"#
        ),
        format!(
            r#"{{"timestamp":"2026-05-01T10:00:01Z","type":"turn_context","payload":{{"cwd":"{repo_str}","model":"gpt-5.3-codex"}}}}"#
        ),
        r#"{"timestamp":"2026-05-01T10:00:02Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>cwd=/tmp</environment_context>"}]}}"#.to_string(),
        r#"{"timestamp":"2026-05-01T10:00:05Z","type":"event_msg","payload":{"type":"user_message","message":"帮我逐字段审查接口契约"}}"#.to_string(),
        r#"{"timestamp":"2026-05-01T10:00:05Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"帮我逐字段审查接口契约"}]}}"#.to_string(),
        r#"{"timestamp":"2026-05-01T10:00:30Z","type":"response_item","payload":{"type":"function_call_output","output":"Process exited with code 1\nerror[E0425]: cannot find value `foo`"}}"#.to_string(),
        r#"{"timestamp":"2026-05-01T10:01:00Z","type":"event_msg","payload":{"type":"agent_message","message":"审查发现 2 处字段类型不一致，已在 commit deadbeef 修复。"}}"#.to_string(),
    ]
    .join("\n");
    fs::write(&rollout, content).unwrap();

    let resolved = resolve_codex_session_file(&[], Some(&repo_str), &dir.path().join("sessions"))
        .expect("should match codex rollout by cwd");
    assert_eq!(resolved, rollout);

    // Also test lsof disambiguation when Codex holds both a subagent rollout and main CLI rollout open
    let sub_rollout = day_dir.join("rollout-2026-05-01T10-05-00-subagent.jsonl");
    let sub_content = format!(
        r#"{{"timestamp":"2026-05-01T10:05:00Z","type":"session_meta","payload":{{"id":"codex-sub-1","cwd":"{repo_str}","source":{{"subagent":{{"thread_spawn":{{"parent_thread_id":"codex-sess-1"}}}}}}}}}}"#
    );
    fs::write(&sub_rollout, sub_content).unwrap();
    let codex_dir = dir.path().join(".codex").join("sessions");
    fs::create_dir_all(&codex_dir).unwrap();
    let lsof_sub = codex_dir.join("rollout-2026-05-01T10-05-00-sub.jsonl");
    let lsof_main = codex_dir.join("rollout-2026-05-01T10-00-00-main.jsonl");
    fs::copy(&sub_rollout, &lsof_sub).unwrap();
    fs::copy(&rollout, &lsof_main).unwrap();
    let picked = resolve_codex_session_file(
        &[lsof_sub, lsof_main.clone()],
        Some(&repo_str),
        &codex_dir,
    )
    .expect("should pick main CLI rollout over subagent");
    assert_eq!(picked, lsof_main);

    let parsed = parse_codex_rollout(&rollout, "codex-review", Some("block:cdx"), &[]).unwrap();
    assert_eq!(parsed.session_id.as_deref(), Some("codex-sess-1"));
    assert_eq!(parsed.model.as_deref(), Some("gpt-5.3-codex"));
    // Deduplicates event_msg + response_item and strips <environment_context>
    assert_eq!(parsed.user_messages.len(), 1);
    assert_eq!(parsed.user_messages[0].text, "帮我逐字段审查接口契约");
    assert_eq!(parsed.errors.len(), 1);
    assert!(parsed.errors[0].contains("E0425"));
    assert_eq!(parsed.detected_commits, vec!["deadbeef".to_string()]);

    // Verify 3-tier inspect assembly
    let summary = sample_summary("block:cdx", "codex-review", Engine::Codex, ConversationState::Idle);
    let resp_summary = build_inspect_response(
        summary.clone(),
        Some(parsed.clone()),
        InspectDepth::Summary,
        5,
        10,
        None,
    );
    assert!(resp_summary.turns.is_none());
    assert_eq!(resp_summary.recent_assistant_conclusions.len(), 1);

    let resp_turns = build_inspect_response(
        summary,
        Some(parsed),
        InspectDepth::RecentTurns,
        5,
        10,
        None,
    );
    assert_eq!(resp_turns.turns.as_ref().unwrap().len(), 2);
}

// ---------------------------------------------------------------------------
// 6. SQLite Persistence & Independent Multi-Consumer Cursors
// ---------------------------------------------------------------------------

#[test]
fn sqlite_store_snapshots_transitions_and_multi_consumer_cursors() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("hub.db");
    let mut store = HubStore::open(&db_path).unwrap();

    let c1 = sample_summary("block:1", "worker-1", Engine::Claude, ConversationState::Working);
    let c2 = sample_summary("block:2", "worker-2", Engine::Agy, ConversationState::AwaitingApproval);

    let ev1 = store.upsert_conversations(&[c1.clone(), c2.clone()], true).unwrap();
    // New block in AwaitingApproval immediately records an event
    assert_eq!(ev1.len(), 1);
    assert_eq!(ev1[0].label.as_deref(), Some("worker-2"));

    // Transition worker-1 Working -> Idle, worker-2 stays AwaitingApproval
    let mut c1_idle = c1.clone();
    c1_idle.state = ConversationState::Idle;
    let ev2 = store.upsert_conversations(&[c1_idle, c2], true).unwrap();
    assert_eq!(ev2.len(), 1);
    assert_eq!(ev2[0].old_state.as_deref(), Some("working"));
    assert_eq!(ev2[0].new_state.as_deref(), Some("idle"));

    let cached = store.list_cached_conversations().unwrap();
    assert_eq!(cached.len(), 2);

    // Multi-consumer cursor test: `patrol` and `dashboard` advance independently!
    let mk = |id: &str, ts: &str, text: &str| UserIntervention {
        id: id.to_string(),
        engine: Engine::Claude,
        session_id: Some("s1".to_string()),
        block_id: Some("block:1".to_string()),
        label: "worker-1".to_string(),
        session_file: "/tmp/a.jsonl".to_string(),
        timestamp: ts.to_string(),
        text: text.to_string(),
        is_queued: false,
    };

    let items = vec![
        mk("m1", "2099-01-01T10:00:00Z", "first input"),
        mk("m2", "2099-01-01T10:05:00Z", "second input"),
    ];

    // Consumer A (`patrol`) consumes both and advances cursor
    let (_, adv_a, got_a) = store
        .consume_interventions("patrol", None, items.clone(), true)
        .unwrap();
    assert_eq!(got_a.len(), 2);
    assert!(adv_a.is_some());

    // Consumer A polling again with same items sees 0 new messages
    let (_, _, got_a2) = store
        .consume_interventions("patrol", None, items.clone(), true)
        .unwrap();
    assert_eq!(got_a2.len(), 0);

    // Consumer B (`watcher`) has NOT consumed yet -> still sees both!
    let (_, _, got_b) = store
        .consume_interventions("watcher", None, items.clone(), false)
        .unwrap();
    assert_eq!(got_b.len(), 2);

    // Consumer A receives a newer item m3 -> sees only m3
    let mut items_plus = items;
    items_plus.push(mk("m3", "2099-01-01T10:10:00Z", "third input"));
    let (_, _, got_a3) = store
        .consume_interventions("patrol", None, items_plus, true)
        .unwrap();
    assert_eq!(got_a3.len(), 1);
    assert_eq!(got_a3[0].id, "m3");
}

// ---------------------------------------------------------------------------
// 7. Dispatch Prompt Generation, Inline Persistence, Target Resolution, Layout Helpers
// ---------------------------------------------------------------------------

#[test]
fn dispatch_prompt_and_inline_task_persistence() {
    let dir = TempDir::new().unwrap();
    let tasks_dir = dir.path().join("tasks");

    let req = DispatchRequest {
        target: "dev-agy".to_string(),
        session: None,
        task_file: None,
        task: Some("# Task\nFix parser edge case".to_string()),
        reply_file: None,
        from_label: Some("coordinator".to_string()),
        swarm: true,
        wait_approval_secs: 0,
    };

    let (task_path, reply_path) = prepare_dispatch_files(&req, &tasks_dir).unwrap();
    assert!(task_path.is_file());
    assert!(task_path.to_string_lossy().ends_with(".md"));
    assert_eq!(reply_path, derive_reply_path(&task_path));
    assert!(reply_path.to_string_lossy().ends_with(".reply.md"));

    let prompt_swarm = build_dispatch_prompt(&task_path, &reply_path, "coordinator", true);
    assert!(prompt_swarm.starts_with("/swarm "));
    assert!(prompt_swarm.contains("rexkit hub tell coordinator"));
    assert!(prompt_swarm.contains("hub_send"));
    assert!(prompt_swarm.contains(&reply_path.display().to_string()));

    let prompt_normal = build_dispatch_prompt(&task_path, &reply_path, "coordinator", false);
    assert!(!prompt_normal.starts_with("/swarm "));
}

#[test]
fn target_resolution_and_layout_helpers() {
    let blocks = vec![
        FlatBlock {
            session_id: "session:1".to_string(),
            session_label: "main".to_string(),
            window_id: "window:1".to_string(),
            window_label: "group-dev".to_string(),
            block_id: "block:11111111-aaaa".to_string(),
            block_label: "dev-a".to_string(),
            flavor: "com.superlogical.terminal.shell".to_string(),
            is_active_window: true,
            is_focused: true,
        },
        FlatBlock {
            session_id: "session:1".to_string(),
            session_label: "main".to_string(),
            window_id: "window:1".to_string(),
            window_label: "group-dev".to_string(),
            block_id: "block:22222222-bbbb".to_string(),
            block_label: "dev-b".to_string(),
            flavor: "com.superlogical.terminal.shell".to_string(),
            is_active_window: true,
            is_focused: false,
        },
    ];

    assert_eq!(
        resolve_target_from_list(&blocks, "dev-b").unwrap().unwrap().block_id,
        "block:22222222-bbbb"
    );
    assert_eq!(
        resolve_target_from_list(&blocks, "11111111-aaaa").unwrap().unwrap().block_id,
        "block:11111111-aaaa"
    );
    assert!(resolve_target_from_list(&blocks, "missing").unwrap().is_none());

    let cmd_agy = build_spawn_command(
        Engine::Agy,
        "dev-a",
        &PathBuf::from("/tmp/repo"),
        Some("do work"),
        true,
        &[],
    );
    assert_eq!(
        cmd_agy,
        vec!["agy", "--dangerously-skip-permissions", "-i", "do work"]
    );

    let cmd_codex = build_spawn_command(
        Engine::Codex,
        "review",
        &PathBuf::from("/tmp/repo"),
        Some("audit"),
        true,
        &[],
    );
    assert_eq!(
        cmd_codex,
        vec![
            "codex",
            "--dangerously-bypass-approvals-and-sandbox",
            "-C",
            "/tmp/repo",
            "audit"
        ]
    );

    let dir = TempDir::new().unwrap();
    let gf = dir.path().join("groups.txt");
    fs::write(&gf, "# comment\nbackend | dev-a, dev-b\n").unwrap();
    let specs = parse_groups_file(&gf).unwrap();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].name, "backend");
    assert_eq!(specs[0].members, vec!["dev-a", "dev-b"]);
}

#[test]
fn git_metadata_and_utf8_truncation_and_error_depth() {
    use rexkit::hub::discovery::{collect_git_metadata, truncate_chars};
    use rexkit::hub::layout::build_handoff_prompt;
    use std::process::Command;

    // UTF-8 safe truncation on Chinese & Emoji
    let s = "你好世界🚀测试字符串";
    let t = truncate_chars(s, 5);
    assert_eq!(t, "你好世界🚀…");
    assert_eq!(truncate_chars("abc", 5), "abc");

    // Handoff prompt uses unified rexkit CLI / MCP (no hardcoded personal paths)
    let handoff = build_handoff_prompt(Engine::Agy, &PathBuf::from("/tmp/handoff.md"), "coordinator");
    assert!(handoff.contains("rexkit hub tell"));
    assert!(handoff.contains("hub_send"));
    assert!(!handoff.contains("tell.sh"));

    // InspectDepth::Errors & RawScreen
    let summary = sample_summary("block:err", "broken", Engine::Claude, ConversationState::Error);
    let screen = "line1\nAPI Error: 529 overloaded_error\nDo you want to retry? [y/n]\n";
    let resp_err = build_inspect_response(
        summary.clone(),
        None,
        InspectDepth::Errors,
        5,
        10,
        Some(screen.to_string()),
    );
    assert!(resp_err.raw_screen.as_deref().unwrap().contains("overloaded_error"));
    assert!(resp_err.blockers.iter().any(|b| b.contains("screen confirmation")));
    assert!(resp_err.blockers.iter().any(|b| b.contains("screen error")));

    // Real temp git repository metadata collection
    let dir = TempDir::new().unwrap();
    let ok = Command::new("git")
        .args(["init", "-b", "main"])
        .current_dir(dir.path())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        let _ = Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(dir.path())
            .status();
        let _ = Command::new("git")
            .args(["config", "user.name", "Test User"])
            .current_dir(dir.path())
            .status();
        fs::write(dir.path().join("README.md"), "# demo\n").unwrap();
        let _ = Command::new("git")
            .args(["add", "README.md"])
            .current_dir(dir.path())
            .status();
        let _ = Command::new("git")
            .args(["commit", "-m", "init"])
            .current_dir(dir.path())
            .status();
        fs::write(dir.path().join("dirty.txt"), "untracked\n").unwrap();

        let meta = collect_git_metadata(dir.path()).expect("should detect temp git repo");
        assert_eq!(meta.branch.as_deref(), Some("main"));
        assert!(meta.head_short_sha.is_some());
        assert_eq!(meta.dirty_count, 1);
        assert!(!meta.is_worktree);
    }
}
