use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ads_acp::{
    ACP_THREAD_NAMESPACE, AGY_HOST_CLI_DIR_NAME, AcpDriver, AgyDriver, ConfigOptionsState,
    DesiredConfigAlignment,
};
use ads_auth::{AuthConfig, AuthService, hash_password_scrypt};
use ads_http::{
    AGY_DEFAULT_ACCOUNT_ID, AGY_DEFAULT_AGENT_ID, AGY_USAGE_QUOTA_NAMESPACE, CODEX_AGENT_ID,
    CookieSecureMode, LANE_AGENT_NAMESPACE, NATIVE_AGENT_ID, RouterConfig, RoutingPromptRunner,
    RuntimeRegistry, RuntimeRegistryConfig, WebSocketConfig, WebSocketHub, build_router,
};
use ads_runtime::scheduler::{ScheduleExecuteFuture, ScheduleExecutor, SchedulerExecutionInput};
use ads_runtime::{
    LaneTurn, LaneTurnKey, LaneTurnKind, PromptQueueFuture, PromptQueueRunOutcome,
    PromptQueueRunner, PromptRunContext,
};
use ads_state::{
    HistoryStore, StateDb, StateResult, WEB_ACTIONS_NAMESPACE, WorkspaceDb, insert_user,
};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tower::ServiceExt;

struct RecordingNativeRunner {
    calls: Mutex<Vec<String>>,
    aborted: Mutex<Vec<String>>,
}

impl RecordingNativeRunner {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            aborted: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("calls lock").clone()
    }

    fn aborted(&self) -> Vec<String> {
        self.aborted.lock().expect("aborted lock").clone()
    }
}

impl PromptQueueRunner for RecordingNativeRunner {
    fn run_lane_turn<'a>(
        &'a self,
        entry: LaneTurn,
        context: PromptRunContext,
    ) -> PromptQueueFuture<'a, StateResult<PromptQueueRunOutcome>> {
        Box::pin(async move {
            let text = entry
                .payload
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            self.calls.lock().expect("calls lock").push(text.clone());
            if text.contains("[fail-native]") {
                let message = "Native upstream request failed with status 400: simulated failure";
                context.emit(json!({
                    "type": "error",
                    "clientMessageId": entry.client_message_id,
                    "message": message,
                    "outcome": "failed",
                }));
                return Ok(PromptQueueRunOutcome::failure(message.to_string()));
            }
            let reply = format!("native-echo: {text}");
            context.emit(json!({
                "type": "result",
                "ok": true,
                "output": reply,
                "activeAgentId": NATIVE_AGENT_ID,
                "client_message_id": entry.client_message_id,
            }));
            Ok(PromptQueueRunOutcome::success())
        })
    }

    fn abort_lane_turn(&self, entry: &LaneTurn) {
        self.aborted
            .lock()
            .expect("aborted lock")
            .push(entry.client_message_id.clone());
    }
}

impl ScheduleExecutor for RecordingNativeRunner {
    fn execute<'a>(&'a self, input: SchedulerExecutionInput) -> ScheduleExecuteFuture<'a> {
        Box::pin(async move { Ok(format!("scheduled-ok: {}", input.prompt)) })
    }
}

fn write_mock_agy_script(dir: &Path) -> PathBuf {
    let script_path = dir.join("mock-agy.py");
    let script = r#"#!/usr/bin/env python3
import json, os, sys

args = sys.argv[1:]
if "--version" in args:
    print("1.5.18")
    sys.exit(0)

if "--login" in args:
    print("Please visit the following URL to authorize the application:", flush=True)
    print("https://accounts.google.com/o/oauth2/auth?response_type=code&state=teststate&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback", flush=True)
    line = sys.stdin.readline().strip()
    if line == "ok-code":
        home = os.environ.get("GEMINI_HOME")
        if home:
            cli_dir = os.path.join(home, "antigravity-cli")
            os.makedirs(cli_dir, exist_ok=True)
            with open(os.path.join(cli_dir, "antigravity-oauth-token"), "w") as fh:
                json.dump({
                    "token": "super-secret-oauth-token",
                    "auth_method": "oauth-personal",
                    "id_token_email": "work.user@example.com"
                }, fh)
        print("Authentication successful.", flush=True)
        sys.exit(0)
    print("Invalid authorization code", file=sys.stderr, flush=True)
    sys.exit(1)

def is_authenticated():
    home = os.environ.get("GEMINI_HOME", "").strip()
    if not home:
        return False
    cli_dir = os.path.join(home, "antigravity-cli")
    return (
        os.path.exists(os.path.join(cli_dir, "antigravity-oauth-token"))
        or os.path.exists(os.path.join(cli_dir, "oauth_creds.json"))
    )

def current_account_email():
    home = os.environ.get("GEMINI_HOME", "").strip()
    if not home:
        return "unknown"
    token_path = os.path.join(home, "antigravity-cli", "antigravity-oauth-token")
    try:
        with open(token_path) as fh:
            data = json.load(fh)
        email = str(data.get("id_token_email") or "").strip()
        if email:
            return email
    except Exception:
        pass
    return "unknown"

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

current_model = "gemini-2.5-pro"
current_thought = "medium"
session_counter = 0

def build_config_options():
    return [
        {
            "id": "model",
            "name": "Model",
            "category": "model",
            "type": "select",
            "currentValue": current_model,
            "options": [
                {"value": "gemini-2.5-pro", "name": "Gemini 2.5 Pro"},
                {"value": "gemini-2.5-flash", "name": "Gemini 2.5 Flash"}
            ]
        },
        {
            "id": "thought_level",
            "name": "Thinking",
            "category": "thought_level",
            "type": "select",
            "currentValue": current_thought,
            "options": [
                {"value": "low", "name": "Low"},
                {"value": "medium", "name": "Medium"},
                {"value": "high", "name": "High"}
            ]
        }
    ]

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "antigravity", "version": "1.5.18"},
                "agentCapabilities": {},
                "authMethods": [{"id": "oauth-personal", "name": "Google OAuth"}]
            }
        })
    elif method == "session/new":
        if not is_authenticated():
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32000, "message": "Authentication required"}
            })
            continue
        current_model = "gemini-2.5-pro"
        current_thought = "medium"
        session_counter += 1
        sid = f"agy-sess-{current_account_email()}-{os.getpid()}-{session_counter}"
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": sid,
                "_meta": {
                    "antigravity": {
                        "tier": {
                            "id": "g1-pro-tier",
                            "name": "Google AI Pro"
                        }
                    }
                },
                "configOptions": build_config_options()
            }
        })
    elif method == "session/resume":
        params = msg.get("params") or {}
        sid = str(params.get("sessionId") or "")
        expected_prefix = f"agy-sess-{current_account_email()}-"
        if not is_authenticated() or not sid.startswith(expected_prefix):
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {
                    "code": -32000,
                    "message": "Authentication required: session belongs to another account"
                }
            })
            continue
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": sid,
                "configOptions": build_config_options()
            }
        })
    elif method == "session/set_config_option":
        params = msg.get("params") or {}
        cid = params.get("configId")
        val = params.get("value")
        if cid == "model":
            if val not in ("gemini-2.5-pro", "gemini-2.5-flash"):
                send({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": -32602, "message": f"Invalid params: unknown model {val}"}
                })
                continue
            current_model = val
        elif cid == "thought_level":
            current_thought = str(val)
        send({"jsonrpc": "2.0", "id": req_id, "result": {"configOptions": []}})
    elif method == "session/set_mode":
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "session/prompt":
        params = msg.get("params") or {}
        session_id = params.get("sessionId", "agy-sess-1")
        blocks = params.get("prompt") or []
        text = " ".join(b.get("text", "") for b in blocks if isinstance(b, dict))
        reply = (
            json.dumps({
                "status": "PASS",
                "summary": f"Mock Agy reviewer pass (profile=host-default, model={current_model}, thought={current_thought})",
                "defects": []
            })
            if "Review runtime protocol:" in text
            else f"{text} [via-mock-agy]"
        )
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": reply}
                }
            }
        })
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"stopReason": "end_turn"}
        })
    elif req_id is not None:
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
"#;
    fs::write(&script_path, script).expect("write mock agy script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&script_path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("chmod");
    }
    script_path
}

struct TestRuntimeFixture {
    app: Router,
    db: StateDb,
    state_dir: PathBuf,
    host_gemini_dir: PathBuf,
    registry: Arc<RuntimeRegistry>,
    native_runner: Arc<RecordingNativeRunner>,
    _dir: TempDir,
}

fn seed_host_agy_credentials(host_gemini_dir: &Path, email: &str, token: &str) {
    let cli_dir = host_gemini_dir.join(AGY_HOST_CLI_DIR_NAME);
    let brain_dir = cli_dir.join("brain").join("host-conv-1");
    fs::create_dir_all(&brain_dir).expect("host brain dir");
    fs::write(cli_dir.join("settings.json"), r#"{"theme":"dark"}"#).expect("host settings");
    fs::write(brain_dir.join("transcript.jsonl"), "{\"step\":0}\n").expect("host brain file");
    fs::write(
        cli_dir.join("antigravity-oauth-token"),
        json!({
            "token": token,
            "auth_method": "oauth-personal",
            "id_token_email": email,
        })
        .to_string(),
    )
    .expect("host oauth token");
}

fn build_runtime_fixture() -> TestRuntimeFixture {
    let dir = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");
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
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let host_gemini_dir = dir.path().join("host-gemini");
    seed_host_agy_credentials(&host_gemini_dir, "host.user@example.com", "host-secret-tok");
    let workspace_db =
        Arc::new(WorkspaceDb::open(dir.path().join("workspaces.db")).expect("workspaces db"));

    let mock_agy = write_mock_agy_script(dir.path());
    let native_runner = Arc::new(RecordingNativeRunner::new());

    let mut reg_cfg = RuntimeRegistryConfig::new(db.clone(), state_dir.clone(), workspace.clone());
    reg_cfg.preferred_default_agent_id = NATIVE_AGENT_ID.to_string();
    reg_cfg.native_runner = Some(native_runner.clone());
    reg_cfg.native_scheduler = Some(native_runner.clone());
    reg_cfg.codex_acp_binary = dir
        .path()
        .join("definitely-missing-codex-acp-bin")
        .to_string_lossy()
        .to_string();
    reg_cfg.agy_binary = mock_agy.to_string_lossy().to_string();
    reg_cfg.agy_probe_timeout = Duration::from_secs(10);
    reg_cfg.agy_host_gemini_dir = Some(host_gemini_dir.clone());

    let registry = RuntimeRegistry::new(reg_cfg);
    let routing_runner = Arc::new(RoutingPromptRunner::new(Arc::clone(&registry)));
    let ws_hub = Arc::new(WebSocketHub::new(WebSocketConfig::default()));

    let mut origins = HashSet::new();
    origins.insert("http://localhost".to_string());
    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![workspace.clone()],
        origins,
        workspace_db,
        workspace,
    )
    .with_workspace_state_dir(state_dir.clone())
    .with_websocket_hub(ws_hub)
    .with_prompt_queue_runner(routing_runner)
    .with_runtime_registry(Arc::clone(&registry));

    let app = build_router(auth, config);
    TestRuntimeFixture {
        app,
        db,
        state_dir,
        host_gemini_dir,
        registry,
        native_runner,
        _dir: dir,
    }
}

async fn response_json(response: axum::response::Response) -> Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("json body")
}

async fn login_cookie(app: &Router) -> String {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ORIGIN, "http://localhost")
                .body(Body::from(r#"{"username":"admin","password":"secret"}"#))
                .expect("login"),
        )
        .await
        .expect("login response");
    assert_eq!(response.status(), StatusCode::OK);
    response
        .headers()
        .get(header::SET_COOKIE)
        .expect("set-cookie")
        .to_str()
        .expect("cookie str")
        .split(';')
        .next()
        .expect("cookie pair")
        .to_string()
}

async fn authed_request(
    app: &Router,
    method: &str,
    uri: &str,
    cookie: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::COOKIE, cookie)
        .header(header::ORIGIN, "http://localhost");
    let req_body = match body {
        Some(value) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(builder.body(req_body).expect("authed request"))
        .await
        .expect("authed response");
    let status = response.status();
    let json_body = response_json(response).await;
    (status, json_body)
}

#[tokio::test]
async fn startup_probe_lists_runtimes_and_merges_discovered_agy_models_into_api_models() {
    let fixture = build_runtime_fixture();

    // Unauthenticated request must be rejected.
    let unauth = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/runtimes")
                .body(Body::empty())
                .expect("unauth request"),
        )
        .await
        .expect("unauth response");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    fixture.registry.probe_all().await;
    let cookie = login_cookie(&fixture.app).await;

    let runtimes_resp = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/runtimes")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .expect("runtimes request"),
        )
        .await
        .expect("runtimes response");
    assert_eq!(runtimes_resp.status(), StatusCode::OK);
    let snapshot = response_json(runtimes_resp).await;
    assert_eq!(snapshot["activeAgentId"], NATIVE_AGENT_ID);
    let agents = snapshot["agents"].as_array().expect("agents array");
    let native = agents
        .iter()
        .find(|a| a["id"] == NATIVE_AGENT_ID)
        .expect("native");
    assert_eq!(native["ready"], true);
    let codex = agents
        .iter()
        .find(|a| a["id"] == CODEX_AGENT_ID)
        .expect("codex");
    assert_eq!(codex["ready"], false);
    let agy = agents
        .iter()
        .find(|a| a["id"] == AGY_DEFAULT_AGENT_ID)
        .expect("host-default agy");
    assert_eq!(agy["name"], "Antigravity");
    assert_eq!(agy["kind"], "agy");
    assert_eq!(agy["accountId"], AGY_DEFAULT_ACCOUNT_ID);
    assert_eq!(agy["authMethod"], "oauth-personal");
    assert!(agy.get("isDefault").is_none());
    assert_eq!(agy["ready"], true);
    assert_eq!(agy["version"], "1.5.18");
    assert_eq!(agy["accountEmail"], "host.user@example.com");

    // GET /api/models merges discovered agy models with allowedAgents & reasoningEfforts.
    let models_resp = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/models")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .expect("models request"),
        )
        .await
        .expect("models response");
    assert_eq!(models_resp.status(), StatusCode::OK);
    let models = response_json(models_resp).await;
    let models = models.as_array().expect("models array");
    let pro = models
        .iter()
        .find(|m| m["modelId"] == "gemini-2.5-pro")
        .expect("gemini-2.5-pro discovered");
    assert_eq!(pro["provider"], "antigravity");
    assert_eq!(
        pro["configJson"]["allowedAgents"],
        json!([AGY_DEFAULT_AGENT_ID])
    );
    assert_eq!(
        pro["configJson"]["reasoningEfforts"],
        json!(["low", "medium", "high"])
    );

    fixture.registry.shutdown_all().await;
}

#[tokio::test]
async fn single_host_default_agy_oauth_login_logout_refresh_and_removed_multi_account_routes() {
    let fixture = build_runtime_fixture();
    fixture.registry.probe_all().await;
    let cookie = login_cookie(&fixture.app).await;

    // 1. Multi-account CRUD routes are removed (405 / 404).
    let create_resp = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/runtimes/agy/accounts")
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "http://localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"authMethod":"oauth-personal"}"#))
                .expect("create req"),
        )
        .await
        .expect("create resp");
    assert_eq!(create_resp.status(), StatusCode::METHOD_NOT_ALLOWED);

    let delete_resp = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/runtimes/agy/accounts/default")
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "http://localhost")
                .body(Body::empty())
                .expect("delete req"),
        )
        .await
        .expect("delete resp");
    assert_eq!(delete_resp.status(), StatusCode::NOT_FOUND);

    let set_default_resp = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/runtimes/agy/accounts/default/default")
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "http://localhost")
                .body(Body::empty())
                .expect("set default req"),
        )
        .await
        .expect("set default resp");
    assert_eq!(set_default_resp.status(), StatusCode::NOT_FOUND);

    // Unknown account IDs return 404.
    let (status, _) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts/nonexistent/refresh",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Disallowed CSRF Origin must be rejected with 403 Forbidden.
    let csrf_resp = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/runtimes/refresh")
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "https://evil.example")
                .body(Body::empty())
                .expect("csrf req"),
        )
        .await
        .expect("csrf resp");
    assert_eq!(csrf_resp.status(), StatusCode::FORBIDDEN);

    // 2. GET /api/runtimes/agy/accounts always returns the single host-default OAuth account.
    let (status, accounts_body) = authed_request(
        &fixture.app,
        "GET",
        "/api/runtimes/agy/accounts",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{accounts_body}");
    let accounts = accounts_body.as_array().expect("accounts array");
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0]["id"], AGY_DEFAULT_ACCOUNT_ID);
    assert_eq!(accounts[0]["agentId"], AGY_DEFAULT_AGENT_ID);
    assert_eq!(accounts[0]["authMethod"], "oauth-personal");
    assert_eq!(accounts[0]["ready"], true);
    assert_eq!(accounts[0]["accountEmail"], "host.user@example.com");
    assert_eq!(accounts[0]["label"], "host.user@example.com");
    assert_eq!(accounts[0]["tier"], "Pro");
    assert!(
        !fixture.state_dir.join("providers").join("agy").exists(),
        "isolated providers/agy directory must never be created"
    );

    // 3. Logout removes host token file while preserving host settings and brain history.
    let host_cli_dir = fixture.host_gemini_dir.join(AGY_HOST_CLI_DIR_NAME);
    let host_token_path = host_cli_dir.join("antigravity-oauth-token");
    assert!(host_token_path.exists());

    let (status, logged_out) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts/default/logout",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{logged_out}");
    assert_eq!(logged_out["ready"], false);
    assert_eq!(logged_out["status"], "authentication_required");
    assert_eq!(logged_out["label"], "Google OAuth");
    assert!(logged_out.get("accountEmail").is_none());
    assert!(logged_out.get("tier").is_none());
    assert!(
        !host_token_path.exists(),
        "logout must remove host OAuth token"
    );
    assert_eq!(
        fs::read_to_string(host_cli_dir.join("settings.json")).expect("host settings preserved"),
        r#"{"theme":"dark"}"#
    );
    assert_eq!(
        fs::read_to_string(
            host_cli_dir
                .join("brain")
                .join("host-conv-1")
                .join("transcript.jsonl")
        )
        .expect("host brain preserved"),
        "{\"step\":0}\n"
    );

    let (status, refreshed_unauth) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts/default/refresh",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{refreshed_unauth}");
    assert_eq!(refreshed_unauth["ready"], false);
    assert_eq!(refreshed_unauth["status"], "authentication_required");

    // 4. Headless OAuth login start -> bad code rejected without killing flow -> valid code completes.
    let (status, started) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/start",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    assert_eq!(started["accountId"], AGY_DEFAULT_ACCOUNT_ID);
    assert_eq!(started["agentId"], AGY_DEFAULT_AGENT_ID);
    assert!(
        started["authorizationUrl"]
            .as_str()
            .expect("auth url")
            .starts_with("https://accounts.google.com/o/oauth2/auth?")
    );

    let (bad_status, _) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/complete",
        &cookie,
        Some(json!({ "code": "https://evil.example/cb?code=x&state=wrong" })),
    )
    .await;
    assert_eq!(bad_status, StatusCode::BAD_REQUEST);

    let (status, completed) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/complete",
        &cookie,
        Some(json!({ "code": "ok-code" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    assert_eq!(completed["ready"], true);
    assert_eq!(completed["modelCount"], 2);
    assert_eq!(completed["loginPending"], false);
    assert_eq!(completed["accountEmail"], "work.user@example.com");
    assert_eq!(completed["label"], "work.user@example.com");
    assert_eq!(completed["tier"], "Pro");
    assert!(!completed.to_string().contains("super-secret-oauth-token"));
    assert!(
        host_token_path.exists(),
        "OAuth login must write token directly into host antigravity-cli directory"
    );

    // 5. Cancel login flow works cleanly.
    let (status, _) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/start",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, cancelled) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/cancel",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["success"], true);

    fixture.registry.shutdown_all().await;
}

async fn recv_json_frame(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(item) = ws.next().await {
            let msg = item.expect("ws msg");
            if let Message::Text(text) = msg {
                return serde_json::from_str::<Value>(&text).expect("json ws frame");
            }
        }
        panic!("websocket closed before expected frame");
    })
    .await
    .expect("ws frame timeout")
}

async fn recv_frame_of_type(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    expected_type: &str,
) -> Value {
    for _ in 0..20 {
        let frame = recv_json_frame(ws).await;
        if frame["type"] == expected_type {
            return frame;
        }
    }
    panic!("did not receive frame of type '{expected_type}'");
}

#[tokio::test]
async fn ws_set_agent_persists_per_lane_and_routes_prompts_dynamically() {
    let fixture = build_runtime_fixture();
    fixture.registry.probe_all().await;
    let cookie = login_cookie(&fixture.app).await;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let app = fixture.app.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let ws_url = format!("ws://{addr}/ws?session=proj-1&chat_session_id=main");
    let connect_ws = || {
        let req = Request::builder()
            .method("GET")
            .uri(&ws_url)
            .header(header::HOST, addr.to_string())
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "websocket")
            .header(header::SEC_WEBSOCKET_VERSION, "13")
            .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
            .header(
                header::SEC_WEBSOCKET_PROTOCOL,
                "ads-session.proj-1, ads-chat.main",
            )
            .header(header::COOKIE, &cookie)
            .header(header::ORIGIN, "http://localhost")
            .body(())
            .expect("ws req");
        connect_async(req)
    };

    let (mut ws, _) = connect_ws().await.expect("ws connect");
    let welcome = recv_frame_of_type(&mut ws, "welcome").await;
    assert_eq!(welcome["activeAgentId"], NATIVE_AGENT_ID);

    let agents_frame = recv_frame_of_type(&mut ws, "agents").await;
    assert_eq!(agents_frame["activeAgentId"], NATIVE_AGENT_ID);

    // Reject switching to unready codex runtime.
    ws.send(Message::Text(
        json!({ "type": "set_agent", "payload": { "agentId": CODEX_AGENT_ID } })
            .to_string()
            .into(),
    ))
    .await
    .expect("send set_agent codex");
    let err_frame = recv_frame_of_type(&mut ws, "error").await;
    assert_eq!(err_frame["type"], "error");
    let revert_agents = recv_frame_of_type(&mut ws, "agents").await;
    assert_eq!(revert_agents["activeAgentId"], NATIVE_AGENT_ID);

    // Switch via legacy `agy` alias -> resolves dynamically to the current default isolated account.
    let expected_default_agy = fixture
        .registry
        .resolve_runtime_agent_id(AGY_DEFAULT_AGENT_ID)
        .expect("default agy runtime id");
    ws.send(Message::Text(
        json!({ "type": "set_agent", "payload": { "agentId": AGY_DEFAULT_AGENT_ID } })
            .to_string()
            .into(),
    ))
    .await
    .expect("send set_agent agy");
    let switched = recv_frame_of_type(&mut ws, "agents").await;
    assert_eq!(switched["activeAgentId"], expected_default_agy);

    // Send a prompt -> routed to mock `agy`.
    ws.send(Message::Text(
        json!({
            "type": "prompt",
            "client_message_id": "cm-agy-1",
            "payload": { "text": "hello antigravity", "model": "gemini-2.5-pro" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send agy prompt");

    let mut saw_agy_result = false;
    for _ in 0..30 {
        let frame = recv_json_frame(&mut ws).await;
        if frame["type"] == "error" {
            panic!("unexpected ws error during agy prompt: {frame}");
        }
        let matches_id =
            frame["client_message_id"] == "cm-agy-1" || frame["clientMessageId"] == "cm-agy-1";
        if frame["type"] == "result" && matches_id {
            assert_eq!(frame["activeAgentId"], expected_default_agy);
            assert!(
                frame["output"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("[via-mock-agy]")
            );
            saw_agy_result = true;
            break;
        }
    }
    assert!(saw_agy_result, "expected result frame from mock agy");
    drop(ws);

    // Reconnect on the same lane: persisted `agy` preference must survive reconnect.
    let (mut ws2, _) = connect_ws().await.expect("ws2 connect");
    let welcome2 = recv_json_frame(&mut ws2).await;
    assert_eq!(welcome2["type"], "welcome");
    assert_eq!(welcome2["activeAgentId"], expected_default_agy);

    // Drain initial agents/history frames until we switch back to `native`.
    ws2.send(Message::Text(
        json!({ "type": "set_agent", "payload": { "agentId": NATIVE_AGENT_ID } })
            .to_string()
            .into(),
    ))
    .await
    .expect("switch back to native");

    let mut switched_native = false;
    for _ in 0..10 {
        let frame = recv_json_frame(&mut ws2).await;
        if frame["type"] == "agents" && frame["activeAgentId"] == NATIVE_AGENT_ID {
            switched_native = true;
            break;
        }
    }
    assert!(switched_native, "expected agents frame switching to native");

    // Send follow-up prompt -> routed to Native runner on the same lane.
    ws2.send(Message::Text(
        json!({
            "type": "prompt",
            "client_message_id": "cm-native-2",
            "payload": { "text": "follow up native" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send native prompt");

    let mut saw_native_result = false;
    for _ in 0..30 {
        let frame = recv_json_frame(&mut ws2).await;
        if frame["type"] == "error" {
            panic!("unexpected ws error during native prompt: {frame}");
        }
        let matches_id = frame["client_message_id"] == "cm-native-2"
            || frame["clientMessageId"] == "cm-native-2";
        if frame["type"] == "result" && matches_id {
            assert_eq!(frame["activeAgentId"], NATIVE_AGENT_ID);
            assert_eq!(frame["output"], "native-echo: follow up native");
            saw_native_result = true;
            break;
        }
    }
    assert!(
        saw_native_result,
        "expected result frame from native runner"
    );
    assert_eq!(
        fixture.native_runner.calls(),
        vec!["follow up native".to_string()]
    );

    // Verify shared HistoryStore holds the agy turn for ADR 0028 continuity.
    let conn = fixture.db.connect().expect("db conn");
    let history = HistoryStore::new(WEB_ACTIONS_NAMESPACE, 200, 100_000);
    let entries = history
        .get(&conn, "user-1::proj-1::main")
        .expect("history entries");
    assert!(
        entries
            .iter()
            .any(|e| e.role == "ai" && e.text.contains("[via-mock-agy]"))
    );

    drop(ws2);
    server.abort();
    fixture.registry.shutdown_all().await;
}

#[tokio::test]
async fn handoff_turns_abort_scheduler_model_collision_and_multiplexed_broadcast() {
    let fixture = build_runtime_fixture();
    fixture.registry.probe_all().await;

    // 1. Model ID collision prefixing (`agy:`) and AgyDriver stripping in map_model_id / resolve_alignment.
    let mut existing_ids = HashSet::new();
    existing_ids.insert("gemini-2.5-pro".to_string());
    let merged = fixture.registry.discovered_agy_models(&existing_ids);
    let collided = merged
        .iter()
        .find(|m| m.model_id == "gemini-2.5-pro")
        .expect("collided model");
    assert_eq!(collided.id, "agy:gemini-2.5-pro");
    let driver = AgyDriver::from_env();
    assert_eq!(driver.map_model_id("agy:gemini-2.5-pro"), "gemini-2.5-pro");
    let aligned = driver.resolve_alignment(
        &ConfigOptionsState::default(),
        None,
        DesiredConfigAlignment {
            model: Some("agy:gemini-2.5-pro".to_string()),
            ..DesiredConfigAlignment::default()
        },
    );
    assert_eq!(aligned.model.as_deref(), Some("gemini-2.5-pro"));

    // 2. Turn without explicit `agentId` routes to the lane's default ready runtime (`native`).
    let routing = RoutingPromptRunner::new(Arc::clone(&fixture.registry));
    let mut default_payload = serde_json::Map::new();
    default_payload.insert("text".to_string(), json!("default route prompt"));
    let routed_turn = LaneTurn {
        kind: LaneTurnKind::UserPrompt,
        key: LaneTurnKey::PromptQueue(42),
        client_message_id: "prompt-42".to_string(),
        auth_user_id: "user-1".to_string(),
        user_id: 1,
        session_id: "proj-1".to_string(),
        chat_session_id: "acopilot".to_string(),
        history_key: "user-1::proj-1::acopilot".to_string(),
        logical_history_key: "user-1::proj-1::acopilot".to_string(),
        lane_namespace: ads_state::WEB_ACOPILOT_NAMESPACE.to_string(),
        lane_generation: 1,
        workspace_root: "/tmp/ws".to_string(),
        payload: default_payload,
        history_display_text: None,
        created_at: 1_000,
        started_at: None,
    };
    let emitted = Arc::new(Mutex::new(Vec::<Value>::new()));
    let emitted_clone = Arc::clone(&emitted);
    let outcome = routing
        .run_lane_turn(
            routed_turn.clone(),
            PromptRunContext::new(Arc::new(move |val| {
                emitted_clone.lock().expect("emitted").push(val);
            })),
        )
        .await
        .expect("routed run");
    assert!(outcome.ok);
    assert_eq!(
        fixture.native_runner.calls(),
        vec!["default route prompt".to_string()]
    );

    // 3. abort_lane_turn & ScheduleExecutor resolution (native, agy, and unready codex fallback).
    routing.abort_lane_turn(&routed_turn);
    assert_eq!(
        fixture.native_runner.aborted(),
        vec!["prompt-42".to_string()]
    );
    assert!(
        fixture
            .registry
            .schedule_executor_for(Some(NATIVE_AGENT_ID))
            .is_some()
    );
    assert!(
        fixture
            .registry
            .schedule_executor_for(Some(AGY_DEFAULT_AGENT_ID))
            .is_some()
    );
    assert!(
        fixture
            .registry
            .schedule_executor_for(Some(CODEX_AGENT_ID))
            .is_some()
    );

    // 4. Multiplexed WebSocket receives unsequenced `agents` broadcast on BOTH lanes without activeAgentId.
    let cookie = login_cookie(&fixture.app).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let app = fixture.app.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let req = Request::builder()
        .method("GET")
        .uri(format!("ws://{addr}/ws"))
        .header(header::HOST, addr.to_string())
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
        .header(
            header::SEC_WEBSOCKET_PROTOCOL,
            "ads-session.mux-1, ads-chat.main, ads-chat.acopilot",
        )
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, "http://localhost")
        .body(())
        .expect("mux ws req");
    let (mut mux_ws, _) = connect_async(req).await.expect("mux ws connect");
    // Drain initial bootstrap frames for both lanes (2 welcome + 2 agents + optional snapshots).
    let mut initial_agents = 0;
    while initial_agents < 2 {
        let frame = recv_json_frame(&mut mux_ws).await;
        if frame["type"] == "agents" {
            initial_agents += 1;
        }
    }
    // Trigger runtime refresh broadcast -> both multiplexed lanes must receive an unsequenced
    // `agents` frame omitting `activeAgentId`.
    fixture.registry.probe_all().await;
    let mut broadcast_lanes = HashSet::new();
    for _ in 0..10 {
        let frame = recv_json_frame(&mut mux_ws).await;
        if frame["type"] == "agents" && frame.get("activeAgentId").is_none() {
            if let Some(lane) = frame.get("lane").and_then(Value::as_str) {
                broadcast_lanes.insert(lane.to_string());
            }
            if broadcast_lanes.len() == 2 {
                break;
            }
        }
    }
    assert_eq!(
        broadcast_lanes.len(),
        2,
        "both multiplexed lanes must receive agents broadcast"
    );

    drop(mux_ws);
    server.abort();
    fixture.registry.shutdown_all().await;
}

#[tokio::test]
async fn agy_account_email_and_tier_are_exposed_and_cleared_on_logout() {
    let fixture = build_runtime_fixture();
    fixture.registry.probe_all().await;
    let cookie = login_cookie(&fixture.app).await;

    // 1. Re-authenticate via headless OAuth -> writes host antigravity-oauth-token.
    let (status, started) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/start",
        &cookie,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{started}");

    let (status, completed) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/complete",
        &cookie,
        Some(json!({ "code": "ok-code" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    assert_eq!(completed["ready"], json!(true));
    assert_eq!(completed["accountEmail"], json!("work.user@example.com"));
    assert_eq!(completed["tier"], json!("Pro"));
    assert!(
        !completed.to_string().contains("super-secret-oauth-token"),
        "OAuth token secret must never appear in account view"
    );

    // 2. Verify /api/runtimes exposes email & tier without secret.
    let (status, runtimes_body) =
        authed_request(&fixture.app, "GET", "/api/runtimes", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{runtimes_body}");
    assert!(
        !runtimes_body
            .to_string()
            .contains("super-secret-oauth-token")
    );
    let agy_agent = runtimes_body["agents"]
        .as_array()
        .expect("agents array")
        .iter()
        .find(|entry| entry["id"] == AGY_DEFAULT_AGENT_ID)
        .expect("agy agent in /api/runtimes");
    assert_eq!(agy_agent["name"], json!("Antigravity"));
    assert_eq!(agy_agent["accountEmail"], json!("work.user@example.com"));
    assert_eq!(agy_agent["tier"], json!("Pro"));

    // 3. Verify WebSocket `agents` frame carries accountEmail and tier without leaking token secret.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let app = fixture.app.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let req = Request::builder()
        .method("GET")
        .uri(format!(
            "ws://{addr}/ws?session=proj-email&chat_session_id=main"
        ))
        .header(header::HOST, addr.to_string())
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
        .header(
            header::SEC_WEBSOCKET_PROTOCOL,
            "ads-session.proj-email, ads-chat.main",
        )
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, "http://localhost")
        .body(())
        .expect("ws req");
    let (mut ws, _) = connect_async(req).await.expect("ws connect");
    let agents_frame = recv_frame_of_type(&mut ws, "agents").await;
    assert!(
        !agents_frame
            .to_string()
            .contains("super-secret-oauth-token")
    );
    let ws_agy = agents_frame["agents"]
        .as_array()
        .expect("ws agents array")
        .iter()
        .find(|entry| entry["id"] == AGY_DEFAULT_AGENT_ID)
        .expect("agy agent in ws agents");
    assert_eq!(ws_agy["accountEmail"], json!("work.user@example.com"));
    assert_eq!(ws_agy["tier"], json!("Pro"));

    // 4. Logout must delete host antigravity-oauth-token and clear accountEmail & tier everywhere.
    let token_path = fixture
        .host_gemini_dir
        .join(AGY_HOST_CLI_DIR_NAME)
        .join("antigravity-oauth-token");
    assert!(token_path.exists(), "expected token file before logout");

    let (status, logged_out) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts/default/logout",
        &cookie,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{logged_out}");
    assert_eq!(logged_out["ready"], json!(false));
    assert!(logged_out.get("accountEmail").is_none());
    assert!(logged_out.get("tier").is_none());
    assert!(
        !token_path.exists(),
        "antigravity-oauth-token must be removed on logout"
    );

    let (status, runtimes_after) =
        authed_request(&fixture.app, "GET", "/api/runtimes", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{runtimes_after}");
    let agy_after = runtimes_after["agents"]
        .as_array()
        .expect("agents array after logout")
        .iter()
        .find(|entry| entry["id"] == AGY_DEFAULT_AGENT_ID)
        .expect("agy agent after logout");
    assert_eq!(agy_after["ready"], json!(false));
    assert!(agy_after.get("accountEmail").is_none());
    assert!(agy_after.get("tier").is_none());

    drop(ws);
    server.abort();
    fixture.registry.shutdown_all().await;
}

fn write_mock_codex_acp_script(dir: &Path) -> PathBuf {
    let script_path = dir.join("mock-codex-acp-http.py");
    let script = r#"#!/usr/bin/env python3
import json, os, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def has_auth():
    codex_home = os.environ.get("CODEX_HOME", "").strip()
    if not codex_home:
        return False
    auth_path = os.path.join(codex_home, "auth.json")
    return os.path.isfile(auth_path) and os.path.getsize(auth_path) > 2

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "codex-acp", "version": "0.10.2"},
                "agentCapabilities": {"loadSession": True},
                "authMethods": [{"id": "chatgpt", "name": "ChatGPT"}]
            }
        })
    elif method == "session/new":
        if not has_auth():
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32000, "message": "Authentication required: run codex login"}
            })
            continue
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": "codex-sess-1",
                "configOptions": [
                    {
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": "gpt-5.3-codex",
                        "options": [
                            {"value": "gpt-5.3-codex", "name": "GPT-5.3 Codex"},
                            {"value": "gpt-4.1", "name": "GPT-4.1 (Codex)"}
                        ]
                    },
                    {
                        "id": "reasoning_effort",
                        "name": "Reasoning Effort",
                        "category": "reasoning_effort",
                        "type": "select",
                        "currentValue": "high",
                        "options": [
                            {"value": "medium", "name": "Medium"},
                            {"value": "high", "name": "High"}
                        ]
                    }
                ]
            }
        })
    elif method == "session/set_config_option":
        params = msg.get("params") or {}
        cid = params.get("configId")
        val = params.get("value")
        if cid == "model" and val not in ("gpt-5.3-codex", "gpt-4.1"):
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32602, "message": f"Invalid params: unknown model {val}"}
            })
            continue
        if cid == "reasoning_effort" and val not in ("medium", "high"):
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32602, "message": f"Invalid params: unsupported effort {val}"}
            })
            continue
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "configOptions": [
                    {
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": val if cid == "model" else "gpt-5.3-codex",
                        "options": [
                            {"value": "gpt-5.3-codex", "name": "GPT-5.3 Codex"},
                            {"value": "gpt-4.1", "name": "GPT-4.1 (Codex)"}
                        ]
                    },
                    {
                        "id": "reasoning_effort",
                        "name": "Reasoning Effort",
                        "category": "reasoning_effort",
                        "type": "select",
                        "currentValue": val if cid == "reasoning_effort" else "high",
                        "options": [
                            {"value": "medium", "name": "Medium"},
                            {"value": "high", "name": "High"}
                        ]
                    }
                ]
            }
        })
    elif method == "session/set_mode":
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "session/prompt":
        params = msg.get("params") or {}
        session_id = params.get("sessionId", "codex-sess-1")
        blocks = params.get("prompt") or []
        text = " ".join(b.get("text", "") for b in blocks if isinstance(b, dict))
        reply = (
            json.dumps({"status": "PASS", "summary": "Mock Codex reviewer pass", "defects": []})
            if "Review runtime protocol:" in text
            else f"{text} [via-mock-codex-acp]"
        )
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": reply}
                }
            }
        })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
    elif req_id is not None:
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
"#;
    fs::write(&script_path, script).expect("write mock codex-acp script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&script_path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("chmod");
    }
    script_path
}

#[tokio::test]
async fn codex_acp_probing_three_way_runtime_switching_and_persistent_auth_reuse() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");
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
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let codex_home = dir.path().join("codex-home");
    fs::create_dir_all(&codex_home).expect("codex home");
    fs::write(
        codex_home.join("auth.json"),
        r#"{"auth_mode":"chatgpt","account_email":"codex.user@example.com","tokens":{"access_token":"codex-secret-tok"}}"#,
    )
    .expect("write persistent codex auth.json");
    let workspace_db =
        Arc::new(WorkspaceDb::open(dir.path().join("workspaces.db")).expect("workspaces db"));

    let mock_codex = write_mock_codex_acp_script(dir.path());
    let mock_agy = write_mock_agy_script(dir.path());
    let host_gemini_dir = dir.path().join("host-gemini");
    seed_host_agy_credentials(&host_gemini_dir, "host.3way@example.com", "host-3way-tok");
    let native_runner = Arc::new(RecordingNativeRunner::new());

    let mut reg_cfg = RuntimeRegistryConfig::new(db.clone(), state_dir.clone(), workspace.clone());
    reg_cfg.preferred_default_agent_id = NATIVE_AGENT_ID.to_string();
    reg_cfg.native_runner = Some(native_runner.clone());
    reg_cfg.native_scheduler = Some(native_runner.clone());
    reg_cfg.codex_acp_binary = mock_codex.to_string_lossy().to_string();
    reg_cfg.codex_home = Some(codex_home.clone());
    reg_cfg.codex_probe_timeout = Duration::from_secs(10);
    reg_cfg.agy_binary = mock_agy.to_string_lossy().to_string();
    reg_cfg.agy_probe_timeout = Duration::from_secs(10);
    reg_cfg.agy_host_gemini_dir = Some(host_gemini_dir);

    let registry = RuntimeRegistry::new(reg_cfg.clone());
    registry.probe_all().await;

    let routing_runner = Arc::new(RoutingPromptRunner::new(Arc::clone(&registry)));
    let ws_hub = Arc::new(WebSocketHub::new(WebSocketConfig::default()));
    let mut origins = HashSet::new();
    origins.insert("http://localhost".to_string());
    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![workspace.clone()],
        origins,
        workspace_db,
        workspace.clone(),
    )
    .with_workspace_state_dir(state_dir)
    .with_websocket_hub(ws_hub)
    .with_prompt_queue_runner(routing_runner)
    .with_runtime_registry(Arc::clone(&registry));
    let app = build_router(auth, config);
    let cookie = login_cookie(&app).await;

    // 1. Verify fresh-DB seeded models carrying legacy `allowedAgents: ["codex"]` are scoped
    // to `native` in GET /api/models so they never leak into Codex ACP.
    let (status, initial_models_body) =
        authed_request(&app, "GET", "/api/models", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{initial_models_body}");
    let mut saw_seeded_codex_model = false;
    for model in initial_models_body
        .as_array()
        .expect("initial models array")
    {
        let provider = model["provider"].as_str().unwrap_or_default();
        if provider != "codex" && provider != "antigravity" {
            let allowed = model["configJson"]["allowedAgents"]
                .as_array()
                .expect("scoped allowedAgents on DB model");
            assert!(
                !allowed.iter().any(|v| v == CODEX_AGENT_ID),
                "DB-seeded/provider model {} must not leak into codex ACP: {model}",
                model["id"]
            );
            if model["id"].as_str().is_some_and(|id| id.contains("codex")) {
                saw_seeded_codex_model = true;
                assert!(
                    allowed.iter().any(|v| v == NATIVE_AGENT_ID),
                    "legacy codex-seeded DB model {} must fall back to native: {model}",
                    model["id"]
                );
                assert_eq!(model["configJson"]["runtime"], NATIVE_AGENT_ID);
            }
        }
    }
    assert!(
        saw_seeded_codex_model,
        "expected fresh DB to contain at least one legacy codex-seeded model to verify scoping"
    );

    // 1b. Add a Native Settings -> Providers model (`gpt-4.1`) even with legacy
    // `allowedAgents: ["codex"]` and verify it is still scoped exclusively to `native`.
    let (status, provider) = authed_request(
        &app,
        "POST",
        "/api/model-providers",
        &cookie,
        Some(json!({
            "name": "NativeOpenAI",
            "baseUrl": "https://api.example.com/v1",
            "wireApi": "responses",
            "isEnabled": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{provider}");
    let provider_id = provider["id"].as_str().expect("provider id").to_string();
    let (status, native_model) = authed_request(
        &app,
        "POST",
        "/api/model-configs",
        &cookie,
        Some(json!({
            "id": "gpt-4.1",
            "modelId": "gpt-4.1",
            "displayName": "GPT-4.1 Native",
            "provider": "NativeOpenAI",
            "providerId": provider_id,
            "configJson": { "allowedAgents": ["codex"] },
            "isEnabled": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{native_model}");
    let native_model_id = native_model["id"]
        .as_str()
        .expect("native model id")
        .to_string();
    let (status, service_res) = authed_request(
        &app,
        "PUT",
        "/api/model-services/conversation",
        &cookie,
        Some(json!({
            "modelIds": [native_model_id],
            "defaultModelId": native_model_id
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{service_res}");

    // 2. Verify /api/runtimes shows native, codex (via ACP), and agy all ready without leaking secrets.
    let (status, runtimes_body) = authed_request(&app, "GET", "/api/runtimes", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{runtimes_body}");
    assert!(!runtimes_body.to_string().contains("codex-secret-tok"));
    let codex_agent = runtimes_body["agents"]
        .as_array()
        .expect("agents")
        .iter()
        .find(|a| a["id"] == CODEX_AGENT_ID)
        .expect("codex agent");
    assert_eq!(codex_agent["ready"], json!(true));
    assert_eq!(codex_agent["version"], json!("0.10.2"));
    assert_eq!(codex_agent["authMethod"], json!("chatgpt"));
    assert_eq!(codex_agent["accountEmail"], json!("codex.user@example.com"));

    // 3. Verify /api/models scopes DB provider model to `native`, and tags Codex & Agy
    // discovered models to their respective runtimes (plus collision disambiguation).
    let (status, models_body) = authed_request(&app, "GET", "/api/models", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{models_body}");
    let models = models_body.as_array().expect("models array");
    let native_entry = models
        .iter()
        .find(|m| m["id"] == native_model_id)
        .expect("native gpt-4.1");
    assert_eq!(
        native_entry["configJson"]["allowedAgents"],
        json!([NATIVE_AGENT_ID])
    );
    let codex_primary = models
        .iter()
        .find(|m| m["id"] == "gpt-5.3-codex")
        .expect("codex gpt-5.3-codex");
    assert_eq!(codex_primary["provider"], json!("codex"));
    assert_eq!(
        codex_primary["configJson"]["allowedAgents"],
        json!([CODEX_AGENT_ID])
    );
    let mut collided_ids = HashSet::new();
    collided_ids.insert("gpt-4.1".to_string());
    let collided_codex = registry.discovered_codex_models(&collided_ids);
    let codex_collided = collided_codex
        .iter()
        .find(|m| m.model_id == "gpt-4.1")
        .expect("disambiguated codex:gpt-4.1");
    assert_eq!(codex_collided.id, "codex:gpt-4.1");
    let agy_entry = models
        .iter()
        .find(|m| m["id"] == "gemini-2.5-pro")
        .expect("agy gemini-2.5-pro");
    assert_eq!(agy_entry["provider"], json!("antigravity"));

    // 4. Three-way WebSocket switching on the same lane: native -> codex -> agy -> codex.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let app_clone = app.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app_clone).await;
    });

    let req = Request::builder()
        .method("GET")
        .uri(format!(
            "ws://{addr}/ws?session=proj-3way&chat_session_id=main"
        ))
        .header(header::HOST, addr.to_string())
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
        .header(
            header::SEC_WEBSOCKET_PROTOCOL,
            "ads-session.proj-3way, ads-chat.main",
        )
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, "http://localhost")
        .body(())
        .expect("ws req");
    let (mut ws, _) = connect_async(req).await.expect("ws connect");
    let _ = recv_frame_of_type(&mut ws, "agents").await;

    // Step 4a: Turn on `native`.
    ws.send(Message::Text(
        json!({
            "type": "prompt",
            "client_message_id": "cm-3way-native",
            "payload": { "text": "turn one native", "model": "gpt-4.1" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("native prompt");
    let mut saw_native = false;
    for _ in 0..30 {
        let frame = recv_json_frame(&mut ws).await;
        let id_ok = frame["client_message_id"] == "cm-3way-native"
            || frame["clientMessageId"] == "cm-3way-native";
        if frame["type"] == "result" && id_ok {
            assert_eq!(frame["activeAgentId"], NATIVE_AGENT_ID);
            saw_native = true;
            break;
        }
    }
    assert!(saw_native);

    // Step 4b: Switch to `codex` (ACP) and run turn.
    ws.send(Message::Text(
        json!({ "type": "set_agent", "payload": { "agentId": CODEX_AGENT_ID } })
            .to_string()
            .into(),
    ))
    .await
    .expect("switch to codex");
    let switched_codex = recv_frame_of_type(&mut ws, "agents").await;
    assert_eq!(switched_codex["activeAgentId"], CODEX_AGENT_ID);

    ws.send(Message::Text(
        json!({
            "type": "prompt",
            "client_message_id": "cm-3way-codex",
            "payload": { "text": "turn two codex", "model": "codex:gpt-4.1" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("codex prompt");
    let mut saw_codex = false;
    for _ in 0..30 {
        let frame = recv_json_frame(&mut ws).await;
        if frame["type"] == "error" {
            panic!("unexpected codex error: {frame}");
        }
        let id_ok = frame["client_message_id"] == "cm-3way-codex"
            || frame["clientMessageId"] == "cm-3way-codex";
        if frame["type"] == "result" && id_ok {
            assert_eq!(frame["activeAgentId"], CODEX_AGENT_ID);
            assert!(
                frame["output"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("[via-mock-codex-acp]")
            );
            saw_codex = true;
            break;
        }
    }
    assert!(saw_codex);

    // Step 4c: Switch to `agy` (ACP) via alias and run turn.
    let expected_agy = registry
        .resolve_runtime_agent_id(AGY_DEFAULT_AGENT_ID)
        .expect("default agy runtime");
    ws.send(Message::Text(
        json!({ "type": "set_agent", "payload": { "agentId": AGY_DEFAULT_AGENT_ID } })
            .to_string()
            .into(),
    ))
    .await
    .expect("switch to agy");
    let switched_agy = recv_frame_of_type(&mut ws, "agents").await;
    assert_eq!(switched_agy["activeAgentId"], expected_agy);

    ws.send(Message::Text(
        json!({
            "type": "prompt",
            "client_message_id": "cm-3way-agy",
            "payload": { "text": "turn three agy", "model": "gemini-2.5-pro" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("agy prompt");
    let mut saw_agy = false;
    for _ in 0..30 {
        let frame = recv_json_frame(&mut ws).await;
        if frame["type"] == "error" {
            panic!("unexpected agy error: {frame}");
        }
        let id_ok = frame["client_message_id"] == "cm-3way-agy"
            || frame["clientMessageId"] == "cm-3way-agy";
        if frame["type"] == "result" && id_ok {
            assert_eq!(frame["activeAgentId"], expected_agy);
            assert!(
                frame["output"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("[via-mock-agy]")
            );
            saw_agy = true;
            break;
        }
    }
    assert!(saw_agy);

    // Step 4d: Verify ADR 0028 shared HistoryStore recorded both ACP runtimes' turns on the same lane.
    let conn = db.connect().expect("db conn");
    let history = HistoryStore::new(WEB_ACTIONS_NAMESPACE, 200, 100_000);
    let entries = history
        .get(&conn, "user-1::proj-3way::main")
        .expect("history entries");
    assert!(
        entries
            .iter()
            .any(|e| e.role == "ai" && e.text.contains("[via-mock-codex-acp]"))
    );
    assert!(
        entries
            .iter()
            .any(|e| e.role == "ai" && e.text.contains("[via-mock-agy]"))
    );

    drop(ws);
    server.abort();
    registry.shutdown_all().await;

    // 5. Simulate daemon restart: a fresh RuntimeRegistry reusing the same CODEX_HOME
    // becomes ready immediately with zero re-login.
    let restarted_registry = RuntimeRegistry::new(reg_cfg.clone());
    restarted_registry.probe_all().await;
    assert!(
        restarted_registry.is_codex_ready(),
        "Codex ACP must reuse persisted CODEX_HOME auth across restarts without re-login"
    );
    restarted_registry.shutdown_all().await;

    // 6. Verify unauthenticated CODEX_HOME reports ready=false with actionable auth error.
    let unauth_codex_home = dir.path().join("codex-home-unauth");
    fs::create_dir_all(&unauth_codex_home).expect("unauth codex home");
    let mut unauth_cfg = reg_cfg;
    unauth_cfg.codex_home = Some(unauth_codex_home);
    let unauth_registry = RuntimeRegistry::new(unauth_cfg);
    unauth_registry.probe_all().await;
    assert!(!unauth_registry.is_codex_ready());
    let unauth_codex = unauth_registry
        .list_agents()
        .into_iter()
        .find(|a| a.id == CODEX_AGENT_ID)
        .expect("unauth codex agent");
    assert!(!unauth_codex.ready);
    assert!(
        unauth_codex
            .error
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .contains("auth")
    );
    unauth_registry.shutdown_all().await;
}

#[tokio::test]
async fn runtime_registry_config_defaults_to_native_without_env_override() {
    let dir = TempDir::new().expect("tempdir");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let codex_home = dir.path().join("codex-home");
    fs::create_dir_all(&codex_home).expect("codex home");
    fs::write(
        codex_home.join("auth.json"),
        r#"{"auth_mode":"chatgpt","account_email":"codex.user@example.com","tokens":{"access_token":"tok"}}"#,
    )
    .expect("auth.json");

    let mock_codex = write_mock_codex_acp_script(dir.path());
    let mock_agy = write_mock_agy_script(dir.path());
    let native_runner = Arc::new(RecordingNativeRunner::new());

    let mut reg_cfg = RuntimeRegistryConfig::new(db.clone(), state_dir, workspace);
    assert_eq!(reg_cfg.preferred_default_agent_id, NATIVE_AGENT_ID);
    reg_cfg.native_runner = Some(native_runner);
    reg_cfg.codex_acp_binary = mock_codex.to_string_lossy().to_string();
    reg_cfg.codex_home = Some(codex_home);
    reg_cfg.codex_probe_timeout = Duration::from_secs(10);
    reg_cfg.agy_binary = mock_agy.to_string_lossy().to_string();
    reg_cfg.agy_probe_timeout = Duration::from_secs(10);
    reg_cfg.agy_host_gemini_dir = Some(dir.path().join("host-gemini"));

    let registry = RuntimeRegistry::new(reg_cfg);
    registry.probe_all().await;

    assert_eq!(registry.default_active_agent_id(), NATIVE_AGENT_ID);
    assert_eq!(
        registry.resolve_active_agent_for_lane("user-1::proj-new::acopilot"),
        NATIVE_AGENT_ID
    );

    registry
        .save_lane_agent("user-1::proj-new::acopilot", CODEX_AGENT_ID)
        .expect("save client lane agent");
    assert_eq!(
        registry.resolve_active_agent_for_lane("user-1::proj-new::acopilot"),
        CODEX_AGENT_ID
    );

    registry.shutdown_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn routing_prompt_runner_emits_turn_timing_when_runtime_is_unavailable() {
    let fixture = build_runtime_fixture();
    fixture.registry.probe_all().await;
    let routing = RoutingPromptRunner::new(Arc::clone(&fixture.registry));
    let events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let events_sink = Arc::clone(&events);

    let now = ads_contract::time::now_unix_millis();
    let started_at = now - 350;
    let mut payload = serde_json::Map::new();
    payload.insert("agentId".to_string(), json!(CODEX_AGENT_ID));
    payload.insert("text".to_string(), json!("run on missing codex"));

    // Pre-seed a persisted user history entry to verify retry failure metadata is also updated.
    {
        let conn = fixture.db.connect().expect("conn");
        ads_state::HistoryStore::new(ads_state::WEB_ACOPILOT_NAMESPACE, 100, 10_000)
            .add(
                &conn,
                "user-1::proj-777-unavail::acopilot",
                ads_contract::ws::HistoryEntry {
                    role: "user".to_string(),
                    text: "run on missing codex".to_string(),
                    ts: started_at - 10_000,
                    kind: Some(ads_state::build_client_message_history_kind(
                        "cm-unavail-777",
                        Some(&ads_state::PromptExecutionMetadata {
                            agent_id: Some(CODEX_AGENT_ID.to_string()),
                            turn_started_at: Some(started_at - 5_000),
                            ..ads_state::PromptExecutionMetadata::default()
                        }),
                    )),
                },
            )
            .expect("seed history");
    }

    let outcome = routing
        .run_lane_turn(
            LaneTurn {
                kind: LaneTurnKind::UserPrompt,
                key: LaneTurnKey::PromptQueue(777),
                client_message_id: "cm-unavail-777".to_string(),
                auth_user_id: "user-1".to_string(),
                user_id: 1,
                session_id: "proj-777-unavail".to_string(),
                chat_session_id: "acopilot".to_string(),
                history_key: "user-1::proj-777-unavail::acopilot".to_string(),
                logical_history_key: "user-1::proj-777-unavail::acopilot".to_string(),
                lane_namespace: ads_state::WEB_ACOPILOT_NAMESPACE.to_string(),
                lane_generation: 1,
                workspace_root: "/tmp/ws".to_string(),
                payload,
                history_display_text: None,
                created_at: started_at - 10_000,
                started_at: Some(started_at),
            },
            PromptRunContext::new(Arc::new(move |ev| {
                events_sink.lock().expect("events").push(ev);
            })),
        )
        .await
        .expect("routing run_lane_turn");
    assert!(!outcome.ok);

    let recorded = events.lock().expect("events").clone();
    let err = recorded
        .iter()
        .find(|ev| ev["type"] == json!("error"))
        .expect("terminal error frame");
    assert_eq!(err["clientMessageId"], json!("cm-unavail-777"));
    assert_eq!(err["aborted"], json!(false));
    assert_eq!(err["outcome"], json!("failed"));
    assert_eq!(err["startedAt"], json!(started_at));
    let completed_at = err["completedAt"].as_i64().expect("error completedAt");
    assert_eq!(err["ts"].as_i64(), Some(completed_at));
    assert_eq!(err["elapsedMs"].as_i64(), Some(completed_at - started_at));

    let conn = fixture.db.connect().expect("conn");
    let entries = ads_state::HistoryStore::new(ads_state::WEB_ACOPILOT_NAMESPACE, 100, 10_000)
        .get(&conn, "user-1::proj-777-unavail::acopilot")
        .expect("history");
    let meta = ads_state::parse_prompt_execution_metadata(entries[0].kind.as_deref());
    assert_eq!(meta.turn_started_at, Some(started_at));
    assert_eq!(meta.turn_completed_at, Some(completed_at));
    assert_eq!(meta.turn_outcome.as_deref(), Some("failed"));
}

#[cfg(unix)]
fn write_mock_agy_usage_script(dir: &Path, usage_counter: &Path, usage_mode: &Path) -> PathBuf {
    let script_path = dir.join("mock-agy-usage.py");
    let counter_escaped = usage_counter.to_string_lossy().replace('\\', "\\\\");
    let mode_escaped = usage_mode.to_string_lossy().replace('\\', "\\\\");
    let script = format!(
        r#"#!/usr/bin/env python3
import json, os, sys

COUNTER_PATH = "{counter_escaped}"
MODE_PATH = "{mode_escaped}"

args = sys.argv[1:]
if "--version" in args:
    print("1.5.18")
    sys.exit(0)

if "-p" in args and "/usage" in args:
    with open(COUNTER_PATH, "a") as fh:
        fh.write("1\n")
    mode = "ok"
    if os.path.exists(MODE_PATH):
        with open(MODE_PATH) as fh:
            mode = fh.read().strip() or "ok"
    if mode.startswith("gate:"):
        _, started_path, release_path = mode.split(":", 2)
        with open(started_path, "w") as fh:
            fh.write("started\n")
        import time
        deadline = time.time() + 15.0
        while not os.path.exists(release_path) and time.time() < deadline:
            time.sleep(0.02)
        mode = "ok"
    if mode == "auth_required":
        print("Authentication required. Please visit the URL to log in:", flush=True)
        print("Waiting for authentication (timeout 60s)...", flush=True)
        sys.exit(1)
    if mode == "api_key_exit2":
        print("GEMINI_API_KEY does not support /usage", file=sys.stderr)
        sys.exit(2)
    if mode == "verification_required":
        print("Eligibility check failed: Your current account is not eligible for Antigravity. Verify your account to continue.", file=sys.stderr)
        print("", file=sys.stderr)
        print("Please verify your account in your browser to continue:", file=sys.stderr)
        print("https://accounts.google.com/v3/signin/continue?plt=loginUsagePlt&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini", file=sys.stderr)
        sys.exit(1)
    pct_5h = 0.6331 if mode == "ok" else 0.4211
    pct_weekly = 0.8612 if mode == "ok" else 0.7501
    reset_5h = "2026-11-30T03:58:31Z"
    if mode.startswith("future_reset:"):
        import datetime, math, time
        _, offset_str, frac_str = mode.split(":", 2)
        pct_5h = float(frac_str)
        reset_dt = datetime.datetime.fromtimestamp(
            math.ceil(time.time() + float(offset_str)), tz=datetime.timezone.utc
        )
        reset_5h = reset_dt.strftime("%Y-%m-%dT%H:%M:%SZ")
    print(json.dumps({{
        "conversation_id": "",
        "status": "SUCCESS",
        "num_turns": 0,
        "usage": {{"input_tokens": 555, "output_tokens": 777}},
        "command": {{
            "name": "usage",
            "data": {{
                "groups": [
                    {{
                        "name": "Gemini Models",
                        "description": "Gemini 4 Hydrogen, Gemini 3.8 Flash",
                        "buckets": [
                            {{
                                "id": "gemini-weekly",
                                "name": "Weekly Limit Remaining",
                                "window": "weekly",
                                "remaining_fraction": pct_weekly,
                                "reset_time": "2026-12-06T11:09:12Z"
                            }},
                            {{
                                "id": "gemini-5h",
                                "name": "Five Hour Limit Remaining",
                                "window": "5h",
                                "remaining_fraction": pct_5h,
                                "reset_time": reset_5h
                            }}
                        ]
                    }},
                    {{
                        "name": "Claude and GPT models",
                        "description": "Third-party models",
                        "buckets": [
                            {{
                                "id": "3p-weekly",
                                "name": "Weekly Limit Remaining",
                                "window": "weekly",
                                "remaining_fraction": 1.0,
                                "reset_time": "2026-12-07T01:21:00Z"
                            }},
                            {{
                                "id": "3p-5h",
                                "name": "Five Hour Limit Remaining",
                                "window": "5h",
                                "remaining_fraction": 1.0,
                                "reset_time": "2026-11-30T06:21:00Z"
                            }}
                        ]
                    }}
                ]
            }}
        }}
    }}))
    sys.exit(0)

if "--login" in args:
    print("Please visit the following URL to authorize the application:", flush=True)
    print("https://accounts.google.com/o/oauth2/auth?response_type=code&state=teststate&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback", flush=True)
    line = sys.stdin.readline().strip()
    if line == "ok-code":
        home = os.environ.get("GEMINI_HOME")
        if home:
            cli_dir = os.path.join(home, "antigravity-cli")
            os.makedirs(cli_dir, exist_ok=True)
            with open(os.path.join(cli_dir, "antigravity-oauth-token"), "w") as fh:
                json.dump({{"token": "tok", "auth_method": "oauth-personal", "id_token_email": "host.reauth@example.com"}}, fh)
        sys.exit(0)
    sys.exit(1)

def is_authenticated():
    home = os.environ.get("GEMINI_HOME", "").strip()
    if not home:
        return False
    cli_dir = os.path.join(home, "antigravity-cli")
    return os.path.exists(os.path.join(cli_dir, "antigravity-oauth-token"))

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        send({{
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {{
                "protocolVersion": 1,
                "agentInfo": {{"name": "antigravity", "version": "1.5.18"}},
                "agentCapabilities": {{}},
                "authMethods": [{{"id": "oauth-personal", "name": "Google OAuth"}}]
            }}
        }})
    elif method == "session/new":
        if not is_authenticated():
            send({{"jsonrpc": "2.0", "id": req_id, "error": {{"code": -32000, "message": "Authentication required"}}}})
            continue
        send({{
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {{
                "sessionId": "agy-sess-1",
                "configOptions": [
                    {{
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": "gemini-2.5-pro",
                        "options": [{{"value": "gemini-2.5-pro", "name": "Gemini 2.5 Pro"}}]
                    }}
                ]
            }}
        }})
    elif req_id is not None:
        send({{"jsonrpc": "2.0", "id": req_id, "result": {{}}}})
"#
    );
    fs::write(&script_path, script).expect("write mock agy usage script");
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(&script_path).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_path, perms).expect("chmod");
    script_path
}

#[cfg(unix)]
#[tokio::test]
async fn agy_usage_quota_routes_are_on_demand_cached_and_invalidated_on_logout_and_reauth() {
    let dir = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");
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
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let workspace_db =
        Arc::new(WorkspaceDb::open(dir.path().join("workspaces.db")).expect("workspaces db"));

    let usage_counter = dir.path().join("usage-counter.txt");
    let usage_mode = dir.path().join("usage-mode.txt");
    let host_gemini_dir = dir.path().join("host-gemini");
    seed_host_agy_credentials(&host_gemini_dir, "host.usage@example.com", "host-usage-tok");
    let mock_agy = write_mock_agy_usage_script(dir.path(), &usage_counter, &usage_mode);

    let read_usage_calls = || -> usize {
        fs::read_to_string(&usage_counter)
            .map(|content| content.lines().count())
            .unwrap_or(0)
    };

    let make_registry = || {
        let mut reg_cfg =
            RuntimeRegistryConfig::new(db.clone(), state_dir.clone(), workspace.clone());
        reg_cfg.preferred_default_agent_id = NATIVE_AGENT_ID.to_string();
        reg_cfg.codex_acp_binary = dir
            .path()
            .join("missing-codex")
            .to_string_lossy()
            .to_string();
        reg_cfg.agy_binary = mock_agy.to_string_lossy().to_string();
        reg_cfg.agy_probe_timeout = Duration::from_secs(10);
        reg_cfg.agy_host_gemini_dir = Some(host_gemini_dir.clone());
        RuntimeRegistry::new(reg_cfg)
    };

    let registry = make_registry();
    let mut origins = HashSet::new();
    origins.insert("http://localhost".to_string());
    let app = build_router(
        Arc::clone(&auth),
        RouterConfig::new(
            CookieSecureMode::Never,
            vec![workspace.clone()],
            origins.clone(),
            Arc::clone(&workspace_db),
            workspace.clone(),
        )
        .with_workspace_state_dir(state_dir.clone())
        .with_runtime_registry(Arc::clone(&registry)),
    );
    let cookie = login_cookie(&app).await;

    // 1. Startup probe and /api/runtimes/refresh must NEVER invoke `/usage`.
    registry.probe_all().await;
    let (status, _) = authed_request(&app, "POST", "/api/runtimes/refresh", &cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/refresh",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        read_usage_calls(),
        0,
        "startup probe and runtime refresh must never invoke agy /usage"
    );

    // 2. Query active usage via POST /api/runtimes/agy/usage (including legacy agy:* or non-ASCII).
    let (status, updated) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/usage",
        &cookie,
        Some(json!({ "activeAgentId": "native" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(read_usage_calls(), 1);
    assert_eq!(updated["id"], json!(AGY_DEFAULT_ACCOUNT_ID));
    assert_eq!(updated["agentId"], json!(AGY_DEFAULT_AGENT_ID));
    assert_eq!(
        updated["usageQuota"]["groups"][0]["name"],
        json!("Gemini Models")
    );
    assert_eq!(
        updated["usageQuota"]["groups"][0]["buckets"][0]["window"],
        json!("5h")
    );
    assert_eq!(
        updated["usageQuota"]["groups"][0]["buckets"][0]["remainingPercent"],
        json!(63)
    );
    assert_eq!(
        updated["usageQuota"]["groups"][0]["buckets"][1]["window"],
        json!("weekly")
    );
    assert_eq!(
        updated["usageQuota"]["groups"][0]["buckets"][1]["remainingPercent"],
        json!(86)
    );
    let (rt_status, runtimes_body) =
        authed_request(&app, "GET", "/api/runtimes", &cookie, None).await;
    assert_eq!(rt_status, StatusCode::OK);
    let agy_desc = runtimes_body["agents"]
        .as_array()
        .expect("agents array")
        .iter()
        .find(|agent| agent["id"] == "agy")
        .expect("agy descriptor");
    assert_eq!(
        agy_desc["usageQuota"]["groups"][0]["buckets"][0]["remainingPercent"],
        json!(63)
    );
    assert!(updated["usageQuota"]["queriedAt"].as_i64().is_some());
    let serialized = updated.to_string();
    assert!(!serialized.contains("input_tokens"));
    assert!(!serialized.contains("output_tokens"));

    // 3. Explicit /accounts/default/usage refreshes cached quota.
    fs::write(&usage_mode, "updated").expect("set updated mode");
    let (status, refreshed) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/usage",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{refreshed}");
    assert_eq!(read_usage_calls(), 2);
    assert_eq!(
        refreshed["usageQuota"]["groups"][0]["buckets"][0]["remainingPercent"],
        json!(42)
    );
    assert_eq!(
        refreshed["usageQuota"]["groups"][0]["buckets"][1]["remainingPercent"],
        json!(75)
    );

    // 4. Fresh RuntimeRegistry reload returns cached quota from kv_state without re-running CLI.
    let restarted_registry = make_registry();
    let restarted_app = build_router(
        Arc::clone(&auth),
        RouterConfig::new(
            CookieSecureMode::Never,
            vec![workspace.clone()],
            origins,
            Arc::clone(&workspace_db),
            workspace.clone(),
        )
        .with_workspace_state_dir(state_dir.clone())
        .with_runtime_registry(Arc::clone(&restarted_registry)),
    );
    let (status, accounts_after_restart) = authed_request(
        &restarted_app,
        "GET",
        "/api/runtimes/agy/accounts",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(read_usage_calls(), 2);
    let default_after_restart = &accounts_after_restart.as_array().expect("accounts array")[0];
    assert_eq!(default_after_restart["id"], json!(AGY_DEFAULT_ACCOUNT_ID));
    assert_eq!(
        default_after_restart["usageQuota"]["groups"][0]["buckets"][0]["remainingPercent"],
        json!(42)
    );

    let count_quota_rows = || -> i64 {
        let conn = db.connect().expect("conn");
        conn.query_row(
            "SELECT COUNT(*) FROM kv_state WHERE namespace = ?1 AND key = ?2",
            rusqlite::params![AGY_USAGE_QUOTA_NAMESPACE, AGY_DEFAULT_ACCOUNT_ID],
            |row| row.get(0),
        )
        .expect("count quota rows")
    };

    // 5. Non-ASCII activeAgentId falls back cleanly without panicking.
    let (status, utf8_fallback) = authed_request(
        &restarted_app,
        "POST",
        "/api/runtimes/agy/usage",
        &cookie,
        Some(json!({ "activeAgentId": "你好" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(utf8_fallback["id"], json!(AGY_DEFAULT_ACCOUNT_ID));

    // 6. Logout clears cached quota from kv_state and memory.
    assert_eq!(count_quota_rows(), 1);
    let (status, logged_out) = authed_request(
        &restarted_app,
        "POST",
        "/api/runtimes/agy/accounts/default/logout",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(logged_out.get("usageQuota").is_none());
    let (_, runtimes_after_logout) =
        authed_request(&restarted_app, "GET", "/api/runtimes", &cookie, None).await;
    let agy_after_logout = runtimes_after_logout["agents"]
        .as_array()
        .expect("agents array")
        .iter()
        .find(|agent| agent["id"] == "agy")
        .expect("agy descriptor");
    assert!(
        agy_after_logout.get("usageQuota").is_none(),
        "GET /api/runtimes must omit usageQuota after logout: {agy_after_logout}"
    );
    assert_eq!(
        count_quota_rows(),
        0,
        "logout must delete cached quota row from kv_state"
    );

    // 7. When CLI reports unauthenticated, query fails with 503 and clears stale cache.
    fs::write(&usage_mode, "auth_required").expect("set auth_required mode");
    let (status, unauth_err) = authed_request(
        &restarted_app,
        "POST",
        "/api/runtimes/agy/usage",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        unauth_err["error"]
            .as_str()
            .unwrap_or_default()
            .contains("not signed in")
    );
    assert_eq!(count_quota_rows(), 0);

    // 8. In-flight /usage query across complete_agy_account_login returns 409 Conflict
    // and never resurrects stale pre-login quota.
    let started_gate = dir.path().join("usage-gate-started.txt");
    let release_gate = dir.path().join("usage-gate-release.txt");
    let (status, _) = authed_request(
        &restarted_app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/start",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    fs::write(
        &usage_mode,
        format!("gate:{}:{}", started_gate.display(), release_gate.display()),
    )
    .expect("set gate mode");

    let app_for_inflight = restarted_app.clone();
    let cookie_for_inflight = cookie.clone();
    let inflight = tokio::spawn(async move {
        authed_request(
            &app_for_inflight,
            "POST",
            "/api/runtimes/agy/usage",
            &cookie_for_inflight,
            Some(json!({ "activeAgentId": "agy" })),
        )
        .await
    });

    let wait_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !started_gate.exists() && std::time::Instant::now() < wait_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        started_gate.exists(),
        "in-flight /usage CLI subprocess should have started"
    );

    let (status, completed_login) = authed_request(
        &restarted_app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/complete",
        &cookie,
        Some(json!({ "code": "ok-code" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{completed_login}");
    assert!(completed_login.get("usageQuota").is_none());

    fs::write(&release_gate, "go\n").expect("release gate");
    let (inflight_status, _) = inflight.await.expect("join inflight usage");
    assert_eq!(
        inflight_status,
        StatusCode::CONFLICT,
        "stale in-flight /usage query across re-auth must fail with 409 Conflict"
    );
    assert_eq!(
        count_quota_rows(),
        0,
        "stale in-flight /usage query must not resurrect kv_state quota after re-auth"
    );

    registry.shutdown_all().await;
    restarted_registry.shutdown_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn agy_login_complete_immediately_queries_usage_quota_best_effort() {
    let dir = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");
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
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let workspace_db =
        Arc::new(WorkspaceDb::open(dir.path().join("workspaces.db")).expect("workspaces db"));
    let host_gemini_dir = dir.path().join("host-gemini");
    fs::create_dir_all(&host_gemini_dir).expect("host gemini dir");

    let usage_counter = dir.path().join("usage-counter.txt");
    let usage_mode = dir.path().join("usage-mode.txt");
    let mock_agy = write_mock_agy_usage_script(dir.path(), &usage_counter, &usage_mode);

    let read_usage_calls = || -> usize {
        fs::read_to_string(&usage_counter)
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count()
    };
    let count_quota_rows = || -> i64 {
        let conn = db.connect().expect("conn");
        conn.query_row(
            "SELECT COUNT(*) FROM kv_state WHERE namespace = ?1 AND key = ?2",
            rusqlite::params![AGY_USAGE_QUOTA_NAMESPACE, AGY_DEFAULT_ACCOUNT_ID],
            |row| row.get(0),
        )
        .expect("count quota rows")
    };

    let mut reg_cfg = RuntimeRegistryConfig::new(db.clone(), state_dir.clone(), workspace.clone());
    reg_cfg.preferred_default_agent_id = NATIVE_AGENT_ID.to_string();
    reg_cfg.codex_acp_binary = dir
        .path()
        .join("missing-codex")
        .to_string_lossy()
        .to_string();
    reg_cfg.agy_binary = mock_agy.to_string_lossy().to_string();
    reg_cfg.agy_host_gemini_dir = Some(host_gemini_dir.clone());
    reg_cfg.agy_probe_timeout = Duration::from_secs(10);
    let registry = RuntimeRegistry::new(reg_cfg);

    let mut origins = HashSet::new();
    origins.insert("http://localhost".to_string());
    let app = build_router(
        Arc::clone(&auth),
        RouterConfig::new(
            CookieSecureMode::Never,
            vec![workspace.clone()],
            origins,
            Arc::clone(&workspace_db),
            workspace.clone(),
        )
        .with_workspace_state_dir(state_dir.clone())
        .with_runtime_registry(Arc::clone(&registry)),
    );
    let cookie = login_cookie(&app).await;

    registry.probe_all().await;
    assert_eq!(read_usage_calls(), 0);

    // Connect a WebSocket client before login to verify live `agents` broadcast with `usageQuota`.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let app_for_server = app.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app_for_server).await;
    });
    let ws_req = Request::builder()
        .method("GET")
        .uri(format!(
            "ws://{addr}/ws?session=proj-login-usage&chat_session_id=main"
        ))
        .header(header::HOST, addr.to_string())
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
        .header(
            header::SEC_WEBSOCKET_PROTOCOL,
            "ads-session.proj-login-usage, ads-chat.main",
        )
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, "http://localhost")
        .body(())
        .expect("ws req");
    let (mut ws, _) = connect_async(ws_req).await.expect("ws connect");
    let initial_agents = recv_frame_of_type(&mut ws, "agents").await;
    let initial_agy = initial_agents["agents"]
        .as_array()
        .expect("initial agents array")
        .iter()
        .find(|entry| entry["id"] == AGY_DEFAULT_AGENT_ID)
        .expect("initial agy descriptor");
    assert_eq!(initial_agy["ready"], json!(false));
    assert!(initial_agy.get("usageQuota").is_none());

    // 1. Successful OAuth login immediately queries /usage, populates response/API/kv_state,
    // and broadcasts usageQuota over WebSocket.
    fs::write(&usage_mode, "ok").expect("set ok mode");
    let (status, _) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/start",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, completed) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/complete",
        &cookie,
        Some(json!({ "code": "ok-code" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    assert_eq!(completed["ready"], json!(true));
    assert_eq!(completed["accountEmail"], json!("host.reauth@example.com"));
    assert_eq!(read_usage_calls(), 1);
    assert_eq!(
        completed["usageQuota"]["groups"][0]["buckets"][0]["remainingPercent"],
        json!(63)
    );
    assert_eq!(
        completed["usageQuota"]["groups"][0]["buckets"][1]["remainingPercent"],
        json!(86)
    );
    assert_eq!(count_quota_rows(), 1);

    let (rt_status, runtimes_body) =
        authed_request(&app, "GET", "/api/runtimes", &cookie, None).await;
    assert_eq!(rt_status, StatusCode::OK);
    let agy_desc = runtimes_body["agents"]
        .as_array()
        .expect("agents array")
        .iter()
        .find(|agent| agent["id"] == AGY_DEFAULT_AGENT_ID)
        .expect("agy descriptor");
    assert_eq!(
        agy_desc["usageQuota"]["groups"][0]["buckets"][0]["remainingPercent"],
        json!(63)
    );

    let mut saw_ws_quota = false;
    for _ in 0..4 {
        let frame = recv_frame_of_type(&mut ws, "agents").await;
        if let Some(agy) = frame["agents"].as_array().and_then(|list| {
            list.iter()
                .find(|entry| entry["id"] == AGY_DEFAULT_AGENT_ID)
        }) && agy["usageQuota"]["groups"][0]["buckets"][0]["remainingPercent"] == json!(63)
        {
            saw_ws_quota = true;
            break;
        }
    }
    assert!(
        saw_ws_quota,
        "WebSocket agents broadcast must deliver post-login usageQuota"
    );

    // 2. When post-login /usage fails, login still succeeds as ready and old quota stays cleared.
    fs::write(&usage_mode, "api_key_exit2").expect("set failing mode");
    let (status, _) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/start",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, completed_usage_err) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/complete",
        &cookie,
        Some(json!({ "code": "ok-code" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{completed_usage_err}");
    assert_eq!(completed_usage_err["ready"], json!(true));
    assert!(completed_usage_err.get("usageQuota").is_none());
    assert_eq!(read_usage_calls(), 2);
    assert_eq!(count_quota_rows(), 0);

    // 3. When post-login /usage reports VerificationRequired, login still succeeds and surfaces verification.
    fs::write(&usage_mode, "verification_required").expect("set verification mode");
    let (status, _) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/start",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, completed_verify) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/complete",
        &cookie,
        Some(json!({ "code": "ok-code" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{completed_verify}");
    assert_eq!(completed_verify["ready"], json!(true));
    assert!(completed_verify.get("usageQuota").is_none());
    assert_eq!(
        completed_verify["verification"]["url"],
        json!(
            "https://accounts.google.com/v3/signin/continue?plt=loginUsagePlt&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini"
        )
    );
    assert_eq!(read_usage_calls(), 3);

    server.abort();
    registry.shutdown_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn agy_heavy_turn_auto_refreshes_usage_and_persists_quota_checker() {
    use ads_acp::TurnSuccessMetrics;

    let dir = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");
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
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let workspace_db =
        Arc::new(WorkspaceDb::open(dir.path().join("workspaces.db")).expect("workspaces db"));

    let usage_counter = dir.path().join("auto-usage-counter.txt");
    let usage_mode = dir.path().join("auto-usage-mode.txt");
    let host_gemini_dir = dir.path().join("host-gemini");
    seed_host_agy_credentials(&host_gemini_dir, "auto.usage@example.com", "auto-tok");
    let mock_agy = write_mock_agy_usage_script(dir.path(), &usage_counter, &usage_mode);

    let read_usage_calls = || -> usize {
        fs::read_to_string(&usage_counter)
            .map(|content| content.lines().count())
            .unwrap_or(0)
    };

    let mut reg_cfg = RuntimeRegistryConfig::new(db.clone(), state_dir.clone(), workspace.clone());
    reg_cfg.preferred_default_agent_id = NATIVE_AGENT_ID.to_string();
    reg_cfg.codex_acp_binary = dir
        .path()
        .join("missing-codex")
        .to_string_lossy()
        .to_string();
    reg_cfg.agy_binary = mock_agy.to_string_lossy().to_string();
    reg_cfg.agy_probe_timeout = Duration::from_secs(10);
    reg_cfg.agy_host_gemini_dir = Some(host_gemini_dir.clone());
    reg_cfg.agy_usage_auto_refresh_enabled = true;
    reg_cfg.agy_usage_auto_refresh_min_turn_ms = 90_000;
    reg_cfg.agy_usage_auto_refresh_min_tool_calls = 6;
    reg_cfg.agy_usage_auto_refresh_cooldown_ms = 60_000;
    reg_cfg.agy_usage_auto_refresh_failure_cooldown_ms = 60_000;

    let registry = RuntimeRegistry::new(reg_cfg);
    registry.probe_all().await;

    let mut origins = HashSet::new();
    origins.insert("http://localhost".to_string());
    let app = build_router(
        Arc::clone(&auth),
        RouterConfig::new(
            CookieSecureMode::Never,
            vec![workspace.clone()],
            origins,
            Arc::clone(&workspace_db),
            workspace.clone(),
        )
        .with_workspace_state_dir(state_dir.clone())
        .with_runtime_registry(Arc::clone(&registry)),
    );
    let cookie = login_cookie(&app).await;
    let current_gen = registry.agy_generation();

    // 1. Short/trivial turn must NOT trigger background /usage.
    registry.handle_agy_turn_succeeded(TurnSuccessMetrics {
        turn_generation: Some(current_gen),
        elapsed_ms: 5_000,
        tool_call_count: 2,
        subagent_count: 0,
        workspace_root: workspace.clone(),
    });
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(read_usage_calls(), 0);

    // 2. Heavy turn past threshold emits future 5h reset 2s ahead, stores cache + exposes via GET /api/runtimes.
    fs::write(&usage_mode, "future_reset:2:0.55").expect("set future_reset mode");
    registry.handle_agy_turn_succeeded(TurnSuccessMetrics {
        turn_generation: Some(current_gen),
        elapsed_ms: 10_000,
        tool_call_count: 6,
        subagent_count: 0,
        workspace_root: workspace.clone(),
    });
    let wait_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while read_usage_calls() < 1 && std::time::Instant::now() < wait_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(read_usage_calls(), 1);
    let quota_deadline = std::time::Instant::now() + Duration::from_secs(5);
    let recorded_reset_ms = loop {
        let (_, body) = authed_request(&app, "GET", "/api/runtimes", &cookie, None).await;
        let bucket = body["agents"]
            .as_array()
            .and_then(|arr| arr.iter().find(|item| item["id"] == "agy"))
            .and_then(|agy| agy["usageQuota"]["groups"][0]["buckets"].as_array())
            .and_then(|buckets| buckets.iter().find(|b| b["window"] == "5h"));
        if bucket.and_then(|b| b["remainingPercent"].as_u64()) == Some(55) {
            let reset_str = bucket
                .and_then(|b| b["resetTime"].as_str())
                .expect("resetTime string");
            break ads_acp::parse_agy_timestamp_ms(reset_str).expect("valid resetTime");
        }
        assert!(
            std::time::Instant::now() < quota_deadline,
            "timed out waiting for GET /api/runtimes to reflect auto-refreshed quota: {body}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    // 3. Second heavy turn within cooldown and before reset_time must NOT trigger /usage.
    registry.handle_agy_turn_succeeded(TurnSuccessMetrics {
        turn_generation: Some(current_gen),
        elapsed_ms: 120_000,
        tool_call_count: 0,
        subagent_count: 1,
        workspace_root: workspace.clone(),
    });
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(read_usage_calls(), 1);

    // 4. Once the recorded 5h reset_time elapses, a heavy turn bypasses cooldown and refreshes.
    let wait_for_reset_ms = recorded_reset_ms
        .saturating_sub(ads_contract::time::now_unix_millis())
        .max(0) as u64
        + 150;
    tokio::time::sleep(Duration::from_millis(wait_for_reset_ms)).await;
    fs::write(&usage_mode, "updated").expect("set updated mode");
    registry.handle_agy_turn_succeeded(TurnSuccessMetrics {
        turn_generation: Some(current_gen),
        elapsed_ms: 100_000,
        tool_call_count: 0,
        subagent_count: 0,
        workspace_root: workspace.clone(),
    });
    let wait_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while read_usage_calls() < 2 && std::time::Instant::now() < wait_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(read_usage_calls(), 2);

    // 5. 429 quota_usage_checker path persists snapshot back into kv_state and RuntimeAgentDescriptor.
    fs::write(&usage_mode, "ok").expect("set ok mode");
    let checked = registry
        .query_agy_usage_for_quota_check(workspace.clone())
        .await
        .expect("quota_usage_checker succeeds");
    assert_eq!(checked.groups[0].buckets[0].remaining_percent, 63);
    assert_eq!(read_usage_calls(), 3);
    let agy_desc = registry
        .list_agents()
        .into_iter()
        .find(|agent| agent.id == "agy")
        .expect("agy agent");
    assert_eq!(
        agy_desc
            .usage_quota
            .as_ref()
            .expect("cached quota after precheck")
            .groups[0]
            .buckets[0]
            .remaining_percent,
        63
    );

    // 6. Failure circuit breaker: build a zero-cooldown registry, fail once on auth_required,
    //    verify no alert/recycle occurs and subsequent heavy turns do not retry.
    let breaker_counter = dir.path().join("breaker-counter.txt");
    let breaker_mode = dir.path().join("breaker-mode.txt");
    fs::write(&breaker_mode, "auth_required").expect("set auth_required");
    let breaker_agy = write_mock_agy_usage_script(dir.path(), &breaker_counter, &breaker_mode);
    let mut breaker_cfg =
        RuntimeRegistryConfig::new(db.clone(), state_dir.clone(), workspace.clone());
    breaker_cfg.codex_acp_binary = dir
        .path()
        .join("missing-codex")
        .to_string_lossy()
        .to_string();
    breaker_cfg.agy_binary = breaker_agy.to_string_lossy().to_string();
    breaker_cfg.agy_probe_timeout = Duration::from_secs(10);
    breaker_cfg.agy_host_gemini_dir = Some(host_gemini_dir);
    breaker_cfg.agy_usage_auto_refresh_min_turn_ms = 1;
    breaker_cfg.agy_usage_auto_refresh_cooldown_ms = 0;
    breaker_cfg.agy_usage_auto_refresh_failure_cooldown_ms = 60_000;
    let breaker_registry = RuntimeRegistry::new(breaker_cfg);
    breaker_registry.probe_all().await;
    let breaker_gen = breaker_registry.agy_generation();

    breaker_registry.handle_agy_turn_succeeded(TurnSuccessMetrics {
        turn_generation: Some(breaker_gen),
        elapsed_ms: 1_000,
        tool_call_count: 1,
        subagent_count: 0,
        workspace_root: workspace.clone(),
    });
    let wait_breaker = std::time::Instant::now() + Duration::from_secs(5);
    while fs::read_to_string(&breaker_counter)
        .map(|s| s.lines().count())
        .unwrap_or(0)
        < 1
        && std::time::Instant::now() < wait_breaker
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Trigger another heavy turn immediately: circuit breaker must keep calls at 1 and agy ready.
    breaker_registry.handle_agy_turn_succeeded(TurnSuccessMetrics {
        turn_generation: Some(breaker_gen),
        elapsed_ms: 1_000,
        tool_call_count: 1,
        subagent_count: 0,
        workspace_root: workspace,
    });
    tokio::time::sleep(Duration::from_millis(120)).await;
    let breaker_calls = fs::read_to_string(&breaker_counter)
        .map(|s| s.lines().count())
        .unwrap_or(0);
    assert_eq!(breaker_calls, 1, "circuit breaker must stop retries");
    let breaker_agy_desc = breaker_registry
        .list_agents()
        .into_iter()
        .find(|agent| agent.id == "agy")
        .expect("agy agent");
    assert!(
        breaker_agy_desc.ready,
        "silent background /usage failure must not mark agy unready or emit noisy alert"
    );

    registry.shutdown_all().await;
    breaker_registry.shutdown_all().await;
}

#[tokio::test]
async fn startup_cleanup_deletes_legacy_multi_account_agy_state_and_preserves_host_credentials() {
    let dir = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let state_dir = dir.path().join("state");
    let legacy_isolated_dir = state_dir
        .join("providers")
        .join("agy")
        .join("deadbeef12345678")
        .join("antigravity-acp");
    fs::create_dir_all(&legacy_isolated_dir).expect("legacy isolated dir");
    fs::write(
        legacy_isolated_dir.join("antigravity-oauth-token"),
        r#"{"token":"legacy-isolated-secret"}"#,
    )
    .expect("legacy isolated token");

    let host_gemini_dir = dir.path().join("host-gemini");
    seed_host_agy_credentials(&host_gemini_dir, "host.keep@example.com", "host-keep-tok");

    // Seed legacy multi-account rows in kv_state alongside unrelated rows that MUST survive.
    {
        let conn = db.connect().expect("conn");
        conn.execute(
            "INSERT INTO kv_state (namespace, key, value, updated_at) VALUES (?1, ?2, ?3, 1000)",
            rusqlite::params!["web_agy_accounts", "acct-old", r#"{"id":"acct-old"}"#],
        )
        .expect("seed web_agy_accounts");
        conn.execute(
            "INSERT INTO kv_state (namespace, key, value, updated_at) VALUES (?1, ?2, ?3, 1000)",
            rusqlite::params!["web_agy_default_account", "account_id", "acct-old"],
        )
        .expect("seed web_agy_default_account");
        conn.execute(
            "INSERT INTO kv_state (namespace, key, value, updated_at) VALUES (?1, ?2, ?3, 1000)",
            rusqlite::params!["web_agy_default_account", "host_import_v1", "1"],
        )
        .expect("seed host_import_v1");
        let quota_json = json!({
            "groups": [{
                "name": "Gemini Models",
                "buckets": [{
                    "id": "gemini-5h",
                    "name": "Five Hour Limit Remaining",
                    "window": "5h",
                    "remainingFraction": 0.8,
                    "remainingPercent": 80
                }]
            }],
            "queriedAt": 1_795_900_000_000i64
        })
        .to_string();
        conn.execute(
            "INSERT INTO kv_state (namespace, key, value, updated_at) VALUES (?1, ?2, ?3, 1000)",
            rusqlite::params![AGY_USAGE_QUOTA_NAMESPACE, "acct-old", &quota_json],
        )
        .expect("seed legacy quota");
        conn.execute(
            "INSERT INTO kv_state (namespace, key, value, updated_at) VALUES (?1, ?2, ?3, 1000)",
            rusqlite::params![
                AGY_USAGE_QUOTA_NAMESPACE,
                AGY_DEFAULT_ACCOUNT_ID,
                &quota_json
            ],
        )
        .expect("seed default quota");
        conn.execute(
            "INSERT INTO kv_state (namespace, key, value, updated_at) VALUES (?1, ?2, ?3, 1000)",
            rusqlite::params![
                "web_upstream_credentials",
                "runtime:agy\0profile:agy-account-acct-old",
                r#"{"version":1}"#
            ],
        )
        .expect("seed legacy agy credential");
        conn.execute(
            "INSERT INTO kv_state (namespace, key, value, updated_at) VALUES (?1, ?2, ?3, 1000)",
            rusqlite::params![
                "web_upstream_credentials",
                "provider:openai-custom",
                r#"{"version":1}"#
            ],
        )
        .expect("seed unrelated provider credential");
        conn.execute(
            "INSERT INTO kv_state (namespace, key, value, updated_at) VALUES (?1, ?2, ?3, 1000)",
            rusqlite::params![LANE_AGENT_NAMESPACE, "user-1::proj-a::main", "agy:acct-old"],
        )
        .expect("seed legacy agy lane agent");
        conn.execute(
            "INSERT INTO kv_state (namespace, key, value, updated_at) VALUES (?1, ?2, ?3, 1000)",
            rusqlite::params![LANE_AGENT_NAMESPACE, "user-1::proj-b::main", "codex"],
        )
        .expect("seed codex lane agent");
    }

    let mock_agy = write_mock_agy_script(dir.path());
    let mut reg_cfg = RuntimeRegistryConfig::new(db.clone(), state_dir.clone(), workspace);
    reg_cfg.codex_acp_binary = dir
        .path()
        .join("missing-codex")
        .to_string_lossy()
        .to_string();
    reg_cfg.agy_binary = mock_agy.to_string_lossy().to_string();
    reg_cfg.agy_probe_timeout = Duration::from_secs(10);
    reg_cfg.agy_host_gemini_dir = Some(host_gemini_dir.clone());
    let registry = RuntimeRegistry::new(reg_cfg);
    registry.probe_all().await;

    // 1. Legacy isolated directory on disk was completely removed, while host credentials remain intact.
    assert!(
        !state_dir.join("providers").join("agy").exists(),
        "legacy <state_dir>/providers/agy directory must be deleted on startup"
    );
    assert!(
        host_gemini_dir
            .join(AGY_HOST_CLI_DIR_NAME)
            .join("antigravity-oauth-token")
            .exists(),
        "host OAuth token must remain untouched"
    );

    // 2. Legacy DB rows cleaned up and lane preferences normalized without touching unrelated state.
    {
        let conn = db.connect().expect("conn");
        let count_ns = |ns: &str| -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM kv_state WHERE namespace = ?1",
                [ns],
                |row| row.get(0),
            )
            .expect("count ns")
        };
        assert_eq!(count_ns("web_agy_accounts"), 0);
        assert_eq!(count_ns("web_agy_default_account"), 0);

        let quota_keys: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT key FROM kv_state WHERE namespace = ?1 ORDER BY key ASC")
                .expect("quota stmt");
            stmt.query_map([AGY_USAGE_QUOTA_NAMESPACE], |row| row.get(0))
                .expect("quota rows")
                .filter_map(Result::ok)
                .collect()
        };
        assert_eq!(quota_keys, vec![AGY_DEFAULT_ACCOUNT_ID.to_string()]);

        let cred_keys: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT key FROM kv_state WHERE namespace = 'web_upstream_credentials'")
                .expect("cred stmt");
            stmt.query_map([], |row| row.get(0))
                .expect("cred rows")
                .filter_map(Result::ok)
                .collect()
        };
        assert_eq!(cred_keys, vec!["provider:openai-custom".to_string()]);

        let migrated_lane: String = conn
            .query_row(
                "SELECT value FROM kv_state WHERE namespace = ?1 AND key = 'user-1::proj-a::main'",
                [LANE_AGENT_NAMESPACE],
                |row| row.get(0),
            )
            .expect("migrated lane");
        assert_eq!(migrated_lane, AGY_DEFAULT_AGENT_ID);

        let untouched_lane: String = conn
            .query_row(
                "SELECT value FROM kv_state WHERE namespace = ?1 AND key = 'user-1::proj-b::main'",
                [LANE_AGENT_NAMESPACE],
                |row| row.get(0),
            )
            .expect("codex lane");
        assert_eq!(untouched_lane, CODEX_AGENT_ID);
    }

    // 3. Legacy `agy:*` IDs resolve cleanly to `"agy"`, and host account is ready with preserved quota.
    assert_eq!(
        registry.resolve_runtime_agent_id("agy:acct-old").as_deref(),
        Some(AGY_DEFAULT_AGENT_ID)
    );
    assert_eq!(
        registry.resolve_active_agent_for_lane("user-1::proj-a::main"),
        AGY_DEFAULT_AGENT_ID
    );
    let accounts = registry.list_agy_accounts().await;
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].id, AGY_DEFAULT_ACCOUNT_ID);
    assert_eq!(accounts[0].agent_id, AGY_DEFAULT_AGENT_ID);
    assert!(accounts[0].ready);
    assert_eq!(
        accounts[0].account_email.as_deref(),
        Some("host.keep@example.com")
    );
    assert!(accounts[0].usage_quota.is_some());

    registry.shutdown_all().await;
}

#[tokio::test]
async fn agy_runner_remains_usable_after_logout_and_relogin() {
    let fixture = build_runtime_fixture();
    fixture.registry.probe_all().await;
    let cookie = login_cookie(&fixture.app).await;
    let routing = RoutingPromptRunner::new(Arc::clone(&fixture.registry));
    let workspace_root = fixture
        ._dir
        .path()
        .join("workspace")
        .to_string_lossy()
        .to_string();

    let run_agy_turn = |id: i64, cmid: &str, text: &str| {
        let routing = &routing;
        let workspace_root = workspace_root.clone();
        let cmid = cmid.to_string();
        let text = text.to_string();
        async move {
            let mut payload = serde_json::Map::new();
            payload.insert("text".to_string(), json!(text));
            payload.insert("agentId".to_string(), json!(AGY_DEFAULT_AGENT_ID));
            let turn = LaneTurn {
                kind: LaneTurnKind::UserPrompt,
                key: LaneTurnKey::PromptQueue(id),
                client_message_id: cmid,
                auth_user_id: "user-1".to_string(),
                user_id: 1,
                session_id: "proj-agy-reauth".to_string(),
                chat_session_id: "acopilot".to_string(),
                history_key: "user-1::proj-agy-reauth::acopilot:generation:1".to_string(),
                logical_history_key: "user-1::proj-agy-reauth::acopilot".to_string(),
                lane_namespace: ads_state::WEB_ACOPILOT_NAMESPACE.to_string(),
                lane_generation: 1,
                workspace_root,
                payload,
                history_display_text: None,
                created_at: 1_000 + id,
                started_at: None,
            };
            let events = Arc::new(Mutex::new(Vec::<Value>::new()));
            let events_ref = Arc::clone(&events);
            let outcome = routing
                .run_lane_turn(
                    turn,
                    PromptRunContext::new(Arc::new(move |ev| {
                        events_ref.lock().expect("events").push(ev);
                    })),
                )
                .await
                .expect("run_lane_turn state result");
            let collected = events.lock().expect("events").clone();
            (outcome, collected)
        }
    };

    // Seed an unrelated Codex persisted ACP thread row to verify AGY recycle leaves it intact.
    let codex_thread_key =
        "user-1::proj-agy-reauth::acopilot:generation:1::/tmp::codex::default::acopilot";
    {
        let conn = fixture.db.connect().expect("conn");
        conn.execute(
            "INSERT INTO kv_state (namespace, key, value, updated_at) VALUES (?1, ?2, ?3, 1000)",
            rusqlite::params![ACP_THREAD_NAMESPACE, codex_thread_key, "codex-sess-keep"],
        )
        .expect("seed codex thread");
    }

    let persisted_thread_keys = || -> Vec<String> {
        let conn = fixture.db.connect().expect("conn");
        let mut stmt = conn
            .prepare("SELECT key FROM kv_state WHERE namespace = ?1 ORDER BY key ASC")
            .expect("stmt");
        stmt.query_map([ACP_THREAD_NAMESPACE], |row| row.get(0))
            .expect("rows")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect keys")
    };

    // 1. Baseline AGY turn before logout/re-auth succeeds on host.user@example.com.
    let (outcome_1, events_1) = run_agy_turn(1, "agy-reauth-1", "before logout").await;
    assert!(outcome_1.ok, "baseline turn failed: {:?}", outcome_1.error);
    let result_1 = events_1
        .iter()
        .find(|ev| ev["type"] == "result")
        .cloned()
        .expect("baseline result event");
    assert_eq!(result_1["contextMode"], json!("fresh"));
    assert!(
        result_1["output"]
            .as_str()
            .unwrap_or_default()
            .contains("before logout [via-mock-agy]"),
        "missing expected baseline result: {events_1:?}"
    );
    let thread_1 = result_1["threadId"]
        .as_str()
        .expect("baseline threadId")
        .to_string();
    assert!(
        thread_1.starts_with("agy-sess-host.user@example.com-"),
        "unexpected baseline threadId: {thread_1}"
    );
    assert_eq!(persisted_thread_keys().len(), 2);

    // 2. Logout recycles live subprocesses, clears AGY persisted threads (preserving codex),
    // and marks AGY unauthenticated without poisoning the runner.
    let (status, _) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts/default/logout",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        persisted_thread_keys(),
        vec![codex_thread_key.to_string()],
        "logout must clear AGY web_acp_thread rows while preserving codex rows"
    );
    let err = fixture
        .registry
        .runner_for(AGY_DEFAULT_AGENT_ID)
        .err()
        .expect("runner_for must reject while signed out");
    assert!(
        err.to_ascii_lowercase().contains("sign in"),
        "expected sign-in error while logged out, got: {err}"
    );

    // 3. Complete fresh OAuth login as work.user@example.com -> subsequent turn must start a
    // fresh session on the new account (not turn_cancelled and not stale cross-account resume).
    let (status, _) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/start",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, completed) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/complete",
        &cookie,
        Some(json!({ "code": "ok-code" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    assert_eq!(completed["ready"], json!(true));

    let (outcome_2, events_2) = run_agy_turn(2, "agy-reauth-2", "after logout and login").await;
    assert!(
        outcome_2.ok,
        "turn after logout+login must succeed instead of turn_cancelled: {:?} events={events_2:?}",
        outcome_2.error
    );
    assert!(
        !events_2
            .iter()
            .any(|ev| ev["type"] == "error" && ev["errorInfo"]["code"] == "turn_cancelled"),
        "unexpected turn_cancelled after login: {events_2:?}"
    );
    let result_2 = events_2
        .iter()
        .find(|ev| ev["type"] == "result")
        .cloned()
        .expect("post-login result event");
    assert_eq!(result_2["contextMode"], json!("fresh"));
    let output_2 = result_2["output"].as_str().unwrap_or_default();
    assert!(
        output_2.starts_with("after logout and login") && output_2.ends_with("[via-mock-agy]"),
        "missing expected post-login result: {events_2:?}"
    );
    let thread_2 = result_2["threadId"]
        .as_str()
        .expect("post-login threadId")
        .to_string();
    assert_ne!(thread_2, thread_1);
    assert!(
        thread_2.starts_with("agy-sess-work.user@example.com-"),
        "expected new account session after logout+login, got: {thread_2}"
    );

    // 4. In-place re-authentication (without prior logout) also clears AGY persisted threads
    // and starts a fresh subprocess/session cleanly.
    let (status, _) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/start",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, reauthed) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/complete",
        &cookie,
        Some(json!({ "code": "ok-code" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reauthed}");
    assert_eq!(reauthed["ready"], json!(true));
    assert_eq!(
        persisted_thread_keys(),
        vec![codex_thread_key.to_string()],
        "in-place re-auth must clear AGY web_acp_thread rows while preserving codex rows"
    );

    let (outcome_3, events_3) = run_agy_turn(3, "agy-reauth-3", "after in-place reauth").await;
    assert!(
        outcome_3.ok,
        "turn after in-place re-auth must succeed instead of turn_cancelled: {:?} events={events_3:?}",
        outcome_3.error
    );
    let result_3 = events_3
        .iter()
        .find(|ev| ev["type"] == "result")
        .cloned()
        .expect("post-reauth result event");
    assert_eq!(result_3["contextMode"], json!("fresh"));
    let output_3 = result_3["output"].as_str().unwrap_or_default();
    assert!(
        output_3.starts_with("after in-place reauth") && output_3.ends_with("[via-mock-agy]"),
        "missing expected post-reauth result: {events_3:?}"
    );
    let thread_3 = result_3["threadId"]
        .as_str()
        .expect("post-reauth threadId")
        .to_string();
    assert_ne!(
        thread_3, thread_2,
        "in-place re-auth must allocate a fresh session on a new subprocess"
    );

    fixture.registry.shutdown_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn agy_usage_and_refresh_sync_external_host_credential_drift() {
    let dir = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");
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
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let workspace_db =
        Arc::new(WorkspaceDb::open(dir.path().join("workspaces.db")).expect("workspaces db"));

    let usage_counter = dir.path().join("usage-counter.txt");
    let usage_mode = dir.path().join("usage-mode.txt");
    let host_gemini_dir = dir.path().join("host-gemini");
    seed_host_agy_credentials(&host_gemini_dir, "first.user@example.com", "first-tok");
    let mock_agy = write_mock_agy_usage_script(dir.path(), &usage_counter, &usage_mode);

    let mut reg_cfg = RuntimeRegistryConfig::new(db.clone(), state_dir.clone(), workspace.clone());
    reg_cfg.preferred_default_agent_id = NATIVE_AGENT_ID.to_string();
    reg_cfg.codex_acp_binary = dir
        .path()
        .join("missing-codex")
        .to_string_lossy()
        .to_string();
    reg_cfg.agy_binary = mock_agy.to_string_lossy().to_string();
    reg_cfg.agy_probe_timeout = Duration::from_secs(10);
    reg_cfg.agy_host_gemini_dir = Some(host_gemini_dir.clone());
    let registry = RuntimeRegistry::new(reg_cfg);

    let mut origins = HashSet::new();
    origins.insert("http://localhost".to_string());
    let app = build_router(
        Arc::clone(&auth),
        RouterConfig::new(
            CookieSecureMode::Never,
            vec![workspace.clone()],
            origins,
            Arc::clone(&workspace_db),
            workspace,
        )
        .with_workspace_state_dir(state_dir)
        .with_runtime_registry(Arc::clone(&registry)),
    );
    let cookie = login_cookie(&app).await;

    registry.probe_all().await;
    let (status, initial_accounts) =
        authed_request(&app, "GET", "/api/runtimes/agy/accounts", &cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        initial_accounts[0]["accountEmail"],
        json!("first.user@example.com")
    );

    // 1. External CLI process overwrites the host OAuth token with another account.
    seed_host_agy_credentials(&host_gemini_dir, "second.user@example.com", "second-tok");

    // Query usage must sync probe.account_email and label to the on-disk account.
    let (status, updated) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/usage",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["accountEmail"], json!("second.user@example.com"));
    assert_eq!(updated["label"], json!("second.user@example.com"));
    assert!(updated["usageQuota"].is_object());

    let (status, runtimes_snap) = authed_request(&app, "GET", "/api/runtimes", &cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    let agy_agent = runtimes_snap["agents"]
        .as_array()
        .expect("agents")
        .iter()
        .find(|agent| agent["id"] == AGY_DEFAULT_AGENT_ID)
        .cloned()
        .expect("agy agent");
    assert_eq!(agy_agent["accountEmail"], json!("second.user@example.com"));

    // 2. Race during an in-flight /usage query (host file switched mid-flight) returns 409 Conflict
    // and does not persist stale quota under the newer account.
    let started_gate = dir.path().join("drift-gate-started.txt");
    let release_gate = dir.path().join("drift-gate-release.txt");
    fs::write(
        &usage_mode,
        format!("gate:{}:{}", started_gate.display(), release_gate.display()),
    )
    .expect("set gate mode");

    let app_for_inflight = app.clone();
    let cookie_for_inflight = cookie.clone();
    let inflight = tokio::spawn(async move {
        authed_request(
            &app_for_inflight,
            "POST",
            "/api/runtimes/agy/usage",
            &cookie_for_inflight,
            None,
        )
        .await
    });
    let wait_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !started_gate.exists() && std::time::Instant::now() < wait_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(started_gate.exists(), "gated /usage subprocess must start");
    seed_host_agy_credentials(&host_gemini_dir, "third.user@example.com", "third-tok");
    fs::write(&release_gate, "go\n").expect("release gate");
    let (race_status, _) = inflight.await.expect("join inflight");
    assert_eq!(race_status, StatusCode::CONFLICT);
    fs::write(&usage_mode, "ok").expect("reset usage mode");

    let (status, post_race) =
        authed_request(&app, "GET", "/api/runtimes/agy/accounts", &cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        post_race[0]["accountEmail"],
        json!("third.user@example.com")
    );
    assert!(
        post_race[0].get("usageQuota").is_none(),
        "mid-flight account drift must invalidate stale quota: {post_race}"
    );

    // Populate quota for third.user, then verify refresh detects external switch and clears quota.
    let (status, third_usage) =
        authed_request(&app, "POST", "/api/runtimes/agy/usage", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{third_usage}");
    assert!(third_usage["usageQuota"].is_object());

    seed_host_agy_credentials(&host_gemini_dir, "fourth.user@example.com", "fourth-tok");
    let (status, refreshed) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/refresh",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{refreshed}");
    assert_eq!(refreshed["accountEmail"], json!("fourth.user@example.com"));
    assert!(
        refreshed.get("usageQuota").is_none(),
        "refresh observing external account switch must clear prior account quota"
    );

    // 3. External sign-out while /usage returns auth_required transitions state to authentication_required.
    let _ = fs::remove_file(
        host_gemini_dir
            .join(AGY_HOST_CLI_DIR_NAME)
            .join("antigravity-oauth-token"),
    );
    fs::write(&usage_mode, "auth_required").expect("set auth_required");
    let (status, _) = authed_request(&app, "POST", "/api/runtimes/agy/usage", &cookie, None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    let (status, signed_out_accounts) =
        authed_request(&app, "GET", "/api/runtimes/agy/accounts", &cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(signed_out_accounts[0]["ready"], json!(false));
    assert_eq!(
        signed_out_accounts[0]["status"],
        json!("authentication_required")
    );
    assert!(signed_out_accounts[0].get("accountEmail").is_none());

    registry.shutdown_all().await;
}

#[tokio::test]
async fn agy_logout_keeps_active_ws_agent_pinned_and_rejects_requests_without_auto_fallback() {
    let fixture = build_runtime_fixture();
    fixture.registry.probe_all().await;
    let cookie = login_cookie(&fixture.app).await;

    // Seed a Native provider-backed conversation model with a generated `model-<uuid>` ID.
    let (status, provider) = authed_request(
        &fixture.app,
        "POST",
        "/api/model-providers",
        &cookie,
        Some(json!({
            "name": "NativeOpenAI",
            "baseUrl": "https://api.example.com/v1",
            "wireApi": "responses",
            "isEnabled": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{provider}");
    let provider_id = provider["id"].as_str().expect("provider id").to_string();

    let (status, native_model) = authed_request(
        &fixture.app,
        "POST",
        "/api/model-configs",
        &cookie,
        Some(json!({
            "modelId": "gpt-5.6-luna",
            "displayName": "gpt-5.6-luna",
            "provider": "NativeOpenAI",
            "providerId": provider_id,
            "isEnabled": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{native_model}");
    let native_model_id = native_model["id"]
        .as_str()
        .expect("native model id")
        .to_string();
    assert!(
        native_model_id.starts_with("model-"),
        "expected generated catalog UUID id, got {native_model_id}"
    );

    let (status, service_res) = authed_request(
        &fixture.app,
        "PUT",
        "/api/model-services/conversation",
        &cookie,
        Some(json!({
            "modelIds": [native_model_id],
            "defaultModelId": native_model_id
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{service_res}");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let app = fixture.app.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // Connect a multiplexed WS with two lanes: `actions` (switches to `agy`) and `acopilot` (stays on `native`).
    let req = Request::builder()
        .method("GET")
        .uri(format!("ws://{addr}/ws"))
        .header(header::HOST, addr.to_string())
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
        .header(
            header::SEC_WEBSOCKET_PROTOCOL,
            "ads-session.agy-logout-mux, ads-chat.main, ads-chat.acopilot",
        )
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, "http://localhost")
        .body(())
        .expect("mux ws req");
    let (mut mux_ws, _) = connect_async(req).await.expect("mux ws connect");

    let mut initial_agents = 0;
    while initial_agents < 2 {
        let frame = recv_json_frame(&mut mux_ws).await;
        if frame["type"] == "agents" {
            initial_agents += 1;
        }
    }

    // Switch only the `actions` lane to `agy`.
    mux_ws
        .send(Message::Text(
            json!({
                "lane": "actions",
                "type": "set_agent",
                "payload": { "agentId": AGY_DEFAULT_AGENT_ID }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send set_agent agy");
    let mut switched_to_agy = false;
    for _ in 0..10 {
        let frame = recv_json_frame(&mut mux_ws).await;
        if frame["type"] == "agents"
            && frame["lane"] == "actions"
            && frame["activeAgentId"] == AGY_DEFAULT_AGENT_ID
        {
            switched_to_agy = true;
            break;
        }
    }
    assert!(switched_to_agy, "actions lane must switch to agy");

    // Sign out of AGY while `actions` is active on `agy` and `acopilot` is active on `native`.
    let (status, logged_out) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts/default/logout",
        &cookie,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{logged_out}");
    assert_eq!(logged_out["ready"], json!(false));

    let mut actions_broadcast: Option<Value> = None;
    let mut acopilot_broadcast: Option<Value> = None;
    for _ in 0..10 {
        let frame = recv_json_frame(&mut mux_ws).await;
        if frame["type"] != "agents" {
            continue;
        }
        match frame.get("lane").and_then(Value::as_str) {
            Some("actions") => actions_broadcast = Some(frame),
            Some("acopilot") => acopilot_broadcast = Some(frame),
            _ => {}
        }
        if actions_broadcast.is_some() && acopilot_broadcast.is_some() {
            break;
        }
    }

    let actions_frame = actions_broadcast.expect("actions lane must receive logout agents frame");
    assert!(
        actions_frame.get("activeAgentId").is_none(),
        "logout must NOT auto-switch actions lane away from pinned agy: {actions_frame}"
    );
    assert!(
        actions_frame.get("effectiveModel").is_none(),
        "logout must NOT inject a fallback native model onto pinned agy lane: {actions_frame}"
    );
    let actions_agy = actions_frame["agents"]
        .as_array()
        .expect("agents array")
        .iter()
        .find(|entry| entry["id"] == AGY_DEFAULT_AGENT_ID)
        .expect("agy entry");
    assert_eq!(actions_agy["ready"], json!(false));

    let acopilot_frame =
        acopilot_broadcast.expect("acopilot lane must receive logout agents frame");
    assert!(
        acopilot_frame.get("activeAgentId").is_none(),
        "lane already on ready native must keep omitting activeAgentId: {acopilot_frame}"
    );

    assert_eq!(
        fixture
            .registry
            .resolve_active_agent_for_lane("user-1::agy-logout-mux::main"),
        AGY_DEFAULT_AGENT_ID,
        "persisted lane runtime must remain pinned to agy even while signed out"
    );

    // Sending model_override on `actions` while pinned `agy` is signed out must fail with
    // runtime_unavailable instead of silently falling back to native.
    mux_ws
        .send(Message::Text(
            json!({
                "lane": "actions",
                "type": "model_override",
                "client_message_id": "cm-override-after-logout",
                "payload": {
                    "model": native_model_id,
                    "model_reasoning_effort": "high"
                }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send model_override");

    let mut override_result: Option<Value> = None;
    for _ in 0..10 {
        let frame = recv_json_frame(&mut mux_ws).await;
        if frame["type"] == "result" && frame["kind"] == "model_override" {
            override_result = Some(frame);
            break;
        }
    }
    let override_result = override_result.expect("expected model_override result frame");
    assert_eq!(override_result["ok"], json!(false), "{override_result}");
    assert_eq!(
        override_result["errorInfo"]["code"],
        json!("runtime_unavailable"),
        "{override_result}"
    );
    assert_eq!(
        override_result["activeAgentId"],
        json!(AGY_DEFAULT_AGENT_ID)
    );

    // Sending a prompt on `actions` without explicit agentId must be rejected instead of
    // silently dispatching to native.
    mux_ws
        .send(Message::Text(
            json!({
                "lane": "actions",
                "type": "prompt",
                "client_message_id": "cm-prompt-after-logout",
                "payload": {
                    "text": "should not auto-switch to native"
                }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send prompt after logout");

    let mut prompt_rejection: Option<Value> = None;
    for _ in 0..10 {
        let frame = recv_json_frame(&mut mux_ws).await;
        if frame["type"] == "error" && frame["clientMessageId"] == "cm-prompt-after-logout" {
            prompt_rejection = Some(frame);
            break;
        }
    }
    let prompt_rejection = prompt_rejection.expect("expected prompt rejection error frame");
    assert_eq!(prompt_rejection["rejectedBeforeAck"], json!(true));
    assert!(
        fixture.native_runner.calls().is_empty(),
        "signed-out agy prompt must never silently execute on native"
    );

    // Explicitly switching `actions` to `native` via set_agent allows model_override to succeed.
    mux_ws
        .send(Message::Text(
            json!({
                "lane": "actions",
                "type": "set_agent",
                "payload": { "agentId": NATIVE_AGENT_ID }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("explicit set_agent native");
    let mut switched_to_native = false;
    for _ in 0..10 {
        let frame = recv_json_frame(&mut mux_ws).await;
        if frame["type"] == "agents"
            && frame["lane"] == "actions"
            && frame["activeAgentId"] == NATIVE_AGENT_ID
        {
            switched_to_native = true;
            break;
        }
    }
    assert!(
        switched_to_native,
        "explicit set_agent must switch lane to native"
    );

    mux_ws
        .send(Message::Text(
            json!({
                "lane": "actions",
                "type": "model_override",
                "client_message_id": "cm-override-after-explicit-switch",
                "payload": {
                    "model": native_model_id,
                    "model_reasoning_effort": "high"
                }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send model_override after explicit switch");

    let mut explicit_override: Option<Value> = None;
    for _ in 0..10 {
        let frame = recv_json_frame(&mut mux_ws).await;
        if frame["type"] == "result" && frame["kind"] == "model_override" {
            explicit_override = Some(frame);
            break;
        }
    }
    let explicit_override = explicit_override.expect("expected model_override result after switch");
    assert_eq!(explicit_override["ok"], json!(true), "{explicit_override}");
    assert_eq!(explicit_override["activeAgentId"], json!(NATIVE_AGENT_ID));
    assert_eq!(explicit_override["model"], json!(native_model_id));

    drop(mux_ws);
    server.abort();
    fixture.registry.shutdown_all().await;
}

#[tokio::test]
async fn cold_start_keeps_persisted_agy_lane_pinned_until_probe_completes() {
    // 1. Cold-start WS connection with persisted `agy` must immediately report `activeAgentId: "agy"`
    //    (with `agy.ready: false`) instead of temporarily switching to `native`. A passive
    //    `model_override` with a stale Native model awaits `ensure_probed()` and rejects cleanly
    //    with `conversation_model_unavailable`, `activeAgentId: "agy"`, and `source: "sync"`.
    let fixture = build_runtime_fixture();
    let cookie = login_cookie(&fixture.app).await;

    let (status, provider) = authed_request(
        &fixture.app,
        "POST",
        "/api/model-providers",
        &cookie,
        Some(json!({
            "name": "NativeOpenAI",
            "baseUrl": "https://api.example.com/v1",
            "wireApi": "responses",
            "isEnabled": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{provider}");
    let provider_id = provider["id"].as_str().expect("provider id").to_string();

    let (status, native_model) = authed_request(
        &fixture.app,
        "POST",
        "/api/model-configs",
        &cookie,
        Some(json!({
            "modelId": "gemini-4-neon",
            "displayName": "gemini-4-neon",
            "provider": "NativeOpenAI",
            "providerId": provider_id,
            "isEnabled": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{native_model}");
    let native_model_id = native_model["id"]
        .as_str()
        .expect("native model id")
        .to_string();

    let (status, service_res) = authed_request(
        &fixture.app,
        "PUT",
        "/api/model-services/conversation",
        &cookie,
        Some(json!({
            "modelIds": [native_model_id],
            "defaultModelId": native_model_id
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{service_res}");

    // Seed persisted `web_lane_agent = "agy"` BEFORE initial probing completes.
    let logical_key = "user-1::cold-start-override::acopilot";
    fixture
        .registry
        .save_lane_agent(logical_key, AGY_DEFAULT_AGENT_ID)
        .expect("seed persisted agy lane agent");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let app = fixture.app.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let req = Request::builder()
        .method("GET")
        .uri(format!("ws://{addr}/ws"))
        .header(header::HOST, addr.to_string())
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
        .header(
            header::SEC_WEBSOCKET_PROTOCOL,
            "ads-session.cold-start-override, ads-chat.acopilot",
        )
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, "http://localhost")
        .body(())
        .expect("ws req");
    let (mut ws, _) = tokio_tungstenite::connect_async(req)
        .await
        .expect("connect ws");

    let mut welcome_agent = None;
    for _ in 0..8 {
        let frame = recv_json_frame(&mut ws).await;
        if frame["type"] == "welcome" {
            welcome_agent = frame["activeAgentId"].as_str().map(str::to_string);
            break;
        }
    }
    assert_eq!(
        welcome_agent.as_deref(),
        Some(AGY_DEFAULT_AGENT_ID),
        "cold-start WS before probe completion must keep persisted agy pinned"
    );

    ws.send(Message::Text(
        json!({
            "type": "model_override",
            "client_message_id": "cm-cold-start-sync",
            "payload": {
                "model": native_model_id,
                "model_reasoning_effort": "high",
                "source": "sync"
            }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send passive model_override");

    let mut override_failure: Option<Value> = None;
    for _ in 0..12 {
        let frame = recv_json_frame(&mut ws).await;
        if frame["type"] == "result" && frame["kind"] == "model_override" {
            override_failure = Some(frame);
            break;
        }
    }

    let failure = override_failure.expect("expected passive model_override result");
    assert_eq!(failure["ok"], json!(false), "{failure}");
    assert_eq!(failure["source"], json!("sync"), "{failure}");
    assert_eq!(
        failure["activeAgentId"],
        json!(AGY_DEFAULT_AGENT_ID),
        "{failure}"
    );
    assert_eq!(
        failure["errorInfo"]["code"],
        json!("conversation_model_unavailable")
    );
    assert_eq!(
        failure["errorInfo"]["requestedModel"],
        json!(native_model_id)
    );

    drop(ws);
    server.abort();
    fixture.registry.shutdown_all().await;

    // 2. Completing `probe_all()` broadcasts live `agy.ready = true` on a cold-started WS
    //    connection that stayed pinned on `agy` throughout cold start.
    let fixture2 = build_runtime_fixture();
    let cookie2 = login_cookie(&fixture2.app).await;
    fixture2
        .registry
        .save_lane_agent(
            "user-1::cold-start-broadcast::acopilot",
            AGY_DEFAULT_AGENT_ID,
        )
        .expect("seed persisted agy lane agent 2");

    let listener2 = TcpListener::bind("127.0.0.1:0").await.expect("bind2");
    let addr2 = listener2.local_addr().expect("addr2");
    let app2 = fixture2.app.clone();
    let server2 = tokio::spawn(async move {
        let _ = axum::serve(listener2, app2).await;
    });

    let req2 = Request::builder()
        .method("GET")
        .uri(format!("ws://{addr2}/ws"))
        .header(header::HOST, addr2.to_string())
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
        .header(
            header::SEC_WEBSOCKET_PROTOCOL,
            "ads-session.cold-start-broadcast, ads-chat.acopilot",
        )
        .header(header::COOKIE, &cookie2)
        .header(header::ORIGIN, "http://localhost")
        .body(())
        .expect("ws req2");
    let (mut ws2, _) = tokio_tungstenite::connect_async(req2)
        .await
        .expect("connect ws2");

    let mut saw_initial_agents = false;
    for _ in 0..8 {
        let frame = recv_json_frame(&mut ws2).await;
        if frame["type"] == "agents" {
            assert_eq!(frame["activeAgentId"], json!(AGY_DEFAULT_AGENT_ID));
            let initial_agy = frame["agents"]
                .as_array()
                .expect("initial agents array")
                .iter()
                .find(|entry| entry["id"] == AGY_DEFAULT_AGENT_ID)
                .expect("initial agy entry");
            assert_eq!(initial_agy["ready"], json!(false));
            saw_initial_agents = true;
            break;
        }
    }
    assert!(saw_initial_agents);

    fixture2.registry.probe_all().await;

    let mut ready_broadcast: Option<Value> = None;
    for _ in 0..8 {
        let frame = recv_json_frame(&mut ws2).await;
        if frame["type"] == "agents" {
            ready_broadcast = Some(frame);
            break;
        }
    }
    let ready_frame = ready_broadcast.expect("probe_all broadcast must reach connected WS");
    assert!(
        ready_frame.get("activeAgentId").is_none(),
        "pinned agy lane must remain unchanged across probe completion: {ready_frame}"
    );
    let agy_ready = ready_frame["agents"]
        .as_array()
        .expect("ready agents array")
        .iter()
        .find(|entry| entry["id"] == AGY_DEFAULT_AGENT_ID)
        .expect("ready agy entry");
    assert_eq!(agy_ready["ready"], json!(true));

    drop(ws2);
    server2.abort();
    fixture2.registry.shutdown_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn agy_verification_challenge_propagates_across_usage_chat_and_clears_on_refresh() {
    let dir = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");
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
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let workspace_db =
        Arc::new(WorkspaceDb::open(dir.path().join("workspaces.db")).expect("workspaces db"));

    let host_gemini_dir = dir.path().join("host-gemini");
    seed_host_agy_credentials(&host_gemini_dir, "verify-user@example.com", "tok-1");
    let mode_file = dir.path().join("verify-mode.txt");
    fs::write(&mode_file, "verify_usage_and_prompt").expect("write mode");

    let script_path = dir.path().join("mock-agy-verification-flow.py");
    let script = format!(
        r#"#!/usr/bin/env python3
import json, os, pathlib, sys

mode_file = pathlib.Path({mode_file:?})
mode = mode_file.read_text(encoding="utf-8").strip() if mode_file.exists() else "ok"

usage_url = "https://accounts.google.com/v3/signin/continue?plt=usagePlt01&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini"
prompt_url = "https://accounts.google.com/v3/signin/continue?plt=promptPlt02&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini"

if len(sys.argv) >= 3 and sys.argv[1] == "-p" and sys.argv[2] == "/usage":
    if mode in ("verify_usage_and_prompt", "verify_blocking"):
        print("Eligibility check failed: Your current account is not eligible for Antigravity. Verify your account to continue.", file=sys.stderr)
        print("", file=sys.stderr)
        print("Please verify your account in your browser to continue:", file=sys.stderr)
        print(usage_url, file=sys.stderr)
        sys.exit(1)
    print(json.dumps({{
        "status": "SUCCESS",
        "command": {{
            "name": "usage",
            "data": {{
                "groups": [{{
                    "name": "Gemini",
                    "buckets": [{{
                        "id": "5h",
                        "name": "5h",
                        "window": "5h",
                        "remaining_fraction": 0.9
                    }}]
                }}]
            }}
        }}
    }}), flush=True)
    sys.exit(0)

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    req = json.loads(raw)
    rid = req.get("id")
    method = req.get("method")
    if method == "initialize":
        resp = {{
            "jsonrpc": "2.0",
            "id": rid,
            "result": {{
                "protocolVersion": 1,
                "agentInfo": {{"name": "Antigravity ACP Server", "version": "1.5.24"}},
                "agentCapabilities": {{"loadSession": True}},
                "authMethods": [{{"id": "oauth-personal", "name": "Log in with Google"}}]
            }}
        }}
    elif method == "session/new":
        if mode == "verify_blocking":
            resp = {{
                "jsonrpc": "2.0",
                "id": rid,
                "error": {{
                    "code": -32000,
                    "message": "Verify your account to continue.",
                    "data": {{
                        "details": [{{
                            "reason": "VALIDATION_REQUIRED",
                            "metadata": {{
                                "validation_error_message": "Verify your account to continue.",
                                "validation_url_link_text": "Verify your account",
                                "validation_url": prompt_url,
                                "validation_learn_more_url": "https://support.google.com/accounts?p=al_alert"
                            }}
                        }}]
                    }}
                }}
            }}
        else:
            resp = {{
                "jsonrpc": "2.0",
                "id": rid,
                "result": {{
                    "sessionId": "sess-verify-http",
                    "configOptions": [{{
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "currentValue": "gemini-4-neon",
                        "options": [{{"value": "gemini-4-neon", "name": "Gemini 4 Neon"}}]
                    }}]
                }}
            }}
    elif method == "session/prompt":
        current_mode = mode_file.read_text(encoding="utf-8").strip() if mode_file.exists() else "ok"
        if current_mode in ("verify_usage_and_prompt", "verify_blocking"):
            resp = {{
                "jsonrpc": "2.0",
                "id": rid,
                "error": {{
                    "code": -32000,
                    "message": "Verify your account to continue.",
                    "data": {{
                        "details": [{{
                            "reason": "VALIDATION_REQUIRED",
                            "metadata": {{
                                "validation_error_message": "Verify your account to continue.",
                                "validation_url_link_text": "Verify your account",
                                "validation_url": prompt_url,
                                "validation_learn_more_url": "https://support.google.com/accounts?p=al_alert"
                            }}
                        }}]
                    }}
                }}
            }}
        else:
            notif = {{
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {{
                    "sessionId": "sess-verify-http",
                    "update": {{
                        "sessionUpdate": "agent_message_chunk",
                        "content": {{"type": "text", "text": "Verified reply ok"}}
                    }}
                }}
            }}
            print(json.dumps(notif), flush=True)
            resp = {{"jsonrpc": "2.0", "id": rid, "result": {{"stopReason": "end_turn"}}}}
    else:
        resp = {{"jsonrpc": "2.0", "id": rid, "result": {{}}}}
    print(json.dumps(resp), flush=True)
"#,
        mode_file = mode_file.to_string_lossy()
    );
    fs::write(&script_path, &script).expect("write mock script");
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))
            .expect("chmod mock script");
    }

    let mut reg_cfg = RuntimeRegistryConfig::new(db.clone(), state_dir.clone(), workspace.clone());
    reg_cfg.preferred_default_agent_id = AGY_DEFAULT_AGENT_ID.to_string();
    reg_cfg.codex_acp_binary = dir
        .path()
        .join("missing-codex")
        .to_string_lossy()
        .to_string();
    reg_cfg.agy_binary = script_path.to_string_lossy().to_string();
    reg_cfg.agy_probe_timeout = Duration::from_secs(10);
    reg_cfg.agy_host_gemini_dir = Some(host_gemini_dir);
    let registry = RuntimeRegistry::new(reg_cfg);

    let mut origins = HashSet::new();
    origins.insert("http://localhost".to_string());
    let app = build_router(
        Arc::clone(&auth),
        RouterConfig::new(
            CookieSecureMode::Never,
            vec![workspace.clone()],
            origins,
            Arc::clone(&workspace_db),
            workspace.clone(),
        )
        .with_workspace_state_dir(state_dir)
        .with_runtime_registry(Arc::clone(&registry)),
    );
    let cookie = login_cookie(&app).await;
    registry.probe_all().await;

    // 1. `/usage` failing with VALIDATION_REQUIRED records verification on account and runtime views.
    let (status, usage_err) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/usage",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{usage_err}");
    let (status, accounts) =
        authed_request(&app, "GET", "/api/runtimes/agy/accounts", &cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        accounts[0]["verification"]["url"]
            .as_str()
            .is_some_and(|u| u.contains("plt=usagePlt01")),
        "expected usage verification URL: {accounts}"
    );

    // 2. Chat turn hitting VALIDATION_REQUIRED emits structured WS errorInfo and updates verification URL.
    let routing_runner = RoutingPromptRunner::new(Arc::clone(&registry));
    let events = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let events_sink = Arc::clone(&events);
    let mut payload = serde_json::Map::new();
    payload.insert("text".to_string(), json!("hello after usage error"));
    payload.insert("agentId".to_string(), json!(AGY_DEFAULT_AGENT_ID));
    let turn = LaneTurn {
        key: LaneTurnKey::PromptQueue(901),
        kind: ads_runtime::LaneTurnKind::UserPrompt,
        client_message_id: "cm-verify-1".to_string(),
        auth_user_id: "user-1".to_string(),
        user_id: 1,
        session_id: "sess-1".to_string(),
        chat_session_id: "main".to_string(),
        history_key: "hist-verify-1".to_string(),
        logical_history_key: "hist-verify-1".to_string(),
        lane_namespace: "web_acopilot".to_string(),
        lane_generation: 1,
        workspace_root: workspace.to_string_lossy().to_string(),
        payload,
        history_display_text: None,
        created_at: 1_700_000_000_000,
        started_at: Some(1_700_000_000_000),
    };
    let outcome = routing_runner
        .run_lane_turn(
            turn,
            PromptRunContext::new(Arc::new(move |ev| {
                events_sink.lock().unwrap().push(ev);
            })),
        )
        .await
        .expect("turn outcome");
    assert!(!outcome.ok);
    let err_event = events
        .lock()
        .unwrap()
        .iter()
        .find(|ev| ev["type"] == "error")
        .cloned()
        .expect("error event emitted");
    assert_eq!(
        err_event["errorInfo"]["code"],
        json!("agy_verification_required")
    );
    assert_eq!(err_event["errorInfo"]["retryable"], json!(true));
    assert!(
        err_event["errorInfo"]["verificationUrl"]
            .as_str()
            .is_some_and(|u| u.contains("plt=promptPlt02")),
        "expected prompt verificationUrl: {err_event}"
    );
    assert_eq!(
        err_event["errorInfo"]["learnMoreUrl"],
        json!("https://support.google.com/accounts?p=al_alert")
    );

    // Runtime descriptor and account view now expose the freshest promptPlt02 URL.
    let (status, runtimes_snap) = authed_request(&app, "GET", "/api/runtimes", &cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    let agy_desc = runtimes_snap["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == AGY_DEFAULT_AGENT_ID)
        .unwrap();
    assert!(
        agy_desc["verification"]["url"]
            .as_str()
            .is_some_and(|u| u.contains("plt=promptPlt02")),
        "expected runtime descriptor verification: {agy_desc}"
    );

    // 3. Blocking probe state -> user completes verification -> retry auto-recovers cleanly.
    fs::write(&mode_file, "verify_blocking").expect("set blocking");
    let (status, blocked_view) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/refresh",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{blocked_view}");
    assert_eq!(blocked_view["status"], json!("verification_required"));
    assert_eq!(blocked_view["ready"], json!(false));
    assert_eq!(
        blocked_view["accountEmail"],
        json!("verify-user@example.com")
    );
    assert!(
        blocked_view["verification"]["url"]
            .as_str()
            .is_some_and(|u| u.contains("plt=promptPlt02"))
    );

    // User finishes verification in browser -> flips backend mode to ok -> retries prompt directly!
    fs::write(&mode_file, "ok").expect("clear verification");
    let retry_events = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let retry_sink = Arc::clone(&retry_events);
    let mut retry_payload = serde_json::Map::new();
    retry_payload.insert("text".to_string(), json!("retry after verification"));
    retry_payload.insert("agentId".to_string(), json!(AGY_DEFAULT_AGENT_ID));
    let retry_turn = LaneTurn {
        key: LaneTurnKey::PromptQueue(902),
        kind: ads_runtime::LaneTurnKind::UserPrompt,
        client_message_id: "cm-verify-2".to_string(),
        auth_user_id: "user-1".to_string(),
        user_id: 1,
        session_id: "sess-1".to_string(),
        chat_session_id: "main".to_string(),
        history_key: "hist-verify-1".to_string(),
        logical_history_key: "hist-verify-1".to_string(),
        lane_namespace: "web_acopilot".to_string(),
        lane_generation: 1,
        workspace_root: workspace.to_string_lossy().to_string(),
        payload: retry_payload,
        history_display_text: None,
        created_at: 1_700_000_000_500,
        started_at: Some(1_700_000_000_500),
    };
    let retry_outcome = routing_runner
        .run_lane_turn(
            retry_turn,
            PromptRunContext::new(Arc::new(move |ev| {
                retry_sink.lock().unwrap().push(ev);
            })),
        )
        .await
        .expect("retry outcome");
    assert!(retry_outcome.ok, "retry must succeed after verification");

    let (status, recovered_accounts) =
        authed_request(&app, "GET", "/api/runtimes/agy/accounts", &cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(recovered_accounts[0]["ready"], json!(true));
    assert!(
        recovered_accounts[0].get("verification").is_none(),
        "verification must clear after recovery: {recovered_accounts}"
    );

    registry.shutdown_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn agy_verification_ws_prompt_retry_recovery_and_logout_generation_guards() {
    use ads_acp::AgyVerificationChallenge;

    let dir = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");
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
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let workspace_db =
        Arc::new(WorkspaceDb::open(dir.path().join("workspaces.db")).expect("workspaces db"));

    let host_gemini_dir = dir.path().join("host-gemini");
    seed_host_agy_credentials(&host_gemini_dir, "ws-verify@example.com", "tok-ws-1");
    let mode_file = dir.path().join("ws-verify-mode.txt");
    let pid_log_file = dir.path().join("ws-verify-pids.txt");
    fs::write(&mode_file, "verify_blocking").expect("write blocking mode");

    let script_path = dir.path().join("mock-agy-ws-verify.py");
    let script = format!(
        r#"#!/usr/bin/env python3
import json, os, pathlib, sys

mode_file = pathlib.Path({mode_file:?})
pid_log = pathlib.Path({pid_log:?})
verify_url = "https://accounts.google.com/v3/signin/continue?plt=wsBlockPlt99&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini"

def cur_mode():
    return mode_file.read_text(encoding="utf-8").strip() if mode_file.exists() else "ok"

if len(sys.argv) >= 3 and sys.argv[1] == "-p" and sys.argv[2] == "/usage":
    if cur_mode() == "verify_blocking":
        print("Verify your account to continue.", file=sys.stderr)
        print(verify_url, file=sys.stderr)
        sys.exit(1)
    print(json.dumps({{
        "status": "SUCCESS",
        "command": {{
            "name": "usage",
            "data": {{
                "groups": [{{
                    "name": "Gemini",
                    "buckets": [{{
                        "id": "5h",
                        "name": "5h",
                        "window": "5h",
                        "remaining_fraction": 0.85
                    }}]
                }}]
            }}
        }}
    }}), flush=True)
    sys.exit(0)

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    req = json.loads(raw)
    rid = req.get("id")
    method = req.get("method")
    if method == "initialize":
        resp = {{
            "jsonrpc": "2.0",
            "id": rid,
            "result": {{
                "protocolVersion": 1,
                "agentInfo": {{"name": "Antigravity ACP Server", "version": "1.5.24"}},
                "agentCapabilities": {{"loadSession": True}},
                "authMethods": [{{"id": "oauth-personal", "name": "Log in with Google"}}]
            }}
        }}
    elif method == "session/new":
        if cur_mode() == "verify_blocking":
            resp = {{
                "jsonrpc": "2.0",
                "id": rid,
                "error": {{
                    "code": -32000,
                    "message": "Verify your account to continue.",
                    "data": {{
                        "details": [{{
                            "reason": "VALIDATION_REQUIRED",
                            "metadata": {{
                                "validation_error_message": "Verify your account to continue.",
                                "validation_url_link_text": "Verify your account",
                                "validation_url": verify_url,
                                "validation_learn_more_url": "https://support.google.com/accounts?p=al_alert"
                            }}
                        }}]
                    }}
                }}
            }}
        else:
            resp = {{
                "jsonrpc": "2.0",
                "id": rid,
                "result": {{
                    "sessionId": f"sess-ws-{{os.getpid()}}",
                    "configOptions": [{{
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "currentValue": "gemini-4-neon",
                        "options": [{{"value": "gemini-4-neon", "name": "Gemini 4 Neon"}}]
                    }}]
                }}
            }}
    elif method == "session/prompt":
        with pid_log.open("a", encoding="utf-8") as fh:
            fh.write(f"{{os.getpid()}}\n")
        notif = {{
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {{
                "sessionId": f"sess-ws-{{os.getpid()}}",
                "update": {{
                    "sessionUpdate": "agent_message_chunk",
                    "content": {{"type": "text", "text": f"WS verified ok pid={{os.getpid()}}"}}
                }}
            }}
        }}
        print(json.dumps(notif), flush=True)
        resp = {{"jsonrpc": "2.0", "id": rid, "result": {{"stopReason": "end_turn"}}}}
    else:
        resp = {{"jsonrpc": "2.0", "id": rid, "result": {{}}}}
    print(json.dumps(resp), flush=True)
"#,
        mode_file = mode_file.to_string_lossy(),
        pid_log = pid_log_file.to_string_lossy(),
    );
    fs::write(&script_path, &script).expect("write ws mock script");
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))
            .expect("chmod ws mock script");
    }

    let mut reg_cfg = RuntimeRegistryConfig::new(db.clone(), state_dir.clone(), workspace.clone());
    reg_cfg.preferred_default_agent_id = AGY_DEFAULT_AGENT_ID.to_string();
    reg_cfg.codex_acp_binary = dir
        .path()
        .join("missing-codex")
        .to_string_lossy()
        .to_string();
    reg_cfg.agy_binary = script_path.to_string_lossy().to_string();
    reg_cfg.agy_probe_timeout = Duration::from_secs(10);
    reg_cfg.agy_host_gemini_dir = Some(host_gemini_dir.clone());
    let registry = RuntimeRegistry::new(reg_cfg);
    registry.probe_all().await;

    let routing_runner = Arc::new(RoutingPromptRunner::new(Arc::clone(&registry)));
    let ws_hub = Arc::new(WebSocketHub::new(WebSocketConfig::default()));
    registry.attach_ws_hub(Arc::clone(&ws_hub));
    let mut origins = HashSet::new();
    origins.insert("http://localhost".to_string());
    let app = build_router(
        Arc::clone(&auth),
        RouterConfig::new(
            CookieSecureMode::Never,
            vec![workspace.clone()],
            origins,
            Arc::clone(&workspace_db),
            workspace.clone(),
        )
        .with_workspace_state_dir(state_dir)
        .with_websocket_hub(ws_hub)
        .with_prompt_queue_runner(routing_runner)
        .with_runtime_registry(Arc::clone(&registry)),
    );
    let cookie = login_cookie(&app).await;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let serve_app = app.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_app).await;
    });

    let req = Request::builder()
        .method("GET")
        .uri(format!(
            "ws://{addr}/ws?session=proj-ws-verify&chat_session_id=main"
        ))
        .header(header::HOST, addr.to_string())
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
        .header(
            header::SEC_WEBSOCKET_PROTOCOL,
            "ads-session.proj-ws-verify, ads-chat.main",
        )
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, "http://localhost")
        .body(())
        .expect("ws req");
    let (mut ws, _) = connect_async(req).await.expect("ws connect");
    let initial_agents = recv_frame_of_type(&mut ws, "agents").await;
    assert_eq!(initial_agents["activeAgentId"], json!(AGY_DEFAULT_AGENT_ID));

    // 1. Real WebSocket prompt while agy is in blocking VerificationRequired (ready=false)
    //    must enqueue into PromptQueue -> RoutingPromptRunner -> emit structured errorInfo + clientMessageId.
    ws.send(Message::Text(
        json!({
            "type": "prompt",
            "client_message_id": "cm-ws-verify-1",
            "payload": { "text": "hello while blocked", "agentId": AGY_DEFAULT_AGENT_ID }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send blocked prompt");

    let mut saw_ack = false;
    let mut err_frame = None;
    for _ in 0..40 {
        let frame = recv_json_frame(&mut ws).await;
        if frame["type"] == "ack" && frame["client_message_id"] == "cm-ws-verify-1" {
            saw_ack = true;
        }
        if frame["type"] == "error"
            && (frame["clientMessageId"] == "cm-ws-verify-1"
                || frame["client_message_id"] == "cm-ws-verify-1")
        {
            err_frame = Some(frame);
            break;
        }
    }
    assert!(saw_ack, "blocked prompt must be enqueued and acknowledged");
    let err_frame = err_frame.expect("structured verification error frame over WebSocket");
    assert_eq!(
        err_frame["errorInfo"]["code"],
        json!("agy_verification_required")
    );
    assert_eq!(err_frame["errorInfo"]["retryable"], json!(true));
    assert!(
        err_frame["errorInfo"]["verificationUrl"]
            .as_str()
            .is_some_and(|u| u.contains("plt=wsBlockPlt99")),
        "expected structured verificationUrl over WS: {err_frame}"
    );

    // 2. Also verify an implicit active-lane prompt (no explicit agentId) while VerificationRequired
    //    still hits RoutingPromptRunner and emits structured errorInfo.
    ws.send(Message::Text(
        json!({
            "type": "prompt",
            "client_message_id": "cm-ws-verify-implicit",
            "payload": { "text": "implicit active lane prompt" }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send implicit blocked prompt");
    let mut implicit_err = None;
    for _ in 0..40 {
        let frame = recv_json_frame(&mut ws).await;
        if frame["type"] == "error"
            && (frame["clientMessageId"] == "cm-ws-verify-implicit"
                || frame["client_message_id"] == "cm-ws-verify-implicit")
        {
            implicit_err = Some(frame);
            break;
        }
    }
    let implicit_err = implicit_err.expect("structured error frame for implicit agy lane");
    assert_eq!(
        implicit_err["errorInfo"]["code"],
        json!("agy_verification_required")
    );

    // 3. User finishes browser verification -> backend flips to ok -> WS retry recovers automatically!
    fs::write(&mode_file, "ok").expect("clear blocking mode");
    ws.send(Message::Text(
        json!({
            "type": "prompt",
            "client_message_id": "cm-ws-verify-1",
            "payload": {
                "text": "hello while blocked",
                "agentId": AGY_DEFAULT_AGENT_ID,
                "retry_original": true,
                "replay_incomplete": true
            }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send ws retry");

    let mut recovered_result = None;
    for _ in 0..50 {
        let frame = recv_json_frame(&mut ws).await;
        if frame["type"] == "result"
            && (frame["clientMessageId"] == "cm-ws-verify-1"
                || frame["client_message_id"] == "cm-ws-verify-1")
        {
            recovered_result = Some(frame);
            break;
        }
    }
    let recovered_result = recovered_result.expect("WS retry result after browser verification");
    assert_eq!(recovered_result["ok"], json!(true));
    assert!(
        recovered_result["output"]
            .as_str()
            .unwrap_or_default()
            .contains("WS verified ok"),
        "unexpected retry output: {recovered_result}"
    );

    // 4. When status is Ready with a pending verification, succeeding `/usage` clears verification
    //    AND recycles the cached idle agy subprocess so the next turn spawns a fresh PID.
    let gen_before_usage = registry.agy_generation();
    registry.record_agy_verification_for_generation(
        AgyVerificationChallenge {
            url: "https://accounts.google.com/v3/signin/continue?plt=readyPending01".to_string(),
            link_text: Some("Verify your account".to_string()),
            message: Some("Verify your account to continue.".to_string()),
            learn_more_url: None,
            detected_at: Some(1_700_000_000_000),
        },
        Some(gen_before_usage),
    );
    let (status, usage_ok) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/usage",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{usage_ok}");
    assert!(
        usage_ok.get("verification").is_none(),
        "usage success must clear pending verification: {usage_ok}"
    );

    ws.send(Message::Text(
        json!({
            "type": "prompt",
            "client_message_id": "cm-ws-post-usage",
            "payload": { "text": "after usage recycle", "agentId": AGY_DEFAULT_AGENT_ID }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send post-usage prompt");
    let mut post_usage_ok = false;
    for _ in 0..40 {
        let frame = recv_json_frame(&mut ws).await;
        if frame["type"] == "result"
            && (frame["clientMessageId"] == "cm-ws-post-usage"
                || frame["client_message_id"] == "cm-ws-post-usage")
        {
            assert_eq!(frame["ok"], json!(true));
            post_usage_ok = true;
            break;
        }
    }
    assert!(post_usage_ok, "post-usage prompt must succeed");
    let pids: Vec<String> = fs::read_to_string(&pid_log_file)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    assert_eq!(pids.len(), 2, "expected two prompt executions: {pids:?}");
    assert_ne!(
        pids[0], pids[1],
        "clearing verification on /usage success must recycle the idle agy subprocess"
    );

    // 5. Stale generation or signed-out account must reject record_agy_verification callbacks.
    let stale_gen = registry.agy_generation();
    let (status, logged_out) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/logout",
        &cookie,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{logged_out}");
    assert_eq!(logged_out["status"], json!("authentication_required"));

    let stale_challenge = AgyVerificationChallenge {
        url: "https://accounts.google.com/v3/signin/continue?plt=staleRace99".to_string(),
        link_text: Some("Verify your account".to_string()),
        message: Some("Verify your account to continue.".to_string()),
        learn_more_url: None,
        detected_at: Some(1_700_000_000_123),
    };
    registry.record_agy_verification_for_generation(stale_challenge.clone(), Some(stale_gen));
    registry.record_agy_verification(stale_challenge);

    let (status, accounts_after_logout) =
        authed_request(&app, "GET", "/api/runtimes/agy/accounts", &cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        accounts_after_logout[0]["status"],
        json!("authentication_required")
    );
    assert!(
        accounts_after_logout[0].get("verification").is_none(),
        "signed-out account must never receive stale verification: {accounts_after_logout}"
    );

    drop(ws);
    server.abort();
    registry.shutdown_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn runtime_registry_retains_codex_and_agy_catalogs_across_transient_probe_failures_and_honors_ttl_and_invalidation()
 {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().expect("temp dir");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");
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
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let host_gemini_dir = dir.path().join("host-gemini");
    seed_host_agy_credentials(&host_gemini_dir, "alice@example.com", "alice-tok");
    let codex_home = dir.path().join("codex-home");
    fs::create_dir_all(&codex_home).expect("codex home");
    fs::write(
        codex_home.join("auth.json"),
        r#"{"auth_mode":"chatgpt","account_email":"codex-alice@example.com"}"#,
    )
    .expect("write codex auth");
    let workspace_db =
        Arc::new(WorkspaceDb::open(dir.path().join("workspaces.db")).expect("workspaces db"));

    let codex_mode = dir.path().join("codex-mode.txt");
    let agy_mode = dir.path().join("agy-mode.txt");
    let agy_pid_log = dir.path().join("agy-prompt-pids.txt");
    fs::write(&codex_mode, "error").expect("write codex mode");
    fs::write(&agy_mode, "error").expect("write agy mode");

    let codex_script = dir.path().join("mock-codex-flaky.py");
    let codex_mode_escaped = codex_mode.to_string_lossy().replace('\\', "\\\\");
    fs::write(
        &codex_script,
        format!(
            r#"#!/usr/bin/env python3
import json, sys

MODE_FILE = "{codex_mode_escaped}"

def current_mode():
    try:
        return open(MODE_FILE).read().strip()
    except OSError:
        return "ready"

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    rid = req.get("id")
    method = req.get("method")
    mode = current_mode()
    if method == "initialize":
        send({{
            "jsonrpc": "2.0",
            "id": rid,
            "result": {{
                "protocolVersion": 1,
                "agentInfo": {{"name": "codex-acp", "version": "0.9.9"}},
                "agentCapabilities": {{}},
                "authMethods": []
            }}
        }})
    elif method == "session/new":
        if mode == "error":
            send({{
                "jsonrpc": "2.0",
                "id": rid,
                "error": {{"code": -32603, "message": "temporary codex backend glitch"}}
            }})
        elif mode == "auth":
            send({{
                "jsonrpc": "2.0",
                "id": rid,
                "error": {{"code": -32000, "message": "Authentication required: run codex login"}}
            }})
        else:
            send({{
                "jsonrpc": "2.0",
                "id": rid,
                "result": {{
                    "sessionId": "codex-probe-s1",
                    "configOptions": [
                        {{
                            "id": "model",
                            "name": "Model",
                            "category": "model",
                            "type": "select",
                            "currentValue": "gpt-5.3-codex",
                            "options": [
                                {{"value": "gpt-5.3-codex", "name": "GPT-5.3 Codex"}}
                            ]
                        }},
                        {{
                            "id": "thought_level",
                            "name": "Reasoning",
                            "category": "thought_level",
                            "type": "select",
                            "currentValue": "high",
                            "options": [
                                {{"value": "medium", "name": "Medium"}},
                                {{"value": "high", "name": "High"}}
                            ]
                        }}
                    ]
                }}
            }})
"#
        ),
    )
    .expect("write mock codex script");
    fs::set_permissions(&codex_script, fs::Permissions::from_mode(0o755)).expect("chmod codex");

    let agy_script = dir.path().join("mock-agy-flaky.py");
    let agy_mode_escaped = agy_mode.to_string_lossy().replace('\\', "\\\\");
    let agy_pid_log_escaped = agy_pid_log.to_string_lossy().replace('\\', "\\\\");
    fs::write(
        &agy_script,
        format!(
            r#"#!/usr/bin/env python3
import json, os, sys

MODE_FILE = "{agy_mode_escaped}"
PID_LOG_FILE = "{agy_pid_log_escaped}"

def current_mode():
    try:
        return open(MODE_FILE).read().strip()
    except OSError:
        return "ready"

args = sys.argv[1:]
if "-p" in args and "/usage" in args:
    print(json.dumps({{
        "conversation_id": "",
        "status": "SUCCESS",
        "num_turns": 0,
        "command": {{
            "name": "usage",
            "data": {{
                "groups": [
                    {{
                        "name": "Gemini",
                        "buckets": [
                            {{
                                "id": "gemini-5h",
                                "name": "Five Hour Limit Remaining",
                                "window": "5h",
                                "remaining_fraction": 0.85,
                                "reset_time": "2026-12-30T12:00:00Z"
                            }}
                        ]
                    }}
                ]
            }}
        }}
    }}), flush=True)
    sys.exit(0)

if "--login" in args:
    print("Please visit the following URL to authorize the application:", flush=True)
    print("https://accounts.google.com/o/oauth2/auth?response_type=code&state=s935&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback", flush=True)
    code = sys.stdin.readline().strip()
    if code == "switch-code":
        home = os.environ.get("GEMINI_HOME")
        if home:
            cli_dir = os.path.join(home, "antigravity-cli")
            os.makedirs(cli_dir, exist_ok=True)
            with open(os.path.join(cli_dir, "antigravity-oauth-token"), "w") as fh:
                json.dump({{"token": "bob-tok", "id_token_email": "bob@example.com"}}, fh)
        print("Authenticated successfully.", flush=True)
        sys.exit(0)
    sys.exit(1)

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    rid = req.get("id")
    method = req.get("method")
    mode = current_mode()
    if method == "initialize":
        send({{
            "jsonrpc": "2.0",
            "id": rid,
            "result": {{
                "protocolVersion": 1,
                "agentInfo": {{"name": "antigravity-acp", "version": "1.5.24"}},
                "agentCapabilities": {{}},
                "authMethods": [{{"id": "oauth-personal", "name": "Google OAuth"}}]
            }}
        }})
    elif method == "session/new":
        if mode == "error":
            send({{
                "jsonrpc": "2.0",
                "id": rid,
                "error": {{"code": -32603, "message": "temporary agy rpc timeout"}}
            }})
        elif mode == "auth":
            send({{
                "jsonrpc": "2.0",
                "id": rid,
                "error": {{"code": -32000, "message": "Authentication required"}}
            }})
        elif mode == "verify":
            send({{
                "jsonrpc": "2.0",
                "id": rid,
                "error": {{
                    "code": -32000,
                    "message": "VALIDATION_REQUIRED",
                    "data": {{
                        "validation_url": "https://accounts.google.com/v3/signin/continue?plt=flakyVerify1",
                        "validation_error_message": "Verify your account to continue."
                    }}
                }}
            }})
        else:
            send({{
                "jsonrpc": "2.0",
                "id": rid,
                "result": {{
                    "sessionId": "agy-probe-s1",
                    "_meta": {{"antigravity": {{"tier": {{"id": "g1-pro-tier", "name": "Google AI Pro"}}}}}},
                    "configOptions": [
                        {{
                            "id": "model",
                            "name": "Model",
                            "category": "model",
                            "type": "select",
                            "currentValue": "gemini-3-pro",
                            "options": [
                                {{"value": "gemini-3-pro", "name": "Gemini 3 Pro"}}
                            ]
                        }},
                        {{
                            "id": "thought_level",
                            "name": "Reasoning",
                            "category": "thought_level",
                            "type": "select",
                            "currentValue": "high",
                            "options": [
                                {{"value": "low", "name": "Low"}},
                                {{"value": "high", "name": "High"}}
                            ]
                        }}
                    ]
                }}
            }})
    elif method == "session/set_mode":
        send({{"jsonrpc": "2.0", "id": rid, "result": {{}}}})
    elif method == "session/set_config_option":
        send({{"jsonrpc": "2.0", "id": rid, "result": {{"configOptions": []}}}})
    elif method == "session/prompt":
        with open(PID_LOG_FILE, "a") as fh:
            fh.write(f"{{os.getpid()}}\n")
        send({{
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {{
                "sessionId": req.get("params", {{}}).get("sessionId", "agy-probe-s1"),
                "update": {{
                    "sessionUpdate": "agent_message_chunk",
                    "content": {{"type": "text", "text": "ok"}}
                }}
            }}
        }})
        send({{"jsonrpc": "2.0", "id": rid, "result": {{"stopReason": "end_turn"}}}})
"#
        ),
    )
    .expect("write mock agy script");
    fs::set_permissions(&agy_script, fs::Permissions::from_mode(0o755)).expect("chmod agy");

    let build_app = |stale_ttl: Duration| {
        let mut reg_cfg =
            RuntimeRegistryConfig::new(db.clone(), state_dir.clone(), workspace.clone());
        reg_cfg.preferred_default_agent_id = NATIVE_AGENT_ID.to_string();
        reg_cfg.native_runner = Some(Arc::new(RecordingNativeRunner::new()));
        reg_cfg.codex_acp_binary = codex_script.to_string_lossy().to_string();
        reg_cfg.codex_home = Some(codex_home.clone());
        reg_cfg.codex_probe_timeout = Duration::from_secs(10);
        reg_cfg.agy_binary = agy_script.to_string_lossy().to_string();
        reg_cfg.agy_probe_timeout = Duration::from_secs(10);
        reg_cfg.agy_host_gemini_dir = Some(host_gemini_dir.clone());
        reg_cfg.probe_stale_ttl = stale_ttl;
        let registry = RuntimeRegistry::new(reg_cfg);
        let mut origins = HashSet::new();
        origins.insert("http://localhost".to_string());
        let router_cfg = RouterConfig::new(
            CookieSecureMode::Never,
            vec![workspace.clone()],
            origins,
            Arc::clone(&workspace_db),
            workspace.clone(),
        )
        .with_workspace_state_dir(state_dir.clone())
        .with_runtime_registry(Arc::clone(&registry));
        let app = build_router(Arc::clone(&auth), router_cfg);
        (registry, app)
    };

    let (registry, app) = build_app(Duration::from_secs(60));
    let cookie = login_cookie(&app).await;

    let find_agent = |body: &Value, id: &str| -> Value {
        body["agents"]
            .as_array()
            .expect("agents array")
            .iter()
            .find(|agent| agent["id"] == id)
            .cloned()
            .expect("agent entry")
    };
    let discovered_model_ids = |models: &Value, runtime: &str| -> Vec<String> {
        models
            .as_array()
            .expect("models array")
            .iter()
            .filter(|m| m["configJson"]["runtime"] == runtime)
            .filter_map(|m| m["modelId"].as_str().map(str::to_string))
            .collect()
    };

    // 1. Cold start with transient errors keeps both runtimes non-ready with empty discovered catalogs.
    registry.probe_all().await;
    let (_, rt_cold) = authed_request(&app, "GET", "/api/runtimes", &cookie, None).await;
    assert_eq!(find_agent(&rt_cold, CODEX_AGENT_ID)["ready"], json!(false));
    assert_eq!(
        find_agent(&rt_cold, AGY_DEFAULT_AGENT_ID)["ready"],
        json!(false)
    );
    let (_, models_cold) = authed_request(&app, "GET", "/api/models", &cookie, None).await;
    assert!(discovered_model_ids(&models_cold, CODEX_AGENT_ID).is_empty());
    assert!(discovered_model_ids(&models_cold, AGY_DEFAULT_AGENT_ID).is_empty());

    // 2. Successful refresh discovers models and marks both Ready.
    fs::write(&codex_mode, "ready").expect("codex ready");
    fs::write(&agy_mode, "ready").expect("agy ready");
    let (status, rt_ready) =
        authed_request(&app, "POST", "/api/runtimes/refresh", &cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    let codex_ready = find_agent(&rt_ready, CODEX_AGENT_ID);
    let agy_ready = find_agent(&rt_ready, AGY_DEFAULT_AGENT_ID);
    assert_eq!(codex_ready["ready"], json!(true));
    assert!(codex_ready.get("stale").is_none());
    assert_eq!(agy_ready["ready"], json!(true));
    assert!(agy_ready.get("stale").is_none());

    let (_, models_ready) = authed_request(&app, "GET", "/api/models", &cookie, None).await;
    assert_eq!(
        discovered_model_ids(&models_ready, CODEX_AGENT_ID),
        vec!["gpt-5.3-codex"]
    );
    assert_eq!(
        discovered_model_ids(&models_ready, AGY_DEFAULT_AGENT_ID),
        vec!["gemini-3-pro"]
    );

    // 3. Subsequent transient probe failures retain discovered models, thought levels, and readiness.
    fs::write(&codex_mode, "error").expect("codex error");
    fs::write(&agy_mode, "error").expect("agy error");
    let (status, rt_degraded) =
        authed_request(&app, "POST", "/api/runtimes/refresh", &cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    let codex_deg = find_agent(&rt_degraded, CODEX_AGENT_ID);
    let agy_deg = find_agent(&rt_degraded, AGY_DEFAULT_AGENT_ID);
    assert_eq!(codex_deg["ready"], json!(true));
    assert_eq!(codex_deg["stale"], json!(true));
    assert!(
        codex_deg["refreshError"]
            .as_str()
            .is_some_and(|m| m.contains("temporary codex backend glitch")),
        "expected codex refreshError: {codex_deg}"
    );
    assert_eq!(agy_deg["ready"], json!(true));
    assert_eq!(agy_deg["stale"], json!(true));
    assert_eq!(agy_deg["accountEmail"], json!("alice@example.com"));
    assert_eq!(agy_deg["tier"], json!("Pro"));
    assert!(
        agy_deg["refreshError"]
            .as_str()
            .is_some_and(|m| m.contains("temporary agy rpc timeout")),
        "expected agy refreshError: {agy_deg}"
    );

    // Account-specific refresh endpoint also retains Ready catalog on transient error.
    let (status, acct_deg) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/refresh",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(acct_deg["ready"], json!(true));
    assert_eq!(acct_deg["status"], json!("ready"));
    assert_eq!(acct_deg["modelCount"], json!(1));
    assert_eq!(acct_deg["stale"], json!(true));

    let (_, models_deg) = authed_request(&app, "GET", "/api/models", &cookie, None).await;
    assert_eq!(
        discovered_model_ids(&models_deg, CODEX_AGENT_ID),
        vec!["gpt-5.3-codex"]
    );
    assert_eq!(
        discovered_model_ids(&models_deg, AGY_DEFAULT_AGENT_ID),
        vec!["gemini-3-pro"]
    );
    let codex_deg_model = models_deg
        .as_array()
        .expect("models array")
        .iter()
        .find(|m| m["configJson"]["runtime"] == CODEX_AGENT_ID)
        .expect("retained codex model");
    assert_eq!(
        codex_deg_model["configJson"]["reasoningEfforts"],
        json!(["medium", "high"])
    );
    let agy_deg_model = models_deg
        .as_array()
        .expect("models array")
        .iter()
        .find(|m| m["configJson"]["runtime"] == AGY_DEFAULT_AGENT_ID)
        .expect("retained agy model");
    assert_eq!(
        agy_deg_model["configJson"]["reasoningEfforts"],
        json!(["low", "high"])
    );
    assert!(registry.is_agent_ready(CODEX_AGENT_ID).is_ok());
    assert!(registry.is_agent_ready(AGY_DEFAULT_AGENT_ID).is_ok());
    assert!(registry.runner_for(CODEX_AGENT_ID).is_ok());
    assert!(registry.runner_for(AGY_DEFAULT_AGENT_ID).is_ok());

    // 4. Deterministic failures immediately invalidate retained fallback snapshots.
    fs::write(&codex_mode, "auth").expect("codex auth");
    fs::write(&agy_mode, "verify").expect("agy verify");
    let (status, rt_det) =
        authed_request(&app, "POST", "/api/runtimes/refresh", &cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(find_agent(&rt_det, CODEX_AGENT_ID)["ready"], json!(false));
    assert_eq!(
        find_agent(&rt_det, AGY_DEFAULT_AGENT_ID)["ready"],
        json!(false)
    );
    let (_, models_det) = authed_request(&app, "GET", "/api/models", &cookie, None).await;
    assert!(discovered_model_ids(&models_det, CODEX_AGENT_ID).is_empty());
    assert!(discovered_model_ids(&models_det, AGY_DEFAULT_AGENT_ID).is_empty());

    // 5. Re-authenticating (account switch via login/complete) invalidates prior Ready snapshot
    //    even if the post-login probe encounters a transient error.
    fs::write(&agy_mode, "ready").expect("agy ready");
    let _ = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/refresh",
        &cookie,
        None,
    )
    .await;
    let (_, login_start) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/start",
        &cookie,
        Some(json!({})),
    )
    .await;
    assert!(login_start["authorizationUrl"].as_str().is_some());
    fs::write(&agy_mode, "error").expect("agy transient error after login");
    let (status, login_done) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/complete",
        &cookie,
        Some(json!({ "code": "switch-code" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{login_done}");
    assert_eq!(
        login_done["ready"],
        json!(false),
        "re-auth must invalidate previous account catalog before post-login probe: {login_done}"
    );
    assert_eq!(login_done["modelCount"], json!(0));

    // 6. Sign-out immediately invalidates a retained fallback snapshot.
    fs::write(&agy_mode, "ready").expect("agy ready");
    let _ = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/refresh",
        &cookie,
        None,
    )
    .await;
    fs::write(&agy_mode, "error").expect("agy transient error");
    let (_, acct_retained) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/refresh",
        &cookie,
        None,
    )
    .await;
    assert_eq!(acct_retained["ready"], json!(true));
    assert_eq!(acct_retained["stale"], json!(true));

    let (status, logged_out) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/logout",
        &cookie,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(logged_out["ready"], json!(false));
    assert_eq!(logged_out["status"], json!("authentication_required"));
    assert_eq!(logged_out["modelCount"], json!(0));
    let (_, models_after_logout) = authed_request(&app, "GET", "/api/models", &cookie, None).await;
    assert!(discovered_model_ids(&models_after_logout, AGY_DEFAULT_AGENT_ID).is_empty());

    registry.shutdown_all().await;

    // 7. Bounded staleness TTL expiry clears retained catalogs automatically without serving stale state indefinitely.
    seed_host_agy_credentials(&host_gemini_dir, "bob@example.com", "bob-tok");
    fs::write(&codex_mode, "ready").expect("codex ready");
    fs::write(&agy_mode, "ready").expect("agy ready");
    let (short_registry, short_app) = build_app(Duration::from_secs(3));
    short_registry.probe_all().await;

    // Warm an idle agy subprocess under bob@example.com before entering fallback.
    let agy_runner = short_registry
        .runner_for(AGY_DEFAULT_AGENT_ID)
        .expect("agy runner ready");
    let run_agy_turn = |seq: i64, msg_id: &str| {
        let runner = Arc::clone(&agy_runner);
        let ws_path = workspace.to_string_lossy().to_string();
        let msg_id = msg_id.to_string();
        async move {
            let mut payload = serde_json::Map::new();
            payload.insert("text".to_string(), json!("ping"));
            payload.insert("agentId".to_string(), json!(AGY_DEFAULT_AGENT_ID));
            payload.insert("skipHistoryPersist".to_string(), json!(true));
            let turn = LaneTurn {
                kind: LaneTurnKind::UserPrompt,
                key: LaneTurnKey::PromptQueue(seq),
                client_message_id: msg_id,
                auth_user_id: "user-1".to_string(),
                user_id: 1,
                session_id: "proj-935".to_string(),
                chat_session_id: "acopilot".to_string(),
                history_key: "user-1::proj-935::acopilot".to_string(),
                logical_history_key: "user-1::proj-935::acopilot".to_string(),
                lane_namespace: ads_state::WEB_ACOPILOT_NAMESPACE.to_string(),
                lane_generation: 1,
                workspace_root: ws_path,
                payload,
                history_display_text: None,
                created_at: 1_000,
                started_at: None,
            };
            let outcome = runner
                .run_lane_turn(turn, PromptRunContext::new(Arc::new(|_| {})))
                .await
                .expect("run agy turn");
            assert!(outcome.ok, "expected agy turn success: {outcome:?}");
        }
    };
    run_agy_turn(9351, "cm-935-before").await;

    fs::write(&codex_mode, "error").expect("codex error");
    fs::write(&agy_mode, "error").expect("agy error");
    short_registry.probe_all().await;

    let (_, rt_before_expiry) =
        authed_request(&short_app, "GET", "/api/runtimes", &cookie, None).await;
    assert_eq!(
        find_agent(&rt_before_expiry, CODEX_AGENT_ID)["ready"],
        json!(true)
    );
    assert_eq!(
        find_agent(&rt_before_expiry, AGY_DEFAULT_AGENT_ID)["ready"],
        json!(true)
    );

    tokio::time::sleep(Duration::from_millis(3200)).await;

    let (_, rt_after_expiry) =
        authed_request(&short_app, "GET", "/api/runtimes", &cookie, None).await;
    assert_eq!(
        find_agent(&rt_after_expiry, CODEX_AGENT_ID)["ready"],
        json!(false)
    );
    assert_eq!(
        find_agent(&rt_after_expiry, AGY_DEFAULT_AGENT_ID)["ready"],
        json!(false)
    );
    assert!(
        find_agent(&rt_after_expiry, AGY_DEFAULT_AGENT_ID)
            .get("stale")
            .is_none()
    );
    let (_, models_after_expiry) =
        authed_request(&short_app, "GET", "/api/models", &cookie, None).await;
    assert!(discovered_model_ids(&models_after_expiry, CODEX_AGENT_ID).is_empty());
    assert!(discovered_model_ids(&models_after_expiry, AGY_DEFAULT_AGENT_ID).is_empty());

    // 7b. External host account switch after passive fallback expiry followed by /usage must
    //     detect switched_from_cached, recycle the idle agy subprocess, and refresh to Carol.
    seed_host_agy_credentials(&host_gemini_dir, "carol@example.com", "carol-tok");
    fs::write(&agy_mode, "ready").expect("agy ready for carol");
    let (status, usage_switched) = authed_request(
        &short_app,
        "POST",
        "/api/runtimes/agy/accounts/default/usage",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{usage_switched}");
    assert_eq!(usage_switched["ready"], json!(true));
    assert_eq!(usage_switched["accountEmail"], json!("carol@example.com"));
    assert_eq!(usage_switched["modelCount"], json!(1));
    assert!(usage_switched.get("stale").is_none());

    run_agy_turn(9352, "cm-935-after").await;
    let pids: Vec<String> = fs::read_to_string(&agy_pid_log)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    assert_eq!(pids.len(), 2, "expected two agy prompt runs: {pids:?}");
    assert_ne!(
        pids[0], pids[1],
        "external account switch after passive fallback expiry must recycle idle agy subprocess"
    );

    // 8. BinaryNotFound immediately invalidates a retained Ready snapshot.
    fs::write(&codex_mode, "ready").expect("codex ready");
    short_registry.probe_all().await;
    assert!(short_registry.is_codex_ready());
    fs::remove_file(&codex_script).expect("remove codex script");
    short_registry.probe_all().await;
    assert!(!short_registry.is_codex_ready());
    let (_, models_missing) = authed_request(&short_app, "GET", "/api/models", &cookie, None).await;
    assert!(discovered_model_ids(&models_missing, CODEX_AGENT_ID).is_empty());

    short_registry.shutdown_all().await;
}

#[tokio::test]
async fn ws_cross_runtime_retry_switches_agent_and_rejects_mismatched_models() {
    let fixture = build_runtime_fixture();
    fixture.registry.probe_all().await;
    let cookie = login_cookie(&fixture.app).await;

    // Seed a Native conversation model so catalog validation has an enabled Native model.
    let (status, provider) = authed_request(
        &fixture.app,
        "POST",
        "/api/model-providers",
        &cookie,
        Some(json!({
            "name": "NativeOpenAI",
            "baseUrl": "https://api.example.com/v1",
            "wireApi": "chat",
            "isEnabled": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{provider}");
    let provider_id = provider["id"].as_str().expect("provider id").to_string();
    let (status, native_model) = authed_request(
        &fixture.app,
        "POST",
        "/api/model-configs",
        &cookie,
        Some(json!({
            "modelId": "gemini-4-neon",
            "displayName": "gemini-4-neon",
            "provider": "NativeOpenAI",
            "providerId": provider_id,
            "isEnabled": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{native_model}");
    let native_model_id = native_model["id"]
        .as_str()
        .expect("native model id")
        .to_string();
    let (status, service_res) = authed_request(
        &fixture.app,
        "PUT",
        "/api/model-services/conversation",
        &cookie,
        Some(json!({
            "modelIds": [native_model_id],
            "defaultModelId": native_model_id
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{service_res}");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let app = fixture.app.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let req = Request::builder()
        .method("GET")
        .uri(format!("ws://{addr}/ws"))
        .header(header::HOST, addr.to_string())
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
        .header(
            header::SEC_WEBSOCKET_PROTOCOL,
            "ads-session.cross-rt-retry, ads-chat.acopilot",
        )
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, "http://localhost")
        .body(())
        .expect("ws req");
    let (mut ws, _) = connect_async(req).await.expect("ws connect");
    let _ = recv_frame_of_type(&mut ws, "agents").await;

    // 1. Cross-runtime mismatch (`agentId: "native"` with an AGY model) must be rejected before enqueueing.
    ws.send(Message::Text(
        json!({
            "type": "prompt",
            "client_message_id": "cm-cross-mismatch",
            "payload": {
                "text": "should be rejected",
                "agentId": NATIVE_AGENT_ID,
                "model": "gemini-2.5-pro"
            }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send mismatched prompt");
    let mut mismatch_error: Option<Value> = None;
    for _ in 0..10 {
        let frame = recv_json_frame(&mut ws).await;
        if frame["type"] == "error" && frame["clientMessageId"] == "cm-cross-mismatch" {
            mismatch_error = Some(frame);
            break;
        }
    }
    let mismatch_error = mismatch_error.expect("expected mismatch rejection");
    assert_eq!(mismatch_error["rejectedBeforeAck"], json!(true));
    assert!(
        mismatch_error["message"]
            .as_str()
            .unwrap_or_default()
            .contains("is not available for runtime 'native'"),
        "{mismatch_error}"
    );
    assert!(fixture.native_runner.calls().is_empty());

    // 2. Run a turn on `native` that fails.
    ws.send(Message::Text(
        json!({
            "type": "prompt",
            "client_message_id": "cm-cross-retry-1",
            "payload": {
                "text": "deploy please [fail-native]",
                "agentId": NATIVE_AGENT_ID,
                "model": native_model_id
            }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send failing native prompt");
    let mut saw_native_fail = false;
    for _ in 0..20 {
        let frame = recv_json_frame(&mut ws).await;
        if frame["type"] == "error" && frame["clientMessageId"] == "cm-cross-retry-1" {
            saw_native_fail = true;
            break;
        }
    }
    assert!(saw_native_fail, "native turn must fail first");
    assert_eq!(fixture.native_runner.calls().len(), 1);

    // 3. Switch lane to `agy` and retry the failed turn with `retry_original: true`.
    ws.send(Message::Text(
        json!({
            "type": "set_agent",
            "payload": { "agentId": AGY_DEFAULT_AGENT_ID }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("switch to agy");
    let mut switched_agy = false;
    for _ in 0..10 {
        let frame = recv_json_frame(&mut ws).await;
        if frame["type"] == "agents" && frame["activeAgentId"] == AGY_DEFAULT_AGENT_ID {
            switched_agy = true;
            break;
        }
    }
    assert!(switched_agy, "expected set_agent to switch lane to agy");

    ws.send(Message::Text(
        json!({
            "type": "prompt",
            "client_message_id": "cm-cross-retry-1",
            "payload": {
                "text": "deploy please [fail-native]",
                "agentId": AGY_DEFAULT_AGENT_ID,
                "model": "gemini-2.5-pro",
                "model_reasoning_effort": "high",
                "replay_incomplete": true,
                "retry_original": true
            }
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("retry failed turn on agy");

    let mut agy_retry_output: Option<String> = None;
    for _ in 0..40 {
        let frame = recv_json_frame(&mut ws).await;
        let id_ok = frame["clientMessageId"] == "cm-cross-retry-1"
            || frame["client_message_id"] == "cm-cross-retry-1";
        if frame["type"] == "result" && id_ok && frame["ok"] == json!(true) {
            agy_retry_output = frame["output"].as_str().map(str::to_string);
            break;
        }
    }
    let output = agy_retry_output.expect("retry on agy must succeed");
    assert!(
        output.contains("[via-mock-agy]"),
        "retry must execute on agy rather than native: {output}"
    );
    assert_eq!(
        fixture.native_runner.calls().len(),
        1,
        "native runner must not be invoked again on agy retry"
    );

    // Verify history execution metadata updated to agy + gemini-2.5-pro upon retry completion.
    let history_kind: String = fixture
        .db
        .connect()
        .expect("conn")
        .query_row(
            "SELECT kind FROM history_entries WHERE kind LIKE 'client_message_id:cm-cross-retry-1%' ORDER BY id ASC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .expect("history entry kind");
    let meta = ads_state::parse_prompt_execution_metadata(Some(&history_kind));
    assert_eq!(meta.agent_id.as_deref(), Some(AGY_DEFAULT_AGENT_ID));
    assert_eq!(meta.model.as_deref(), Some("gemini-2.5-pro"));
    assert_eq!(meta.turn_outcome.as_deref(), Some("completed"));

    drop(ws);
    server.abort();
    fixture.registry.shutdown_all().await;
}

#[tokio::test]
async fn agy_usage_refresh_syncs_only_matched_account_reset_records_and_survives_logout() {
    let dir = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");
    ads_state::insert_user_if_empty(
        &db,
        "admin-id",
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
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let workspace_db =
        Arc::new(WorkspaceDb::open(dir.path().join("workspaces.db")).expect("workspaces db"));

    let usage_counter = dir.path().join("usage-counter.txt");
    let usage_mode = dir.path().join("usage-mode.txt");
    let host_gemini_dir = dir.path().join("host-gemini");
    seed_host_agy_credentials(&host_gemini_dir, "host.usage@example.com", "host-usage-tok");
    let mock_agy = write_mock_agy_usage_script(dir.path(), &usage_counter, &usage_mode);

    let mut reg_cfg = RuntimeRegistryConfig::new(db.clone(), state_dir.clone(), workspace.clone());
    reg_cfg.preferred_default_agent_id = NATIVE_AGENT_ID.to_string();
    reg_cfg.codex_acp_binary = dir
        .path()
        .join("missing-codex")
        .to_string_lossy()
        .to_string();
    reg_cfg.agy_binary = mock_agy.to_string_lossy().to_string();
    reg_cfg.agy_probe_timeout = Duration::from_secs(10);
    reg_cfg.agy_host_gemini_dir = Some(host_gemini_dir.clone());
    let registry = RuntimeRegistry::new(reg_cfg);

    let mut origins = HashSet::new();
    origins.insert("http://localhost".to_string());
    let app = build_router(
        Arc::clone(&auth),
        RouterConfig::new(
            CookieSecureMode::Never,
            vec![workspace.clone()],
            origins,
            Arc::clone(&workspace_db),
            workspace.clone(),
        )
        .with_workspace_state_dir(state_dir)
        .with_runtime_registry(Arc::clone(&registry)),
    );
    let cookie = login_cookie(&app).await;
    registry.probe_all().await;

    // 1. Querying usage before any account is registered must NOT auto-create board rows.
    let (status, _) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/usage",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, empty_board) =
        authed_request(&app, "GET", "/api/account-resets", &cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty_board["records"], json!([]));

    // 2. Register 3 records: matched AGY alias, unmatched AGY, and Codex with the same email.
    // Because usage was already queried for `host.usage@example.com` and no manual reset fields
    // were provided, creating the matched AGY record immediately hydrates its cached quota.
    let (status, matched_agy) = authed_request(
        &app,
        "POST",
        "/api/account-resets",
        &cookie,
        Some(json!({
            "name": "Primary Alias",
            "provider": "agy",
            "accountEmail": "HOST.USAGE@EXAMPLE.COM",
            "note": "Keep my note"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        matched_agy["agyQuota"]["groups"][0]["buckets"][0]["remainingPercent"],
        json!(63)
    );
    assert!(matched_agy["fiveHourResetAt"].as_i64().is_some());
    assert!(matched_agy["lastSyncedAt"].as_i64().is_some());
    let matched_id = matched_agy["id"].as_str().expect("matched id").to_string();

    // Creating a matched AGY record with explicit manual reset times and syncFromActiveAgy=false
    // must preserve the manual timestamp instead of overwriting it with cached quota.
    let manual_ts = 1_800_000_000_000_i64;
    let (status, manual_agy) = authed_request(
        &app,
        "POST",
        "/api/account-resets",
        &cookie,
        Some(json!({
            "name": "Manual Override",
            "provider": "agy",
            "accountEmail": "host.usage@example.com",
            "fiveHourResetAt": manual_ts,
            "fiveHourExhausted": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(manual_agy["fiveHourResetAt"], json!(manual_ts));
    assert_eq!(manual_agy["fiveHourExhausted"], json!(true));
    assert!(manual_agy.get("agyQuota").is_none());
    let manual_id = manual_agy["id"].as_str().expect("manual id").to_string();

    // PATCH with syncFromActiveAgy=true explicitly hydrates that record from the verified cache.
    let (status, hydrated_manual) = authed_request(
        &app,
        "PATCH",
        &format!("/api/account-resets/{manual_id}"),
        &cookie,
        Some(json!({
            "note": "Now synced",
            "syncFromActiveAgy": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hydrated_manual["note"], json!("Now synced"));
    assert_eq!(
        hydrated_manual["agyQuota"]["groups"][0]["buckets"][0]["remainingPercent"],
        json!(63)
    );
    assert!(hydrated_manual["lastSyncedAt"].as_i64().is_some());
    let (status, _) = authed_request(
        &app,
        "DELETE",
        &format!("/api/account-resets/{manual_id}"),
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // If on-disk credentials switch externally to another account, create-time hydration refuses
    // cross-account attribution.
    seed_host_agy_credentials(&host_gemini_dir, "switched@example.com", "switched-tok");
    let (status, mismatched_disk) = authed_request(
        &app,
        "POST",
        "/api/account-resets",
        &cookie,
        Some(json!({
            "name": "Stale Race Check",
            "provider": "agy",
            "accountEmail": "host.usage@example.com",
            "syncFromActiveAgy": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(mismatched_disk.get("agyQuota").is_none());
    let mismatched_disk_id = mismatched_disk["id"].as_str().expect("id").to_string();
    let (status, _) = authed_request(
        &app,
        "DELETE",
        &format!("/api/account-resets/{mismatched_disk_id}"),
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // Restore original host disk credentials for the remaining assertions.
    seed_host_agy_credentials(&host_gemini_dir, "host.usage@example.com", "host-usage-tok");

    let (status, unmatched_agy) = authed_request(
        &app,
        "POST",
        "/api/account-resets",
        &cookie,
        Some(json!({
            "name": "other@example.com",
            "provider": "agy"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let unmatched_id = unmatched_agy["id"]
        .as_str()
        .expect("unmatched id")
        .to_string();

    let (status, codex_same_email) = authed_request(
        &app,
        "POST",
        "/api/account-resets",
        &cookie,
        Some(json!({
            "name": "Codex Twin",
            "provider": "codex",
            "accountEmail": "host.usage@example.com"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let codex_id = codex_same_email["id"]
        .as_str()
        .expect("codex id")
        .to_string();

    // 3. Refresh AGY usage -> only the matched AGY record updates, preserving name & note.
    let (status, _) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/usage",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, board) = authed_request(&app, "GET", "/api/account-resets", &cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    let records = board["records"].as_array().expect("records array");
    assert_eq!(records.len(), 3);

    let synced = records
        .iter()
        .find(|row| row["id"] == json!(matched_id))
        .expect("matched row");
    assert_eq!(synced["name"], json!("Primary Alias"));
    assert_eq!(synced["note"], json!("Keep my note"));
    assert!(synced["fiveHourResetAt"].as_i64().is_some());
    assert!(synced["weeklyResetAt"].as_i64().is_some());
    assert_eq!(
        synced["agyQuota"]["groups"][0]["buckets"][0]["remainingPercent"],
        json!(63)
    );
    assert!(synced["lastSyncedAt"].as_i64().is_some());

    let untouched_agy = records
        .iter()
        .find(|row| row["id"] == json!(unmatched_id))
        .expect("unmatched row");
    assert!(untouched_agy.get("agyQuota").is_none());
    assert!(untouched_agy["fiveHourResetAt"].is_null());

    let untouched_codex = records
        .iter()
        .find(|row| row["id"] == json!(codex_id))
        .expect("codex row");
    assert!(untouched_codex.get("agyQuota").is_none());

    // 3b. Quota pre-check path (`store_agy_usage_snapshot_if_current`) also syncs records
    // matched via `name` when `accountEmail` is blank.
    let (status, name_matched) = authed_request(
        &app,
        "POST",
        "/api/account-resets",
        &cookie,
        Some(json!({
            "name": "host.usage@example.com",
            "provider": "agy"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let name_matched_id = name_matched["id"]
        .as_str()
        .expect("name matched id")
        .to_string();

    fs::write(&usage_mode, "updated").expect("set updated mode");
    let _ = registry
        .query_agy_usage_for_quota_check(workspace.clone())
        .await
        .expect("quota check refresh");

    let (status, board_after_bg) =
        authed_request(&app, "GET", "/api/account-resets", &cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    let bg_records = board_after_bg["records"].as_array().expect("records");
    let synced_by_name = bg_records
        .iter()
        .find(|row| row["id"] == json!(name_matched_id))
        .expect("name-matched row");
    assert_eq!(
        synced_by_name["agyQuota"]["groups"][0]["buckets"][0]["remainingPercent"],
        json!(42)
    );
    assert!(synced_by_name["lastSyncedAt"].as_i64().is_some());

    // 4. Signing out clears active web_agy_usage_quota cache but preserves account_reset_records.
    let (status, logged_out) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/logout",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(logged_out.get("usageQuota").is_none());

    let (status, board_after_logout) =
        authed_request(&app, "GET", "/api/account-resets", &cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    let after_records = board_after_logout["records"].as_array().expect("records");
    assert_eq!(after_records.len(), 4);
    let persisted = after_records
        .iter()
        .find(|row| row["id"] == json!(matched_id))
        .expect("matched row persists after logout");
    assert_eq!(
        persisted["agyQuota"]["groups"][0]["buckets"][0]["remainingPercent"],
        json!(42)
    );

    registry.shutdown_all().await;
}
