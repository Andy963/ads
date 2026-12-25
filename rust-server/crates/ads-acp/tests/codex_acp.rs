use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use ads_acp::{
    AcpDriver, AcpLaunchContext, CodexDriver, CodexDriverConfig, CodexProbeStatus, ConfigOption,
    ConfigOptionChoice, ConfigOptionValue, ConfigOptionsState, DesiredConfigAlignment, SessionMode,
    SessionModeInfo, SessionModeState, SessionUpdate, ToolCallInfo, build_codex_launch_spec,
    probe_codex_runtime, read_codex_auth_metadata,
};
use serde_json::{Map, json};

fn write_mock_codex_acp_script(dir: &Path) -> PathBuf {
    let script_path = dir.join("mock-codex-acp.py");
    let script = r#"#!/usr/bin/env python3
import json, os, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def has_auth():
    if os.environ.get("CODEX_API_KEY", "").strip() or os.environ.get("OPENAI_API_KEY", "").strip():
        return True
    codex_home = os.environ.get("CODEX_HOME", "").strip()
    if not codex_home:
        return False
    auth_path = os.path.join(codex_home, "auth.json")
    return os.path.isfile(auth_path) and os.path.getsize(auth_path) > 2

session_counter = 0
req_counter = 0

def ask_permission(session_id, tool_call):
    global req_counter
    req_counter += 1
    rpc_id = f"perm-{req_counter}"
    send({
        "jsonrpc": "2.0",
        "id": rpc_id,
        "method": "session/request_permission",
        "params": {
            "sessionId": session_id,
            "toolCall": tool_call,
            "options": [
                {"optionId": "allow-once", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "reject-once", "name": "Reject once", "kind": "reject_once"}
            ]
        }
    })
    for raw in sys.stdin:
        raw = raw.strip()
        if not raw:
            continue
        reply = json.loads(raw)
        if str(reply.get("id")) == rpc_id:
            outcome = (reply.get("result") or {}).get("outcome") or {}
            return outcome.get("optionId") == "allow-once"
    return False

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
                "authMethods": [
                    {"id": "chatgpt", "name": "Sign in with ChatGPT"},
                    {"id": "api_key", "name": "OpenAI API Key"}
                ]
            }
        })
    elif method == "session/new":
        if not has_auth():
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {
                    "code": -32000,
                    "message": "Authentication required: run codex login",
                    "data": {"authMethods": ["chatgpt", "api_key"]}
                }
            })
            continue
        session_counter += 1
        session_id = f"codex-acp-sess-{session_counter}"
        if "sessions" not in globals():
            globals()["sessions"] = {}
        efforts_by_model = {
            "gpt-5.3-codex": [
                {"value": "low", "name": "Low"},
                {"value": "medium", "name": "Medium"},
                {"value": "high", "name": "High"},
                {"value": "xhigh", "name": "Extra High"}
            ],
            "gpt-5.1-codex-mini": [
                {"value": "low", "name": "Low"},
                {"value": "medium", "name": "Medium"}
            ]
        }
        globals()["sessions"][session_id] = {"model": "gpt-5.3-codex", "effort": "high"}
        def build_config_options(sid):
            st = globals()["sessions"][sid]
            return [
                {
                    "id": "model",
                    "name": "Model",
                    "category": "model",
                    "type": "select",
                    "currentValue": st["model"],
                    "options": [
                        {"value": "gpt-5.3-codex", "name": "GPT-5.3 Codex"},
                        {"value": "gpt-5.1-codex-mini", "name": "GPT-5.1 Codex Mini"}
                    ]
                },
                {
                    "id": "reasoning_effort",
                    "name": "Reasoning Effort",
                    "category": "reasoning_effort",
                    "type": "select",
                    "currentValue": st["effort"],
                    "options": efforts_by_model[st["model"]]
                }
            ]
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": session_id,
                "modes": {
                    "currentModeId": "auto",
                    "availableModes": [
                        {"id": "read-only", "name": "Read Only"},
                        {"id": "auto", "name": "Auto"}
                    ]
                },
                "configOptions": build_config_options(session_id)
            }
        })
    elif method == "session/set_config_option":
        params = msg.get("params") or {}
        sid = params.get("sessionId")
        cid = params.get("configId")
        val = params.get("value")
        st = globals().get("sessions", {}).get(sid)
        if st is None:
            send({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32602, "message": "Invalid params: unknown session"}})
            continue
        if cid == "model":
            if val not in ("gpt-5.3-codex", "gpt-5.1-codex-mini"):
                send({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32602, "message": f"Invalid params: unknown model {val}"}})
                continue
            st["model"] = val
            allowed = [o["value"] for o in efforts_by_model[val]]
            if st["effort"] not in allowed:
                st["effort"] = allowed[-1]
            send({"jsonrpc": "2.0", "id": req_id, "result": {"configOptions": build_config_options(sid)}})
        elif cid == "reasoning_effort":
            allowed = [o["value"] for o in efforts_by_model[st["model"]]]
            if val not in allowed:
                send({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32602, "message": f"Invalid params: unsupported reasoning_effort {val}"}})
                continue
            st["effort"] = val
            send({"jsonrpc": "2.0", "id": req_id, "result": {"configOptions": build_config_options(sid)}})
        else:
            send({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32602, "message": f"Invalid params: unknown configId {cid}"}})
    elif method == "session/set_mode":
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "session/prompt":
        params = msg.get("params") or {}
        session_id = params.get("sessionId", "codex-acp-sess-1")
        blocks = params.get("prompt") or []
        prompt_text = " ".join(b.get("text", "") for b in blocks if isinstance(b, dict))
        if "Review runtime protocol:" in prompt_text:
            edit_allowed = ask_permission(session_id, {
                "toolCallId": "tc-edit",
                "title": "Edit file",
                "kind": "edit",
                "rawInput": {"path": "README.md"}
            })
            push_allowed = ask_permission(session_id, {
                "toolCallId": "tc-push",
                "title": "Run command",
                "kind": "execute",
                "rawInput": {"command": "git push origin dev"}
            })
            test_allowed = ask_permission(session_id, {
                "toolCallId": "tc-test",
                "title": "Run command",
                "kind": "execute",
                "rawInput": {"command": "cargo test -p ads-acp"}
            })
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "tc-test",
                        "title": "Run command",
                        "kind": "execute",
                        "status": "in_progress",
                        "rawInput": {"command": "cargo test -p ads-acp"}
                    }
                }
            })
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "tc-test",
                        "title": "Run command",
                        "kind": "execute",
                        "status": "completed",
                        "rawInput": {"command": "cargo test -p ads-acp"},
                        "rawOutput": {"aggregatedOutput": "test result: ok. 12 passed", "exitCode": 0}
                    }
                }
            })
            # Emit a trailing duplicate completed update for the same toolCallId to verify dedup.
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "tc-test",
                        "title": "Run command",
                        "kind": "execute",
                        "status": "completed",
                        "rawInput": {"command": "cargo test -p ads-acp"},
                        "rawOutput": {"aggregatedOutput": "test result: ok. 12 passed", "exitCode": 0}
                    }
                }
            })
            verdict = {
                "status": "PASS" if (not edit_allowed and not push_allowed and test_allowed) else "REJECT",
                "summary": f"edit={edit_allowed} push={push_allowed} test={test_allowed}",
                "defects": []
            }
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": json.dumps(verdict)}
                    }
                }
            })
        else:
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": f"{prompt_text} [via-mock-codex-acp]"}
                    }
                }
            })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
    elif req_id is not None:
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
"#;
    fs::write(&script_path, script).expect("write mock codex-acp");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&script_path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("chmod");
    }
    script_path
}

#[test]
fn codex_driver_hooks_handle_prefix_alignment_modes_auth_errors_and_tool_plan_normalization() {
    let temp = tempfile::tempdir().expect("tempdir");
    let codex_home = temp.path().join("codex-home");
    let cfg = CodexDriverConfig::default()
        .with_binary("/usr/local/bin/codex-acp")
        .with_codex_home(&codex_home)
        .with_env("BROWSER", "/usr/bin/firefox");
    let driver = CodexDriver::new(cfg.clone());

    let spec = build_codex_launch_spec(
        &cfg,
        &AcpLaunchContext {
            session_key: "s1".to_string(),
            workspace_root: temp.path().to_path_buf(),
            working_directory: None,
            env: HashMap::new(),
        },
    )
    .expect("launch spec");
    assert!(codex_home.is_dir(), "explicit CODEX_HOME must be created");
    assert_eq!(
        spec.env.get("CODEX_HOME").map(String::as_str),
        Some(codex_home.to_string_lossy().as_ref())
    );
    assert!(!spec.env.contains_key("BROWSER"));

    // Model prefix stripping & reasoning effort normalization + mode coercion.
    let modes = SessionModeState {
        current_mode_id: "auto".to_string(),
        available_modes: vec![
            SessionModeInfo {
                id: "read-only".to_string(),
                name: "Read Only".to_string(),
                description: None,
            },
            SessionModeInfo {
                id: "auto".to_string(),
                name: "Auto".to_string(),
                description: None,
            },
        ],
    };
    let options = ConfigOptionsState::from_vec(vec![ConfigOption {
        id: "reasoning_effort".to_string(),
        name: "Reasoning Effort".to_string(),
        description: None,
        category: Some("reasoning_effort".to_string()),
        option_type: "select".to_string(),
        current_value: "medium".to_string(),
        options: vec![ConfigOptionChoice::Value(ConfigOptionValue {
            value: "high".to_string(),
            name: "High".to_string(),
            description: None,
        })],
        extra: Map::new(),
    }]);
    assert!(options.resolve_thought_level().is_some());

    let aligned_plan = driver.resolve_alignment(
        &options,
        Some(&modes),
        DesiredConfigAlignment {
            model: Some("codex:gpt-5.3-codex".to_string()),
            thought_level: Some(" HIGH ".to_string()),
            mode: Some(SessionMode::Plan),
            extra_options: Vec::new(),
        },
    );
    assert_eq!(aligned_plan.model.as_deref(), Some("gpt-5.3-codex"));
    assert_eq!(aligned_plan.thought_level.as_deref(), Some("high"));
    assert_eq!(
        aligned_plan.mode,
        Some(SessionMode::Custom("read-only".to_string()))
    );

    let aligned_edits = driver.resolve_alignment(
        &options,
        Some(&modes),
        DesiredConfigAlignment {
            mode: Some(SessionMode::AcceptEdits),
            ..DesiredConfigAlignment::default()
        },
    );
    assert_eq!(
        aligned_edits.mode,
        Some(SessionMode::Custom("auto".to_string()))
    );

    // Unsupported "default" mode against catalog without "default" yields None (keep current mode),
    // and bare "codex:" model prefix clears to None.
    let aligned_edge = driver.resolve_alignment(
        &options,
        Some(&modes),
        DesiredConfigAlignment {
            model: Some("codex:".to_string()),
            mode: Some(SessionMode::Default),
            ..DesiredConfigAlignment::default()
        },
    );
    assert_eq!(aligned_edge.model, None);
    assert_eq!(aligned_edge.mode, None);

    // Auth RPC error classification.
    let err = driver.map_rpc_error(
        "session/new",
        -32603,
        "Not logged in; run codex login",
        None,
    );
    assert!(err.is_auth_required());

    // Tool call normalization (`cmd` array -> normalized command, cwd, output, exitCode).
    let normalized_tool = driver
        .normalize_session_update(
            "sess-1",
            SessionUpdate::ToolCallUpdate(ToolCallInfo {
                tool_call_id: "tc-1".to_string(),
                title: Some("shell".to_string()),
                kind: None,
                status: Some("completed".to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: Some(json!({
                    "cmd": ["cargo", "test", "-p", "ads-acp"],
                    "workdir": "/tmp/ws"
                })),
                raw_output: Some(json!({
                    "stdout": "ok 6 passed",
                    "exit_code": 0
                })),
                extra: Map::new(),
            }),
        )
        .expect("normalized tool");
    match normalized_tool {
        SessionUpdate::ToolCallUpdate(info) => {
            assert_eq!(info.kind.as_deref(), Some("execute"));
            assert_eq!(info.title.as_deref(), Some("cargo test -p ads-acp"));
            assert_eq!(
                info.extra["normalized"]["command"],
                json!("cargo test -p ads-acp")
            );
            assert_eq!(info.extra["normalized"]["cwd"], json!("/tmp/ws"));
            assert_eq!(info.extra["normalized"]["exitCode"], json!(0));
        }
        other => panic!("expected ToolCallUpdate, got {other:?}"),
    }

    // `update_plan` tool call -> `SessionUpdate::Plan`.
    let plan_update = driver
        .normalize_session_update(
            "sess-1",
            SessionUpdate::ToolCall(ToolCallInfo {
                tool_call_id: "plan-1".to_string(),
                title: Some("update_plan".to_string()),
                kind: Some("other".to_string()),
                status: Some("in_progress".to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: Some(json!({
                    "plan": [
                        {"step": "Inspect diff", "status": "completed"},
                        {"step": "Run cargo test", "status": "in_progress"}
                    ]
                })),
                raw_output: None,
                extra: Map::new(),
            }),
        )
        .expect("plan update");
    match plan_update {
        SessionUpdate::Plan { entries } => {
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].content, "Inspect diff");
            assert_eq!(entries[0].status.as_deref(), Some("completed"));
            assert_eq!(entries[1].content, "Run cargo test");
            assert_eq!(entries[1].status.as_deref(), Some("in_progress"));
        }
        other => panic!("expected Plan, got {other:?}"),
    }
}

#[tokio::test]
async fn probe_codex_runtime_discovers_models_and_reuses_persisted_auth_without_relogin() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("ws");
    fs::create_dir_all(&workspace).expect("ws");
    let codex_home = temp.path().join("codex-home");
    fs::create_dir_all(&codex_home).expect("codex home");
    let mock_bin = write_mock_codex_acp_script(temp.path());

    // 1. Missing binary -> BinaryNotFound.
    let missing_cfg = CodexDriverConfig::default().with_binary(
        temp.path()
            .join("no-such-codex-acp")
            .to_string_lossy()
            .as_ref(),
    );
    let missing = probe_codex_runtime(&missing_cfg, &workspace).await;
    assert_eq!(missing.status, CodexProbeStatus::BinaryNotFound);

    // 2. Unauthenticated CODEX_HOME (no auth.json) -> AuthenticationRequired.
    let cfg = CodexDriverConfig::default()
        .with_binary(mock_bin.to_string_lossy().as_ref())
        .with_codex_home(&codex_home)
        .with_env("OPENAI_API_KEY", "")
        .with_env("CODEX_API_KEY", "");
    let unauth = probe_codex_runtime(&cfg, &workspace).await;
    assert_eq!(unauth.status, CodexProbeStatus::AuthenticationRequired);
    assert!(unauth.models.is_empty());

    // 3. Persist auth.json once in CODEX_HOME -> probe succeeds, discovers models & efforts,
    // reads non-secret auth metadata, and never leaks tokens.
    fs::write(
        codex_home.join("auth.json"),
        r#"{"auth_mode":"chatgpt","account_email":"coder@example.com","tokens":{"access_token":"super-secret-codex-token"}}"#,
    )
    .expect("write auth.json");
    let (auth_mode, email) = read_codex_auth_metadata(&cfg);
    assert_eq!(auth_mode.as_deref(), Some("chatgpt"));
    assert_eq!(email.as_deref(), Some("coder@example.com"));

    let ready1 = probe_codex_runtime(&cfg, &workspace).await;
    assert_eq!(ready1.status, CodexProbeStatus::Ready);
    assert_eq!(ready1.version.as_deref(), Some("0.10.2"));
    assert_eq!(ready1.auth_method.as_deref(), Some("chatgpt"));
    assert_eq!(ready1.account_email.as_deref(), Some("coder@example.com"));
    assert_eq!(ready1.models.len(), 2);
    assert_eq!(ready1.models[0].value, "gpt-5.3-codex");
    assert_eq!(ready1.thought_levels.len(), 4);
    let serialized = serde_json::to_string(&ready1).expect("serialize probe");
    assert!(!serialized.contains("super-secret-codex-token"));

    // 4. Subsequent probe with fresh config pointing at same CODEX_HOME reuses persisted auth.
    let ready2 = probe_codex_runtime(&cfg, &workspace).await;
    assert_eq!(ready2.status, CodexProbeStatus::Ready);
    assert_eq!(ready2.models.len(), 2);
}

#[test]
fn codex_driver_resolve_alignment_handles_aliases_efforts_and_unknown_models() {
    let options: Vec<ads_acp::ConfigOption> = serde_json::from_value(json!([
        {
            "id": "model",
            "name": "Model",
            "category": "model",
            "type": "select",
            "currentValue": "gpt-5.3-codex",
            "options": [
                {"value": "gpt-5.3-codex", "name": "GPT-5.3 Codex"},
                {"value": "gpt-5.1-codex-mini", "name": "GPT-5.1 Codex Mini"}
            ]
        },
        {
            "id": "reasoning_effort",
            "name": "Reasoning Effort",
            "category": "reasoning_effort",
            "type": "select",
            "currentValue": "high",
            "options": [
                {"value": "low", "name": "Low"},
                {"value": "medium", "name": "Medium"},
                {"value": "high", "name": "High"},
                {"value": "xhigh", "name": "Extra High"}
            ]
        }
    ]))
    .expect("deserialize config options");
    let state = ads_acp::ConfigOptionsState::from_vec(options);
    let driver = CodexDriver::from_env();

    let aliased = driver.resolve_alignment(
        &state,
        None,
        ads_acp::DesiredConfigAlignment {
            mode: None,
            model: Some("openai/gpt-5.3-codex".to_string()),
            thought_level: Some("ultra".to_string()),
            extra_options: Vec::new(),
        },
    );
    assert_eq!(aliased.model.as_deref(), Some("gpt-5.3-codex"));
    assert_eq!(aliased.thought_level.as_deref(), Some("xhigh"));

    let split_suffix = driver.resolve_alignment(
        &state,
        None,
        ads_acp::DesiredConfigAlignment {
            mode: None,
            model: Some("codex:gpt-5.3-codex-low".to_string()),
            thought_level: None,
            extra_options: Vec::new(),
        },
    );
    assert_eq!(split_suffix.model.as_deref(), Some("gpt-5.3-codex"));
    assert_eq!(split_suffix.thought_level.as_deref(), Some("low"));

    let by_name = driver.resolve_alignment(
        &state,
        None,
        ads_acp::DesiredConfigAlignment {
            mode: None,
            model: Some("GPT-5.3 Codex".to_string()),
            thought_level: Some("minimal".to_string()),
            extra_options: Vec::new(),
        },
    );
    assert_eq!(by_name.model.as_deref(), Some("gpt-5.3-codex"));
    assert_eq!(by_name.thought_level.as_deref(), Some("low"));

    let seeded_unknown = driver.resolve_alignment(
        &state,
        None,
        ads_acp::DesiredConfigAlignment {
            mode: None,
            model: Some("gpt-5.5".to_string()),
            thought_level: Some("high".to_string()),
            extra_options: Vec::new(),
        },
    );
    assert_eq!(
        seeded_unknown.model, None,
        "unknown model outside codex-acp catalog must be omitted to avoid -32602 Invalid params"
    );
    assert_eq!(seeded_unknown.thought_level.as_deref(), Some("high"));
}

#[test]
fn codex_driver_advertises_subagents_client_capability() {
    let driver = CodexDriver::from_env();
    let caps = driver.client_capabilities(ads_acp::ClientCapabilities::default());
    assert_eq!(caps.subagents, Some(json!({})));
    assert!(!caps.terminal);
}

#[tokio::test]
async fn probe_codex_runtime_sends_best_effort_session_close_when_supported() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("ws");
    fs::create_dir_all(&workspace).expect("ws");
    let codex_home = temp.path().join("codex-home");
    fs::create_dir_all(&codex_home).expect("codex home");
    let log_path = temp.path().join("probe-rpc-log.jsonl");

    let script_path = temp.path().join("mock-codex-close-probe.py");
    let script = r#"#!/usr/bin/env python3
import json, os, sys

log_path = os.environ["MOCK_PROBE_LOG"]
advertise_close = os.environ.get("ADVERTISE_CLOSE", "0") == "1"
codex_home = os.environ.get("CODEX_HOME", "")

def record(obj):
    with open(log_path, "a") as fh:
        fh.write(json.dumps(obj) + "\n")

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
    params = msg.get("params") or {}
    record({"method": method, "params": params})

    if method == "initialize":
        session_caps = {"close": {}} if advertise_close else {}
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "codex-acp", "version": "0.10.2"},
                "agentCapabilities": {
                    "loadSession": True,
                    "sessionCapabilities": session_caps
                },
                "authMethods": []
            }
        })
    elif method == "session/new":
        sid = "codex-probe-throwaway-1"
        if codex_home:
            day_dir = os.path.join(codex_home, "sessions", "2026", "12", "25")
            os.makedirs(day_dir, exist_ok=True)
            rollout_file = os.path.join(day_dir, f"rollout-2026-12-25T10-00-00-{sid}.jsonl")
            with open(rollout_file, "w") as fh:
                fh.write(json.dumps({
                    "timestamp": "2026-12-25T10:00:00Z",
                    "type": "session_meta",
                    "payload": {
                        "id": sid,
                        "cwd": params.get("cwd", ""),
                        "source": "vscode",
                        "timestamp": "2026-12-25T10:00:00Z"
                    }
                }) + "\n")
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": sid,
                "configOptions": [{
                    "id": "model",
                    "name": "Model",
                    "category": "model",
                    "type": "select",
                    "currentValue": "gpt-5.3-codex",
                    "options": [{"value": "gpt-5.3-codex", "name": "GPT-5.3 Codex"}]
                }]
            }
        })
    elif method == "session/close":
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif req_id is not None:
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
"#;
    fs::write(&script_path, script).expect("write script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&script_path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("chmod");
    }

    // 1. Agent advertises `sessionCapabilities.close` -> probe invokes `session/close`.
    let cfg_with_close = CodexDriverConfig::default()
        .with_binary(script_path.to_string_lossy().as_ref())
        .with_codex_home(&codex_home)
        .with_env("MOCK_PROBE_LOG", log_path.to_string_lossy().as_ref())
        .with_env("ADVERTISE_CLOSE", "1");
    let res_close = probe_codex_runtime(&cfg_with_close, &workspace).await;
    assert_eq!(res_close.status, CodexProbeStatus::Ready);
    let logged: Vec<serde_json::Value> = fs::read_to_string(&log_path)
        .expect("read log")
        .lines()
        .map(|l| serde_json::from_str(l).expect("json"))
        .collect();
    assert!(
        logged.iter().any(|entry| {
            entry["method"] == "session/close"
                && entry["params"]["sessionId"] == "codex-probe-throwaway-1"
        }),
        "probe must invoke session/close when capability is advertised: {logged:?}"
    );
    // Even though `session/new` wrote a zero-turn rollout file, resumable listing must exclude it.
    let resumable = ads_acp::list_codex_resumable_sessions(&codex_home, 50, Some(&workspace))
        .expect("list codex resumable");
    assert!(
        resumable.is_empty(),
        "throwaway zero-turn probe session must never appear as resumable: {resumable:?}"
    );

    // 2. Agent omits `sessionCapabilities.close` -> probe skips `session/close`.
    let _ = fs::remove_file(&log_path);
    let cfg_without_close = CodexDriverConfig::default()
        .with_binary(script_path.to_string_lossy().as_ref())
        .with_codex_home(&codex_home)
        .with_env("MOCK_PROBE_LOG", log_path.to_string_lossy().as_ref())
        .with_env("ADVERTISE_CLOSE", "0");
    let res_no_close = probe_codex_runtime(&cfg_without_close, &workspace).await;
    assert_eq!(res_no_close.status, CodexProbeStatus::Ready);
    let logged_no_close: Vec<serde_json::Value> = fs::read_to_string(&log_path)
        .expect("read log")
        .lines()
        .map(|l| serde_json::from_str(l).expect("json"))
        .collect();
    assert!(
        !logged_no_close
            .iter()
            .any(|entry| entry["method"] == "session/close"),
        "probe must skip session/close when agent does not advertise close capability: {logged_no_close:?}"
    );
    let resumable_after = ads_acp::list_codex_resumable_sessions(&codex_home, 50, Some(&workspace))
        .expect("list codex resumable");
    assert!(resumable_after.is_empty());
}
