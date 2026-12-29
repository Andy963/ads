use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use ads_auth::{AuthConfig, AuthService};
use ads_http::{CookieSecureMode, RouterConfig, build_router};
use ads_state::{AgyQuotaSyncUpdate, StateDb, WorkspaceDb, sync_matched_agy_account_reset_records};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tower::ServiceExt;

struct TestApp {
    _dir: TempDir,
    db: StateDb,
    router: Router,
}

fn test_app() -> TestApp {
    let dir = tempdir().expect("temp dir");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");
    let workspace_db =
        Arc::new(WorkspaceDb::open(dir.path().join("workspaces.db")).expect("workspace db"));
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
    auth.init_admin("admin", "secret-password")
        .expect("init admin");
    let router = build_router(
        Arc::clone(&auth),
        RouterConfig::new(
            CookieSecureMode::Never,
            vec![dir.path().to_path_buf()],
            HashSet::new(),
            workspace_db,
            dir.path().to_path_buf(),
        ),
    );
    TestApp {
        _dir: dir,
        db,
        router,
    }
}

async fn login(router: &Router) -> String {
    let request = Request::builder()
        .method("POST")
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({ "username": "admin", "password": "secret-password" }).to_string(),
        ))
        .expect("login request");
    let response = router.clone().oneshot(request).await.expect("login");
    assert_eq!(response.status(), StatusCode::OK);
    response
        .headers()
        .get(header::SET_COOKIE)
        .expect("cookie")
        .to_str()
        .expect("cookie str")
        .split(';')
        .next()
        .expect("cookie pair")
        .to_string()
}

async fn send(
    router: &Router,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    payload: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let body = match payload {
        Some(value) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let response = router
        .clone()
        .oneshot(builder.body(body).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let json = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
    (status, json)
}

#[tokio::test]
async fn account_reset_routes_enforce_auth_and_support_crud_with_nullable_patch() {
    let app = test_app();

    // Unauthenticated requests are rejected.
    let (status, _) = send(&app.router, "GET", "/api/account-resets", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = send(
        &app.router,
        "POST",
        "/api/account-resets",
        None,
        Some(json!({ "name": "AGY-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let cookie = login(&app.router).await;

    // Empty initially.
    let (status, list_body) = send(
        &app.router,
        "GET",
        "/api/account-resets",
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list_body["records"], json!([]));

    // Invalid inputs return 400.
    let (status, _) = send(
        &app.router,
        "POST",
        "/api/account-resets",
        Some(&cookie),
        Some(json!({ "name": "   " })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = send(
        &app.router,
        "POST",
        "/api/account-resets",
        Some(&cookie),
        Some(json!({ "name": "AGY-1", "accountEmail": "bad-email" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Create record.
    let (status, created) = send(
        &app.router,
        "POST",
        "/api/account-resets",
        Some(&cookie),
        Some(json!({
            "name": "Primary AGY",
            "provider": "agy",
            "accountEmail": "Alice@Example.com",
            "note": "Pro",
            "fiveHourResetAt": 1_767_000_000_000_i64,
            "fiveHourExhausted": true,
            "weeklyResetAt": 1_767_500_000_000_i64,
            "weeklyExhausted": false
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().expect("id").to_string();
    assert_eq!(created["accountEmail"], json!("alice@example.com"));
    assert_eq!(created["fiveHourExhausted"], json!(true));
    assert_eq!(created["weeklyExhausted"], json!(false));

    // Simulate synced AGY quota snapshot stored on the record.
    {
        let conn = app.db.connect().expect("conn");
        let synced = sync_matched_agy_account_reset_records(
            &conn,
            "alice@example.com",
            &AgyQuotaSyncUpdate {
                five_hour_reset_at: Some(1_767_010_000_000),
                five_hour_exhausted: true,
                weekly_reset_at: Some(1_767_510_000_000),
                weekly_exhausted: false,
                agy_quota_json: json!({
                    "queriedAt": 1_767_005_000_000_i64,
                    "groups": []
                })
                .to_string(),
            },
            1_767_005_000_000,
        )
        .expect("sync");
        assert_eq!(synced, 1);
    }

    // PATCH note-only preserves synced agyQuota and unspecified timestamps.
    let (status, patched_note) = send(
        &app.router,
        "PATCH",
        &format!("/api/account-resets/{id}"),
        Some(&cookie),
        Some(json!({ "note": "Updated note" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched_note}");
    assert_eq!(patched_note["note"], json!("Updated note"));
    assert_eq!(
        patched_note["fiveHourResetAt"],
        json!(1_767_010_000_000_i64)
    );
    assert!(patched_note["agyQuota"].is_object());

    // PATCH explicit null clears fiveHourResetAt and clears stale agyQuota.
    let (status, cleared) = send(
        &app.router,
        "PATCH",
        &format!("/api/account-resets/{id}"),
        Some(&cookie),
        Some(json!({
            "fiveHourResetAt": null,
            "fiveHourExhausted": false
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cleared}");
    assert!(cleared["fiveHourResetAt"].is_null());
    assert_eq!(cleared["fiveHourExhausted"], json!(false));
    assert_eq!(cleared["weeklyResetAt"], json!(1_767_510_000_000_i64));
    assert!(cleared.get("agyQuota").is_none());
    assert!(cleared.get("lastSyncedAt").is_none());

    // Missing ID returns 404.
    let (status, _) = send(
        &app.router,
        "PATCH",
        "/api/account-resets/non-existent",
        Some(&cookie),
        Some(json!({ "note": "x" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Delete succeeds and subsequent delete returns 404.
    let (status, del_body) = send(
        &app.router,
        "DELETE",
        &format!("/api/account-resets/{id}"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(del_body["success"], json!(true));

    let (status, _) = send(
        &app.router,
        "DELETE",
        &format!("/api/account-resets/{id}"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
