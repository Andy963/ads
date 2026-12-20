use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ads_auth::{AuthConfig, AuthService, hash_password_scrypt};
use ads_http::{
    CookieSecureMode, OUTBOUND_QUEUE_OVERFLOW_CLOSE_CODE, RouterConfig, WebSocketConfig,
    WebSocketHub, build_router,
};
use ads_runtime::{
    LaneTurn, PromptQueueDeferredResume, PromptQueueFuture, PromptQueueRunOutcome,
    PromptQueueRunner, PromptRunContext,
};
use ads_state::{
    StateDb, StateResult, WorkspaceDb, initialize_model_services, insert_user, list_service_models,
};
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

struct QuotaPauseRunner {
    executed_payloads: Mutex<Vec<(String, serde_json::Map<String, Value>)>>,
    aborted_count: AtomicUsize,
}

impl QuotaPauseRunner {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            executed_payloads: Mutex::new(Vec::new()),
            aborted_count: AtomicUsize::new(0),
        })
    }
}

impl PromptQueueRunner for QuotaPauseRunner {
    fn run_lane_turn<'a>(
        &'a self,
        entry: LaneTurn,
        context: PromptRunContext,
    ) -> PromptQueueFuture<'a, StateResult<PromptQueueRunOutcome>> {
        Box::pin(async move {
            let started_at = entry
                .started_at
                .unwrap_or_else(ads_contract::time::now_unix_millis);
            self.executed_payloads
                .lock()
                .expect("executed payloads")
                .push((entry.client_message_id.clone(), entry.payload.clone()));
            let text = entry
                .payload
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("");
            if text.contains("TRIGGER_QUOTA") {
                let not_before_ms = ads_contract::time::now_unix_millis() + 60_000;
                context.emit(json!({
                    "type": "result",
                    "ok": true,
                    "clientMessageId": entry.client_message_id,
                    "output": "Partial progress saved.",
                    "outcome": "completed",
                    "quotaPaused": true,
                    "quotaResetAtMs": not_before_ms - 5_000,
                    "resumeAtMs": not_before_ms,
                    "resumeMode": "continue_session",
                    "resumeAttempt": 1,
                    "maxResumeAttempts": 2,
                    "quotaResetNotice": "⚠ Individual quota reached. Resets in 1m.",
                    "startedAt": started_at,
                    "completedAt": started_at + 10,
                    "elapsedMs": 10,
                    "ts": started_at + 10,
                }));
                let mut payload = serde_json::Map::new();
                payload.insert(
                    "text".to_string(),
                    Value::String("Resume from current workspace state.".to_string()),
                );
                payload.insert(
                    "historyDisplayText".to_string(),
                    Value::String("Auto-resumed after Antigravity quota reset".to_string()),
                );
                payload.insert(
                    "resumeOrigin".to_string(),
                    Value::String("quota_reset".to_string()),
                );
                payload.insert(
                    "resumeMode".to_string(),
                    Value::String("continue_session".to_string()),
                );
                payload.insert("resumeAttempt".to_string(), json!(1));
                payload.insert("maxResumeAttempts".to_string(), json!(2));
                payload.insert("scheduledForMs".to_string(), json!(not_before_ms));
                payload.insert(
                    "quotaResetNotice".to_string(),
                    Value::String("⚠ Individual quota reached. Resets in 1m.".to_string()),
                );
                return Ok(PromptQueueRunOutcome::deferred_resume(
                    PromptQueueDeferredResume {
                        not_before_ms,
                        payload,
                        reason: "agy_quota_exhausted".to_string(),
                        resume_attempt: 1,
                    },
                ));
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
            context.emit(json!({
                "type": "result",
                "ok": true,
                "clientMessageId": entry.client_message_id,
                "output": "Resumed ok",
                "outcome": "completed",
                "startedAt": started_at,
                "completedAt": started_at + 30,
                "elapsedMs": 30,
                "ts": started_at + 30,
            }));
            Ok(PromptQueueRunOutcome::success())
        })
    }

    fn abort_lane_turn(&self, _entry: &LaneTurn) {
        self.aborted_count.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn websocket_delayed_quota_resume_exposes_metadata_promotes_without_self_abort_and_cancels_on_intervention()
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
    let available_model_id = {
        let conn = db.connect().expect("conn");
        initialize_model_services(&conn).expect("init models");
        let models = list_service_models(&conn, ads_state::CONVERSATION_SERVICE).expect("models");
        models
            .into_iter()
            .next()
            .expect("at least one conversation model")
            .id
    };
    let db_check = db.clone();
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
    let runner = QuotaPauseRunner::new();
    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![workspace.clone()],
        origins,
        workspace_db,
        workspace,
    )
    .with_workspace_state_dir(directory.path().join("state"))
    .with_prompt_queue_runner(Arc::clone(&runner) as Arc<dyn PromptQueueRunner>);
    let router = build_router(auth, config);
    let cookie = login_cookie(&router, "https://allowed.example").await;
    let (url, server) = spawn_router(router).await;

    let protocol = "ads-v1, ads-session.quota-872, ads-chat.main";
    let (mut ws, _) = connect_async(websocket_request_with_protocol(
        &url,
        Some(&cookie),
        Some("https://allowed.example"),
        protocol,
    ))
    .await
    .expect("ws");
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("bootstrap timeout")
            .expect("ws open")
            .expect("frame");
        if let Message::Text(text) = frame {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "prompt_queue_snapshot" {
                break;
            }
        }
    }

    // 1. Trigger a quota pause and observe delayed queue entry metadata.
    ws.send(Message::Text(
        json!({
            "type": "prompt",
            "client_message_id": "cm-pause-1",
            "payload": { "text": "TRIGGER_QUOTA first" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send pause prompt");

    let mut paused_result = None;
    let mut delayed_entry = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "result" && parsed["clientMessageId"] == "cm-pause-1" {
                paused_result = Some(parsed);
            } else if parsed["type"] == "prompt_queue"
                && parsed["entry"]["resumeOrigin"] == "quota_reset"
                && parsed["entry"]["status"] == "queued"
            {
                delayed_entry = Some(parsed["entry"].clone());
                if paused_result.is_some() {
                    break;
                }
            }
        }
    })
    .await
    .expect("quota pause frames timeout");

    let paused_result = paused_result.expect("paused result");
    assert_eq!(paused_result["quotaPaused"], true);
    let delayed_entry = delayed_entry.expect("delayed entry");
    let resume_id_1 = delayed_entry["clientMessageId"]
        .as_str()
        .expect("resume id")
        .to_string();
    assert!(resume_id_1.starts_with("quota-resume:"));
    assert!(delayed_entry["notBeforeMs"].as_i64().is_some());
    assert_eq!(delayed_entry["resumeMode"], "continue_session");
    assert_eq!(delayed_entry["resumeAttempt"], 1);
    assert_eq!(delayed_entry["maxResumeAttempts"], 2);
    assert_eq!(
        delayed_entry["text"],
        "Auto-resumed after Antigravity quota reset"
    );

    // 2. Promote the delayed entry in an idle lane -> must run immediately without self-aborting.
    ws.send(Message::Text(
        json!({
            "type": "promote_prompt",
            "client_message_id": resume_id_1,
            "payload": { "clientMessageId": resume_id_1 }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send promote_prompt");

    let mut promoted_ack = None;
    let mut resumed_result = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "ack" && parsed["client_message_id"] == resume_id_1 {
                promoted_ack = Some(parsed);
            } else if parsed["type"] == "result" && parsed["clientMessageId"] == resume_id_1 {
                resumed_result = Some(parsed);
                if promoted_ack.is_some() {
                    break;
                }
            }
        }
    })
    .await
    .expect("promoted resume timeout");
    assert_eq!(promoted_ack.expect("ack")["promoted"], true);
    assert_eq!(resumed_result.expect("result")["output"], "Resumed ok");
    assert_eq!(
        runner.aborted_count.load(Ordering::SeqCst),
        0,
        "promoting a delayed entry in an idle lane must not self-abort"
    );
    {
        let executed = runner.executed_payloads.lock().expect("executed");
        let (_, promoted_payload) = executed
            .iter()
            .find(|(id, _)| id == &resume_id_1)
            .expect("promoted payload");
        assert_eq!(
            promoted_payload.get("manualPromote"),
            Some(&Value::Bool(true))
        );
    }

    // 3. New user prompt cancels pending delayed quota resume.
    ws.send(Message::Text(
        json!({
            "type": "prompt",
            "client_message_id": "cm-pause-2",
            "payload": { "text": "TRIGGER_QUOTA second" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send pause 2");
    let resume_id_2 = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "prompt_queue"
                && parsed["entry"]["resumeOrigin"] == "quota_reset"
                && parsed["entry"]["status"] == "queued"
            {
                return parsed["entry"]["clientMessageId"]
                    .as_str()
                    .expect("resume id 2")
                    .to_string();
            }
        }
        panic!("missing resume 2");
    })
    .await
    .expect("resume 2 timeout");

    ws.send(Message::Text(
        json!({
            "type": "prompt",
            "client_message_id": "cm-user-override",
            "payload": { "text": "manual follow-up" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send user override");
    let mut cancelled_2 = false;
    let mut override_done = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "prompt_queue_cancelled"
                && parsed["clientMessageId"] == resume_id_2
            {
                cancelled_2 = true;
            } else if parsed["type"] == "result" && parsed["clientMessageId"] == "cm-user-override"
            {
                override_done = true;
            }
            if cancelled_2 && override_done {
                break;
            }
        }
    })
    .await
    .expect("user override cancel timeout");

    // 4. model_override cancels pending delayed quota resume.
    ws.send(Message::Text(
        json!({
            "type": "prompt",
            "client_message_id": "cm-pause-3",
            "payload": { "text": "TRIGGER_QUOTA third" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send pause 3");
    let resume_id_3 = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "prompt_queue"
                && parsed["entry"]["resumeOrigin"] == "quota_reset"
                && parsed["entry"]["status"] == "queued"
            {
                return parsed["entry"]["clientMessageId"]
                    .as_str()
                    .expect("resume id 3")
                    .to_string();
            }
        }
        panic!("missing resume 3");
    })
    .await
    .expect("resume 3 timeout");

    // 4a. Passive sync model_override (`source: "sync"`) must NOT cancel pending quota resume.
    ws.send(Message::Text(
        json!({
            "type": "model_override",
            "payload": {
                "model": available_model_id,
                "model_reasoning_effort": "high",
                "source": "sync"
            }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send passive sync model_override");
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            assert!(
                !(parsed["type"] == "prompt_queue_cancelled"
                    && parsed["clientMessageId"] == resume_id_3),
                "passive sync model_override must not cancel pending quota resume"
            );
            if parsed["type"] == "result"
                && parsed["kind"] == "model_override"
                && parsed["ok"] == true
            {
                assert_eq!(parsed["source"], "sync");
                break;
            }
        }
    })
    .await
    .expect("passive sync model_override timeout");
    {
        let conn = db_check.connect().expect("db conn");
        let store = ads_state::PromptQueueStore::new(&conn).expect("store");
        assert!(
            store
                .get_by_client_message_id(&resume_id_3)
                .expect("lookup")
                .is_some(),
            "passive sync model_override must keep pending quota resume in prompt_queue"
        );
    }

    // 4b. Explicit user model_override cancels pending delayed quota resume.
    ws.send(Message::Text(
        json!({
            "type": "model_override",
            "payload": { "model": available_model_id, "model_reasoning_effort": "high" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send model_override");
    let mut cancelled_3 = false;
    let mut model_switched = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "prompt_queue_cancelled"
                && parsed["clientMessageId"] == resume_id_3
            {
                cancelled_3 = true;
            } else if parsed["type"] == "result"
                && parsed["kind"] == "model_override"
                && parsed["ok"] == true
            {
                model_switched = true;
            }
            if cancelled_3 && model_switched {
                break;
            }
        }
    })
    .await
    .expect("model_override cancel timeout");

    // 5. clear_history (/reset) cancels pending delayed quota resume.
    ws.send(Message::Text(
        json!({
            "type": "prompt",
            "client_message_id": "cm-pause-4",
            "payload": { "text": "TRIGGER_QUOTA fourth" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send pause 4");
    let resume_id_4 = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "prompt_queue"
                && parsed["entry"]["resumeOrigin"] == "quota_reset"
                && parsed["entry"]["status"] == "queued"
            {
                return parsed["entry"]["clientMessageId"]
                    .as_str()
                    .expect("resume id 4")
                    .to_string();
            }
        }
        panic!("missing resume 4");
    })
    .await
    .expect("resume 4 timeout");

    ws.send(Message::Text(
        json!({
            "type": "clear_history",
            "payload": { "scope": "lane" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send clear_history");
    let mut saw_session_reset = false;
    let mut clear_ok = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "session_reset" && parsed["laneGeneration"] == 2 {
                saw_session_reset = true;
            } else if parsed["type"] == "result"
                && parsed["kind"] == "clear_history"
                && parsed["ok"] == true
            {
                clear_ok = true;
            }
            if saw_session_reset && clear_ok {
                break;
            }
        }
    })
    .await
    .expect("clear_history cancel timeout");

    let conn = db_check.connect().expect("db conn");
    let store = ads_state::PromptQueueStore::new(&conn).expect("store");
    assert!(
        store
            .get_by_client_message_id(&resume_id_4)
            .expect("lookup")
            .is_none(),
        "clear_history must delete pending delayed quota resume from prompt_queue"
    );

    // 6. clear_history with scope="shared" cancels main's pending quota resume while
    // preserving an independent acopilot lane quota resume under the same (auth_user_id, session_id).
    ws.send(Message::Text(
        json!({
            "type": "prompt",
            "client_message_id": "cm-pause-5",
            "payload": { "text": "TRIGGER_QUOTA fifth" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send pause 5");
    let resume_id_5 = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "prompt_queue"
                && parsed["entry"]["resumeOrigin"] == "quota_reset"
                && parsed["entry"]["status"] == "queued"
            {
                return parsed["entry"]["clientMessageId"]
                    .as_str()
                    .expect("resume id 5")
                    .to_string();
            }
        }
        panic!("missing resume 5");
    })
    .await
    .expect("resume 5 timeout");

    let main_entry = store
        .get_by_client_message_id(&resume_id_5)
        .expect("lookup main entry")
        .expect("main entry exists");
    let acopilot_resume_id = "quota-resume:acopilot-isolated";
    let acopilot_logical_key = format!(
        "{}::{}::acopilot",
        main_entry.auth_user_id, main_entry.session_id
    );
    let mut acopilot_payload = serde_json::Map::new();
    acopilot_payload.insert(
        "text".to_string(),
        Value::String("Continue acopilot task".to_string()),
    );
    acopilot_payload.insert(
        "resumeOrigin".to_string(),
        Value::String("quota_reset".to_string()),
    );
    acopilot_payload.insert("resumeAttempt".to_string(), Value::from(1));
    store
        .enqueue(
            ads_state::EnqueuePromptInput {
                client_message_id: acopilot_resume_id.to_string(),
                lane: ads_state::PromptQueueLane {
                    auth_user_id: main_entry.auth_user_id.clone(),
                    session_id: main_entry.session_id.clone(),
                    chat_session_id: "acopilot".to_string(),
                    history_key: acopilot_logical_key.clone(),
                    logical_history_key: acopilot_logical_key,
                    lane_namespace: "web-acopilot".to_string(),
                    lane_generation: 1,
                },
                user_id: main_entry.user_id.saturating_add(1),
                workspace_root: main_entry.workspace_root.clone(),
                payload: acopilot_payload,
                retry_failed: false,
                retry_original: false,
                created_at: Some(main_entry.created_at),
                not_before_ms: main_entry.not_before_ms,
            },
            main_entry.created_at,
        )
        .expect("enqueue isolated acopilot quota resume");

    ws.send(Message::Text(
        json!({
            "type": "clear_history",
            "payload": { "scope": "shared" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send shared clear_history");
    let mut saw_shared_reset = false;
    let mut shared_clear_ok = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "session_reset" && parsed["laneGeneration"] == 3 {
                saw_shared_reset = true;
            } else if parsed["type"] == "result"
                && parsed["kind"] == "clear_history"
                && parsed["ok"] == true
            {
                shared_clear_ok = true;
            }
            if saw_shared_reset && shared_clear_ok {
                break;
            }
        }
    })
    .await
    .expect("shared clear_history timeout");

    assert!(
        store
            .get_by_client_message_id(&resume_id_5)
            .expect("lookup main 5")
            .is_none(),
        "shared clear_history must cancel main lane pending quota resume"
    );
    assert!(
        store
            .get_by_client_message_id(acopilot_resume_id)
            .expect("lookup acopilot")
            .is_some(),
        "shared main-chat clear_history must preserve independent acopilot pending quota resume"
    );

    drop(ws);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_cwd_and_http_auth_writes_survive_concurrent_sqlite_contention() {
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
        db.clone(),
        AuthConfig {
            session_ttl_seconds: 3_600,
            session_pepper: "test-pepper".to_string(),
            sliding_sessions: false,
            login_max_attempts: 20,
            login_base_lockout: Duration::from_secs(1),
            ..AuthConfig::default()
        },
    ));
    let workspace = directory.path().join("workspace");
    let subdir = workspace.join("subproject");
    std::fs::create_dir_all(&subdir).expect("workspace subdir");
    let workspace_db =
        Arc::new(WorkspaceDb::open(directory.path().join("workspaces.db")).expect("workspaces"));
    let origin = "http://localhost:5173";
    let origins = [origin.to_string()].into_iter().collect::<HashSet<_>>();
    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![workspace.clone()],
        origins,
        workspace_db,
        workspace.clone(),
    )
    .with_workspace_state_dir(directory.path().join("state"));
    let router = build_router(auth, config);
    let (ws_url, server) = spawn_router(router.clone()).await;

    let stop = Arc::new(AtomicBool::new(false));
    let stop_writer = Arc::clone(&stop);
    let db_writer = db.clone();
    let contender = std::thread::spawn(move || {
        let mut iter = 0_i64;
        while !stop_writer.load(Ordering::Relaxed) {
            if let Ok(conn) = db_writer.connect() {
                let _ = conn.execute_batch(&format!(
                    "BEGIN IMMEDIATE;
                     INSERT INTO kv_state (namespace, key, value, updated_at)
                     VALUES ('ws-http-contention', 'tick', 'v{iter}', {iter})
                     ON CONFLICT(namespace, key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at;"
                ));
                std::thread::sleep(Duration::from_millis(12));
                let _ = conn.execute_batch("COMMIT;");
            }
            iter += 1;
            std::thread::sleep(Duration::from_millis(4));
        }
    });

    // Exercise concurrent HTTP auth logins and project persistence under write contention.
    let mut cookies = Vec::new();
    for idx in 0..4 {
        let cookie = login_cookie(&router, origin).await;
        let project_res = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/projects")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ORIGIN, origin)
                    .header(header::COOKIE, &cookie)
                    .body(Body::from(
                        json!({
                            "path": subdir.to_string_lossy(),
                            "name": format!("Sub-{idx}")
                        })
                        .to_string(),
                    ))
                    .expect("create project request"),
            )
            .await
            .expect("create project response");
        assert_eq!(
            project_res.status(),
            StatusCode::OK,
            "POST /api/projects failed under SQLite contention at iter {idx}"
        );
        cookies.push(cookie);
    }

    // Exercise WS bootstrap + initial cwd persist + /cd cwd update under contention.
    let (mut ws, _) = connect_async(websocket_request(&ws_url, Some(&cookies[0]), Some(origin)))
        .await
        .expect("ws connect under contention");
    let mut saw_welcome = false;
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "welcome" {
                saw_welcome = true;
                break;
            }
        }
    })
    .await
    .expect("welcome timeout");
    assert!(saw_welcome, "WS bootstrap must succeed under contention");

    ws.send(Message::Text(
        json!({
            "type": "command",
            "payload": { "command": format!("/cd {}", subdir.to_string_lossy()) }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send /cd");

    let mut saw_cd_ok = false;
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "result" && parsed["ok"] == true {
                saw_cd_ok = true;
                break;
            }
        }
    })
    .await
    .expect("/cd result timeout");
    assert!(saw_cd_ok, "/cd persistence must succeed under contention");

    stop.store(true, Ordering::Relaxed);
    contender.join().expect("contender thread");

    let persisted_cwds: Vec<String> = {
        let conn = db.connect().expect("verify conn");
        let mut stmt = conn
            .prepare("SELECT value FROM kv_state WHERE namespace = 'web_cwd'")
            .expect("prepare");
        stmt.query_map([], |row| row.get::<_, String>(0))
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect")
    };
    let expected_suffix = subdir.canonicalize().expect("canonical subdir");
    assert!(
        persisted_cwds
            .iter()
            .any(|path| std::path::Path::new(path) == expected_suffix),
        "expected persisted cwd {:?} in {:?}",
        expected_suffix,
        persisted_cwds
    );

    drop(ws);
    server.abort();
}

#[tokio::test]
async fn websocket_windowed_history_bootstrap_and_history_page_rpc() {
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
    let origin = "http://localhost:5173";
    let origins = [origin.to_string()].into_iter().collect::<HashSet<_>>();
    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![workspace.clone()],
        origins,
        workspace_db,
        workspace,
    )
    .with_workspace_state_dir(directory.path().join("state"));
    let app = build_router(auth, config);

    // Seed 50 turns (100 entries > default bootstrap limit 40) on the default acopilot lane.
    {
        let conn = db.connect().expect("seed conn");
        let store = ads_state::HistoryStore::new(
            "web-acopilot",
            ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
            ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
        );
        let history_key = "user-1::proj-page::acopilot";
        for turn in 1..=50 {
            store
                .add(
                    &conn,
                    history_key,
                    ads_contract::ws::HistoryEntry {
                        role: "user".to_string(),
                        text: format!("prompt {turn}"),
                        ts: 1_000 + turn * 2,
                        kind: Some(format!("client_message_id:turn-{turn}")),
                    },
                )
                .expect("user entry");
            store
                .add(
                    &conn,
                    history_key,
                    ads_contract::ws::HistoryEntry {
                        role: "ai".to_string(),
                        text: format!("reply {turn}"),
                        ts: 1_001 + turn * 2,
                        kind: None,
                    },
                )
                .expect("ai entry");
        }
    }

    let cookie = login_cookie(&app, origin).await;
    let (url, server) = spawn_router(app).await;
    let request = websocket_request_with_protocol(
        &url,
        Some(&cookie),
        Some(origin),
        "ads-v1, ads-session.proj-page, ads-chat.acopilot",
    );
    let (mut ws, _) = connect_async(request).await.expect("ws connect");

    let mut history_frame: Option<Value> = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "history" {
                history_frame = Some(parsed);
                break;
            }
        }
    })
    .await
    .expect("bootstrap history timeout");

    let history = history_frame.expect("history frame");
    let initial_items = history["items"].as_array().expect("items");
    assert_eq!(history["hasMore"], json!(true));
    assert!(
        initial_items.len() >= 40 && initial_items.len() < 100,
        "expected windowed bootstrap < 100 items, got {}",
        initial_items.len()
    );
    assert_eq!(
        initial_items.last().and_then(|v| v["text"].as_str()),
        Some("reply 50")
    );
    let before_id = history["beforeId"].as_i64().expect("beforeId");
    assert_eq!(Some(before_id), initial_items[0]["id"].as_i64());

    // Fetch an older page over WS.
    ws.send(Message::Text(
        json!({
            "type": "history_page",
            "payload": {
                "beforeId": before_id,
                "limit": 20,
                "requestId": "hp-test-1"
            }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send history_page");

    let mut page_frame: Option<Value> = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "history_page_result" {
                page_frame = Some(parsed);
                break;
            }
        }
    })
    .await
    .expect("history_page_result timeout");

    let page = page_frame.expect("page frame");
    assert_eq!(page["requestId"], json!("hp-test-1"));
    assert_eq!(page["laneGeneration"], json!(1));
    assert!(page.get("seq").is_none());
    assert_eq!(page["hasMore"], json!(true));
    let page_items = page["items"].as_array().expect("page items");
    assert!(page_items.len() >= 20 && page_items.len() <= 30);
    assert!(
        page_items
            .iter()
            .all(|item| item["id"].as_i64().unwrap_or(i64::MAX) < before_id)
    );
    assert_eq!(page["beforeId"], page_items[0]["id"]);

    // Invalid beforeId returns a structured error payload instead of disconnecting.
    ws.send(Message::Text(
        json!({
            "type": "history_page",
            "payload": {
                "beforeId": 0,
                "requestId": "hp-bad"
            }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send invalid history_page");

    let mut error_frame: Option<Value> = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "history_page_result" && parsed["requestId"] == "hp-bad" {
                error_frame = Some(parsed);
                break;
            }
        }
    })
    .await
    .expect("invalid history_page_result timeout");
    let err = error_frame.expect("error frame");
    assert_eq!(err["items"], json!([]));
    assert!(err["error"].as_str().is_some());

    // Malformed non-integer `beforeId` still echoes the caller's `requestId`.
    ws.send(Message::Text(
        json!({
            "type": "history_page",
            "payload": {
                "beforeId": "not-an-integer",
                "limit": 10,
                "requestId": "hp-malformed"
            }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send malformed history_page");

    let mut malformed_error: Option<Value> = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "history_page_result" && parsed["requestId"] == "hp-malformed" {
                malformed_error = Some(parsed);
                break;
            }
        }
    })
    .await
    .expect("malformed history_page_result timeout");
    let malformed = malformed_error.expect("malformed error frame");
    assert_eq!(malformed["items"], json!([]));
    assert!(malformed["error"].as_str().is_some());

    drop(ws);

    // Multiplexed connection (`ads-chat.main, ads-chat.acopilot`) routes `history_page` and tags `lane`/`chatSessionId`.
    let mux_request = websocket_request_with_protocol(
        &url,
        Some(&cookie),
        Some(origin),
        "ads-v1, ads-session.proj-page, ads-chat.main, ads-chat.acopilot",
    );
    let (mut mux_ws, _) = connect_async(mux_request).await.expect("mux ws connect");
    let mut mux_before_id: Option<i64> = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = mux_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "history" && parsed["lane"] == "acopilot" {
                mux_before_id = parsed["beforeId"].as_i64();
                break;
            }
        }
    })
    .await
    .expect("mux acopilot history timeout");
    let mux_before = mux_before_id.expect("mux beforeId");

    mux_ws
        .send(Message::Text(
            json!({
                "type": "history_page",
                "lane": "acopilot",
                "chatSessionId": "acopilot",
                "payload": {
                    "beforeId": mux_before,
                    "limit": 10,
                    "requestId": "hp-mux-1"
                }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send mux history_page");

    let mut mux_page: Option<Value> = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = mux_ws.next().await {
            let parsed: Value = serde_json::from_str(&text).expect("json");
            if parsed["type"] == "history_page_result" && parsed["requestId"] == "hp-mux-1" {
                mux_page = Some(parsed);
                break;
            }
        }
    })
    .await
    .expect("mux history_page_result timeout");
    let mux_page = mux_page.expect("mux page");
    assert_eq!(mux_page["lane"], json!("acopilot"));
    assert_eq!(mux_page["chatSessionId"], json!("acopilot"));
    assert!(mux_page["items"].as_array().is_some_and(|a| !a.is_empty()));

    drop(mux_ws);
    server.abort();
}
