use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use ads_auth::{AuthConfig, AuthService, hash_password_scrypt};
use ads_http::{CookieSecureMode, RouterConfig, build_router};
use ads_runtime::{
    LaneTurn, PromptQueueFuture, PromptQueueRunOutcome, PromptQueueRunner, PromptRunContext,
};
use ads_state::{
    SUBAGENT_TRANSCRIPT_FULL_STREAM, StateDb, StateResult, WorkspaceDb, insert_user,
    subagent_chat_session_id,
};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tower::ServiceExt;

struct SubagentStreamingRunner {
    child_started: Arc<Notify>,
    allow_finish: Arc<Notify>,
}

impl PromptQueueRunner for SubagentStreamingRunner {
    fn run_lane_turn<'a>(
        &'a self,
        entry: LaneTurn,
        context: PromptRunContext,
    ) -> PromptQueueFuture<'a, StateResult<PromptQueueRunOutcome>> {
        let client_message_id = entry.client_message_id.clone();
        let child_started = Arc::clone(&self.child_started);
        let allow_finish = Arc::clone(&self.allow_finish);
        Box::pin(async move {
            let subagent_id = "sub-review-1";
            let child_session_id = subagent_chat_session_id(&client_message_id, subagent_id);
            let child_cmid = format!("subagent:{subagent_id}");
            let started_at = ads_contract::time::now_unix_millis();

            // 1. Parent card transitions to running and registers the child session.
            context.emit(json!({
                "type": "subagent",
                "eventId": format!("subagent:{subagent_id}"),
                "revision": 1,
                "ts": started_at,
                "subagent": {
                    "id": subagent_id,
                    "childSessionId": child_session_id,
                    "role": "reviewer",
                    "title": "Independent PR review",
                    "prompt": "Audit the diff against issue #799",
                    "status": "running",
                    "runtimeId": "native",
                    "modelId": "gpt-5",
                    "readOnly": true,
                    "transcriptMode": SUBAGENT_TRANSCRIPT_FULL_STREAM,
                    "startedAt": started_at,
                    "steps": [],
                }
            }));

            // 2. Child conversation emits in_flight, user prompt, thought, command, and initial delta.
            context.emit(json!({
                "type": "subagent_child_event",
                "subagentId": subagent_id,
                "childSessionId": child_session_id,
                "event": {
                    "type": "in_flight",
                    "inFlight": true,
                    "clientMessageId": child_cmid,
                    "ts": started_at,
                }
            }));
            context.emit(json!({
                "type": "subagent_child_event",
                "subagentId": subagent_id,
                "childSessionId": child_session_id,
                "persistHistory": {
                    "role": "user",
                    "text": "Audit the diff against issue #799",
                    "ts": started_at + 1,
                },
                "event": {
                    "type": "user",
                    "text": "Audit the diff against issue #799",
                    "clientMessageId": child_cmid,
                    "ts": started_at + 1,
                }
            }));
            context.emit(json!({
                "type": "subagent_child_event",
                "subagentId": subagent_id,
                "childSessionId": child_session_id,
                "persistHistory": {
                    "role": "status",
                    "text": "Checking subagent_sessions schema and WS isolation.",
                    "ts": started_at + 2,
                    "kind": "thought",
                },
                "event": {
                    "type": "thought",
                    "clientMessageId": child_cmid,
                    "delta": "Checking subagent_sessions schema and WS isolation.",
                    "ts": started_at + 2,
                }
            }));
            let cmd = json!({
                "id": "step-0-0",
                "identity": "step-0-0",
                "command": "Read ws.rs",
                "title": "Read ws.rs",
                "kind": "read",
                "detail": "rust-server/crates/ads-http/src/ws.rs",
                "status": "completed",
                "exit_code": 0,
                "output": "line 1: use ads_state::WEB_SUBAGENT_NAMESPACE;",
            });
            context.emit(json!({
                "type": "subagent_child_event",
                "subagentId": subagent_id,
                "childSessionId": child_session_id,
                "persistHistory": {
                    "role": "status",
                    "text": cmd.to_string(),
                    "ts": started_at + 3,
                    "kind": "command",
                },
                "event": {
                    "type": "command",
                    "clientMessageId": child_cmid,
                    "command": cmd,
                    "ts": started_at + 3,
                }
            }));

            child_started.notify_one();
            allow_finish.notified().await;

            // 3. Emit live streaming delta + patch + final result while the child socket is attached.
            let done_ts = started_at + 10;
            let patch = json!({
                "files": [{ "path": "client/src/components/SubagentCard.vue", "kind": "update" }],
                "diff": "@@ -1 +1 @@\n-old\n+new",
                "truncated": false,
            });
            context.emit(json!({
                "type": "subagent_child_event",
                "subagentId": subagent_id,
                "childSessionId": child_session_id,
                "persistHistory": {
                    "role": "status",
                    "text": patch.to_string(),
                    "ts": done_ts,
                    "kind": "file_change",
                },
                "event": {
                    "type": "patch",
                    "clientMessageId": child_cmid,
                    "patch": patch,
                    "ts": done_ts,
                }
            }));
            context.emit(json!({
                "type": "subagent_child_event",
                "subagentId": subagent_id,
                "childSessionId": child_session_id,
                "event": {
                    "type": "delta",
                    "clientMessageId": child_cmid,
                    "delta": "Review passed cleanly.",
                    "ts": done_ts + 1,
                }
            }));
            context.emit(json!({
                "type": "subagent_child_event",
                "subagentId": subagent_id,
                "childSessionId": child_session_id,
                "persistHistory": {
                    "role": "ai",
                    "text": "Review passed cleanly.",
                    "ts": done_ts + 2,
                },
                "event": {
                    "type": "result",
                    "clientMessageId": child_cmid,
                    "output": "Review passed cleanly.",
                    "ok": true,
                    "ts": done_ts + 2,
                }
            }));
            context.emit(json!({
                "type": "subagent",
                "eventId": format!("subagent:{subagent_id}"),
                "revision": 2,
                "ts": done_ts + 3,
                "subagent": {
                    "id": subagent_id,
                    "childSessionId": child_session_id,
                    "role": "reviewer",
                    "title": "Independent PR review",
                    "prompt": "Audit the diff against issue #799",
                    "status": "completed",
                    "runtimeId": "native",
                    "modelId": "gpt-5",
                    "readOnly": true,
                    "transcriptMode": SUBAGENT_TRANSCRIPT_FULL_STREAM,
                    "summary": "Review passed cleanly.",
                    "output": "Review passed cleanly.",
                    "startedAt": started_at,
                    "completedAt": done_ts + 3,
                    "elapsedMs": 13,
                    "steps": [],
                }
            }));
            context.emit(json!({
                "type": "result",
                "clientMessageId": client_message_id,
                "output": "Parent turn finished after subagent review.",
                "ok": true,
                "ts": done_ts + 4,
            }));
            Ok(PromptQueueRunOutcome::success())
        })
    }

    fn abort_lane_turn(&self, _entry: &LaneTurn) {}
}

async fn login_cookie_for(app: &Router, username: &str, password: &str, origin: &str) -> String {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ORIGIN, origin)
                .body(Body::from(
                    json!({ "username": username, "password": password }).to_string(),
                ))
                .expect("login request"),
        )
        .await
        .expect("login response");
    assert_eq!(response.status(), StatusCode::OK);
    response
        .headers()
        .get(header::SET_COOKIE)
        .expect("session cookie")
        .to_str()
        .expect("cookie str")
        .split(';')
        .next()
        .expect("cookie pair")
        .to_string()
}

fn ws_request(url: &str, cookie: &str, origin: &str, protocol: &str) -> Request<()> {
    let host = url
        .strip_prefix("ws://")
        .and_then(|value| value.split('/').next())
        .expect("host");
    Request::builder()
        .method("GET")
        .uri(url)
        .header(header::HOST, host)
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
        .header(header::COOKIE, cookie)
        .header(header::ORIGIN, origin)
        .header(header::SEC_WEBSOCKET_PROTOCOL, protocol)
        .body(())
        .expect("ws request")
}

async fn spawn_router(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("listener");
    let addr = listener.local_addr().expect("addr");
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.expect("serve");
    });
    (format!("ws://{addr}/ws"), task)
}

#[tokio::test]
async fn subagent_child_threads_persist_stream_enforce_ownership_and_cleanup_on_clear() {
    let directory = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(directory.path().join("state.db")).expect("state db");
    insert_user(
        &db,
        "user-1",
        "alice",
        &hash_password_scrypt("secret"),
        1_700_000_000,
    )
    .expect("user-1");
    insert_user(
        &db,
        "user-2",
        "bob",
        &hash_password_scrypt("secret"),
        1_700_000_000,
    )
    .expect("user-2");
    let auth = Arc::new(AuthService::new(
        db,
        AuthConfig {
            session_ttl_seconds: 3_600,
            session_pepper: "test-pepper".to_string(),
            sliding_sessions: false,
            login_max_attempts: 5,
            login_base_lockout: Duration::from_secs(1),
            ..AuthConfig::default()
        },
    ));
    let workspace = directory.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let workspace_db =
        Arc::new(WorkspaceDb::open(directory.path().join("workspaces.db")).expect("workspaces"));
    let origin = "https://allowed.example";
    let origins = HashSet::from([origin.to_string()]);
    let child_started = Arc::new(Notify::new());
    let allow_finish = Arc::new(Notify::new());
    let runner = Arc::new(SubagentStreamingRunner {
        child_started: Arc::clone(&child_started),
        allow_finish: Arc::clone(&allow_finish),
    });
    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![workspace.clone()],
        origins,
        workspace_db,
        workspace,
    )
    .with_workspace_state_dir(directory.path().join("state"))
    .with_prompt_queue_runner(runner);
    let router = build_router(auth, config);
    let alice_cookie = login_cookie_for(&router, "alice", "secret", origin).await;
    let bob_cookie = login_cookie_for(&router, "bob", "secret", origin).await;

    // 0. Unauthenticated requests are rejected.
    let unauth = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/subagents?sessionId=proj-799")
                .body(Body::empty())
                .expect("unauth req"),
        )
        .await
        .expect("unauth resp");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let (ws_url, server) = spawn_router(router.clone()).await;

    // 1. Connect parent lane WS and submit prompt that launches a subagent.
    let parent_protocol = "ads-v1, ads-session.proj-799, ads-chat.main";
    let (mut parent_ws, _) =
        connect_async(ws_request(&ws_url, &alice_cookie, origin, parent_protocol))
            .await
            .expect("parent ws");
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), parent_ws.next())
            .await
            .expect("bootstrap timeout")
            .expect("frame")
            .expect("ok");
        let parsed: Value = serde_json::from_str(frame.to_text().expect("text")).expect("json");
        if parsed["type"] == "prompt_queue_snapshot" {
            break;
        }
    }

    parent_ws
        .send(Message::Text(
            json!({
                "type": "prompt",
                "client_message_id": "cm-parent-799",
                "payload": { "text": "Please run an independent review" },
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send parent prompt");

    tokio::time::timeout(Duration::from_secs(5), child_started.notified())
        .await
        .expect("child started timeout");

    let expected_child_id = subagent_chat_session_id("cm-parent-799", "sub-review-1");

    // Observe the parent subagent card frame and verify it carries childSessionId + metadata.
    let running_card = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = parent_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            assert_ne!(
                parsed["type"], "subagent_child_event",
                "internal child envelope must never leak onto parent WS"
            );
            assert_ne!(
                parsed["type"], "thought",
                "child thought events must never pollute parent lane"
            );
            if parsed["type"] == "subagent" {
                return parsed;
            }
        }
        panic!("parent ws closed before subagent card arrived");
    })
    .await
    .expect("running subagent card timeout");
    assert_eq!(
        running_card["subagent"]["childSessionId"],
        expected_child_id
    );
    assert_eq!(running_card["subagent"]["readOnly"], true);
    assert_eq!(
        running_card["subagent"]["transcriptMode"],
        SUBAGENT_TRANSCRIPT_FULL_STREAM
    );

    // 2. HTTP list & detail endpoints return live running child state & full persisted history.
    let list_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/subagents?sessionId=proj-799&parentChatSessionId=main")
                .header(header::COOKIE, &alice_cookie)
                .body(Body::empty())
                .expect("list req"),
        )
        .await
        .expect("list resp");
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_json: Value = serde_json::from_slice(
        &to_bytes(list_resp.into_body(), usize::MAX)
            .await
            .expect("list bytes"),
    )
    .expect("list json");
    assert_eq!(list_json["sessions"].as_array().expect("sessions").len(), 1);
    assert_eq!(
        list_json["sessions"][0]["childSessionId"],
        expected_child_id
    );

    let detail_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/subagents/{expected_child_id}?sessionId=proj-799"
                ))
                .header(header::COOKIE, &alice_cookie)
                .body(Body::empty())
                .expect("detail req"),
        )
        .await
        .expect("detail resp");
    assert_eq!(detail_resp.status(), StatusCode::OK);
    let detail_json: Value = serde_json::from_slice(
        &to_bytes(detail_resp.into_body(), usize::MAX)
            .await
            .expect("detail bytes"),
    )
    .expect("detail json");
    assert_eq!(detail_json["inFlight"], true);
    assert_eq!(detail_json["session"]["status"], "running");
    assert_eq!(
        detail_json["session"]["transcriptMode"],
        SUBAGENT_TRANSCRIPT_FULL_STREAM
    );
    let history_items = detail_json["history"].as_array().expect("history array");
    assert!(
        history_items
            .iter()
            .any(|item| item["role"] == "user"
                && item["text"] == "Audit the diff against issue #799")
    );
    assert!(history_items.iter().any(|item| {
        item["kind"] == "thought"
            && item["text"]
                .as_str()
                .is_some_and(|t| t.contains("subagent_sessions schema"))
    }));
    assert!(history_items.iter().any(|item| {
        item["kind"] == "command"
            && item["text"]
                .as_str()
                .is_some_and(|t| t.contains("line 1: use ads_state::WEB_SUBAGENT_NAMESPACE;"))
    }));

    // 3. Ownership isolation: bob and wrong project sessionId both receive 404.
    let bob_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/subagents/{expected_child_id}?sessionId=proj-799"
                ))
                .header(header::COOKIE, &bob_cookie)
                .body(Body::empty())
                .expect("bob req"),
        )
        .await
        .expect("bob resp");
    assert_eq!(bob_resp.status(), StatusCode::NOT_FOUND);

    let wrong_proj = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/subagents/{expected_child_id}?sessionId=proj-other"
                ))
                .header(header::COOKIE, &alice_cookie)
                .body(Body::empty())
                .expect("wrong proj req"),
        )
        .await
        .expect("wrong proj resp");
    assert_eq!(wrong_proj.status(), StatusCode::NOT_FOUND);

    // 4. Secondary child WS bootstraps unstripped child history, rejects mutating prompt, and streams live frames.
    let child_protocol = format!("ads-v1, ads-session.proj-799, ads-chat.{expected_child_id}");
    let (mut child_ws, _) =
        connect_async(ws_request(&ws_url, &alice_cookie, origin, &child_protocol))
            .await
            .expect("child ws");
    let mut child_welcome = None;
    let mut child_history = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = child_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "welcome" {
                child_welcome = Some(parsed);
            } else if parsed["type"] == "history" {
                child_history = Some(parsed);
                break;
            }
        }
    })
    .await
    .expect("child bootstrap timeout");

    let child_welcome = child_welcome.expect("child welcome");
    assert_eq!(child_welcome["inFlight"], true);
    assert_eq!(child_welcome["chatSessionId"], expected_child_id);
    let boot_items = child_history.expect("child history")["items"]
        .as_array()
        .expect("items")
        .clone();
    assert!(
        boot_items.iter().any(|item| item["kind"] == "thought"),
        "child WS bootstrap history must preserve thought entries"
    );
    assert!(
        boot_items.iter().any(|item| item["kind"] == "command"
            && item["text"]
                .as_str()
                .is_some_and(|t| t.contains("WEB_SUBAGENT_NAMESPACE"))),
        "child WS bootstrap history must preserve command outputs"
    );

    // Read-only enforcement on child WS.
    child_ws
        .send(Message::Text(
            json!({
                "type": "prompt",
                "client_message_id": "cm-illegal",
                "payload": { "text": "mutate child" },
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send illegal prompt");
    let ro_error = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = child_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "error" {
                return parsed;
            }
        }
        panic!("child ws closed before read-only error");
    })
    .await
    .expect("ro error timeout");
    assert_eq!(ro_error["errorInfo"]["code"], "subagent_read_only");

    // Release subagent completion and verify live patch + delta + result arrive on child WS.
    allow_finish.notify_one();
    let mut saw_patch = false;
    let mut saw_delta = false;
    let mut saw_result = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !saw_result {
            if let Some(Ok(Message::Text(text))) = child_ws.next().await {
                let parsed: Value = serde_json::from_str(&text).expect("json");
                match parsed["type"].as_str() {
                    Some("patch") => saw_patch = true,
                    Some("delta") => {
                        if parsed["delta"] == "Review passed cleanly." {
                            saw_delta = true;
                        }
                    }
                    Some("result") => {
                        assert_eq!(parsed["output"], "Review passed cleanly.");
                        saw_result = true;
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .expect("child live stream completion timeout");
    assert!(saw_patch, "expected live patch on child WS");
    assert!(saw_delta, "expected live delta on child WS");

    // Wait for parent turn result before clearing history.
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = parent_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "result" && parsed["clientMessageId"] == "cm-parent-799" {
                break;
            }
        }
    })
    .await
    .expect("parent turn result timeout");

    // Post-completion HTTP detail reflects completed status, inFlight=false, and file_change + ai entries.
    let final_detail = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/subagents/{expected_child_id}?sessionId=proj-799"
                ))
                .header(header::COOKIE, &alice_cookie)
                .body(Body::empty())
                .expect("final detail req"),
        )
        .await
        .expect("final detail resp");
    assert_eq!(final_detail.status(), StatusCode::OK);
    let final_json: Value = serde_json::from_slice(
        &to_bytes(final_detail.into_body(), usize::MAX)
            .await
            .expect("final bytes"),
    )
    .expect("final json");
    assert_eq!(final_json["inFlight"], false);
    assert_eq!(final_json["session"]["status"], "completed");
    let final_history = final_json["history"].as_array().expect("final history");
    assert!(
        final_history
            .iter()
            .any(|item| item["kind"] == "file_change")
    );
    assert!(
        final_history
            .iter()
            .any(|item| item["role"] == "ai" && item["text"] == "Review passed cleanly.")
    );

    // 5. Parent clear_history cascades deletion of child sessions & transcripts.
    parent_ws
        .send(Message::Text(
            json!({ "type": "clear_history" }).to_string().into(),
        ))
        .await
        .expect("send clear_history");
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = parent_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "session_reset" && parsed["source"] == "clear_history" {
                break;
            }
        }
    })
    .await
    .expect("session_reset timeout");

    let after_clear = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/subagents/{expected_child_id}?sessionId=proj-799"
                ))
                .header(header::COOKIE, &alice_cookie)
                .body(Body::empty())
                .expect("after clear req"),
        )
        .await
        .expect("after clear resp");
    assert_eq!(after_clear.status(), StatusCode::NOT_FOUND);

    drop(child_ws);
    drop(parent_ws);
    server.abort();
}

#[tokio::test]
async fn subagent_default_workspace_allowlist_multiplex_switch_and_project_delete_guards() {
    let directory = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(directory.path().join("state.db")).expect("state db");
    insert_user(
        &db,
        "user-1",
        "alice",
        &hash_password_scrypt("secret"),
        1_700_000_000,
    )
    .expect("user-1");
    insert_user(
        &db,
        "user-2",
        "bob",
        &hash_password_scrypt("secret"),
        1_700_000_000,
    )
    .expect("user-2");

    let workspace = directory.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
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
        Arc::new(WorkspaceDb::open(directory.path().join("workspaces.db")).expect("workspaces"));
    let origin = "https://allowed.example";
    let origins = HashSet::from([origin.to_string()]);
    let child_started = Arc::new(Notify::new());
    let allow_finish = Arc::new(Notify::new());
    let runner = Arc::new(SubagentStreamingRunner {
        child_started: Arc::clone(&child_started),
        allow_finish: Arc::clone(&allow_finish),
    });
    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![workspace.clone()],
        origins,
        workspace_db,
        workspace.clone(),
    )
    .with_workspace_state_dir(directory.path().join("state"))
    .with_prompt_queue_runner(runner);
    let router = build_router(auth, config);
    let alice_cookie = login_cookie_for(&router, "alice", "secret", origin).await;
    let bob_cookie = login_cookie_for(&router, "bob", "secret", origin).await;
    let (ws_url, server) = spawn_router(router.clone()).await;

    // 1. Default workspace: WS connects with ads-session.default, HTTP queries with ?sessionId=default.
    let (mut parent_ws, _) = connect_async(ws_request(
        &ws_url,
        &alice_cookie,
        origin,
        "ads-v1, ads-session.default, ads-chat.acopilot",
    ))
    .await
    .expect("default workspace parent ws");
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = parent_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "welcome" {
                break;
            }
        }
    })
    .await
    .expect("welcome timeout");

    parent_ws
        .send(Message::Text(
            json!({
                "type": "prompt",
                "client_message_id": "cm-default-799",
                "payload": { "text": "Run in default workspace" },
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send default prompt");
    tokio::time::timeout(Duration::from_secs(5), child_started.notified())
        .await
        .expect("child started");
    let expected_child_id = subagent_chat_session_id("cm-default-799", "sub-review-1");

    // GET /api/subagents?sessionId=default and GET /api/subagents/{id}?sessionId=default MUST succeed.
    let list_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/subagents?sessionId=default&parentChatSessionId=acopilot")
                .header(header::COOKIE, &alice_cookie)
                .body(Body::empty())
                .expect("list req"),
        )
        .await
        .expect("list resp");
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_json: Value = serde_json::from_slice(
        &to_bytes(list_resp.into_body(), usize::MAX)
            .await
            .expect("list bytes"),
    )
    .expect("list json");
    assert_eq!(list_json["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(
        list_json["sessions"][0]["childSessionId"],
        expected_child_id
    );

    // Cross-user list on default session returns empty.
    let bob_list_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/subagents?sessionId=default")
                .header(header::COOKIE, &bob_cookie)
                .body(Body::empty())
                .expect("bob list req"),
        )
        .await
        .expect("bob list resp");
    assert_eq!(bob_list_resp.status(), StatusCode::OK);
    let bob_list_json: Value = serde_json::from_slice(
        &to_bytes(bob_list_resp.into_body(), usize::MAX)
            .await
            .expect("bob list bytes"),
    )
    .expect("bob list json");
    assert!(bob_list_json["sessions"].as_array().unwrap().is_empty());

    let detail_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/subagents/{expected_child_id}?sessionId=default"
                ))
                .header(header::COOKIE, &alice_cookie)
                .body(Body::empty())
                .expect("detail req"),
        )
        .await
        .expect("detail resp");
    assert_eq!(detail_resp.status(), StatusCode::OK);
    let detail_json: Value = serde_json::from_slice(
        &to_bytes(detail_resp.into_body(), usize::MAX)
            .await
            .expect("detail bytes"),
    )
    .expect("detail json");
    let latest_seq = detail_json["latestSeq"].as_i64().expect("latestSeq");
    assert!(latest_seq >= 1);

    // afterSeq equal to latestSeq returns 0 new events.
    let after_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/subagents/{expected_child_id}?sessionId=default&afterSeq={latest_seq}"
                ))
                .header(header::COOKIE, &alice_cookie)
                .body(Body::empty())
                .expect("afterSeq req"),
        )
        .await
        .expect("afterSeq resp");
    assert_eq!(after_resp.status(), StatusCode::OK);
    let after_json: Value = serde_json::from_slice(
        &to_bytes(after_resp.into_body(), usize::MAX)
            .await
            .expect("after bytes"),
    )
    .expect("after json");
    assert!(after_json["events"].as_array().unwrap().is_empty());

    // 2. Unauthorized Bob WS subscription closes cleanly with 4404.
    let (mut bob_child_ws, _) = connect_async(ws_request(
        &ws_url,
        &bob_cookie,
        origin,
        &format!("ads-v1, ads-session.default, ads-chat.{expected_child_id}"),
    ))
    .await
    .expect("bob child ws connect");
    let bob_close_code = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = bob_child_ws.next().await {
            if let Ok(Message::Close(Some(close))) = frame {
                return u16::from(close.code);
            }
        }
        0
    })
    .await
    .expect("bob close timeout");
    assert_eq!(bob_close_code, 4404);

    // 3. Multiplexed WS mixing acopilot + subagent closes with 4400.
    let (mut mux_ws, _) = connect_async(ws_request(
        &ws_url,
        &alice_cookie,
        origin,
        &format!("ads-v1, ads-session.default, ads-chat.acopilot, ads-chat.{expected_child_id}"),
    ))
    .await
    .expect("mux ws connect");
    let mux_close_code = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = mux_ws.next().await {
            if let Ok(Message::Close(Some(close))) = frame {
                return u16::from(close.code);
            }
        }
        0
    })
    .await
    .expect("mux close timeout");
    assert_eq!(mux_close_code, 4400);

    // 4. Child WS strict allowlist rejects set_agent and model_override while allowing ping.
    let (mut child_ws, _) = connect_async(ws_request(
        &ws_url,
        &alice_cookie,
        origin,
        &format!("ads-v1, ads-session.default, ads-chat.{expected_child_id}"),
    ))
    .await
    .expect("alice child ws");
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = child_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "welcome" {
                break;
            }
        }
    })
    .await
    .expect("child welcome");

    for forbidden in [
        json!({ "type": "set_agent", "payload": { "agentId": "native" } }),
        json!({ "type": "model_override", "payload": { "model": "gpt-5" } }),
    ] {
        child_ws
            .send(Message::Text(forbidden.to_string().into()))
            .await
            .expect("send forbidden frame");
        let err = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(Message::Text(text))) = child_ws.next().await {
                let parsed: Value = serde_json::from_str(&text).expect("json");
                if parsed["type"] == "error" {
                    return parsed;
                }
            }
            panic!("missing read-only error");
        })
        .await
        .expect("read-only error timeout");
        assert_eq!(err["errorInfo"]["code"], "subagent_read_only");
    }

    // 5. switch_chat_session on parent WS rejects subagent-* target.
    parent_ws
        .send(Message::Text(
            json!({
                "type": "switch_chat_session",
                "payload": { "chatSessionId": expected_child_id },
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send switch_chat_session");
    let switch_err = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = parent_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "error" {
                return parsed;
            }
        }
        panic!("missing switch error");
    })
    .await
    .expect("switch error timeout");
    assert_eq!(switch_err["errorInfo"]["code"], "invalid_chat_session");

    allow_finish.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = parent_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "result" && parsed["clientMessageId"] == "cm-default-799" {
                break;
            }
        }
    })
    .await
    .expect("parent result");

    // 6. PATCH /api/projects/{id} rejects chatSessionId = subagent-* AND DELETE /api/projects/{id} cascades cleanup.
    let conn = db.connect().expect("conn");
    ads_state::upsert_web_project(
        &conn,
        ads_state::UpsertWebProject {
            user_id: "user-1",
            project_id: "proj-del",
            workspace_root: &workspace.to_string_lossy(),
            name: "Delete Me",
            chat_session_id: Some("main"),
        },
        1_700_000_000,
    )
    .expect("upsert project");
    let del_child_id = subagent_chat_session_id("cm-del", "sub-del");
    let del_parent_key = ads_state::logical_history_key("user-1", "proj-del", "acopilot");
    let del_child_key = ads_state::logical_history_key("user-1", "proj-del", &del_child_id);
    ads_state::upsert_subagent_session(
        &conn,
        &ads_state::UpsertSubagentSession {
            child_session_id: &del_child_id,
            subagent_id: "sub-del",
            auth_user_id: "user-1",
            session_id: "proj-del",
            parent_namespace: "web-acopilot",
            parent_chat_session_id: "acopilot",
            parent_logical_history_key: &del_parent_key,
            parent_lane_generation: 1,
            parent_client_message_id: "cm-del",
            child_history_key: &del_child_key,
            role: "research",
            title: "Project subagent",
            prompt: "Inspect",
            runtime_id: Some("native"),
            model_id: None,
            reasoning_effort: None,
            read_only: true,
            transcript_mode: ads_state::SUBAGENT_TRANSCRIPT_FULL_STREAM,
            status: "completed",
            summary: Some("Done"),
            output: Some("Done"),
            started_at: 1_000,
            completed_at: Some(2_000),
            elapsed_ms: Some(1_000),
            upstream_session_id: None,
            parent_upstream_session_id: None,
            transcript_path: None,
            background_async: false,
            ingested_step_count: 0,
            revision: 1,
            updated_at: 2_000,
        },
    )
    .expect("seed project subagent");

    let patch_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/projects/proj-del")
                .header(header::COOKIE, &alice_cookie)
                .header(header::ORIGIN, origin)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "chatSessionId": del_child_id }).to_string(),
                ))
                .expect("patch req"),
        )
        .await
        .expect("patch resp");
    assert_eq!(patch_resp.status(), StatusCode::BAD_REQUEST);

    let del_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/projects/proj-del")
                .header(header::COOKIE, &alice_cookie)
                .header(header::ORIGIN, origin)
                .body(Body::empty())
                .expect("delete req"),
        )
        .await
        .expect("delete resp");
    assert_eq!(del_resp.status(), StatusCode::OK);
    assert!(
        ads_state::get_subagent_session(&conn, "user-1", "proj-del", &del_child_id)
            .expect("query after project delete")
            .is_none()
    );

    drop(child_ws);
    drop(parent_ws);
    server.abort();
}

struct MultiPhaseEdgeCaseRunner {
    db: StateDb,
    phase1_ready: Arc<Notify>,
    allow_finish: Arc<Notify>,
}

impl PromptQueueRunner for MultiPhaseEdgeCaseRunner {
    fn run_lane_turn<'a>(
        &'a self,
        entry: LaneTurn,
        context: PromptRunContext,
    ) -> PromptQueueFuture<'a, StateResult<PromptQueueRunOutcome>> {
        let cmid = entry.client_message_id.clone();
        let db = self.db.clone();
        let phase1_ready = Arc::clone(&self.phase1_ready);
        let allow_finish = Arc::clone(&self.allow_finish);
        Box::pin(async move {
            let subagent_id = "sub-803-race";
            let child_session_id = subagent_chat_session_id(&cmid, subagent_id);
            let ts = ads_contract::time::now_unix_millis();

            // Persist the user row just like real AcpPromptRunner/NativePromptRunner so
            // collect_completed_client_message_ids and prompt_history_status genuinely inspect this turn.
            let history = ads_state::HistoryStore::new(
                &entry.lane_namespace,
                ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
                ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
            );
            let conn = db.connect()?;
            history.add(
                &conn,
                &entry.history_key,
                ads_contract::ws::HistoryEntry {
                    role: "user".to_string(),
                    text: "Run multi-phase review".to_string(),
                    ts,
                    kind: Some(ads_state::build_client_message_history_kind(&cmid, None)),
                },
            )?;

            // 1. Flood main-lane `thought` tokens (> 2050) to prove Durable sync_events are never evicted.
            for idx in 0..2_050 {
                context.emit(json!({
                    "type": "thought",
                    "clientMessageId": cmid,
                    "delta": format!("t{idx} "),
                    "ts": ts + 1,
                }));
            }

            // 2. Phase 1 assistant prose sealed BEFORE subagent card.
            context.emit(json!({
                "type": "delta",
                "clientMessageId": cmid,
                "assistantItemId": format!("{cmid}-assistant-1"),
                "delta": "Phase 1 before subagent.",
                "ts": ts + 2,
            }));
            context.emit(json!({
                "type": "assistant_item",
                "clientMessageId": cmid,
                "assistantItemId": format!("{cmid}-assistant-1"),
                "assistantItemText": "Phase 1 before subagent.",
                "persistHistory": true,
                "terminal": false,
                "ts": ts + 3,
            }));
            context.emit(json!({
                "type": "phase_complete",
                "phase": "assistant",
                "ts": ts + 3,
            }));

            // 3. Subagent starts and completes.
            context.emit(json!({
                "type": "subagent",
                "eventId": format!("subagent:{subagent_id}"),
                "revision": 1,
                "ts": ts + 4,
                "subagent": {
                    "id": subagent_id,
                    "childSessionId": child_session_id,
                    "role": "reviewer",
                    "title": "Audit PR",
                    "prompt": "Audit diff",
                    "status": "running",
                    "readOnly": true,
                    "transcriptMode": "upstream_snapshot",
                    "startedAt": ts + 4,
                    "steps": [],
                }
            }));

            // 4. Phase 2 starts streaming concurrently with a metadataOnly acp_bridged promotion.
            let phase2_id = format!("{cmid}-assistant-2");
            context.emit(json!({
                "type": "delta",
                "clientMessageId": cmid,
                "assistantItemId": phase2_id,
                "delta": "Hello ",
                "ts": ts + 5,
            }));
            context.emit(json!({
                "type": "subagent",
                "eventId": format!("subagent:{subagent_id}"),
                "revision": 2,
                "metadataOnly": true,
                "ts": ts + 6,
                "subagent": {
                    "id": subagent_id,
                    "childSessionId": child_session_id,
                    "role": "reviewer",
                    "title": "Audit PR",
                    "prompt": "Audit diff",
                    "status": "running",
                    "readOnly": true,
                    "transcriptMode": "acp_bridged",
                    "startedAt": ts + 4,
                    "steps": [],
                }
            }));
            context.emit(json!({
                "type": "delta",
                "clientMessageId": cmid,
                "assistantItemId": phase2_id,
                "delta": "world!",
                "ts": ts + 7,
            }));

            phase1_ready.notify_one();
            allow_finish.notified().await;

            // 5. Subagent completes, then turn fails mid-flight after sealing phase 2 partial prose.
            context.emit(json!({
                "type": "subagent",
                "eventId": format!("subagent:{subagent_id}"),
                "revision": 3,
                "ts": ts + 8,
                "subagent": {
                    "id": subagent_id,
                    "childSessionId": child_session_id,
                    "role": "reviewer",
                    "title": "Audit PR",
                    "prompt": "Audit diff",
                    "status": "completed",
                    "readOnly": true,
                    "transcriptMode": "acp_bridged",
                    "summary": "Audit done",
                    "output": "Audit done",
                    "startedAt": ts + 4,
                    "completedAt": ts + 8,
                    "elapsedMs": 4,
                    "steps": [],
                }
            }));
            context.emit(json!({
                "type": "assistant_item",
                "clientMessageId": cmid,
                "assistantItemId": phase2_id,
                "assistantItemText": "Hello world!",
                "persistHistory": true,
                "terminal": false,
                "ts": ts + 9,
            }));
            context.emit(json!({
                "type": "error",
                "clientMessageId": cmid,
                "message": "quota exhausted",
                "outcome": "failed",
                "ts": ts + 10,
                "errorInfo": { "code": "acp_runtime_error", "retryable": false, "needsReset": false },
            }));
            Ok(PromptQueueRunOutcome::failure("quota exhausted"))
        })
    }

    fn abort_lane_turn(&self, _entry: &LaneTurn) {}
}

#[tokio::test]
async fn multi_phase_assistant_persistence_thought_sync_hygiene_and_metadata_only_subagent_stream_continuity()
 {
    let directory = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(directory.path().join("state.db")).expect("state db");
    insert_user(
        &db,
        "user-1",
        "alice",
        &hash_password_scrypt("secret"),
        1_700_000_000,
    )
    .expect("user-1");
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
    let workspace = directory.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let workspace_db =
        Arc::new(WorkspaceDb::open(directory.path().join("workspaces.db")).expect("workspaces"));
    let origin = "https://allowed.example";
    let origins = HashSet::from([origin.to_string()]);
    let phase1_ready = Arc::new(Notify::new());
    let allow_finish = Arc::new(Notify::new());
    let runner = Arc::new(MultiPhaseEdgeCaseRunner {
        db: db.clone(),
        phase1_ready: Arc::clone(&phase1_ready),
        allow_finish: Arc::clone(&allow_finish),
    });
    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![workspace.clone()],
        origins,
        workspace_db,
        workspace,
    )
    .with_workspace_state_dir(directory.path().join("state"))
    .with_websocket_hub(Arc::new(ads_http::WebSocketHub::new(
        ads_http::WebSocketConfig {
            outbound_queue_capacity: 4_096,
            ..ads_http::WebSocketConfig::default()
        },
    )))
    .with_prompt_queue_runner(runner);
    let router = build_router(auth, config);
    let alice_cookie = login_cookie_for(&router, "alice", "secret", origin).await;
    let (ws_url, server) = spawn_router(router.clone()).await;

    let protocol = "ads-v1, ads-session.proj-803, ads-chat.acopilot";
    let (mut parent_ws, _) = connect_async(ws_request(&ws_url, &alice_cookie, origin, protocol))
        .await
        .expect("parent ws");
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), parent_ws.next())
            .await
            .expect("bootstrap timeout")
            .expect("frame")
            .expect("ok");
        let parsed: Value = serde_json::from_str(frame.to_text().expect("text")).expect("json");
        if parsed["type"] == "prompt_queue_snapshot" {
            break;
        }
    }

    parent_ws
        .send(Message::Text(
            json!({
                "type": "prompt",
                "client_message_id": "cm-803-e2e",
                "payload": { "text": "Run multi-phase review" },
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send prompt");

    tokio::time::timeout(Duration::from_secs(5), phase1_ready.notified())
        .await
        .expect("phase1 ready timeout");

    // Collect live delta frames for phase 2 and confirm metadataOnly promotion did NOT reset offsets.
    let mut phase2_deltas: Vec<Value> = Vec::new();
    let mut saw_live_thought = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while phase2_deltas.len() < 2 {
            let Some(frame) = parent_ws.next().await else {
                panic!("parent_ws closed before phase2 deltas arrived");
            };
            if let Ok(Message::Text(text)) = frame {
                let parsed: Value = serde_json::from_str(&text).expect("json");
                if parsed["type"] == "thought" {
                    saw_live_thought = true;
                } else if parsed["type"] == "delta"
                    && parsed["assistantItemId"] == "cm-803-e2e-assistant-2"
                {
                    phase2_deltas.push(parsed);
                }
            }
        }
    })
    .await
    .expect("phase2 deltas timeout");
    assert!(
        saw_live_thought,
        "main-lane thought frames must still broadcast live"
    );
    assert_eq!(phase2_deltas[0]["startOffset"], json!(0));
    assert_eq!(phase2_deltas[0]["endOffset"], json!(6));
    assert_eq!(phase2_deltas[1]["startOffset"], json!(6));
    assert_eq!(phase2_deltas[1]["endOffset"], json!(12));
    assert_eq!(
        phase2_deltas[0]["streamId"], phase2_deltas[1]["streamId"],
        "metadataOnly acp_bridged promotion must not split delta_coalescer streamId"
    );

    // Mid-turn reconnect before completion: check sync_events were NOT truncated by 2,050 thought frames,
    // and intermediate assistant_phase does NOT mark cm-803-e2e completed!
    let (mut mid_ws, _) = connect_async(ws_request(&ws_url, &alice_cookie, origin, protocol))
        .await
        .expect("mid-turn ws");
    let mid_welcome = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = mid_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "welcome" {
                return parsed;
            }
        }
        panic!("mid_ws closed before welcome");
    })
    .await
    .expect("mid welcome timeout");
    let completed_ids = mid_welcome["completedClientMessageIds"]
        .as_array()
        .expect("completedClientMessageIds");
    assert!(
        !completed_ids.iter().any(|v| v == "cm-803-e2e"),
        "intermediate assistant_phase must NOT prematurely mark turn completed mid-flight: {completed_ids:?}"
    );

    // Resending the in-flight client_message_id mid-turn must report queue_status="running",
    // NOT "completed" (exercises prompt_history_status with persisted user + assistant_phase rows).
    mid_ws
        .send(Message::Text(
            json!({
                "type": "prompt",
                "client_message_id": "cm-803-e2e",
                "payload": { "text": "Run multi-phase review" },
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("resend in-flight prompt");
    let duplicate_ack = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = mid_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "ack" && parsed["client_message_id"] == "cm-803-e2e" {
                return parsed;
            }
        }
        panic!("mid_ws closed before duplicate ack");
    })
    .await
    .expect("duplicate ack timeout");
    assert_eq!(duplicate_ack["duplicate"], json!(true));
    assert_eq!(
        duplicate_ack["queue_status"],
        json!("running"),
        "intermediate assistant_phase must keep prompt_history_status='running', got {duplicate_ack}"
    );

    // Verify sync_events contain 0 main-lane `thought` rows and are NOT truncated.
    let conn = db.connect().expect("conn");
    let history_key = ads_state::logical_history_key("user-1", "proj-803", "acopilot");
    let sync_read = ads_state::SyncEventStore::default()
        .read_after(
            &conn,
            ads_state::WEB_ACOPILOT_NAMESPACE,
            &history_key,
            Some(0),
            Some(500),
        )
        .expect("sync read");
    assert!(
        !sync_read.truncated,
        "main-lane thought flood must not truncate durable sync_events"
    );
    assert!(
        !sync_read.events.iter().any(|e| e.event_type == "thought"),
        "main-lane thought events must not persist into sync_events"
    );

    // Release failure and verify chronological HistoryStore preservation of Phase 1, Subagent, and Phase 2.
    allow_finish.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = parent_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "error" && parsed["clientMessageId"] == "cm-803-e2e" {
                break;
            }
        }
    })
    .await
    .expect("terminal error timeout");

    let history_entries = ads_state::HistoryStore::new(
        ads_state::WEB_ACOPILOT_NAMESPACE,
        ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
        ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
    )
    .get(&conn, &history_key)
    .expect("read parent history");
    let ai_and_subagents: Vec<(&str, &str)> = history_entries
        .iter()
        .filter(|e| {
            e.role == "ai"
                || e.kind
                    .as_deref()
                    .is_some_and(|k| k.starts_with("subagent:"))
        })
        .map(|e| (e.role.as_str(), e.text.as_str()))
        .collect();
    assert_eq!(
        ai_and_subagents.len(),
        3,
        "expected [phase1, subagent, phase2], got {ai_and_subagents:?}"
    );
    assert_eq!(ai_and_subagents[0], ("ai", "Phase 1 before subagent."));
    assert_eq!(ai_and_subagents[1].0, "status");
    assert_eq!(ai_and_subagents[2], ("ai", "Hello world!"));

    drop(mid_ws);
    drop(parent_ws);
    server.abort();
}

struct AgyAsyncSubagentRunner {
    acp_dir: std::path::PathBuf,
    child_conv_id: String,
    transcript_path: std::path::PathBuf,
}

impl PromptQueueRunner for AgyAsyncSubagentRunner {
    fn run_lane_turn<'a>(
        &'a self,
        entry: LaneTurn,
        context: PromptRunContext,
    ) -> PromptQueueFuture<'a, StateResult<PromptQueueRunOutcome>> {
        let cmid = entry.client_message_id.clone();
        let acp_dir = self.acp_dir.clone();
        let child_conv_id = self.child_conv_id.clone();
        let transcript_path = self.transcript_path.clone();
        Box::pin(async move {
            let subagent_id = "call-agy-809";
            let child_session_id = subagent_chat_session_id(&cmid, subagent_id);
            let ts = ads_contract::time::now_unix_millis();

            // Simulate AGY async invoke_subagent: stays `running` with backgroundAsync=true.
            context.emit(json!({
                "type": "subagent",
                "clientMessageId": cmid,
                "eventId": format!("subagent:{subagent_id}"),
                "revision": 1,
                "ts": ts,
                "subagent": {
                    "id": subagent_id,
                    "childSessionId": child_session_id,
                    "role": "research",
                    "title": "WS Disconnect PR Reviewer",
                    "status": "running",
                    "readOnly": true,
                    "transcriptMode": ads_state::SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                    "runtimeId": "agy",
                    "prompt": "Audit PR #808 thoroughly.",
                    "startedAt": ts,
                    "steps": [],
                    "upstreamSessionId": child_conv_id,
                    "transcriptPath": transcript_path.to_string_lossy(),
                    "backgroundAsync": true,
                    "parentUpstreamSessionId": "parent-agy-809",
                    "agyDataDirs": [acp_dir.to_string_lossy()],
                }
            }));
            context.emit(json!({
                "type": "subagent_child_event",
                "subagentId": subagent_id,
                "childSessionId": child_session_id,
                "event": {
                    "type": "user",
                    "clientMessageId": format!("subagent:{subagent_id}"),
                    "text": "Audit PR #808 thoroughly.",
                    "ts": ts,
                },
                "persistHistory": {
                    "role": "user",
                    "text": "Audit PR #808 thoroughly.",
                    "ts": ts,
                }
            }));
            context.emit(json!({
                "type": "subagent_child_event",
                "subagentId": subagent_id,
                "childSessionId": child_session_id,
                "event": {
                    "type": "in_flight",
                    "inFlight": true,
                    "clientMessageId": format!("subagent:{subagent_id}"),
                    "startedAt": ts,
                    "ts": ts,
                }
            }));

            // Parent turn completes cleanly WHILE the AGY subagent continues in the background!
            context.emit(json!({
                "type": "result",
                "ok": true,
                "clientMessageId": cmid,
                "output": "Delegated review to background subagent.",
                "assistantItems": [{ "id": format!("{cmid}-1"), "text": "Delegated review to background subagent." }],
                "outcome": "completed",
                "ts": ts + 100,
            }));
            Ok(PromptQueueRunOutcome::success())
        })
    }
}

#[tokio::test]
async fn agy_async_subagent_survives_parent_turn_syncs_transcript_and_backfills_on_detail() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let state_dir = dir.path().join("state");
    let acp_dir = state_dir
        .join("providers")
        .join("agy")
        .join("test-profile")
        .join("antigravity-acp");
    let child_conv_id = "agy-child-809";
    let logs_dir = acp_dir
        .join("brain")
        .join(child_conv_id)
        .join(".system_generated")
        .join("logs");
    std::fs::create_dir_all(&logs_dir).expect("logs dir");

    // Seed AGY conversation_summaries.db (initially RUNNING).
    let summary_conn =
        rusqlite::Connection::open(acp_dir.join("conversation_summaries.db")).expect("agy db");
    summary_conn
        .execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id text PRIMARY KEY,
                title text NOT NULL DEFAULT '',
                preview text NOT NULL DEFAULT '',
                step_count integer NOT NULL DEFAULT 0,
                last_modified_time datetime NOT NULL,
                workspace_uris text NOT NULL DEFAULT '',
                status text NOT NULL DEFAULT '',
                source text NOT NULL DEFAULT '',
                project_id text NOT NULL DEFAULT '',
                agent_name text NOT NULL DEFAULT '',
                parent_conversation_id text NOT NULL DEFAULT '',
                nesting_depth integer NOT NULL DEFAULT 0,
                battle_id text NOT NULL DEFAULT '',
                winning_conversation_id text NOT NULL DEFAULT '',
                not_fully_idle numeric NOT NULL DEFAULT false,
                killed numeric NOT NULL DEFAULT false,
                last_user_input_time datetime NOT NULL DEFAULT '',
                last_user_input_step_index integer NOT NULL DEFAULT -1,
                app_data_dir text NOT NULL DEFAULT '',
                raw_summary blob,
                group_id text NOT NULL DEFAULT ''
            );",
        )
        .expect("agy schema");
    summary_conn
        .execute(
            "INSERT INTO conversation_summaries (
                conversation_id, status, agent_name, parent_conversation_id,
                not_fully_idle, killed, step_count, last_modified_time
             ) VALUES (?1, 'CASCADE_RUN_STATUS_RUNNING', 'research', 'parent-agy-809', 0, 0, 1, '2026-12-01 04:43:18.000+00:00')",
            rusqlite::params![child_conv_id],
        )
        .expect("seed running summary");

    let transcript_path = logs_dir.join("transcript.jsonl");
    let full_path = logs_dir.join("transcript_full.jsonl");
    let step0 = json!({
        "step_index": 0,
        "type": "SYSTEM_MESSAGE",
        "status": "DONE",
        "created_at": "2026-12-01T04:43:17Z",
        "content": "The following is a <SYSTEM_MESSAGE>\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-01T04:43:17Z sender=parent-agy-809 priority=MESSAGE_PRIORITY_HIGH content=Audit PR #808 thoroughly.\n</SYSTEM_MESSAGE>"
    });
    std::fs::write(&transcript_path, format!("{step0}\n")).expect("write step0");

    let db = StateDb::open(dir.path().join("state.db")).expect("state db");
    insert_user(
        &db,
        "user-agy",
        "alice",
        &hash_password_scrypt("secret-pass"),
        1_700_000_000,
    )
    .expect("user-agy");
    let workspace_db = Arc::new(WorkspaceDb::open(dir.path().join("ws.db")).expect("ws db"));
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
    let ws_hub = Arc::new(ads_http::WebSocketHub::new(
        ads_http::WebSocketConfig::default(),
    ));

    let runner: Arc<dyn PromptQueueRunner> = Arc::new(AgyAsyncSubagentRunner {
        acp_dir: acp_dir.clone(),
        child_conv_id: child_conv_id.to_string(),
        transcript_path: transcript_path.clone(),
    });
    let origin = "https://allowed.example";
    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![workspace.clone()],
        HashSet::from([origin.to_string()]),
        workspace_db,
        workspace.clone(),
    )
    .with_workspace_state_dir(state_dir.clone())
    .with_websocket_hub(Arc::clone(&ws_hub))
    .with_prompt_queue_runner(runner);
    let router = build_router(Arc::clone(&auth), config);
    let cookie = login_cookie_for(&router, "alice", "secret-pass", origin).await;
    let (ws_url, server) = spawn_router(router.clone()).await;

    let (mut parent_ws, _) = connect_async(ws_request(
        &ws_url,
        &cookie,
        origin,
        "ads-v1, ads-session.proj-agy, ads-chat.acopilot",
    ))
    .await
    .expect("parent ws connect");
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = parent_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "prompt_queue_snapshot" {
                break;
            }
        }
    })
    .await
    .expect("welcome timeout");

    let cmid = "cm-agy-809";
    let expected_child_id = subagent_chat_session_id(cmid, "call-agy-809");
    parent_ws
        .send(Message::Text(
            json!({
                "type": "prompt",
                "client_message_id": cmid,
                "payload": { "text": "Delegate async review" }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send prompt");

    // Wait for parent turn to complete cleanly (`result`), verifying initial WS subagent frame stripped `transcriptPath`.
    let mut saw_initial_subagent = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = parent_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "subagent" {
                saw_initial_subagent = true;
                assert!(
                    parsed["subagent"].get("transcriptPath").is_none(),
                    "transcriptPath must never leak over WebSocket"
                );
                assert!(
                    parsed["subagent"].get("agyDataDirs").is_none(),
                    "agyDataDirs must never leak over WebSocket"
                );
            }
            if parsed["type"] == "result" && parsed["clientMessageId"] == cmid {
                break;
            }
        }
    })
    .await
    .expect("parent result timeout");
    assert!(saw_initial_subagent);

    // Crucial check: after parent turn completed cleanly, the AGY background_async subagent MUST still be `running`!
    {
        let conn = db.connect().expect("conn");
        let rec =
            ads_state::get_subagent_session(&conn, "user-agy", "proj-agy", &expected_child_id)
                .expect("get subagent")
                .expect("subagent row");
        assert_eq!(rec.status, "running");
        assert!(rec.background_async);
    }

    // Now simulate the AGY child doing real thinking, running a tool, sending the formal report via `send_message`, and becoming IDLE.
    let full_report = "## Review Verdict: **PASS**\n\nWebSocket lifecycle is clean and leak-free.";
    let step1 = json!({
        "step_index": 1,
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "created_at": "2026-12-01T04:43:20Z",
        "model": "gemini-4-neon-xhigh",
        "thinking": "Inspecting reconnect sequence in ws.rs.",
        "tool_calls": [{
            "name": "run_command",
            "args": { "CommandLine": "\"cargo test -p ads-http\"", "toolSummary": "\"Run HTTP tests\"" }
        }]
    });
    let step2 = json!({
        "step_index": 2,
        "type": "GENERIC",
        "status": "DONE",
        "created_at": "2026-12-01T04:43:25Z",
        "content": "Created At: ...\nCommand exited with code 0.\n\nCommand output:\ntest result: ok."
    });
    let step3_compact = json!({
        "step_index": 3,
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "created_at": "2026-12-01T04:47:57Z",
        "model": "gemini-4-neon-xhigh",
        "thinking": "truncated...",
        "tool_calls": [{ "name": "send_message", "args": { "Message": "truncated..." } }],
        "truncated_fields": ["thinking", "tool_calls"]
    });
    let step3_full = json!({
        "step_index": 3,
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "created_at": "2026-12-01T04:47:57Z",
        "model": "gemini-4-neon-xhigh",
        "thinking": "Verified all WebSocket close paths and auth boundaries.",
        "tool_calls": [{ "name": "send_message", "args": { "Message": full_report, "Recipient": "parent-agy-809" } }]
    });
    let step4 = json!({
        "step_index": 4,
        "type": "GENERIC",
        "status": "DONE",
        "created_at": "2026-12-01T04:47:58Z",
        "content": "Created At: ...\nMessage sent to \"parent-agy-809\"."
    });
    std::fs::write(
        &transcript_path,
        [&step0, &step1, &step2, &step3_compact, &step4]
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .expect("write compact transcript");
    std::fs::write(
        &full_path,
        [&step0, &step1, &step2, &step3_full, &step4]
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .expect("write full transcript");
    summary_conn
        .execute(
            "UPDATE conversation_summaries
             SET status = 'CASCADE_RUN_STATUS_IDLE', not_fully_idle = 0, step_count = 5,
                 last_modified_time = '2026-12-01 04:47:58.000+00:00'
             WHERE conversation_id = ?1",
            rusqlite::params![child_conv_id],
        )
        .expect("mark idle");

    // Background watcher should push the terminal parent `subagent` card frame automatically!
    let completed_parent_frame = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = parent_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "subagent"
                && parsed["subagent"]["childSessionId"] == expected_child_id
                && parsed["subagent"]["status"] == "completed"
            {
                return parsed;
            }
        }
        panic!("parent ws closed before background subagent completed");
    })
    .await
    .expect("background subagent completion timeout");

    assert_eq!(
        completed_parent_frame["subagent"]["modelId"],
        "gemini-4-neon-xhigh"
    );
    assert!(
        completed_parent_frame["subagent"]["summary"]
            .as_str()
            .is_some_and(|s| s.contains("Review Verdict: PASS"))
    );
    assert!(
        completed_parent_frame["subagent"]["elapsedMs"]
            .as_i64()
            .is_some_and(|ms| ms >= 280_000),
        "expected real ~4m41s duration, got {:?}",
        completed_parent_frame["subagent"]["elapsedMs"]
    );

    // Fetch GET /api/subagents/{childSessionId} and verify full real conversation + no host path leak.
    let detail_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/subagents/{expected_child_id}?sessionId=proj-agy"
                ))
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .expect("detail req"),
        )
        .await
        .expect("detail resp");
    assert_eq!(detail_resp.status(), StatusCode::OK);
    let body_bytes = axum::body::to_bytes(detail_resp.into_body(), 1024 * 1024)
        .await
        .expect("bytes");
    let detail: Value = serde_json::from_slice(&body_bytes).expect("detail json");

    assert!(
        detail["session"].get("transcriptPath").is_none(),
        "HTTP detail response must never leak host transcriptPath"
    );
    assert_eq!(detail["session"]["status"], "completed");
    assert_eq!(detail["session"]["modelId"], "gemini-4-neon-xhigh");
    assert_eq!(
        detail["session"]["transcriptMode"],
        ads_state::SUBAGENT_TRANSCRIPT_ACP_BRIDGED
    );

    let history = detail["history"].as_array().expect("history array");
    assert!(
        history
            .iter()
            .any(|h| h["role"] == "user" && h["text"] == "Audit PR #808 thoroughly.")
    );
    assert!(history.iter().any(|h| {
        h["kind"] == "thought"
            && h["text"]
                .as_str()
                .is_some_and(|t| t.contains("Verified all WebSocket close paths"))
    }));
    assert!(history.iter().any(|h| {
        h["kind"] == "command"
            && h["text"]
                .as_str()
                .is_some_and(|t| t.contains("Run HTTP tests") && t.contains("test result: ok."))
    }));
    assert!(
        history
            .iter()
            .any(|h| h["role"] == "ai" && h["text"] == full_report)
    );

    // Verify parent HistoryStore card was updated in-place to completed with final verdict & model.
    let conn = db.connect().expect("conn");
    let parent_key = ads_state::logical_history_key("user-agy", "proj-agy", "acopilot");
    let parent_history = ads_state::HistoryStore::new(
        ads_state::WEB_ACOPILOT_NAMESPACE,
        ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
        ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
    )
    .get(&conn, &parent_key)
    .expect("parent history");
    let card_row = parent_history
        .iter()
        .find(|e| e.kind.as_deref() == Some(format!("subagent:{expected_child_id}").as_str()))
        .expect("persisted parent subagent card");
    let card_json: Value = serde_json::from_str(&card_row.text).expect("card json");
    assert_eq!(card_json["status"], "completed");
    assert_eq!(card_json["modelId"], "gemini-4-neon-xhigh");

    ws_hub.cancel_subagent_watchers();
    drop(parent_ws);
    server.abort();
}

#[tokio::test]
async fn agy_subagent_http_detail_backfills_interrupted_record_after_restart() {
    let directory = tempfile::tempdir().expect("temp dir");
    let state_dir = directory.path().join("state");
    let workspace = directory.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");

    // Prepare a completed AGY child transcript + conversation_summaries.db inside the
    // host-default Antigravity CLI directory (`<host_gemini_dir>/antigravity-cli`).
    let host_gemini_dir = directory.path().join("host-gemini");
    let acp_dir = host_gemini_dir.join(ads_acp::AGY_HOST_CLI_DIR_NAME);
    let child_conv_id = "conv-restart-809";
    let logs_dir = acp_dir
        .join("brain")
        .join(child_conv_id)
        .join(".system_generated")
        .join("logs");
    std::fs::create_dir_all(&logs_dir).expect("logs dir");
    let transcript_path = logs_dir.join("transcript.jsonl");
    let full_path = logs_dir.join("transcript_full.jsonl");

    let summary_conn =
        rusqlite::Connection::open(acp_dir.join("conversation_summaries.db")).expect("summary db");
    summary_conn
        .execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                parent_conversation_id TEXT,
                agent_name TEXT,
                status TEXT,
                not_fully_idle INTEGER,
                killed INTEGER,
                step_count INTEGER,
                last_modified_time TEXT
            );",
        )
        .expect("create summary table");
    summary_conn
        .execute(
            "INSERT INTO conversation_summaries
             (conversation_id, parent_conversation_id, agent_name, status, not_fully_idle, killed, step_count, last_modified_time)
             VALUES (?1, ?2, ?3, 'CASCADE_RUN_STATUS_IDLE', 0, 0, 4, '2026-12-01 05:02:10.000+00:00')",
            rusqlite::params![child_conv_id, "parent-restart-809", "PR Reviewer"],
        )
        .expect("insert summary row");

    // Deliberately make the formal report >70 KiB to verify parent card JSON never gets corrupted
    // by HistoryStore's 64 KiB truncation limit (P1-4).
    let report = format!(
        "### Backfill Verdict: PASS\n\nRecovered full transcript cleanly after restart.\n{}",
        "details ".repeat(9_000)
    );
    let step0 = json!({
        "step_index": 0,
        "type": "SYSTEM_MESSAGE",
        "status": "DONE",
        "created_at": "2026-12-01T05:00:00Z",
        "content": "The following is a <SYSTEM_MESSAGE>\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-01T05:00:00Z sender=parent-restart-809 content=Inspect restart recovery.\n</SYSTEM_MESSAGE>"
    });
    // Second-turn follow-up message from parent (verifies unique client_message_id avoids P1-2 drop).
    let step1_followup = json!({
        "step_index": 1,
        "type": "SYSTEM_MESSAGE",
        "status": "DONE",
        "created_at": "2026-12-01T05:01:00Z",
        "content": "The following is a <SYSTEM_MESSAGE>\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-01T05:01:00Z sender=parent-restart-809 content=Also check generation-2 history key.\n</SYSTEM_MESSAGE>"
    });
    let step2_compact = json!({
        "step_index": 2,
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "created_at": "2026-12-01T05:02:05Z",
        "model": "gemini-4-neon-xhigh",
        "thinking": "truncated...",
        "tool_calls": [{ "name": "send_message", "args": { "Message": "truncated..." } }],
        "truncated_fields": ["thinking", "tool_calls"]
    });
    let step2_full = json!({
        "step_index": 2,
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "created_at": "2026-12-01T05:02:05Z",
        "model": "gemini-4-neon-xhigh",
        "thinking": "Checked interrupted subagent recovery on disk.",
        "tool_calls": [{ "name": "send_message", "args": { "Message": report, "Recipient": "parent-restart-809" } }]
    });
    let step3 = json!({
        "step_index": 3,
        "type": "GENERIC",
        "status": "DONE",
        "created_at": "2026-12-01T05:02:10Z",
        "content": "Created At: ...\nMessage sent to \"parent-restart-809\"."
    });
    std::fs::write(
        &transcript_path,
        [&step0, &step1_followup, &step2_compact, &step3]
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .expect("write compact transcript");
    std::fs::write(
        &full_path,
        [&step0, &step1_followup, &step2_full, &step3]
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .expect("write full transcript");

    let db = StateDb::open(directory.path().join("state.db")).expect("state db");
    let workspace_db =
        Arc::new(WorkspaceDb::open(directory.path().join("workspaces.db")).expect("workspaces"));
    insert_user(
        &db,
        "user-restart",
        "alice",
        &hash_password_scrypt("secret-pass"),
        1_700_000_000,
    )
    .expect("insert user");

    // Seed a subagent record on lane_generation = 2 marked failed by restart recovery with 0 ingested steps
    // and a stale restart error entry in child history.
    let child_session_id = subagent_chat_session_id("cm-restart-809", "call-restart-809");
    let parent_logical_key =
        ads_state::logical_history_key("user-restart", "proj-restart", "acopilot");
    let parent_gen2_history_key = ads_state::history_key_for_generation(&parent_logical_key, 2);
    let child_history_key =
        ads_state::logical_history_key("user-restart", "proj-restart", &child_session_id);
    let transcript_path_str = transcript_path.to_string_lossy().to_string();
    {
        let conn = db.connect().expect("conn");
        ads_state::upsert_subagent_session(
            &conn,
            &ads_state::UpsertSubagentSession {
                child_session_id: &child_session_id,
                subagent_id: "call-restart-809",
                auth_user_id: "user-restart",
                session_id: "proj-restart",
                parent_namespace: ads_state::WEB_ACOPILOT_NAMESPACE,
                parent_chat_session_id: "acopilot",
                parent_logical_history_key: &parent_logical_key,
                parent_lane_generation: 2,
                parent_client_message_id: "cm-restart-809",
                child_history_key: &child_history_key,
                role: "research",
                title: "PR Reviewer",
                prompt: "Inspect restart recovery.",
                runtime_id: Some("agy:acct-restart"),
                model_id: None,
                reasoning_effort: None,
                read_only: true,
                transcript_mode: ads_state::SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT,
                status: "failed",
                summary: Some(ads_state::SUBAGENT_RESTART_INTERRUPTED_REASON),
                output: Some(ads_state::SUBAGENT_RESTART_INTERRUPTED_REASON),
                started_at: 1_796_101_200_000,
                completed_at: Some(1_796_101_210_000),
                elapsed_ms: Some(10_000),
                revision: 2,
                updated_at: 1_796_101_210_000,
                upstream_session_id: Some(child_conv_id),
                parent_upstream_session_id: Some("parent-restart-809"),
                transcript_path: Some(&transcript_path_str),
                background_async: true,
                ingested_step_count: 0,
            },
        )
        .expect("seed interrupted subagent");
        ads_state::HistoryStore::new(
            ads_state::WEB_SUBAGENT_NAMESPACE,
            ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
            ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
        )
        .add(
            &conn,
            &child_history_key,
            ads_contract::ws::HistoryEntry {
                role: "status".to_string(),
                text: ads_state::SUBAGENT_RESTART_INTERRUPTED_REASON.to_string(),
                ts: 1_796_101_210_000,
                kind: Some("error".to_string()),
            },
        )
        .expect("seed stale restart error entry");
        ads_state::HistoryStore::new(
            ads_state::WEB_ACOPILOT_NAMESPACE,
            ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
            ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
        )
        .upsert_status_by_kind(
            &conn,
            &parent_gen2_history_key,
            &format!("subagent:{child_session_id}"),
            &json!({
                "id": "call-restart-809",
                "childSessionId": child_session_id,
                "role": "research",
                "title": "PR Reviewer",
                "status": "failed",
                "prompt": "Inspect restart recovery.",
                "startedAt": 1_796_101_200_000i64,
                "runtimeId": "agy:acct-restart",
                "readOnly": true,
                "transcriptMode": "upstream_snapshot",
                "steps": []
            })
            .to_string(),
            1_796_101_210_000,
        )
        .expect("seed parent card at generation 2");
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
    let origin = "https://allowed.example";
    let mut reg_cfg =
        ads_http::RuntimeRegistryConfig::new(db.clone(), state_dir.clone(), workspace.clone());
    reg_cfg.agy_host_gemini_dir = Some(host_gemini_dir);
    let registry = ads_http::RuntimeRegistry::new(reg_cfg);
    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![workspace.clone()],
        HashSet::from([origin.to_string()]),
        workspace_db,
        workspace.clone(),
    )
    .with_workspace_state_dir(state_dir)
    .with_runtime_registry(registry);
    let router = build_router(auth, config);
    let cookie = login_cookie_for(&router, "alice", "secret-pass", origin).await;

    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/subagents/{child_session_id}?sessionId=proj-restart"
                ))
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .expect("detail req"),
        )
        .await
        .expect("detail resp");
    assert_eq!(resp.status(), StatusCode::OK);
    let body_bytes = to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .expect("bytes");
    let detail: Value = serde_json::from_slice(&body_bytes).expect("detail json");

    assert!(detail["session"].get("transcriptPath").is_none());
    assert!(detail["session"].get("parentUpstreamSessionId").is_none());
    assert_eq!(detail["session"]["status"], "completed");
    assert_eq!(detail["session"]["modelId"], "gemini-4-neon-xhigh");
    assert_eq!(
        detail["session"]["transcriptMode"],
        ads_state::SUBAGENT_TRANSCRIPT_ACP_BRIDGED
    );
    let history = detail["history"].as_array().expect("history");
    // Multi-turn user prompts must both survive without colliding on unique client_message_id.
    assert!(
        history
            .iter()
            .any(|h| h["role"] == "user" && h["text"] == "Inspect restart recovery.")
    );
    assert!(
        history
            .iter()
            .any(|h| h["role"] == "user" && h["text"] == "Also check generation-2 history key.")
    );
    // Stale server-restart interruption notice must have been cleaned up on recovery to completed.
    assert!(
        !history
            .iter()
            .any(|h| h["kind"] == "error"
                && h["text"] == ads_state::SUBAGENT_RESTART_INTERRUPTED_REASON),
        "stale restart error row must be removed after recovery to completed"
    );
    assert!(history.iter().any(|h| {
        h["kind"] == "thought"
            && h["text"]
                .as_str()
                .is_some_and(|t| t.contains("Checked interrupted subagent recovery"))
    }));
    assert!(history.iter().any(|h| {
        h["role"] == "ai"
            && h["text"]
                .as_str()
                .is_some_and(|t| t.starts_with("### Backfill Verdict: PASS"))
    }));

    // Parent card at lane_generation = 2 must have been repaired in-place to completed with
    // valid (non-truncated) JSON even though the formal report exceeded 64 KiB!
    let conn = db.connect().expect("conn");
    let parent_history_store = ads_state::HistoryStore::new(
        ads_state::WEB_ACOPILOT_NAMESPACE,
        ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
        ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
    );
    assert!(
        parent_history_store
            .get(&conn, &parent_logical_key)
            .expect("gen 1 history")
            .is_empty(),
        "generation-2 parent snapshot must NOT write into generation-1 history key"
    );
    let parent_history = parent_history_store
        .get(&conn, &parent_gen2_history_key)
        .expect("gen 2 parent history");
    let card_row = parent_history
        .iter()
        .find(|e| e.kind.as_deref() == Some(format!("subagent:{child_session_id}").as_str()))
        .expect("parent card row at generation 2");
    let card_json: Value = serde_json::from_str(&card_row.text)
        .expect("parent card JSON must remain valid and under HistoryStore 64 KiB cap");
    assert_eq!(card_json["status"], "completed");
    assert_eq!(card_json["modelId"], "gemini-4-neon-xhigh");
    assert!(
        card_json["summary"]
            .as_str()
            .is_some_and(|s| s.contains("Backfill Verdict: PASS"))
    );
}

struct ParentCancelBgSubagentsRunner {
    db: StateDb,
    aborted: bool,
    outcome: &'static str,
    error_code: &'static str,
}

impl PromptQueueRunner for ParentCancelBgSubagentsRunner {
    fn run_lane_turn<'a>(
        &'a self,
        entry: LaneTurn,
        context: PromptRunContext,
    ) -> PromptQueueFuture<'a, StateResult<PromptQueueRunOutcome>> {
        let db = self.db.clone();
        let aborted = self.aborted;
        let outcome = self.outcome;
        let error_code = self.error_code;
        Box::pin(async move {
            let ts = ads_contract::time::now_unix_millis();
            let cmid = entry.client_message_id.clone();
            let done_sub_id = "call-bg-done";
            let run_sub_id = "call-bg-still-running";
            let done_child_id = subagent_chat_session_id(&cmid, done_sub_id);
            let run_child_id = subagent_chat_session_id(&cmid, run_sub_id);

            // Spawn both background_async subagents (seed a preview step on the running child).
            for (sub_id, child_id, title, steps) in [
                (
                    done_sub_id,
                    done_child_id.as_str(),
                    "Completed Reviewer",
                    json!([]),
                ),
                (
                    run_sub_id,
                    run_child_id.as_str(),
                    "Running Reviewer",
                    json!([{ "id": "step-1", "kind": "tool", "title": "Inspecting diff", "status": "completed" }]),
                ),
            ] {
                context.emit(json!({
                    "type": "subagent",
                    "clientMessageId": cmid,
                    "eventId": format!("subagent:{sub_id}"),
                    "revision": 1,
                    "ts": ts,
                    "subagent": {
                        "id": sub_id,
                        "childSessionId": child_id,
                        "role": "research",
                        "title": title,
                        "status": "running",
                        "readOnly": true,
                        "transcriptMode": ads_state::SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                        "runtimeId": "agy",
                        "prompt": format!("Task for {title}"),
                        "startedAt": ts,
                        "steps": steps,
                        "backgroundAsync": true,
                    }
                }));
            }

            // Simulate background transcript watcher completing the first child in SQLite before parent terminates.
            {
                let conn = db.connect()?;
                ads_state::update_synced_subagent_session(
                    &conn,
                    &ads_state::UpdateSyncedSubagentSession {
                        auth_user_id: &entry.auth_user_id,
                        session_id: &entry.session_id,
                        child_session_id: &done_child_id,
                        model_id: Some("gemini-4"),
                        reasoning_effort: None,
                        transcript_mode: ads_state::SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                        status: "completed",
                        summary: Some("Clean review passed."),
                        output: Some("Clean review passed."),
                        started_at: ts,
                        completed_at: Some(ts + 500),
                        elapsed_ms: Some(500),
                        upstream_session_id: Some(&format!("conv-bg-done-{cmid}")),
                        parent_upstream_session_id: None,
                        transcript_path: None,
                        ingested_step_count: 4,
                        updated_at: ts + 500,
                        clear_restart_error_summary: false,
                    },
                )?;
            }

            // Simulate a late/stale synthetic terminal cancel child event aimed at the already-completed child.
            context.emit(json!({
                "type": "subagent_child_event",
                "subagentId": done_sub_id,
                "childSessionId": done_child_id,
                "event": {
                    "type": "error",
                    "clientMessageId": format!("subagent:{done_sub_id}"),
                    "message": "Subagent cancelled.",
                    "aborted": true,
                    "outcome": "stopped",
                    "ts": ts + 900,
                    "errorInfo": {
                        "code": "turn_cancelled",
                        "retryable": false,
                        "needsReset": false,
                    }
                },
                "persistHistory": {
                    "role": "status",
                    "text": "Subagent cancelled.",
                    "ts": ts + 900,
                    "kind": "error",
                }
            }));

            // Parent turn terminates with either cancellation or terminal error (`acp_timeout`).
            context.emit(json!({
                "type": "error",
                "clientMessageId": cmid,
                "message": if aborted { "已中断，输出可能不完整" } else { "ACP agent timed out" },
                "aborted": aborted,
                "outcome": outcome,
                "ts": ts + 1_000,
                "errorInfo": {
                    "code": error_code,
                    "retryable": false,
                    "needsReset": false,
                }
            }));
            Ok(PromptQueueRunOutcome::failure(outcome))
        })
    }
}

#[tokio::test]
async fn parent_turn_cancel_preserves_completed_background_async_subagent_and_cancels_running_one()
{
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");
    insert_user(
        &db,
        "user-814",
        "alice",
        &hash_password_scrypt("secret-pass"),
        1_700_000_000,
    )
    .expect("user-814");
    let workspace_db = Arc::new(WorkspaceDb::open(dir.path().join("ws.db")).expect("ws db"));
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
    let origin = "https://allowed.example";
    let runner: Arc<dyn PromptQueueRunner> = Arc::new(ParentCancelBgSubagentsRunner {
        db: db.clone(),
        aborted: true,
        outcome: "stopped",
        error_code: "turn_cancelled",
    });
    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![workspace.clone()],
        HashSet::from([origin.to_string()]),
        workspace_db,
        workspace.clone(),
    )
    .with_prompt_queue_runner(runner);
    let router = build_router(auth, config);
    let cookie = login_cookie_for(&router, "alice", "secret-pass", origin).await;
    let (ws_url, server) = spawn_router(router.clone()).await;

    let (mut parent_ws, _) = connect_async(ws_request(
        &ws_url,
        &cookie,
        origin,
        "ads-v1, ads-session.proj-814, ads-chat.acopilot",
    ))
    .await
    .expect("parent ws connect");
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = parent_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "prompt_queue_snapshot" {
                break;
            }
        }
    })
    .await
    .expect("welcome timeout");

    let cmid = "cm-parent-cancel-814";
    parent_ws
        .send(Message::Text(
            json!({
                "type": "prompt",
                "client_message_id": cmid,
                "payload": { "text": "Run two background subagents then stop" }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send prompt");

    let mut saw_running_cancelled_card = false;
    let mut saw_done_cancelled_card = false;
    let done_child_id = subagent_chat_session_id(cmid, "call-bg-done");
    let run_child_id = subagent_chat_session_id(cmid, "call-bg-still-running");
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = parent_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "subagent" && parsed["subagent"]["status"] == "cancelled" {
                if parsed["subagent"]["childSessionId"] == run_child_id {
                    saw_running_cancelled_card = true;
                }
                if parsed["subagent"]["childSessionId"] == done_child_id {
                    saw_done_cancelled_card = true;
                }
            }
            if parsed["type"] == "error" && parsed["clientMessageId"] == cmid {
                break;
            }
        }
    })
    .await
    .expect("parent error timeout");
    assert!(
        saw_running_cancelled_card,
        "parent WS must receive cancelled card update for still-running background subagent"
    );
    assert!(
        !saw_done_cancelled_card,
        "parent WS must NOT receive cancelled card update for already-completed background subagent"
    );

    let done_child_key = ads_state::logical_history_key("user-814", "proj-814", &done_child_id);
    let run_child_key = ads_state::logical_history_key("user-814", "proj-814", &run_child_id);
    let parent_key = ads_state::logical_history_key("user-814", "proj-814", "acopilot");

    let conn = db.connect().expect("conn");
    let done_row = ads_state::get_subagent_session(&conn, "user-814", "proj-814", &done_child_id)
        .expect("query done")
        .expect("done row");
    assert_eq!(done_row.status, "completed");
    assert_eq!(done_row.summary.as_deref(), Some("Clean review passed."));

    let child_history = ads_state::HistoryStore::new(
        ads_state::WEB_SUBAGENT_NAMESPACE,
        ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
        ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
    );
    let done_history = child_history
        .get(&conn, &done_child_key)
        .expect("done hist");
    assert!(
        !done_history
            .iter()
            .any(|h| h.kind.as_deref() == Some("error")),
        "already-completed background_async child must NOT get synthetic cancel error in history: {done_history:?}"
    );
    let sync = ads_state::SyncEventStore::default();
    let done_sync = sync
        .read_after(
            &conn,
            ads_state::WEB_SUBAGENT_NAMESPACE,
            &done_child_key,
            None,
            Some(50),
        )
        .expect("done sync");
    assert!(
        !done_sync.events.iter().any(|e| e.event_type == "error"),
        "already-completed background_async child must NOT get synthetic cancel error in sync_events"
    );

    // Genuinely still-running background_async child MUST be cancelled and persisted cleanly.
    let run_row = ads_state::get_subagent_session(&conn, "user-814", "proj-814", &run_child_id)
        .expect("query run")
        .expect("run row");
    assert_eq!(run_row.status, "cancelled");
    let run_history = child_history.get(&conn, &run_child_key).expect("run hist");
    assert_eq!(
        run_history
            .iter()
            .filter(|h| h.kind.as_deref() == Some("error"))
            .count(),
        1,
        "running child must have exactly one persisted cancel error row: {run_history:?}"
    );
    let run_sync = sync
        .read_after(
            &conn,
            ads_state::WEB_SUBAGENT_NAMESPACE,
            &run_child_key,
            None,
            Some(50),
        )
        .expect("run sync");
    assert!(
        run_sync.events.iter().any(|e| e.event_type == "error"),
        "cancelled running child must persist error frame into sync_events"
    );

    let parent_history = ads_state::HistoryStore::new(
        ads_state::WEB_ACOPILOT_NAMESPACE,
        ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
        ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
    )
    .get(&conn, &parent_key)
    .expect("parent hist");
    let run_card_row = parent_history
        .iter()
        .find(|e| e.kind.as_deref() == Some(format!("subagent:{run_child_id}").as_str()))
        .expect("running child card row in parent history");
    let run_card: Value = serde_json::from_str(&run_card_row.text).expect("parse card");
    assert_eq!(run_card["status"], "cancelled");
    assert_eq!(
        run_card["steps"].as_array().map(Vec::len),
        Some(1),
        "finalizing a running subagent must preserve existing preview steps: {run_card:?}"
    );

    drop(parent_ws);
    server.abort();
}

#[tokio::test]
async fn parent_turn_timeout_or_error_fails_running_background_async_subagent_without_touching_completed_one()
 {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");
    insert_user(
        &db,
        "user-814-err",
        "alice",
        &hash_password_scrypt("secret-pass"),
        1_700_000_000,
    )
    .expect("user-814-err");
    let workspace_db = Arc::new(WorkspaceDb::open(dir.path().join("ws.db")).expect("ws db"));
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
    let origin = "https://allowed.example";
    let runner: Arc<dyn PromptQueueRunner> = Arc::new(ParentCancelBgSubagentsRunner {
        db: db.clone(),
        aborted: false,
        outcome: "failed",
        error_code: "acp_timeout",
    });
    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![workspace.clone()],
        HashSet::from([origin.to_string()]),
        workspace_db,
        workspace.clone(),
    )
    .with_prompt_queue_runner(runner);
    let router = build_router(auth, config);
    let cookie = login_cookie_for(&router, "alice", "secret-pass", origin).await;
    let (ws_url, server) = spawn_router(router.clone()).await;

    let (mut parent_ws, _) = connect_async(ws_request(
        &ws_url,
        &cookie,
        origin,
        "ads-v1, ads-session.proj-814-err, ads-chat.acopilot",
    ))
    .await
    .expect("parent ws connect");
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = parent_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "prompt_queue_snapshot" {
                break;
            }
        }
    })
    .await
    .expect("welcome timeout");

    let cmid = "cm-parent-timeout-814";
    parent_ws
        .send(Message::Text(
            json!({
                "type": "prompt",
                "client_message_id": cmid,
                "payload": { "text": "Run two background subagents then time out" }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send prompt");

    let done_child_id = subagent_chat_session_id(cmid, "call-bg-done");
    let run_child_id = subagent_chat_session_id(cmid, "call-bg-still-running");
    let mut saw_running_failed_card = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = parent_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "subagent"
                && parsed["subagent"]["childSessionId"] == run_child_id
                && parsed["subagent"]["status"] == "failed"
            {
                saw_running_failed_card = true;
            }
            if parsed["type"] == "error" && parsed["clientMessageId"] == cmid {
                break;
            }
        }
    })
    .await
    .expect("parent error timeout");
    assert!(
        saw_running_failed_card,
        "parent WS must receive failed card update for running background subagent on acp_timeout"
    );

    let conn = db.connect().expect("conn");
    let done_row =
        ads_state::get_subagent_session(&conn, "user-814-err", "proj-814-err", &done_child_id)
            .expect("query done")
            .expect("done row");
    assert_eq!(done_row.status, "completed");

    let run_row =
        ads_state::get_subagent_session(&conn, "user-814-err", "proj-814-err", &run_child_id)
            .expect("query run")
            .expect("run row");
    assert_eq!(
        run_row.status, "failed",
        "running background_async child must be finalized as failed when parent turn times out"
    );

    drop(parent_ws);
    server.abort();
}
