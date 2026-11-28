use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use ads_auth::{AuthConfig, AuthService, hash_password_scrypt};
use ads_http::{CookieSecureMode, RouterConfig, build_router};
use ads_state::{StateDb, WorkspaceDb, insert_user};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tempfile::TempDir;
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
