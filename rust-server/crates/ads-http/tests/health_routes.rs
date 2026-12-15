use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ads_auth::{AuthConfig, AuthService, hash_password_scrypt};
use ads_http::{
    CookieSecureMode, RouterConfig, RuntimeRegistry, RuntimeRegistryConfig, WebSocketConfig,
    WebSocketHub, build_router,
};
use ads_runtime::scheduler::{
    ScheduleExecuteFuture, ScheduleExecutor, SchedulerExecutionInput, SchedulerRuntime,
    SchedulerRuntimeOptions,
};
use ads_state::{StateDb, StateError, WorkspaceDb, insert_user, retry_on_busy};
use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

struct DummyScheduleExecutor;

impl ScheduleExecutor for DummyScheduleExecutor {
    fn execute<'a>(&'a self, _input: SchedulerExecutionInput) -> ScheduleExecuteFuture<'a> {
        Box::pin(async { Ok("ok".to_string()) })
    }
}

struct HealthTestApp {
    router: Router,
    state_db_path: PathBuf,
    workspace_db_path: PathBuf,
    ws_hub: Arc<WebSocketHub>,
    scheduler: Arc<SchedulerRuntime>,
    _directory: TempDir,
}

fn build_test_app(with_client: bool) -> HealthTestApp {
    let directory = tempfile::tempdir().expect("temp dir");
    let state_db_path = directory.path().join("state.db");
    let workspace_db_path = directory.path().join("workspaces.db");
    let workspace_dir = directory.path().join("workspace");
    fs::create_dir_all(&workspace_dir).expect("workspace dir");

    let state_db = StateDb::open(&state_db_path).expect("state db");
    insert_user(
        &state_db,
        "user-1",
        "admin",
        &hash_password_scrypt("secret"),
        1_700_000_000,
    )
    .expect("insert user");
    let auth = Arc::new(AuthService::new(
        state_db.clone(),
        AuthConfig {
            session_ttl_seconds: 3_600,
            session_pepper: "health-test-pepper".to_string(),
            sliding_sessions: false,
            login_max_attempts: 5,
            login_base_lockout: Duration::from_secs(1),
            ..AuthConfig::default()
        },
    ));
    let workspace_db = Arc::new(WorkspaceDb::open(&workspace_db_path).expect("workspace db"));
    let ws_hub = Arc::new(WebSocketHub::new(WebSocketConfig::default()));

    let mut scheduler_options =
        SchedulerRuntimeOptions::new(Arc::clone(&workspace_db), Arc::new(DummyScheduleExecutor));
    scheduler_options.enabled = true;
    scheduler_options.tick_ms = 60_000;
    let scheduler = SchedulerRuntime::new(scheduler_options);
    scheduler.register_workspace(&workspace_dir.to_string_lossy());

    let registry = RuntimeRegistry::new(RuntimeRegistryConfig::new(
        state_db,
        directory.path().join("state"),
        workspace_dir.clone(),
    ));

    let client_dir = if with_client {
        let dir = directory.path().join("client");
        fs::create_dir_all(&dir).expect("client dir");
        fs::write(dir.join("index.html"), "<!doctype html><html>spa</html>").expect("index.html");
        Some(dir)
    } else {
        None
    };

    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![workspace_dir.clone()],
        HashSet::new(),
        workspace_db,
        workspace_dir,
    )
    .with_client_dir(client_dir)
    .with_workspace_state_dir(directory.path().join("state"))
    .with_websocket_hub(Arc::clone(&ws_hub))
    .with_scheduler(Arc::clone(&scheduler))
    .with_runtime_registry(registry);

    HealthTestApp {
        router: build_router(auth, config),
        state_db_path,
        workspace_db_path,
        ws_hub,
        scheduler,
        _directory: directory,
    }
}

async fn login_cookie(app: &Router) -> String {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"username": "admin", "password": "secret"}).to_string(),
                ))
                .expect("login request"),
        )
        .await
        .expect("login response");
    assert_eq!(response.status(), StatusCode::OK);
    response
        .headers()
        .get(header::SET_COOKIE)
        .expect("set-cookie")
        .to_str()
        .expect("cookie header")
        .split(';')
        .next()
        .expect("cookie pair")
        .to_string()
}

async fn send(
    app: &Router,
    uri: &str,
    cookie: Option<&str>,
) -> (StatusCode, header::HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(Method::GET).uri(uri);
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::empty()).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes()
        .to_vec();
    (status, headers, body)
}

#[tokio::test]
async fn healthz_and_livez_return_ok_with_no_store() {
    let app = build_test_app(true);
    for path in ["/healthz", "/livez"] {
        let (status, headers, body) = send(&app.router, path, None).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(body, b"ok", "{path}");
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store"),
            "{path}"
        );
    }
}

#[tokio::test]
async fn readyz_reports_healthy_and_degrades_to_503_when_database_fails() {
    let app = build_test_app(false);

    let (status, headers, body) = send(&app.router, "/readyz", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let payload: Value = serde_json::from_slice(&body).expect("readyz json");
    assert_eq!(
        payload,
        json!({
            "status": "ready",
            "checks": {
                "stateDb": { "ok": true },
                "workspacesDb": { "ok": true }
            }
        })
    );

    // Removing workspaces.db must return 503 and NOT recreate an empty file.
    fs::remove_file(&app.workspace_db_path).expect("remove workspaces.db");
    let (status, headers, body) = send(&app.router, "/readyz", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert!(
        !app.workspace_db_path.exists(),
        "/readyz must probe read-only without creating a missing database"
    );
    let raw_text = String::from_utf8_lossy(&body);
    assert!(
        !raw_text.contains(&app.workspace_db_path.to_string_lossy().to_string()),
        "/readyz must not leak filesystem paths: {raw_text}"
    );
    let payload: Value = serde_json::from_slice(&body).expect("degraded readyz json");
    assert_eq!(payload["status"], "not_ready");
    assert_eq!(payload["checks"]["stateDb"]["ok"], true);
    assert_eq!(payload["checks"]["workspacesDb"]["ok"], false);
    assert_eq!(payload["checks"]["workspacesDb"]["error"], "unavailable");

    // Corrupting state.db must also fail readiness cleanly.
    fs::write(&app.state_db_path, b"not-a-sqlite-database").expect("corrupt state.db");
    let (status, _, body) = send(&app.router, "/readyz", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let payload: Value = serde_json::from_slice(&body).expect("corrupt readyz json");
    assert_eq!(payload["status"], "not_ready");
    assert_eq!(payload["checks"]["stateDb"]["ok"], false);
}

#[tokio::test]
async fn metrics_endpoints_never_serve_spa_html_and_require_authentication() {
    let app = build_test_app(true);

    // Unauthenticated /metrics must return 401 (never 200 SPA index.html).
    let (status, headers, body) = send(&app.router, "/metrics", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert!(
        !String::from_utf8_lossy(&body).contains("<html"),
        "/metrics must never return SPA HTML"
    );

    // Subpaths under /metrics/ must also not fall back to SPA HTML.
    let (status, _, body) = send(&app.router, "/metrics/extra", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(!String::from_utf8_lossy(&body).contains("<html"));

    // Unauthenticated /api/health/metrics returns 401.
    let (status, _, _) = send(&app.router, "/api/health/metrics", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn authenticated_metrics_expose_live_ws_sqlite_scheduler_and_runtime_counters() {
    let app = build_test_app(true);
    app.scheduler.start();

    app.ws_hub
        .metrics()
        .outbound_queue_overflows
        .fetch_add(4, Ordering::Relaxed);
    app.ws_hub
        .metrics()
        .slow_client_disconnects
        .fetch_add(2, Ordering::Relaxed);

    // Exercise SQLite busy retry accounting cleanly without touching files.
    let attempts = AtomicUsize::new(0);
    let _: () = retry_on_busy("health-metrics-test", || {
        if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            Err(StateError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                None,
            )))
        } else {
            Ok(())
        }
    })
    .expect("retry succeeds");

    let cookie = login_cookie(&app.router).await;

    let (status, headers, body) = send(&app.router, "/api/health/metrics", Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let payload: Value = serde_json::from_slice(&body).expect("metrics json");
    assert_eq!(payload["websocket"]["outboundQueueOverflows"], 4);
    assert_eq!(payload["websocket"]["slowClientDisconnects"], 2);
    assert_eq!(payload["websocket"]["activeConnections"], 0);
    assert_eq!(payload["websocket"]["activePhysicalConnections"], 0);
    assert!(payload["sqlite"]["busyRetries"].as_u64().unwrap_or(0) >= 1);
    assert!(payload["sqlite"]["busyRecoveries"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(payload["scheduler"]["configured"], true);
    assert_eq!(payload["scheduler"]["enabled"], true);
    assert_eq!(payload["scheduler"]["running"], true);
    assert_eq!(payload["scheduler"]["registeredWorkspaces"], 1);
    assert_eq!(payload["runtimes"]["configured"], true);
    let agents = payload["runtimes"]["agents"]
        .as_array()
        .expect("runtime agents array");
    assert!(!agents.is_empty());
    for agent in agents {
        let obj = agent.as_object().expect("agent object");
        assert!(obj.contains_key("id"));
        assert!(obj.contains_key("kind"));
        assert!(obj.contains_key("ready"));
        assert!(!obj.contains_key("accountEmail"));
        assert!(!obj.contains_key("error"));
    }

    let (status, headers, body) = send(&app.router, "/metrics", Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/plain; version=0.0.4; charset=utf-8")
    );
    let prom = String::from_utf8(body).expect("utf8 prometheus text");
    assert!(prom.contains("ads_ws_outbound_queue_overflows_total 4\n"));
    assert!(prom.contains("ads_ws_slow_client_disconnects_total 2\n"));
    assert!(prom.contains("ads_ws_active_connections 0\n"));
    assert!(prom.contains("ads_scheduler_enabled 1\n"));
    assert!(prom.contains("ads_scheduler_running 1\n"));
    assert!(prom.contains("ads_scheduler_registered_workspaces 1\n"));
    assert!(prom.contains("ads_runtime_agent_ready{"));

    app.scheduler.stop();
}
