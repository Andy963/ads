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
    assert_eq!(running_card["subagent"]["childSessionId"], expected_child_id);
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
    assert!(
        history_items
            .iter()
            .any(|item| item["kind"] == "thought"
                && item["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("subagent_sessions schema")))
    );
    assert!(
        history_items
            .iter()
            .any(|item| item["kind"] == "command"
                && item["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("line 1: use ads_state::WEB_SUBAGENT_NAMESPACE;")))
    );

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
    assert!(final_history.iter().any(|item| item["kind"] == "file_change"));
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
