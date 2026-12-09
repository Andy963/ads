use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ads_auth::{AuthConfig, AuthService, hash_password_scrypt};
use ads_contract::issues::IssueListResponse;
use ads_http::{CookieSecureMode, GhRunner, RouterConfig, build_router};
use ads_state::{StateDb, UpsertWebProject, WorkspaceDb, insert_user, upsert_web_project};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;
use tower::ServiceExt;

const SAMPLE_ISSUE_LIST: &str = r#"[
  {
    "number": 101,
    "title": "Add dark mode toggle",
    "url": "https://github.com/Andy963/ads/issues/101",
    "state": "OPEN",
    "author": { "login": "andy" },
    "assignees": [{ "login": "andy" }, { "login": "copilot" }],
    "comments": [{ "author": { "login": "reviewer" }, "body": "Looks good", "createdAt": "2026-11-20T10:30:00Z" }],
    "updatedAt": "2026-11-20T10:00:00Z",
    "createdAt": "2026-11-19T10:00:00Z",
    "labels": [{ "name": "enhancement", "color": "a2eeef" }]
  },
  {
    "number": 102,
    "title": "Fix scroll jitter",
    "url": "https://github.com/Andy963/ads/issues/102",
    "state": "OPEN",
    "author": { "login": "andy" },
    "assignees": [],
    "comments": [],
    "updatedAt": "2026-11-20T11:00:00Z",
    "createdAt": "2026-11-19T11:00:00Z",
    "labels": [{ "name": "bug", "color": "d73a4a" }]
  },
  {
    "number": 103,
    "title": "Archive legacy flow",
    "url": "https://github.com/Andy963/ads/issues/103",
    "state": "CLOSED",
    "author": { "login": "other" },
    "assignees": [],
    "comments": [],
    "updatedAt": "2026-11-20T12:00:00Z",
    "createdAt": "2026-11-19T12:00:00Z",
    "labels": []
  }
]"#;

const REFRESHED_ISSUE_LIST: &str = r#"[
  {
    "number": 205,
    "title": "Fresh issue",
    "url": "https://github.com/Andy963/ads/issues/205",
    "state": "OPEN",
    "author": { "login": "fresh" },
    "assignees": [],
    "comments": [],
    "updatedAt": "2026-11-21T10:00:00Z",
    "createdAt": "2026-11-21T09:00:00Z",
    "labels": []
  }
]"#;

fn sample_issue_detail() -> String {
    json!({
      "number": 101,
      "title": "Add dark mode toggle",
      "url": "https://github.com/Andy963/ads/issues/101",
      "state": "OPEN",
      "author": { "login": "andy" },
      "assignees": [{ "login": "andy" }],
      "updatedAt": "2026-11-20T10:00:00Z",
      "createdAt": "2026-11-19T10:00:00Z",
      "labels": [{ "name": "enhancement", "color": "a2eeef" }],
      "body": "## Goal\nSupport system dark mode.",
      "comments": [
        {
          "author": { "login": "reviewer" },
          "body": "Please test iOS PWA.",
          "createdAt": "2026-11-20T10:30:00Z"
        }
      ]
    })
    .to_string()
}

struct MockGhRunner {
    calls: AtomicUsize,
    recorded_args: std::sync::Mutex<Vec<Vec<String>>>,
    list_response: std::sync::Mutex<Result<String, String>>,
    detail_response: std::sync::Mutex<Result<String, String>>,
}

impl MockGhRunner {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            recorded_args: std::sync::Mutex::new(Vec::new()),
            list_response: std::sync::Mutex::new(Ok(SAMPLE_ISSUE_LIST.to_string())),
            detail_response: std::sync::Mutex::new(Ok(sample_issue_detail())),
        }
    }
}

#[async_trait::async_trait]
impl GhRunner for MockGhRunner {
    async fn run(&self, args: &[String], _cwd: &Path) -> Result<String, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.recorded_args.lock().unwrap().push(args.to_vec());
        if args.contains(&"view".to_string()) {
            self.detail_response.lock().unwrap().clone()
        } else {
            self.list_response.lock().unwrap().clone()
        }
    }
}

struct BlockingGhRunner {
    calls: AtomicUsize,
    started: Notify,
    release: Notify,
}

impl BlockingGhRunner {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            started: Notify::new(),
            release: Notify::new(),
        }
    }
}

#[async_trait::async_trait]
impl GhRunner for BlockingGhRunner {
    async fn run(&self, args: &[String], _cwd: &Path) -> Result<String, String> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            self.started.notify_one();
            self.release.notified().await;
        }
        if args.contains(&"view".to_string()) {
            Ok(sample_issue_detail())
        } else {
            Ok(SAMPLE_ISSUE_LIST.to_string())
        }
    }
}

struct RefreshGhRunner {
    calls: AtomicUsize,
    first_started: Notify,
    first_release: Notify,
}

impl RefreshGhRunner {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            first_started: Notify::new(),
            first_release: Notify::new(),
        }
    }
}

#[async_trait::async_trait]
impl GhRunner for RefreshGhRunner {
    async fn run(&self, args: &[String], _cwd: &Path) -> Result<String, String> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            self.first_started.notify_one();
            self.first_release.notified().await;
        }
        if args.contains(&"view".to_string()) {
            Ok(sample_issue_detail())
        } else if call == 0 {
            Ok(SAMPLE_ISSUE_LIST.to_string())
        } else {
            Ok(REFRESHED_ISSUE_LIST.to_string())
        }
    }
}

struct TestContext<R> {
    router: Router,
    runner: Arc<R>,
    cookie: String,
    _directory: TempDir,
}

async fn setup_app<R>(runner: Arc<R>) -> TestContext<R>
where
    R: GhRunner + 'static,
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

    let conn = db.connect().expect("conn");
    upsert_web_project(
        &conn,
        UpsertWebProject {
            user_id: "user-1",
            project_id: "p1",
            workspace_root: "/repo/p1",
            name: "Project 1",
            chat_session_id: Some("main"),
        },
        1_700_000_000,
    )
    .expect("upsert project");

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
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    let workspace_db =
        Arc::new(WorkspaceDb::open(directory.path().join("workspaces.db")).expect("workspaces db"));
    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![workspace.clone()],
        HashSet::new(),
        workspace_db,
        workspace.clone(),
    )
    .with_gh_runner(runner.clone());

    let router = build_router(auth, config);
    let cookie = login(&router).await;

    TestContext {
        router,
        runner,
        cookie,
        _directory: directory,
    }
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
    response
        .headers()
        .get(header::SET_COOKIE)
        .expect("cookie")
        .to_str()
        .expect("utf8")
        .to_string()
}

async fn send_request(app: &Router, uri: &str, cookie: Option<&str>) -> (StatusCode, Value) {
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(c) = cookie {
        builder = builder.header(header::COOKIE, c);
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
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

#[tokio::test]
async fn list_issues_requires_authentication() {
    let ctx = setup_app(Arc::new(MockGhRunner::new())).await;
    let (status, _) = send_request(&ctx.router, "/api/issues?projectId=p1", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn list_issues_passes_filters_and_paginates_with_cursor() {
    let ctx = setup_app(Arc::new(MockGhRunner::new())).await;
    let (status, body) = send_request(
        &ctx.router,
        "/api/issues?projectId=p1&state=all&involvement=assignee&label=bug,enhancement&author=andy&limit=2",
        Some(&ctx.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let parsed: IssueListResponse = serde_json::from_value(body).expect("parse list");
    assert_eq!(parsed.items.len(), 2);
    assert_eq!(parsed.items[0].number, 101);
    assert_eq!(parsed.items[0].repository, "Andy963/ads");
    assert_eq!(parsed.items[0].assignees, vec!["andy", "copilot"]);
    assert_eq!(parsed.items[0].comments_count, 1);
    assert_eq!(parsed.items[1].number, 102);
    assert!(parsed.next_cursor.is_some());
    assert!(!parsed.partial);

    let args = ctx.runner.recorded_args.lock().unwrap().clone();
    assert_eq!(args.len(), 1);
    assert_eq!(args[0][0], "issue");
    assert_eq!(args[0][1], "list");
    assert!(args[0].windows(2).any(|w| w == ["--state", "all"]));
    let search_idx = args[0]
        .iter()
        .position(|a| a == "--search")
        .expect("search flag");
    let search = &args[0][search_idx + 1];
    assert!(search.contains("assignee:@me"));
    assert!(search.contains("label:\"bug\""));
    assert!(search.contains("label:\"enhancement\""));
    assert!(search.contains("author:\"andy\""));

    let cursor = parsed.next_cursor.unwrap();
    let (status2, body2) = send_request(
        &ctx.router,
        &format!(
            "/api/issues?projectId=p1&state=all&involvement=assignee&label=bug,enhancement&author=andy&limit=2&cursor={cursor}"
        ),
        Some(&ctx.cookie),
    )
    .await;
    assert_eq!(status2, StatusCode::OK);
    let page2: IssueListResponse = serde_json::from_value(body2).expect("parse page2");
    assert_eq!(page2.items.len(), 1);
    assert_eq!(page2.items[0].number, 103);
    assert!(page2.next_cursor.is_none());
}

#[tokio::test]
async fn list_issues_validates_filters_and_cursors() {
    let ctx = setup_app(Arc::new(MockGhRunner::new())).await;

    let (status, _) = send_request(
        &ctx.router,
        "/api/issues?projectId=p1&state=merged",
        Some(&ctx.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = send_request(
        &ctx.router,
        "/api/issues?projectId=p1&involvement=review-requested",
        Some(&ctx.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = send_request(
        &ctx.router,
        "/api/issues?projectId=p1&cursor=not-valid-base64!!!",
        Some(&ctx.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let huge_cursor = URL_SAFE_NO_PAD.encode(r#"{"offset":99999}"#);
    let (status, _) = send_request(
        &ctx.router,
        &format!("/api/issues?projectId=p1&cursor={huge_cursor}"),
        Some(&ctx.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn list_issues_caches_and_deduplicates_in_flight_requests() {
    let runner = Arc::new(BlockingGhRunner::new());
    let ctx = setup_app(runner.clone()).await;

    let router_a = ctx.router.clone();
    let cookie_a = ctx.cookie.clone();
    let task_a = tokio::spawn(async move {
        send_request(&router_a, "/api/issues?projectId=p1", Some(&cookie_a)).await
    });

    runner.started.notified().await;

    let router_b = ctx.router.clone();
    let cookie_b = ctx.cookie.clone();
    let task_b = tokio::spawn(async move {
        send_request(&router_b, "/api/issues?projectId=p1", Some(&cookie_b)).await
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    runner.release.notify_one();

    let (status_a, _) = task_a.await.unwrap();
    let (status_b, _) = task_b.await.unwrap();
    assert_eq!(status_a, StatusCode::OK);
    assert_eq!(status_b, StatusCode::OK);
    assert_eq!(runner.calls.load(Ordering::SeqCst), 1);

    // Subsequent call within TTL hits cache without calling gh again.
    let (status_c, _) = send_request(&ctx.router, "/api/issues?projectId=p1", Some(&ctx.cookie)).await;
    assert_eq!(status_c, StatusCode::OK);
    assert_eq!(runner.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn refresh_invalidates_stale_in_flight_issue_list() {
    let runner = Arc::new(RefreshGhRunner::new());
    let ctx = setup_app(runner.clone()).await;

    let router_a = ctx.router.clone();
    let cookie_a = ctx.cookie.clone();
    let stale_task = tokio::spawn(async move {
        send_request(&router_a, "/api/issues?projectId=p1", Some(&cookie_a)).await
    });

    runner.first_started.notified().await;

    let (status_refresh, body_refresh) = send_request(
        &ctx.router,
        "/api/issues?projectId=p1&refresh=1",
        Some(&ctx.cookie),
    )
    .await;
    assert_eq!(status_refresh, StatusCode::OK);
    assert_eq!(body_refresh["items"][0]["number"], 205);

    runner.first_release.notify_one();
    let (status_stale, _) = stale_task.await.unwrap();
    assert_eq!(status_stale, StatusCode::OK);

    // Cached entry must stay the refreshed list, not overwritten by the stale in-flight response.
    let (status_after, body_after) =
        send_request(&ctx.router, "/api/issues?projectId=p1", Some(&ctx.cookie)).await;
    assert_eq!(status_after, StatusCode::OK);
    assert_eq!(body_after["items"][0]["number"], 205);
}

#[tokio::test]
async fn issue_detail_returns_body_comments_and_handles_upstream_error() {
    let ctx = setup_app(Arc::new(MockGhRunner::new())).await;

    let (status, body) = send_request(
        &ctx.router,
        "/api/issues/101?projectId=p1",
        Some(&ctx.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["item"]["number"], 101);
    assert_eq!(body["item"]["body"], "## Goal\nSupport system dark mode.");
    assert_eq!(body["item"]["comments"][0]["author"], "reviewer");
    assert_eq!(body["item"]["comments"][0]["body"], "Please test iOS PWA.");

    // Invalid number -> 400
    let (bad_status, _) = send_request(
        &ctx.router,
        "/api/issues/0?projectId=p1",
        Some(&ctx.cookie),
    )
    .await;
    assert_eq!(bad_status, StatusCode::BAD_REQUEST);

    // Upstream failure -> 502 with error payload
    *ctx.runner.detail_response.lock().unwrap() = Err("gh auth expired".to_string());
    let (err_status, err_body) = send_request(
        &ctx.router,
        "/api/issues/999?projectId=p1",
        Some(&ctx.cookie),
    )
    .await;
    assert_eq!(err_status, StatusCode::BAD_GATEWAY);
    assert_eq!(err_body["error"], "gh auth expired");
}
