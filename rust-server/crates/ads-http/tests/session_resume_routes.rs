use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ads_acp::{ACP_THREAD_NAMESPACE, build_acp_session_storage_key, load_acp_session_id};
use ads_auth::{AuthConfig, AuthService, hash_password_scrypt};
use ads_contract::native_transcript::NativeTranscriptTurnStatus;
use ads_http::{
    AGY_DEFAULT_AGENT_ID, CODEX_AGENT_ID, CookieSecureMode, NATIVE_AGENT_ID, RouterConfig,
    RuntimeRegistry, RuntimeRegistryConfig, build_router,
};
use ads_runtime::{
    LaneTurn, PromptQueueFuture, PromptQueueRunOutcome, PromptQueueRunner, PromptRunContext,
};
use ads_state::{
    BeginNativeTurn, NativeTranscriptStore, StateDb, StateResult, UpdateNativeTurn,
    UpsertNativeSessionInput, WEB_ACOPILOT_NAMESPACE, WorkspaceDb, get_native_session,
    history_key_for_generation, insert_user, load_native_transcript_override, logical_history_key,
    upsert_native_session,
};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use futures_util::{SinkExt, StreamExt};
use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tower::ServiceExt;

struct ResumeTestHarness {
    app: Router,
    db: StateDb,
    workspace: PathBuf,
    gemini_dir: PathBuf,
    codex_home: PathBuf,
    _tempdir: TempDir,
}

fn setup_resume_harness(default_agent_id: &str) -> ResumeTestHarness {
    setup_resume_harness_inner(default_agent_id, None)
}

struct NoopNativeRunner;

impl PromptQueueRunner for NoopNativeRunner {
    fn run_lane_turn<'a>(
        &'a self,
        _entry: LaneTurn,
        _context: PromptRunContext,
    ) -> PromptQueueFuture<'a, StateResult<PromptQueueRunOutcome>> {
        Box::pin(async { Ok(PromptQueueRunOutcome::success()) })
    }
}

fn setup_resume_harness_with_native(default_agent_id: &str) -> ResumeTestHarness {
    setup_resume_harness_inner(default_agent_id, Some(Arc::new(NoopNativeRunner)))
}

fn setup_resume_harness_inner(
    default_agent_id: &str,
    native_runner: Option<Arc<dyn PromptQueueRunner>>,
) -> ResumeTestHarness {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let db = StateDb::open(tempdir.path().join("state.db")).expect("state db");
    insert_user(
        &db,
        "user-1",
        "admin",
        &hash_password_scrypt("secret"),
        1_700_000_000,
    )
    .expect("insert user-1");
    insert_user(
        &db,
        "user-2",
        "other",
        &hash_password_scrypt("secret"),
        1_700_000_000,
    )
    .expect("insert user-2");

    let workspace = tempdir.path().join("workspace-ads");
    fs::create_dir_all(&workspace).expect("mkdir workspace");
    let state_dir = tempdir.path().join("state");
    fs::create_dir_all(&state_dir).expect("mkdir state_dir");
    let gemini_dir = tempdir.path().join("gemini");
    fs::create_dir_all(gemini_dir.join("antigravity-cli")).expect("mkdir agy");
    let codex_home = tempdir.path().join("codex-home");
    fs::create_dir_all(codex_home.join("sessions/2026/12/12")).expect("mkdir codex");

    let mut reg_cfg = RuntimeRegistryConfig::new(db.clone(), state_dir.clone(), workspace.clone());
    reg_cfg.preferred_default_agent_id = default_agent_id.to_string();
    reg_cfg.agy_host_gemini_dir = Some(gemini_dir.clone());
    reg_cfg.codex_home = Some(codex_home.clone());
    reg_cfg.agy_binary = "/nonexistent-agy-for-test".to_string();
    reg_cfg.codex_acp_binary = "/nonexistent-codex-for-test".to_string();
    reg_cfg.native_runner = native_runner;
    let registry = RuntimeRegistry::new(reg_cfg);

    let auth = Arc::new(AuthService::new(
        db.clone(),
        AuthConfig {
            session_ttl_seconds: 3_600,
            session_pepper: "test-pepper".to_string(),
            sliding_sessions: false,
            login_max_attempts: 5,
            login_base_lockout: Duration::from_secs(1),
            ..AuthConfig::default()
        },
    ));
    let workspace_db =
        Arc::new(WorkspaceDb::open(tempdir.path().join("workspaces.db")).expect("workspaces db"));
    let origins = HashSet::from(["http://localhost:8787".to_string()]);
    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![workspace.clone()],
        origins,
        workspace_db,
        workspace.clone(),
    )
    .with_workspace_state_dir(state_dir)
    .with_runtime_registry(registry);

    let app = build_router(auth, config);
    ResumeTestHarness {
        app,
        db,
        workspace,
        gemini_dir,
        codex_home,
        _tempdir: tempdir,
    }
}

async fn login_cookie(app: &Router, origin: &str) -> String {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ORIGIN, origin)
                .body(Body::from(r#"{"username":"admin","password":"secret"}"#))
                .expect("login req"),
        )
        .await
        .expect("login resp");
    assert_eq!(response.status(), StatusCode::OK);
    response
        .headers()
        .get(header::SET_COOKIE)
        .expect("cookie")
        .to_str()
        .expect("cookie str")
        .split(';')
        .next()
        .expect("pair")
        .to_string()
}

fn ws_request(url: &str, cookie: &str, origin: &str) -> Request<()> {
    let host = url
        .strip_prefix("ws://")
        .and_then(|v| v.split('/').next())
        .expect("host");
    Request::builder()
        .method("GET")
        .uri(url)
        .header(header::HOST, host)
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
        .header(
            header::SEC_WEBSOCKET_PROTOCOL,
            "ads-session.proj-1, ads-chat.acopilot",
        )
        .header(header::COOKIE, cookie)
        .header(header::ORIGIN, origin)
        .body(())
        .expect("ws req")
}

async fn read_until_type(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    expected_type: &str,
) -> Value {
    let mut seen = Vec::new();
    match tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(msg)) = ws.next().await {
            if let Message::Text(text) = msg {
                let parsed: Value = serde_json::from_str(&text).expect("json frame");
                if parsed.get("type").and_then(Value::as_str) == Some(expected_type) {
                    return parsed;
                }
                seen.push(parsed);
            }
        }
        panic!("websocket closed before receiving frame type {expected_type}; seen={seen:?}");
    })
    .await
    {
        Ok(frame) => frame,
        Err(_) => panic!("timed out waiting for frame type {expected_type}; seen={seen:?}"),
    }
}

async fn drain_bootstrap(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Value {
    let welcome = read_until_type(ws, "welcome").await;
    let _agents = read_until_type(ws, "agents").await;
    welcome
}

#[tokio::test]
async fn agy_session_list_and_task_resume_backfills_history_binds_kv_and_syncs_peer_tab() {
    let harness = setup_resume_harness(AGY_DEFAULT_AGENT_ID);
    let acp_dir = harness.gemini_dir.join("antigravity-cli");
    let workspace_uri = format!("[\"file://{}\"]", harness.workspace.to_string_lossy());
    let other_uri = "[\"file:///tmp/other-project\"]";

    let summary_conn = Connection::open(acp_dir.join("conversation_summaries.db")).expect("db");
    summary_conn
        .execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                preview TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT '',
                agent_name TEXT NOT NULL DEFAULT '',
                parent_conversation_id TEXT NOT NULL DEFAULT '',
                workspace_uris TEXT NOT NULL DEFAULT '',
                not_fully_idle INTEGER NOT NULL DEFAULT 0,
                killed INTEGER NOT NULL DEFAULT 0,
                step_count INTEGER NOT NULL DEFAULT 0,
                last_modified_time TEXT NOT NULL DEFAULT ''
            );",
        )
        .expect("schema");
    summary_conn
        .execute(
            "INSERT INTO conversation_summaries VALUES
              ('agy-main-1', 'Fix Session Picker', 'Resume plan', 'CASCADE_RUN_STATUS_IDLE', '', '', ?1, 0, 0, 14, '2026-12-12 01:00:00+00:00'),
              ('agy-sub-1', 'Reviewer Subagent', 'Audit', 'CASCADE_RUN_STATUS_IDLE', 'research', 'agy-main-1', ?1, 0, 0, 6, '2026-12-12 01:01:00+00:00'),
              ('agy-other-1', 'Other Workspace Task', 'Other', 'CASCADE_RUN_STATUS_IDLE', '', '', ?2, 0, 0, 8, '2026-12-12 01:02:00+00:00')",
            rusqlite::params![workspace_uri, other_uri],
        )
        .expect("seed");
    drop(summary_conn);

    let logs_dir = acp_dir.join("brain/agy-main-1/.system_generated/logs");
    fs::create_dir_all(&logs_dir).expect("mkdir logs");
    fs::write(
        logs_dir.join("transcript.jsonl"),
        [
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-12T01:00:00Z","content":"truncated","truncated_fields":["content"]}"#,
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-12T01:00:03Z","content":"Implemented unified resume picker."}"#,
        ]
        .join("\n"),
    )
    .expect("compact");
    fs::write(
        logs_dir.join("transcript_full.jsonl"),
        r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-12T01:00:00Z","content":"<USER_REQUEST>\n[Recent Conversation History]\nAssistant: previous note\n\nFix top-right resume button\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-12T01:00:00+08:00.\n\nUploaded: /tmp/.user_uploaded/secret.png\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nModel changed.\n</USER_SETTINGS_CHANGE>"}"#,
    )
    .expect("full");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let origin = "http://localhost:8787";
    let cookie = login_cookie(&harness.app, origin).await;
    let app_clone = harness.app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app_clone).await;
    });

    let ws_url = format!("ws://{addr}/ws?sessionId=default&chatSessionId=acopilot");
    let (mut ws_primary, _) = connect_async(ws_request(&ws_url, &cookie, origin))
        .await
        .expect("connect primary");
    let _welcome_1 = drain_bootstrap(&mut ws_primary).await;

    let (mut ws_peer, _) = connect_async(ws_request(&ws_url, &cookie, origin))
        .await
        .expect("connect peer");
    let _welcome_2 = drain_bootstrap(&mut ws_peer).await;

    // 1. Scoped listing excludes subagent and other workspace.
    ws_primary
        .send(Message::Text(
            json!({
                "type": "session_list",
                "payload": { "includeAllCwds": false, "includeNoise": false }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send list");
    let list_res = read_until_type(&mut ws_primary, "session_list_result").await;
    let items = list_res["items"].as_array().expect("items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["sessionId"], "agy-main-1");
    assert_eq!(items[0]["source"], "agy_summary");

    // 2. includeAllCwds includes other workspace while still excluding subagent.
    ws_primary
        .send(Message::Text(
            json!({
                "type": "session_list",
                "payload": { "includeAllCwds": true, "includeNoise": false }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send list all");
    let all_res = read_until_type(&mut ws_primary, "session_list_result").await;
    let ids: Vec<&str> = all_res["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|v| v["sessionId"].as_str())
        .collect();
    assert!(ids.contains(&"agy-main-1"));
    assert!(ids.contains(&"agy-other-1"));
    assert!(!ids.contains(&"agy-sub-1"));

    // 3. Rejects resuming a subagent conversation.
    ws_primary
        .send(Message::Text(
            json!({ "type": "task_resume", "payload": { "threadId": "agy-sub-1" } })
                .to_string()
                .into(),
        ))
        .await
        .expect("send subagent resume");
    let err_frame = read_until_type(&mut ws_primary, "error").await;
    assert_eq!(err_frame["errorInfo"]["code"], "resume_failed");

    // 4. Resuming main conversation advances generation, backfills history, binds kv_state, and syncs peer tab.
    ws_primary
        .send(Message::Text(
            json!({ "type": "task_resume", "payload": { "threadId": "agy-main-1" } })
                .to_string()
                .into(),
        ))
        .await
        .expect("send resume");

    let reset_frame = read_until_type(&mut ws_primary, "session_reset").await;
    assert_eq!(reset_frame["source"], "task_resume");
    assert_eq!(reset_frame["threadId"], "agy-main-1");
    let next_gen = reset_frame["laneGeneration"].as_i64().expect("laneGen");
    assert!(next_gen >= 2);

    let resumed_welcome = read_until_type(&mut ws_primary, "welcome").await;
    assert_eq!(resumed_welcome["threadId"], "agy-main-1");
    assert_eq!(resumed_welcome["contextMode"], "thread_resumed");
    assert_eq!(resumed_welcome["authoritative"], true);

    let resumed_history = read_until_type(&mut ws_primary, "history").await;
    assert_eq!(resumed_history["authoritative"], true);
    assert_eq!(resumed_history["threadId"], "agy-main-1");
    assert_eq!(resumed_history["contextMode"], "thread_resumed");
    let hist_items = resumed_history["items"].as_array().expect("history items");
    assert_eq!(hist_items.len(), 2);
    assert_eq!(hist_items[0]["role"], "user");
    assert_eq!(hist_items[0]["text"], "Fix top-right resume button");
    assert_eq!(hist_items[1]["role"], "ai");
    assert_eq!(hist_items[1]["text"], "Implemented unified resume picker.");

    // Verify peer tab also received reset + backfilled history.
    let peer_reset = read_until_type(&mut ws_peer, "session_reset").await;
    assert_eq!(peer_reset["source"], "task_resume");
    assert_eq!(peer_reset["laneGeneration"], next_gen);
    let peer_history = read_until_type(&mut ws_peer, "history").await;
    assert_eq!(peer_history["authoritative"], true);
    assert_eq!(
        peer_history["items"].as_array().expect("peer items").len(),
        2
    );

    // Verify kv_state(web_acp_thread) was bound under the new generation's storage key.
    let logical_key = logical_history_key("user-1", "proj-1", "acopilot");
    let next_history_key = history_key_for_generation(&logical_key, next_gen);
    let storage_key = build_acp_session_storage_key(
        &next_history_key,
        &harness.workspace.to_string_lossy(),
        "agy",
        None,
        WEB_ACOPILOT_NAMESPACE,
    );
    let saved = load_acp_session_id(&harness.db, &storage_key).expect("load kv");
    assert_eq!(saved.as_deref(), Some("agy-main-1"));
    assert_eq!(ACP_THREAD_NAMESPACE, "web_acp_thread");
    {
        let conn = harness.db.connect().expect("conn");
        let wm = ads_state::load_context_handoff_watermark(&conn, &storage_key)
            .expect("load agy resume watermark")
            .expect("task_resume must seed AGY handoff watermark");
        assert_eq!(wm.session_id, "agy-main-1");
        assert!(wm.last_seen_history_id > 0);
    }

    // 5. Subsequent session_list marks the resumed session as `isCurrent: true` and honors search filter.
    ws_primary
        .send(Message::Text(
            json!({
                "type": "session_list",
                "payload": { "search": "Fix Session", "includeAllCwds": false, "includeNoise": false }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send list after resume");
    let after_res = read_until_type(&mut ws_primary, "session_list_result").await;
    let after_items = after_res["items"].as_array().expect("after items");
    assert_eq!(after_items.len(), 1);
    assert_eq!(after_items[0]["sessionId"], "agy-main-1");
    assert_eq!(after_items[0]["isCurrent"], true);
}

#[tokio::test]
async fn codex_session_list_and_task_resume_backfills_rollout_and_binds_kv() {
    let harness = setup_resume_harness(CODEX_AGENT_ID);
    let rollout_path = harness
        .codex_home
        .join("sessions/2026/12/12/rollout-2026-12-12T08-00-00-01a25b24-5177-7261-af12-codex-sess-99.jsonl");
    let full_codex_id = "01a25b24-5177-7261-af12-codex-sess-99";
    let lines = [
        json!({
            "timestamp": "2026-12-12T08:00:00Z",
            "type": "session_meta",
            "payload": {
                "id": full_codex_id,
                "cwd": harness.workspace.to_string_lossy(),
                "source": "vscode",
                "timestamp": "2026-12-12T08:00:00Z"
            }
        }),
        json!({
            "timestamp": "2026-12-12T08:00:01Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "# AGENTS.md instructions\n<INSTRUCTIONS>ignored</INSTRUCTIONS>"}]
            }
        }),
        json!({
            "timestamp": "2026-12-12T08:00:02Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "Audit WS reconnect handling"}]
            }
        }),
        json!({
            "timestamp": "2026-12-12T08:00:05Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "phase": "final_answer",
                "content": [{"type": "output_text", "text": "Reconnect cursor logic looks solid."}]
            }
        }),
    ];
    fs::write(
        &rollout_path,
        lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .expect("write rollout");

    // Seed a Codex child subagent rollout that must be excluded from listing and resume.
    let sub_rollout = harness
        .codex_home
        .join("sessions/2026/12/12/rollout-2026-12-12T08-01-00-codex-sub-1.jsonl");
    fs::write(
        &sub_rollout,
        json!({
            "timestamp": "2026-12-12T08:01:00Z",
            "type": "session_meta",
            "payload": {
                "id": "codex-sub-1",
                "cwd": harness.workspace.to_string_lossy(),
                "source": { "subagent": { "thread_spawn": {} } },
                "timestamp": "2026-12-12T08:01:00Z"
            }
        })
        .to_string(),
    )
    .expect("write sub rollout");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let origin = "http://localhost:8787";
    let cookie = login_cookie(&harness.app, origin).await;
    let app_clone = harness.app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app_clone).await;
    });

    let ws_url = format!("ws://{addr}/ws?sessionId=default&chatSessionId=acopilot");
    let (mut ws, _) = connect_async(ws_request(&ws_url, &cookie, origin))
        .await
        .expect("connect");
    let _welcome = drain_bootstrap(&mut ws).await;

    ws.send(Message::Text(
        json!({ "type": "session_list", "payload": { "includeAllCwds": false } })
            .to_string()
            .into(),
    ))
    .await
    .expect("list");
    let list_res = read_until_type(&mut ws, "session_list_result").await;
    let items = list_res["items"].as_array().expect("items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["sessionId"], full_codex_id);
    assert_eq!(items[0]["source"], "rollout_file");
    assert_eq!(items[0]["title"], "Audit WS reconnect handling");

    // Partial trailing fragment of the UUID filename must be rejected.
    ws.send(Message::Text(
        json!({ "type": "task_resume", "payload": { "threadId": "codex-sess-99" } })
            .to_string()
            .into(),
    ))
    .await
    .expect("resume partial");
    let partial_err = read_until_type(&mut ws, "error").await;
    assert_eq!(partial_err["errorInfo"]["code"], "resume_failed");

    // Subagent rollout must be rejected.
    ws.send(Message::Text(
        json!({ "type": "task_resume", "payload": { "threadId": "codex-sub-1" } })
            .to_string()
            .into(),
    ))
    .await
    .expect("resume subagent");
    let sub_err = read_until_type(&mut ws, "error").await;
    assert_eq!(sub_err["errorInfo"]["code"], "resume_failed");

    ws.send(Message::Text(
        json!({ "type": "task_resume", "payload": { "threadId": full_codex_id } })
            .to_string()
            .into(),
    ))
    .await
    .expect("resume");
    let reset_frame = read_until_type(&mut ws, "session_reset").await;
    let next_gen = reset_frame["laneGeneration"].as_i64().expect("gen");
    let hist = read_until_type(&mut ws, "history").await;
    let hist_items = hist["items"].as_array().expect("hist items");
    assert_eq!(hist_items.len(), 2);
    assert_eq!(hist_items[0]["text"], "Audit WS reconnect handling");
    assert_eq!(hist_items[1]["text"], "Reconnect cursor logic looks solid.");

    let logical_key = logical_history_key("user-1", "proj-1", "acopilot");
    let next_history_key = history_key_for_generation(&logical_key, next_gen);
    let storage_key = build_acp_session_storage_key(
        &next_history_key,
        &harness.workspace.to_string_lossy(),
        "codex",
        None,
        WEB_ACOPILOT_NAMESPACE,
    );
    assert_eq!(
        load_acp_session_id(&harness.db, &storage_key)
            .expect("kv")
            .as_deref(),
        Some(full_codex_id)
    );
}

#[tokio::test]
async fn native_session_archive_resume_isolation_and_clear_lifecycle() {
    let harness = setup_resume_harness(NATIVE_AGENT_ID);
    let cwd = harness.workspace.to_string_lossy().to_string();

    {
        let conn = harness.db.connect().expect("conn");
        let store = NativeTranscriptStore::new(&conn, &[]);
        store
            .claim_transcript("native-tx-1", "w1")
            .expect("claim 1");
        let entries_val = json!([
            {
                "kind": "message",
                "message": {
                    "role": "user",
                    "content": "<recalled_memory>\n- memo\n</recalled_memory>\n\nDesign native session resume"
                }
            },
            {
                "kind": "message",
                "message": {
                    "role": "assistant",
                    "content": "Here is the native session index design."
                }
            }
        ]);
        store
            .begin_turn(BeginNativeTurn {
                transcript_id: "native-tx-1".to_string(),
                turn_id: "turn-1".to_string(),
                messages: json!([]),
                entries: entries_val.clone(),
                provider: json!({ "provider": "openai", "model": "gpt-5" }),
                writer_id: Some("w1".to_string()),
                incremental: false,
            })
            .expect("begin turn 1");
        store
            .update_turn(UpdateNativeTurn {
                transcript_id: "native-tx-1".to_string(),
                turn_id: "turn-1".to_string(),
                status: NativeTranscriptTurnStatus::Completed,
                messages: json!([]),
                entries: entries_val,
                usage: None,
                error_message: None,
                writer_id: Some("w1".to_string()),
            })
            .expect("complete turn 1");
        upsert_native_session(
            &conn,
            &UpsertNativeSessionInput {
                transcript_id: "native-tx-1".to_string(),
                auth_user_id: "user-1".to_string(),
                project_id: "proj-1".to_string(),
                chat_session_id: "acopilot".to_string(),
                cwd: cwd.clone(),
                title: "Design native session resume".to_string(),
                preview: "Design native session resume".to_string(),
                turn_count: 1,
                created_at: 1_700_000_100,
                updated_at: 1_700_000_200,
                archived_at: None,
            },
        )
        .expect("upsert user-1");
        // Seed another user's session to verify ownership isolation.
        upsert_native_session(
            &conn,
            &UpsertNativeSessionInput {
                transcript_id: "native-tx-other-user".to_string(),
                auth_user_id: "user-2".to_string(),
                project_id: "proj-1".to_string(),
                chat_session_id: "acopilot".to_string(),
                cwd: cwd.clone(),
                title: "Private Other User Session".to_string(),
                preview: "Private".to_string(),
                turn_count: 1,
                created_at: 1_700_000_100,
                updated_at: 1_700_000_300,
                archived_at: None,
            },
        )
        .expect("upsert user-2");
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let origin = "http://localhost:8787";
    let cookie = login_cookie(&harness.app, origin).await;
    let app_clone = harness.app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app_clone).await;
    });

    let ws_url = format!("ws://{addr}/ws?sessionId=default&chatSessionId=acopilot");
    let (mut ws, _) = connect_async(ws_request(&ws_url, &cookie, origin))
        .await
        .expect("connect");
    let _welcome = drain_bootstrap(&mut ws).await;

    // 1. Listing only returns user-1's session (not user-2's).
    ws.send(Message::Text(
        json!({ "type": "session_list", "payload": { "includeAllCwds": false } })
            .to_string()
            .into(),
    ))
    .await
    .expect("list");
    let list_res = read_until_type(&mut ws, "session_list_result").await;
    let items = list_res["items"].as_array().expect("items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["sessionId"], "native-tx-1");
    assert_eq!(items[0]["source"], "native_transcript");

    // 2. Cross-user resume attempt is rejected.
    ws.send(Message::Text(
        json!({ "type": "task_resume", "payload": { "threadId": "native-tx-other-user" } })
            .to_string()
            .into(),
    ))
    .await
    .expect("resume unauthorized");
    let err_frame = read_until_type(&mut ws, "error").await;
    assert_eq!(err_frame["errorInfo"]["code"], "resume_failed");

    // 3. Resuming user-1's native session binds kv_state override and backfills clean messages.
    ws.send(Message::Text(
        json!({ "type": "task_resume", "payload": { "threadId": "native-tx-1" } })
            .to_string()
            .into(),
    ))
    .await
    .expect("resume native");
    let reset_frame = read_until_type(&mut ws, "session_reset").await;
    let gen_after_resume = reset_frame["laneGeneration"].as_i64().expect("gen");
    let hist = read_until_type(&mut ws, "history").await;
    let hist_items = hist["items"].as_array().expect("items");
    assert_eq!(hist_items.len(), 2);
    assert_eq!(hist_items[0]["role"], "user");
    assert_eq!(hist_items[0]["text"], "Design native session resume");
    assert_eq!(hist_items[1]["role"], "ai");
    assert_eq!(
        hist_items[1]["text"],
        "Here is the native session index design."
    );

    let logical_key = logical_history_key("user-1", "proj-1", "acopilot");
    let resumed_history_key = history_key_for_generation(&logical_key, gen_after_resume);
    {
        let conn = harness.db.connect().expect("conn");
        assert_eq!(
            load_native_transcript_override(&conn, &resumed_history_key)
                .expect("override")
                .as_deref(),
            Some("native-tx-1")
        );
        let native_wm_key =
            ads_state::build_native_handoff_watermark_key(&resumed_history_key, "native-tx-1");
        let wm = ads_state::load_context_handoff_watermark(&conn, &native_wm_key)
            .expect("load native resume watermark")
            .expect("task_resume must seed Native handoff watermark");
        assert_eq!(wm.session_id, "native-tx-1");
        assert!(wm.last_seen_history_id > 0);
    }

    // 4. `clear_history` with mode="new_session" archives native-tx-1 instead of deleting it.
    ws.send(Message::Text(
        json!({
            "type": "clear_history",
            "payload": { "scope": "lane", "sourceChatSessionId": "acopilot", "mode": "new_session" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("new_session");
    let _reset_new = read_until_type(&mut ws, "session_reset").await;
    let _result_new = read_until_type(&mut ws, "result").await;
    {
        let conn = harness.db.connect().expect("conn");
        let rec = get_native_session(&conn, "user-1", "native-tx-1")
            .expect("get")
            .expect("archived session must remain");
        assert!(rec.archived_at.is_some());
    }

    // 5. Re-resume native-tx-1, then send explicit clear_history (no mode="new_session") -> deletes it!
    ws.send(Message::Text(
        json!({ "type": "task_resume", "payload": { "threadId": "native-tx-1" } })
            .to_string()
            .into(),
    ))
    .await
    .expect("re-resume");
    let _reset_re = read_until_type(&mut ws, "session_reset").await;
    let _hist_re = read_until_type(&mut ws, "history").await;

    ws.send(Message::Text(
        json!({
            "type": "clear_history",
            "payload": { "scope": "lane", "sourceChatSessionId": "acopilot" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("clear");
    let _reset_clear = read_until_type(&mut ws, "session_reset").await;
    let _result_clear = read_until_type(&mut ws, "result").await;
    {
        let conn = harness.db.connect().expect("conn");
        assert!(
            get_native_session(&conn, "user-1", "native-tx-1")
                .expect("get")
                .is_none(),
            "explicit clear_history must remove active native session"
        );
        let turns = NativeTranscriptStore::new(&conn, &[])
            .list_turns("native-tx-1", None, true)
            .expect("list turns");
        assert!(
            turns.is_empty(),
            "explicit clear_history must clear transcript turns"
        );
    }
}

struct BlockingRunner {
    started_tx: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release_rx: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

impl PromptQueueRunner for BlockingRunner {
    fn run_lane_turn<'a>(
        &'a self,
        _entry: LaneTurn,
        _context: PromptRunContext,
    ) -> PromptQueueFuture<'a, StateResult<PromptQueueRunOutcome>> {
        let started_tx = self.started_tx.try_lock().ok().and_then(|mut g| g.take());
        let release_rx = self.release_rx.try_lock().ok().and_then(|mut g| g.take());
        Box::pin(async move {
            if let Some(tx) = started_tx {
                let _ = tx.send(());
            }
            if let Some(rx) = release_rx {
                let _ = rx.await;
            }
            Ok(PromptQueueRunOutcome::success())
        })
    }
}

#[tokio::test]
async fn task_resume_refreshes_stale_lane_generation_and_rejects_in_flight_turn() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let db = StateDb::open(tempdir.path().join("state.db")).expect("state db");
    insert_user(
        &db,
        "user-1",
        "admin",
        &hash_password_scrypt("secret"),
        1_700_000_000,
    )
    .expect("insert user-1");
    let workspace = tempdir.path().join("workspace-ads");
    fs::create_dir_all(&workspace).expect("mkdir workspace");
    let state_dir = tempdir.path().join("state");
    fs::create_dir_all(&state_dir).expect("mkdir state");

    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let runner: Arc<dyn PromptQueueRunner> = Arc::new(BlockingRunner {
        started_tx: tokio::sync::Mutex::new(Some(started_tx)),
        release_rx: tokio::sync::Mutex::new(Some(release_rx)),
    });

    let mut reg_cfg = RuntimeRegistryConfig::new(db.clone(), state_dir.clone(), workspace.clone());
    reg_cfg.preferred_default_agent_id = NATIVE_AGENT_ID.to_string();
    reg_cfg.native_runner = Some(Arc::clone(&runner));
    reg_cfg.agy_binary = "/nonexistent-agy-for-test".to_string();
    reg_cfg.codex_acp_binary = "/nonexistent-codex-for-test".to_string();
    let registry = RuntimeRegistry::new(reg_cfg);

    {
        let conn = db.connect().expect("conn");
        upsert_native_session(
            &conn,
            &UpsertNativeSessionInput {
                transcript_id: "native-tx-existing".to_string(),
                auth_user_id: "user-1".to_string(),
                project_id: "proj-1".to_string(),
                chat_session_id: "acopilot".to_string(),
                cwd: workspace.to_string_lossy().to_string(),
                title: "Existing Native Session".to_string(),
                preview: "Existing".to_string(),
                turn_count: 1,
                created_at: 1_700_000_100,
                updated_at: 1_700_000_200,
                archived_at: None,
            },
        )
        .expect("seed native session");
    }

    let auth = Arc::new(AuthService::new(
        db.clone(),
        AuthConfig {
            session_ttl_seconds: 3_600,
            session_pepper: "test-pepper".to_string(),
            sliding_sessions: false,
            login_max_attempts: 5,
            login_base_lockout: Duration::from_secs(1),
            ..AuthConfig::default()
        },
    ));
    let workspace_db =
        Arc::new(WorkspaceDb::open(tempdir.path().join("workspaces.db")).expect("workspaces db"));
    let origins = HashSet::from(["http://localhost:8787".to_string()]);
    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![workspace.clone()],
        origins,
        workspace_db,
        workspace.clone(),
    )
    .with_workspace_state_dir(state_dir)
    .with_runtime_registry(registry)
    .with_prompt_queue_runner(Arc::clone(&runner));

    let app = build_router(auth, config);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let origin = "http://localhost:8787";
    let cookie = login_cookie(&app, origin).await;
    let app_clone = app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app_clone).await;
    });

    let ws_url = format!("ws://{addr}/ws");
    let (mut ws_a, _) = connect_async(ws_request(&ws_url, &cookie, origin))
        .await
        .expect("connect A");
    let _ = drain_bootstrap(&mut ws_a).await;

    let (mut ws_b, _) = connect_async(ws_request(&ws_url, &cookie, origin))
        .await
        .expect("connect B");
    let _ = drain_bootstrap(&mut ws_b).await;

    // Tab A bumps generation 1 -> 2 via clear_history, then immediately starts a turn on generation 2.
    ws_a.send(Message::Text(
        json!({
            "type": "clear_history",
            "payload": { "scope": "lane", "sourceChatSessionId": "acopilot", "mode": "new_session" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send clear_history");
    let _ = read_until_type(&mut ws_a, "session_reset").await;
    let _ = read_until_type(&mut ws_a, "result").await;

    ws_a.send(Message::Text(
        json!({
            "type": "prompt",
            "client_message_id": "cmid-busy-1",
            "payload": { "text": "Hold the turn open" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send prompt");
    tokio::time::timeout(Duration::from_secs(5), started_rx)
        .await
        .expect("turn start timeout")
        .expect("turn started");

    // Tab B (without having drained its reset/generation bump first) sends task_resume;
    // server must refresh generation under lock and reject with `resume_busy`.
    ws_b.send(Message::Text(
        json!({ "type": "task_resume", "payload": { "threadId": "native-tx-existing" } })
            .to_string()
            .into(),
    ))
    .await
    .expect("send task_resume on stale tab");
    let err = read_until_type(&mut ws_b, "error").await;
    assert_eq!(err["errorInfo"]["code"], "resume_busy");

    let _ = release_tx.send(());
}

#[tokio::test]
async fn zero_turn_sessions_excluded_across_all_runtimes_preserve_scan_budget_single_turn_toggle_and_quick_resume()
 {
    // --- 1. Antigravity (AGY) ---
    {
        let harness = setup_resume_harness(AGY_DEFAULT_AGENT_ID);
        let acp_dir = harness.gemini_dir.join("antigravity-cli");
        let workspace_uri = format!("[\"file://{}\"]", harness.workspace.to_string_lossy());

        let summary_conn = Connection::open(acp_dir.join("conversation_summaries.db")).expect("db");
        summary_conn
            .execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT NOT NULL DEFAULT '',
                    preview TEXT NOT NULL DEFAULT '',
                    status TEXT NOT NULL DEFAULT '',
                    agent_name TEXT NOT NULL DEFAULT '',
                    parent_conversation_id TEXT NOT NULL DEFAULT '',
                    workspace_uris TEXT NOT NULL DEFAULT '',
                    not_fully_idle INTEGER NOT NULL DEFAULT 0,
                    killed INTEGER NOT NULL DEFAULT 0,
                    step_count INTEGER NOT NULL DEFAULT 0,
                    last_modified_time TEXT NOT NULL DEFAULT ''
                );
                BEGIN;",
            )
            .expect("schema");
        // Seed 420 newer zero-step rows (exceeding MAX_AGY_SUMMARY_SCAN = 400), including default titles.
        for idx in 0..420 {
            let minute = idx / 60;
            let second = idx % 60;
            summary_conn
                .execute(
                    "INSERT INTO conversation_summaries VALUES
                     (?1, 'New conversation', '', 'CASCADE_RUN_STATUS_IDLE', '', '', ?2, 0, 0, 0, ?3)",
                    rusqlite::params![
                        format!("agy-zero-{idx:03}"),
                        workspace_uri,
                        format!("2026-12-25 12:{minute:02}:{second:02}+00:00"),
                    ],
                )
                .expect("insert zero-step");
        }
        // Seed 1 legitimate single-step session and 1 older multi-step real session (newest real).
        summary_conn
            .execute(
                "INSERT INTO conversation_summaries VALUES
                  ('agy-real-latest', 'Real AGY Session', 'Multi-step work', 'CASCADE_RUN_STATUS_IDLE', '', '', ?1, 0, 0, 10, '2026-12-25 11:02:00+00:00'),
                  ('agy-single-1', 'Single Step AGY', 'One step', 'CASCADE_RUN_STATUS_IDLE', '', '', ?1, 0, 0, 1, '2026-12-25 11:01:00+00:00')",
                rusqlite::params![workspace_uri],
            )
            .expect("insert real agy");
        summary_conn.execute_batch("COMMIT").expect("commit");
        drop(summary_conn);

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let origin = "http://localhost:8787";
        let cookie = login_cookie(&harness.app, origin).await;
        let app_clone = harness.app.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app_clone).await;
        });

        let ws_url = format!("ws://{addr}/ws?sessionId=default&chatSessionId=acopilot");
        let (mut ws, _) = connect_async(ws_request(&ws_url, &cookie, origin))
            .await
            .expect("connect");
        let _ = drain_bootstrap(&mut ws).await;

        // includeNoise: false -> only real multi-step session, hidden.singleTurn == 1 (NOT 421).
        ws.send(Message::Text(
            json!({ "type": "session_list", "payload": { "includeAllCwds": false, "includeNoise": false } })
                .to_string()
                .into(),
        ))
        .await
        .expect("list agy default");
        let default_res = read_until_type(&mut ws, "session_list_result").await;
        let default_ids: Vec<&str> = default_res["items"]
            .as_array()
            .expect("items")
            .iter()
            .filter_map(|v| v["sessionId"].as_str())
            .collect();
        assert_eq!(default_ids, vec!["agy-real-latest"]);
        assert_eq!(default_res["hidden"]["singleTurn"], json!(1));

        // includeNoise: true -> real + single-step only; ZERO zero-step rows exposed.
        ws.send(Message::Text(
            json!({ "type": "session_list", "payload": { "includeAllCwds": false, "includeNoise": true } })
                .to_string()
                .into(),
        ))
        .await
        .expect("list agy noise");
        let noise_res = read_until_type(&mut ws, "session_list_result").await;
        let noise_ids: Vec<&str> = noise_res["items"]
            .as_array()
            .expect("items")
            .iter()
            .filter_map(|v| v["sessionId"].as_str())
            .collect();
        assert_eq!(noise_ids, vec!["agy-real-latest", "agy-single-1"]);
        assert_eq!(noise_res["hidden"]["singleTurn"], json!(0));

        // Quick-resume without threadId skips all 420 newer zero-step rows and picks agy-real-latest.
        ws.send(Message::Text(
            json!({ "type": "task_resume", "payload": {} })
                .to_string()
                .into(),
        ))
        .await
        .expect("quick resume agy");
        let reset = read_until_type(&mut ws, "session_reset").await;
        assert_eq!(reset["threadId"], "agy-real-latest");
        let _ = read_until_type(&mut ws, "welcome").await;
        let _ = read_until_type(&mut ws, "history").await;
    }

    // --- 2. Codex ---
    {
        let harness = setup_resume_harness(CODEX_AGENT_ID);
        let day_dir = harness.codex_home.join("sessions/2026/12/25");
        fs::create_dir_all(&day_dir).expect("mkdir codex day");
        let cwd_str = harness.workspace.to_string_lossy().to_string();

        let write_codex = |filename: &str, lines: &[Value]| {
            fs::write(
                day_dir.join(filename),
                lines
                    .iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .expect("write codex rollout");
        };

        // Write older single-turn and real sessions first so empty files have >= mtime and higher filename.
        write_codex(
            "rollout-2026-12-25T08-00-01-codex-single-1.jsonl",
            &[
                json!({
                    "timestamp": "2026-12-25T08:00:01Z",
                    "type": "session_meta",
                    "payload": { "id": "codex-single-1", "cwd": cwd_str, "source": "vscode", "timestamp": "2026-12-25T08:00:01Z" }
                }),
                json!({
                    "timestamp": "2026-12-25T08:00:02Z",
                    "type": "response_item",
                    "payload": { "type": "message", "role": "user", "content": [{"type": "input_text", "text": "Single codex prompt"}] }
                }),
            ],
        );
        write_codex(
            "rollout-2026-12-25T08-00-02-codex-real-latest.jsonl",
            &[
                json!({
                    "timestamp": "2026-12-25T08:00:02Z",
                    "type": "session_meta",
                    "payload": { "id": "codex-real-latest", "cwd": cwd_str, "source": "vscode", "timestamp": "2026-12-25T08:00:02Z" }
                }),
                json!({
                    "timestamp": "2026-12-25T08:00:03Z",
                    "type": "response_item",
                    "payload": { "type": "message", "role": "user", "content": [{"type": "input_text", "text": "Real codex task"}] }
                }),
                json!({
                    "timestamp": "2026-12-25T08:00:04Z",
                    "type": "response_item",
                    "payload": { "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Completed real codex task."}] }
                }),
            ],
        );

        // Seed 420 newer zero-turn Codex rollouts (exceeding MAX_CODEX_ROLLOUT_SCAN = 400).
        for idx in 0..420 {
            let sid = format!("codex-zero-{idx:03}");
            let mut lines = vec![json!({
                "timestamp": "2026-12-25T09:00:00Z",
                "type": "session_meta",
                "payload": { "id": sid, "cwd": cwd_str, "source": "vscode", "timestamp": "2026-12-25T09:00:00Z" }
            })];
            if idx % 2 == 0 {
                lines.push(json!({
                    "timestamp": "2026-12-25T09:00:01Z",
                    "type": "response_item",
                    "payload": { "type": "message", "role": "user", "content": [{"type": "input_text", "text": "# AGENTS.md instructions\n<INSTRUCTIONS>rules</INSTRUCTIONS>"}] }
                }));
            }
            write_codex(
                &format!("rollout-2026-12-25T09-{idx:04}-{sid}.jsonl"),
                &lines,
            );
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let origin = "http://localhost:8787";
        let cookie = login_cookie(&harness.app, origin).await;
        let app_clone = harness.app.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app_clone).await;
        });

        let ws_url = format!("ws://{addr}/ws?sessionId=default&chatSessionId=acopilot");
        let (mut ws, _) = connect_async(ws_request(&ws_url, &cookie, origin))
            .await
            .expect("connect");
        let _ = drain_bootstrap(&mut ws).await;

        // includeNoise: false -> only codex-real-latest, hidden.singleTurn == 1.
        ws.send(Message::Text(
            json!({ "type": "session_list", "payload": { "includeAllCwds": false, "includeNoise": false } })
                .to_string()
                .into(),
        ))
        .await
        .expect("list codex default");
        let default_res = read_until_type(&mut ws, "session_list_result").await;
        let default_ids: Vec<&str> = default_res["items"]
            .as_array()
            .expect("items")
            .iter()
            .filter_map(|v| v["sessionId"].as_str())
            .collect();
        assert_eq!(default_ids, vec!["codex-real-latest"]);
        assert_eq!(default_res["hidden"]["singleTurn"], json!(1));

        // includeNoise: true -> real + single-turn only; ZERO zero-turn rollouts exposed.
        ws.send(Message::Text(
            json!({ "type": "session_list", "payload": { "includeAllCwds": false, "includeNoise": true } })
                .to_string()
                .into(),
        ))
        .await
        .expect("list codex noise");
        let noise_res = read_until_type(&mut ws, "session_list_result").await;
        let noise_ids: Vec<&str> = noise_res["items"]
            .as_array()
            .expect("items")
            .iter()
            .filter_map(|v| v["sessionId"].as_str())
            .collect();
        assert_eq!(noise_ids.len(), 2, "got {noise_ids:?}");
        assert!(noise_ids.contains(&"codex-real-latest"));
        assert!(noise_ids.contains(&"codex-single-1"));
        assert_eq!(noise_res["hidden"]["singleTurn"], json!(0));

        // Quick-resume without threadId skips all 420 zero-turn rollouts and picks a real session.
        ws.send(Message::Text(
            json!({ "type": "task_resume", "payload": {} })
                .to_string()
                .into(),
        ))
        .await
        .expect("quick resume codex");
        let reset = read_until_type(&mut ws, "session_reset").await;
        let resumed_id = reset["threadId"].as_str().expect("threadId");
        assert!(
            resumed_id == "codex-real-latest" || resumed_id == "codex-single-1",
            "quick-resume must never select a zero-turn rollout: {resumed_id}"
        );
        let _ = read_until_type(&mut ws, "welcome").await;
        let _ = read_until_type(&mut ws, "history").await;
    }

    // --- 3. Native + empty-only quick-resume error ---
    {
        let harness = setup_resume_harness(NATIVE_AGENT_ID);
        let cwd_str = harness.workspace.to_string_lossy().to_string();
        {
            let conn = harness.db.connect().expect("conn");
            upsert_native_session(
                &conn,
                &UpsertNativeSessionInput {
                    transcript_id: "native-zero-1".to_string(),
                    auth_user_id: "user-1".to_string(),
                    project_id: "proj-1".to_string(),
                    chat_session_id: "acopilot".to_string(),
                    cwd: cwd_str.clone(),
                    title: "Empty Native".to_string(),
                    preview: String::new(),
                    turn_count: 0,
                    created_at: 1_700_000_900,
                    updated_at: 1_700_000_900,
                    archived_at: None,
                },
            )
            .expect("seed empty native");
            upsert_native_session(
                &conn,
                &UpsertNativeSessionInput {
                    transcript_id: "native-real-1".to_string(),
                    auth_user_id: "user-1".to_string(),
                    project_id: "proj-1".to_string(),
                    chat_session_id: "acopilot".to_string(),
                    cwd: cwd_str,
                    title: "Real Native".to_string(),
                    preview: "Completed work".to_string(),
                    turn_count: 2,
                    created_at: 1_700_000_100,
                    updated_at: 1_700_000_200,
                    archived_at: None,
                },
            )
            .expect("seed real native");
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let origin = "http://localhost:8787";
        let cookie = login_cookie(&harness.app, origin).await;
        let app_clone = harness.app.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app_clone).await;
        });

        let ws_url = format!("ws://{addr}/ws?sessionId=default&chatSessionId=acopilot");
        let (mut ws, _) = connect_async(ws_request(&ws_url, &cookie, origin))
            .await
            .expect("connect");
        let _ = drain_bootstrap(&mut ws).await;

        for include_noise in [false, true] {
            ws.send(Message::Text(
                json!({
                    "type": "session_list",
                    "payload": { "includeAllCwds": false, "includeNoise": include_noise }
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("list native");
            let res = read_until_type(&mut ws, "session_list_result").await;
            let ids: Vec<&str> = res["items"]
                .as_array()
                .expect("items")
                .iter()
                .filter_map(|v| v["sessionId"].as_str())
                .collect();
            assert_eq!(ids, vec!["native-real-1"]);
            assert_eq!(res["hidden"]["singleTurn"], json!(0));
        }

        // Quick-resume skips newer zero-turn native-zero-1 and selects native-real-1.
        ws.send(Message::Text(
            json!({ "type": "task_resume", "payload": {} })
                .to_string()
                .into(),
        ))
        .await
        .expect("quick resume native");
        let reset = read_until_type(&mut ws, "session_reset").await;
        assert_eq!(reset["threadId"], "native-real-1");
        let _ = read_until_type(&mut ws, "welcome").await;
        let _ = read_until_type(&mut ws, "history").await;

        // Seed a turn so native-real-1 is recognized as current, then quick-resume must fail
        // rather than picking native-zero-1 or re-selecting the current session.
        {
            let conn = harness.db.connect().expect("conn");
            let store = NativeTranscriptStore::new(&conn, &[]);
            store
                .claim_transcript("native-real-1", "w1")
                .expect("claim");
            store
                .begin_turn(BeginNativeTurn {
                    transcript_id: "native-real-1".to_string(),
                    turn_id: "t1".to_string(),
                    messages: json!([]),
                    entries: json!([{"kind":"message","message":{"role":"user","content":"hi"}}]),
                    provider: json!({"provider":"openai","model":"gpt-5"}),
                    writer_id: Some("w1".to_string()),
                    incremental: false,
                })
                .expect("begin turn");
        }
        ws.send(Message::Text(
            json!({ "type": "task_resume", "payload": {} })
                .to_string()
                .into(),
        ))
        .await
        .expect("quick resume when no other real sessions exist");
        let err = read_until_type(&mut ws, "error").await;
        assert_eq!(err["errorInfo"]["code"], "resume_failed");
    }
}

#[tokio::test]
async fn task_resume_backfills_context_usage_across_codex_agy_and_native_and_syncs_peer_tab() {
    // 1. Codex: rollout token_count populates watermark, welcome.contextUsage (initiating + peer),
    //    reconnect welcome, session_list_result, and set_agent clears/restores cleanly.
    let harness = setup_resume_harness_with_native(CODEX_AGENT_ID);
    let rollout_path = harness
        .codex_home
        .join("sessions/2026/12/12/rollout-2026-12-12T08-00-00-codex-usage-1.jsonl");
    let ws_str = harness.workspace.to_string_lossy().to_string();
    let codex_lines = [
        json!({
            "timestamp": "2026-12-12T08:00:00Z",
            "type": "session_meta",
            "payload": { "id": "codex-usage-1", "cwd": ws_str, "source": "cli" }
        }),
        json!({
            "timestamp": "2026-12-12T08:00:01Z",
            "type": "turn_context",
            "payload": { "cwd": ws_str, "model": "gpt-5.4" }
        }),
        json!({
            "timestamp": "2026-12-12T08:00:02Z",
            "type": "response_item",
            "payload": { "type": "message", "role": "user", "content": [{"type": "input_text", "text": "Check usage"}] }
        }),
        json!({
            "timestamp": "2026-12-12T08:00:05Z",
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "total_token_usage": { "input_tokens": 500_000, "output_tokens": 4_000, "total_tokens": 504_000 },
                    "last_token_usage": { "input_tokens": 238_000, "output_tokens": 1_200, "total_tokens": 239_200 },
                    "model_context_window": 258_400
                }
            }
        }),
        json!({
            "timestamp": "2026-12-12T08:00:06Z",
            "type": "response_item",
            "payload": { "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Context usage recorded."}] }
        }),
    ];
    fs::write(
        &rollout_path,
        codex_lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .expect("write codex rollout");

    // Also seed an AGY conversation + authoritative cached size (compatible effort suffix).
    let acp_dir = harness.gemini_dir.join("antigravity-cli");
    let workspace_uri = format!("[\"file://{}\"]", harness.workspace.to_string_lossy());
    let summary_conn = Connection::open(acp_dir.join("conversation_summaries.db")).expect("db");
    summary_conn
        .execute_batch(
            "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT NOT NULL DEFAULT '',
                    preview TEXT NOT NULL DEFAULT '',
                    status TEXT NOT NULL DEFAULT '',
                    agent_name TEXT NOT NULL DEFAULT '',
                    parent_conversation_id TEXT NOT NULL DEFAULT '',
                    workspace_uris TEXT NOT NULL DEFAULT '',
                    not_fully_idle INTEGER NOT NULL DEFAULT 0,
                    killed INTEGER NOT NULL DEFAULT 0,
                    step_count INTEGER NOT NULL DEFAULT 0,
                    last_modified_time TEXT NOT NULL DEFAULT ''
                );",
        )
        .expect("schema");
    summary_conn
            .execute(
                "INSERT INTO conversation_summaries VALUES
                 ('agy-usage-1', 'AGY Usage Task', 'Preview', 'CASCADE_RUN_STATUS_IDLE', '', '', ?1, 0, 0, 6, '2026-12-12 08:10:00+00:00')",
                rusqlite::params![workspace_uri],
            )
            .expect("seed agy summary");
    drop(summary_conn);
    let agy_logs = acp_dir.join("brain/agy-usage-1/.system_generated/logs");
    fs::create_dir_all(&agy_logs).expect("mkdir agy logs");
    fs::write(
        agy_logs.join("transcript.jsonl"),
        [
            json!({
                "step_index": 0,
                "type": "USER_INPUT",
                "source": "USER",
                "created_at": "2026-12-12T08:10:00Z",
                "content": "Review PR"
            }),
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-12T08:10:05Z",
                "model": "gemini-4-neon-xhigh",
                "input_tokens": 2_434,
                "cache_read_tokens": 370_874,
                "output_tokens": 801,
                "content": "Reviewed cleanly."
            }),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n"),
    )
    .expect("write agy transcript");
    {
        let conn = harness.db.connect().expect("conn");
        ads_state::save_session_context_usage(
            &conn,
            "agy",
            "agy-usage-1",
            &ads_state::SessionContextUsageSnapshot {
                used: Some(300_000),
                size: Some(1_048_576),
                model: Some("gemini-4-neon".to_string()),
                updated_at: 1_700_000_000,
            },
        )
        .expect("seed cached agy size");
    }

    // Seed a Native session with new context_used/context_size usage fields.
    {
        let conn = harness.db.connect().expect("conn");
        upsert_native_session(
            &conn,
            &UpsertNativeSessionInput {
                transcript_id: "native-usage-1".to_string(),
                auth_user_id: "user-1".to_string(),
                project_id: "proj-1".to_string(),
                chat_session_id: "acopilot".to_string(),
                cwd: ws_str.clone(),
                title: "Native Usage Session".to_string(),
                preview: "Native preview".to_string(),
                turn_count: 1,
                created_at: 1_700_000_000,
                updated_at: 1_700_000_100,
                archived_at: Some(1_700_000_100),
            },
        )
        .expect("upsert native session");
        let store = NativeTranscriptStore::new(&conn, &[]);
        store
            .claim_transcript("native-usage-1", "w1")
            .expect("claim");
        store
                .begin_turn(BeginNativeTurn {
                    transcript_id: "native-usage-1".to_string(),
                    turn_id: "turn-1".to_string(),
                    messages: json!([
                        { "role": "user", "content": "Build feature" },
                        { "role": "assistant", "content": "Feature built." }
                    ]),
                    entries: json!([
                        { "kind": "message", "message": { "role": "user", "content": "Build feature" } },
                        { "kind": "message", "message": { "role": "assistant", "content": "Feature built." } }
                    ]),
                    provider: json!({ "provider": "openai", "model": "gpt-5.6-luna" }),
                    writer_id: Some("w1".to_string()),
                    incremental: false,
                })
                .expect("begin native turn");
        store
                .update_turn(UpdateNativeTurn {
                    transcript_id: "native-usage-1".to_string(),
                    turn_id: "turn-1".to_string(),
                    status: NativeTranscriptTurnStatus::Completed,
                    messages: json!([
                        { "role": "user", "content": "Build feature" },
                        { "role": "assistant", "content": "Feature built." }
                    ]),
                    entries: json!([
                        { "kind": "message", "message": { "role": "user", "content": "Build feature" } },
                        { "kind": "message", "message": { "role": "assistant", "content": "Feature built." } }
                    ]),
                    usage: Some(json!({
                        "input_tokens": 900_000,
                        "output_tokens": 12_000,
                        "total_tokens": 912_000,
                        "context_used": 64_500,
                        "context_size": 262_144
                    })),
                    error_message: None,
                    writer_id: Some("w1".to_string()),
                })
                .expect("update native turn");
    }

    // Pin the lane to codex so initial bootstrap stays on codex even with a ready native runner.
    {
        let conn = harness.db.connect().expect("conn");
        let logical = logical_history_key("user-1", "proj-1", "acopilot");
        conn.execute(
            "INSERT INTO kv_state (namespace, key, value, updated_at) VALUES ('web_lane_agent', ?1, 'codex', 1700000000)
             ON CONFLICT(namespace, key) DO UPDATE SET value = excluded.value",
            rusqlite::params![logical],
        )
        .expect("pin lane agent to codex");
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let origin = "http://localhost:8787";
    let cookie = login_cookie(&harness.app, origin).await;
    let app_clone = harness.app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app_clone).await;
    });
    let ws_url = format!("ws://{addr}/ws");
    let (mut ws1, _) = connect_async(ws_request(&ws_url, &cookie, origin))
        .await
        .expect("connect 1");
    let (mut ws2, _) = connect_async(ws_request(&ws_url, &cookie, origin))
        .await
        .expect("connect 2");
    let init_welcome = drain_bootstrap(&mut ws1).await;
    assert_eq!(init_welcome["contextUsage"], Value::Null);
    let _ = drain_bootstrap(&mut ws2).await;

    // Resume Codex session on ws1 and verify both ws1 and peer ws2 receive welcome.contextUsage.
    ws1.send(Message::Text(
        json!({ "type": "task_resume", "payload": { "threadId": "codex-usage-1" } })
            .to_string()
            .into(),
    ))
    .await
    .expect("resume codex");
    let reset1 = read_until_type(&mut ws1, "session_reset").await;
    let gen_after_codex = reset1["laneGeneration"].as_i64().expect("generation");
    let welcome1 = read_until_type(&mut ws1, "welcome").await;
    assert_eq!(welcome1["contextUsage"]["used"], json!(239_200));
    assert_eq!(welcome1["contextUsage"]["size"], json!(258_400));
    assert_eq!(welcome1["contextUsage"]["model"], json!("gpt-5.4"));
    let _ = read_until_type(&mut ws1, "history").await;

    let _reset2 = read_until_type(&mut ws2, "session_reset").await;
    let welcome2 = read_until_type(&mut ws2, "welcome").await;
    assert_eq!(welcome2["contextUsage"]["used"], json!(239_200));
    assert_eq!(welcome2["contextUsage"]["size"], json!(258_400));
    let _ = read_until_type(&mut ws2, "history").await;

    // Verify persisted watermark carries backfilled context usage (ready for proactive rollover).
    {
        let conn = harness.db.connect().expect("conn");
        let logical = logical_history_key("user-1", "proj-1", "acopilot");
        let hk = history_key_for_generation(&logical, gen_after_codex);
        let storage_key =
            build_acp_session_storage_key(&hk, &ws_str, "codex", None, WEB_ACOPILOT_NAMESPACE);
        let wm = ads_state::load_context_handoff_watermark(&conn, &storage_key)
            .expect("load wm")
            .expect("wm seeded");
        assert_eq!(wm.last_context_used, Some(239_200));
        assert_eq!(wm.last_context_size, Some(258_400));
        assert_eq!(wm.last_model.as_deref(), Some("gpt-5.4"));
    }

    // Verify session_list surfaces cached contextUsage for Codex and AGY.
    ws1.send(Message::Text(
            json!({ "type": "session_list", "payload": { "includeAllCwds": false, "includeNoise": true } })
                .to_string()
                .into(),
        ))
        .await
        .expect("list codex");
    let list_codex = read_until_type(&mut ws1, "session_list_result").await;
    assert_eq!(
        list_codex["items"][0]["contextUsage"]["used"],
        json!(239_200)
    );
    assert_eq!(
        list_codex["items"][0]["contextUsage"]["size"],
        json!(258_400)
    );

    // Verify reconnect hydrates welcome.contextUsage automatically.
    let (mut ws3, _) = connect_async(ws_request(&ws_url, &cookie, origin))
        .await
        .expect("connect 3");
    let reconnect_welcome = drain_bootstrap(&mut ws3).await;
    assert_eq!(reconnect_welcome["contextUsage"]["used"], json!(239_200));
    assert_eq!(reconnect_welcome["contextUsage"]["size"], json!(258_400));
    drop(ws3);

    async fn read_agents_reply(
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    ) -> Value {
        loop {
            let frame = read_until_type(ws, "agents").await;
            if frame.get("activeAgentId").and_then(Value::as_str).is_some() {
                return frame;
            }
        }
    }

    // Verify set_agent restores active runtime contextUsage on rejection (unready agy),
    // clears when switching to a fresh runtime (native), and handles subsequent rejection cleanly.
    ws1.send(Message::Text(
        json!({ "type": "set_agent", "payload": { "agentId": "agy" } })
            .to_string()
            .into(),
    ))
    .await
    .expect("set_agent unready agy");
    let _err = read_until_type(&mut ws1, "error").await;
    let rejected_agents = read_agents_reply(&mut ws1).await;
    assert_eq!(rejected_agents["activeAgentId"], json!("codex"));
    assert_eq!(rejected_agents["contextUsage"]["used"], json!(239_200));
    assert_eq!(rejected_agents["contextUsage"]["size"], json!(258_400));

    ws1.send(Message::Text(
        json!({ "type": "set_agent", "payload": { "agentId": "native" } })
            .to_string()
            .into(),
    ))
    .await
    .expect("set_agent native");
    let native_agents = read_agents_reply(&mut ws1).await;
    assert_eq!(native_agents["activeAgentId"], json!("native"));
    assert_eq!(native_agents["contextUsage"], Value::Null);

    ws1.send(Message::Text(
        json!({ "type": "set_agent", "payload": { "agentId": "codex" } })
            .to_string()
            .into(),
    ))
    .await
    .expect("set_agent codex");
    let _ = read_until_type(&mut ws1, "error").await;
    let after_codex_reject = read_agents_reply(&mut ws1).await;
    assert_eq!(after_codex_reject["activeAgentId"], json!("native"));
    assert_eq!(after_codex_reject["contextUsage"], Value::Null);

    // Verify idle afterSeq resume skips persisted `usage` frames (both stamped and legacy
    // unstamped) so welcome.contextUsage stays authoritative after an ACP rollover/clear.
    let anchor_seq = {
        let mut conn = harness.db.connect().expect("conn");
        let logical = logical_history_key("user-1", "proj-1", "acopilot");
        let hk = history_key_for_generation(&logical, gen_after_codex);
        let sync_store = ads_state::SyncEventStore::default();
        let anchor = sync_store
            .append(
                &mut conn,
                ads_state::AppendSyncEvent {
                    namespace: WEB_ACOPILOT_NAMESPACE,
                    lane_key: &hk,
                    event_type: "status",
                    payload: &json!({ "type": "status", "message": "anchor" }),
                    run_id: None,
                    event_id: None,
                    revision: None,
                    ts: Some(1_700_000_499),
                },
            )
            .expect("append anchor")
            .expect("anchor seq");
        sync_store
            .append(
                &mut conn,
                ads_state::AppendSyncEvent {
                    namespace: WEB_ACOPILOT_NAMESPACE,
                    lane_key: &hk,
                    event_type: "usage",
                    payload: &json!({
                        "type": "usage",
                        "agentId": "codex",
                        "used": 250_000,
                        "size": 258_400
                    }),
                    run_id: None,
                    event_id: None,
                    revision: None,
                    ts: Some(1_700_000_500),
                },
            )
            .expect("append stamped usage");
        sync_store
            .append(
                &mut conn,
                ads_state::AppendSyncEvent {
                    namespace: WEB_ACOPILOT_NAMESPACE,
                    lane_key: &hk,
                    event_type: "usage",
                    payload: &json!({
                        "type": "usage",
                        "used": 251_000,
                        "size": 258_400
                    }),
                    run_id: None,
                    event_id: None,
                    revision: None,
                    ts: Some(1_700_000_501),
                },
            )
            .expect("append unstamped usage");
        let storage_key =
            build_acp_session_storage_key(&hk, &ws_str, "codex", None, WEB_ACOPILOT_NAMESPACE);
        ads_acp::clear_acp_session_state(&harness.db, &storage_key)
            .expect("clear acp state before idle replay");
        conn.execute(
            "INSERT INTO kv_state (namespace, key, value, updated_at) VALUES ('web_lane_agent', ?1, 'codex', 1700000502)
             ON CONFLICT(namespace, key) DO UPDATE SET value = excluded.value",
            rusqlite::params![logical],
        )
        .expect("restore pinned codex agent");
        anchor
    };
    let replay_url = format!("{ws_url}?afterSeq={anchor_seq}&laneGeneration={gen_after_codex}");
    let (mut ws_replay, _) = connect_async(ws_request(&replay_url, &cookie, origin))
        .await
        .expect("connect replay");
    let mut saw_usage_replay = false;
    let replay_welcome = read_until_type(&mut ws_replay, "welcome").await;
    assert_eq!(replay_welcome["historyMode"], json!("resume"));
    assert_eq!(replay_welcome["contextUsage"], Value::Null);
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws_replay.next())
            .await
            .expect("replay frame timeout")
            .expect("frame")
            .expect("ok frame");
        if let Message::Text(text) = msg {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "usage" {
                saw_usage_replay = true;
            }
            if parsed["type"] == "agents" {
                break;
            }
        }
    }
    assert!(
        !saw_usage_replay,
        "idle afterSeq replay must not resurrect stale usage frames after welcome"
    );
    drop(ws_replay);

    // Verify New session clears welcome.contextUsage while preserving cached session usage.
    ws1.send(Message::Text(
        json!({ "type": "clear_history", "payload": { "mode": "new_session" } })
            .to_string()
            .into(),
    ))
    .await
    .expect("new session");
    let _ = read_until_type(&mut ws1, "session_reset").await;
    let fresh_welcome = read_until_type(&mut ws1, "welcome").await;
    assert_eq!(fresh_welcome["contextUsage"], Value::Null);
    {
        let conn = harness.db.connect().expect("conn");
        let cached = ads_state::load_session_context_usage(&conn, "codex", "codex-usage-1")
            .expect("load cached");
        assert!(
            cached.is_some(),
            "new_session must preserve cached session usage"
        );
    }

    // Verify AGY resume via prepare_session_resume merges transcript used + cached authoritative size.
    let agy_harness = setup_resume_harness(AGY_DEFAULT_AGENT_ID);
    let agy_acp_dir = agy_harness.gemini_dir.join("antigravity-cli");
    let agy_ws_str = agy_harness.workspace.to_string_lossy().to_string();
    let agy_ws_uri = format!("[\"file://{agy_ws_str}\"]");
    let sconn = Connection::open(agy_acp_dir.join("conversation_summaries.db")).expect("db");
    sconn
        .execute_batch(
            "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT NOT NULL DEFAULT '',
                    preview TEXT NOT NULL DEFAULT '',
                    status TEXT NOT NULL DEFAULT '',
                    agent_name TEXT NOT NULL DEFAULT '',
                    parent_conversation_id TEXT NOT NULL DEFAULT '',
                    workspace_uris TEXT NOT NULL DEFAULT '',
                    not_fully_idle INTEGER NOT NULL DEFAULT 0,
                    killed INTEGER NOT NULL DEFAULT 0,
                    step_count INTEGER NOT NULL DEFAULT 0,
                    last_modified_time TEXT NOT NULL DEFAULT ''
                );",
        )
        .expect("schema");
    sconn
            .execute(
                "INSERT INTO conversation_summaries VALUES
                 ('agy-usage-1', 'AGY Usage Task', 'Preview', 'CASCADE_RUN_STATUS_IDLE', '', '', ?1, 0, 0, 6, '2026-12-12 08:10:00+00:00')",
                rusqlite::params![agy_ws_uri],
            )
            .expect("seed agy");
    drop(sconn);
    let agy_logs2 = agy_acp_dir.join("brain/agy-usage-1/.system_generated/logs");
    fs::create_dir_all(&agy_logs2).expect("mkdir");
    fs::write(
        agy_logs2.join("transcript.jsonl"),
        fs::read_to_string(agy_logs.join("transcript.jsonl")).expect("read"),
    )
    .expect("copy");
    {
        let conn = agy_harness.db.connect().expect("conn");
        ads_state::save_session_context_usage(
            &conn,
            "agy",
            "agy-usage-1",
            &ads_state::SessionContextUsageSnapshot {
                used: Some(300_000),
                size: Some(1_048_576),
                model: Some("gemini-4-neon".to_string()),
                updated_at: 1_700_000_000,
            },
        )
        .expect("seed agy cache");
    }
    let agy_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind agy");
    let agy_addr = agy_listener.local_addr().expect("agy addr");
    let agy_cookie = login_cookie(&agy_harness.app, origin).await;
    let agy_app = agy_harness.app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(agy_listener, agy_app).await;
    });
    let (mut ws_agy, _) = connect_async(ws_request(
        &format!("ws://{agy_addr}/ws"),
        &agy_cookie,
        origin,
    ))
    .await
    .expect("connect agy");
    let _ = drain_bootstrap(&mut ws_agy).await;
    ws_agy
        .send(Message::Text(
            json!({ "type": "task_resume", "payload": { "threadId": "agy-usage-1" } })
                .to_string()
                .into(),
        ))
        .await
        .expect("resume agy");
    let _ = read_until_type(&mut ws_agy, "session_reset").await;
    let agy_welcome = read_until_type(&mut ws_agy, "welcome").await;
    assert_eq!(agy_welcome["contextUsage"]["used"], json!(374_109));
    assert_eq!(agy_welcome["contextUsage"]["size"], json!(1_048_576));
    assert_eq!(
        agy_welcome["contextUsage"]["model"],
        json!("gemini-4-neon-xhigh")
    );

    // Verify Native resume uses latest-round context_used (64_500), never billing sum (900_000).
    let native_harness = setup_resume_harness(NATIVE_AGENT_ID);
    let native_ws = native_harness.workspace.to_string_lossy().to_string();
    {
        let conn = native_harness.db.connect().expect("conn");
        upsert_native_session(
            &conn,
            &UpsertNativeSessionInput {
                transcript_id: "native-usage-1".to_string(),
                auth_user_id: "user-1".to_string(),
                project_id: "proj-1".to_string(),
                chat_session_id: "acopilot".to_string(),
                cwd: native_ws,
                title: "Native Usage Session".to_string(),
                preview: "Native preview".to_string(),
                turn_count: 1,
                created_at: 1_700_000_000,
                updated_at: 1_700_000_100,
                archived_at: Some(1_700_000_100),
            },
        )
        .expect("upsert native");
        let store = NativeTranscriptStore::new(&conn, &[]);
        store
            .claim_transcript("native-usage-1", "w1")
            .expect("claim");
        store
                .begin_turn(BeginNativeTurn {
                    transcript_id: "native-usage-1".to_string(),
                    turn_id: "turn-1".to_string(),
                    messages: json!([
                        { "role": "user", "content": "Build feature" },
                        { "role": "assistant", "content": "Feature built." }
                    ]),
                    entries: json!([
                        { "kind": "message", "message": { "role": "user", "content": "Build feature" } },
                        { "kind": "message", "message": { "role": "assistant", "content": "Feature built." } }
                    ]),
                    provider: json!({ "provider": "openai", "model": "gpt-5.6-luna" }),
                    writer_id: Some("w1".to_string()),
                    incremental: false,
                })
                .expect("begin");
        store
                .update_turn(UpdateNativeTurn {
                    transcript_id: "native-usage-1".to_string(),
                    turn_id: "turn-1".to_string(),
                    status: NativeTranscriptTurnStatus::Completed,
                    messages: json!([
                        { "role": "user", "content": "Build feature" },
                        { "role": "assistant", "content": "Feature built." }
                    ]),
                    entries: json!([
                        { "kind": "message", "message": { "role": "user", "content": "Build feature" } },
                        { "kind": "message", "message": { "role": "assistant", "content": "Feature built." } }
                    ]),
                    usage: Some(json!({
                        "input_tokens": 900_000,
                        "output_tokens": 12_000,
                        "total_tokens": 912_000,
                        "context_used": 64_500,
                        "context_size": 262_144
                    })),
                    error_message: None,
                    writer_id: Some("w1".to_string()),
                })
                .expect("update");
    }
    let native_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind native");
    let native_addr = native_listener.local_addr().expect("native addr");
    let native_cookie = login_cookie(&native_harness.app, origin).await;
    let native_app = native_harness.app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(native_listener, native_app).await;
    });
    let (mut ws_native, _) = connect_async(ws_request(
        &format!("ws://{native_addr}/ws"),
        &native_cookie,
        origin,
    ))
    .await
    .expect("connect native");
    let _ = drain_bootstrap(&mut ws_native).await;
    ws_native
        .send(Message::Text(
            json!({ "type": "task_resume", "payload": { "threadId": "native-usage-1" } })
                .to_string()
                .into(),
        ))
        .await
        .expect("resume native");
    let _ = read_until_type(&mut ws_native, "session_reset").await;
    let native_welcome = read_until_type(&mut ws_native, "welcome").await;
    assert_eq!(native_welcome["contextUsage"]["used"], json!(64_500));
    assert_eq!(native_welcome["contextUsage"]["size"], json!(262_144));
    assert_eq!(
        native_welcome["contextUsage"]["model"],
        json!("gpt-5.6-luna")
    );

    // Explicit clear_history (without mode: "new_session") removes cached session usage.
    ws_native
        .send(Message::Text(
            json!({ "type": "clear_history", "payload": {} })
                .to_string()
                .into(),
        ))
        .await
        .expect("explicit clear native");
    let _ = read_until_type(&mut ws_native, "session_reset").await;
    let cleared_welcome = read_until_type(&mut ws_native, "welcome").await;
    assert_eq!(cleared_welcome["contextUsage"], Value::Null);
    {
        let conn = native_harness.db.connect().expect("conn");
        assert!(
            ads_state::load_session_context_usage(&conn, "native", "native-usage-1")
                .expect("load cleared")
                .is_none()
        );
    }
}
