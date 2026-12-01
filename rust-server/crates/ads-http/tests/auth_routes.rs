use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use ads_auth::{AuthConfig, AuthService, hash_password_scrypt};
use ads_http::{CookieSecureMode, RouterConfig, TrustedProxies, build_router};
use ads_state::{StateDb, WorkspaceDb, insert_user};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tower::ServiceExt;

fn test_app(login_max_attempts: u32) -> (Router, TempDir) {
    let directory = tempdir();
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
            login_max_attempts,
            login_base_lockout: Duration::from_secs(1),
            ..AuthConfig::default()
        },
    ));
    let workspace = directory.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let workspace_db =
        Arc::new(WorkspaceDb::open(directory.path().join("workspaces.db")).expect("workspaces db"));
    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![],
        HashSet::new(),
        workspace_db,
        workspace,
    )
    .with_workspace_state_dir(directory.path().join("state"));
    (build_router(auth, config), directory)
}

fn tempdir() -> TempDir {
    tempfile::tempdir().expect("temp dir")
}

async fn response_json(response: axum::response::Response) -> Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("json response")
}

async fn login(app: &Router, password: &str) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "username": "admin", "password": password }).to_string(),
                ))
                .expect("login request"),
        )
        .await
        .expect("login response")
}

#[tokio::test]
async fn login_me_logout_round_trip_matches_node_contract() {
    let (app, _directory) = test_app(5);

    let status_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/auth/status")
                .body(Body::empty())
                .expect("status request"),
        )
        .await
        .expect("status response");
    assert_eq!(status_response.status(), StatusCode::OK);
    assert_eq!(
        response_json(status_response).await,
        json!({ "initialized": true })
    );

    let login_response = login(&app, "secret").await;
    assert_eq!(login_response.status(), StatusCode::OK);
    let set_cookie = login_response
        .headers()
        .get(header::SET_COOKIE)
        .expect("session cookie")
        .to_str()
        .expect("cookie text")
        .to_string();
    assert!(set_cookie.starts_with("ads_session="));
    assert!(set_cookie.contains("Path=/"));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Lax"));
    let cookie = set_cookie
        .split(';')
        .next()
        .expect("cookie pair")
        .to_string();
    assert_eq!(
        response_json(login_response).await,
        json!({ "success": true })
    );

    let me_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/auth/me")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .expect("me request"),
        )
        .await
        .expect("me response");
    assert_eq!(me_response.status(), StatusCode::OK);
    assert_eq!(
        response_json(me_response).await,
        json!({ "id": "user-1", "username": "admin" })
    );

    let logout_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/logout")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .expect("logout request"),
        )
        .await
        .expect("logout response");
    assert_eq!(logout_response.status(), StatusCode::OK);
    assert_eq!(
        response_json(logout_response).await,
        json!({ "success": true })
    );

    let me_after_logout = app
        .oneshot(
            Request::builder()
                .uri("/api/auth/me")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .expect("me request"),
        )
        .await
        .expect("me response");
    assert_eq!(me_after_logout.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn rejects_invalid_login_payloads() {
    let (app, _directory) = test_app(5);
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await,
        json!({ "error": "Invalid payload" })
    );
}

#[tokio::test]
async fn locks_repeated_login_failures() {
    let (app, _directory) = test_app(2);

    assert_eq!(
        login(&app, "wrong").await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        login(&app, "wrong").await.status(),
        StatusCode::UNAUTHORIZED
    );

    let locked = login(&app, "wrong").await;
    assert_eq!(locked.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(locked.headers().get(header::RETRY_AFTER).is_some());
}

#[tokio::test]
async fn missing_disabled_and_wrong_password_return_identical_unauthorized_status_and_body() {
    let directory = tempdir();
    let db = StateDb::open(directory.path().join("state.db")).expect("state db");
    insert_user(
        &db,
        "user-1",
        "admin",
        &hash_password_scrypt("secret"),
        1_700_000_000,
    )
    .expect("admin user");
    insert_user(
        &db,
        "user-2",
        "disabled",
        &hash_password_scrypt("disabled-secret"),
        1_700_000_000,
    )
    .expect("disabled user");
    {
        let conn = db.connect().expect("conn");
        conn.execute(
            "UPDATE web_users SET disabled_at = 1700000005 WHERE id = 'user-2'",
            [],
        )
        .expect("disable user");
    }

    let auth = Arc::new(AuthService::new(
        db,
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
    std::fs::create_dir_all(&workspace).expect("workspace");
    let workspace_db =
        Arc::new(WorkspaceDb::open(directory.path().join("workspaces.db")).expect("workspaces db"));
    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![],
        HashSet::new(),
        workspace_db,
        workspace,
    )
    .with_workspace_state_dir(directory.path().join("state"));
    let app = build_router(auth, config);

    let attempt = |username: &str, password: &str| {
        let app = app.clone();
        let body = json!({ "username": username, "password": password }).to_string();
        async move {
            let response = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/auth/login")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .expect("login request"),
                )
                .await
                .expect("login response");
            let status = response.status();
            let json = response_json(response).await;
            (status, json)
        }
    };

    let (wrong_status, wrong_body) = attempt("admin", "wrong").await;
    let (missing_status, missing_body) = attempt("no-such-user", "secret").await;
    let (disabled_status, disabled_body) = attempt("disabled", "disabled-secret").await;

    assert_eq!(wrong_status, StatusCode::UNAUTHORIZED);
    assert_eq!(missing_status, wrong_status);
    assert_eq!(disabled_status, wrong_status);
    assert_eq!(missing_body, wrong_body);
    assert_eq!(disabled_body, wrong_body);
}

#[tokio::test]
async fn simultaneous_http_login_burst_passing_rate_limit_never_exceeds_scrypt_concurrency_limit() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let directory = tempdir();
    let db = StateDb::open(directory.path().join("state.db")).expect("state db");
    insert_user(
        &db,
        "user-1",
        "admin",
        &hash_password_scrypt("secret"),
        1_700_000_000,
    )
    .expect("user");

    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let active_h = Arc::clone(&active);
    let peak_h = Arc::clone(&peak);
    let calls_h = Arc::clone(&calls);

    let max_concurrency = 2usize;
    let auth = Arc::new(
        AuthService::new(
            db,
            AuthConfig {
                session_ttl_seconds: 3_600,
                session_pepper: "test-pepper".to_string(),
                sliding_sessions: false,
                login_max_attempts: 20,
                login_base_lockout: Duration::from_secs(1),
                login_max_concurrency: max_concurrency,
            },
        )
        .with_password_verifier(Arc::new(move |_password, _stored| {
            let current = active_h.fetch_add(1, Ordering::AcqRel) + 1;
            calls_h.fetch_add(1, Ordering::AcqRel);
            peak_h.fetch_max(current, Ordering::AcqRel);
            std::thread::sleep(Duration::from_millis(45));
            active_h.fetch_sub(1, Ordering::AcqRel);
            false
        })),
    );
    let workspace = directory.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let workspace_db =
        Arc::new(WorkspaceDb::open(directory.path().join("workspaces.db")).expect("workspaces db"));
    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![],
        HashSet::new(),
        workspace_db,
        workspace,
    )
    .with_workspace_state_dir(directory.path().join("state"));
    let app = build_router(auth, config);

    let burst = 8usize;
    let mut futures = Vec::with_capacity(burst);
    for idx in 0..burst {
        let app = app.clone();
        futures.push(async move {
            app.oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/auth/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "username": format!("burst-user-{idx}"),
                            "password": "wrong"
                        })
                        .to_string(),
                    ))
                    .expect("login request"),
            )
            .await
            .expect("login response")
        });
    }

    let responses = futures_util::future::join_all(futures).await;
    for response in responses {
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    assert_eq!(calls.load(Ordering::Acquire), burst);
    assert_eq!(active.load(Ordering::Acquire), 0);
    let observed_peak = peak.load(Ordering::Acquire);
    assert!(
        observed_peak <= max_concurrency,
        "observed peak HTTP login concurrency {observed_peak} exceeded cap {max_concurrency}"
    );
    assert_eq!(observed_peak, max_concurrency);
}

struct LiveAuthServer {
    base_url: String,
    db: StateDb,
    _directory: TempDir,
    server_task: tokio::task::JoinHandle<()>,
}

impl Drop for LiveAuthServer {
    fn drop(&mut self) {
        self.server_task.abort();
    }
}

async fn spawn_auth_server(
    login_max_attempts: u32,
    trusted_proxies: TrustedProxies,
) -> LiveAuthServer {
    let directory = tempdir();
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
            login_max_attempts,
            login_base_lockout: Duration::from_secs(60),
            ..AuthConfig::default()
        },
    ));
    let workspace = directory.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let workspace_db =
        Arc::new(WorkspaceDb::open(directory.path().join("workspaces.db")).expect("workspaces db"));
    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![],
        HashSet::new(),
        workspace_db,
        workspace,
    )
    .with_workspace_state_dir(directory.path().join("state"))
    .with_trusted_proxies(trusted_proxies);
    let app = build_router(auth, config);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    LiveAuthServer {
        base_url: format!("http://{addr}"),
        db,
        _directory: directory,
        server_task,
    }
}

fn latest_session_last_seen_ip(db: &StateDb) -> Option<String> {
    let conn = db.connect().expect("db connect");
    conn.query_row(
        "SELECT last_seen_ip FROM web_sessions ORDER BY created_at DESC LIMIT 1",
        [],
        |row| row.get(0),
    )
    .expect("query last_seen_ip")
}

#[tokio::test]
async fn spoofed_proxy_headers_cannot_bypass_ip_rate_limit_when_trusted_proxies_empty() {
    let server = spawn_auth_server(2, TrustedProxies::default()).await;
    let client = reqwest::Client::new();

    // Use distinct usernames so only the peer IP rate-limit bucket is shared across attempts.
    for (idx, spoofed_ip) in ["198.51.100.1", "198.51.100.2"].iter().enumerate() {
        let res = client
            .post(format!("{}/api/auth/login", server.base_url))
            .header("x-forwarded-for", *spoofed_ip)
            .header("forwarded", format!("for={spoofed_ip}"))
            .header("cf-connecting-ip", *spoofed_ip)
            .header("x-real-ip", *spoofed_ip)
            .json(&json!({ "username": format!("probe-{idx}"), "password": "wrong" }))
            .send()
            .await
            .expect("send login");
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    let blocked = client
        .post(format!("{}/api/auth/login", server.base_url))
        .header("x-forwarded-for", "198.51.100.3")
        .header("cf-connecting-ip", "198.51.100.3")
        .json(&json!({ "username": "admin", "password": "secret" }))
        .send()
        .await
        .expect("send blocked login");
    assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);

    // A fresh server also verifies that session last_seen_ip records the peer IP, not spoofed headers.
    let session_server = spawn_auth_server(5, TrustedProxies::default()).await;
    let ok_res = client
        .post(format!("{}/api/auth/login", session_server.base_url))
        .header("x-forwarded-for", "203.0.113.77")
        .header("x-real-ip", "203.0.113.88")
        .json(&json!({ "username": "admin", "password": "secret" }))
        .send()
        .await
        .expect("send valid login");
    assert_eq!(ok_res.status(), StatusCode::OK);
    assert_eq!(
        latest_session_last_seen_ip(&session_server.db).as_deref(),
        Some("127.0.0.1")
    );
}

#[tokio::test]
async fn spoofed_proxy_headers_cannot_bypass_ip_rate_limit_when_peer_is_untrusted() {
    // Only 10.0.0.0/8 is trusted; our loopback peer 127.0.0.1 is untrusted.
    let server = spawn_auth_server(2, TrustedProxies::parse(Some("10.0.0.0/8"))).await;
    let client = reqwest::Client::new();

    for (idx, spoofed_ip) in ["198.51.100.11", "198.51.100.12"].iter().enumerate() {
        let res = client
            .post(format!("{}/api/auth/login", server.base_url))
            .header("x-forwarded-for", *spoofed_ip)
            .header("x-real-ip", *spoofed_ip)
            .json(&json!({ "username": format!("probe-{idx}"), "password": "wrong" }))
            .send()
            .await
            .expect("send login");
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    let blocked = client
        .post(format!("{}/api/auth/login", server.base_url))
        .header("x-forwarded-for", "198.51.100.13")
        .json(&json!({ "username": "admin", "password": "secret" }))
        .send()
        .await
        .expect("send blocked login");
    assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn trusted_proxy_peer_uses_forwarded_client_ip_for_rate_limiting_and_session_metadata() {
    let server = spawn_auth_server(2, TrustedProxies::parse(Some("127.0.0.1/8"))).await;
    let client = reqwest::Client::new();

    // Client A fails twice through the trusted proxy -> Client A's IP bucket locks.
    for idx in 0..2 {
        let res = client
            .post(format!("{}/api/auth/login", server.base_url))
            .header("x-forwarded-for", "198.51.100.10")
            .json(&json!({ "username": format!("probe-{idx}"), "password": "wrong" }))
            .send()
            .await
            .expect("send login");
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    let blocked_a = client
        .post(format!("{}/api/auth/login", server.base_url))
        .header("x-forwarded-for", "198.51.100.10")
        .json(&json!({ "username": "probe-2", "password": "wrong" }))
        .send()
        .await
        .expect("send blocked login");
    assert_eq!(blocked_a.status(), StatusCode::TOO_MANY_REQUESTS);

    // Distinct client B behind the same trusted proxy is not locked and records its own IP.
    let ok_b = client
        .post(format!("{}/api/auth/login", server.base_url))
        .header("x-forwarded-for", "198.51.100.20")
        .json(&json!({ "username": "admin", "password": "secret" }))
        .send()
        .await
        .expect("send client B login");
    assert_eq!(ok_b.status(), StatusCode::OK);
    assert_eq!(
        latest_session_last_seen_ip(&server.db).as_deref(),
        Some("198.51.100.20")
    );
}
