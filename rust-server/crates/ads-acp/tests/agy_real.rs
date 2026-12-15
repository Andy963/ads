use std::collections::HashMap;
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ads_acp::{
    ACP_THREAD_NAMESPACE, AGY_APP_DATA_DIR_NAME, AGY_AUTH_STDOUT_PREFIX, AGY_CODE_REDIRECT_URI,
    AGY_HOST_CLI_DIR_NAME, AcpDriver, AcpError, AcpLaunchContext, AcpPromptRequest,
    AcpPromptRunner, AcpPromptRunnerConfig, AcpSession, AcpSessionConfig, AcpSessionContext,
    AcpStreamEvent, AgyAuthUrlKind, AgyDriver, AgyDriverConfig, AgyProbeCache, AgyProbeStatus,
    AgyUsageQuotaError, AutoApprovePermissionHandler, ClientCapabilities, ConfigOption,
    ConfigOptionChoice, ConfigOptionValue, ConfigOptionsState, DesiredConfigAlignment,
    FileSystemCapabilities, GenericAcpDriver, InitializeResponse, PlanEntry, SessionMode,
    SessionModeInfo, SessionModeState, SessionUpdate, StopReason, ToolCallInfo,
    build_agy_launch_spec, clear_host_agy_oauth_credentials, parse_agy_authorization_url,
    parse_agy_usage_quota_json, probe_agy_runtime, query_agy_usage_quota, resolve_agy_binary,
    start_agy_login, validate_agy_login_response,
};
use ads_runtime::scheduler::{ScheduleExecutor, SchedulerExecutionInput, SchedulerJobPayload};
use ads_runtime::{LaneTurn, LaneTurnKey, LaneTurnKind, PromptQueueRunner, PromptRunContext};
use ads_state::{
    HistoryStore, SaveRoleProfile, StateDb, StoredSchedule, WEB_ACOPILOT_NAMESPACE,
    get_default_role_profile, save_role_profile,
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rusqlite::{OptionalExtension, params};
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::sync::watch;

fn real_agy_enabled() -> bool {
    std::env::var("ADS_TEST_REAL_AGY")
        .map(|value| matches!(value.trim(), "1" | "true" | "TRUE"))
        .unwrap_or(false)
}

fn mock_server_bin() -> &'static str {
    env!("CARGO_BIN_EXE_ads-acp-mock-server")
}

fn build_lane_turn(
    id: i64,
    client_message_id: &str,
    history_key: &str,
    logical_history_key: &str,
    namespace: &str,
    workspace_root: &str,
    payload: Map<String, Value>,
) -> LaneTurn {
    LaneTurn {
        key: LaneTurnKey::PromptQueue(id),
        kind: LaneTurnKind::UserPrompt,
        client_message_id: client_message_id.to_string(),
        auth_user_id: "user-1".to_string(),
        user_id: 1,
        session_id: "proj-1".to_string(),
        chat_session_id: "acopilot".to_string(),
        history_key: history_key.to_string(),
        logical_history_key: logical_history_key.to_string(),
        lane_namespace: namespace.to_string(),
        lane_generation: 1,
        workspace_root: workspace_root.to_string(),
        payload,
        history_display_text: None,
        created_at: 1000 + id,
        started_at: None,
    }
}

#[test]
fn agy_host_default_launch_spec_sanitizes_env_and_supports_host_dir_override() {
    let temp = TempDir::new().expect("temp dir");
    let override_gemini = temp.path().join("fake-home").join(".gemini");

    let mut launch_env = HashMap::new();
    launch_env.insert("GEMINI_API_KEY".to_string(), "ambient-leak".to_string());
    launch_env.insert(
        "GOOGLE_API_KEY".to_string(),
        "ambient-google-leak".to_string(),
    );
    launch_env.insert(
        "CHROME_CRASHPAD_PIPE_NAME".to_string(),
        "/tmp/dead.pipe".to_string(),
    );
    launch_env.insert("BROWSER".to_string(), "firefox".to_string());

    let ctx = AcpLaunchContext {
        session_key: "default".to_string(),
        workspace_root: temp.path().to_path_buf(),
        working_directory: None,
        env: launch_env.clone(),
    };

    // 1. Default host config omits --gemini-dir / --app-data-dir so agy uses ~/.gemini/antigravity-cli.
    let host_cfg = AgyDriverConfig::default().with_binary("agy");
    let host_spec = build_agy_launch_spec(&host_cfg, &ctx).expect("build host launch spec");
    assert!(host_spec.clear_env);
    assert!(!host_spec.args.iter().any(|arg| arg == "--gemini-dir"));
    assert!(!host_spec.args.iter().any(|arg| arg == "--app-data-dir"));
    assert_eq!(
        host_spec
            .env
            .get("AGY_ACP_FORCE_FILE_STORAGE")
            .map(String::as_str),
        Some("1")
    );
    assert_eq!(
        host_spec
            .env
            .get("AGY_CLI_DISABLE_AUTO_UPDATE")
            .map(String::as_str),
        Some("true")
    );
    assert_eq!(
        host_spec.env.get("PYTHONUNBUFFERED").map(String::as_str),
        Some("1")
    );
    assert!(host_spec.env.contains_key("SSH_CONNECTION"));
    assert!(!host_spec.env.contains_key("GEMINI_API_KEY"));
    assert!(!host_spec.env.contains_key("GOOGLE_API_KEY"));
    assert!(!host_spec.env.contains_key("CHROME_CRASHPAD_PIPE_NAME"));
    assert!(!host_spec.env.contains_key("BROWSER"));

    // 2. Explicit host_gemini_dir override passes --gemini-dir + --app-data-dir antigravity-cli
    // and updates GEMINI_HOME + HOME for test isolation.
    let override_cfg = AgyDriverConfig::default()
        .with_binary("agy")
        .with_host_gemini_dir(&override_gemini);
    let override_spec =
        build_agy_launch_spec(&override_cfg, &ctx).expect("build override launch spec");
    assert!(
        override_spec
            .args
            .windows(2)
            .any(|w| w == ["--gemini-dir", override_gemini.to_str().unwrap()])
    );
    assert!(
        override_spec
            .args
            .windows(2)
            .any(|w| w == ["--app-data-dir", AGY_HOST_CLI_DIR_NAME])
    );
    assert_eq!(
        override_spec.env.get("GEMINI_HOME").map(String::as_str),
        override_gemini.to_str()
    );
    assert_eq!(
        override_spec.env.get("HOME").map(String::as_str),
        temp.path().join("fake-home").to_str()
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let non_exec = temp.path().join("non-executable-agy");
        fs::write(&non_exec, "#!/bin/sh\necho hi\n").expect("write non-exec");
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).expect("chmod 644");
        assert!(resolve_agy_binary(non_exec.to_str()).is_none());
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o755)).expect("chmod 755");
        assert!(resolve_agy_binary(non_exec.to_str()).is_some());
    }
}

#[test]
fn agy_oauth_url_and_callback_validation_match_contract() {
    let code_url = format!(
        "https://accounts.google.com/o/oauth2/auth?client_id=abc&redirect_uri={}&response_type=code&state=state-xyz-123",
        url::form_urlencoded::byte_serialize(AGY_CODE_REDIRECT_URI.as_bytes()).collect::<String>()
    );
    let parsed_code =
        parse_agy_authorization_url(&code_url, AgyAuthUrlKind::Code).expect("valid code OAuth URL");
    assert_eq!(parsed_code.state, "state-xyz-123");
    assert_eq!(parsed_code.redirect_uri, AGY_CODE_REDIRECT_URI);

    assert_eq!(
        validate_agy_login_response(&parsed_code, "  4/0AeaYSHAbc_def-123.45~  "),
        Some("4/0AeaYSHAbc_def-123.45~".to_string())
    );
    let good_callback = format!("{AGY_CODE_REDIRECT_URI}?state=state-xyz-123&code=4/0AeaCode");
    assert_eq!(
        validate_agy_login_response(&parsed_code, &good_callback),
        Some(good_callback)
    );
    assert_eq!(
        validate_agy_login_response(
            &parsed_code,
            &format!("{AGY_CODE_REDIRECT_URI}?state=wrong-state&code=4/0AeaCode"),
        ),
        None
    );
    assert_eq!(
        validate_agy_login_response(
            &parsed_code,
            "https://antigravity.google:8443/oauth-callback?state=state-xyz-123&code=4/0AeaCode",
        ),
        None,
        "code callback must reject unexpected non-default port"
    );
    assert_eq!(
        validate_agy_login_response(
            &parsed_code,
            &format!("{AGY_CODE_REDIRECT_URI}?state=state-xyz-123&code=4/0AeaCode#frag"),
        ),
        None,
        "code callback must reject fragments"
    );

    let loopback_url = "https://accounts.google.com/o/oauth2/v2/auth?redirect_uri=http%3A%2F%2F127.0.0.1%3A45678%2F&response_type=code&state=s1";
    let parsed_loopback =
        parse_agy_authorization_url(loopback_url, AgyAuthUrlKind::Loopback).expect("loopback URL");
    let good_loopback = "http://127.0.0.1:45678/?state=s1&code=abc".to_string();
    assert_eq!(
        validate_agy_login_response(&parsed_loopback, &good_loopback),
        Some(good_loopback),
        "loopback callback must match port strictly"
    );
    assert_eq!(
        validate_agy_login_response(&parsed_loopback, "http://127.0.0.1:9999/?state=s1&code=abc"),
        None
    );

    assert!(
        parse_agy_authorization_url(
            "https://accounts.google.com/o/oauth2/v2/auth?redirect_uri=http%3A%2F%2F127.0.0.1%3A80%2F&response_type=code&state=s1",
            AgyAuthUrlKind::Loopback,
        )
        .is_err()
    );
    assert!(
        parse_agy_authorization_url(
            "https://accounts.google.com/o/oauth2/v2/auth?redirect_uri=http%3A%2F%2F127.0.0.1%3A45678%2F%3Fextra%3D1&response_type=code&state=s1",
            AgyAuthUrlKind::Loopback,
        )
        .is_err()
    );
}

#[test]
fn agy_driver_hooks_handle_meta_auth_errors_alignment_and_update_normalization() {
    let driver = AgyDriver::new(
        AgyDriverConfig::default().with_system_prompt_append("Keep patches concise."),
    );

    let caps = driver.client_capabilities(ClientCapabilities {
        fs: Some(FileSystemCapabilities {
            read_text_file: false,
            write_text_file: true,
        }),
        terminal: true,
        ..Default::default()
    });
    assert!(!caps.fs.as_ref().expect("fs").write_text_file);
    assert!(!caps.terminal);

    let mut init_supported = InitializeResponse {
        protocol_version: 1,
        agent_capabilities: Default::default(),
        agent_info: None,
        auth_methods: Vec::new(),
        extra: Map::new(),
    };
    init_supported.agent_capabilities.extra.insert(
        "_meta".to_string(),
        json!({ "antigravity": { "systemPrompt": { "append": true } } }),
    );
    let extra =
        driver.extra_session_new_params(&AcpSessionContext::default(), Some(&init_supported));
    assert_eq!(
        extra["_meta"]["antigravity"]["systemPrompt"]["append"],
        json!("Keep patches concise.")
    );
    assert!(
        driver
            .extra_session_new_params(&AcpSessionContext::default(), None)
            .is_empty()
    );

    let banner = format!(
        "  {AGY_AUTH_STDOUT_PREFIX}https://accounts.google.com/o/oauth2/v2/auth?redirect_uri=http%3A%2F%2F127.0.0.1%3A45678%2F&response_type=code&state=s1  "
    );
    assert!(
        driver
            .intercept_non_json_stdout_line(&banner)
            .expect("should intercept auth stdout banner")
            .is_auth_required()
    );

    assert!(
        driver
            .map_rpc_error(
                "authenticate",
                -32603,
                "No browser is available here to open the login URL.",
                None,
            )
            .is_auth_required()
    );

    let config_state = ConfigOptionsState::from_vec(vec![
        ConfigOption {
            id: "model".to_string(),
            name: "Model".to_string(),
            description: None,
            category: Some("model".to_string()),
            option_type: "select".to_string(),
            current_value: "gemini-4-hydrogen".to_string(),
            options: vec![
                ConfigOptionChoice::Value(ConfigOptionValue {
                    value: "gemini-4-hydrogen".to_string(),
                    name: "Gemini 4 Hydrogen".to_string(),
                    description: None,
                }),
                ConfigOptionChoice::Value(ConfigOptionValue {
                    value: "model-beta".to_string(),
                    name: "Model Beta".to_string(),
                    description: None,
                }),
                ConfigOptionChoice::Value(ConfigOptionValue {
                    value: "gpt-oss-120b-medium".to_string(),
                    name: "GPT-OSS 120B Medium".to_string(),
                    description: None,
                }),
            ],
            extra: Map::new(),
        },
        ConfigOption {
            id: "thought_level".to_string(),
            name: "Thinking".to_string(),
            description: None,
            category: Some("thought_level".to_string()),
            option_type: "select".to_string(),
            current_value: "high".to_string(),
            // Deliberately omit `xhigh` pre-switch to verify cross-model splitting still works.
            options: vec![
                ConfigOptionChoice::Value(ConfigOptionValue {
                    value: "low".to_string(),
                    name: "Low".to_string(),
                    description: None,
                }),
                ConfigOptionChoice::Value(ConfigOptionValue {
                    value: "medium".to_string(),
                    name: "Medium".to_string(),
                    description: None,
                }),
                ConfigOptionChoice::Value(ConfigOptionValue {
                    value: "high".to_string(),
                    name: "High".to_string(),
                    description: None,
                }),
            ],
            extra: Map::new(),
        },
    ]);
    let modes = SessionModeState {
        current_mode_id: "default".to_string(),
        available_modes: vec![
            SessionModeInfo {
                id: "default".to_string(),
                name: "Default".to_string(),
                description: None,
            },
            SessionModeInfo {
                id: "accept-edits".to_string(),
                name: "Accept Edits".to_string(),
                description: None,
            },
            SessionModeInfo {
                id: "plan".to_string(),
                name: "Plan".to_string(),
                description: None,
            },
        ],
    };

    let split_alignment = driver.resolve_alignment(
        &config_state,
        Some(&modes),
        DesiredConfigAlignment {
            mode: Some(SessionMode::Custom("yolo".to_string())),
            model: Some("model-beta-xhigh".to_string()),
            thought_level: Some("   ".to_string()),
            extra_options: Vec::new(),
        },
    );
    assert_eq!(split_alignment.model.as_deref(), Some("model-beta"));
    assert_eq!(split_alignment.thought_level.as_deref(), Some("xhigh"));
    assert_eq!(split_alignment.mode, Some(SessionMode::Default));

    let exact_hyphenated = driver.resolve_alignment(
        &config_state,
        Some(&modes),
        DesiredConfigAlignment {
            mode: Some(SessionMode::Custom("auto_edit".to_string())),
            model: Some("gpt-oss-120b-medium".to_string()),
            thought_level: None,
            extra_options: Vec::new(),
        },
    );
    assert_eq!(
        exact_hyphenated.model.as_deref(),
        Some("gpt-oss-120b-medium")
    );
    assert_eq!(exact_hyphenated.thought_level, None);
    assert_eq!(exact_hyphenated.mode, Some(SessionMode::AcceptEdits));

    let unknown_native_uuid = driver.resolve_alignment(
        &config_state,
        Some(&modes),
        DesiredConfigAlignment {
            mode: None,
            model: Some("model-5bbcb8c9-4018-4225-9bd0-1678f1872abf".to_string()),
            thought_level: Some("unsupported-effort".to_string()),
            extra_options: Vec::new(),
        },
    );
    assert_eq!(
        unknown_native_uuid.model, None,
        "unknown model outside agy catalog must be omitted to avoid -32602 Unknown model ID"
    );
    assert_eq!(
        unknown_native_uuid.thought_level, None,
        "unsupported thought level outside agy catalog must be omitted"
    );

    let empty_catalog_state = ConfigOptionsState::from_vec(vec![ConfigOption {
        id: "model".to_string(),
        name: "Model".to_string(),
        description: None,
        category: Some("model".to_string()),
        option_type: "select".to_string(),
        current_value: "model-alpha".to_string(),
        options: Vec::new(),
        extra: Map::new(),
    }]);
    let empty_catalog_alignment = driver.resolve_alignment(
        &empty_catalog_state,
        Some(&modes),
        DesiredConfigAlignment {
            mode: None,
            model: Some("model-5bbcb8c9-4018-4225-9bd0-1678f1872abf".to_string()),
            thought_level: None,
            extra_options: Vec::new(),
        },
    );
    assert_eq!(
        empty_catalog_alignment.model, None,
        "unverified model must be omitted when agy model option advertises an empty catalog"
    );

    // Switching models with a stale/unsupported explicit thought_level must omit it rather than
    // forwarding an unverified value.
    let switch_with_bad_effort = driver.resolve_alignment(
        &config_state,
        Some(&modes),
        DesiredConfigAlignment {
            mode: None,
            model: Some("model-beta".to_string()),
            thought_level: Some("unsupported-effort".to_string()),
            extra_options: Vec::new(),
        },
    );
    assert_eq!(switch_with_bad_effort.model.as_deref(), Some("model-beta"));
    assert_eq!(
        switch_with_bad_effort.thought_level, None,
        "unverified explicit thought_level must be omitted even while switching models"
    );

    // Switching models when the thought_level option advertises an empty catalog must omit
    // thought_level (including suffix-extracted levels).
    let empty_thought_catalog_state = ConfigOptionsState::from_vec(vec![
        ConfigOption {
            id: "model".to_string(),
            name: "Model".to_string(),
            description: None,
            category: Some("model".to_string()),
            option_type: "select".to_string(),
            current_value: "model-alpha".to_string(),
            options: vec![
                ConfigOptionChoice::Value(ConfigOptionValue {
                    value: "model-alpha".to_string(),
                    name: "Model Alpha".to_string(),
                    description: None,
                }),
                ConfigOptionChoice::Value(ConfigOptionValue {
                    value: "model-beta".to_string(),
                    name: "Model Beta".to_string(),
                    description: None,
                }),
            ],
            extra: Map::new(),
        },
        ConfigOption {
            id: "thought_level".to_string(),
            name: "Thinking".to_string(),
            description: None,
            category: Some("thought_level".to_string()),
            option_type: "select".to_string(),
            current_value: "high".to_string(),
            options: Vec::new(),
            extra: Map::new(),
        },
    ]);
    let switch_with_empty_thought_catalog = driver.resolve_alignment(
        &empty_thought_catalog_state,
        Some(&modes),
        DesiredConfigAlignment {
            mode: None,
            model: Some("model-beta-xhigh".to_string()),
            thought_level: None,
            extra_options: Vec::new(),
        },
    );
    assert_eq!(
        switch_with_empty_thought_catalog.model.as_deref(),
        Some("model-beta")
    );
    assert_eq!(
        switch_with_empty_thought_catalog.thought_level, None,
        "thought_level must be omitted when thought_level option advertises an empty catalog"
    );

    let steps_update = driver.normalize_session_update(
        "sess-1",
        SessionUpdate::ToolCall(ToolCallInfo {
            tool_call_id: "call-steps-1".to_string(),
            title: Some("Run update_steps".to_string()),
            kind: Some("other".to_string()),
            status: Some("in_progress".to_string()),
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: Some(json!({
                "steps": [
                    { "title": "Inspect schema", "status": "done" },
                    { "title": "Run tests", "status": "in_progress" }
                ]
            })),
            raw_output: None,
            extra: Map::new(),
        }),
    );
    assert_eq!(
        steps_update,
        Some(SessionUpdate::Plan {
            entries: vec![
                PlanEntry {
                    content: "Inspect schema".to_string(),
                    priority: Some("medium".to_string()),
                    status: Some("completed".to_string()),
                    extra: Map::new(),
                },
                PlanEntry {
                    content: "Run tests".to_string(),
                    priority: Some("medium".to_string()),
                    status: Some("in_progress".to_string()),
                    extra: Map::new(),
                },
            ]
        })
    );

    assert!(
        driver
            .normalize_session_update(
                "sess-1",
                SessionUpdate::ToolCallUpdate(ToolCallInfo {
                    tool_call_id: "call-steps-1".to_string(),
                    title: None,
                    kind: None,
                    status: Some("cancelled".to_string()),
                    content: Vec::new(),
                    locations: Vec::new(),
                    raw_input: None,
                    raw_output: None,
                    extra: Map::new(),
                }),
            )
            .is_none()
    );

    let cmd_update = driver
        .normalize_session_update(
            "sess-1",
            SessionUpdate::ToolCall(ToolCallInfo {
                tool_call_id: "call-cmd-1".to_string(),
                title: Some("Running command".to_string()),
                kind: None,
                status: Some("completed".to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: Some(json!({
                    "CommandLine": "cargo test -p ads-acp",
                    "WorkingDirectory": "/tmp/ws"
                })),
                raw_output: Some(json!({
                    "combinedOutput": "ok",
                    "exitCode": 0
                })),
                extra: Map::new(),
            }),
        )
        .expect("normalized tool call");
    let SessionUpdate::ToolCall(info) = cmd_update else {
        panic!("expected ToolCall");
    };
    assert_eq!(info.kind.as_deref(), Some("execute"));
    assert_eq!(info.title.as_deref(), Some("cargo test -p ads-acp"));
    assert_eq!(info.extra["exit_code"], json!(0));
    assert_eq!(
        info.extra["normalized"]["command"],
        json!("cargo test -p ads-acp")
    );
    assert_eq!(info.extra["normalized"]["cwd"], json!("/tmp/ws"));
}

#[tokio::test]
async fn probe_agy_runtime_reports_binary_not_found_immediately() {
    let temp = TempDir::new().expect("temp dir");
    let cfg = AgyDriverConfig::default().with_binary("/nonexistent/path/to/definitely-missing-agy");
    let result = probe_agy_runtime(&cfg, temp.path()).await;
    assert_eq!(result.status, AgyProbeStatus::BinaryNotFound);
    assert!(result.binary_path.is_none());
    assert!(result.probed_at_ms > 0);
}

#[cfg(unix)]
#[tokio::test]
async fn agy_transport_intercepts_stdout_auth_banner_from_subprocess() {
    use std::os::unix::fs::PermissionsExt;

    let temp = TempDir::new().expect("temp dir");
    let script = temp.path().join("fake-agy-banner.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\necho '{}https://accounts.google.com/o/oauth2/v2/auth?redirect_uri=http%3A%2F%2F127.0.0.1%3A45678%2F&response_type=code&state=s1'\nsleep 2\n",
            AGY_AUTH_STDOUT_PREFIX
        ),
    )
    .expect("write banner script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");

    let cfg = AgyDriverConfig::default().with_binary(script.to_str().unwrap());
    let driver: Arc<dyn AcpDriver> = Arc::new(AgyDriver::new(cfg));
    let session = AcpSession::spawn(
        driver,
        &AcpLaunchContext {
            session_key: "banner-test".to_string(),
            workspace_root: temp.path().to_path_buf(),
            ..Default::default()
        },
        Arc::new(AutoApprovePermissionHandler),
        AcpSessionConfig::default(),
    )
    .await
    .expect("spawn fake banner");

    let err = session
        .initialize()
        .await
        .expect_err("initialize must return AuthenticationRequired instead of MalformedFrame");
    assert!(
        err.is_auth_required(),
        "expected AuthenticationRequired, got {err:?}"
    );
    session.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn agy_login_handle_drains_pipes_avoids_stderr_eof_spin_and_cancels() {
    use std::os::unix::fs::PermissionsExt;

    let temp = TempDir::new().expect("temp dir");
    let script = temp.path().join("fake-agy-login.sh");
    fs::write(
        &script,
        concat!(
            "#!/bin/sh\n",
            // Close stderr immediately to verify select! does not busy-spin on stderr EOF.
            "exec 2>&-\n",
            "echo 'Open the following link to authenticate the ACP server: https://accounts.google.com/o/oauth2/auth?redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback&response_type=code&state=test-state-1'\n",
            "IFS= read -r code\n",
            // Print a line after receiving the code to verify parent stdout drainer avoids SIGPIPE.
            "echo \"received:$code\"\n",
            "exit 0\n",
        ),
    )
    .expect("write login script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");

    let cfg = AgyDriverConfig::default().with_binary(script.to_str().unwrap());
    let mut handle = start_agy_login(&cfg, &HashMap::new())
        .await
        .expect("start_agy_login");
    assert_eq!(handle.authorization().state, "test-state-1");
    handle
        .submit_response("4/0AeaValidCode-123")
        .await
        .expect("submit_response must succeed cleanly without SIGPIPE");

    // Second start verifying clean cancel kills child without hanging.
    let script_wait = temp.path().join("fake-agy-login-wait.sh");
    fs::write(
        &script_wait,
        concat!(
            "#!/bin/sh\n",
            "echo 'https://accounts.google.com/o/oauth2/auth?redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback&response_type=code&state=cancel-state'\n",
            "sleep 30\n",
        ),
    )
    .expect("write wait login script");
    fs::set_permissions(&script_wait, fs::Permissions::from_mode(0o755)).expect("chmod");
    let cfg_wait = AgyDriverConfig::default().with_binary(script_wait.to_str().unwrap());
    let cancel_handle = start_agy_login(&cfg_wait, &HashMap::new())
        .await
        .expect("start cancel login");
    cancel_handle.cancel().await;
}

#[tokio::test]
async fn acp_prompt_runner_lifecycle_cancel_timeout_isolation_and_images() {
    let temp = TempDir::new().expect("temp dir");
    let db = StateDb::open(temp.path().join("state.sqlite")).expect("open StateDb");

    let driver = Arc::new(
        GenericAcpDriver::new("mock-acp", mock_server_bin())
            .with_env(
                "ADS_MOCK_STATE_DIR",
                temp.path().to_string_lossy().to_string(),
            )
            .with_model_alias("auto", "model-alpha")
            .with_extra_session_new_param("driverTag", json!("runner-test")),
    );
    let runner = AcpPromptRunner::new(
        db.clone(),
        AcpPromptRunnerConfig::new(Arc::clone(&driver) as Arc<dyn AcpDriver>)
            .with_agent_id("mock-acp")
            .with_idle_timeout(Some(Duration::from_secs(15))),
    );

    let workspace_str = temp.path().to_string_lossy().to_string();

    // 1. Multi-phase `full_stream`: delta assistantItemId must match assistant_item & assistantItems (no duplicates),
    //    and model="auto" must be stripped rather than sent verbatim to align_config.
    let events_1 = Arc::new(Mutex::new(Vec::<Value>::new()));
    let events_1_h = Arc::clone(&events_1);
    let mut payload_1 = Map::new();
    payload_1.insert("text".to_string(), json!("full_stream"));
    payload_1.insert("model".to_string(), json!("auto"));
    let turn_1 = build_lane_turn(
        1,
        "cm-full-1",
        "user-1::proj-1::acopilot",
        "user-1::proj-1::acopilot",
        WEB_ACOPILOT_NAMESPACE,
        &workspace_str,
        payload_1,
    );
    let out_1 = runner
        .run_lane_turn(
            turn_1.clone(),
            PromptRunContext::new(Arc::new(move |ev| {
                events_1_h.lock().expect("events").push(ev);
            })),
        )
        .await
        .expect("turn 1");
    assert!(out_1.ok, "unexpected failure: {:?}", out_1.error);

    let evs_1 = events_1.lock().expect("events").clone();
    let delta_ids: Vec<String> = evs_1
        .iter()
        .filter(|e| e["type"] == "delta")
        .filter_map(|e| e["assistantItemId"].as_str().map(str::to_string))
        .collect();
    let item_ids: Vec<String> = evs_1
        .iter()
        .filter(|e| e["type"] == "assistant_item")
        .filter_map(|e| e["assistantItemId"].as_str().map(str::to_string))
        .collect();
    assert_eq!(
        delta_ids,
        vec!["cm-full-1-assistant-1", "cm-full-1-assistant-2"]
    );
    assert_eq!(
        item_ids, delta_ids,
        "assistant_item IDs must match streamed deltas"
    );
    let res_1 = evs_1
        .iter()
        .find(|e| e["type"] == "result")
        .expect("result event");
    assert_eq!(res_1["ok"], json!(true));
    let thread_gen_1 = res_1["threadId"].as_str().expect("threadId").to_string();
    assert!(
        runner
            .reconcile_lane_turn(&turn_1)
            .await
            .expect("reconcile")
            .is_some_and(|r| r.ok)
    );

    // 2. Generation reset (`clear_history`) must allocate a distinct session (different threadId), not reuse gen 1.
    let events_2 = Arc::new(Mutex::new(Vec::<Value>::new()));
    let events_2_h = Arc::clone(&events_2);
    let mut payload_2 = Map::new();
    payload_2.insert("text".to_string(), json!("full_stream"));
    let turn_2 = build_lane_turn(
        2,
        "cm-full-2",
        "user-1::proj-1::acopilot:generation:2",
        "user-1::proj-1::acopilot",
        WEB_ACOPILOT_NAMESPACE,
        &workspace_str,
        payload_2,
    );
    let out_2 = runner
        .run_lane_turn(
            turn_2,
            PromptRunContext::new(Arc::new(move |ev| {
                events_2_h.lock().expect("events").push(ev);
            })),
        )
        .await
        .expect("gen 2 turn");
    assert!(out_2.ok);
    let thread_gen_2 = events_2
        .lock()
        .expect("events")
        .iter()
        .find(|e| e["type"] == "result")
        .and_then(|e| e["threadId"].as_str().map(str::to_string))
        .expect("gen 2 threadId");
    assert_ne!(
        thread_gen_2, thread_gen_1,
        "generation reset must start a new ACP session"
    );

    // 3. Permission isolation: acopilot auto-approves, web-actions (reviewer) auto-denies.
    let mut perm_acopilot_payload = Map::new();
    perm_acopilot_payload.insert("text".to_string(), json!("need_permission"));
    let evs_perm_a = Arc::new(Mutex::new(Vec::<Value>::new()));
    let evs_perm_a_h = Arc::clone(&evs_perm_a);
    let perm_a_turn = build_lane_turn(
        3,
        "cm-perm-allow",
        "user-1::proj-1::acopilot",
        "user-1::proj-1::acopilot",
        WEB_ACOPILOT_NAMESPACE,
        &workspace_str,
        perm_acopilot_payload,
    );
    assert!(
        runner
            .run_lane_turn(
                perm_a_turn,
                PromptRunContext::new(Arc::new(move |ev| {
                    evs_perm_a_h.lock().expect("evs").push(ev);
                })),
            )
            .await
            .expect("perm allow")
            .ok
    );
    assert_eq!(
        evs_perm_a
            .lock()
            .expect("evs")
            .iter()
            .find(|e| e["type"] == "result")
            .and_then(|e| e["output"].as_str()),
        Some("ALLOWED:opt-allow-once")
    );

    // 4. `abort_lane_turn` when server returns StopReason::Cancelled must fail, skip `result`, and record error status.
    let mut cancel_payload = Map::new();
    cancel_payload.insert("text".to_string(), json!("cancel_with_trailing"));
    let cancel_turn = build_lane_turn(
        5,
        "cm-cancel",
        "user-1::proj-1::cancel-lane",
        "user-1::proj-1::cancel-lane",
        WEB_ACOPILOT_NAMESPACE,
        &workspace_str,
        cancel_payload,
    );
    let runner = Arc::new(runner);
    let cancel_runner = Arc::clone(&runner);
    let cancel_turn_handle = cancel_turn.clone();
    let cancel_events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let cancel_events_h = Arc::clone(&cancel_events);
    let out_cancel = runner
        .run_lane_turn(
            cancel_turn.clone(),
            PromptRunContext::new(Arc::new(move |ev| {
                if ev["type"] == "delta" {
                    cancel_runner.abort_lane_turn(&cancel_turn_handle);
                }
                cancel_events_h.lock().expect("evs").push(ev);
            })),
        )
        .await
        .expect("abort turn");
    assert!(
        !out_cancel.ok,
        "cancelled turn must return PromptQueueRunOutcome::failure"
    );
    let cancel_evs = cancel_events.lock().expect("evs").clone();
    assert!(!cancel_evs.iter().any(|e| e["type"] == "result"));
    let err_ev = cancel_evs
        .iter()
        .find(|e| e["type"] == "error")
        .expect("cancelled turn emits error event");
    assert_eq!(err_ev["errorInfo"]["code"], json!("turn_cancelled"));
    let cancel_reconcile = runner
        .reconcile_lane_turn(&cancel_turn)
        .await
        .expect("reconcile cancelled")
        .expect("cancelled has terminal history entry");
    assert!(!cancel_reconcile.ok);

    // 5. Image security validation + valid base64 data URI before spawning + ScheduleExecutor.
    let mut outside_img_payload = Map::new();
    outside_img_payload.insert("text".to_string(), json!("check image"));
    outside_img_payload.insert("images".to_string(), json!([{ "path": "/etc/passwd" }]));
    let outside_turn = build_lane_turn(
        6,
        "cm-bad-path",
        "user-1::proj-1::img-bad",
        "user-1::proj-1::img-bad",
        WEB_ACOPILOT_NAMESPACE,
        &workspace_str,
        outside_img_payload,
    );
    let out_bad_path = runner
        .run_lane_turn(outside_turn, PromptRunContext::new(Arc::new(|_| {})))
        .await
        .expect("bad image path");
    assert!(!out_bad_path.ok);
    assert!(
        out_bad_path
            .error
            .as_deref()
            .is_some_and(|e| e.contains("工作区范围"))
    );

    let ws_fake_png = temp.path().join("fake.png");
    fs::write(&ws_fake_png, b"not actually a png").expect("write fake png");
    let mut bad_magic_payload = Map::new();
    bad_magic_payload.insert("images".to_string(), json!([{ "path": "fake.png" }]));
    let bad_magic_turn = build_lane_turn(
        7,
        "cm-bad-magic",
        "user-1::proj-1::img-bad",
        "user-1::proj-1::img-bad",
        WEB_ACOPILOT_NAMESPACE,
        &workspace_str,
        bad_magic_payload,
    );
    assert!(
        !runner
            .run_lane_turn(bad_magic_turn, PromptRunContext::new(Arc::new(|_| {})))
            .await
            .expect("bad magic")
            .ok
    );

    // Valid PNG magic header in data URI (omitting explicit `mime` field to test header parsing).
    let png_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
    let mut ok_img_payload = Map::new();
    ok_img_payload.insert("text".to_string(), json!("full_stream"));
    ok_img_payload.insert(
        "images".to_string(),
        json!([{ "data": format!("data:image/png;base64,{}", STANDARD.encode(png_bytes)) }]),
    );
    let ok_img_turn = build_lane_turn(
        8,
        "cm-ok-img",
        "user-1::proj-1::acopilot",
        "user-1::proj-1::acopilot",
        WEB_ACOPILOT_NAMESPACE,
        &workspace_str,
        ok_img_payload,
    );
    assert!(
        runner
            .run_lane_turn(ok_img_turn, PromptRunContext::new(Arc::new(|_| {})))
            .await
            .expect("valid png data uri")
            .ok
    );

    // 6. ScheduleExecutor uses "result" output cleanly.
    let sched_spec = serde_json::from_value(json!({
        "version": 1,
        "name": "sched-1",
        "enabled": true,
        "schedule": { "type": "cron", "cron": "* * * * *", "timezone": "UTC" },
        "instruction": "full_stream",
        "delivery": {
            "channels": ["web"],
            "web": { "audience": "owner" },
            "telegram": { "chatId": null }
        },
        "policy": {
            "workspaceWrite": true,
            "network": "allow",
            "maxDurationMs": 60000,
            "maxRetries": 0,
            "concurrencyKey": "sched-1",
            "idempotencyKeyTemplate": "sched-1:{{runAt}}"
        },
        "compiledTask": {
            "title": "Scheduled mock",
            "prompt": "full_stream",
            "expectedResultSchema": {},
            "verification": { "commands": [] }
        },
        "questions": []
    }))
    .expect("deserialize ScheduleSpec");
    let sched_output = runner
        .execute(SchedulerExecutionInput {
            workspace_root: workspace_str.clone(),
            owner: "user-1".to_string(),
            schedule: StoredSchedule {
                id: "sched-1".to_string(),
                instruction: "full_stream".to_string(),
                spec: sched_spec,
                enabled: true,
                next_run_at: Some(200),
                lease_owner: None,
                lease_until: None,
                created_at: 100,
                updated_at: 100,
            },
            payload: SchedulerJobPayload {
                workspace_root: workspace_str.clone(),
                schedule_id: "sched-1".to_string(),
                external_id: "sched-ext-1".to_string(),
                run_at: 200,
                prompt: Some("full_stream".to_string()),
            },
            prompt: "full_stream".to_string(),
            task_id: "task-sched-1".to_string(),
            task_title: "Scheduled mock".to_string(),
        })
        .await
        .expect("schedule execute");
    assert!(
        sched_output.contains("Done("),
        "expected combined output, got {sched_output:?}"
    );

    runner.shutdown().await;

    // 7. Short idle_timeout watchdog fires cleanly on hung turn and recycles the session.
    let mut timeout_sup_cfg = ads_acp::AcpSupervisorConfig::default();
    timeout_sup_cfg.session.cancel_drain_timeout = Duration::from_millis(200);
    let timeout_runner = AcpPromptRunner::new(
        db,
        AcpPromptRunnerConfig::new(driver)
            .with_agent_id("mock-timeout")
            .with_supervisor_config(timeout_sup_cfg)
            .with_idle_timeout(Some(Duration::from_millis(120))),
    );
    let mut hang_payload = Map::new();
    hang_payload.insert("text".to_string(), json!("hang_timeout"));
    let hang_turn = build_lane_turn(
        9,
        "cm-hang",
        "user-1::proj-1::timeout",
        "user-1::proj-1::timeout",
        WEB_ACOPILOT_NAMESPACE,
        &workspace_str,
        hang_payload,
    );
    let timeout_evs = Arc::new(Mutex::new(Vec::<Value>::new()));
    let timeout_evs_h = Arc::clone(&timeout_evs);
    let hang_out = timeout_runner
        .run_lane_turn(
            hang_turn,
            PromptRunContext::new(Arc::new(move |ev| {
                timeout_evs_h.lock().expect("evs").push(ev);
            })),
        )
        .await
        .expect("idle timeout");
    assert!(!hang_out.ok);
    let hang_err = timeout_evs
        .lock()
        .expect("evs")
        .iter()
        .find(|e| e["type"] == "error")
        .cloned()
        .expect("error event on timeout");
    assert_eq!(hang_err["errorInfo"]["code"], json!("acp_timeout"));
    timeout_runner.shutdown().await;
}

#[tokio::test]
async fn real_agy_probe_and_cached_catalog() {
    if !real_agy_enabled() {
        eprintln!("skipping real_agy_probe_and_cached_catalog (set ADS_TEST_REAL_AGY=1 to enable)");
        return;
    }
    let temp = TempDir::new().expect("temp dir");
    let cache = AgyProbeCache::new();
    let cfg = AgyDriverConfig::default();

    let first = cache
        .get_or_probe("default", Duration::from_secs(60), &cfg, temp.path())
        .await;
    assert_eq!(
        first.status,
        AgyProbeStatus::Ready,
        "probe failed: {first:?}"
    );
    assert!(first.version.as_deref().is_some_and(|v| !v.is_empty()));
    assert!(
        !first.models.is_empty(),
        "expected non-empty agy model catalog"
    );
    assert!(
        !first.thought_levels.is_empty(),
        "expected thought_level options"
    );

    let second = cache
        .get_or_probe("default", Duration::from_secs(60), &cfg, temp.path())
        .await;
    assert_eq!(
        second.probed_at_ms, first.probed_at_ms,
        "cache hit must avoid re-spawning"
    );
}

#[tokio::test]
async fn real_agy_unauthenticated_profile_reports_auth_required_and_login_emits_url() {
    if !real_agy_enabled() {
        eprintln!(
            "skipping real_agy_unauthenticated_profile_reports_auth_required_and_login_emits_url (set ADS_TEST_REAL_AGY=1 to enable)"
        );
        return;
    }
    let temp = TempDir::new().expect("temp dir");
    let gemini_dir = temp.path().join(".gemini");
    let cfg = AgyDriverConfig::default().with_host_gemini_dir(&gemini_dir);

    let probe = probe_agy_runtime(&cfg, temp.path()).await;
    assert_eq!(
        probe.status,
        AgyProbeStatus::AuthenticationRequired,
        "fresh unauthenticated profile must require authentication instead of reading host keyring: {probe:?}"
    );

    let handle = start_agy_login(&cfg, &HashMap::new())
        .await
        .expect("agy --login should emit a Google OAuth URL in headless mode");
    assert!(
        handle
            .authorization()
            .authorization_url
            .starts_with("https://accounts.google.com/")
    );
    assert!(!handle.authorization().state.is_empty());
    handle.cancel().await;
}

#[tokio::test]
async fn real_agy_session_prompt_cancel_and_resume() {
    if !real_agy_enabled() {
        eprintln!(
            "skipping real_agy_session_prompt_cancel_and_resume (set ADS_TEST_REAL_AGY=1 to enable)"
        );
        return;
    }
    let temp = TempDir::new().expect("temp dir");
    let driver: Arc<dyn AcpDriver> = Arc::new(AgyDriver::new(
        AgyDriverConfig::default().with_system_prompt_append("Always stay concise."),
    ));
    let launch_ctx = AcpLaunchContext {
        session_key: "real-agy-direct".to_string(),
        workspace_root: temp.path().to_path_buf(),
        ..Default::default()
    };
    let session_ctx = AcpSessionContext {
        session_key: "real-agy-direct".to_string(),
        workspace_root: temp.path().to_path_buf(),
        ..Default::default()
    };

    let session = AcpSession::spawn(
        Arc::clone(&driver),
        &launch_ctx,
        Arc::new(AutoApprovePermissionHandler),
        AcpSessionConfig::default(),
    )
    .await
    .expect("spawn agy session");
    session.initialize().await.expect("initialize agy");
    let created = session
        .new_session(&session_ctx)
        .await
        .expect("new session");
    let session_id = created.session_id.clone();

    let mut prompt1 = AcpPromptRequest::text(
        "msg-1",
        "Reply with the exact token AGY_KERNEL_OK and nothing else.",
    );
    prompt1.alignment = Some(DesiredConfigAlignment {
        mode: Some(SessionMode::Default),
        model: Some("gpt-oss-120b-medium".to_string()),
        thought_level: Some("low".to_string()),
        extra_options: Vec::new(),
    });
    let turn1 = session.prompt(prompt1).await.expect("turn 1");
    assert_eq!(turn1.stop_reason, StopReason::EndTurn);
    let quota_limited = turn1.response_text.contains("quota reached");
    assert!(
        turn1.response_text.contains("AGY_KERNEL_OK") || quota_limited,
        "unexpected response: {:?}",
        turn1.response_text
    );
    assert!(
        turn1
            .events
            .iter()
            .any(|event| matches!(event, AcpStreamEvent::MessageDelta { .. }))
    );

    let (cancel_tx, cancel_rx) = watch::channel(false);
    let cancel_on_delta = cancel_tx.clone();
    let cancel_ctx = PromptRunContext::new(Arc::new(move |event| {
        if event.get("type").and_then(Value::as_str) == Some("delta") {
            let _ = cancel_on_delta.send(true);
        }
    }));
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(600)).await;
        let _ = cancel_tx.send(true);
    });
    let cancelled = session
        .prompt(
            AcpPromptRequest::text(
                "msg-cancel",
                "Write a detailed essay listing every integer from 1 to 1000, one per line with explanations.",
            )
            .with_context(cancel_ctx)
            .with_cancel(cancel_rx),
        )
        .await;
    match cancelled {
        Ok(res) => {
            assert!(
                res.stop_reason == StopReason::Cancelled
                    || res.response_text.contains("quota reached"),
                "unexpected stop reason without quota notice: {:?}",
                res.stop_reason
            );
        }
        Err(AcpError::Cancelled) => {}
        Err(other) => panic!("unexpected cancel outcome: {other:?}"),
    }

    session.shutdown().await;

    let resumed = AcpSession::spawn(
        driver,
        &launch_ctx,
        Arc::new(AutoApprovePermissionHandler),
        AcpSessionConfig::default(),
    )
    .await
    .expect("spawn resumed session");
    resumed.initialize().await.expect("init resumed");
    resumed
        .resume_session(&session_id, &session_ctx)
        .await
        .expect("session/resume");
    let turn3 = resumed
        .prompt(AcpPromptRequest::text(
            "msg-resume",
            "Reply with the single token RESUMED_OK.",
        ))
        .await
        .expect("prompt after resume");
    assert_eq!(turn3.stop_reason, StopReason::EndTurn);
    assert!(!turn3.response_text.trim().is_empty());
    resumed.shutdown().await;
}

#[tokio::test]
async fn real_agy_acp_prompt_runner_executes_and_persists_state() {
    if !real_agy_enabled() {
        eprintln!(
            "skipping real_agy_acp_prompt_runner_executes_and_persists_state (set ADS_TEST_REAL_AGY=1 to enable)"
        );
        return;
    }
    let temp = TempDir::new().expect("temp dir");
    let db = StateDb::open(temp.path().join("state.sqlite")).expect("open StateDb");
    {
        let mut conn = db.connect().expect("connect");
        let existing_id = get_default_role_profile(&conn, "acopilot")
            .expect("query default role profile")
            .map(|p| p.id)
            .unwrap_or_else(|| "acopilot-default".to_string());
        save_role_profile(
            &mut conn,
            SaveRoleProfile {
                id: &existing_id,
                role: "acopilot",
                name: "Acopilot",
                model_id: "gpt-oss-120b-medium",
                reasoning_effort: "low",
                system_prompt: "Include the token ROLE_WIRED when asked.",
                is_enabled: true,
                is_default: true,
            },
            1000,
        )
        .expect("save role profile");
    }

    let driver = Arc::new(AgyDriver::new(AgyDriverConfig::default()));
    let runner_cfg = AcpPromptRunnerConfig::new(driver)
        .with_default_model("gpt-oss-120b-medium")
        .with_default_thought_level("low")
        .with_idle_timeout(Some(Duration::from_secs(60)));
    let runner = AcpPromptRunner::new(db.clone(), runner_cfg);

    let events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let events_handle = Arc::clone(&events);
    let context = PromptRunContext::new(Arc::new(move |value| {
        events_handle.lock().expect("events lock").push(value);
    }));

    let mut payload = Map::new();
    payload.insert(
        "text".to_string(),
        Value::String("Reply cleanly with RUNNER_OK.".to_string()),
    );
    let workspace_str = temp.path().to_string_lossy().to_string();
    let entry = build_lane_turn(
        1,
        "cm-agy-1",
        "user-1::proj-1::acopilot",
        "user-1::proj-1::acopilot",
        WEB_ACOPILOT_NAMESPACE,
        &workspace_str,
        payload,
    );

    let outcome = runner
        .run_lane_turn(entry.clone(), context)
        .await
        .expect("run_lane_turn");
    assert!(outcome.ok, "unexpected failure: {:?}", outcome.error);

    let captured = events.lock().expect("events lock").clone();
    assert!(captured.iter().any(|e| e["type"] == "user"));
    assert!(captured.iter().any(|e| e["type"] == "in_flight"));
    assert!(captured.iter().any(|e| e["type"] == "delta"));
    assert!(captured.iter().any(|e| e["type"] == "assistant_item"));
    let result_frame = captured
        .iter()
        .find(|e| e["type"] == "result")
        .expect("result event");
    assert_eq!(result_frame["ok"], json!(true));
    assert_eq!(result_frame["activeAgentId"], json!("agy"));
    let saved_acp_id = result_frame["threadId"].as_str().expect("threadId");
    assert!(!saved_acp_id.is_empty());

    let conn = db.connect().expect("connect");
    let history = HistoryStore::new(WEB_ACOPILOT_NAMESPACE, 200, 64 * 1024);
    let entries = history.get(&conn, &entry.history_key).expect("history");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].role, "user");
    assert_eq!(entries[1].role, "ai");

    let expected_kv_key = format!(
        "{}::{}::agy::default::acopilot",
        entry.history_key, workspace_str
    );
    let stored_session: Option<String> = conn
        .query_row(
            "SELECT value FROM kv_state WHERE namespace = ?1 AND key = ?2",
            params![ACP_THREAD_NAMESPACE, expected_kv_key],
            |row| row.get(0),
        )
        .optional()
        .expect("query kv_state");
    assert_eq!(stored_session.as_deref(), Some(saved_acp_id));

    let reconciled = runner.reconcile_lane_turn(&entry).await.expect("reconcile");
    assert!(reconciled.is_some_and(|r| r.ok));

    runner.shutdown().await;
}

#[test]
fn read_agy_profile_email_extracts_oauth_email_and_ignores_non_oauth_or_malformed() {
    let temp = tempfile::tempdir().expect("temp dir");

    // 1. Host default via GEMINI_HOME/antigravity-cli/antigravity-oauth-token
    let host_gemini = temp.path().join("host-gemini");
    fs::create_dir_all(host_gemini.join("antigravity-cli")).expect("host cli dir");
    fs::write(
        host_gemini
            .join("antigravity-cli")
            .join("antigravity-oauth-token"),
        r#"{"token":"secret-token-value","auth_method":"oauth-personal","id_token_email":"host.user@example.com"}"#,
    )
    .expect("write host oauth token");
    let host_cfg =
        AgyDriverConfig::default().with_env("GEMINI_HOME", host_gemini.to_string_lossy().as_ref());
    assert_eq!(
        ads_acp::read_agy_profile_email(&host_cfg).as_deref(),
        Some("host.user@example.com")
    );

    // 2. Host default fallback to google_accounts.json (`active`)
    let fallback_gemini = temp.path().join("fallback-gemini");
    fs::create_dir_all(&fallback_gemini).expect("fallback dir");
    fs::write(
        fallback_gemini.join("google_accounts.json"),
        r#"{"active":"fallback.user@example.com","old":["older@example.com"]}"#,
    )
    .expect("write google_accounts");
    let fallback_cfg = AgyDriverConfig::default()
        .with_env("GEMINI_HOME", fallback_gemini.to_string_lossy().as_ref());
    assert_eq!(
        ads_acp::read_agy_profile_email(&fallback_cfg).as_deref(),
        Some("fallback.user@example.com")
    );

    // 3. Explicit host_gemini_dir override via antigravity-acp/antigravity-oauth-token fallback
    let legacy_dir = temp.path().join("legacy-acp");
    fs::create_dir_all(legacy_dir.join(ads_acp::AGY_APP_DATA_DIR_NAME)).expect("acp dir");
    fs::write(
        legacy_dir
            .join(ads_acp::AGY_APP_DATA_DIR_NAME)
            .join("antigravity-oauth-token"),
        r#"{"token":"legacy-secret","auth_method":"oauth-personal","id_token_email":"work@corp.example.com"}"#,
    )
    .expect("write legacy oauth token");
    let legacy_cfg = AgyDriverConfig::default().with_host_gemini_dir(&legacy_dir);
    assert_eq!(
        ads_acp::read_agy_profile_email(&legacy_cfg).as_deref(),
        Some("work@corp.example.com")
    );

    // 4. Malformed JSON or invalid email returns None cleanly
    let malformed_dir = temp.path().join("malformed");
    fs::create_dir_all(malformed_dir.join(AGY_HOST_CLI_DIR_NAME)).expect("malformed dir");
    fs::write(
        malformed_dir
            .join(AGY_HOST_CLI_DIR_NAME)
            .join("antigravity-oauth-token"),
        "{not-json",
    )
    .expect("write bad json");
    let malformed_cfg = AgyDriverConfig::default().with_host_gemini_dir(&malformed_dir);
    assert_eq!(ads_acp::read_agy_profile_email(&malformed_cfg), None);

    fs::write(
        malformed_dir
            .join(AGY_HOST_CLI_DIR_NAME)
            .join("antigravity-oauth-token"),
        r#"{"id_token_email":"not-an-email"}"#,
    )
    .expect("write invalid email");
    assert_eq!(ads_acp::read_agy_profile_email(&malformed_cfg), None);

    // Non-string unrelated email candidate (e.g. boolean active) must not break valid id_token_email
    fs::write(
        malformed_dir
            .join(AGY_HOST_CLI_DIR_NAME)
            .join("antigravity-oauth-token"),
        r#"{"active":true,"id_token_email":"mixed.types@example.com"}"#,
    )
    .expect("write mixed types");
    assert_eq!(
        ads_acp::read_agy_profile_email(&malformed_cfg).as_deref(),
        Some("mixed.types@example.com")
    );

    // 5. Missing directory returns None
    let missing_cfg = AgyDriverConfig::default().with_host_gemini_dir(temp.path().join("nope"));
    assert_eq!(ads_acp::read_agy_profile_email(&missing_cfg), None);
}

#[test]
fn normalize_agy_tier_and_extract_session_meta_cover_known_and_fallback_tiers() {
    assert_eq!(
        ads_acp::normalize_agy_tier(Some("free-tier"), Some("Google AI Free")).as_deref(),
        Some("Free")
    );
    assert_eq!(
        ads_acp::normalize_agy_tier(Some("g1-plus-tier"), Some("Google AI Plus")).as_deref(),
        Some("Plus")
    );
    assert_eq!(
        ads_acp::normalize_agy_tier(Some("g1-pro-tier"), Some("Google AI Pro")).as_deref(),
        Some("Pro")
    );
    assert_eq!(
        ads_acp::normalize_agy_tier(Some("g1-ultra-tier"), Some("Google AI Ultra")).as_deref(),
        Some("Ultra")
    );
    assert_eq!(
        ads_acp::normalize_agy_tier(Some("gemini-enterprise"), Some("Gemini Enterprise"))
            .as_deref(),
        Some("Enterprise")
    );
    // Avoid false match on "profile" containing substring "pro"
    assert_eq!(
        ads_acp::normalize_agy_tier(Some("profile-tier"), Some("Google AI Starter Tier"))
            .as_deref(),
        Some("Starter")
    );
    assert_eq!(
        ads_acp::normalize_agy_tier(Some("g1-preview-tier"), None).as_deref(),
        Some("Preview")
    );
    assert_eq!(ads_acp::normalize_agy_tier(None, None), None);

    let mut extra = Map::new();
    extra.insert(
        "_meta".to_string(),
        json!({
            "antigravity": {
                "tier": {
                    "id": "g1-pro-tier",
                    "name": "Google AI Pro"
                }
            }
        }),
    );
    assert_eq!(
        ads_acp::extract_agy_tier_from_session_extra(&extra).as_deref(),
        Some("Pro")
    );

    let empty = Map::new();
    assert_eq!(ads_acp::extract_agy_tier_from_session_extra(&empty), None);
}

#[test]
fn clear_host_agy_oauth_credentials_removes_tokens_and_preserves_host_state() {
    let temp = tempfile::tempdir().expect("temp dir");
    let host_gemini = temp.path().join("host-gemini");
    let host_cli = host_gemini.join(AGY_HOST_CLI_DIR_NAME);
    let legacy_acp = host_gemini.join(AGY_APP_DATA_DIR_NAME);
    let host_brain = host_cli.join("brain").join("conv-1");
    fs::create_dir_all(&host_brain).expect("create host brain");
    fs::create_dir_all(&legacy_acp).expect("create legacy acp");

    let oauth_file = host_cli.join("antigravity-oauth-token");
    let legacy_oauth_file = legacy_acp.join("antigravity-oauth-token");
    let settings_file = host_cli.join("settings.json");
    let brain_note = host_brain.join("note.txt");
    fs::write(
        &oauth_file,
        r#"{"token":"secret","id_token_email":"bye@example.com"}"#,
    )
    .expect("write oauth token");
    fs::write(&legacy_oauth_file, r#"{"token":"legacy"}"#).expect("write legacy token");
    fs::write(&settings_file, r#"{"theme":"dark"}"#).expect("write settings");
    fs::write(&brain_note, "keep-me").expect("write brain note");

    clear_host_agy_oauth_credentials(&host_gemini).expect("clear host creds");
    assert!(
        !oauth_file.exists(),
        "antigravity-cli/antigravity-oauth-token must be deleted on sign-out"
    );
    assert!(
        !legacy_oauth_file.exists(),
        "antigravity-acp/antigravity-oauth-token must be deleted on sign-out"
    );
    assert_eq!(
        fs::read_to_string(&settings_file).expect("settings preserved"),
        r#"{"theme":"dark"}"#
    );
    assert_eq!(
        fs::read_to_string(&brain_note).expect("brain note preserved"),
        "keep-me"
    );
}

#[test]
fn parse_agy_usage_quota_json_keeps_only_5h_and_weekly_and_discards_tokens() {
    let raw = serde_json::to_string(&json!({
        "conversation_id": "",
        "status": "SUCCESS",
        "num_turns": 0,
        "duration_seconds": 9.4,
        "usage": {
            "input_tokens": 12345,
            "output_tokens": 6789,
            "cached_tokens": 500,
            "total_cost_usd": 4.25
        },
        "response": "Gemini Models\tWeekly Limit Remaining\t86%\t2026-12-06T11:09:12Z",
        "command": {
            "name": "usage",
            "data": {
                "description": "Account quota summary",
                "groups": [
                    {
                        "name": "Gemini Models",
                        "description": "Models within this group: Gemini 4 Hydrogen, Gemini 3.8 Flash",
                        "buckets": [
                            {
                                "id": "gemini-weekly",
                                "name": "Weekly Limit Remaining",
                                "window": "weekly",
                                "remaining_fraction": 0.8612017035484314,
                                "reset_time": "2026-12-06T11:09:12Z"
                            },
                            {
                                "id": "gemini-daily",
                                "name": "Daily Limit",
                                "window": "daily",
                                "remaining_fraction": 0.5,
                                "reset_time": "2026-12-01T00:00:00Z"
                            },
                            {
                                "id": "gemini-5h",
                                "name": "Five Hour Limit Remaining",
                                "window": "5h",
                                "remaining_fraction": 0.6331926584243774,
                                "reset_time": "2026-11-30T03:58:31Z"
                            }
                        ]
                    },
                    {
                        "name": "Claude and GPT models",
                        "description": "Third-party models",
                        "buckets": [
                            {
                                "id": "3p-weekly",
                                "name": "Weekly Limit Remaining",
                                "window": "weekly",
                                "remaining_fraction": 1.0,
                                "reset_time": "2026-12-07T01:21:00Z"
                            },
                            {
                                "id": "3p-5h",
                                "name": "Five Hour Limit Remaining",
                                "window": "5h",
                                "remaining_fraction": 1.2,
                                "reset_time": "2026-11-30T06:21:00Z"
                            }
                        ]
                    },
                    {
                        "name": "Unsupported Window Only",
                        "buckets": [
                            {
                                "id": "other-1",
                                "name": "Monthly",
                                "window": "monthly",
                                "remaining_fraction": 0.9
                            }
                        ]
                    }
                ]
            }
        }
    }))
    .expect("serialize raw usage payload");

    let snapshot = parse_agy_usage_quota_json(&raw, 1_795_900_000_000).expect("parse usage quota");
    assert_eq!(snapshot.queried_at, 1_795_900_000_000);
    assert_eq!(snapshot.groups.len(), 2);

    assert_eq!(snapshot.groups[0].name, "Gemini Models");
    assert_eq!(
        snapshot.groups[0].description.as_deref(),
        Some("Models within this group: Gemini 4 Hydrogen, Gemini 3.8 Flash")
    );
    assert_eq!(snapshot.groups[0].buckets.len(), 2);
    // 5h sorted before weekly
    assert_eq!(snapshot.groups[0].buckets[0].window, "5h");
    assert_eq!(snapshot.groups[0].buckets[0].remaining_percent, 63);
    assert_eq!(
        snapshot.groups[0].buckets[0].reset_time.as_deref(),
        Some("2026-11-30T03:58:31Z")
    );
    assert_eq!(snapshot.groups[0].buckets[1].window, "weekly");
    assert_eq!(snapshot.groups[0].buckets[1].remaining_percent, 86);

    // Clamped >1.0 fraction to 100%
    assert_eq!(snapshot.groups[1].name, "Claude and GPT models");
    assert_eq!(snapshot.groups[1].buckets[0].window, "5h");
    assert_eq!(snapshot.groups[1].buckets[0].remaining_fraction, 1.0);
    assert_eq!(snapshot.groups[1].buckets[0].remaining_percent, 100);
    assert_eq!(snapshot.groups[1].buckets[1].window, "weekly");
    assert_eq!(snapshot.groups[1].buckets[1].remaining_percent, 100);

    // Serialized snapshot must never include token usage or cost keys.
    let encoded = serde_json::to_string(&snapshot).expect("encode snapshot");
    assert!(!encoded.contains("input_tokens"));
    assert!(!encoded.contains("output_tokens"));
    assert!(!encoded.contains("total_cost"));
    assert!(!encoded.contains("daily"));
    assert!(!encoded.contains("monthly"));

    // Leading non-JSON diagnostic noise before JSON payload still parses.
    let noisy = format!("warning: experimental feature enabled\n{raw}\n");
    let noisy_parsed = parse_agy_usage_quota_json(&noisy, 42).expect("parse noisy usage");
    assert_eq!(noisy_parsed.groups.len(), 2);

    // Non-success status, wrong command, and missing buckets fail cleanly.
    let err_status = parse_agy_usage_quota_json(
        r#"{"status":"ERROR","error":"Quota lookup failed","command":{"name":"usage","data":{"groups":[]}}}"#,
        1,
    )
    .expect_err("error status must fail");
    assert!(matches!(err_status, AgyUsageQuotaError::Failed(_)));

    let multiline_auth_err = parse_agy_usage_quota_json(
        r#"{"status":"ERROR","error":"Usage lookup aborted\nAuthentication required for this account"}"#,
        1,
    )
    .expect_err("multiline auth error status must classify as AuthenticationRequired");
    assert!(matches!(
        multiline_auth_err,
        AgyUsageQuotaError::AuthenticationRequired(_)
    ));

    let wrong_cmd = parse_agy_usage_quota_json(
        r#"{"status":"SUCCESS","command":{"name":"models","data":{"groups":[]}}}"#,
        1,
    )
    .expect_err("wrong command must fail");
    assert!(matches!(wrong_cmd, AgyUsageQuotaError::InvalidResponse(_)));

    let empty_buckets = parse_agy_usage_quota_json(
        r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[]}}}"#,
        1,
    )
    .expect_err("empty buckets must fail");
    assert!(matches!(
        empty_buckets,
        AgyUsageQuotaError::InvalidResponse(_)
    ));
}

#[cfg(unix)]
fn write_executable_script(path: &std::path::Path, content: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, content).expect("write script");
    let mut perms = fs::metadata(path).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).expect("chmod");
}

#[cfg(unix)]
#[tokio::test]
async fn query_agy_usage_quota_runs_official_cli_and_enforces_profile_isolation_and_guards() {
    let temp = tempfile::tempdir().expect("temp dir");
    let marker = temp.path().join("invoked.txt");
    let args_log = temp.path().join("args.json");
    let ok_script = temp.path().join("mock-agy-usage-ok.py");
    write_executable_script(
        &ok_script,
        &format!(
            r#"#!/usr/bin/env python3
import json, os, sys
with open("{marker}", "a") as fh:
    fh.write("called\n")
home = os.environ.get("HOME", "")
token_path = os.path.join(home, ".gemini", "antigravity-cli", "antigravity-oauth-token")
staged_token = None
if os.path.isfile(token_path):
    with open(token_path) as fh:
        staged_token = fh.read()
with open("{args_log}", "w") as fh:
    json.dump({{
        "argv": sys.argv[1:],
        "home": home,
        "gemini_home": os.environ.get("GEMINI_HOME"),
        "display": os.environ.get("DISPLAY"),
        "wayland": os.environ.get("WAYLAND_DISPLAY"),
        "browser": os.environ.get("BROWSER"),
        "disable_auto_update": os.environ.get("AGY_CLI_DISABLE_AUTO_UPDATE"),
        "staged_token": staged_token,
    }}, fh)
print(json.dumps({{
    "conversation_id": "",
    "status": "SUCCESS",
    "num_turns": 0,
    "usage": {{"input_tokens": 999}},
    "command": {{
        "name": "usage",
        "data": {{
            "groups": [
                {{
                    "name": "Gemini Models",
                    "description": "Gemini 4",
                    "buckets": [
                        {{
                            "id": "gemini-weekly",
                            "name": "Weekly Limit Remaining",
                            "window": "weekly",
                            "remaining_fraction": 0.8612,
                            "reset_time": "2026-12-06T11:09:12Z"
                        }},
                        {{
                            "id": "gemini-5h",
                            "name": "Five Hour Limit Remaining",
                            "window": "5h",
                            "remaining_fraction": 0.6331,
                            "reset_time": "2026-11-30T03:58:31Z"
                        }}
                    ]
                }}
            ]
        }}
    }}
}}))
"#,
            marker = marker.display(),
            args_log = args_log.display(),
        ),
    );

    // 1. Host-default runs exact official args with safe sanitized env and respects host_gemini_dir override.
    let fake_home = temp.path().join("fake-home");
    let fake_gemini = fake_home.join(".gemini");
    let fake_cli = fake_gemini.join(AGY_HOST_CLI_DIR_NAME);
    fs::create_dir_all(&fake_cli).expect("create fake host cli dir");
    fs::write(
        fake_cli.join("antigravity-oauth-token"),
        r#"{"token":"host-secret","id_token_email":"host@example.com"}"#,
    )
    .expect("write fake host token");

    let mut host_cfg = AgyDriverConfig::default()
        .with_binary(ok_script.to_string_lossy())
        .with_host_gemini_dir(&fake_gemini);
    host_cfg
        .extra_env
        .insert("DISPLAY".to_string(), ":0".to_string());
    host_cfg
        .extra_env
        .insert("WAYLAND_DISPLAY".to_string(), "wayland-0".to_string());
    host_cfg
        .extra_env
        .insert("BROWSER".to_string(), "firefox".to_string());
    host_cfg.probe_timeout = Duration::from_secs(10);

    let snapshot = query_agy_usage_quota(&host_cfg, temp.path())
        .await
        .expect("host-default usage query should succeed");
    assert!(marker.exists());
    assert_eq!(snapshot.groups.len(), 1);
    assert_eq!(snapshot.groups[0].buckets[0].window, "5h");
    assert_eq!(snapshot.groups[0].buckets[0].remaining_percent, 63);
    assert_eq!(snapshot.groups[0].buckets[1].window, "weekly");
    assert_eq!(snapshot.groups[0].buckets[1].remaining_percent, 86);

    let captured: Value =
        serde_json::from_str(&fs::read_to_string(&args_log).expect("read args log"))
            .expect("parse args log");
    assert_eq!(
        captured["argv"],
        json!(["-p", "/usage", "--output-format", "json"])
    );
    assert_eq!(captured["home"], json!(fake_home.to_string_lossy()));
    assert_eq!(
        captured["gemini_home"],
        json!(fake_gemini.to_string_lossy())
    );
    assert_eq!(
        captured["staged_token"],
        json!(r#"{"token":"host-secret","id_token_email":"host@example.com"}"#)
    );
    assert_eq!(captured["display"], Value::Null);
    assert_eq!(captured["wayland"], Value::Null);
    assert_eq!(captured["browser"], Value::Null);
    assert_eq!(captured["disable_auto_update"], json!("true"));

    // 3. Unauthenticated interactive login prompt aborts immediately (does not wait for timeout).
    let auth_script = temp.path().join("mock-agy-usage-auth.py");
    write_executable_script(
        &auth_script,
        r#"#!/usr/bin/env python3
import signal, sys, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
print("Authentication required. Please visit the URL to log in:", flush=True)
print("  https://accounts.google.com/o/oauth2/auth?response_type=code&state=s1", flush=True)
print("Waiting for authentication (timeout 60s)...", flush=True)
time.sleep(30)
"#,
    );
    let mut auth_cfg = AgyDriverConfig::default().with_binary(auth_script.to_string_lossy());
    auth_cfg.probe_timeout = Duration::from_secs(15);
    let started = std::time::Instant::now();
    let err = query_agy_usage_quota(&auth_cfg, temp.path())
        .await
        .expect_err("auth prompt must abort early");
    assert!(matches!(err, AgyUsageQuotaError::AuthenticationRequired(_)));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "auth prompt detection should abort well before timeout, elapsed={:?}",
        started.elapsed()
    );

    // 4. Exit code 2 (GEMINI_API_KEY) returns clean Unsupported error.
    let exit2_script = temp.path().join("mock-agy-usage-exit2.py");
    write_executable_script(
        &exit2_script,
        r#"#!/usr/bin/env python3
import sys
print("Usage quota is not supported when authenticating with GEMINI_API_KEY.", file=sys.stderr)
sys.exit(2)
"#,
    );
    let mut exit2_cfg = AgyDriverConfig::default().with_binary(exit2_script.to_string_lossy());
    exit2_cfg.probe_timeout = Duration::from_secs(10);
    let err = query_agy_usage_quota(&exit2_cfg, temp.path())
        .await
        .expect_err("exit code 2 must fail");
    assert!(matches!(err, AgyUsageQuotaError::Unsupported(_)));
    assert!(err.to_string().contains("GEMINI_API_KEY"));

    // 5. Timeout enforces ProcessGroupGuard SIGKILL even when child ignores SIGTERM.
    let hang_script = temp.path().join("mock-agy-usage-hang.py");
    write_executable_script(
        &hang_script,
        r#"#!/usr/bin/env python3
import signal, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
time.sleep(30)
"#,
    );
    let mut hang_cfg = AgyDriverConfig::default().with_binary(hang_script.to_string_lossy());
    hang_cfg.probe_timeout = Duration::from_millis(400);
    let started = std::time::Instant::now();
    let err = query_agy_usage_quota(&hang_cfg, temp.path())
        .await
        .expect_err("hanging CLI must time out");
    assert!(matches!(err, AgyUsageQuotaError::Timeout(_)));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "timeout cleanup should kill process group promptly, elapsed={:?}",
        started.elapsed()
    );
}

#[test]
fn normalizes_schedule_and_manage_task_lifecycle_and_strips_spoofed_extras() {
    use ads_acp::{
        AGY_ADS_HOST_SYSTEM_PROMPT_APPEND, AcpDriver, AgentCapabilities, InitializeResponse,
        TOOL_EXTRA_DETAIL, TOOL_EXTRA_SCHEDULE_CANCELLED, TOOL_EXTRA_SCHEDULE_WAIT_SECONDS,
        TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD,
    };

    let driver = AgyDriver::new(
        AgyDriverConfig::default().with_system_prompt_append(AGY_ADS_HOST_SYSTEM_PROMPT_APPEND),
    );

    // 1. Non-daemon one-shot schedule: in_progress tracks & formats without arming wait grace yet;
    // follow-up ToolCallUpdate(completed) without title/rawInput retains title & arms wait grace.
    let sched_start = driver
        .normalize_session_update(
            "sess-sched",
            SessionUpdate::ToolCall(ToolCallInfo {
                tool_call_id: "call-sched-1".to_string(),
                title: Some("Run schedule".to_string()),
                kind: Some("other".to_string()),
                status: Some("in_progress".to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: Some(json!({
                    "DurationSeconds": 180,
                    "TimerCondition": "any",
                    "Prompt": "Check background build status"
                })),
                raw_output: None,
                extra: Map::new(),
            }),
        )
        .expect("normalized schedule start");
    let SessionUpdate::ToolCall(start_info) = sched_start else {
        panic!("expected ToolCall");
    };
    assert_eq!(start_info.kind.as_deref(), Some("tool"));
    assert_eq!(start_info.title.as_deref(), Some("Schedule timer (3m)"));
    assert_eq!(
        start_info
            .extra
            .get(TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD),
        Some(&json!(true))
    );
    assert!(
        start_info
            .extra
            .get(TOOL_EXTRA_DETAIL)
            .and_then(Value::as_str)
            .is_some_and(|d| {
                d.contains("Condition: any") && d.contains("Check background build status")
            })
    );
    assert!(
        start_info
            .extra
            .get(TOOL_EXTRA_SCHEDULE_WAIT_SECONDS)
            .is_none(),
        "in_progress schedule must not arm wait grace before succeeding"
    );

    let sched_done = driver
        .normalize_session_update(
            "sess-sched",
            SessionUpdate::ToolCallUpdate(ToolCallInfo {
                tool_call_id: "call-sched-1".to_string(),
                title: None,
                kind: None,
                status: Some("completed".to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: None,
                raw_output: None,
                extra: Map::new(),
            }),
        )
        .expect("normalized schedule completion");
    let SessionUpdate::ToolCallUpdate(done_info) = sched_done else {
        panic!("expected ToolCallUpdate");
    };
    assert_eq!(done_info.kind.as_deref(), Some("tool"));
    assert_eq!(done_info.title.as_deref(), Some("Schedule timer (3m)"));
    assert_eq!(
        done_info
            .extra
            .get(TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD),
        Some(&json!(true))
    );
    assert_eq!(
        done_info.extra.get(TOOL_EXTRA_SCHEDULE_WAIT_SECONDS),
        Some(&json!(180))
    );

    // 2. Failed schedule must not arm wait grace.
    let _ = driver.normalize_session_update(
        "sess-sched",
        SessionUpdate::ToolCall(ToolCallInfo {
            tool_call_id: "call-sched-fail".to_string(),
            title: Some("Running schedule".to_string()),
            kind: Some("other".to_string()),
            status: Some("in_progress".to_string()),
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: Some(json!({ "DurationSeconds": 120 })),
            raw_output: None,
            extra: Map::new(),
        }),
    );
    let sched_failed = driver
        .normalize_session_update(
            "sess-sched",
            SessionUpdate::ToolCallUpdate(ToolCallInfo {
                tool_call_id: "call-sched-fail".to_string(),
                title: None,
                kind: None,
                status: Some("failed".to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: None,
                raw_output: None,
                extra: Map::new(),
            }),
        )
        .expect("normalized failed schedule");
    let SessionUpdate::ToolCallUpdate(failed_info) = sched_failed else {
        panic!("expected ToolCallUpdate");
    };
    assert_eq!(
        failed_info
            .extra
            .get(TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD),
        Some(&json!(true))
    );
    assert!(
        failed_info
            .extra
            .get(TOOL_EXTRA_SCHEDULE_WAIT_SECONDS)
            .is_none()
    );

    // 3. Daemon and cron schedules never arm watchdog wait grace.
    let daemon_cron = driver
        .normalize_session_update(
            "sess-sched",
            SessionUpdate::ToolCall(ToolCallInfo {
                tool_call_id: "call-sched-daemon".to_string(),
                title: Some("Run schedule".to_string()),
                kind: Some("other".to_string()),
                status: Some("completed".to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: Some(json!({
                    "CronExpression": "*/5 * * * *",
                    "IsDaemon": true,
                    "Prompt": "Poll"
                })),
                raw_output: None,
                extra: Map::new(),
            }),
        )
        .expect("daemon cron");
    let SessionUpdate::ToolCall(daemon_info) = daemon_cron else {
        panic!("expected ToolCall");
    };
    assert_eq!(
        daemon_info.title.as_deref(),
        Some("Schedule daemon cron (*/5 * * * *)")
    );
    assert!(
        daemon_info
            .extra
            .get(TOOL_EXTRA_SCHEDULE_WAIT_SECONDS)
            .is_none()
    );

    // 4. manage_task status vs kill normalization.
    let task_status = driver
        .normalize_session_update(
            "sess-sched",
            SessionUpdate::ToolCall(ToolCallInfo {
                tool_call_id: "call-mt-status".to_string(),
                title: Some("Run manage_task".to_string()),
                kind: Some("other".to_string()),
                status: Some("completed".to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: Some(json!({ "Action": "status", "TaskId": "task-42" })),
                raw_output: None,
                extra: Map::new(),
            }),
        )
        .expect("manage_task status");
    let SessionUpdate::ToolCall(status_info) = task_status else {
        panic!("expected ToolCall");
    };
    assert_eq!(status_info.kind.as_deref(), Some("tool"));
    assert_eq!(
        status_info.title.as_deref(),
        Some("Manage task: status (task-42)")
    );
    assert_eq!(
        status_info
            .extra
            .get(TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD),
        Some(&json!(true))
    );
    assert!(
        status_info
            .extra
            .get(TOOL_EXTRA_SCHEDULE_CANCELLED)
            .is_none()
    );

    let task_kill = driver
        .normalize_session_update(
            "sess-sched",
            SessionUpdate::ToolCall(ToolCallInfo {
                tool_call_id: "call-mt-kill".to_string(),
                title: Some("Running manage task".to_string()),
                kind: Some("other".to_string()),
                status: Some("completed".to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: Some(json!({ "Action": "kill", "TaskId": "task-42" })),
                raw_output: None,
                extra: Map::new(),
            }),
        )
        .expect("manage_task kill");
    let SessionUpdate::ToolCall(kill_info) = task_kill else {
        panic!("expected ToolCall");
    };
    assert_eq!(
        kill_info.title.as_deref(),
        Some("Manage task: kill (task-42)")
    );
    assert_eq!(
        kill_info.extra.get(TOOL_EXTRA_SCHEDULE_CANCELLED),
        Some(&json!(true))
    );

    // 5. Real shell commands are never misclassified and spoofed internal extras are stripped.
    let mut spoofed_extra = Map::new();
    spoofed_extra.insert(
        TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD.to_string(),
        json!(true),
    );
    spoofed_extra.insert(TOOL_EXTRA_SCHEDULE_WAIT_SECONDS.to_string(), json!(600));
    let shell_cmd = driver
        .normalize_session_update(
            "sess-sched",
            SessionUpdate::ToolCall(ToolCallInfo {
                tool_call_id: "call-shell-1".to_string(),
                title: Some("Run schedule".to_string()),
                kind: None,
                status: Some("completed".to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: Some(json!({ "CommandLine": "cargo test -p ads-acp" })),
                raw_output: None,
                extra: spoofed_extra,
            }),
        )
        .expect("shell command");
    let SessionUpdate::ToolCall(shell_info) = shell_cmd else {
        panic!("expected ToolCall");
    };
    assert_eq!(shell_info.kind.as_deref(), Some("execute"));
    assert!(
        shell_info
            .extra
            .get(TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD)
            .is_none()
    );
    assert!(
        shell_info
            .extra
            .get(TOOL_EXTRA_SCHEDULE_WAIT_SECONDS)
            .is_none()
    );

    // 6. Default host runtime system_prompt_append is injected only when advertised.
    let mut init_caps = AgentCapabilities::default();
    init_caps.extra.insert(
        "_meta".to_string(),
        json!({ "antigravity": { "systemPrompt": { "append": true } } }),
    );
    let init_with_support = InitializeResponse {
        protocol_version: 1,
        agent_info: None,
        agent_capabilities: init_caps,
        auth_methods: Vec::new(),
        extra: Map::new(),
    };
    let extra_params =
        driver.extra_session_new_params(&AcpSessionContext::default(), Some(&init_with_support));
    assert_eq!(
        extra_params["_meta"]["antigravity"]["systemPrompt"]["append"],
        json!(AGY_ADS_HOST_SYSTEM_PROMPT_APPEND)
    );

    // 7. Empty rawInput `{}` on ToolCallUpdate preserves cached schedule title/detail/wait_seconds.
    let _ = driver.normalize_session_update(
        "sess-edge",
        SessionUpdate::ToolCall(ToolCallInfo {
            tool_call_id: "call-empty-obj".to_string(),
            title: Some("Run schedule".to_string()),
            kind: Some("other".to_string()),
            status: Some("in_progress".to_string()),
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: Some(json!({ "DurationSeconds": 45, "Prompt": "Preserve me" })),
            raw_output: None,
            extra: Map::new(),
        }),
    );
    let empty_obj_done = driver
        .normalize_session_update(
            "sess-edge",
            SessionUpdate::ToolCallUpdate(ToolCallInfo {
                tool_call_id: "call-empty-obj".to_string(),
                title: None,
                kind: None,
                status: Some("succeeded".to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: Some(json!({})),
                raw_output: None,
                extra: Map::new(),
            }),
        )
        .expect("empty rawInput completion");
    let SessionUpdate::ToolCallUpdate(empty_obj_info) = empty_obj_done else {
        panic!("expected ToolCallUpdate");
    };
    assert_eq!(
        empty_obj_info.title.as_deref(),
        Some("Schedule timer (45s)")
    );
    assert_eq!(
        empty_obj_info.extra.get(TOOL_EXTRA_SCHEDULE_WAIT_SECONDS),
        Some(&json!(45))
    );
    assert_eq!(
        empty_obj_info.extra.get(TOOL_EXTRA_DETAIL),
        Some(&json!("Prompt: Preserve me"))
    );

    // 8. Blank tool_call_id never pollutes the tracker for subsequent blank-ID tools.
    let _ = driver.normalize_session_update(
        "sess-edge",
        SessionUpdate::ToolCall(ToolCallInfo {
            tool_call_id: "   ".to_string(),
            title: Some("Run schedule".to_string()),
            kind: Some("other".to_string()),
            status: Some("in_progress".to_string()),
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: Some(json!({ "DurationSeconds": 60 })),
            raw_output: None,
            extra: Map::new(),
        }),
    );
    let blank_other = driver
        .normalize_session_update(
            "sess-edge",
            SessionUpdate::ToolCall(ToolCallInfo {
                tool_call_id: " ".to_string(),
                title: Some("Read Cargo.toml".to_string()),
                kind: Some("read".to_string()),
                status: Some("completed".to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: None,
                raw_output: None,
                extra: Map::new(),
            }),
        )
        .expect("blank regular tool");
    let SessionUpdate::ToolCall(blank_other_info) = blank_other else {
        panic!("expected ToolCall");
    };
    assert_eq!(blank_other_info.title.as_deref(), Some("Read Cargo.toml"));
    assert!(
        blank_other_info
            .extra
            .get(TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD)
            .is_none()
    );

    // 9. kind="execute" is never misclassified, and late CommandLine evicts tracked entries.
    let exec_sched = driver
        .normalize_session_update(
            "sess-edge",
            SessionUpdate::ToolCall(ToolCallInfo {
                tool_call_id: "call-exec-sched".to_string(),
                title: Some("Run schedule".to_string()),
                kind: Some("execute".to_string()),
                status: Some("in_progress".to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: None,
                raw_output: None,
                extra: Map::new(),
            }),
        )
        .expect("execute kind");
    let SessionUpdate::ToolCall(exec_sched_info) = exec_sched else {
        panic!("expected ToolCall");
    };
    assert!(
        exec_sched_info
            .extra
            .get(TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD)
            .is_none()
    );

    let _ = driver.normalize_session_update(
        "sess-edge",
        SessionUpdate::ToolCall(ToolCallInfo {
            tool_call_id: "call-late-cmd".to_string(),
            title: Some("Run schedule".to_string()),
            kind: None,
            status: Some("in_progress".to_string()),
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: None,
            raw_output: None,
            extra: Map::new(),
        }),
    );
    let late_cmd = driver
        .normalize_session_update(
            "sess-edge",
            SessionUpdate::ToolCallUpdate(ToolCallInfo {
                tool_call_id: "call-late-cmd".to_string(),
                title: None,
                kind: None,
                status: Some("completed".to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: Some(json!({ "CommandLine": "./scripts/schedule.sh" })),
                raw_output: None,
                extra: Map::new(),
            }),
        )
        .expect("late command line");
    let SessionUpdate::ToolCallUpdate(late_cmd_info) = late_cmd else {
        panic!("expected ToolCallUpdate");
    };
    assert_eq!(late_cmd_info.kind.as_deref(), Some("execute"));
    assert_eq!(
        late_cmd_info.title.as_deref(),
        Some("./scripts/schedule.sh")
    );
    assert_eq!(
        late_cmd_info
            .extra
            .get(TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD),
        Some(&json!(false)),
        "late CommandLine eviction must explicitly clear prior suppression in bridge merge"
    );

    // 10. Oversized multi-line manage_task Action is bounded cleanly in title.
    let huge_action = format!("{}\nsecond-line", "a".repeat(200));
    let huge_mt = driver
        .normalize_session_update(
            "sess-edge",
            SessionUpdate::ToolCall(ToolCallInfo {
                tool_call_id: "call-huge-action".to_string(),
                title: Some("Run manage_task".to_string()),
                kind: Some("other".to_string()),
                status: Some("completed".to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: Some(json!({ "Action": huge_action, "TaskId": "t1" })),
                raw_output: None,
                extra: Map::new(),
            }),
        )
        .expect("huge action");
    let SessionUpdate::ToolCall(huge_mt_info) = huge_mt else {
        panic!("expected ToolCall");
    };
    let huge_title = huge_mt_info.title.as_deref().unwrap_or("");
    assert!(huge_title.starts_with("Manage task: "));
    assert!(!huge_title.contains('\n'));
    assert!(huge_title.chars().count() < 100);
}

#[test]
fn agy_verification_url_validation_and_extraction() {
    use ads_acp::{
        extract_agy_verification_from_text, extract_agy_verification_from_value,
        validate_agy_appeal_or_help_url, validate_agy_verification_url,
    };

    let valid_verify = "https://accounts.google.com/v3/signin/continue?plt=abc123&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini&sarp=1";
    assert_eq!(
        validate_agy_verification_url(valid_verify).as_deref(),
        Some(valid_verify)
    );
    assert_eq!(
        validate_agy_appeal_or_help_url("https://support.google.com/accounts?p=al_alert")
            .as_deref(),
        Some("https://support.google.com/accounts?p=al_alert")
    );

    // Reject OAuth login endpoints, non-HTTPS, ports, credentials, whitespace, and foreign hosts.
    assert!(
        validate_agy_verification_url(
            "https://accounts.google.com/o/oauth2/auth?response_type=code&state=s1"
        )
        .is_none()
    );
    assert!(
        validate_agy_verification_url("http://accounts.google.com/v3/signin/continue").is_none()
    );
    assert!(
        validate_agy_verification_url("https://accounts.google.com:8443/v3/signin/continue")
            .is_none()
    );
    assert!(
        validate_agy_verification_url("https://user@accounts.google.com/v3/signin/continue")
            .is_none()
    );
    assert!(validate_agy_verification_url("https://evil.example.com/v3/signin/continue").is_none());
    assert!(
        validate_agy_appeal_or_help_url("https://evil.example.com/accounts?p=al_alert").is_none()
    );

    // Structured Google RPC VALIDATION_REQUIRED JSON payload.
    let rpc_json = json!({
        "error": {
            "code": 403,
            "message": "Verify your account to continue.",
            "status": "PERMISSION_DENIED",
            "details": [
                {
                    "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                    "reason": "VALIDATION_REQUIRED",
                    "domain": "cloudcode-pa.googleapis.com",
                    "metadata": {
                        "validation_error_message": "Verify your account to continue.",
                        "validation_url_link_text": "Verify your account",
                        "validation_url": valid_verify,
                        "validation_learn_more_url": "https://support.google.com/accounts?p=al_alert"
                    }
                }
            ]
        }
    });
    let extracted = extract_agy_verification_from_value(&rpc_json).expect("extract from rpc json");
    assert_eq!(extracted.url, valid_verify);
    assert_eq!(extracted.link_text.as_deref(), Some("Verify your account"));
    assert_eq!(
        extracted.message.as_deref(),
        Some("Verify your account to continue.")
    );
    assert_eq!(
        extracted.learn_more_url.as_deref(),
        Some("https://support.google.com/accounts?p=al_alert")
    );

    // Multi-block CLI text picks the freshest trailing URL and preserves learn_more_url.
    let newer_verify = "https://accounts.google.com/v3/signin/continue?plt=fresher999&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini";
    let combined_log = format!(
        "I1210 18:20:47.717 http_helpers.go:1080] Failed request: {}\n\
         E1210 18:20:49.159 printmode.go:298] Print mode: eligibility check failed: Your current account is not eligible for Antigravity. Verify your account to continue.\n\n\
         Alternatively, try signing in with another personal Google account.\n\n\
         Please verify your account in your browser to continue:\n{}\n",
        serde_json::to_string_pretty(&rpc_json).unwrap(),
        newer_verify
    );
    let latest = extract_agy_verification_from_text(&combined_log).expect("extract latest");
    assert_eq!(latest.url, newer_verify);
    assert_eq!(
        latest.learn_more_url.as_deref(),
        Some("https://support.google.com/accounts?p=al_alert")
    );
    assert!(
        latest
            .message
            .as_deref()
            .is_some_and(|m| m.contains("Verify your account")),
        "expected clean message without glog noise, got {:?}",
        latest.message
    );

    // Unrelated plain text with a Google URL but no verification cue must not match.
    assert!(
        extract_agy_verification_from_text(
            "See https://accounts.google.com/v3/signin/continue?plt=unrelated"
        )
        .is_none()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn agy_usage_and_acp_extract_verification_challenge_and_isolate_log_offsets() {
    use ads_acp::{
        AcpPromptRequest, AcpSession, AcpSessionConfig, AcpSessionContext,
        AutoDenyPermissionHandler, extract_agy_verification_from_pid_log,
        parse_agy_usage_quota_json,
    };

    let temp = tempfile::tempdir().expect("temp dir");
    let fake_home = temp.path().join("home");
    let fake_gemini = fake_home.join(".gemini");
    let cli_dir = fake_gemini.join("antigravity-cli");
    let log_dir = cli_dir.join("log");
    fs::create_dir_all(&log_dir).expect("log dir");
    fs::write(
        cli_dir.join("antigravity-oauth-token"),
        r#"{"id_token_email":"verify-me@example.com"}"#,
    )
    .expect("token meta");

    let verify_url = "https://accounts.google.com/v3/signin/continue?plt=usageToken42&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini";

    // 1. `/usage` JSON envelope error preserves verification link instead of stripping URL lines.
    let err_envelope = json!({
        "status": "ERROR",
        "error": format!(
            "Eligibility check failed: Your current account is not eligible for Antigravity. Verify your account to continue.\n\nPlease verify your account in your browser to continue:\n{verify_url}"
        )
    });
    let parsed_err = parse_agy_usage_quota_json(&err_envelope.to_string(), 1_700_000_000_000)
        .expect_err("verification envelope must fail");
    match parsed_err {
        AgyUsageQuotaError::VerificationRequired(challenge) => {
            assert_eq!(challenge.url, verify_url);
            assert!(
                challenge
                    .message
                    .as_deref()
                    .is_some_and(|m| m.contains("Verify your account"))
            );
        }
        other => panic!("expected VerificationRequired, got {other:?}"),
    }

    // 2. `/usage` non-zero CLI exit with verification URL on stderr returns VerificationRequired.
    let usage_script = temp.path().join("mock-agy-usage-verify.py");
    write_executable_script(
        &usage_script,
        &format!(
            r#"#!/usr/bin/env python3
import sys
print("Eligibility check failed: Your current account is not eligible for Antigravity. Verify your account to continue.", file=sys.stderr)
print("", file=sys.stderr)
print("Please verify your account in your browser to continue:", file=sys.stderr)
print("{verify_url}", file=sys.stderr)
sys.exit(1)
"#
        ),
    );
    let mut usage_cfg = AgyDriverConfig::default()
        .with_binary(usage_script.to_string_lossy())
        .with_host_gemini_dir(&fake_gemini);
    usage_cfg.probe_timeout = Duration::from_secs(10);
    let err = query_agy_usage_quota(&usage_cfg, temp.path())
        .await
        .expect_err("usage verification must fail");
    match err {
        AgyUsageQuotaError::VerificationRequired(challenge) => {
            assert_eq!(challenge.url, verify_url);
        }
        other => panic!("expected VerificationRequired, got {other:?}"),
    }

    // 3. ACP subprocess probe + prompt log-offset fallback + prose false-positive guard.
    let acp_script = temp.path().join("mock-agy-acp-verify.py");
    write_executable_script(
        &acp_script,
        r#"#!/usr/bin/env python3
import json, os, pathlib, sys

pid = os.getpid()
gemini = pathlib.Path(os.environ["GEMINI_HOME"])
log_dir = gemini / "antigravity-cli" / "log"
log_dir.mkdir(parents=True, exist_ok=True)
log_file = log_dir / f"acp-server-20261211_073000-{pid}.log"

def append_validation_log(plt_token):
    payload = {
        "error": {
            "code": 403,
            "message": "Verify your account to continue.",
            "status": "PERMISSION_DENIED",
            "details": [{
                "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                "reason": "VALIDATION_REQUIRED",
                "metadata": {
                    "validation_error_message": "Verify your account to continue.",
                    "validation_url_link_text": "Verify your account",
                    "validation_url": f"https://accounts.google.com/v3/signin/continue?plt={plt_token}&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini",
                    "validation_learn_more_url": "https://support.google.com/accounts?p=al_alert"
                }
            }]
        }
    }
    with open(log_file, "a", encoding="utf-8") as fh:
        fh.write("I1211 07:30:01.000 1 http_helpers.go:1080] Failed request: " + json.dumps(payload) + "\n")
        fh.flush()

mode = os.environ.get("MOCK_VERIFY_MODE", "probe_bg")

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    req = json.loads(raw)
    rid = req.get("id")
    method = req.get("method")
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "Antigravity ACP Server", "version": "1.5.24"},
                "agentCapabilities": {"loadSession": True},
                "authMethods": [{"id": "oauth-personal", "name": "Log in with Google"}]
            }
        }
    elif method == "session/new":
        if mode == "probe_fail":
            append_validation_log("probeFailPlt")
            resp = {
                "jsonrpc": "2.0",
                "id": rid,
                "error": {
                    "code": -32000,
                    "message": "PERMISSION_DENIED (code 403): Verify your account to continue."
                }
            }
        else:
            if mode == "probe_bg":
                append_validation_log("probeBgPlt")
            resp = {
                "jsonrpc": "2.0",
                "id": rid,
                "result": {
                    "sessionId": "sess-verify-1",
                    "configOptions": [{
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "currentValue": "gemini-4-neon",
                        "options": [{"value": "gemini-4-neon", "name": "Gemini 4 Neon"}]
                    }]
                }
            }
    elif method == "session/prompt":
        prompt_text = ""
        for block in req.get("params", {}).get("prompt", []):
            if block.get("type") == "text":
                prompt_text += block.get("text", "")
        if "prose-discussion" in prompt_text:
            # Normal assistant prose mentioning VALIDATION_REQUIRED must never false-positive.
            notif = {
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-verify-1",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "Here is how VALIDATION_REQUIRED and Verify your account to continue. work in Google RPC."}
                    }
                }
            }
            print(json.dumps(notif), flush=True)
            resp = {"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}}
        elif "rpc-verify" in prompt_text:
            append_validation_log("turnFreshPlt")
            resp = {
                "jsonrpc": "2.0",
                "id": rid,
                "error": {
                    "code": -32000,
                    "message": "PERMISSION_DENIED (code 403): Verify your account to continue."
                }
            }
        else:
            # Error without new log entry after previous turn's log must NOT return stale URL.
            resp = {
                "jsonrpc": "2.0",
                "id": rid,
                "error": {
                    "code": -32000,
                    "message": "PERMISSION_DENIED (code 403): Verify your account to continue."
                }
            }
    else:
        resp = {"jsonrpc": "2.0", "id": rid, "result": {}}
    print(json.dumps(resp), flush=True)
"#,
    );

    // 3a. Background probe VALIDATION_REQUIRED preserves Ready + models and surfaces verification.
    let probe_bg_cfg = AgyDriverConfig::default()
        .with_binary(acp_script.to_string_lossy())
        .with_host_gemini_dir(&fake_gemini)
        .with_env("MOCK_VERIFY_MODE", "probe_bg");
    let bg_result = probe_agy_runtime(&probe_bg_cfg, temp.path()).await;
    assert_eq!(bg_result.status, AgyProbeStatus::Ready);
    assert_eq!(bg_result.models.len(), 1);
    assert_eq!(
        bg_result.verification.as_ref().map(|v| v.url.as_str()),
        Some(
            "https://accounts.google.com/v3/signin/continue?plt=probeBgPlt&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini"
        )
    );

    // 3b. Blocking probe failure upgrades to VerificationRequired and retains account_email.
    let probe_fail_cfg = AgyDriverConfig::default()
        .with_binary(acp_script.to_string_lossy())
        .with_host_gemini_dir(&fake_gemini)
        .with_env("MOCK_VERIFY_MODE", "probe_fail");
    let fail_result = probe_agy_runtime(&probe_fail_cfg, temp.path()).await;
    assert_eq!(fail_result.status, AgyProbeStatus::VerificationRequired);
    assert_eq!(
        fail_result.account_email.as_deref(),
        Some("verify-me@example.com")
    );
    assert_eq!(
        fail_result.verification.as_ref().map(|v| v.url.as_str()),
        Some(
            "https://accounts.google.com/v3/signin/continue?plt=probeFailPlt&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini"
        )
    );

    // 3c. Live session: prose discussion succeeds, rpc-verify extracts fresh PID log URL,
    // and subsequent error without new log bytes does NOT leak stale URL from prior turn.
    let live_cfg = AgyDriverConfig::default()
        .with_binary(acp_script.to_string_lossy())
        .with_host_gemini_dir(&fake_gemini)
        .with_env("MOCK_VERIFY_MODE", "probe_bg");
    let driver: Arc<dyn ads_acp::AcpDriver> = Arc::new(AgyDriver::new(live_cfg.clone()));
    let launch_ctx = AcpLaunchContext {
        session_key: "verify-live".to_string(),
        workspace_root: temp.path().to_path_buf(),
        working_directory: None,
        env: HashMap::new(),
    };
    let session_ctx = AcpSessionContext {
        session_key: "verify-live".to_string(),
        workspace_root: temp.path().to_path_buf(),
        working_directory: None,
        mcp_servers: Vec::new(),
    };
    let session = AcpSession::spawn(
        driver,
        &launch_ctx,
        Arc::new(AutoDenyPermissionHandler),
        AcpSessionConfig::default(),
    )
    .await
    .expect("spawn session");
    session.initialize().await.expect("init");
    session
        .new_session(&session_ctx)
        .await
        .expect("new_session");
    assert!(
        extract_agy_verification_from_pid_log(&live_cfg, session.transport().pid(), 0).is_some()
    );

    // Turn 1: prose discussing VALIDATION_REQUIRED succeeds cleanly.
    let prose_turn = session
        .prompt(AcpPromptRequest::text("cm-prose", "prose-discussion"))
        .await
        .expect("prose discussion must not false-positive");
    assert!(prose_turn.response_text.contains("VALIDATION_REQUIRED"));

    // Turn 2: RPC error + fresh log entry upgrades to VerificationRequired with turnFreshPlt.
    let rpc_err = session
        .prompt(AcpPromptRequest::text("cm-verify", "rpc-verify"))
        .await
        .expect_err("rpc-verify must fail with VerificationRequired");
    let details = rpc_err
        .verification_details()
        .expect("must classify as VerificationRequired");
    assert!(
        details.url.contains("plt=turnFreshPlt"),
        "url={}",
        details.url
    );
    assert!(!rpc_err.is_retryable());

    // Turn 3: RPC error WITHOUT new log bytes must NOT reuse stale turnFreshPlt from Turn 2.
    let stale_err = session
        .prompt(AcpPromptRequest::text("cm-stale", "stale-check"))
        .await
        .expect_err("stale check fails");
    assert!(
        !stale_err.is_verification_required(),
        "must not leak stale verification URL from prior turn: {stale_err:?}"
    );

    session.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn agy_verification_review_regressions_supervisor_graceful_close_parser_and_probe_error_fallback()
 {
    use ads_acp::{
        AcpDriver, AcpError, AcpPromptRequest, AcpSessionSupervisor, AcpSupervisorConfig,
        AutoDenyPermissionHandler, SupervisedSessionRequest, extract_agy_verification_from_text,
        extract_agy_verification_from_value, validate_agy_verification_url,
    };

    // 1. Parser edge cases:
    //    - reject /.well-known and bare root on accounts.google.com
    //    - preserve outer error.message instead of clobbering with DEFAULT_VERIFICATION_MESSAGE
    //    - keep scanning details after ErrorInfo so trailing google.rpc.Help populates learn_more_url
    //    - ignore unrelated trailing accounts.google.com URL without local cue after structured JSON
    //    - support `=` prefix and snake_case `verification_url` in JSON extraction
    assert!(
        validate_agy_verification_url(
            "https://accounts.google.com/.well-known/openid-configuration"
        )
        .is_none()
    );
    assert!(validate_agy_verification_url("https://accounts.google.com/").is_none());

    let verify_url = "https://accounts.google.com/v3/signin/continue?plt=structuredPlt&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini";
    let help_after_info = json!({
        "error": {
            "code": 403,
            "message": "Custom account verification notice from Google.",
            "status": "PERMISSION_DENIED",
            "details": [
                {
                    "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                    "reason": "VALIDATION_REQUIRED",
                    "metadata": {
                        "validation_url": verify_url,
                        "validation_url_link_text": "Verify now"
                    }
                },
                {
                    "@type": "type.googleapis.com/google.rpc.Help",
                    "links": [
                        {
                            "description": "Learn more",
                            "url": "https://support.google.com/accounts?p=help_after"
                        }
                    ]
                }
            ]
        }
    });
    let parsed_help =
        extract_agy_verification_from_value(&help_after_info).expect("extract with trailing Help");
    assert_eq!(parsed_help.url, verify_url);
    assert_eq!(
        parsed_help.message.as_deref(),
        Some("Custom account verification notice from Google.")
    );
    assert_eq!(
        parsed_help.learn_more_url.as_deref(),
        Some("https://support.google.com/accounts?p=help_after")
    );

    let json_then_unrelated = format!(
        "payload={{\"verification_url\":\"{verify_url}\"}}\n{}\ninfo: fetched https://accounts.google.com/.well-known/openid-configuration and https://accounts.google.com/ServiceLogin?unrelated=1\n",
        "x".repeat(700)
    );
    let parsed_text = extract_agy_verification_from_text(&json_then_unrelated)
        .expect("structured JSON with = prefix and verification_url");
    assert_eq!(parsed_text.url, verify_url);

    // 2. AgyDriver::enrich_error must NOT reclassify graceful shutdown as VerificationRequired,
    //    even if process-lifetime stderr_tail contained verification text; non-graceful exits still upgrade.
    let temp = tempfile::tempdir().expect("temp dir");
    let fake_home = temp.path().join("home");
    let fake_gemini = fake_home.join(".gemini");
    let cli_dir = fake_gemini.join("antigravity-cli");
    let log_dir = cli_dir.join("log");
    fs::create_dir_all(&log_dir).expect("log dir");
    fs::write(
        cli_dir.join("antigravity-oauth-token"),
        r#"{"id_token_email":"resume-user@example.com"}"#,
    )
    .expect("token meta");

    let stderr_with_verify = format!(
        "Eligibility check failed: Verify your account to continue.\nPlease verify your account in your browser to continue:\n{verify_url}\n"
    );
    let driver = AgyDriver::new(AgyDriverConfig::default().with_host_gemini_dir(&fake_gemini));
    let graceful_closed = driver.enrich_error(
        AcpError::Closed {
            exit_code: Some(0),
            graceful: true,
            stderr_tail: Some(stderr_with_verify.clone()),
        },
        None,
        None,
    );
    assert!(
        matches!(graceful_closed, AcpError::Closed { graceful: true, .. }),
        "graceful shutdown must stay Closed, got {graceful_closed:?}"
    );
    let crash_closed = driver.enrich_error(
        AcpError::Closed {
            exit_code: Some(1),
            graceful: false,
            stderr_tail: Some(stderr_with_verify),
        },
        None,
        None,
    );
    assert!(
        crash_closed.is_verification_required(),
        "non-graceful crash with verification stderr should upgrade, got {crash_closed:?}"
    );

    // 3. AcpSessionSupervisor must NOT fall back to session/new when session/resume or session/load
    //    fails with AcpError::VerificationRequired.
    let new_calls_file = temp.path().join("session-new-calls.txt");
    let resume_script = temp.path().join("mock-agy-resume-verify.py");
    write_executable_script(
        &resume_script,
        &format!(
            r#"#!/usr/bin/env python3
import json, os, pathlib, sys

new_calls = pathlib.Path({new_calls:?})
mode = os.environ.get("MOCK_MODE", "resume_verify")
log_dir = pathlib.Path(os.environ.get("HOME", "")) / ".gemini" / "antigravity-cli" / "log"
log_dir.mkdir(parents=True, exist_ok=True)
log_file = log_dir / f"acp-server-test-{{os.getpid()}}.log"

verify_url = "https://accounts.google.com/v3/signin/continue?plt=resumePlt77&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini"

def write_verify_log():
    payload = {{
        "error": {{
            "code": 403,
            "message": "Verify your account before starting.",
            "status": "PERMISSION_DENIED",
            "details": [{{
                "reason": "VALIDATION_REQUIRED",
                "metadata": {{
                    "validation_url": verify_url,
                    "validation_url_link_text": "Verify your account"
                }}
            }}]
        }}
    }}
    with log_file.open("a", encoding="utf-8") as fh:
        fh.write(json.dumps(payload) + "\n")
        fh.flush()

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    req = json.loads(raw)
    rid = req.get("id")
    method = req.get("method")
    if method == "initialize":
        if mode == "probe_startup_log_then_new_fail":
            # Logged during initialize (BEFORE session/new snapshots log_offset).
            write_verify_log()
        resp = {{
            "jsonrpc": "2.0",
            "id": rid,
            "result": {{
                "protocolVersion": 1,
                "agentInfo": {{"name": "Antigravity ACP Server", "version": "1.5.24"}},
                "agentCapabilities": {{
                    "loadSession": True,
                    "sessionCapabilities": {{"resume": {{}}}}
                }},
                "authMethods": [{{"id": "oauth-personal", "name": "Log in with Google"}}]
            }}
        }}
    elif method in ("session/resume", "session/load"):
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
                            "validation_url": verify_url,
                            "validation_url_link_text": "Verify your account"
                        }}
                    }}]
                }}
            }}
        }}
    elif method == "session/new":
        if mode == "probe_startup_log_then_new_fail":
            resp = {{
                "jsonrpc": "2.0",
                "id": rid,
                "error": {{
                    "code": -32603,
                    "message": "PERMISSION_DENIED (code 403): account eligibility denied."
                }}
            }}
        else:
            with new_calls.open("a", encoding="utf-8") as fh:
                fh.write("called\n")
            resp = {{
                "jsonrpc": "2.0",
                "id": rid,
                "result": {{"sessionId": "unexpected-new-session"}}
            }}
    else:
        resp = {{"jsonrpc": "2.0", "id": rid, "result": {{}}}}
    print(json.dumps(resp), flush=True)
"#,
            new_calls = new_calls_file.to_string_lossy()
        ),
    );

    let resume_cfg = AgyDriverConfig::default()
        .with_binary(resume_script.to_string_lossy())
        .with_host_gemini_dir(&fake_gemini)
        .with_env("MOCK_MODE", "resume_verify");
    let supervisor = AcpSessionSupervisor::new(
        Arc::new(AgyDriver::new(resume_cfg)),
        Arc::new(AutoDenyPermissionHandler),
        AcpSupervisorConfig::default(),
    );
    let mut resume_req = SupervisedSessionRequest::new("lane-verify-resume", temp.path());
    resume_req.preferred_session_id = Some("preserved-session-123".to_string());
    let err = supervisor
        .run_turn(resume_req, AcpPromptRequest::text("cm-resume", "retry"))
        .await
        .expect_err("resume verification error must fail without falling back to session/new");
    assert!(
        err.is_verification_required(),
        "expected VerificationRequired on session/resume, got {err:?}"
    );
    let mut load_req = SupervisedSessionRequest::new("lane-verify-load", temp.path());
    load_req.preferred_session_id = Some("preserved-session-456".to_string());
    load_req.prefer_load = true;
    let load_err = supervisor
        .run_turn(load_req, AcpPromptRequest::text("cm-load", "retry"))
        .await
        .expect_err("load verification error must fail without falling back to session/new");
    assert!(
        load_err.is_verification_required(),
        "expected VerificationRequired on session/load, got {load_err:?}"
    );
    assert!(
        !new_calls_file.exists(),
        "supervisor must NOT fall back to session/new on VerificationRequired"
    );
    supervisor.shutdown_all().await;

    // 4. probe_agy_runtime error branch recovers VALIDATION_REQUIRED written during startup/initialize
    //    even when session/new fails with a generic 403 after log_offset was snapshotted.
    let probe_err_cfg = AgyDriverConfig::default()
        .with_binary(resume_script.to_string_lossy())
        .with_host_gemini_dir(&fake_gemini)
        .with_env("MOCK_MODE", "probe_startup_log_then_new_fail");
    let probe_err_res = probe_agy_runtime(&probe_err_cfg, temp.path()).await;
    assert_eq!(probe_err_res.status, AgyProbeStatus::VerificationRequired);
    assert_eq!(
        probe_err_res.account_email.as_deref(),
        Some("resume-user@example.com")
    );
    assert!(
        probe_err_res
            .verification
            .as_ref()
            .is_some_and(|v| v.url.contains("plt=resumePlt77")),
        "expected startup PID log verification fallback: {probe_err_res:?}"
    );
}
