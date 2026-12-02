use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use ads_auth::{AuthConfig, AuthService, hash_password_scrypt};
use ads_http::{
    CookieSecureMode, OUTBOUND_QUEUE_OVERFLOW_CLOSE_CODE, RouterConfig, WebSocketConfig,
    WebSocketHub, build_router,
};
use ads_runtime::{
    LaneTurn, PromptQueueFuture, PromptQueueRunOutcome, PromptQueueRunner, PromptRunContext,
};
use ads_state::{StateDb, StateResult, WorkspaceDb, insert_user};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tower::ServiceExt;

fn test_app_with_hub(
    allowed_origins: &[&str],
    hub: Option<Arc<WebSocketHub>>,
) -> (Router, TempDir) {
    let directory = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(directory.path().join("state.db")).expect("state db");
    insert_user(
        &db,
        "user-1",
        "admin",
        &hash_password_scrypt("secret"),
        1_700_000_000,
    )
    .expect("user");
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
    let origins = allowed_origins
        .iter()
        .map(|origin| origin.to_string())
        .collect::<HashSet<_>>();
    let mut config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![],
        origins,
        workspace_db,
        workspace,
    )
    .with_workspace_state_dir(directory.path().join("state"));
    if let Some(hub) = hub {
        config = config.with_websocket_hub(hub);
    }
    (build_router(auth, config), directory)
}

fn test_app(allowed_origins: &[&str]) -> (Router, TempDir) {
    test_app_with_hub(allowed_origins, None)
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
        .expect("cookie value")
        .split(';')
        .next()
        .expect("cookie pair")
        .to_string()
}

fn websocket_request_with_headers(
    url: &str,
    cookie: Option<&str>,
    authorization: Option<&str>,
    origin: Option<&str>,
    protocol: Option<&str>,
) -> Request<()> {
    let host = url
        .strip_prefix("ws://")
        .and_then(|value| value.split('/').next())
        .expect("websocket host");
    let mut builder = Request::builder()
        .method("GET")
        .uri(url)
        .header(header::HOST, host)
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==");
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    if let Some(authorization) = authorization {
        builder = builder.header(header::AUTHORIZATION, authorization);
    }
    if let Some(origin) = origin {
        builder = builder.header(header::ORIGIN, origin);
    }
    if let Some(protocol) = protocol {
        builder = builder.header(header::SEC_WEBSOCKET_PROTOCOL, protocol);
    }
    builder.body(()).expect("websocket request")
}

fn websocket_request(url: &str, cookie: Option<&str>, origin: Option<&str>) -> Request<()> {
    websocket_request_with_headers(url, cookie, None, origin, None)
}

fn websocket_request_with_protocol(
    url: &str,
    cookie: Option<&str>,
    origin: Option<&str>,
    protocol: &str,
) -> Request<()> {
    websocket_request_with_headers(url, cookie, None, origin, Some(protocol))
}

async fn spawn_router(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("listener");
    let address = listener.local_addr().expect("listener address");
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.expect("server");
    });
    (format!("ws://{address}/ws"), task)
}

#[tokio::test]
async fn websocket_rejects_missing_credentials_before_upgrade() {
    let (router, _directory) = test_app(&[]);
    let (url, server) = spawn_router(router).await;
    let result = connect_async(websocket_request(&url, None, None)).await;
    server.abort();
    match result {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        other => panic!("expected HTTP 401, got {other:?}"),
    }
}

#[tokio::test]
async fn websocket_rejects_disallowed_browser_origin_before_upgrade() {
    let (router, _directory) = test_app(&["https://allowed.example"]);
    let cookie = login_cookie(&router, "https://allowed.example").await;
    let (url, server) = spawn_router(router).await;
    let result = connect_async(websocket_request(
        &url,
        Some(&cookie),
        Some("https://evil.example"),
    ))
    .await;
    server.abort();
    match result {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        other => panic!("expected HTTP 403, got {other:?}"),
    }
}

#[tokio::test]
async fn websocket_authenticates_and_completes_bootstrap_after_upgrade() {
    let (router, _directory) = test_app(&["https://allowed.example"]);
    let cookie = login_cookie(&router, "https://allowed.example").await;
    let (url, server) = spawn_router(router).await;
    let (mut socket, _) = connect_async(websocket_request(
        &url,
        Some(&cookie),
        Some("https://allowed.example"),
    ))
    .await
    .expect("websocket upgrade");
    let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await
        .expect("bootstrap timeout")
        .expect("bootstrap frame")
        .expect("websocket frame");
    assert!(message.is_text());
    let welcome: serde_json::Value =
        serde_json::from_str(message.to_text().expect("text frame")).expect("welcome json");
    assert_eq!(welcome["type"], "welcome");
    let server_now_ms = welcome["serverNowMs"]
        .as_i64()
        .expect("welcome serverNowMs");
    let local_now_ms = ads_contract::time::now_unix_millis();
    assert!(
        (local_now_ms - server_now_ms).abs() < 30_000,
        "welcome serverNowMs should be close to current server clock: {server_now_ms} vs {local_now_ms}"
    );
    drop(socket);
    server.abort();
}

#[tokio::test]
async fn websocket_rejects_invalid_session_cookie_before_upgrade() {
    let (router, _directory) = test_app(&[]);
    let (url, server) = spawn_router(router).await;
    let result = connect_async(websocket_request(
        &url,
        Some("ads_session=invalid-token"),
        None,
    ))
    .await;
    server.abort();
    match result {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        other => panic!("expected HTTP 401, got {other:?}"),
    }
}

#[tokio::test]
async fn websocket_disconnects_slow_consumer_with_4429_on_bounded_queue_overflow() {
    let hub = Arc::new(WebSocketHub::new(WebSocketConfig {
        outbound_queue_capacity: 2,
        ping_interval_ms: 0,
        ..WebSocketConfig::default()
    }));
    let (router, _directory) =
        test_app_with_hub(&["https://allowed.example"], Some(Arc::clone(&hub)));
    let cookie = login_cookie(&router, "https://allowed.example").await;
    let (url, server) = spawn_router(router).await;
    let (mut socket, _) = connect_async(websocket_request(
        &url,
        Some(&cookie),
        Some("https://allowed.example"),
    ))
    .await
    .expect("websocket upgrade");

    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("bootstrap frame timeout")
            .expect("bootstrap stream")
            .expect("bootstrap message");
        let text = frame.into_text().expect("bootstrap text frame");
        let parsed: Value = serde_json::from_str(&text).expect("bootstrap json");
        if parsed.get("type").and_then(Value::as_str) == Some("prompt_queue_snapshot") {
            break;
        }
    }

    for seq in 1..=5 {
        hub.broadcast_task_terminal(&json!({ "taskId": format!("slow-task-{seq}") }));
    }

    assert_eq!(hub.metrics().snapshot().outbound_queue_overflows, 3);
    assert_eq!(hub.metrics().snapshot().slow_client_disconnects, 1);

    let close_frame = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(item) = socket.next().await {
            if let Message::Close(frame) = item.expect("ws item") {
                return frame;
            }
        }
        None
    })
    .await
    .expect("overflow close timeout")
    .expect("overflow close frame");
    assert_eq!(
        u16::from(close_frame.code),
        OUTBOUND_QUEUE_OVERFLOW_CLOSE_CODE
    );
    assert_eq!(close_frame.reason, "outbound queue overflow");

    let disconnected = tokio::time::timeout(Duration::from_secs(2), async {
        while hub.has_open_web_client("user-1") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        disconnected.is_ok(),
        "slow connection slot was not released"
    );

    server.abort();
}

struct GatedResultRunner {
    result_emitted: Arc<tokio::sync::Notify>,
    allow_return: Arc<tokio::sync::Notify>,
}

impl PromptQueueRunner for GatedResultRunner {
    fn run_lane_turn<'a>(
        &'a self,
        entry: LaneTurn,
        context: PromptRunContext,
    ) -> PromptQueueFuture<'a, StateResult<PromptQueueRunOutcome>> {
        let result_emitted = Arc::clone(&self.result_emitted);
        let allow_return = Arc::clone(&self.allow_return);
        Box::pin(async move {
            let started_at = entry
                .started_at
                .unwrap_or_else(ads_contract::time::now_unix_millis);
            context.emit(json!({
                "type": "in_flight",
                "inFlight": true,
                "clientMessageId": entry.client_message_id,
                "startedAt": started_at,
            }));
            context.emit(json!({
                "type": "result",
                "ok": true,
                "clientMessageId": entry.client_message_id,
                "output": "Gated ACP reply complete",
                "outcome": "completed",
                "startedAt": started_at,
                "completedAt": started_at + 100,
                "elapsedMs": 100,
                "ts": started_at + 100,
            }));
            // Pause between emitting `result` and returning to `PromptQueueService::drain_lane`
            // (which marks the queue row completed, removes `active_entries`, and emits `prompt_queue`).
            result_emitted.notify_one();
            allow_return.notified().await;
            Ok(PromptQueueRunOutcome::success())
        })
    }

    fn abort_lane_turn(&self, _entry: &LaneTurn) {}
}

#[tokio::test]
async fn websocket_live_result_carries_seq_and_reconnect_during_completion_receives_terminal_queue_update()
 {
    let directory = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(directory.path().join("state.db")).expect("state db");
    insert_user(
        &db,
        "user-1",
        "admin",
        &hash_password_scrypt("secret"),
        1_700_000_000,
    )
    .expect("user");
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
    let origins = HashSet::from(["https://allowed.example".to_string()]);
    let result_emitted = Arc::new(tokio::sync::Notify::new());
    let allow_return = Arc::new(tokio::sync::Notify::new());
    let runner = Arc::new(GatedResultRunner {
        result_emitted: Arc::clone(&result_emitted),
        allow_return: Arc::clone(&allow_return),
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
    let cookie = login_cookie(&router, "https://allowed.example").await;
    let (url, server) = spawn_router(router).await;

    let protocol = "ads-v1, ads-session.race-796, ads-chat.main";

    // 1. Connect initial socket and drain bootstrap frames.
    let (mut first_ws, _) = connect_async(websocket_request_with_protocol(
        &url,
        Some(&cookie),
        Some("https://allowed.example"),
        protocol,
    ))
    .await
    .expect("first ws");
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), first_ws.next())
            .await
            .expect("bootstrap timeout")
            .expect("frame")
            .expect("ok");
        let parsed: Value = serde_json::from_str(frame.to_text().expect("text")).expect("json");
        if parsed["type"] == "prompt_queue_snapshot" {
            break;
        }
    }

    // 2. Submit a prompt and observe live `in_flight` and `result` carrying monotonic `seq`.
    first_ws
        .send(Message::Text(
            json!({
                "type": "prompt",
                "client_message_id": "cm-race-796",
                "payload": { "text": "hello race" },
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send prompt");

    let mut live_in_flight_seq = None;
    let mut live_result_seq = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while live_result_seq.is_none() {
            if let Some(Ok(Message::Text(text))) = first_ws.next().await {
                let parsed: Value = serde_json::from_str(&text).expect("json");
                if parsed["type"] == "in_flight" && parsed["inFlight"] == true {
                    live_in_flight_seq = parsed["seq"].as_i64();
                } else if parsed["type"] == "result" && parsed["clientMessageId"] == "cm-race-796" {
                    live_result_seq = parsed["seq"].as_i64();
                }
            }
        }
    })
    .await
    .expect("live result frame timeout");

    let in_flight_seq = live_in_flight_seq.expect("live in_flight must carry seq");
    let result_seq = live_result_seq.expect("live result must carry seq");
    assert!(
        result_seq > in_flight_seq,
        "expected result seq ({result_seq}) > in_flight seq ({in_flight_seq})"
    );

    // 3. Wait until the runner has reached the post-`result` barrier (BEFORE `drain_lane` marks
    // the queue row completed), then open a reconnecting socket on the same session.
    tokio::time::timeout(Duration::from_secs(5), result_emitted.notified())
        .await
        .expect("runner barrier timeout");
    let (mut reconnect_ws, _) = connect_async(websocket_request_with_protocol(
        &url,
        Some(&cookie),
        Some("https://allowed.example"),
        protocol,
    ))
    .await
    .expect("reconnect ws");

    let mut reconnect_welcome = None;
    let mut reconnect_snapshot = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = reconnect_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "welcome" {
                reconnect_welcome = Some(parsed);
            } else if parsed["type"] == "prompt_queue_snapshot" {
                reconnect_snapshot = Some(parsed);
                break;
            }
        }
    })
    .await
    .expect("reconnect bootstrap timeout");

    let welcome = reconnect_welcome.expect("reconnect welcome");
    assert_eq!(welcome["inFlight"], true);
    let latest_seq = welcome["latestSeq"].as_i64().expect("welcome latestSeq");
    assert!(
        latest_seq >= result_seq,
        "bootstrap latestSeq ({latest_seq}) should cover already-persisted result ({result_seq})"
    );
    let snapshot_entries = reconnect_snapshot.expect("reconnect prompt_queue_snapshot")["entries"]
        .as_array()
        .expect("reconnect entries array")
        .clone();
    assert!(
        snapshot_entries
            .iter()
            .any(|entry| entry["clientMessageId"] == "cm-race-796" && entry["status"] == "running"),
        "expected reconnect prompt_queue_snapshot to contain running cm-race-796, got {snapshot_entries:?}"
    );

    // 4. Release the runner so `drain_lane` completes the prompt and broadcasts `prompt_queue(completed)`.
    allow_return.notify_one();

    let terminal_queue_frame = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = reconnect_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "prompt_queue"
                && parsed["entry"]["clientMessageId"] == "cm-race-796"
                && parsed["entry"]["status"] == "completed"
            {
                return parsed;
            }
        }
        panic!("reconnect socket closed before terminal prompt_queue arrived");
    })
    .await
    .expect("terminal prompt_queue timeout");

    let queue_seq = terminal_queue_frame["seq"]
        .as_i64()
        .expect("terminal prompt_queue seq");
    assert!(
        queue_seq > latest_seq,
        "terminal prompt_queue seq ({queue_seq}) should advance past bootstrap latestSeq ({latest_seq})"
    );

    // 5. A subsequent connection after completion must see `welcome.inFlight == false` and an empty queue snapshot.
    let (mut post_ws, _) = connect_async(websocket_request_with_protocol(
        &url,
        Some(&cookie),
        Some("https://allowed.example"),
        protocol,
    ))
    .await
    .expect("post-completion ws");
    let mut post_welcome = None;
    let mut post_snapshot = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = post_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "welcome" {
                post_welcome = Some(parsed);
            } else if parsed["type"] == "prompt_queue_snapshot" {
                post_snapshot = Some(parsed);
                break;
            }
        }
    })
    .await
    .expect("post-completion bootstrap timeout");

    assert_eq!(post_welcome.expect("post welcome")["inFlight"], false);
    assert_eq!(
        post_snapshot.expect("post snapshot")["entries"]
            .as_array()
            .expect("entries array")
            .len(),
        0
    );

    drop(first_ws);
    drop(reconnect_ws);
    drop(post_ws);
    server.abort();
}

#[tokio::test]
async fn multiplexed_acopilot_clear_history_resets_in_band_without_closing_socket() {
    let (app, _dir) = test_app(&["https://allowed.example"]);
    let cookie = login_cookie(&app, "https://allowed.example").await;
    let (url, server) = spawn_router(app).await;

    let (mut ws, _) = connect_async(websocket_request_with_protocol(
        &url,
        Some(&cookie),
        Some("https://allowed.example"),
        "ads-v1, ads-session.default, ads-chat.main, ads-chat.acopilot",
    ))
    .await
    .expect("multiplexed ws");

    let mut initial_acopilot_welcome = None;
    let mut initial_main_welcome = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "welcome" {
                if parsed["lane"] == "acopilot" {
                    initial_acopilot_welcome = Some(parsed);
                } else if parsed["lane"] == "actions" {
                    initial_main_welcome = Some(parsed);
                }
                if initial_acopilot_welcome.is_some() && initial_main_welcome.is_some() {
                    break;
                }
            }
        }
    })
    .await
    .expect("initial multiplexed welcome timeout");

    let init_welcome = initial_acopilot_welcome.expect("initial acopilot welcome");
    assert_eq!(init_welcome["laneGeneration"], 1);
    assert!(
        init_welcome["workspace"].get("branch").is_some(),
        "initial connect should include full workspace git state"
    );

    ws.send(Message::Text(
        json!({
            "type": "clear_history",
            "lane": "acopilot",
            "chatSessionId": "acopilot",
            "payload": {
                "scope": "lane",
                "sourceChatSessionId": "acopilot",
                "mode": "new_session"
            }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send clear_history");

    let mut session_reset = None;
    let mut reset_welcome = None;
    let mut clear_result = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["lane"] != "acopilot" {
                continue;
            }
            match parsed["type"].as_str() {
                Some("session_reset") => session_reset = Some(parsed),
                Some("welcome") => reset_welcome = Some(parsed),
                Some("result") if parsed["kind"] == "clear_history" => {
                    clear_result = Some(parsed);
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("in-band clear_history frames timeout");

    let reset_frame = session_reset.expect("session_reset frame");
    assert_eq!(reset_frame["scope"], "lane");
    assert_eq!(reset_frame["sourceChatSessionId"], "acopilot");
    assert_eq!(reset_frame["laneGeneration"], 2);

    let post_welcome = reset_welcome.expect("reset welcome frame");
    assert_eq!(post_welcome["laneGeneration"], 2);
    assert_eq!(post_welcome["historyMode"], "snapshot");
    assert_eq!(post_welcome["bootstrapHistory"], false);
    assert!(
        post_welcome["workspace"]
            .get("path")
            .and_then(Value::as_str)
            .is_some(),
        "reset welcome should keep workspace path"
    );
    assert!(
        post_welcome["workspace"].get("branch").is_none(),
        "in-band reset bootstrap should skip synchronous git probes"
    );

    let result_frame = clear_result.expect("clear_history result frame");
    assert_eq!(result_frame["ok"], true);

    // Subsequent frames must continue working on the exact same physical socket.
    ws.send(Message::Text(
        json!({ "type": "ping", "payload": { "ts": 1 } })
            .to_string()
            .into(),
    ))
    .await
    .expect("send ping");
    let pong = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "pong" {
                return parsed;
            }
        }
        panic!("socket closed before pong after clear_history");
    })
    .await
    .expect("pong timeout");
    assert_eq!(pong["type"], "pong");

    drop(ws);
    server.abort();
}
