use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ads_auth::{AuthConfig, AuthService, hash_password_scrypt};
use ads_http::{CookieSecureMode, RouterConfig, build_router};
use ads_state::{StateDb, WorkspaceDb, derive_project_session_id, insert_user};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

struct TestApp {
    router: Router,
    allowed_primary: PathBuf,
    allowed_secondary: PathBuf,
    missing_allowed: PathBuf,
    outside_dir: PathBuf,
    _directory: TempDir,
}

fn test_app() -> TestApp {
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
    let allowed_primary = directory.path().join("repos");
    let allowed_secondary = directory.path().join("extra");
    let missing_allowed = directory.path().join("missing-root");
    let outside_dir = directory.path().join("outside");

    std::fs::create_dir_all(allowed_primary.join("zeta")).expect("zeta dir");
    std::fs::create_dir_all(allowed_primary.join("alpha").join("sub")).expect("alpha subdir");
    std::fs::create_dir_all(allowed_primary.join("alpha").join(".git")).expect("alpha git dir");
    std::fs::create_dir_all(allowed_primary.join(".hidden")).expect("hidden dir");
    std::fs::write(allowed_primary.join("README.md"), "hello").expect("readme file");

    std::fs::create_dir_all(allowed_secondary.join("beta")).expect("beta dir");
    std::fs::create_dir_all(allowed_secondary.join("alpha")).expect("duplicate alpha dir");

    std::fs::create_dir_all(outside_dir.join("nested")).expect("outside nested dir");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside_dir, allowed_primary.join("linked-outside"))
            .expect("symlink to outside dir");
    }

    let workspace_db =
        Arc::new(WorkspaceDb::open(directory.path().join("workspaces.db")).expect("workspaces db"));
    let allowed_dirs = vec![
        allowed_primary.clone(),
        allowed_secondary.clone(),
        missing_allowed.clone(),
    ];
    let config = RouterConfig::new(
        CookieSecureMode::Never,
        allowed_dirs,
        HashSet::new(),
        workspace_db,
        allowed_primary.clone(),
    )
    .with_workspace_state_dir(directory.path().join("state"));
    let router = build_router(auth, config);
    TestApp {
        router,
        allowed_primary,
        allowed_secondary,
        missing_allowed,
        outside_dir,
        _directory: directory,
    }
}

async fn send_get(app: &Router, uri: &str, cookie: &str) -> (StatusCode, Value) {
    let mut builder = Request::builder().method("GET").uri(uri);
    if !cookie.is_empty() {
        builder = builder.header(header::COOKIE, cookie);
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::empty()).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let value = serde_json::from_slice(&bytes).expect("json");
    (status, value)
}

async fn login(app: &Router) -> String {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"username": "admin", "password": "secret"}).to_string(),
                ))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .expect("set-cookie")
        .to_str()
        .expect("cookie")
        .to_string();
    cookie.split(';').next().expect("cookie pair").to_string()
}

fn encode_query_value(raw: &str) -> String {
    let mut encoded = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

#[tokio::test]
async fn path_routes_require_authentication() {
    let app = test_app();

    let (status, body) = send_get(&app.router, "/api/paths/subdirs", "").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, json!({"error": "Unauthorized"}));

    let (status, body) = send_get(&app.router, "/api/paths/validate?path=zeta", "").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, json!({"error": "Unauthorized"}));
}

#[tokio::test]
async fn subdirs_returns_sorted_unique_non_hidden_directories_only() {
    let app = test_app();
    let cookie = login(&app.router).await;

    let (status, body) = send_get(&app.router, "/api/paths/subdirs", &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "dirs": ["alpha", "beta", "zeta"],
            "allowedDirs": [
                app.allowed_primary.to_string_lossy(),
                app.allowed_secondary.to_string_lossy(),
                app.missing_allowed.to_string_lossy(),
            ],
        })
    );
}

#[tokio::test]
async fn validate_accepts_relative_and_absolute_directories_and_resolves_git_root() {
    let app = test_app();
    let cookie = login(&app.router).await;

    // Non-git relative directory name resolves to itself.
    let zeta = std::fs::canonicalize(app.allowed_primary.join("zeta")).expect("zeta canonical");
    let (status, body) = send_get(&app.router, "/api/paths/validate?path=zeta", &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "ok": true,
            "allowed": true,
            "exists": true,
            "isDirectory": true,
            "resolvedPath": zeta.to_string_lossy(),
            "workspaceRoot": zeta.to_string_lossy(),
            "projectSessionId": derive_project_session_id(&zeta.to_string_lossy()),
        })
    );

    // Subdirectory inside a git repository resolves workspaceRoot to the repository root.
    let alpha = std::fs::canonicalize(app.allowed_primary.join("alpha")).expect("alpha canonical");
    let alpha_sub = std::fs::canonicalize(app.allowed_primary.join("alpha").join("sub"))
        .expect("sub canonical");
    let uri = format!(
        "/api/paths/validate?path={}",
        encode_query_value(&alpha_sub.to_string_lossy())
    );
    let (status, body) = send_get(&app.router, &uri, &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "ok": true,
            "allowed": true,
            "exists": true,
            "isDirectory": true,
            "resolvedPath": alpha_sub.to_string_lossy(),
            "workspaceRoot": alpha.to_string_lossy(),
            "projectSessionId": derive_project_session_id(&alpha.to_string_lossy()),
        })
    );
}

#[tokio::test]
async fn validate_reports_structured_errors_and_blocks_traversal() {
    let app = test_app();
    let cookie = login(&app.router).await;
    let allowed_dirs = json!([
        app.allowed_primary.to_string_lossy(),
        app.allowed_secondary.to_string_lossy(),
        app.missing_allowed.to_string_lossy(),
    ]);

    // Missing query parameter.
    let (status, body) = send_get(&app.router, "/api/paths/validate", &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "ok": false,
            "allowed": false,
            "exists": false,
            "isDirectory": false,
            "error": "path is required",
        })
    );

    // Whitespace-only query parameter.
    let (status, body) = send_get(&app.router, "/api/paths/validate?path=%20%20", &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["error"], json!("path is required"));
    assert_eq!(body["allowed"], json!(false));

    // Existing path outside allowed_dirs.
    let outside_uri = format!(
        "/api/paths/validate?path={}",
        encode_query_value(&app.outside_dir.to_string_lossy())
    );
    let (status, body) = send_get(&app.router, &outside_uri, &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "ok": false,
            "allowed": false,
            "exists": false,
            "isDirectory": false,
            "error": "path is not allowed",
            "allowedDirs": allowed_dirs,
        })
    );

    // Non-existent traversal path escaping allowed_dirs must still be not_allowed.
    let traversal = app.allowed_primary.join("..").join("does-not-exist");
    let traversal_uri = format!(
        "/api/paths/validate?path={}",
        encode_query_value(&traversal.to_string_lossy())
    );
    let (status, body) = send_get(&app.router, &traversal_uri, &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "ok": false,
            "allowed": false,
            "exists": false,
            "isDirectory": false,
            "error": "path is not allowed",
            "allowedDirs": allowed_dirs,
        })
    );

    // Non-existent traversal through a non-existent segment must still be not_allowed.
    let nested_traversal = app
        .allowed_primary
        .join("missing")
        .join("..")
        .join("..")
        .join("does-not-exist");
    let nested_traversal_uri = format!(
        "/api/paths/validate?path={}",
        encode_query_value(&nested_traversal.to_string_lossy())
    );
    let (status, body) = send_get(&app.router, &nested_traversal_uri, &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["allowed"], json!(false));
    assert_eq!(body["error"], json!("path is not allowed"));

    #[cfg(unix)]
    {
        // Non-existent path escaping via symlink parent must still be not_allowed.
        let symlink_traversal = app
            .allowed_primary
            .join("linked-outside")
            .join("..")
            .join("does-not-exist");
        let symlink_uri = format!(
            "/api/paths/validate?path={}",
            encode_query_value(&symlink_traversal.to_string_lossy())
        );
        let (status, body) = send_get(&app.router, &symlink_uri, &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["allowed"], json!(false));
        assert_eq!(body["error"], json!("path is not allowed"));
    }

    // Missing directory strictly inside allowed_dirs.
    let missing_inside = app.allowed_primary.join("nope");
    let missing_uri = format!(
        "/api/paths/validate?path={}",
        encode_query_value(&missing_inside.to_string_lossy())
    );
    let (status, body) = send_get(&app.router, &missing_uri, &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "ok": false,
            "allowed": true,
            "exists": false,
            "isDirectory": false,
            "resolvedPath": missing_inside.to_string_lossy(),
            "error": "path does not exist",
        })
    );

    // Regular file inside allowed_dirs.
    let readme = std::fs::canonicalize(app.allowed_primary.join("README.md")).expect("readme");
    let readme_uri = format!(
        "/api/paths/validate?path={}",
        encode_query_value(&readme.to_string_lossy())
    );
    let (status, body) = send_get(&app.router, &readme_uri, &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "ok": false,
            "allowed": true,
            "exists": true,
            "isDirectory": false,
            "resolvedPath": readme.to_string_lossy(),
            "error": "path is not a directory",
        })
    );
}
