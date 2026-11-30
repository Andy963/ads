use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ads_acp::{
    AcpDriver, AgyDriver, ConfigOptionsState, DesiredConfigAlignment, resolve_agy_profile_dir,
};
use ads_auth::{AuthConfig, AuthService, hash_password_scrypt};
use ads_http::{
    AGY_DEFAULT_AGENT_ID, AGY_USAGE_QUOTA_NAMESPACE, CODEX_AGENT_ID, CookieSecureMode,
    NATIVE_AGENT_ID, RouterConfig, RoutingPromptRunner, RuntimeRegistry, RuntimeRegistryConfig,
    WebSocketConfig, WebSocketHub, build_router,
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

fn write_mock_agy_script(dir: &Path, isolated_root: &Path) -> PathBuf {
    let script_path = dir.join("mock-agy.py");
    let isolated_root_escaped = isolated_root.to_string_lossy().replace('\\', "\\\\");
    let script = format!(
        r#"#!/usr/bin/env python3
import json, os, sys

ISOLATED_ROOT = "{isolated_root_escaped}"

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
            acp_dir = os.path.join(home, "antigravity-acp")
            os.makedirs(acp_dir, exist_ok=True)
            with open(os.path.join(acp_dir, "antigravity-oauth-token"), "w") as fh:
                json.dump({{
                    "token": "super-secret-oauth-token",
                    "auth_method": "oauth-personal",
                    "id_token_email": "work.user@example.com"
                }}, fh)
        print("Authentication successful.", flush=True)
        sys.exit(0)
    print("Invalid authorization code", file=sys.stderr, flush=True)
    sys.exit(1)

def is_authenticated():
    if os.environ.get("GEMINI_API_KEY", "").strip():
        return True
    home = os.environ.get("GEMINI_HOME", "").strip()
    if not home or not home.startswith(ISOLATED_ROOT):
        # Host default profile is treated as pre-authenticated in tests.
        return True
    acp_dir = os.path.join(home, "antigravity-acp")
    return (
        os.path.exists(os.path.join(acp_dir, "antigravity-oauth-token"))
        or os.path.exists(os.path.join(acp_dir, "oauth_creds.json"))
    )

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

current_model = "gemini-2.5-pro"
current_thought = "medium"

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
            send({{
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {{"code": -32000, "message": "Authentication required"}}
            }})
            continue
        current_model = "gemini-2.5-pro"
        current_thought = "medium"
        send({{
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {{
                "sessionId": "agy-sess-1",
                "_meta": {{
                    "antigravity": {{
                        "tier": {{
                            "id": "g1-pro-tier",
                            "name": "Google AI Pro"
                        }}
                    }}
                }},
                "configOptions": [
                    {{
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": current_model,
                        "options": [
                            {{"value": "gemini-2.5-pro", "name": "Gemini 2.5 Pro"}},
                            {{"value": "gemini-2.5-flash", "name": "Gemini 2.5 Flash"}}
                        ]
                    }},
                    {{
                        "id": "thought_level",
                        "name": "Thinking",
                        "category": "thought_level",
                        "type": "select",
                        "currentValue": current_thought,
                        "options": [
                            {{"value": "low", "name": "Low"}},
                            {{"value": "medium", "name": "Medium"}},
                            {{"value": "high", "name": "High"}}
                        ]
                    }}
                ]
            }}
        }})
    elif method == "session/set_config_option":
        params = msg.get("params") or {{}}
        cid = params.get("configId")
        val = params.get("value")
        if cid == "model":
            if val not in ("gemini-2.5-pro", "gemini-2.5-flash"):
                send({{
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {{"code": -32602, "message": f"Invalid params: unknown model {{val}}"}}
                }})
                continue
            current_model = val
        elif cid == "thought_level":
            current_thought = str(val)
        send({{"jsonrpc": "2.0", "id": req_id, "result": {{"configOptions": []}}}})
    elif method == "session/set_mode":
        send({{"jsonrpc": "2.0", "id": req_id, "result": {{}}}})
    elif method == "session/prompt":
        params = msg.get("params") or {{}}
        session_id = params.get("sessionId", "agy-sess-1")
        blocks = params.get("prompt") or []
        text = " ".join(b.get("text", "") for b in blocks if isinstance(b, dict))
        home = os.environ.get("GEMINI_HOME", "").strip()
        profile_tag = (
            os.path.basename(home.rstrip(os.sep))
            if home and home.startswith(ISOLATED_ROOT)
            else "host-default"
        )
        reply = (
            json.dumps({{
                "status": "PASS",
                "summary": f"Mock Agy reviewer pass (profile={{profile_tag}}, model={{current_model}}, thought={{current_thought}})",
                "defects": []
            }})
            if "Review runtime protocol:" in text
            else f"{{text}} [via-mock-agy]"
        )
        send({{
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {{
                "sessionId": session_id,
                "update": {{
                    "sessionUpdate": "agent_message_chunk",
                    "content": {{"type": "text", "text": reply}}
                }}
            }}
        }})
        send({{
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {{"stopReason": "end_turn"}}
        }})
    elif req_id is not None:
        send({{"jsonrpc": "2.0", "id": req_id, "result": {{}}}})
"#
    );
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
    registry: Arc<RuntimeRegistry>,
    native_runner: Arc<RecordingNativeRunner>,
    _dir: TempDir,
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
    let workspace_db =
        Arc::new(WorkspaceDb::open(dir.path().join("workspaces.db")).expect("workspaces db"));

    let mock_agy = write_mock_agy_script(dir.path(), &state_dir.join("providers").join("agy"));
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
        .expect("agy");
    assert_eq!(agy["ready"], true);
    assert_eq!(agy["version"], "1.5.18");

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
    assert_eq!(pro["configJson"]["allowedAgents"], json!(["agy"]));
    assert_eq!(
        pro["configJson"]["reasoningEfforts"],
        json!(["low", "medium", "high"])
    );

    fixture.registry.shutdown_all().await;
}

#[tokio::test]
async fn multi_account_agy_crud_encrypted_api_key_and_headless_oauth_flow() {
    let fixture = build_runtime_fixture();
    fixture.registry.probe_all().await;
    let cookie = login_cookie(&fixture.app).await;

    // 1. Create an API-key account and verify key is encrypted (never plaintext in kv_state or settings.json).
    let secret_key = "AIza-super-secret-test-key-9999";
    let create_api_resp = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/runtimes/agy/accounts")
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "http://localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "label": "API Key Account",
                        "authMethod": "gemini-api-key",
                        "apiKey": secret_key,
                    })
                    .to_string(),
                ))
                .expect("create api account"),
        )
        .await
        .expect("create api response");
    assert_eq!(create_api_resp.status(), StatusCode::OK);
    let api_account = response_json(create_api_resp).await;
    let api_account_id = api_account["id"].as_str().expect("id").to_string();
    assert_eq!(api_account["ready"], true);
    assert_eq!(api_account["hasApiKey"], true);
    assert_eq!(api_account["modelCount"], 2);
    assert!(!api_account.to_string().contains(secret_key));

    // Check kv_state web_agy_accounts and profile settings.json never store plaintext API key.
    {
        let conn = fixture.db.connect().expect("db conn");
        let kv_value: String = conn
            .query_row(
                "SELECT value FROM kv_state WHERE namespace = 'web_agy_accounts' AND key = ?1",
                [&api_account_id],
                |row| row.get(0),
            )
            .expect("kv row");
        assert!(!kv_value.contains(secret_key));

        let mut stmt = conn
            .prepare("SELECT value FROM kv_state WHERE namespace = 'web_upstream_credentials'")
            .expect("cred stmt");
        let cred_rows: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .expect("cred query")
            .filter_map(Result::ok)
            .collect();
        assert!(
            !cred_rows.is_empty(),
            "expected encrypted credential row in web_upstream_credentials"
        );
        for cred_raw in &cred_rows {
            assert!(
                !cred_raw.contains(secret_key),
                "credential row must be encrypted, not plaintext"
            );
        }
    }
    let api_profile_dir = resolve_agy_profile_dir(&fixture.state_dir, &api_account_id);
    let settings_json_path = api_profile_dir
        .join("antigravity-acp")
        .join("settings.json");
    assert!(
        settings_json_path.exists(),
        "expected isolated settings.json at {}",
        settings_json_path.display()
    );
    let settings_text = fs::read_to_string(&settings_json_path).expect("settings.json");
    assert!(!settings_text.contains(secret_key));

    // Verify reserved 'agy' and path-traversal account IDs are rejected.
    for bad_id in ["agy", "default", "../escape", "bad/id"] {
        let resp = fixture
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/runtimes/agy/accounts")
                    .header(header::COOKIE, &cookie)
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "id": bad_id,
                            "label": "Invalid",
                            "authMethod": "oauth-personal",
                        })
                        .to_string(),
                    ))
                    .expect("bad id req"),
            )
            .await
            .expect("bad id resp");
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for account id '{bad_id}'"
        );
    }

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

    // 2. Create an isolated OAuth account, run headless start -> complete -> logout -> delete.
    let create_oauth_resp = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/runtimes/agy/accounts")
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "http://localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "label": "Work Google",
                        "authMethod": "oauth-personal",
                    })
                    .to_string(),
                ))
                .expect("create oauth account"),
        )
        .await
        .expect("create oauth response");
    assert_eq!(create_oauth_resp.status(), StatusCode::OK);
    let oauth_account = response_json(create_oauth_resp).await;
    let oauth_id = oauth_account["id"].as_str().expect("oauth id").to_string();
    assert_eq!(oauth_account["ready"], false);
    assert_eq!(oauth_account["status"], "authentication_required");

    let start_resp = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/runtimes/agy/accounts/{oauth_id}/login/start"))
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "http://localhost")
                .body(Body::empty())
                .expect("start login"),
        )
        .await
        .expect("start login response");
    assert_eq!(start_resp.status(), StatusCode::OK);
    let started = response_json(start_resp).await;
    assert!(
        started["authorizationUrl"]
            .as_str()
            .expect("auth url")
            .starts_with("https://accounts.google.com/o/oauth2/auth?")
    );

    // Verify malformed code returns 400 WITHOUT killing the live login subprocess,
    // so retrying immediately with the valid code succeeds.
    let bad_code_resp = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/runtimes/agy/accounts/{oauth_id}/login/complete"
                ))
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "http://localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "code": "https://evil.example/cb?code=x&state=wrong" }).to_string(),
                ))
                .expect("bad complete login"),
        )
        .await
        .expect("bad complete login response");
    assert_eq!(bad_code_resp.status(), StatusCode::BAD_REQUEST);

    let complete_resp = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/runtimes/agy/accounts/{oauth_id}/login/complete"
                ))
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "http://localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "code": "ok-code" }).to_string()))
                .expect("complete login"),
        )
        .await
        .expect("complete login response");
    assert_eq!(complete_resp.status(), StatusCode::OK);
    let completed = response_json(complete_resp).await;
    assert_eq!(completed["ready"], true);
    assert_eq!(completed["modelCount"], 2);
    assert_eq!(completed["loginPending"], false);

    let oauth_profile_dir = resolve_agy_profile_dir(&fixture.state_dir, &oauth_id);
    assert!(
        oauth_profile_dir
            .join("antigravity-acp")
            .join("antigravity-oauth-token")
            .exists(),
        "expected antigravity-oauth-token inside hashed antigravity-acp profile dir"
    );

    // Logout removes credentials on disk; re-probing via /refresh confirms authentication_required.
    let logout_resp = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/runtimes/agy/accounts/{oauth_id}/logout"))
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "http://localhost")
                .body(Body::empty())
                .expect("logout"),
        )
        .await
        .expect("logout response");
    assert_eq!(logout_resp.status(), StatusCode::OK);
    let logged_out = response_json(logout_resp).await;
    assert_eq!(logged_out["ready"], false);
    assert_eq!(logged_out["status"], "authentication_required");
    assert!(
        !oauth_profile_dir
            .join("antigravity-acp")
            .join("antigravity-oauth-token")
            .exists(),
        "logout must delete antigravity-oauth-token on disk"
    );

    let refresh_after_logout = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/runtimes/agy/accounts/{oauth_id}/refresh"))
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "http://localhost")
                .body(Body::empty())
                .expect("refresh after logout"),
        )
        .await
        .expect("refresh after logout resp");
    assert_eq!(refresh_after_logout.status(), StatusCode::OK);
    let refreshed = response_json(refresh_after_logout).await;
    assert_eq!(refreshed["ready"], false);
    assert_eq!(refreshed["status"], "authentication_required");

    // Deleting built-in default profile is rejected.
    let del_default = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/runtimes/agy/accounts/default")
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "http://localhost")
                .body(Body::empty())
                .expect("delete default"),
        )
        .await
        .expect("delete default resp");
    assert_eq!(del_default.status(), StatusCode::BAD_REQUEST);

    // Deleting isolated account succeeds and removes the hashed profile directory.
    assert!(
        oauth_profile_dir.exists(),
        "expected hashed profile dir to exist before deletion"
    );
    let del_oauth = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/runtimes/agy/accounts/{oauth_id}"))
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "http://localhost")
                .body(Body::empty())
                .expect("delete oauth"),
        )
        .await
        .expect("delete oauth resp");
    assert_eq!(del_oauth.status(), StatusCode::OK);
    assert!(
        !oauth_profile_dir.exists(),
        "expected hashed profile dir to be deleted"
    );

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

    // Switch to ready `agy` runtime.
    ws.send(Message::Text(
        json!({ "type": "set_agent", "payload": { "agentId": AGY_DEFAULT_AGENT_ID } })
            .to_string()
            .into(),
    ))
    .await
    .expect("send set_agent agy");
    let switched = recv_frame_of_type(&mut ws, "agents").await;
    assert_eq!(switched["activeAgentId"], AGY_DEFAULT_AGENT_ID);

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
            assert_eq!(frame["activeAgentId"], AGY_DEFAULT_AGENT_ID);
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
    assert_eq!(welcome2["activeAgentId"], AGY_DEFAULT_AGENT_ID);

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

    // 2. LaneTurnKind::AgentHandoff with legacy `"agentId": "codex"` routes to the lane's
    // active ready runtime (`native`) even when `codex` is unavailable.
    let routing = RoutingPromptRunner::new(Arc::clone(&fixture.registry));
    let mut handoff_payload = serde_json::Map::new();
    handoff_payload.insert("agentId".to_string(), json!(CODEX_AGENT_ID));
    handoff_payload.insert("text".to_string(), json!("review handoff wake"));
    let handoff_turn = LaneTurn {
        kind: LaneTurnKind::AgentHandoff,
        key: LaneTurnKey::AgentHandoff("42".to_string()),
        client_message_id: "handoff-42".to_string(),
        auth_user_id: "user-1".to_string(),
        user_id: 1,
        session_id: "proj-1".to_string(),
        chat_session_id: "acopilot".to_string(),
        history_key: "user-1::proj-1::acopilot".to_string(),
        logical_history_key: "user-1::proj-1::acopilot".to_string(),
        lane_namespace: ads_state::WEB_ACOPILOT_NAMESPACE.to_string(),
        lane_generation: 1,
        workspace_root: "/tmp/ws".to_string(),
        payload: handoff_payload,
        history_display_text: None,
        created_at: 1_000,
        started_at: None,
    };
    let emitted = Arc::new(Mutex::new(Vec::<Value>::new()));
    let emitted_clone = Arc::clone(&emitted);
    let outcome = routing
        .run_lane_turn(
            handoff_turn.clone(),
            PromptRunContext::new(Arc::new(move |val| {
                emitted_clone.lock().expect("emitted").push(val);
            })),
        )
        .await
        .expect("handoff run");
    assert!(outcome.ok);
    assert_eq!(
        fixture.native_runner.calls(),
        vec!["review handoff wake".to_string()]
    );

    // 3. abort_lane_turn & ScheduleExecutor resolution (native, agy, and unready codex fallback).
    routing.abort_lane_turn(&handoff_turn);
    assert_eq!(
        fixture.native_runner.aborted(),
        vec!["handoff-42".to_string()]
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

    // 1. Create an isolated OAuth account and complete login -> writes antigravity-oauth-token.
    let (status, created) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts",
        &cookie,
        Some(json!({
            "label": "Work Pro",
            "authMethod": "oauth-personal"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let account_id = created["id"].as_str().expect("account id").to_string();
    let agent_id = created["agentId"].as_str().expect("agent id").to_string();
    assert!(created.get("accountEmail").is_none());
    assert!(created.get("tier").is_none());

    let (status, started) = authed_request(
        &fixture.app,
        "POST",
        &format!("/api/runtimes/agy/accounts/{account_id}/login/start"),
        &cookie,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{started}");

    let (status, completed) = authed_request(
        &fixture.app,
        "POST",
        &format!("/api/runtimes/agy/accounts/{account_id}/login/complete"),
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

    // 2. Verify /api/runtimes and /api/runtimes/agy/accounts expose email & tier without secret.
    let (status, runtimes_body) =
        authed_request(&fixture.app, "GET", "/api/runtimes", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{runtimes_body}");
    assert!(
        !runtimes_body
            .to_string()
            .contains("super-secret-oauth-token")
    );
    let work_agent = runtimes_body["agents"]
        .as_array()
        .expect("agents array")
        .iter()
        .find(|entry| entry["id"] == agent_id)
        .expect("work agent in /api/runtimes");
    assert_eq!(work_agent["accountEmail"], json!("work.user@example.com"));
    assert_eq!(work_agent["tier"], json!("Pro"));

    // 3. Create an API-key isolated account: must omit accountEmail while exposing tier.
    let (status, api_key_acc) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts",
        &cookie,
        Some(json!({
            "label": "Key Account",
            "authMethod": "gemini-api-key",
            "apiKey": "AIza-test-secret"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{api_key_acc}");
    assert_eq!(api_key_acc["ready"], json!(true));
    assert!(api_key_acc.get("accountEmail").is_none());
    assert_eq!(api_key_acc["tier"], json!("Pro"));

    // 4. Verify WebSocket `agents` frame carries accountEmail and tier without leaking token secret.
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
    let ws_work = agents_frame["agents"]
        .as_array()
        .expect("ws agents array")
        .iter()
        .find(|entry| entry["id"] == agent_id)
        .expect("work agent in ws agents");
    assert_eq!(ws_work["accountEmail"], json!("work.user@example.com"));
    assert_eq!(ws_work["tier"], json!("Pro"));

    // 5. Logout must delete antigravity-oauth-token and clear accountEmail & tier everywhere.
    let profile_dir = resolve_agy_profile_dir(&fixture.state_dir, &account_id);
    let token_path = profile_dir
        .join(ads_acp::AGY_APP_DATA_DIR_NAME)
        .join("antigravity-oauth-token");
    assert!(token_path.exists(), "expected token file before logout");

    let (status, logged_out) = authed_request(
        &fixture.app,
        "POST",
        &format!("/api/runtimes/agy/accounts/{account_id}/logout"),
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
    let work_after = runtimes_after["agents"]
        .as_array()
        .expect("agents array after logout")
        .iter()
        .find(|entry| entry["id"] == agent_id)
        .expect("work agent after logout");
    assert_eq!(work_after["ready"], json!(false));
    assert!(work_after.get("accountEmail").is_none());
    assert!(work_after.get("tier").is_none());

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

struct ReviewerRoutingFixture {
    app: Router,
    db: StateDb,
    registry: Arc<RuntimeRegistry>,
    cookie: String,
    workspace: PathBuf,
    state_dir: PathBuf,
    _dir: TempDir,
}

async fn setup_reviewer_routing_fixture() -> ReviewerRoutingFixture {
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
            session_pepper: "reviewer-routing-pepper".to_string(),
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
        r#"{"auth_mode":"chatgpt","account_email":"reviewer@example.com","tokens":{"access_token":"codex-secret-tok"}}"#,
    )
    .expect("write codex auth.json");
    let workspace_db =
        Arc::new(WorkspaceDb::open(dir.path().join("workspaces.db")).expect("workspaces db"));

    let mock_codex = write_mock_codex_acp_script(dir.path());
    let mock_agy = write_mock_agy_script(dir.path(), &state_dir.join("providers").join("agy"));
    let native_runner = Arc::new(RecordingNativeRunner::new());

    let mut reg_cfg = RuntimeRegistryConfig::new(db.clone(), state_dir.clone(), workspace.clone());
    reg_cfg.preferred_default_agent_id = NATIVE_AGENT_ID.to_string();
    reg_cfg.native_runner = Some(native_runner.clone());
    reg_cfg.native_scheduler = Some(native_runner);
    reg_cfg.codex_acp_binary = mock_codex.to_string_lossy().to_string();
    reg_cfg.codex_home = Some(codex_home);
    reg_cfg.codex_probe_timeout = Duration::from_secs(10);
    reg_cfg.agy_binary = mock_agy.to_string_lossy().to_string();
    reg_cfg.agy_probe_timeout = Duration::from_secs(10);

    let registry = RuntimeRegistry::new(reg_cfg);
    registry.probe_all().await;

    let mut origins = HashSet::new();
    origins.insert("http://localhost".to_string());
    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![workspace.clone()],
        origins,
        workspace_db,
        workspace.clone(),
    )
    .with_workspace_state_dir(state_dir.clone())
    .with_prompt_queue_runner(Arc::new(RoutingPromptRunner::new(Arc::clone(&registry))))
    .with_runtime_registry(Arc::clone(&registry));
    let app = build_router(auth, config);
    let cookie = login_cookie(&app).await;

    ReviewerRoutingFixture {
        app,
        db,
        registry,
        cookie,
        workspace,
        state_dir,
        _dir: dir,
    }
}

fn init_git_repo_for_review(workspace: &Path) -> String {
    let run_git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(workspace)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    run_git(&["init"]);
    run_git(&["config", "user.name", "ADS Test"]);
    run_git(&["config", "user.email", "test@example.com"]);
    fs::write(workspace.join("README.md"), "hello review\n").expect("write readme");
    run_git(&["add", "README.md"]);
    run_git(&["commit", "-m", "initial commit"]);
    run_git(&["rev-parse", "HEAD"])
}

fn make_reviewer_request(
    workspace: &Path,
    head_commit: &str,
    job_id: &str,
) -> ads_actions::ReviewerRequest {
    ads_actions::ReviewerRequest {
        payload: ads_reviewer::ReviewPayload {
            issue: ads_reviewer::ReviewIssue {
                id: Some(746),
                title: "Verify dynamic reviewer runtime routing".to_string(),
                ..Default::default()
            },
            diff_range: Some(ads_reviewer::ReviewDiffRange {
                base_ref: "dev".to_string(),
                head_ref: "HEAD".to_string(),
                base_commit: Some(head_commit.to_string()),
                head_commit: Some(head_commit.to_string()),
                range: format!("{head_commit}^..{head_commit}"),
            }),
            diff: "diff --git a/README.md b/README.md\n+hello review\n".to_string(),
            ..Default::default()
        },
        repo_path: workspace.to_path_buf(),
        profile_id: None,
        job_id: job_id.to_string(),
        owner: "user-1".to_string(),
        cancellation: ads_native::Cancellation::new(),
        verification_report: Arc::new(std::sync::Mutex::new(
            ads_reviewer::ReviewVerificationReport::default(),
        )),
        on_step: None,
    }
}

#[tokio::test]
async fn role_profile_update_accepts_discovered_acp_models_and_rejects_unknown() {
    let fixture = setup_reviewer_routing_fixture().await;

    for (requested, expected_saved) in [
        ("gpt-5.3-codex", "gpt-5.3-codex"),
        ("codex:gpt-4.1", "gpt-4.1"),
        ("gemini-2.5-pro", "gemini-2.5-pro"),
    ] {
        let (status, updated) = authed_request(
            &fixture.app,
            "PUT",
            "/api/role-profiles/profile-default-reviewer",
            &fixture.cookie,
            Some(json!({ "model_id": requested })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "requested={requested}: {updated}");
        assert_eq!(updated["model_id"], expected_saved);
    }

    // When a DB model shares 'gemini-2.5-pro', GET /api/models disambiguates Agy as
    // 'agy:gemini-2.5-pro', and PUT /api/role-profiles accepts that prefixed ID.
    let (status, created_db) = authed_request(
        &fixture.app,
        "POST",
        "/api/model-configs",
        &fixture.cookie,
        Some(json!({ "modelId": "gemini-2.5-pro", "provider": "openai" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created_db}");
    let created_db_id = created_db["id"].as_str().expect("id").to_string();

    let (status, svc_before) = authed_request(
        &fixture.app,
        "GET",
        "/api/model-services",
        &fixture.cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mut conv_ids: Vec<String> = svc_before
        .as_array()
        .expect("services")
        .iter()
        .find(|item| item["service"] == "conversation")
        .expect("conversation")["modelIds"]
        .as_array()
        .expect("modelIds")
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    conv_ids.push(created_db_id.clone());
    let (status, _) = authed_request(
        &fixture.app,
        "PUT",
        "/api/model-services/conversation",
        &fixture.cookie,
        Some(json!({ "modelIds": conv_ids, "defaultModelId": created_db_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, prefixed_res) = authed_request(
        &fixture.app,
        "PUT",
        "/api/role-profiles/profile-default-reviewer",
        &fixture.cookie,
        Some(json!({ "model_id": "agy:gemini-2.5-pro" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{prefixed_res}");
    assert_eq!(prefixed_res["model_id"], "agy:gemini-2.5-pro");

    let (status, err_body) = authed_request(
        &fixture.app,
        "PUT",
        "/api/role-profiles/profile-default-reviewer",
        &fixture.cookie,
        Some(json!({ "model_id": "does-not-exist-anywhere" })),
    )
    .await;
    assert!(
        !status.is_success(),
        "unknown model should be rejected, got {status}: {err_body}"
    );
}

#[tokio::test]
async fn reviewer_runner_routes_dynamically_across_native_cpa_codex_and_agy() {
    use axum::routing::post;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    let fixture = setup_reviewer_routing_fixture().await;
    let head_commit = init_git_repo_for_review(&fixture.workspace);

    // Local mock CPA OpenAI-compatible upstream proving Native execution for provider models.
    let native_hits = Arc::new(AtomicUsize::new(0));
    let hits_for_chat = Arc::clone(&native_hits);
    let hits_for_resp = Arc::clone(&native_hits);
    let verdict_json = r#"{"status":"REJECT","summary":"Native CPA reviewer reject","defects":[{"file":"README.md","line":1,"severity":"blocker","description":"native path verified"}]}"#;
    let sse_body = format!(
        "data: {{\"type\":\"response.content_part.added\",\"item_id\":\"msg-1\",\"output_index\":0,\"content_index\":0,\"part\":{{\"type\":\"output_text\",\"text\":\"\",\"annotations\":[]}}}}\n\n\
         data: {{\"type\":\"response.output_text.delta\",\"item_id\":\"msg-1\",\"output_index\":0,\"content_index\":0,\"delta\":{delta}}}\n\n\
         data: {{\"type\":\"response.content_part.done\",\"item_id\":\"msg-1\",\"output_index\":0,\"content_index\":0,\"part\":{{\"type\":\"output_text\",\"text\":{delta},\"annotations\":[]}}}}\n\n\
         data: {{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg-1\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{{\"type\":\"output_text\",\"text\":{delta},\"annotations\":[]}}]}}}}\n\n\
         data: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"resp-1\",\"status\":\"completed\",\"output\":[{{\"type\":\"message\",\"id\":\"msg-1\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{{\"type\":\"output_text\",\"text\":{delta},\"annotations\":[]}}]}}],\"usage\":{{\"input_tokens\":5,\"output_tokens\":5,\"total_tokens\":10}}}}}}\n\n",
        delta = serde_json::to_string(verdict_json).expect("json string")
    );
    let sse_arc = Arc::new(sse_body);
    let upstream_router = Router::new()
        .route(
            "/v1/responses",
            post(move || {
                let hits = Arc::clone(&hits_for_resp);
                let body = Arc::clone(&sse_arc);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        body.as_str().to_string(),
                    )
                }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move || {
                let hits = Arc::clone(&hits_for_chat);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({
                        "choices": [{
                            "message": { "role": "assistant", "content": verdict_json },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 5, "completion_tokens": 5, "total_tokens": 10 }
                    }))
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock cpa");
    let cpa_addr = listener.local_addr().expect("cpa addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, upstream_router).await;
    });

    // Provision CPA provider + gpt-5.6-luna model via API.
    let (status, cpa_provider) = authed_request(
        &fixture.app,
        "POST",
        "/api/model-providers",
        &fixture.cookie,
        Some(json!({
            "name": "CPA",
            "baseUrl": format!("http://{cpa_addr}/v1"),
            "apiKey": "cpa-secret-key",
            "wireApi": "responses"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cpa_provider}");
    let provider_id = cpa_provider["id"].as_str().expect("provider id");

    let (status, cpa_model) = authed_request(
        &fixture.app,
        "POST",
        "/api/model-configs",
        &fixture.cookie,
        Some(json!({
            "modelId": "gpt-5.6-luna",
            "displayName": "GPT-5.6 Luna",
            "provider": "cpa",
            "providerId": provider_id
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cpa_model}");
    let cpa_model_id = cpa_model["id"].as_str().expect("cpa model id").to_string();

    let (status, _) = authed_request(
        &fixture.app,
        "PUT",
        "/api/model-services/conversation",
        &fixture.cookie,
        Some(json!({ "modelIds": [cpa_model_id], "defaultModelId": cpa_model_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let runner = fixture.registry.reviewer_runner();

    // 1. Provider-backed CPA model must route to Native (never Codex/Agy ACP).
    let (status, _) = authed_request(
        &fixture.app,
        "PUT",
        "/api/role-profiles/profile-default-reviewer",
        &fixture.cookie,
        Some(json!({ "model_id": cpa_model_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        fixture.registry.resolve_reviewer_acp_agent(&cpa_model_id),
        Ok(None)
    );
    let cpa_verdict = runner(make_reviewer_request(
        &fixture.workspace,
        &head_commit,
        "job-route-cpa",
    ))
    .await
    .expect("CPA native reviewer must succeed");
    assert_eq!(
        cpa_verdict.status,
        ads_reviewer::ReviewVerdictStatus::Reject
    );
    assert!(cpa_verdict.summary.contains("Native CPA reviewer reject"));
    assert_eq!(native_hits.load(Ordering::SeqCst), 1);

    // 2. Discovered Codex model routes to CodexDriver and passes without affecting Native hits.
    let (status, _) = authed_request(
        &fixture.app,
        "PUT",
        "/api/role-profiles/profile-default-reviewer",
        &fixture.cookie,
        Some(json!({ "model_id": "gpt-5.3-codex" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        fixture.registry.resolve_reviewer_acp_agent("gpt-5.3-codex"),
        Ok(Some(CODEX_AGENT_ID.to_string()))
    );
    let codex_verdict = runner(make_reviewer_request(
        &fixture.workspace,
        &head_commit,
        "job-route-codex",
    ))
    .await
    .expect("Codex ACP reviewer must succeed");
    assert_eq!(
        codex_verdict.status,
        ads_reviewer::ReviewVerdictStatus::Pass
    );
    assert!(codex_verdict.summary.contains("Mock Codex reviewer pass"));
    assert_eq!(native_hits.load(Ordering::SeqCst), 1);

    // 3. Legacy seeded 'gpt-5.5' routes to CodexDriver and skips unknown model alignment safely.
    {
        let conn = fixture.db.connect().expect("conn");
        conn.execute(
            "UPDATE role_profiles SET model_id = 'gpt-5.5' WHERE id = 'profile-default-reviewer'",
            [],
        )
        .expect("set legacy gpt-5.5");
    }
    let legacy_verdict = runner(make_reviewer_request(
        &fixture.workspace,
        &head_commit,
        "job-route-legacy-codex",
    ))
    .await
    .expect("legacy seeded gpt-5.5 must not trigger -32602");
    assert_eq!(
        legacy_verdict.status,
        ads_reviewer::ReviewVerdictStatus::Pass
    );
    assert!(legacy_verdict.summary.contains("Mock Codex reviewer pass"));

    // 4. Discovered Agy model routes to AgyDriver and passes.
    let (status, _) = authed_request(
        &fixture.app,
        "PUT",
        "/api/role-profiles/profile-default-reviewer",
        &fixture.cookie,
        Some(json!({ "model_id": "agy:gemini-2.5-pro" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        fixture
            .registry
            .resolve_reviewer_acp_agent("agy:gemini-2.5-pro"),
        Ok(Some(AGY_DEFAULT_AGENT_ID.to_string()))
    );
    let agy_verdict = runner(make_reviewer_request(
        &fixture.workspace,
        &head_commit,
        "job-route-agy",
    ))
    .await
    .expect("Agy ACP reviewer must succeed");
    assert_eq!(agy_verdict.status, ads_reviewer::ReviewVerdictStatus::Pass);
    assert!(agy_verdict.summary.contains("Mock Agy reviewer pass"));
    assert_eq!(native_hits.load(Ordering::SeqCst), 1);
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
    let mock_agy = write_mock_agy_script(dir.path(), &state_dir.join("providers").join("agy"));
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

    // Step 4c: Switch to `agy` (ACP) and run turn.
    ws.send(Message::Text(
        json!({ "type": "set_agent", "payload": { "agentId": AGY_DEFAULT_AGENT_ID } })
            .to_string()
            .into(),
    ))
    .await
    .expect("switch to agy");
    let switched_agy = recv_frame_of_type(&mut ws, "agents").await;
    assert_eq!(switched_agy["activeAgentId"], AGY_DEFAULT_AGENT_ID);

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
            assert_eq!(frame["activeAgentId"], AGY_DEFAULT_AGENT_ID);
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
async fn agy_account_creation_allows_omitted_label_and_falls_back_to_email() {
    let fixture = build_runtime_fixture();
    fixture.registry.probe_all().await;
    let cookie = login_cookie(&fixture.app).await;

    let (status, created) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts",
        &cookie,
        Some(json!({
            "authMethod": "oauth-personal"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let account_id = created["id"].as_str().expect("account id").to_string();
    assert!(account_id.starts_with("acct-"));
    assert_eq!(created["label"], json!("Google OAuth (Personal)"));
    assert_eq!(created["ready"], json!(false));

    let (status, _) = authed_request(
        &fixture.app,
        "POST",
        &format!("/api/runtimes/agy/accounts/{account_id}/login/start"),
        &cookie,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, completed) = authed_request(
        &fixture.app,
        "POST",
        &format!("/api/runtimes/agy/accounts/{account_id}/login/complete"),
        &cookie,
        Some(json!({ "code": "ok-code" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    assert_eq!(completed["ready"], json!(true));
    assert_eq!(completed["accountEmail"], json!("work.user@example.com"));
    assert_eq!(completed["label"], json!("work.user@example.com"));

    // /api/runtimes descriptor `name` for the label-less isolated account also resolves to email.
    let (status, runtimes_body) =
        authed_request(&fixture.app, "GET", "/api/runtimes", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{runtimes_body}");
    let agent_id = completed["agentId"].as_str().expect("agentId");
    let runtime_entry = runtimes_body["agents"]
        .as_array()
        .expect("agents array")
        .iter()
        .find(|entry| entry["id"] == agent_id)
        .expect("label-less agent in /api/runtimes");
    assert_eq!(runtime_entry["name"], json!("work.user@example.com"));

    // Logging out reverts the resolved label from email back to the auth method display label.
    let (status, logged_out) = authed_request(
        &fixture.app,
        "POST",
        &format!("/api/runtimes/agy/accounts/{account_id}/logout"),
        &cookie,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{logged_out}");
    assert_eq!(logged_out["label"], json!("Google OAuth (Personal)"));

    // Whitespace-only label is treated as omitted, and oauth-business seeds ID/label from gcpProject.
    let (status, gcp_created) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts",
        &cookie,
        Some(json!({
            "label": "   ",
            "authMethod": "oauth-business",
            "gcpProject": "Acme Prod",
            "gcpLocation": "us-central1"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{gcp_created}");
    assert_eq!(gcp_created["id"], json!("acme-prod"));
    assert_eq!(gcp_created["label"], json!("Acme Prod"));

    let too_long_label = "x".repeat(81);
    let (status, err_body) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts",
        &cookie,
        Some(json!({
            "label": too_long_label,
            "authMethod": "oauth-personal"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err_body}");

    fixture.registry.shutdown_all().await;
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
    let mock_agy = write_mock_agy_script(dir.path(), &state_dir.join("providers").join("agy"));
    let native_runner = Arc::new(RecordingNativeRunner::new());

    let mut reg_cfg = RuntimeRegistryConfig::new(db.clone(), state_dir, workspace);
    assert_eq!(reg_cfg.preferred_default_agent_id, NATIVE_AGENT_ID);
    reg_cfg.native_runner = Some(native_runner);
    reg_cfg.codex_acp_binary = mock_codex.to_string_lossy().to_string();
    reg_cfg.codex_home = Some(codex_home);
    reg_cfg.codex_probe_timeout = Duration::from_secs(10);
    reg_cfg.agy_binary = mock_agy.to_string_lossy().to_string();
    reg_cfg.agy_probe_timeout = Duration::from_secs(10);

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

#[tokio::test]
async fn runtime_registry_wires_review_action_handoff_to_codex_and_agy_acp_runners() {
    use ads_actions::{
        ReviewQueue, ReviewQueueOptions, canonical_project_id, review_action_tools_factory,
    };
    use ads_state::{
        UpsertWebProject, WEB_ACOPILOT_NAMESPACE, ensure_web_project_tables, list_action_jobs,
        upsert_web_project,
    };
    use std::process::Command as StdCommand;

    let dir = TempDir::new().expect("tempdir");
    let repo = dir.path().join("repo");
    fs::create_dir_all(&repo).expect("repo");
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "acopilot@example.com"],
        &["config", "user.name", "Acopilot"],
    ] {
        let out = StdCommand::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .expect("git init");
        assert!(out.status.success());
    }
    fs::write(repo.join("README.md"), "# 758\n").expect("readme");
    for args in [
        &["add", "."][..],
        &["commit", "-q", "-m", "initial"],
        &["branch", "-m", "feat/758-acp-review-action-handoff"],
    ] {
        let out = StdCommand::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .expect("git commit");
        assert!(out.status.success());
    }

    let state_dir = dir.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let db = StateDb::open(state_dir.join("state.db")).expect("state db");
    let project_id = canonical_project_id("proj-758", Some(&repo));
    {
        let conn = db.connect().expect("conn");
        conn.execute(
            "INSERT INTO web_users (id, username, password_hash, created_at, updated_at)
             VALUES ('user-1', 'admin', 'hash', 1, 1)",
            [],
        )
        .expect("user");
        ensure_web_project_tables(&conn).expect("web project tables");
        upsert_web_project(
            &conn,
            UpsertWebProject {
                user_id: "user-1",
                project_id: &project_id,
                workspace_root: &repo.to_string_lossy(),
                name: "ADS 758",
                chat_session_id: Some("main"),
            },
            1_000,
        )
        .expect("upsert project");
    }

    let codex_home = dir.path().join("codex-home");
    fs::create_dir_all(&codex_home).expect("codex home");
    fs::write(
        codex_home.join("auth.json"),
        r#"{"auth_mode":"chatgpt","account_email":"codex@example.com","tokens":{"access_token":"tok"}}"#,
    )
    .expect("codex auth");

    // Mock ACP binary serving both `codex-acp` and `agy acp --stdio`
    let mock_acp = dir.path().join("mock-acp-758.py");
    let script = r#"#!/usr/bin/env python3
import json, sys

if "--version" in sys.argv:
    print("mock-acp 1.0.0")
    sys.exit(0)

session_num = 0
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": {"loadSession": False, "sessionCapabilities": {}},
                "agentInfo": {"name": "mock-acp-758", "version": "1.0.0"},
                "authMethods": [],
            },
        }
    elif method == "session/new":
        session_num += 1
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": f"s-{session_num}",
                "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}, {"id": "acceptEdits", "name": "Accept Edits"}, {"id": "plan", "name": "Plan"}]},
                "configOptions": [{"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": "mock-model", "options": [{"value": "mock-model", "name": "Mock Model"}]}],
            },
        }
    elif method in ("session/set_mode", "session/set_config_option"):
        resp = {"jsonrpc": "2.0", "id": req_id, "result": {}}
    elif method == "session/prompt":
        sid = params.get("sessionId", "s-1")
        reply = "Enqueuing PR review now.\n\n```ads-review-action\n{}\n```"
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": reply}},
            },
        }) + "\n")
        resp = {"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}}
    else:
        continue
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#;
    fs::write(&mock_acp, script).expect("write mock acp");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&mock_acp).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&mock_acp, perms).expect("chmod");
    }

    let review_queue = Arc::new(ReviewQueue::new(
        db.clone(),
        "worker-758",
        ReviewQueueOptions::default(),
    ));
    let factory = review_action_tools_factory(Arc::clone(&review_queue));

    let mut reg_cfg = RuntimeRegistryConfig::new(db.clone(), state_dir, repo.clone());
    reg_cfg.action_tools_factory = Some(factory);
    reg_cfg.codex_acp_binary = mock_acp.to_string_lossy().to_string();
    reg_cfg.codex_home = Some(codex_home);
    reg_cfg.codex_probe_timeout = Duration::from_secs(10);
    reg_cfg.agy_binary = mock_acp.to_string_lossy().to_string();
    reg_cfg.agy_probe_timeout = Duration::from_secs(10);

    let registry = RuntimeRegistry::new(reg_cfg);
    registry.probe_all().await;
    let routing = RoutingPromptRunner::new(Arc::clone(&registry));

    // 1. Acopilot on `codex` ACP dispatches a real ReviewQueue job in StateDb.
    let mut codex_payload = serde_json::Map::new();
    codex_payload.insert("agentId".to_string(), json!(CODEX_AGENT_ID));
    codex_payload.insert("text".to_string(), json!("Dispatch PR review"));
    let codex_events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let codex_events_h = Arc::clone(&codex_events);
    let outcome = routing
        .run_lane_turn(
            LaneTurn {
                kind: LaneTurnKind::UserPrompt,
                key: LaneTurnKey::PromptQueue(101),
                client_message_id: "cm-codex-758".to_string(),
                auth_user_id: "user-1".to_string(),
                user_id: 1,
                session_id: project_id.clone(),
                chat_session_id: "acopilot".to_string(),
                history_key: format!("user-1::{project_id}::acopilot"),
                logical_history_key: format!("user-1::{project_id}::acopilot"),
                lane_namespace: WEB_ACOPILOT_NAMESPACE.to_string(),
                lane_generation: 1,
                workspace_root: repo.to_string_lossy().to_string(),
                payload: codex_payload,
                history_display_text: None,
                created_at: 2_000,
                started_at: None,
            },
            PromptRunContext::new(Arc::new(move |ev| {
                codex_events_h.lock().expect("evs").push(ev);
            })),
        )
        .await
        .expect("codex turn");
    assert!(outcome.ok);
    assert!(
        codex_events.lock().expect("evs").iter().any(|ev| {
            ev["type"] == "result"
                && ev["ok"] == json!(true)
                && ev["output"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("feat/758-acp-review-action-handoff")
        }),
        "codex ACP review_action result must include real branch from review_action execution"
    );

    let jobs = {
        let conn = db.connect().expect("conn");
        list_action_jobs(&conn, &project_id, None, Some("user-1")).expect("list jobs")
    };
    assert_eq!(
        jobs.len(),
        1,
        "codex ACP handoff must enqueue 1 ReviewQueue job"
    );
    assert_eq!(jobs[0].issue_id, Some(758));
    assert_eq!(
        jobs[0].branch.as_deref(),
        Some("feat/758-acp-review-action-handoff")
    );

    // 2. Human-initiated Actions lane UserPrompt on `agy` ACP can also invoke review_action.
    let mut agy_actions_payload = serde_json::Map::new();
    agy_actions_payload.insert("agentId".to_string(), json!(AGY_DEFAULT_AGENT_ID));
    agy_actions_payload.insert(
        "text".to_string(),
        json!("Trigger review from Actions lane"),
    );
    let agy_events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let agy_events_h = Arc::clone(&agy_events);
    let agy_outcome = routing
        .run_lane_turn(
            LaneTurn {
                kind: LaneTurnKind::UserPrompt,
                key: LaneTurnKey::PromptQueue(102),
                client_message_id: "cm-agy-actions-758".to_string(),
                auth_user_id: "user-1".to_string(),
                user_id: 1,
                session_id: project_id.clone(),
                chat_session_id: "main".to_string(),
                history_key: format!("user-1::{project_id}::main"),
                logical_history_key: format!("user-1::{project_id}::main"),
                lane_namespace: WEB_ACTIONS_NAMESPACE.to_string(),
                lane_generation: 1,
                workspace_root: repo.to_string_lossy().to_string(),
                payload: agy_actions_payload,
                history_display_text: None,
                created_at: 3_000,
                started_at: None,
            },
            PromptRunContext::new(Arc::new(move |ev| {
                agy_events_h.lock().expect("evs").push(ev);
            })),
        )
        .await
        .expect("agy actions user turn");
    assert!(agy_outcome.ok);
    assert!(
        agy_events.lock().expect("evs").iter().any(|ev| {
            ev["type"] == "result"
                && ev["ok"] == json!(true)
                && ev["output"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("review_action completed.")
        }),
        "agy ACP user-initiated Actions lane turn must succeed"
    );

    // 3. Non-user-initiated Actions lane AgentHandoff on `agy` ACP must NOT execute review_action.
    registry
        .save_lane_agent(&format!("user-1::{project_id}::main"), AGY_DEFAULT_AGENT_ID)
        .expect("save agy lane pref");
    let mut forbidden_payload = serde_json::Map::new();
    forbidden_payload.insert("text".to_string(), json!("Automated actions handoff"));
    let forbidden_events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let forbidden_events_h = Arc::clone(&forbidden_events);
    let forbidden_outcome = routing
        .run_lane_turn(
            LaneTurn {
                kind: LaneTurnKind::AgentHandoff,
                key: LaneTurnKey::AgentHandoff("758-auto".to_string()),
                client_message_id: "cm-agy-actions-auto-758".to_string(),
                auth_user_id: "user-1".to_string(),
                user_id: 1,
                session_id: project_id.clone(),
                chat_session_id: "main".to_string(),
                history_key: format!("user-1::{project_id}::main"),
                logical_history_key: format!("user-1::{project_id}::main"),
                lane_namespace: WEB_ACTIONS_NAMESPACE.to_string(),
                lane_generation: 1,
                workspace_root: repo.to_string_lossy().to_string(),
                payload: forbidden_payload,
                history_display_text: None,
                created_at: 4_000,
                started_at: None,
            },
            PromptRunContext::new(Arc::new(move |ev| {
                forbidden_events_h.lock().expect("evs").push(ev);
            })),
        )
        .await
        .expect("agy actions handoff turn");
    assert!(forbidden_outcome.ok);
    assert!(
        !forbidden_events.lock().expect("evs").iter().any(|ev| {
            ev["output"]
                .as_str()
                .unwrap_or_default()
                .contains("review_action completed.")
        }),
        "non-user-initiated Actions lane turn must not invoke review_action"
    );

    // 4. Dynamically created isolated `agy:<account_id>` runner also receives action_tools_factory.
    let isolated = registry
        .create_or_update_agy_account(ads_http::UpsertAgyAccountInput {
            id: Some("iso-758".to_string()),
            label: Some("Isolated 758".to_string()),
            auth_method: ads_acp::AgyAuthMethod::GeminiApiKey,
            api_key: Some("test-api-key".to_string()),
            gcp_project: None,
            gcp_location: None,
        })
        .await
        .expect("create isolated agy account");
    registry.probe_all().await;
    let mut iso_payload = serde_json::Map::new();
    iso_payload.insert("agentId".to_string(), json!(isolated.agent_id));
    iso_payload.insert("text".to_string(), json!("Dispatch from isolated agy"));
    let iso_events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let iso_events_h = Arc::clone(&iso_events);
    let iso_outcome = routing
        .run_lane_turn(
            LaneTurn {
                kind: LaneTurnKind::UserPrompt,
                key: LaneTurnKey::PromptQueue(103),
                client_message_id: "cm-agy-iso-758".to_string(),
                auth_user_id: "user-1".to_string(),
                user_id: 1,
                session_id: project_id.clone(),
                chat_session_id: "acopilot".to_string(),
                history_key: format!("user-1::{project_id}::acopilot"),
                logical_history_key: format!("user-1::{project_id}::acopilot"),
                lane_namespace: WEB_ACOPILOT_NAMESPACE.to_string(),
                lane_generation: 1,
                workspace_root: repo.to_string_lossy().to_string(),
                payload: iso_payload,
                history_display_text: None,
                created_at: 5_000,
                started_at: None,
            },
            PromptRunContext::new(Arc::new(move |ev| {
                iso_events_h.lock().expect("evs").push(ev);
            })),
        )
        .await
        .expect("isolated agy turn");
    assert!(iso_outcome.ok);
    assert!(
        iso_events.lock().expect("evs").iter().any(|ev| {
            ev["type"] == "result"
                && ev["ok"] == json!(true)
                && ev["output"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("feat/758-acp-review-action-handoff")
        }),
        "dynamically created isolated agy runner must execute review_action handoff"
    );

    registry.shutdown_all().await;
}

#[tokio::test]
async fn role_profile_update_awaits_initial_probe_for_acp_model_and_skips_for_non_model_patch() {
    let dir = TempDir::new().expect("temp dir");
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let db = StateDb::open(state_dir.join("state.db")).expect("state db");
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
    let workspace_db =
        Arc::new(WorkspaceDb::open(dir.path().join("workspaces.db")).expect("workspaces db"));

    let started_file = dir.path().join("probe_started.flag");
    let started_escaped = started_file.to_string_lossy().replace('\\', "\\\\");
    let gate_file = dir.path().join("release_probe.flag");
    let gate_escaped = gate_file.to_string_lossy().replace('\\', "\\\\");
    let mock_agy = dir.path().join("gated-mock-agy.py");
    let script = format!(
        r#"#!/usr/bin/env python3
import json, os, sys, time

STARTED = "{started_escaped}"
GATE = "{gate_escaped}"

if "--version" in sys.argv[1:]:
    print("1.5.18")
    sys.exit(0)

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
        with open(STARTED, "w", encoding="utf-8") as fh:
            fh.write("started")
        deadline = time.monotonic() + 15.0
        while not os.path.exists(GATE) and time.monotonic() < deadline:
            time.sleep(0.01)
        send({{
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {{
                "protocolVersion": 1,
                "agentInfo": {{"name": "antigravity", "version": "1.5.18"}},
                "agentCapabilities": {{}},
                "authMethods": []
            }}
        }})
    elif method == "session/new":
        send({{
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {{
                "sessionId": "agy-gated-1",
                "configOptions": [
                    {{
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": "gemini-2.5-pro",
                        "options": [
                            {{"value": "gemini-2.5-pro", "name": "Gemini 2.5 Pro"}}
                        ]
                    }}
                ]
            }}
        }})
    elif req_id is not None:
        send({{"jsonrpc": "2.0", "id": req_id, "result": {{}}}})
"#
    );
    fs::write(&mock_agy, script).expect("write gated mock agy");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&mock_agy).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&mock_agy, perms).expect("chmod");
    }

    let mut reg_cfg = RuntimeRegistryConfig::new(db.clone(), state_dir.clone(), workspace.clone());
    reg_cfg.codex_acp_binary = dir
        .path()
        .join("missing-codex")
        .to_string_lossy()
        .to_string();
    reg_cfg.agy_binary = mock_agy.to_string_lossy().to_string();
    reg_cfg.agy_probe_timeout = Duration::from_secs(10);
    let registry = RuntimeRegistry::new(reg_cfg);

    let config = RouterConfig::new(
        CookieSecureMode::Never,
        vec![],
        HashSet::new(),
        workspace_db,
        workspace,
    )
    .with_workspace_state_dir(state_dir)
    .with_runtime_registry(Arc::clone(&registry));
    let app = build_router(auth, config);

    // Log in before starting the gated probe.
    let login_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"username": "admin", "password": "secret"}).to_string(),
                ))
                .expect("login req"),
        )
        .await
        .expect("login resp");
    assert_eq!(login_resp.status(), StatusCode::OK);
    let cookie = login_resp
        .headers()
        .get(header::SET_COOKIE)
        .expect("set-cookie")
        .to_str()
        .expect("cookie")
        .split(';')
        .next()
        .expect("cookie pair")
        .to_string();

    // Launch startup probe in the background and wait until it is actively blocked on `gate_file`.
    let probe_handle = registry.spawn_startup_probe();
    let wait_started = tokio::time::timeout(Duration::from_secs(5), async {
        while !started_file.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        wait_started.is_ok(),
        "startup probe did not reach gated mock agy binary in time"
    );

    // 1. Non-model role profile update MUST NOT block on RuntimeRegistry::ensure_probed().
    let non_model_resp = tokio::time::timeout(
        Duration::from_secs(5),
        app.clone().oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/role-profiles/profile-default-reviewer")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "name": "Fast Reviewer",
                        "reasoning_effort": "high"
                    })
                    .to_string(),
                ))
                .expect("non-model update req"),
        ),
    )
    .await
    .expect("non-model role profile update must not block on startup probe")
    .expect("non-model update response");
    assert_eq!(non_model_resp.status(), StatusCode::OK);
    assert!(
        !probe_handle.is_finished() && !gate_file.exists(),
        "non-model update must complete while startup probe is still blocked"
    );
    let non_model_body: Value = serde_json::from_slice(
        &non_model_resp
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes(),
    )
    .expect("json");
    assert_eq!(non_model_body["name"], json!("Fast Reviewer"));
    assert_eq!(non_model_body["reasoning_effort"], json!("high"));

    // 2. Updating `model_id` to an ACP model MUST await initial probing and resolve cleanly.
    let gate_for_release = gate_file.clone();
    let releaser = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        fs::write(&gate_for_release, "go").expect("write gate file");
    });

    let model_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/role-profiles/profile-default-reviewer")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model_id": "gemini-2.5-pro"
                    })
                    .to_string(),
                ))
                .expect("model update req"),
        )
        .await
        .expect("model update response");
    let model_status = model_resp.status();
    let model_body: Value = serde_json::from_slice(
        &model_resp
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes(),
    )
    .expect("json");
    assert_eq!(
        model_status,
        StatusCode::OK,
        "ACP model update should succeed after awaiting initial probe: {model_body}"
    );
    assert_eq!(model_body["model_id"], json!("gemini-2.5-pro"));
    assert_eq!(model_body["name"], json!("Fast Reviewer"));

    releaser.await.expect("releaser join");
    probe_handle.await.expect("probe join");
    registry.shutdown_all().await;
}

#[tokio::test]
async fn conversation_models_and_role_profiles_unify_acp_collision_ids_with_native_db_models() {
    let fixture = setup_reviewer_routing_fixture().await;

    // Create a Native provider and two DB models whose upstream `modelId` values collide with
    // discovered Codex (`gpt-4.1`) and Agy (`gemini-2.5-pro`) ACP models.
    let (status, provider) = authed_request(
        &fixture.app,
        "POST",
        "/api/model-providers",
        &fixture.cookie,
        Some(json!({
            "name": "CollisionNativeProvider",
            "baseUrl": "https://api.example.com/v1",
            "wireApi": "responses",
            "isEnabled": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{provider}");
    let provider_id = provider["id"].as_str().expect("provider id").to_string();

    let (status, native_codex_collision) = authed_request(
        &fixture.app,
        "POST",
        "/api/model-configs",
        &fixture.cookie,
        Some(json!({
            "modelId": "gpt-4.1",
            "displayName": "GPT-4.1 Native DB",
            "provider": "CollisionNativeProvider",
            "providerId": provider_id,
            "isEnabled": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{native_codex_collision}");
    let native_gpt41_id = native_codex_collision["id"]
        .as_str()
        .expect("native gpt-4.1 id")
        .to_string();
    assert!(native_gpt41_id.starts_with("model-"));

    let (status, native_agy_collision) = authed_request(
        &fixture.app,
        "POST",
        "/api/model-configs",
        &fixture.cookie,
        Some(json!({
            "modelId": "gemini-2.5-pro",
            "displayName": "Gemini 2.5 Pro Native DB",
            "provider": "CollisionNativeProvider",
            "providerId": provider_id,
            "isEnabled": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{native_agy_collision}");
    let native_gemini_id = native_agy_collision["id"]
        .as_str()
        .expect("native gemini id")
        .to_string();
    assert!(native_gemini_id.starts_with("model-"));

    // Enable both colliding Native models in the conversation service.
    let (status, _) = authed_request(
        &fixture.app,
        "PUT",
        "/api/model-services/conversation",
        &fixture.cookie,
        Some(json!({
            "modelIds": [native_gpt41_id, native_gemini_id],
            "defaultModelId": native_gpt41_id
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // 1. GET /api/models MUST emit distinct, unambiguous IDs for Native DB vs Codex/Agy ACP.
    let (status, models_body) =
        authed_request(&fixture.app, "GET", "/api/models", &fixture.cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{models_body}");
    let models = models_body.as_array().expect("models array");

    let native_gpt41 = models
        .iter()
        .find(|m| m["id"] == native_gpt41_id)
        .expect("native gpt-4.1 entry");
    assert_eq!(native_gpt41["modelId"], json!("gpt-4.1"));
    assert_eq!(
        native_gpt41["configJson"]["runtime"],
        json!(NATIVE_AGENT_ID)
    );

    let codex_gpt41 = models
        .iter()
        .find(|m| m["provider"] == "codex" && m["modelId"] == "gpt-4.1")
        .expect("codex gpt-4.1 entry");
    assert_eq!(
        codex_gpt41["id"],
        json!("codex:gpt-4.1"),
        "GET /api/models must prefix colliding Codex ACP model ID: {codex_gpt41}"
    );

    let native_gemini = models
        .iter()
        .find(|m| m["id"] == native_gemini_id)
        .expect("native gemini entry");
    assert_eq!(native_gemini["modelId"], json!("gemini-2.5-pro"));
    assert_eq!(
        native_gemini["configJson"]["runtime"],
        json!(NATIVE_AGENT_ID)
    );

    let agy_gemini = models
        .iter()
        .find(|m| m["provider"] == "antigravity" && m["modelId"] == "gemini-2.5-pro")
        .expect("agy gemini entry");
    assert_eq!(
        agy_gemini["id"],
        json!("agy:gemini-2.5-pro"),
        "GET /api/models must prefix colliding Agy ACP model ID: {agy_gemini}"
    );

    // Non-colliding ACP model stays unprefixed.
    let codex_primary = models
        .iter()
        .find(|m| m["provider"] == "codex" && m["modelId"] == "gpt-5.3-codex")
        .expect("non-colliding codex model");
    assert_eq!(codex_primary["id"], json!("gpt-5.3-codex"));

    // 2. Saving each ACP model identifier returned by GET /api/models via PUT /api/role-profiles/:id
    //    MUST persist the ACP model ID rather than resolving to the colliding Native DB model_configs.id.
    let codex_selected_id = codex_gpt41["id"].as_str().expect("codex id");
    let (status, updated_codex) = authed_request(
        &fixture.app,
        "PUT",
        "/api/role-profiles/profile-default-reviewer",
        &fixture.cookie,
        Some(json!({ "model_id": codex_selected_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated_codex}");
    assert_eq!(updated_codex["model_id"], json!("codex:gpt-4.1"));
    assert_ne!(updated_codex["model_id"], json!(native_gpt41_id));

    let agy_selected_id = agy_gemini["id"].as_str().expect("agy id");
    let (status, updated_agy) = authed_request(
        &fixture.app,
        "PUT",
        "/api/role-profiles/profile-default-reviewer",
        &fixture.cookie,
        Some(json!({ "model_id": agy_selected_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated_agy}");
    assert_eq!(updated_agy["model_id"], json!("agy:gemini-2.5-pro"));
    assert_ne!(updated_agy["model_id"], json!(native_gemini_id));

    // 3. Selecting the Native DB model's ID still resolves cleanly to the Native DB model.
    let (status, updated_native) = authed_request(
        &fixture.app,
        "PUT",
        "/api/role-profiles/profile-default-reviewer",
        &fixture.cookie,
        Some(json!({ "model_id": native_gpt41_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated_native}");
    assert_eq!(updated_native["model_id"], json!(native_gpt41_id));

    // 4. When two Native DB models share `gpt-4.1`, bare `gpt-4.1` is rejected as ambiguous
    //    rather than silently binding to Codex, while `codex:gpt-4.1` resolves unambiguously.
    let (status, provider_two) = authed_request(
        &fixture.app,
        "POST",
        "/api/model-providers",
        &fixture.cookie,
        Some(json!({
            "name": "SecondNativeProvider",
            "baseUrl": "https://api2.example.com/v1",
            "wireApi": "responses",
            "isEnabled": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{provider_two}");
    let provider_two_id = provider_two["id"]
        .as_str()
        .expect("provider 2 id")
        .to_string();
    let (status, native_gpt41_second) = authed_request(
        &fixture.app,
        "POST",
        "/api/model-configs",
        &fixture.cookie,
        Some(json!({
            "modelId": "gpt-4.1",
            "displayName": "GPT-4.1 Native DB #2",
            "provider": "SecondNativeProvider",
            "providerId": provider_two_id,
            "isEnabled": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{native_gpt41_second}");
    let native_gpt41_second_id = native_gpt41_second["id"]
        .as_str()
        .expect("second id")
        .to_string();
    let (status, _) = authed_request(
        &fixture.app,
        "PUT",
        "/api/model-services/conversation",
        &fixture.cookie,
        Some(json!({
            "modelIds": [native_gpt41_id, native_gpt41_second_id, native_gemini_id],
            "defaultModelId": native_gpt41_id
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, ambiguous_err) = authed_request(
        &fixture.app,
        "PUT",
        "/api/role-profiles/profile-default-reviewer",
        &fixture.cookie,
        Some(json!({ "model_id": "gpt-4.1" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "ambiguous bare model_id should fail instead of hijacking to ACP: {ambiguous_err}"
    );

    let (status, prefixed_codex_again) = authed_request(
        &fixture.app,
        "PUT",
        "/api/role-profiles/profile-default-reviewer",
        &fixture.cookie,
        Some(json!({ "model_id": "codex:gpt-4.1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{prefixed_codex_again}");
    assert_eq!(prefixed_codex_again["model_id"], json!("codex:gpt-4.1"));
}

#[tokio::test]
async fn actions_lane_runtime_and_model_switches_route_reviewer_to_exact_account_and_sync_role_settings()
 {
    use axum::routing::post;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let fixture = setup_reviewer_routing_fixture().await;
    let head_commit = init_git_repo_for_review(&fixture.workspace);

    // 1. Provision a mock Native CPA upstream + provider + model so Native Reviewer is executable.
    let native_hits = Arc::new(AtomicUsize::new(0));
    let hits_for_chat = Arc::clone(&native_hits);
    let hits_for_resp = Arc::clone(&native_hits);
    let verdict_json = r#"{"status":"REJECT","summary":"Native CPA reviewer reject","defects":[{"file":"README.md","line":1,"severity":"blocker","description":"native path verified"}]}"#;
    let sse_body = format!(
        "data: {{\"type\":\"response.content_part.added\",\"item_id\":\"msg-1\",\"output_index\":0,\"content_index\":0,\"part\":{{\"type\":\"output_text\",\"text\":\"\",\"annotations\":[]}}}}\n\n\
         data: {{\"type\":\"response.output_text.delta\",\"item_id\":\"msg-1\",\"output_index\":0,\"content_index\":0,\"delta\":{delta}}}\n\n\
         data: {{\"type\":\"response.content_part.done\",\"item_id\":\"msg-1\",\"output_index\":0,\"content_index\":0,\"part\":{{\"type\":\"output_text\",\"text\":{delta},\"annotations\":[]}}}}\n\n\
         data: {{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg-1\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{{\"type\":\"output_text\",\"text\":{delta},\"annotations\":[]}}]}}}}\n\n\
         data: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"resp-1\",\"status\":\"completed\",\"output\":[{{\"type\":\"message\",\"id\":\"msg-1\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{{\"type\":\"output_text\",\"text\":{delta},\"annotations\":[]}}]}}],\"usage\":{{\"input_tokens\":5,\"output_tokens\":5,\"total_tokens\":10}}}}}}\n\n",
        delta = serde_json::to_string(verdict_json).expect("json string")
    );
    let sse_arc = Arc::new(sse_body);
    let upstream_router = Router::new()
        .route(
            "/v1/responses",
            post(move || {
                let hits = Arc::clone(&hits_for_resp);
                let body = Arc::clone(&sse_arc);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        body.as_str().to_string(),
                    )
                }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move || {
                let hits = Arc::clone(&hits_for_chat);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({
                        "choices": [{
                            "message": { "role": "assistant", "content": verdict_json },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 5, "completion_tokens": 5, "total_tokens": 10 }
                    }))
                }
            }),
        );
    let cpa_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock cpa");
    let cpa_addr = cpa_listener.local_addr().expect("cpa addr");
    tokio::spawn(async move {
        let _ = axum::serve(cpa_listener, upstream_router).await;
    });

    let (status, cpa_provider) = authed_request(
        &fixture.app,
        "POST",
        "/api/model-providers",
        &fixture.cookie,
        Some(json!({
            "name": "CPA",
            "baseUrl": format!("http://{cpa_addr}/v1"),
            "apiKey": "cpa-secret-key",
            "wireApi": "responses"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cpa_provider}");
    let provider_id = cpa_provider["id"].as_str().expect("provider id");

    let (status, cpa_model) = authed_request(
        &fixture.app,
        "POST",
        "/api/model-configs",
        &fixture.cookie,
        Some(json!({
            "modelId": "gpt-5.6-luna",
            "displayName": "GPT-5.6 Luna",
            "provider": "cpa",
            "providerId": provider_id
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cpa_model}");
    let cpa_model_id = cpa_model["id"].as_str().expect("cpa model id").to_string();

    let (status, _) = authed_request(
        &fixture.app,
        "PUT",
        "/api/model-services/conversation",
        &fixture.cookie,
        Some(json!({ "modelIds": [cpa_model_id], "defaultModelId": cpa_model_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Configure Reviewer initially to Native CPA (reproducing the pre-#773 stale Native setup).
    let (status, initial_profile) = authed_request(
        &fixture.app,
        "PUT",
        "/api/role-profiles/profile-default-reviewer",
        &fixture.cookie,
        Some(json!({ "model_id": cpa_model_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{initial_profile}");
    assert_eq!(initial_profile["agent_id"], json!(NATIVE_AGENT_ID));

    // 2. Add & authenticate an isolated Antigravity account (`agy:<acct_id>`) alongside host-default `agy`.
    let (status, created_acct) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts",
        &fixture.cookie,
        Some(json!({ "label": "Work 519", "authMethod": "oauth-personal" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created_acct}");
    let account_id = created_acct["id"].as_str().expect("account id").to_string();
    let isolated_agent_id = created_acct["agentId"]
        .as_str()
        .expect("isolated agent id")
        .to_string();
    assert_eq!(isolated_agent_id, format!("agy:{account_id}"));

    let (status, _) = authed_request(
        &fixture.app,
        "POST",
        &format!("/api/runtimes/agy/accounts/{account_id}/login/start"),
        &fixture.cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, completed_acct) = authed_request(
        &fixture.app,
        "POST",
        &format!("/api/runtimes/agy/accounts/{account_id}/login/complete"),
        &fixture.cookie,
        Some(json!({ "code": "ok-code" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{completed_acct}");
    assert_eq!(completed_acct["ready"], json!(true));

    // 3. Start HTTP/WS server and connect an Actions lane WS + Acopilot lane WS.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ws");
    let addr = listener.local_addr().expect("ws addr");
    let app_for_server = fixture.app.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app_for_server).await;
    });

    let connect_lane = |chat_session_id: &str| {
        let ws_url = format!("ws://{addr}/ws?session=proj-773&chat_session_id={chat_session_id}");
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
                format!("ads-session.proj-773, ads-chat.{chat_session_id}"),
            )
            .header(header::COOKIE, &fixture.cookie)
            .header(header::ORIGIN, "http://localhost")
            .body(())
            .expect("ws req");
        connect_async(req)
    };

    // Simulate a pre-#773 upgraded DB: Reviewer has a configured Native model with no saved
    // `role_profile_agent` yet, while stale `web_lane_agent` points at `agy:<account_id>`.
    // Connecting the Actions lane must resolve cleanly to Native (matching Settings and
    // ReviewQueue) rather than sending a split-brain `agy:<id>` + Native model welcome frame.
    {
        let conn = fixture.db.connect().expect("db conn");
        ads_state::save_role_profile_agent(&conn, "profile-default-reviewer", None, 1)
            .expect("clear role_profile_agent");
    }
    fixture
        .registry
        .save_lane_agent("user-1::proj-773::main", &isolated_agent_id)
        .expect("seed stale web_lane_agent");

    let (mut actions_ws, _) = connect_lane("main").await.expect("actions ws");
    let actions_welcome = recv_frame_of_type(&mut actions_ws, "welcome").await;
    assert_eq!(actions_welcome["activeAgentId"], json!(NATIVE_AGENT_ID));
    assert_eq!(actions_welcome["effectiveModel"], json!(cpa_model_id));
    assert_eq!(actions_welcome["authoritative"], json!(true));
    let _ = recv_frame_of_type(&mut actions_ws, "agents").await;

    let (mut acopilot_ws, _) = connect_lane("acopilot").await.expect("acopilot ws");
    let acopilot_welcome = recv_frame_of_type(&mut acopilot_ws, "welcome").await;
    assert_eq!(acopilot_welcome["activeAgentId"], json!(NATIVE_AGENT_ID));
    let _ = recv_frame_of_type(&mut acopilot_ws, "agents").await;

    let runner = fixture.registry.reviewer_runner();

    // 4. Switch Actions lane runtime to specific `agy:<account_id>` via WS `set_agent`.
    actions_ws
        .send(Message::Text(
            json!({
                "type": "set_agent",
                "payload": { "agentId": isolated_agent_id }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send set_agent agy:<id>");
    let switched_agy = recv_frame_of_type(&mut actions_ws, "agents").await;
    assert_eq!(switched_agy["activeAgentId"], json!(isolated_agent_id));
    assert_eq!(switched_agy["effectiveModel"], json!("gemini-2.5-pro"));
    assert_eq!(switched_agy["authoritative"], json!(true));

    // Settings -> Roles -> Reviewer immediately reflects the exact `agy:<account_id>` & model.
    let (status, profiles) = authed_request(
        &fixture.app,
        "GET",
        "/api/role-profiles",
        &fixture.cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let reviewer_profile = profiles
        .as_array()
        .expect("profiles array")
        .iter()
        .find(|item| item["role"] == "reviewer")
        .expect("reviewer profile");
    assert_eq!(reviewer_profile["agent_id"], json!(isolated_agent_id));
    assert_eq!(reviewer_profile["model_id"], json!("gemini-2.5-pro"));

    let expected_profile_tag = ads_acp::resolve_agy_profile_dir(&fixture.state_dir, &account_id)
        .file_name()
        .expect("isolated profile dir name")
        .to_string_lossy()
        .to_string();
    assert_ne!(expected_profile_tag, "host-default");

    // Next ReviewQueue / ReviewerRunner job executes on THAT EXACT isolated `agy:<account_id>` profile!
    let agy_verdict = runner(make_reviewer_request(
        &fixture.workspace,
        &head_commit,
        "job-773-agy-account",
    ))
    .await
    .expect("isolated agy account reviewer must succeed");
    assert_eq!(agy_verdict.status, ads_reviewer::ReviewVerdictStatus::Pass);
    assert!(
        agy_verdict
            .summary
            .contains(&format!("profile={expected_profile_tag}")),
        "expected isolated profile '{expected_profile_tag}', got: {}",
        agy_verdict.summary
    );
    assert!(
        agy_verdict.summary.contains("model=gemini-2.5-pro"),
        "expected model=gemini-2.5-pro, got: {}",
        agy_verdict.summary
    );
    assert_eq!(native_hits.load(Ordering::SeqCst), 0);

    // 5. Switch model & reasoning effort via Actions lane WS `model_override`.
    actions_ws
        .send(Message::Text(
            json!({
                "type": "model_override",
                "client_message_id": "cm-773-override",
                "payload": {
                    "model": "gemini-2.5-flash",
                    "model_reasoning_effort": "low"
                }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send model_override");
    let override_res = recv_frame_of_type(&mut actions_ws, "result").await;
    assert_eq!(override_res["ok"], json!(true));
    assert_eq!(override_res["kind"], json!("model_override"));
    assert_eq!(override_res["model"], json!("gemini-2.5-flash"));
    assert_eq!(override_res["model_reasoning_effort"], json!("low"));
    assert_eq!(override_res["activeAgentId"], json!(isolated_agent_id));
    assert_eq!(override_res["authoritative"], json!(true));

    let flash_verdict = runner(make_reviewer_request(
        &fixture.workspace,
        &head_commit,
        "job-773-agy-flash",
    ))
    .await
    .expect("flash reviewer must succeed");
    assert!(
        flash_verdict
            .summary
            .contains(&format!("profile={expected_profile_tag}")),
        "expected isolated profile '{expected_profile_tag}', got: {}",
        flash_verdict.summary
    );
    assert!(
        flash_verdict
            .summary
            .contains("model=gemini-2.5-flash, thought=low"),
        "expected flash+low, got: {}",
        flash_verdict.summary
    );

    // 6. Switch Actions lane to `codex` -> Reviewer executes on Codex ACP.
    actions_ws
        .send(Message::Text(
            json!({ "type": "set_agent", "payload": { "agentId": CODEX_AGENT_ID } })
                .to_string()
                .into(),
        ))
        .await
        .expect("send set_agent codex");
    let switched_codex = recv_frame_of_type(&mut actions_ws, "agents").await;
    assert_eq!(switched_codex["activeAgentId"], json!(CODEX_AGENT_ID));
    assert_eq!(switched_codex["effectiveModel"], json!("gpt-5.3-codex"));

    let codex_verdict = runner(make_reviewer_request(
        &fixture.workspace,
        &head_commit,
        "job-773-codex",
    ))
    .await
    .expect("codex reviewer must succeed");
    assert_eq!(
        codex_verdict.status,
        ads_reviewer::ReviewVerdictStatus::Pass
    );
    assert!(codex_verdict.summary.contains("Mock Codex reviewer pass"));
    assert_eq!(native_hits.load(Ordering::SeqCst), 0);

    // 7. Switch Actions lane to `native` -> Reviewer executes on Native CPA.
    actions_ws
        .send(Message::Text(
            json!({ "type": "set_agent", "payload": { "agentId": NATIVE_AGENT_ID } })
                .to_string()
                .into(),
        ))
        .await
        .expect("send set_agent native");
    let switched_native = recv_frame_of_type(&mut actions_ws, "agents").await;
    assert_eq!(switched_native["activeAgentId"], json!(NATIVE_AGENT_ID));
    assert_eq!(switched_native["effectiveModel"], json!(cpa_model_id));

    let native_verdict = runner(make_reviewer_request(
        &fixture.workspace,
        &head_commit,
        "job-773-native",
    ))
    .await
    .expect("native reviewer must succeed");
    assert_eq!(
        native_verdict.status,
        ads_reviewer::ReviewVerdictStatus::Reject
    );
    assert!(
        native_verdict
            .summary
            .contains("Native CPA reviewer reject")
    );
    assert_eq!(native_hits.load(Ordering::SeqCst), 1);

    // 8. Updating Settings -> Roles -> Reviewer pushes an authoritative update to the connected
    //    Actions lane WS without touching the Acopilot lane.
    let (status, updated_via_settings) = authed_request(
        &fixture.app,
        "PUT",
        "/api/role-profiles/profile-default-reviewer",
        &fixture.cookie,
        Some(json!({
            "agent_id": isolated_agent_id,
            "model_id": "gemini-2.5-flash",
            "reasoning_effort": "medium"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated_via_settings}");
    assert_eq!(updated_via_settings["agent_id"], json!(isolated_agent_id));
    assert_eq!(updated_via_settings["model_id"], json!("gemini-2.5-flash"));
    assert_eq!(updated_via_settings["reasoning_effort"], json!("medium"));

    let pushed_sync = recv_frame_of_type(&mut actions_ws, "agents").await;
    assert_eq!(pushed_sync["activeAgentId"], json!(isolated_agent_id));
    assert_eq!(pushed_sync["effectiveModel"], json!("gemini-2.5-flash"));
    assert_eq!(
        pushed_sync["effectiveModelReasoningEffort"],
        json!("medium")
    );
    assert_eq!(pushed_sync["authoritative"], json!(true));

    // Reconnecting the Actions lane WS boots directly with the synced Reviewer config.
    let (mut actions_ws2, _) = connect_lane("main").await.expect("actions ws2");
    let welcome2 = recv_frame_of_type(&mut actions_ws2, "welcome").await;
    assert_eq!(welcome2["activeAgentId"], json!(isolated_agent_id));
    assert_eq!(welcome2["effectiveModel"], json!("gemini-2.5-flash"));
    assert_eq!(welcome2["effectiveModelReasoningEffort"], json!("medium"));
    assert_eq!(welcome2["authoritative"], json!(true));

    // Acopilot lane remains independent (still Native).
    assert_eq!(
        fixture.registry.resolve_active_agent_for_namespace(
            ads_state::WEB_ACOPILOT_NAMESPACE,
            "user-1::proj-773::acopilot"
        ),
        NATIVE_AGENT_ID
    );

    // 9. Logging out the selected isolated account fails explicitly instead of silently falling
    //    back to host-default `agy` or Native CPA.
    let (status, _) = authed_request(
        &fixture.app,
        "POST",
        &format!("/api/runtimes/agy/accounts/{account_id}/logout"),
        &fixture.cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let err = runner(make_reviewer_request(
        &fixture.workspace,
        &head_commit,
        "job-773-logged-out-account",
    ))
    .await
    .expect_err("logged-out explicit agy:<account_id> must not silently fall back");
    assert!(
        !err.to_string().is_empty(),
        "expected descriptive error for logged-out account"
    );
    assert_eq!(native_hits.load(Ordering::SeqCst), 1);

    // While the explicit `agy:<account_id>` is logged out, `resolve_effective_reviewer_state`
    // and newly connected Actions lanes must not silently substitute host-default `agy`.
    {
        let conn = fixture.db.connect().expect("db conn");
        let (eff_agent, eff_model, eff_effort) =
            fixture.registry.resolve_effective_reviewer_state(&conn);
        assert_ne!(eff_agent, AGY_DEFAULT_AGENT_ID);
        assert!(
            eff_model.is_none(),
            "unexpected fallback model: {eff_model:?}"
        );
        assert!(
            eff_effort.is_none(),
            "unexpected fallback effort: {eff_effort:?}"
        );
    }
    let (mut actions_ws3, _) = connect_lane("main").await.expect("actions ws3");
    let welcome3 = recv_frame_of_type(&mut actions_ws3, "welcome").await;
    assert_eq!(welcome3["activeAgentId"], json!(NATIVE_AGENT_ID));
    assert!(welcome3.get("effectiveModel").is_none());
    let _ = recv_frame_of_type(&mut actions_ws3, "agents").await;

    // 10. Once the explicit `agy:<account_id>` becomes ready again (mirroring startup probe
    //     completion or re-login), `broadcast_agents_snapshot` automatically pushes an
    //     authoritative sync frame to connected Actions lanes.
    let (status, _) = authed_request(
        &fixture.app,
        "POST",
        &format!("/api/runtimes/agy/accounts/{account_id}/login/start"),
        &fixture.cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, relogged_acct) = authed_request(
        &fixture.app,
        "POST",
        &format!("/api/runtimes/agy/accounts/{account_id}/login/complete"),
        &fixture.cookie,
        Some(json!({ "code": "ok-code" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{relogged_acct}");
    assert_eq!(relogged_acct["ready"], json!(true));

    let synced_after_ready = recv_frame_of_type(&mut actions_ws3, "agents").await;
    assert_eq!(
        synced_after_ready["activeAgentId"],
        json!(isolated_agent_id)
    );
    assert_eq!(
        synced_after_ready["effectiveModel"],
        json!("gemini-2.5-flash")
    );
    assert_eq!(
        synced_after_ready["effectiveModelReasoningEffort"],
        json!("medium")
    );
    assert_eq!(synced_after_ready["authoritative"], json!(true));

    drop(actions_ws);
    drop(actions_ws2);
    drop(actions_ws3);
    drop(acopilot_ws);
    server.abort();
}

#[tokio::test]
async fn acopilot_role_profile_supports_runtime_first_selection_and_lane_defaults() {
    let fixture = setup_reviewer_routing_fixture().await;

    // 1. Provision a Native provider + conversation model so `native` has an enabled catalog entry.
    let (status, provider) = authed_request(
        &fixture.app,
        "POST",
        "/api/model-providers",
        &fixture.cookie,
        Some(json!({
            "name": "NativeProvider",
            "baseUrl": "https://api.native.invalid/v1",
            "apiKey": "native-key",
            "wireApi": "responses"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{provider}");
    let provider_id = provider["id"].as_str().expect("provider id");

    let (status, native_model) = authed_request(
        &fixture.app,
        "POST",
        "/api/model-configs",
        &fixture.cookie,
        Some(json!({
            "modelId": "gpt-5.6-luna",
            "displayName": "GPT-5.6 Luna",
            "provider": "native",
            "providerId": provider_id
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{native_model}");
    let native_model_id = native_model["id"]
        .as_str()
        .expect("native model id")
        .to_string();

    let (status, _) = authed_request(
        &fixture.app,
        "PUT",
        "/api/model-services/conversation",
        &fixture.cookie,
        Some(json!({ "modelIds": [native_model_id], "defaultModelId": native_model_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // 2. Add & authenticate an isolated Antigravity account (`agy:<account_id>`).
    let (status, created_acct) = authed_request(
        &fixture.app,
        "POST",
        "/api/runtimes/agy/accounts",
        &fixture.cookie,
        Some(json!({ "label": "Acopilot 778", "authMethod": "oauth-personal" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created_acct}");
    let account_id = created_acct["id"].as_str().expect("account id").to_string();
    let isolated_agent_id = created_acct["agentId"]
        .as_str()
        .expect("isolated agent id")
        .to_string();
    let (status, _) = authed_request(
        &fixture.app,
        "POST",
        &format!("/api/runtimes/agy/accounts/{account_id}/login/start"),
        &fixture.cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, completed_acct) = authed_request(
        &fixture.app,
        "POST",
        &format!("/api/runtimes/agy/accounts/{account_id}/login/complete"),
        &fixture.cookie,
        Some(json!({ "code": "ok-code" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{completed_acct}");
    assert_eq!(completed_acct["ready"], json!(true));

    // 3. `GET /api/role-profiles` hydrates effective `agent_id` for Acopilot as well as Reviewer.
    let (status, profiles) = authed_request(
        &fixture.app,
        "GET",
        "/api/role-profiles",
        &fixture.cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{profiles}");
    let acopilot_initial = profiles
        .as_array()
        .expect("profiles array")
        .iter()
        .find(|p| p["role"] == json!("acopilot"))
        .expect("acopilot profile");
    assert_eq!(acopilot_initial["agent_id"], json!(NATIVE_AGENT_ID));

    // 4. Runtime-first switching on Acopilot reconciles `model_id` across `agy:<id>`, `codex`, `native`,
    //    rejects incompatible `(agent_id, model_id)` pairs, and infers `agent_id` on model-only patches.
    let (status, switched_agy) = authed_request(
        &fixture.app,
        "PUT",
        "/api/role-profiles/profile-default-acopilot",
        &fixture.cookie,
        Some(json!({ "agent_id": isolated_agent_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{switched_agy}");
    assert_eq!(switched_agy["agent_id"], json!(isolated_agent_id));
    assert_eq!(switched_agy["model_id"], json!("gemini-2.5-pro"));

    let (status, bad_pair) = authed_request(
        &fixture.app,
        "PUT",
        "/api/role-profiles/profile-default-acopilot",
        &fixture.cookie,
        Some(json!({ "agent_id": isolated_agent_id, "model_id": native_model_id })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad_pair}");

    let (status, switched_codex) = authed_request(
        &fixture.app,
        "PUT",
        "/api/role-profiles/profile-default-acopilot",
        &fixture.cookie,
        Some(json!({ "agent_id": CODEX_AGENT_ID })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{switched_codex}");
    assert_eq!(switched_codex["agent_id"], json!(CODEX_AGENT_ID));
    assert_eq!(switched_codex["model_id"], json!("gpt-5.3-codex"));

    let (status, inferred_native) = authed_request(
        &fixture.app,
        "PUT",
        "/api/role-profiles/profile-default-acopilot",
        &fixture.cookie,
        Some(json!({ "model_id": native_model_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{inferred_native}");
    assert_eq!(inferred_native["agent_id"], json!(NATIVE_AGENT_ID));
    assert_eq!(inferred_native["model_id"], json!(native_model_id));

    // Set Acopilot to the isolated Antigravity account with `gemini-2.5-flash` + `medium`.
    let (status, configured_acopilot) = authed_request(
        &fixture.app,
        "PUT",
        "/api/role-profiles/profile-default-acopilot",
        &fixture.cookie,
        Some(json!({
            "agent_id": isolated_agent_id,
            "model_id": "gemini-2.5-flash",
            "reasoning_effort": "medium"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{configured_acopilot}");
    assert_eq!(configured_acopilot["agent_id"], json!(isolated_agent_id));
    assert_eq!(configured_acopilot["model_id"], json!("gemini-2.5-flash"));
    assert_eq!(configured_acopilot["reasoning_effort"], json!("medium"));

    // 5. Start WS server: uncustomized Acopilot lanes receive `ROLE_ACOPILOT`'s runtime + ACP model + effort,
    //    while Reviewer/Actions stays isolated on Native.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ws");
    let addr = listener.local_addr().expect("ws addr");
    let app_for_server = fixture.app.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app_for_server).await;
    });

    let connect_project_lane = |project_id: &str, chat_session_id: &str| {
        let ws_url =
            format!("ws://{addr}/ws?session={project_id}&chat_session_id={chat_session_id}");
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
                format!("ads-session.{project_id}, ads-chat.{chat_session_id}"),
            )
            .header(header::COOKIE, &fixture.cookie)
            .header(header::ORIGIN, "http://localhost")
            .body(())
            .expect("ws req");
        connect_async(req)
    };

    let (mut actions_ws, _) = connect_project_lane("proj-778-a", "main")
        .await
        .expect("actions ws");
    let actions_welcome = recv_frame_of_type(&mut actions_ws, "welcome").await;
    assert_eq!(actions_welcome["activeAgentId"], json!(NATIVE_AGENT_ID));
    let _ = recv_frame_of_type(&mut actions_ws, "agents").await;

    let (mut acopilot_a, _) = connect_project_lane("proj-778-a", "acopilot")
        .await
        .expect("acopilot a ws");
    let welcome_a = recv_frame_of_type(&mut acopilot_a, "welcome").await;
    assert_eq!(welcome_a["activeAgentId"], json!(isolated_agent_id));
    assert_eq!(welcome_a["effectiveModel"], json!("gemini-2.5-flash"));
    assert_eq!(welcome_a["effectiveModelReasoningEffort"], json!("medium"));
    assert_ne!(welcome_a.get("authoritative"), Some(&json!(true)));
    let _ = recv_frame_of_type(&mut acopilot_a, "agents").await;

    // 6. Per-project Acopilot override via `set_agent` stays scoped to `proj-778-a` and is preserved
    //    on reconnect, while uncustomized `proj-778-b` still inherits `ROLE_ACOPILOT`.
    acopilot_a
        .send(Message::Text(
            json!({
                "type": "set_agent",
                "payload": { "agentId": CODEX_AGENT_ID }
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("set_agent codex");
    let switched_lane = recv_frame_of_type(&mut acopilot_a, "agents").await;
    assert_eq!(switched_lane["activeAgentId"], json!(CODEX_AGENT_ID));

    let (mut acopilot_a_reconnected, _) = connect_project_lane("proj-778-a", "acopilot")
        .await
        .expect("acopilot a reconnect");
    let welcome_a2 = recv_frame_of_type(&mut acopilot_a_reconnected, "welcome").await;
    assert_eq!(welcome_a2["activeAgentId"], json!(CODEX_AGENT_ID));
    assert_eq!(welcome_a2["effectiveModel"], json!("gpt-5.3-codex"));
    assert_ne!(welcome_a2["effectiveModel"], json!("gemini-2.5-flash"));

    let (mut acopilot_b, _) = connect_project_lane("proj-778-b", "acopilot")
        .await
        .expect("acopilot b ws");
    let welcome_b = recv_frame_of_type(&mut acopilot_b, "welcome").await;
    assert_eq!(welcome_b["activeAgentId"], json!(isolated_agent_id));
    assert_eq!(welcome_b["effectiveModel"], json!("gemini-2.5-flash"));
    assert_eq!(welcome_b["effectiveModelReasoningEffort"], json!("medium"));

    // 7. Updating `ROLE_ACOPILOT` does not overwrite `ROLE_REVIEWER` or push Reviewer sync frames.
    let (status, profiles_after) = authed_request(
        &fixture.app,
        "GET",
        "/api/role-profiles",
        &fixture.cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{profiles_after}");
    let reviewer_after = profiles_after
        .as_array()
        .expect("profiles array")
        .iter()
        .find(|p| p["role"] == json!("reviewer"))
        .expect("reviewer profile");
    assert_eq!(reviewer_after["agent_id"], json!(NATIVE_AGENT_ID));

    // 8. Logging out the explicit `agy:<account_id>` configured on `ROLE_ACOPILOT` does NOT silently
    //    substitute host-default `agy` on uncustomized Acopilot lanes.
    let (status, _) = authed_request(
        &fixture.app,
        "POST",
        &format!("/api/runtimes/agy/accounts/{account_id}/logout"),
        &fixture.cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (mut acopilot_b_logged_out, _) = connect_project_lane("proj-778-b", "acopilot")
        .await
        .expect("acopilot b logged out");
    let welcome_b_out = recv_frame_of_type(&mut acopilot_b_logged_out, "welcome").await;
    assert_eq!(welcome_b_out["activeAgentId"], json!(NATIVE_AGENT_ID));
    assert_ne!(welcome_b_out["activeAgentId"], json!(AGY_DEFAULT_AGENT_ID));
    assert!(welcome_b_out.get("effectiveModel").is_none());

    drop(actions_ws);
    drop(acopilot_a);
    drop(acopilot_a_reconnected);
    drop(acopilot_b);
    drop(acopilot_b_logged_out);
    server.abort();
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
fn write_mock_agy_usage_script(
    dir: &Path,
    isolated_root: &Path,
    usage_counter: &Path,
    usage_mode: &Path,
) -> PathBuf {
    let script_path = dir.join("mock-agy-usage.py");
    let isolated_root_escaped = isolated_root.to_string_lossy().replace('\\', "\\\\");
    let counter_escaped = usage_counter.to_string_lossy().replace('\\', "\\\\");
    let mode_escaped = usage_mode.to_string_lossy().replace('\\', "\\\\");
    let script = format!(
        r#"#!/usr/bin/env python3
import json, os, sys

ISOLATED_ROOT = "{isolated_root_escaped}"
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
    pct_5h = 0.6331 if mode == "ok" else 0.4211
    pct_weekly = 0.8612 if mode == "ok" else 0.7501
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
                                "reset_time": "2026-11-30T03:58:31Z"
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
            acp_dir = os.path.join(home, "antigravity-acp")
            os.makedirs(acp_dir, exist_ok=True)
            with open(os.path.join(acp_dir, "antigravity-oauth-token"), "w") as fh:
                json.dump({{"token": "tok", "auth_method": "oauth-personal", "id_token_email": "iso@example.com"}}, fh)
        sys.exit(0)
    sys.exit(1)

def is_authenticated():
    if os.environ.get("GEMINI_API_KEY", "").strip():
        return True
    home = os.environ.get("GEMINI_HOME", "").strip()
    if not home or not home.startswith(ISOLATED_ROOT):
        return True
    acp_dir = os.path.join(home, "antigravity-acp")
    return os.path.exists(os.path.join(acp_dir, "antigravity-oauth-token"))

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
async fn agy_usage_quota_routes_are_on_demand_cached_isolated_and_invalidated_on_logout_and_delete()
{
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
    let mock_agy = write_mock_agy_usage_script(
        dir.path(),
        &state_dir.join("providers").join("agy"),
        &usage_counter,
        &usage_mode,
    );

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

    // 2. Create an isolated OAuth account and an API-key account.
    let (status, iso_acct) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts",
        &cookie,
        Some(json!({ "id": "work", "authMethod": "oauth-personal" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(iso_acct["usageQuotaSupported"], json!(false));
    assert!(iso_acct["usageQuotaUnsupportedReason"].as_str().is_some());

    let (status, key_acct) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts",
        &cookie,
        Some(json!({ "id": "apikey", "authMethod": "gemini-api-key", "apiKey": "fake-key" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(key_acct["usageQuotaSupported"], json!(false));

    // 3. Query active usage with isolated activeAgentId MUST fail with 400 and NEVER invoke CLI.
    let (status, iso_err) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/usage",
        &cookie,
        Some(json!({ "activeAgentId": "agy:work" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        iso_err["error"]
            .as_str()
            .unwrap_or_default()
            .contains("Host-default"),
        "expected explicit host-default limitation message, got {iso_err}"
    );
    let (status, _) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/work/usage",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, key_err) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/apikey/usage",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        key_err["error"]
            .as_str()
            .unwrap_or_default()
            .contains("API-key")
    );
    assert_eq!(
        read_usage_calls(),
        0,
        "unsupported isolated/API-key usage queries must never invoke agy /usage"
    );

    // 4. Query active usage when active runtime is `native` falls back to host-default `agy`.
    let (status, updated) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/usage",
        &cookie,
        Some(json!({ "activeAgentId": "native" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(read_usage_calls(), 1);
    assert_eq!(updated["id"], json!("default"));
    assert_eq!(updated["usageQuotaSupported"], json!(true));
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
    assert!(updated["usageQuota"]["queriedAt"].as_i64().is_some());
    let serialized = updated.to_string();
    assert!(!serialized.contains("input_tokens"));
    assert!(!serialized.contains("output_tokens"));

    // 5. Empty body on /api/runtimes/agy/usage and explicit /accounts/default/usage also work.
    fs::write(&usage_mode, "updated").expect("set updated mode");
    let (status, refreshed) = authed_request(
        &app,
        "POST",
        "/api/runtimes/agy/accounts/default/usage",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(read_usage_calls(), 2);
    assert_eq!(
        refreshed["usageQuota"]["groups"][0]["buckets"][0]["remainingPercent"],
        json!(42)
    );
    assert_eq!(
        refreshed["usageQuota"]["groups"][0]["buckets"][1]["remainingPercent"],
        json!(75)
    );

    // 6. Fresh RuntimeRegistry reload returns cached quota from kv_state immediately without re-running CLI.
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
    let default_after_restart = accounts_after_restart
        .as_array()
        .expect("accounts array")
        .iter()
        .find(|entry| entry["id"] == json!("default"))
        .expect("default account");
    assert_eq!(
        default_after_restart["usageQuota"]["groups"][0]["buckets"][0]["remainingPercent"],
        json!(42)
    );
    assert_eq!(
        default_after_restart["usageQuota"]["groups"][0]["buckets"][1]["remainingPercent"],
        json!(75)
    );

    // 7. Logout and Delete clear any cached quota entry for that account in StateDb kv_state.
    let seed_quota_in_db = |account_id: &str| {
        let conn = db.connect().expect("conn");
        conn.execute(
            "INSERT INTO kv_state (namespace, key, value, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(namespace, key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            rusqlite::params![
                AGY_USAGE_QUOTA_NAMESPACE,
                account_id,
                json!({
                    "groups": [{
                        "name": "Gemini Models",
                        "buckets": [{
                            "id": "gemini-5h",
                            "name": "Five Hour Limit Remaining",
                            "window": "5h",
                            "remainingFraction": 0.5,
                            "remainingPercent": 50
                        }]
                    }],
                    "queriedAt": 1_795_900_000_000i64
                })
                .to_string(),
                1_795_900_000_000i64
            ],
        )
        .expect("seed kv_state quota");
    };
    let count_quota_rows = |account_id: &str| -> i64 {
        let conn = db.connect().expect("conn");
        conn.query_row(
            "SELECT COUNT(*) FROM kv_state WHERE namespace = ?1 AND key = ?2",
            rusqlite::params![AGY_USAGE_QUOTA_NAMESPACE, account_id],
            |row| row.get(0),
        )
        .expect("count quota rows")
    };

    seed_quota_in_db("work");
    assert_eq!(count_quota_rows("work"), 1);
    let (status, logged_out) = authed_request(
        &restarted_app,
        "POST",
        "/api/runtimes/agy/accounts/work/logout",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(logged_out.get("usageQuota").is_none());
    assert_eq!(
        count_quota_rows("work"),
        0,
        "logout must delete cached quota row from kv_state"
    );

    seed_quota_in_db("work");
    assert_eq!(count_quota_rows("work"), 1);
    let (status, _) = authed_request(
        &restarted_app,
        "DELETE",
        "/api/runtimes/agy/accounts/work",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        count_quota_rows("work"),
        0,
        "delete must delete cached quota row from kv_state"
    );

    // 8. Non-ASCII multi-byte activeAgentId must not panic on UTF-8 char boundaries and falls back cleanly.
    let (status, utf8_fallback) = authed_request(
        &restarted_app,
        "POST",
        "/api/runtimes/agy/usage",
        &cookie,
        Some(json!({ "activeAgentId": "你好" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(utf8_fallback["id"], json!("default"));

    let (status, emoji_fallback) = authed_request(
        &restarted_app,
        "POST",
        "/api/runtimes/agy/usage",
        &cookie,
        Some(json!({ "activeAgentId": "a🔥" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(emoji_fallback["id"], json!("default"));

    // 9. When host-default CLI reports unauthenticated, query fails with 503 and clears stale cache.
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
    assert_eq!(
        count_quota_rows("default"),
        0,
        "unauthenticated host CLI must clear stale cached quota"
    );

    // 10. In-flight host-default /usage query across complete_agy_account_login must return 409 Conflict
    // and never resurrect stale pre-login quota in kv_state or memory.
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

    // Re-authenticate host-default while /usage is still running.
    let (status, completed_login) = authed_request(
        &restarted_app,
        "POST",
        "/api/runtimes/agy/accounts/default/login/complete",
        &cookie,
        Some(json!({ "code": "ok-code" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(completed_login.get("usageQuota").is_none());

    // Release the stale in-flight CLI and verify it is rejected with 409 Conflict without persisting.
    fs::write(&release_gate, "go\n").expect("release gate");
    let (inflight_status, _) = inflight.await.expect("join inflight usage");
    assert_eq!(
        inflight_status,
        StatusCode::CONFLICT,
        "stale in-flight /usage query across re-auth must fail with 409 Conflict"
    );
    assert_eq!(
        count_quota_rows("default"),
        0,
        "stale in-flight /usage query must not resurrect kv_state quota after re-auth"
    );
    let (status, post_reauth_accounts) = authed_request(
        &restarted_app,
        "GET",
        "/api/runtimes/agy/accounts",
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let post_reauth_default = post_reauth_accounts
        .as_array()
        .expect("accounts array")
        .iter()
        .find(|entry| entry["id"] == json!("default"))
        .expect("default account");
    assert!(
        post_reauth_default.get("usageQuota").is_none(),
        "stale in-flight /usage query must not overwrite in-memory usageQuota after re-auth"
    );

    registry.shutdown_all().await;
    restarted_registry.shutdown_all().await;
}
