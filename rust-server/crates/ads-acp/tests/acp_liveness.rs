use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ads_acp::{
    ACP_THREAD_NAMESPACE, AcpDriver, AcpError, AcpLaunchContext, AcpPromptRequest, AcpPromptRunner,
    AcpPromptRunnerConfig, AcpSession, AcpSessionConfig, AcpSessionContext, AcpSessionSupervisor,
    AcpSupervisorConfig, AcpTransportConfig, AgyDriver, AgyDriverConfig,
    AutoApprovePermissionHandler, CodexDriver, CodexDriverConfig, GenericAcpDriver,
    SessionAttachMode, SupervisedSessionRequest, VerificationRequiredDetails,
};
use ads_runtime::{LaneTurn, LaneTurnKey, LaneTurnKind, PromptQueueRunner, PromptRunContext};
use ads_state::{StateDb, WEB_ACOPILOT_NAMESPACE};
use rusqlite::{OptionalExtension, params};
use serde_json::{Map, Value, json};
use tempfile::TempDir;

const MOCK_LIVENESS_SCRIPT: &str = r#"#!/usr/bin/env python3
import json
import os
import sys
import threading
import time

session_counter = 0
state_file = os.environ.get("MOCK_STATE_FILE")
hang_resume = os.environ.get("MOCK_HANG_RESUME") == "1"

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def record(event):
    if not state_file:
        return
    with open(state_file, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(event) + "\n")

def send_update(session_id, update):
    send({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": session_id,
            "update": update,
        },
    })

def handle_prompt(req_id, session_id, prompt_text):
    lines = [line.strip() for line in prompt_text.splitlines() if line.strip()]
    active_line = lines[-1] if lines else ""
    if "tool_pause_pass" in prompt_text:
        send_update(session_id, {
            "sessionUpdate": "tool_call",
            "toolCallId": "tc-long-1",
            "title": "cargo test -p ads-acp",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {"command": "cargo test -p ads-acp"},
        })
        time.sleep(0.35)
        send_update(session_id, {
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-long-1",
            "title": "cargo test -p ads-acp",
            "kind": "execute",
            "status": "completed",
            "rawInput": {"command": "cargo test -p ads-acp"},
            "rawOutput": {"exitCode": 0, "stdout": "test result: ok"},
        })
        if "review_mode" in prompt_text:
            body = json.dumps({
                "status": "PASS",
                "summary": "Verified after silent tool run",
                "defects": [],
            })
        else:
            body = "Tool finished cleanly"
        send_update(session_id, {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": body},
        })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
        return

    if active_line == "unknown_keepalive":
        for idx in range(5):
            time.sleep(0.07)
            send_update(session_id, {
                "sessionUpdate": "vendor_progress_heartbeat",
                "seq": idx,
            })
        send_update(session_id, {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "Alive through unknown frames"},
        })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
        return

    if active_line == "hang_after_tool":
        send_update(session_id, {
            "sessionUpdate": "tool_call",
            "toolCallId": "tc-done-1",
            "title": "echo ok",
            "kind": "execute",
            "status": "in_progress",
        })
        time.sleep(0.05)
        send_update(session_id, {
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-done-1",
            "title": "echo ok",
            "kind": "execute",
            "status": "completed",
        })
        # Now genuinely stall with no active tools; ignore cancel to exercise recycle.
        time.sleep(10)
        return

    if "hang_silent" in prompt_text:
        time.sleep(10)
        return

    send_update(session_id, {
        "sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": "OK:" + session_id},
    })
    send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}
    if method:
        record({"method": method, "pid": os.getpid()})

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "mock-liveness", "version": "1.0.0"},
                "agentCapabilities": {
                    "loadSession": True,
                    "sessionCapabilities": {"resume": {}},
                },
                "authMethods": [],
            },
        })
    elif method == "session/new":
        session_counter += 1
        sid = f"sess-{os.getpid()}-{session_counter}"
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": sid,
                "modes": {
                    "currentModeId": "default",
                    "availableModes": [
                        {"id": "default", "name": "Default"},
                        {"id": "accept-edits", "name": "Accept Edits"},
                        {"id": "plan", "name": "Plan"},
                    ],
                },
                "configOptions": [
                    {
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": "mock-model",
                        "options": [{"value": "mock-model", "name": "Mock Model"}],
                    }
                ],
            },
        })
    elif method == "session/resume":
        if hang_resume:
            # Stall forever so supervisor hits lifecycle_rpc_timeout and recycles.
            continue
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"sessionId": params.get("sessionId", "sess-resumed")},
        })
    elif method == "session/set_mode":
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "session/set_config_option":
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "session/prompt":
        sid = params.get("sessionId", "")
        blocks = params.get("prompt") or []
        text = "\n".join(b.get("text", "") for b in blocks if b.get("type") == "text")
        threading.Thread(target=handle_prompt, args=(req_id, sid, text), daemon=True).start()
    elif method == "session/cancel":
        record({"cancelled": params.get("sessionId")})
"#;

fn write_mock_script(dir: &TempDir, name: &str) -> PathBuf {
    let path = dir.path().join(name);
    fs::write(&path, MOCK_LIVENESS_SCRIPT).expect("write mock script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).expect("chmod");
    }
    path
}

fn lane_turn(
    id: i64,
    client_msg_id: &str,
    history_key: &str,
    workspace: &str,
    text: &str,
) -> LaneTurn {
    let mut payload = Map::new();
    payload.insert("text".to_string(), json!(text));
    LaneTurn {
        key: LaneTurnKey::PromptQueue(id),
        kind: LaneTurnKind::UserPrompt,
        client_message_id: client_msg_id.to_string(),
        auth_user_id: "user-1".to_string(),
        user_id: 1,
        session_id: "proj-1".to_string(),
        chat_session_id: "acopilot".to_string(),
        history_key: history_key.to_string(),
        logical_history_key: history_key.to_string(),
        lane_namespace: WEB_ACOPILOT_NAMESPACE.to_string(),
        lane_generation: 1,
        workspace_root: workspace.to_string(),
        payload,
        history_display_text: None,
        created_at: 1_700_000_000_000 + id,
        started_at: None,
    }
}

fn read_saved_acp_session_id(db: &StateDb, history_key: &str) -> Option<String> {
    let conn = db.connect().expect("conn");
    conn.query_row(
        "SELECT value FROM kv_state WHERE namespace = ?1 AND key LIKE ?2",
        params![ACP_THREAD_NAMESPACE, format!("{history_key}::%")],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .expect("query kv_state")
}

#[tokio::test]
async fn acp_inactivity_watchdog_pauses_for_tools_tracks_unknown_frames_and_recycles_on_stall() {
    let temp = TempDir::new().expect("temp dir");
    let script = write_mock_script(&temp, "mock_liveness.py");
    let workspace = temp.path().join("ws");
    fs::create_dir_all(&workspace).expect("ws");
    let workspace_str = workspace.to_string_lossy().to_string();
    let db = StateDb::open(temp.path().join("state.db")).expect("db");

    let driver: Arc<dyn AcpDriver> = Arc::new(GenericAcpDriver::new(
        "mock-liveness",
        script.to_string_lossy().to_string(),
    ));
    let mut sup_cfg = AcpSupervisorConfig::default();
    sup_cfg.session.cancel_drain_timeout = Duration::from_millis(150);
    let runner = AcpPromptRunner::new(
        db.clone(),
        AcpPromptRunnerConfig::new(driver)
            .with_agent_id("mock-liveness")
            .with_supervisor_config(sup_cfg)
            .with_idle_timeout(Some(Duration::from_millis(150))),
    );

    // 1. Silent 350ms tool execution (> 150ms idle timeout) must NOT time out.
    let tool_events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let tool_events_h = Arc::clone(&tool_events);
    let tool_out = runner
        .run_lane_turn(
            lane_turn(
                1,
                "cm-tool-pause",
                "user-1::proj-1::tool-pause",
                &workspace_str,
                "tool_pause_pass",
            ),
            PromptRunContext::new(Arc::new(move |ev| {
                tool_events_h.lock().expect("evs").push(ev);
            })),
        )
        .await
        .expect("run tool turn");
    assert!(
        tool_out.ok,
        "expected tool pause to prevent timeout: {:?}",
        tool_out.error
    );
    let result_ev = tool_events
        .lock()
        .expect("evs")
        .iter()
        .find(|ev| ev["type"] == "result")
        .cloned()
        .expect("result event");
    assert_eq!(result_ev["output"], json!("Tool finished cleanly"));

    // 2. Repeated unknown session/update frames (emitting zero ADS UI events) must keep turn alive.
    let unknown_events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let unknown_events_h = Arc::clone(&unknown_events);
    let unknown_out = runner
        .run_lane_turn(
            lane_turn(
                2,
                "cm-unknown",
                "user-1::proj-1::unknown",
                &workspace_str,
                "unknown_keepalive",
            ),
            PromptRunContext::new(Arc::new(move |ev| {
                unknown_events_h.lock().expect("evs").push(ev);
            })),
        )
        .await
        .expect("run unknown keepalive turn");
    assert!(
        unknown_out.ok,
        "expected unknown wire frames to refresh liveness: {:?}",
        unknown_out.error
    );

    // 3. Genuine silence AFTER a tool completes MUST fire watchdog, omit persisting session_id,
    //    and recycle the wedged subprocess.
    let stall_key = "user-1::proj-1::stall";
    let stall_events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let stall_events_h = Arc::clone(&stall_events);
    let stall_out = runner
        .run_lane_turn(
            lane_turn(3, "cm-stall", stall_key, &workspace_str, "hang_after_tool"),
            PromptRunContext::new(Arc::new(move |ev| {
                stall_events_h.lock().expect("evs").push(ev);
            })),
        )
        .await
        .expect("run stalled turn");
    assert!(
        !stall_out.ok,
        "stalled turn after tool completion must time out"
    );
    let err_ev = stall_events
        .lock()
        .expect("evs")
        .iter()
        .find(|ev| ev["type"] == "error")
        .cloned()
        .expect("error event");
    assert_eq!(err_ev["errorInfo"]["code"], json!("acp_timeout"));
    assert!(
        read_saved_acp_session_id(&db, stall_key).is_none(),
        "timed-out turn must not persist a stale ACP session_id"
    );

    // Subsequent turn on the same lane must start cleanly on a fresh process (not resuming stalled session).
    let recovery_evs = Arc::new(Mutex::new(Vec::<Value>::new()));
    let recovery_evs_h = Arc::clone(&recovery_evs);
    let recovery_out = runner
        .run_lane_turn(
            lane_turn(
                4,
                "cm-recover",
                stall_key,
                &workspace_str,
                "hello after stall",
            ),
            PromptRunContext::new(Arc::new(move |ev| {
                recovery_evs_h.lock().expect("evs").push(ev);
            })),
        )
        .await
        .expect("run recovery turn");
    assert!(
        recovery_out.ok,
        "lane must recover cleanly after watchdog recycles stalled process: {:?}",
        recovery_out.error
    );
    let recovery_result = recovery_evs
        .lock()
        .expect("evs")
        .iter()
        .find(|ev| ev["type"] == "result")
        .cloned()
        .expect("recovery result event");
    assert_eq!(recovery_result["contextMode"], json!("fresh"));
    runner.shutdown().await;
}

#[tokio::test]
async fn acp_supervisor_recycles_and_falls_back_to_new_session_on_resume_timeout() {
    let temp = TempDir::new().expect("temp dir");
    let script = write_mock_script(&temp, "mock_resume_timeout.py");
    let state_file = temp.path().join("events.jsonl");

    let driver: Arc<dyn AcpDriver> = Arc::new(
        GenericAcpDriver::new("mock-resume-timeout", script.to_string_lossy().to_string())
            .with_env("MOCK_HANG_RESUME", "1")
            .with_env("MOCK_STATE_FILE", state_file.to_string_lossy().to_string()),
    );
    let sup_cfg = AcpSupervisorConfig {
        session: AcpSessionConfig {
            transport: AcpTransportConfig {
                rpc_timeout: Duration::from_secs(3),
                lifecycle_rpc_timeout: Duration::from_secs(3),
                graceful_exit_timeout: Duration::from_millis(150),
                term_exit_timeout: Duration::from_millis(150),
            },
            ..AcpSessionConfig::default()
        },
        fallback_to_new_on_resume_error: true,
        ..AcpSupervisorConfig::default()
    };
    let supervisor =
        AcpSessionSupervisor::new(driver, Arc::new(AutoApprovePermissionHandler), sup_cfg);

    let req = SupervisedSessionRequest::new("lane-resume-timeout", temp.path())
        .with_preferred_session_id("stale-wedged-session");
    let result = supervisor
        .run_turn(req, AcpPromptRequest::text("m1", "hello"))
        .await
        .expect("resume timeout should recycle subprocess and fall back to session/new");

    assert_eq!(
        result.attach_mode,
        SessionAttachMode::CreatedAfterResumeFallback
    );
    assert!(result.turn.response_text.starts_with("OK:sess-"));

    let logged = fs::read_to_string(&state_file).expect("read state file");
    let pids: Vec<u64> = logged
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|ev| ev["method"] == "initialize")
        .filter_map(|ev| ev["pid"].as_u64())
        .collect();
    assert_eq!(
        pids.len(),
        2,
        "expected timed-out resume subprocess to be recycled into a fresh subprocess, got pids={pids:?}"
    );
    assert_ne!(pids[0], pids[1]);
    supervisor.shutdown_all().await;
}

#[test]
fn drivers_do_not_misclassify_transient_32000_rpc_errors_as_auth_required() {
    let agy = AgyDriver::new(AgyDriverConfig::default());
    let codex = CodexDriver::new(CodexDriverConfig::default());

    for driver in [&agy as &dyn AcpDriver, &codex as &dyn AcpDriver] {
        let auth_err = driver.map_rpc_error(
            "initialize",
            -32000,
            "Authentication required",
            Some(json!({ "authMethods": [] })),
        );
        assert!(auth_err.is_auth_required());

        let transient_msg_err = driver.map_rpc_error(
            "session/prompt",
            -32000,
            "HTTP 503 Service Unavailable",
            None,
        );
        assert!(
            !transient_msg_err.is_auth_required(),
            "transient 503 -32000 must not be misclassified as auth required: {transient_msg_err:?}"
        );

        let transient_payload_err = driver.map_rpc_error(
            "session/prompt",
            -32000,
            "upstream error",
            Some(json!({ "status": 429 })),
        );
        assert!(
            !transient_payload_err.is_auth_required(),
            "transient 429 payload -32000 must not be misclassified as auth required: {transient_payload_err:?}"
        );
    }
}

#[tokio::test]
async fn first_turn_timeout_or_cancellation_does_not_persist_session_id_and_preserves_bootstrap() {
    let temp = TempDir::new().expect("temp dir");
    let workspace = temp.path().join("ws");
    fs::create_dir_all(&workspace).expect("ws");
    let workspace_str = workspace.to_string_lossy().to_string();

    let script_path = temp.path().join("mock_cancel_persist.py");
    let prompt_log = temp.path().join("prompts.jsonl");
    let script = r#"#!/usr/bin/env python3
import json
import os
import sys
import threading
import time

log_path = os.environ["MOCK_PROMPT_LOG"]
session_num = 0
cancel_events = {}

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def log_prompt(session_id, text):
    with open(log_path, "a", encoding="utf-8") as fh:
        fh.write(json.dumps({"sessionId": session_id, "text": text}) + "\n")

def handle_prompt(req_id, session_id, prompt_text):
    log_prompt(session_id, prompt_text)
    lines = [line.strip() for line in prompt_text.splitlines() if line.strip()]
    active_line = lines[-1] if lines else ""
    if active_line in ("wait_cancel", "wait_timeout"):
        cancel_ev = cancel_events.setdefault(session_id, threading.Event())
        cancel_ev.clear()
        if active_line == "wait_cancel":
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "waiting-for-cancel"},
                    },
                },
            })
        cancel_ev.wait(timeout=10.0)
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "cancelled"}})
        return

    send({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": session_id,
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "OK:" + session_id},
            },
        },
    })
    send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "mock-cancel-persist", "version": "1.0.0"},
                "agentCapabilities": {"loadSession": True, "sessionCapabilities": {"resume": {}}},
                "authMethods": [],
            },
        })
    elif method == "session/new":
        session_num += 1
        sid = f"sess-{os.getpid()}-{session_num}"
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": sid,
                "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}, {"id": "acceptEdits", "name": "Accept Edits"}]},
                "configOptions": [],
            },
        })
    elif method in ("session/resume", "session/load"):
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": params.get("sessionId"),
                "modes": {"currentModeId": "default", "availableModes": []},
                "configOptions": [],
            },
        })
    elif method == "session/set_mode":
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "session/cancel":
        sid = params.get("sessionId")
        ev = cancel_events.get(sid)
        if ev is not None:
            ev.set()
    elif method == "session/prompt":
        sid = params.get("sessionId")
        blocks = params.get("prompt") or []
        text = "\n".join(b.get("text", "") for b in blocks if b.get("type") == "text")
        threading.Thread(target=handle_prompt, args=(req_id, sid, text), daemon=True).start()
"#;
    fs::write(&script_path, script).expect("write mock script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&script_path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("chmod");
    }

    let db = StateDb::open(temp.path().join("state.db")).expect("state db");
    {
        let conn = db.connect().expect("conn");
        conn.execute(
            "UPDATE role_profiles SET system_prompt = 'ISSUE_754_ROLE_INSTRUCTIONS' WHERE role = 'acopilot'",
            [],
        )
        .expect("set acopilot system prompt");
    }

    let driver: Arc<dyn AcpDriver> = Arc::new(
        GenericAcpDriver::new(
            "mock-cancel-persist",
            script_path.to_string_lossy().to_string(),
        )
        .with_env("MOCK_PROMPT_LOG", prompt_log.to_string_lossy().to_string()),
    );
    let runner = Arc::new(AcpPromptRunner::new(
        db.clone(),
        AcpPromptRunnerConfig::new(driver)
            .with_idle_timeout(Some(Duration::from_millis(250)))
            .with_supervisor_config(AcpSupervisorConfig {
                session: AcpSessionConfig {
                    cancel_drain_timeout: Duration::from_secs(2),
                    ..AcpSessionConfig::default()
                },
                ..AcpSupervisorConfig::default()
            }),
    ));

    let load_saved_session = |history_key: &str| -> Option<String> {
        let conn = db.connect().expect("conn");
        let storage_key =
            format!("{history_key}::{workspace_str}::mock-cancel-persist::default::acopilot");
        conn.query_row(
            "SELECT value FROM kv_state WHERE namespace = ?1 AND key = ?2",
            params![ACP_THREAD_NAMESPACE, storage_key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .expect("query kv_state")
    };

    let read_prompts = || -> Vec<Value> {
        fs::read_to_string(&prompt_log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect()
    };

    // 1. First turn cancelled via abort_lane_turn (agent returns Ok(StopReason::Cancelled)):
    // must NOT persist session_id in kv_state; next turn must still inject bootstrap role + history.
    let cancel_key = "user-1::proj-754::cancel-first";
    let cancel_turn = lane_turn(1, "cm-cancel-1", cancel_key, &workspace_str, "wait_cancel");
    let cancel_turn_for_abort = cancel_turn.clone();
    let runner_for_abort = Arc::clone(&runner);
    let aborted_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel_out = runner
        .run_lane_turn(
            cancel_turn,
            PromptRunContext::new(Arc::new(move |ev| {
                if ev["type"] == "delta"
                    && !aborted_once.swap(true, std::sync::atomic::Ordering::AcqRel)
                {
                    runner_for_abort.abort_lane_turn(&cancel_turn_for_abort);
                }
            })),
        )
        .await
        .expect("run cancelled first turn");
    assert!(!cancel_out.ok, "cancelled first turn must fail");
    assert_eq!(
        load_saved_session(cancel_key),
        None,
        "cancelled first turn must not persist session_id under ACP_THREAD_NAMESPACE"
    );

    let after_cancel_out = runner
        .run_lane_turn(
            lane_turn(
                2,
                "cm-cancel-2",
                cancel_key,
                &workspace_str,
                "hello after cancel",
            ),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("run second turn after cancel");
    assert!(after_cancel_out.ok);
    let persisted_after_cancel =
        load_saved_session(cancel_key).expect("completed turn must persist session_id in kv_state");
    let prompts_after_cancel = read_prompts();
    let second_prompt_text = prompts_after_cancel
        .last()
        .and_then(|v| v["text"].as_str())
        .unwrap_or("");
    assert!(
        !second_prompt_text.contains("[Role Instructions]")
            && !second_prompt_text.contains("ISSUE_754_ROLE_INSTRUCTIONS"),
        "legacy role instructions must not be injected: {second_prompt_text}"
    );
    assert!(
        second_prompt_text.contains("[Recent Conversation History]")
            && second_prompt_text.contains("User: wait_cancel"),
        "turn following cancelled first turn must still inject [Recent Conversation History]: {second_prompt_text}"
    );

    // 2. Subsequent turn cancelled on an established session must preserve existing kv_state value.
    let cancel_turn_3 = lane_turn(3, "cm-cancel-3", cancel_key, &workspace_str, "wait_cancel");
    let cancel_turn_3_abort = cancel_turn_3.clone();
    let runner_for_abort_3 = Arc::clone(&runner);
    let aborted_3 = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel_out_3 = runner
        .run_lane_turn(
            cancel_turn_3,
            PromptRunContext::new(Arc::new(move |ev| {
                if ev["type"] == "delta"
                    && !aborted_3.swap(true, std::sync::atomic::Ordering::AcqRel)
                {
                    runner_for_abort_3.abort_lane_turn(&cancel_turn_3_abort);
                }
            })),
        )
        .await
        .expect("run cancelled third turn");
    assert!(!cancel_out_3.ok);
    assert_eq!(
        load_saved_session(cancel_key).as_deref(),
        Some(persisted_after_cancel.as_str()),
        "cancelled turn on established session must not overwrite existing persisted session_id"
    );

    // 3. First turn timed out by inactivity watchdog (agent responds cleanly with StopReason::Cancelled):
    // must NOT persist session_id in kv_state; next turn must still inject bootstrap role + history.
    let timeout_key = "user-1::proj-754::timeout-first";
    let timeout_out = runner
        .run_lane_turn(
            lane_turn(
                4,
                "cm-timeout-1",
                timeout_key,
                &workspace_str,
                "wait_timeout",
            ),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("run timed-out first turn");
    assert!(!timeout_out.ok, "timed-out first turn must fail");
    assert_eq!(
        load_saved_session(timeout_key),
        None,
        "timed-out first turn must not persist session_id under ACP_THREAD_NAMESPACE"
    );

    let after_timeout_out = runner
        .run_lane_turn(
            lane_turn(
                5,
                "cm-timeout-2",
                timeout_key,
                &workspace_str,
                "hello after timeout",
            ),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("run second turn after timeout");
    assert!(after_timeout_out.ok);
    assert!(
        load_saved_session(timeout_key).is_some(),
        "completed turn after timeout must persist session_id"
    );
    let prompts_after_timeout = read_prompts();
    let recovery_prompt_text = prompts_after_timeout
        .last()
        .and_then(|v| v["text"].as_str())
        .unwrap_or("");
    assert!(
        !recovery_prompt_text.contains("[Role Instructions]")
            && !recovery_prompt_text.contains("ISSUE_754_ROLE_INSTRUCTIONS"),
        "legacy role instructions must not be injected: {recovery_prompt_text}"
    );
    assert!(
        recovery_prompt_text.contains("[Recent Conversation History]")
            && recovery_prompt_text.contains("User: wait_timeout"),
        "turn following timed-out first turn must still inject [Recent Conversation History]: {recovery_prompt_text}"
    );

    runner.shutdown().await;
}

#[tokio::test]
async fn resume_and_load_fallback_to_new_inject_bootstrap_while_reused_resumed_loaded_do_not() {
    let temp = TempDir::new().expect("temp dir");
    let workspace = temp.path().join("ws");
    fs::create_dir_all(&workspace).expect("ws");
    let workspace_str = workspace.to_string_lossy().to_string();

    let script_path = temp.path().join("mock_fallback_bootstrap.py");
    let log_file = temp.path().join("rpc_and_prompts.jsonl");
    let sessions_file = temp.path().join("valid_sessions.json");
    let script = r#"#!/usr/bin/env python3
import json
import os
import sys

log_path = os.environ["MOCK_LOG_FILE"]
sessions_path = os.environ["MOCK_SESSIONS_FILE"]
cap_mode = os.environ.get("MOCK_CAP_MODE", "resume")

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def log_event(event):
    with open(log_path, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(event) + "\n")

def load_sessions():
    if not os.path.exists(sessions_path):
        return {"next": 0, "sessions": []}
    with open(sessions_path, "r", encoding="utf-8") as fh:
        return json.load(fh)

def save_sessions(data):
    with open(sessions_path, "w", encoding="utf-8") as fh:
        json.dump(data, fh)

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        if cap_mode == "load_only":
            caps = {"loadSession": True, "sessionCapabilities": {}}
        else:
            caps = {"loadSession": True, "sessionCapabilities": {"resume": {}}}
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "mock-fallback-bootstrap", "version": "1.0.0"},
                "agentCapabilities": caps,
                "authMethods": [],
            },
        })
    elif method == "session/new":
        data = load_sessions()
        data["next"] += 1
        sid = f"sess-fresh-{data['next']}"
        data["sessions"].append(sid)
        save_sessions(data)
        log_event({"method": "session/new", "sessionId": sid})
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": sid,
                "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}, {"id": "acceptEdits", "name": "Accept Edits"}]},
                "configOptions": [],
            },
        })
    elif method in ("session/resume", "session/load"):
        sid = params.get("sessionId", "")
        data = load_sessions()
        if sid in data["sessions"]:
            log_event({"method": method, "sessionId": sid, "ok": True})
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "sessionId": sid,
                    "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}, {"id": "acceptEdits", "name": "Accept Edits"}]},
                    "configOptions": [],
                },
            })
        else:
            log_event({"method": method, "sessionId": sid, "ok": False})
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32004, "message": f"Session not found: {sid}"},
            })
    elif method == "session/set_mode":
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "session/prompt":
        sid = params.get("sessionId", "")
        blocks = params.get("prompt") or []
        text = "\n".join(b.get("text", "") for b in blocks if b.get("type") == "text")
        log_event({"method": "session/prompt", "sessionId": sid, "text": text})
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "ACK:" + sid},
                },
            },
        })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
"#;
    fs::write(&script_path, script).expect("write mock script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&script_path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("chmod");
    }

    let db = StateDb::open(temp.path().join("state.db")).expect("state db");
    {
        let conn = db.connect().expect("conn");
        conn.execute(
            "UPDATE role_profiles SET system_prompt = 'ISSUE_752_ROLE_INSTRUCTIONS' WHERE role = 'acopilot'",
            [],
        )
        .expect("set acopilot system prompt");
    }

    let seed_lane_with_stale_session = |history_key: &str, driver_id: &str, stale_sid: &str| {
        let conn = db.connect().expect("conn");
        let history = ads_state::HistoryStore::new(
            WEB_ACOPILOT_NAMESPACE,
            ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
            ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
        );
        history
            .add(
                &conn,
                history_key,
                ads_contract::ws::HistoryEntry {
                    role: "user".to_string(),
                    text: "prior user question".to_string(),
                    ts: 1_700_000_000_001,
                    kind: Some("client:prev-1".to_string()),
                },
            )
            .expect("seed user history");
        history
            .add(
                &conn,
                history_key,
                ads_contract::ws::HistoryEntry {
                    role: "ai".to_string(),
                    text: "prior assistant answer".to_string(),
                    ts: 1_700_000_000_002,
                    kind: None,
                },
            )
            .expect("seed ai history");
        let storage_key = format!("{history_key}::{workspace_str}::{driver_id}::default::acopilot");
        conn.execute(
            "INSERT INTO kv_state (namespace, key, value, updated_at) VALUES (?1, ?2, ?3, ?4)",
            params![
                ACP_THREAD_NAMESPACE,
                storage_key,
                stale_sid,
                1_700_000_000_003_i64
            ],
        )
        .expect("seed stale acp session id");
    };

    let read_events = || -> Vec<Value> {
        fs::read_to_string(&log_file)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect()
    };

    async fn run_turn_and_capture(runner: &AcpPromptRunner, turn: LaneTurn) -> Value {
        let emitted = Arc::new(Mutex::new(Vec::<Value>::new()));
        let emitted_h = Arc::clone(&emitted);
        let outcome = runner
            .run_lane_turn(
                turn,
                PromptRunContext::new(Arc::new(move |ev| {
                    emitted_h.lock().expect("evs").push(ev);
                })),
            )
            .await
            .expect("run lane turn");
        assert!(outcome.ok, "turn failed: {:?}", outcome.error);
        emitted
            .lock()
            .expect("evs")
            .iter()
            .find(|ev| ev["type"] == "result")
            .cloned()
            .expect("result event")
    }

    // 1. Failed `session/resume` -> `CreatedAfterResumeFallback` MUST inject role + history;
    //    subsequent `ReusedLive` and `Resumed` turns MUST NOT duplicate bootstrap sections.
    let resume_key = "user-1::proj-752::resume-fallback";
    seed_lane_with_stale_session(resume_key, "mock-resume", "stale-resume-id");

    let make_resume_runner = || {
        let driver: Arc<dyn AcpDriver> = Arc::new(
            GenericAcpDriver::new("mock-resume", script_path.to_string_lossy().to_string())
                .with_env("MOCK_LOG_FILE", log_file.to_string_lossy().to_string())
                .with_env(
                    "MOCK_SESSIONS_FILE",
                    sessions_file.to_string_lossy().to_string(),
                )
                .with_env("MOCK_CAP_MODE", "resume"),
        );
        AcpPromptRunner::new(db.clone(), AcpPromptRunnerConfig::new(driver))
    };

    let resume_runner = make_resume_runner();
    let fallback_result = run_turn_and_capture(
        &resume_runner,
        lane_turn(
            1,
            "cm-resume-fallback",
            resume_key,
            &workspace_str,
            "after stale resume",
        ),
    )
    .await;
    assert_eq!(fallback_result["contextMode"], json!("fresh"));

    let events = read_events();
    assert!(
        events.iter().any(|ev| {
            ev["method"] == "session/resume"
                && ev["sessionId"] == "stale-resume-id"
                && ev["ok"] == json!(false)
        }),
        "expected failed session/resume attempt before fallback: {events:?}"
    );
    let fallback_prompt = events
        .iter()
        .rev()
        .find(|ev| ev["method"] == "session/prompt")
        .and_then(|ev| ev["text"].as_str())
        .expect("fallback prompt text");
    assert!(
        !fallback_prompt.contains("[Role Instructions]")
            && !fallback_prompt.contains("ISSUE_752_ROLE_INSTRUCTIONS"),
        "legacy role instructions must not be injected: {fallback_prompt}"
    );
    assert!(
        fallback_prompt.contains("[Recent Conversation History]")
            && fallback_prompt.contains("User: prior user question")
            && fallback_prompt.contains("Assistant: prior assistant answer"),
        "CreatedAfterResumeFallback (resume) must inject [Recent Conversation History]: {fallback_prompt}"
    );
    assert!(fallback_prompt.ends_with("after stale resume"));

    // Next turn on live session (`ReusedLive`) sends only `user_text`.
    let live_result = run_turn_and_capture(
        &resume_runner,
        lane_turn(
            2,
            "cm-reused-live",
            resume_key,
            &workspace_str,
            "live followup turn",
        ),
    )
    .await;
    assert_eq!(live_result["contextMode"], json!("resumed"));
    let live_prompt = read_events()
        .into_iter()
        .rev()
        .find(|ev| ev["method"] == "session/prompt")
        .and_then(|ev| ev["text"].as_str().map(str::to_string))
        .expect("live prompt text");
    assert_eq!(
        live_prompt, "live followup turn",
        "ReusedLive turn must not duplicate bootstrap sections"
    );
    resume_runner.shutdown().await;

    // Fresh runner resumes the now-valid persisted session (`Resumed`) without duplicating bootstrap.
    let resumed_runner = make_resume_runner();
    let resumed_result = run_turn_and_capture(
        &resumed_runner,
        lane_turn(
            3,
            "cm-resumed",
            resume_key,
            &workspace_str,
            "resumed followup turn",
        ),
    )
    .await;
    assert_eq!(resumed_result["contextMode"], json!("resumed"));
    let events = read_events();
    assert!(
        events
            .iter()
            .any(|ev| ev["method"] == "session/resume" && ev["ok"] == json!(true)),
        "expected successful session/resume: {events:?}"
    );
    let resumed_prompt = events
        .iter()
        .rev()
        .find(|ev| ev["method"] == "session/prompt")
        .and_then(|ev| ev["text"].as_str())
        .expect("resumed prompt text");
    assert_eq!(
        resumed_prompt, "resumed followup turn",
        "Resumed turn must not duplicate bootstrap sections"
    );
    resumed_runner.shutdown().await;

    // 2. Failed `session/load` -> `CreatedAfterResumeFallback` MUST inject role + history;
    //    subsequent successful `Loaded` turn MUST NOT duplicate bootstrap sections.
    let load_key = "user-1::proj-752::load-fallback";
    seed_lane_with_stale_session(load_key, "mock-load", "stale-load-id");

    let make_load_runner = || {
        let driver: Arc<dyn AcpDriver> = Arc::new(
            GenericAcpDriver::new("mock-load", script_path.to_string_lossy().to_string())
                .with_env("MOCK_LOG_FILE", log_file.to_string_lossy().to_string())
                .with_env(
                    "MOCK_SESSIONS_FILE",
                    sessions_file.to_string_lossy().to_string(),
                )
                .with_env("MOCK_CAP_MODE", "load_only"),
        );
        AcpPromptRunner::new(db.clone(), AcpPromptRunnerConfig::new(driver))
    };

    let load_runner = make_load_runner();
    let load_fallback_result = run_turn_and_capture(
        &load_runner,
        lane_turn(
            4,
            "cm-load-fallback",
            load_key,
            &workspace_str,
            "after stale load",
        ),
    )
    .await;
    assert_eq!(load_fallback_result["contextMode"], json!("fresh"));

    let events = read_events();
    assert!(
        events.iter().any(|ev| {
            ev["method"] == "session/load"
                && ev["sessionId"] == "stale-load-id"
                && ev["ok"] == json!(false)
        }),
        "expected failed session/load attempt before fallback: {events:?}"
    );
    let load_fallback_prompt = events
        .iter()
        .rev()
        .find(|ev| ev["method"] == "session/prompt")
        .and_then(|ev| ev["text"].as_str())
        .expect("load fallback prompt text");
    assert!(
        !load_fallback_prompt.contains("[Role Instructions]")
            && !load_fallback_prompt.contains("ISSUE_752_ROLE_INSTRUCTIONS"),
        "legacy role instructions must not be injected: {load_fallback_prompt}"
    );
    assert!(
        load_fallback_prompt.contains("[Recent Conversation History]")
            && load_fallback_prompt.contains("User: prior user question")
            && load_fallback_prompt.contains("Assistant: prior assistant answer"),
        "CreatedAfterResumeFallback (load) must inject [Recent Conversation History]: {load_fallback_prompt}"
    );
    assert!(load_fallback_prompt.ends_with("after stale load"));
    load_runner.shutdown().await;

    // Fresh runner loads the now-valid persisted session (`Loaded`) without duplicating bootstrap.
    let loaded_runner = make_load_runner();
    let loaded_result = run_turn_and_capture(
        &loaded_runner,
        lane_turn(
            5,
            "cm-loaded",
            load_key,
            &workspace_str,
            "loaded followup turn",
        ),
    )
    .await;
    assert_eq!(loaded_result["contextMode"], json!("loaded"));
    let events = read_events();
    assert!(
        events
            .iter()
            .any(|ev| ev["method"] == "session/load" && ev["ok"] == json!(true)),
        "expected successful session/load: {events:?}"
    );
    let loaded_prompt = events
        .iter()
        .rev()
        .find(|ev| ev["method"] == "session/prompt")
        .and_then(|ev| ev["text"].as_str())
        .expect("loaded prompt text");
    assert_eq!(
        loaded_prompt, "loaded followup turn",
        "Loaded turn must not duplicate bootstrap sections"
    );
    loaded_runner.shutdown().await;
}

const MOCK_POST_OUTPUT_SCRIPT: &str = r#"#!/usr/bin/env python3
import json
import os
import sys
import threading
import time

session_counter = 0
cancel_events = {}
state_file = os.environ.get("MOCK_POST_OUTPUT_STATE_FILE")

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def record(event):
    if not state_file:
        return
    with open(state_file, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(event) + "\n")

def send_update(session_id, update):
    send({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": session_id,
            "update": update,
        },
    })

def handle_prompt(req_id, session_id, prompt_text):
    cancel_ev = cancel_events.setdefault(session_id, threading.Event())
    cancel_ev.clear()
    lines = [line.strip() for line in prompt_text.splitlines() if line.strip()]
    active_line = lines[-1] if lines else ""

    if active_line == "stall_after_output_with_usage":
        send_update(session_id, {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "Complete answer before stall"},
        })
        time.sleep(0.05)
        # Stray usage update must NOT mask the post-output stall.
        send_update(session_id, {
            "sessionUpdate": "usage_update",
            "size": 1000000,
            "used": 305460,
        })
        if cancel_ev.wait(timeout=10.0):
            send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "cancelled"}})
        return

    if active_line == "stall_after_output_ignore_cancel":
        send_update(session_id, {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "Output before hard hang"},
        })
        # Ignore session/cancel completely to exercise cancel_drain_timeout path.
        time.sleep(10.0)
        return

    if active_line == "interim_output_then_thought":
        send_update(session_id, {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "Starting phase 2..."},
        })
        time.sleep(0.06)
        send_update(session_id, {
            "sessionUpdate": "agent_thought_chunk",
            "content": {"type": "text", "text": "Deep reasoning in progress"},
        })
        # Sleep longer than post_output_idle_timeout (300ms), shorter than idle_timeout (5s).
        time.sleep(0.45)
        send_update(session_id, {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": " Finished phase 2."},
        })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
        return

    if active_line == "interim_output_waiting_bg_subagent":
        send_update(session_id, {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "Waiting on background subagent..."},
        })
        # Exceeds post_output_idle_timeout (300ms); must NOT time out while DB reports running bg child.
        time.sleep(0.50)
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
        return

    if active_line == "silent_wait_for_active_bg_subagent":
        # Emit an initial tool call completion so trailing_output stays 0, then stay silent
        # longer than idle_timeout while SQLite background subagent progress keeps advancing.
        send_update(session_id, {
            "sessionUpdate": "tool_call",
            "toolCallId": "call-bg-progress",
            "title": "Run invoke_subagent",
            "kind": "other",
            "status": "completed",
        })
        time.sleep(0.95)
        send_update(session_id, {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "Background subagent finished."},
        })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
        return

    if active_line == "agy_schedule_and_manage_task_wait":
        send_update(session_id, {
            "sessionUpdate": "tool_call",
            "toolCallId": "call-real-cmd",
            "title": "Running command",
            "kind": "execute",
            "status": "completed",
            "rawInput": {"CommandLine": "cargo test -p ads-acp"},
        })
        send_update(session_id, {
            "sessionUpdate": "tool_call",
            "toolCallId": "call-sched-1",
            "title": "Run schedule",
            "kind": "other",
            "status": "in_progress",
            "rawInput": {"DurationSeconds": 1, "Prompt": "Check background task"},
        })
        send_update(session_id, {
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-sched-1",
            "status": "completed",
        })
        send_update(session_id, {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "Waiting for timer..."},
        })
        # Sleep longer than both post_output_idle_timeout (180ms) and idle_timeout (300ms),
        # while still within the 1s bounded schedule grace window.
        time.sleep(0.50)
        send_update(session_id, {
            "sessionUpdate": "tool_call",
            "toolCallId": "call-mt-1",
            "title": "Run manage_task",
            "kind": "other",
            "status": "completed",
            "rawInput": {"Action": "status", "TaskId": "task-1"},
        })
        send_update(session_id, {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "Timer fired, done."},
        })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
        return

    if active_line == "interim_output_bg_completes_mid_turn":
        send_update(session_id, {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "Waiting on background subagent to finish..."},
        })
        # Wait 520ms (> 300ms timeout); test transitions DB child from running -> completed at ~360ms,
        # leaving ~160ms (< 300ms) after completion for parent LLM TTFT before emitting final text.
        time.sleep(0.52)
        send_update(session_id, {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": " Subagent finished cleanly."},
        })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
        return

    if active_line == "bg_subagent_then_cancel":
        send_update(session_id, {
            "sessionUpdate": "tool_call",
            "toolCallId": "call-bg-814",
            "title": "Run invoke_subagent",
            "kind": "other",
            "status": "in_progress",
            "rawInput": {
                "TypeName": "research",
                "Role": "Clean-Room PR Reviewer",
                "Prompt": "Review PR thoroughly."
            }
        })
        time.sleep(0.03)
        send_update(session_id, {
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-bg-814",
            "status": "completed",
            "content": [{
                "type": "text",
                "text": "Created the following subagent:\n{\"conversationId\": \"bg-child-814\"}\nThe subagent will send you a message when it has completed its task."
            }]
        })
        send_update(session_id, {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "Summary after subagent completed."},
        })
        if cancel_ev.wait(timeout=10.0):
            send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "cancelled"}})
        return

    send_update(session_id, {
        "sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": f"Recovered:{os.getpid()}"},
    })
    send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}
    if method:
        record({"method": method, "pid": os.getpid()})

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "mock-post-output", "version": "1.0.0"},
                "agentCapabilities": {"loadSession": False},
                "authMethods": [],
            },
        })
    elif method == "session/new":
        session_counter += 1
        sid = f"sess-{os.getpid()}-{session_counter}"
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": sid,
                "modes": {
                    "currentModeId": "accept-edits",
                    "availableModes": [{"id": "accept-edits", "name": "Accept Edits"}],
                },
                "configOptions": [],
            },
        })
    elif method == "session/set_mode" or method == "session/set_config_option":
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "session/prompt":
        sid = params.get("sessionId", "")
        blocks = params.get("prompt") or []
        text = "\n".join(b.get("text", "") for b in blocks if b.get("type") == "text")
        threading.Thread(target=handle_prompt, args=(req_id, sid, text), daemon=True).start()
    elif method == "session/cancel":
        sid = params.get("sessionId", "")
        ev = cancel_events.get(sid)
        if ev is not None:
            ev.set()
"#;

fn write_post_output_mock(dir: &TempDir, name: &str) -> PathBuf {
    let path = dir.path().join(name);
    fs::write(&path, MOCK_POST_OUTPUT_SCRIPT).expect("write post-output mock");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).expect("chmod");
    }
    path
}

#[tokio::test]
async fn post_output_silence_watchdog_recovers_after_text_and_stray_usage_preserving_output_and_unblocking_next_turn()
 {
    let temp = TempDir::new().expect("temp dir");
    let script = write_post_output_mock(&temp, "mock_post_output.py");
    let state_file = temp.path().join("events.jsonl");
    let workspace = temp.path().join("ws");
    fs::create_dir_all(&workspace).expect("ws");
    let workspace_str = workspace.to_string_lossy().to_string();
    let db = StateDb::open(temp.path().join("state.db")).expect("db");

    let driver: Arc<dyn AcpDriver> = Arc::new(
        GenericAcpDriver::new("mock-post-output", script.to_string_lossy().to_string()).with_env(
            "MOCK_POST_OUTPUT_STATE_FILE",
            state_file.to_string_lossy().to_string(),
        ),
    );
    let runner = AcpPromptRunner::new(
        db.clone(),
        AcpPromptRunnerConfig::new(driver)
            .with_agent_id("mock-post-output")
            .with_idle_timeout(Some(Duration::from_secs(30)))
            .with_post_output_idle_timeout(Some(Duration::from_millis(200))),
    );

    let lane_key = "user-1::proj-1::post-output-stall";
    let events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let events_h = Arc::clone(&events);
    let out = runner
        .run_lane_turn(
            lane_turn(
                10,
                "cm-post-output-stall",
                lane_key,
                &workspace_str,
                "stall_after_output_with_usage",
            ),
            PromptRunContext::new(Arc::new(move |ev| {
                events_h.lock().expect("evs").push(ev);
            })),
        )
        .await
        .expect("run post-output stall turn");
    assert!(!out.ok, "post-output stall must terminate with acp_timeout");

    let captured = events.lock().expect("evs").clone();
    let err_ev = captured
        .iter()
        .find(|ev| ev["type"] == "error")
        .expect("error event");
    assert_eq!(err_ev["errorInfo"]["code"], json!("acp_timeout"));
    assert!(
        err_ev["message"]
            .as_str()
            .is_some_and(|m| m.contains("finished streaming output")),
        "expected post-output stall error message, got: {err_ev:?}"
    );
    assert!(
        captured.iter().any(|ev| {
            ev["type"] == "assistant_item"
                && ev["assistantItemText"] == json!("Complete answer before stall")
        }),
        "streamed assistant text must be sealed and preserved: {captured:?}"
    );

    // Persisted history must retain the streamed answer.
    let conn = db.connect().expect("conn");
    let history = ads_state::HistoryStore::new(
        WEB_ACOPILOT_NAMESPACE,
        ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
        ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
    )
    .get(&conn, lane_key)
    .expect("history");
    assert!(
        history
            .iter()
            .any(|h| h.role == "ai" && h.text.contains("Complete answer before stall")),
        "expected preserved assistant response in history: {history:?}"
    );
    assert!(
        read_saved_acp_session_id(&db, lane_key).is_none(),
        "stalled ACP session must be discarded"
    );

    // Next queued turn on the same lane must proceed immediately on a fresh subprocess.
    let next_events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let next_events_h = Arc::clone(&next_events);
    let next_out = runner
        .run_lane_turn(
            lane_turn(
                11,
                "cm-post-output-followup",
                lane_key,
                &workspace_str,
                "followup after recovery",
            ),
            PromptRunContext::new(Arc::new(move |ev| {
                next_events_h.lock().expect("evs").push(ev);
            })),
        )
        .await
        .expect("run followup");
    assert!(
        next_out.ok,
        "followup turn must succeed: {:?}",
        next_out.error
    );
    let next_result = next_events
        .lock()
        .expect("evs")
        .iter()
        .find(|ev| ev["type"] == "result")
        .cloned()
        .expect("followup result");
    assert!(
        next_result["output"]
            .as_str()
            .is_some_and(|s| s.starts_with("Recovered:")),
        "expected fresh recovered output: {next_result:?}"
    );
    // Verify the stalled subprocess was genuinely recycled (different PID across prompts).
    let state_lines: Vec<Value> = fs::read_to_string(&state_file)
        .expect("read state_file")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).expect("parse state event"))
        .collect();
    let prompt_pids: Vec<i64> = state_lines
        .iter()
        .filter(|ev| ev["method"] == "session/prompt")
        .filter_map(|ev| ev["pid"].as_i64())
        .collect();
    assert_eq!(
        prompt_pids.len(),
        2,
        "expected 2 session/prompt records: {state_lines:?}"
    );
    assert_ne!(
        prompt_pids[0], prompt_pids[1],
        "post-output timeout must recycle the stalled subprocess onto a fresh PID"
    );
    runner.shutdown().await;
}

#[tokio::test]
async fn post_output_silence_resets_on_new_thought_and_pauses_while_background_subagent_is_running()
{
    let temp = TempDir::new().expect("temp dir");
    let script = write_post_output_mock(&temp, "mock_post_output_safe.py");
    let workspace = temp.path().join("ws");
    fs::create_dir_all(&workspace).expect("ws");
    let workspace_str = workspace.to_string_lossy().to_string();
    let db = StateDb::open(temp.path().join("state.db")).expect("db");

    let driver: Arc<dyn AcpDriver> = Arc::new(GenericAcpDriver::new(
        "mock-post-output-safe",
        script.to_string_lossy().to_string(),
    ));
    let runner = AcpPromptRunner::new(
        db.clone(),
        AcpPromptRunnerConfig::new(driver)
            .with_agent_id("mock-post-output-safe")
            .with_idle_timeout(Some(Duration::from_secs(5)))
            .with_post_output_idle_timeout(Some(Duration::from_millis(300))),
    );

    // 1. Interim output followed by a new AgentThoughtChunk resets trailing output state.
    let thought_out = runner
        .run_lane_turn(
            lane_turn(
                20,
                "cm-thought-reset",
                "user-1::proj-1::thought-reset",
                &workspace_str,
                "interim_output_then_thought",
            ),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("run thought reset turn");
    assert!(
        thought_out.ok,
        "new thought chunk must clear post-output silence timer: {:?}",
        thought_out.error
    );

    // 2. Interim output while a DB-tracked `background_async` subagent is still `running` must not time out.
    let bg_lane_key = "user-1::proj-1::bg-wait";
    let child_id = ads_state::subagent_chat_session_id("cm-bg-wait", "sub-bg-1");
    let child_key = ads_state::logical_history_key("user-1", "proj-1", &child_id);
    {
        let conn = db.connect().expect("conn");
        ads_state::upsert_subagent_session(
            &conn,
            &ads_state::UpsertSubagentSession {
                child_session_id: &child_id,
                subagent_id: "sub-bg-1",
                auth_user_id: "user-1",
                session_id: "proj-1",
                parent_namespace: WEB_ACOPILOT_NAMESPACE,
                parent_chat_session_id: "acopilot",
                parent_logical_history_key: bg_lane_key,
                parent_lane_generation: 1,
                parent_client_message_id: "cm-bg-wait",
                child_history_key: &child_key,
                role: "research",
                title: "Background Reviewer",
                prompt: "Audit",
                runtime_id: Some("agy"),
                model_id: None,
                reasoning_effort: None,
                read_only: true,
                transcript_mode: ads_state::SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                status: "running",
                summary: None,
                output: None,
                started_at: 1_000,
                completed_at: None,
                elapsed_ms: None,
                upstream_session_id: Some("conv-bg-wait"),
                parent_upstream_session_id: None,
                transcript_path: None,
                background_async: true,
                ingested_step_count: 0,
                revision: 1,
                updated_at: 1_000,
            },
        )
        .expect("seed running bg subagent");
    }

    let bg_out = runner
        .run_lane_turn(
            lane_turn(
                21,
                "cm-bg-wait",
                bg_lane_key,
                &workspace_str,
                "interim_output_waiting_bg_subagent",
            ),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("run bg wait turn");
    assert!(
        bg_out.ok,
        "running background_async subagent must suppress post-output silence timeout: {:?}",
        bg_out.error
    );
    runner.shutdown().await;
}

#[tokio::test]
async fn cancelling_parent_turn_never_emits_synthetic_cancel_for_background_async_subagent() {
    let temp = TempDir::new().expect("temp dir");
    let script = write_post_output_mock(&temp, "mock_bg_cancel.py");
    let workspace = temp.path().join("ws");
    fs::create_dir_all(&workspace).expect("ws");
    let workspace_str = workspace.to_string_lossy().to_string();
    let db = StateDb::open(temp.path().join("state.db")).expect("db");

    // Use `agy` driver id so `invoke_subagent` is classified as `background_async = true`.
    let driver: Arc<dyn AcpDriver> = Arc::new(GenericAcpDriver::new(
        "agy",
        script.to_string_lossy().to_string(),
    ));
    let runner = AcpPromptRunner::new(
        db.clone(),
        AcpPromptRunnerConfig::new(driver)
            .with_agent_id("agy")
            .with_idle_timeout(Some(Duration::from_secs(30)))
            .with_post_output_idle_timeout(Some(Duration::from_millis(180))),
    );

    let events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let events_h = Arc::clone(&events);
    let out = runner
        .run_lane_turn(
            lane_turn(
                30,
                "cm-bg-cancel",
                "user-1::proj-1::bg-cancel",
                &workspace_str,
                "bg_subagent_then_cancel",
            ),
            PromptRunContext::new(Arc::new(move |ev| {
                events_h.lock().expect("evs").push(ev);
            })),
        )
        .await
        .expect("run bg cancel turn");
    assert!(!out.ok);

    let captured = events.lock().expect("evs").clone();
    assert!(
        captured.iter().any(|ev| {
            ev["type"] == "subagent"
                && ev["subagent"]["status"] == json!("running")
                && ev["subagent"]["backgroundAsync"] == json!(true)
        }),
        "expected initial running backgroundAsync=true subagent frame: {captured:?}"
    );
    assert!(
        !captured.iter().any(|ev| {
            ev["type"] == "subagent_child_event"
                && ev["event"]["type"] == "error"
                && ev["event"]["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("Subagent cancelled"))
        }),
        "AcpEventBridge must NOT emit synthetic 'Subagent cancelled.' error for background_async subagents: {captured:?}"
    );
    assert!(
        !captured.iter().any(|ev| {
            ev["type"] == "subagent" && ev["subagent"]["status"] == json!("cancelled")
        }),
        "AcpEventBridge must NOT emit synthetic cancelled parent card for background_async subagents: {captured:?}"
    );
    runner.shutdown().await;
}

#[tokio::test]
async fn post_output_silence_grants_full_window_after_background_subagent_completes_mid_turn() {
    let temp = TempDir::new().expect("temp dir");
    let script = write_post_output_mock(&temp, "mock_post_output_mid_complete.py");
    let workspace = temp.path().join("ws");
    fs::create_dir_all(&workspace).expect("ws");
    let workspace_str = workspace.to_string_lossy().to_string();
    let db = StateDb::open(temp.path().join("state.db")).expect("db");

    let lane_key = "user-1::proj-1::bg-mid-complete";
    let cmid = "cm-bg-mid-complete";
    let child_id = ads_state::subagent_chat_session_id(cmid, "sub-bg-mid");
    let child_key = ads_state::logical_history_key("user-1", "proj-1", &child_id);
    let start_ts = ads_contract::time::now_unix_millis();
    {
        let conn = db.connect().expect("conn");
        ads_state::upsert_subagent_session(
            &conn,
            &ads_state::UpsertSubagentSession {
                child_session_id: &child_id,
                subagent_id: "sub-bg-mid",
                auth_user_id: "user-1",
                session_id: "proj-1",
                parent_namespace: WEB_ACOPILOT_NAMESPACE,
                parent_chat_session_id: "acopilot",
                parent_logical_history_key: lane_key,
                parent_lane_generation: 1,
                parent_client_message_id: cmid,
                child_history_key: &child_key,
                role: "research",
                title: "Mid-Turn Background Reviewer",
                prompt: "Audit",
                runtime_id: Some("agy"),
                model_id: None,
                reasoning_effort: None,
                read_only: true,
                transcript_mode: ads_state::SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                status: "running",
                summary: None,
                output: None,
                started_at: start_ts,
                completed_at: None,
                elapsed_ms: None,
                upstream_session_id: Some("conv-bg-mid"),
                parent_upstream_session_id: None,
                transcript_path: None,
                background_async: true,
                ingested_step_count: 0,
                revision: 1,
                updated_at: start_ts,
            },
        )
        .expect("seed running bg subagent");
    }

    let driver: Arc<dyn AcpDriver> = Arc::new(GenericAcpDriver::new(
        "mock-post-output-mid",
        script.to_string_lossy().to_string(),
    ));
    let runner = AcpPromptRunner::new(
        db.clone(),
        AcpPromptRunnerConfig::new(driver)
            .with_agent_id("mock-post-output-mid")
            .with_idle_timeout(Some(Duration::from_secs(5)))
            .with_post_output_idle_timeout(Some(Duration::from_millis(300))),
    );

    // Transition the background child from `running` to `completed` 360ms AFTER the first
    // interim `delta` arrives (removing subprocess startup latency from the timing budget),
    // leaving ~160ms (< 300ms timeout) after completion for parent LLM TTFT before final text.
    let delta_seen = Arc::new(tokio::sync::Notify::new());
    let delta_notified = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let delta_seen_waiter = Arc::clone(&delta_seen);
    let db_completer = db.clone();
    let child_id_completer = child_id.clone();
    let completer = tokio::spawn(async move {
        delta_seen_waiter.notified().await;
        tokio::time::sleep(Duration::from_millis(360)).await;
        let done_ts = ads_contract::time::now_unix_millis();
        let conn = db_completer.connect().expect("conn");
        ads_state::update_synced_subagent_session(
            &conn,
            &ads_state::UpdateSyncedSubagentSession {
                auth_user_id: "user-1",
                session_id: "proj-1",
                child_session_id: &child_id_completer,
                model_id: Some("gemini-4"),
                reasoning_effort: None,
                transcript_mode: ads_state::SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                status: "completed",
                summary: Some("Done"),
                output: Some("Done"),
                started_at: start_ts,
                completed_at: Some(done_ts),
                elapsed_ms: Some(done_ts.saturating_sub(start_ts)),
                upstream_session_id: Some("conv-bg-mid"),
                parent_upstream_session_id: None,
                transcript_path: None,
                ingested_step_count: 2,
                updated_at: done_ts,
                clear_restart_error_summary: false,
            },
        )
        .expect("complete bg subagent");
    });

    let delta_seen_emit = Arc::clone(&delta_seen);
    let delta_notified_emit = Arc::clone(&delta_notified);
    let out = runner
        .run_lane_turn(
            lane_turn(
                31,
                cmid,
                lane_key,
                &workspace_str,
                "interim_output_bg_completes_mid_turn",
            ),
            PromptRunContext::new(Arc::new(move |ev| {
                if ev["type"] == "delta"
                    && !delta_notified_emit.swap(true, std::sync::atomic::Ordering::AcqRel)
                {
                    delta_seen_emit.notify_one();
                }
            })),
        )
        .await
        .expect("run mid-complete turn");
    let _ = completer.await;
    assert!(
        out.ok,
        "parent turn must receive a full post-output window after background subagent completes: {:?}",
        out.error
    );
    runner.shutdown().await;
}

#[tokio::test]
async fn post_output_silence_preserves_output_when_subprocess_ignores_cancel_and_hits_drain_timeout()
 {
    let temp = TempDir::new().expect("temp dir");
    let script = write_post_output_mock(&temp, "mock_post_output_hard_hang.py");
    let workspace = temp.path().join("ws");
    fs::create_dir_all(&workspace).expect("ws");
    let workspace_str = workspace.to_string_lossy().to_string();
    let db = StateDb::open(temp.path().join("state.db")).expect("db");

    let driver: Arc<dyn AcpDriver> = Arc::new(GenericAcpDriver::new(
        "mock-post-output-hard-hang",
        script.to_string_lossy().to_string(),
    ));
    let mut sup_cfg = AcpSupervisorConfig::default();
    sup_cfg.session.cancel_drain_timeout = Duration::from_millis(150);
    let runner = AcpPromptRunner::new(
        db.clone(),
        AcpPromptRunnerConfig::new(driver)
            .with_agent_id("mock-post-output-hard-hang")
            .with_supervisor_config(sup_cfg)
            .with_idle_timeout(Some(Duration::from_secs(30)))
            .with_post_output_idle_timeout(Some(Duration::from_millis(180))),
    );

    let lane_key = "user-1::proj-1::hard-hang";
    let events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let events_h = Arc::clone(&events);
    let out = runner
        .run_lane_turn(
            lane_turn(
                32,
                "cm-hard-hang",
                lane_key,
                &workspace_str,
                "stall_after_output_ignore_cancel",
            ),
            PromptRunContext::new(Arc::new(move |ev| {
                events_h.lock().expect("evs").push(ev);
            })),
        )
        .await
        .expect("run hard-hang turn");
    assert!(!out.ok);

    let captured = events.lock().expect("evs").clone();
    assert!(
        captured.iter().any(|ev| {
            ev["type"] == "assistant_item"
                && ev["assistantItemText"] == json!("Output before hard hang")
        }),
        "streamed text must be preserved even when cancel_drain_timeout expires: {captured:?}"
    );
    let err_ev = captured
        .iter()
        .find(|ev| ev["type"] == "error")
        .expect("error event");
    assert_eq!(err_ev["errorInfo"]["code"], json!("acp_timeout"));
    assert!(
        err_ev["message"]
            .as_str()
            .is_some_and(|m| m.contains("finished streaming output")),
        "expected post-output timeout message on drain-timeout exit: {err_ev:?}"
    );
    let conn = db.connect().expect("conn");
    let history = ads_state::HistoryStore::new(
        WEB_ACOPILOT_NAMESPACE,
        ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
        ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
    )
    .get(&conn, lane_key)
    .expect("history");
    assert!(
        history
            .iter()
            .any(|h| h.role == "ai" && h.text.contains("Output before hard hang")),
        "persisted history must retain streamed text on drain-timeout exit: {history:?}"
    );
    runner.shutdown().await;
}

#[tokio::test]
async fn agy_schedule_tool_defers_watchdogs_and_suppresses_primary_command_cards_end_to_end() {
    let temp = TempDir::new().expect("temp dir");
    let script = write_post_output_mock(&temp, "mock_agy_schedule.py");
    let workspace = temp.path().join("ws");
    fs::create_dir_all(&workspace).expect("ws");
    let workspace_str = workspace.to_string_lossy().to_string();
    let db = StateDb::open(temp.path().join("state.db")).expect("db");

    let driver: Arc<dyn AcpDriver> = Arc::new(AgyDriver::new(
        AgyDriverConfig::default().with_binary(script.to_string_lossy().to_string()),
    ));
    let runner = AcpPromptRunner::new(
        db.clone(),
        AcpPromptRunnerConfig::new(driver)
            .with_agent_id("agy")
            .with_idle_timeout(Some(Duration::from_millis(300)))
            .with_post_output_idle_timeout(Some(Duration::from_millis(180))),
    );

    let events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let events_h = Arc::clone(&events);
    let out = runner
        .run_lane_turn(
            lane_turn(
                33,
                "cm-agy-sched-e2e",
                "user-1::proj-1::agy-sched-e2e",
                &workspace_str,
                "agy_schedule_and_manage_task_wait",
            ),
            PromptRunContext::new(Arc::new(move |ev| {
                events_h.lock().expect("evs").push(ev);
            })),
        )
        .await
        .expect("run agy schedule wait turn");
    assert!(
        out.ok,
        "non-daemon 1s schedule must defer both watchdogs end-to-end: {:?}",
        out.error
    );

    let captured = events.lock().expect("evs").clone();
    let primary_commands: Vec<&Value> = captured
        .iter()
        .filter(|ev| ev["type"] == "command")
        .collect();
    assert_eq!(
        primary_commands.len(),
        1,
        "schedule and manage_task must not emit primary command cards: {primary_commands:?}"
    );
    assert_eq!(
        primary_commands[0]["command"]["command"],
        json!("cargo test -p ads-acp")
    );
    assert!(
        captured.iter().any(|ev| {
            ev["type"] == "result"
                && ev["output"]
                    .as_str()
                    .is_some_and(|text| text.contains("Timer fired, done."))
        }),
        "turn must complete with post-wakeup output: {captured:?}"
    );
    runner.shutdown().await;
}

#[tokio::test]
async fn inactivity_watchdog_defers_for_actively_progressing_background_subagent_end_to_end() {
    let temp = TempDir::new().expect("temp dir");
    let script = write_post_output_mock(&temp, "mock_bg_progress.py");
    let workspace = temp.path().join("ws");
    fs::create_dir_all(&workspace).expect("ws");
    let workspace_str = workspace.to_string_lossy().to_string();
    let db = StateDb::open(temp.path().join("state.db")).expect("db");

    let lane_key = "user-1::proj-1::bg-progress-idle";
    let cmid = "cm-bg-progress-idle";
    let child_id = ads_state::subagent_chat_session_id(cmid, "sub-bg-progress");
    let child_key = ads_state::logical_history_key("user-1", "proj-1", &child_id);
    let start_ts = ads_contract::time::now_unix_millis();
    {
        let conn = db.connect().expect("conn");
        ads_state::upsert_subagent_session(
            &conn,
            &ads_state::UpsertSubagentSession {
                child_session_id: &child_id,
                subagent_id: "sub-bg-progress",
                auth_user_id: "user-1",
                session_id: "proj-1",
                parent_namespace: WEB_ACOPILOT_NAMESPACE,
                parent_chat_session_id: "acopilot",
                parent_logical_history_key: lane_key,
                parent_lane_generation: 1,
                parent_client_message_id: cmid,
                child_history_key: &child_key,
                role: "research",
                title: "Long Running Reviewer",
                prompt: "Audit thoroughly",
                runtime_id: Some("agy"),
                model_id: None,
                reasoning_effort: None,
                read_only: true,
                transcript_mode: ads_state::SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                status: "running",
                summary: None,
                output: None,
                started_at: start_ts,
                completed_at: None,
                elapsed_ms: None,
                upstream_session_id: Some("conv-bg-progress"),
                parent_upstream_session_id: None,
                transcript_path: None,
                background_async: true,
                ingested_step_count: 0,
                revision: 1,
                updated_at: start_ts,
            },
        )
        .expect("seed running bg subagent");
    }

    let driver: Arc<dyn AcpDriver> = Arc::new(GenericAcpDriver::new(
        "mock-bg-progress",
        script.to_string_lossy().to_string(),
    ));
    let runner = AcpPromptRunner::new(
        db.clone(),
        AcpPromptRunnerConfig::new(driver)
            .with_agent_id("mock-bg-progress")
            .with_idle_timeout(Some(Duration::from_millis(400)))
            .with_post_output_idle_timeout(None),
    );

    let stop_hb = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_hb_worker = Arc::clone(&stop_hb);
    let db_heartbeat = db.clone();
    let child_id_hb = child_id.clone();
    let progress_task = tokio::task::spawn_blocking(move || {
        let conn = db_heartbeat.connect().expect("hb conn");
        let mut step = 1i64;
        while !stop_hb_worker.load(std::sync::atomic::Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(80));
            if stop_hb_worker.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            let now = ads_contract::time::now_unix_millis();
            let _ = ads_state::update_synced_subagent_session(
                &conn,
                &ads_state::UpdateSyncedSubagentSession {
                    auth_user_id: "user-1",
                    session_id: "proj-1",
                    child_session_id: &child_id_hb,
                    model_id: Some("gemini-4"),
                    reasoning_effort: None,
                    transcript_mode: ads_state::SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                    status: "running",
                    summary: Some("Working"),
                    output: None,
                    started_at: start_ts,
                    completed_at: None,
                    elapsed_ms: None,
                    upstream_session_id: Some("conv-bg-progress"),
                    parent_upstream_session_id: None,
                    transcript_path: None,
                    ingested_step_count: step,
                    updated_at: now,
                    clear_restart_error_summary: false,
                },
            );
            step += 1;
        }
    });

    let out = runner
        .run_lane_turn(
            lane_turn(
                34,
                cmid,
                lane_key,
                &workspace_str,
                "silent_wait_for_active_bg_subagent",
            ),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("run silent bg progress turn");
    stop_hb.store(true, std::sync::atomic::Ordering::Release);
    let _ = progress_task.await;
    assert!(
        out.ok,
        "actively progressing background subagent must prevent inactivity timeout: {:?}",
        out.error
    );
    runner.shutdown().await;
}

#[tokio::test]
async fn post_output_silence_unblocks_after_not_fully_idle_agy_child_delivers_parent_report() {
    let temp = TempDir::new().expect("temp dir");
    let script = write_post_output_mock(&temp, "mock_post_output_not_fully_idle.py");
    let workspace = temp.path().join("ws");
    fs::create_dir_all(&workspace).expect("ws");
    let workspace_str = workspace.to_string_lossy().to_string();
    let db = StateDb::open(temp.path().join("state.db")).expect("db");

    let acp_dir = temp.path().join("antigravity-cli");
    fs::create_dir_all(&acp_dir).expect("acp dir");
    let parent_conv = "parent-conv-870-e2e";
    let child_conv = "child-conv-870-e2e";
    let summary_conn =
        rusqlite::Connection::open(acp_dir.join("conversation_summaries.db")).expect("summary db");
    summary_conn
        .execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id text PRIMARY KEY,
                title text NOT NULL DEFAULT '',
                status text NOT NULL DEFAULT '',
                agent_name text NOT NULL DEFAULT '',
                parent_conversation_id text NOT NULL DEFAULT '',
                not_fully_idle integer NOT NULL DEFAULT 0,
                killed integer NOT NULL DEFAULT 0,
                step_count integer NOT NULL DEFAULT 0,
                last_modified_time text NOT NULL DEFAULT '',
                workspace_uris text NOT NULL DEFAULT ''
            );",
        )
        .expect("summary schema");
    summary_conn
        .execute(
            "INSERT INTO conversation_summaries (
                conversation_id, status, agent_name, parent_conversation_id,
                not_fully_idle, killed, step_count, last_modified_time
             ) VALUES (?1, 'CASCADE_RUN_STATUS_IDLE', 'research', ?2, 1, 0, 5, '2026-12-12 06:14:23.000+00:00')",
            params![child_conv, parent_conv],
        )
        .expect("seed summary");
    drop(summary_conn);

    let transcript_path =
        ads_acp::agy_transcript_path_for(&acp_dir, child_conv).expect("transcript path");
    fs::create_dir_all(transcript_path.parent().expect("parent")).expect("mkdir transcript");
    let transcript_lines = [
        json!({
            "step_index": 0,
            "source": "SYSTEM",
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "created_at": "2026-12-12T06:05:28Z",
            "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-12T06:05:28Z sender={parent_conv} priority=HIGH content=Audit PR\n</SYSTEM_MESSAGE>")
        }),
        json!({
            "step_index": 1,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-12T06:08:50Z",
            "tool_calls": [{ "name": "run_command", "args": { "CommandLine": "\"grep -rn USER_REQUEST rust-server/\"" } }]
        }),
        json!({
            "step_index": 2,
            "source": "MODEL",
            "type": "GENERIC",
            "status": "RUNNING",
            "created_at": "2026-12-12T06:08:54Z",
            "content": format!("Tool is running as a background task with task id: {child_conv}/task-2")
        }),
        json!({
            "step_index": 3,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-12T06:14:20Z",
            "tool_calls": [{
                "name": "send_message",
                "args": {
                    "Message": "\"### Review Verdict: PASS\"",
                    "Recipient": format!("\"{parent_conv}\"")
                }
            }]
        }),
        json!({
            "step_index": 4,
            "source": "MODEL",
            "type": "GENERIC",
            "status": "DONE",
            "created_at": "2026-12-12T06:14:23Z",
            "content": format!("Message sent to \"{parent_conv}\".")
        }),
    ];
    fs::write(
        &transcript_path,
        transcript_lines
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .expect("write transcript");

    let lane_key = "user-1::proj-1::post-output-870";
    let cmid = "cm-post-output-870";
    let child_id = ads_state::subagent_chat_session_id(cmid, "sub-bg-870");
    let child_key = ads_state::logical_history_key("user-1", "proj-1", &child_id);
    let start_ts = ads_contract::time::now_unix_millis().saturating_sub(10_000);
    {
        let conn = db.connect().expect("conn");
        ads_state::upsert_subagent_session(
            &conn,
            &ads_state::UpsertSubagentSession {
                child_session_id: &child_id,
                subagent_id: "sub-bg-870",
                auth_user_id: "user-1",
                session_id: "proj-1",
                parent_namespace: WEB_ACOPILOT_NAMESPACE,
                parent_chat_session_id: "acopilot",
                parent_logical_history_key: lane_key,
                parent_lane_generation: 1,
                parent_client_message_id: cmid,
                child_history_key: &child_key,
                role: "research",
                title: "Clean-Room Reviewer",
                prompt: "Audit PR",
                runtime_id: Some("agy"),
                model_id: None,
                reasoning_effort: None,
                read_only: true,
                transcript_mode: ads_state::SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                status: "running",
                summary: None,
                output: None,
                started_at: start_ts,
                completed_at: None,
                elapsed_ms: None,
                upstream_session_id: Some(child_conv),
                parent_upstream_session_id: Some(parent_conv),
                transcript_path: Some(&transcript_path.to_string_lossy()),
                background_async: true,
                ingested_step_count: 0,
                revision: 1,
                updated_at: start_ts,
            },
        )
        .expect("seed running bg subagent");

        let synced = ads_acp::sync_agy_transcript(
            &transcript_path,
            Some(&acp_dir),
            Some(child_conv),
            "sub-bg-870",
            &child_id,
            "Audit PR",
            0,
            None,
            false,
        );
        assert_eq!(
            synced.terminal_status,
            Some("completed"),
            "delivered not_fully_idle child must finalize to completed"
        );
        let done_ts = start_ts + 2_000;
        ads_state::update_synced_subagent_session(
            &conn,
            &ads_state::UpdateSyncedSubagentSession {
                auth_user_id: "user-1",
                session_id: "proj-1",
                child_session_id: &child_id,
                model_id: Some("gemini-4-neon-xhigh"),
                reasoning_effort: None,
                transcript_mode: ads_state::SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                status: "completed",
                summary: synced.card_summary.as_deref(),
                output: synced.final_output.as_deref(),
                started_at: start_ts,
                completed_at: Some(done_ts),
                elapsed_ms: Some(done_ts.saturating_sub(start_ts)),
                upstream_session_id: Some(child_conv),
                parent_upstream_session_id: Some(parent_conv),
                transcript_path: Some(&transcript_path.to_string_lossy()),
                ingested_step_count: synced.new_ingested_step_count,
                updated_at: done_ts,
                clear_restart_error_summary: false,
            },
        )
        .expect("persist completed child");
    }

    let driver: Arc<dyn AcpDriver> = Arc::new(GenericAcpDriver::new(
        "mock-post-output-870",
        script.to_string_lossy().to_string(),
    ));
    let runner = AcpPromptRunner::new(
        db.clone(),
        AcpPromptRunnerConfig::new(driver)
            .with_agent_id("mock-post-output-870")
            .with_idle_timeout(Some(Duration::from_secs(30)))
            .with_post_output_idle_timeout(Some(Duration::from_millis(200))),
    );

    let events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let events_h = Arc::clone(&events);
    let first_delta_at = Arc::new(Mutex::new(None::<std::time::Instant>));
    let first_delta_at_h = Arc::clone(&first_delta_at);
    let out = runner
        .run_lane_turn(
            lane_turn(
                35,
                cmid,
                lane_key,
                &workspace_str,
                "stall_after_output_with_usage",
            ),
            PromptRunContext::new(Arc::new(move |ev| {
                if ev["type"] == "delta" {
                    let mut guard = first_delta_at_h.lock().expect("first delta lock");
                    if guard.is_none() {
                        *guard = Some(std::time::Instant::now());
                    }
                }
                events_h.lock().expect("evs").push(ev);
            })),
        )
        .await
        .expect("run stalled turn");

    assert!(!out.ok, "post-output stall must terminate with acp_timeout");
    let captured = events.lock().expect("evs").clone();
    let err_ev = captured
        .iter()
        .find(|ev| ev["type"] == "error")
        .expect("expected error event");
    assert_eq!(err_ev["errorInfo"]["code"], json!("acp_timeout"));
    assert!(
        err_ev["message"]
            .as_str()
            .is_some_and(|m| m.contains("finished streaming output")),
        "expected PostOutputSilence message, got: {:?}",
        err_ev["message"]
    );
    let post_delta_elapsed = first_delta_at
        .lock()
        .expect("first delta lock")
        .expect("expected delta event")
        .elapsed();
    assert!(
        post_delta_elapsed < Duration::from_secs(10),
        "must fire post_output_idle_timeout well before 30s idle_timeout (post_delta_elapsed={post_delta_elapsed:?})"
    );
    assert!(
        captured.iter().any(|ev| {
            ev["type"] == "assistant_item"
                && ev["assistantItemText"]
                    .as_str()
                    .is_some_and(|t| t.contains("Complete answer before stall"))
        }),
        "expected streamed output to be preserved: {captured:?}"
    );
    runner.shutdown().await;
}

#[tokio::test]
async fn stale_cross_process_summary_overwrite_keeps_bg_subagent_running_and_defers_post_output_watchdog()
 {
    let temp = tempfile::tempdir().expect("tempdir");
    let db = StateDb::open(temp.path().join("state.db")).expect("state db");
    let acp_dir = temp.path().join("antigravity-cli");
    let parent_conv = "parent-conv-873-e2e";
    let child_conv = "child-conv-873-e2e";
    let child_logs = acp_dir
        .join("brain")
        .join(child_conv)
        .join(".system_generated")
        .join("logs");
    std::fs::create_dir_all(&child_logs).expect("mkdir child logs");

    let summary_conn = rusqlite::Connection::open(acp_dir.join("conversation_summaries.db"))
        .expect("open summary db");
    summary_conn
        .execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id text PRIMARY KEY,
                title text NOT NULL DEFAULT '',
                status text NOT NULL DEFAULT '',
                agent_name text NOT NULL DEFAULT '',
                parent_conversation_id text NOT NULL DEFAULT '',
                not_fully_idle integer NOT NULL DEFAULT 0,
                killed integer NOT NULL DEFAULT 0,
                step_count integer NOT NULL DEFAULT 0,
                last_modified_time text NOT NULL DEFAULT '',
                workspace_uris text NOT NULL DEFAULT ''
            );",
        )
        .expect("summary schema");
    // Simulate a sibling `agy acp` process overwriting `conversation_summaries.db` with a stale
    // `CASCADE_RUN_STATUS_IDLE` (`step_count = 2`, old `last_modified_time`) while `transcript.jsonl`
    // has already progressed to 4 steps and is still mid-run.
    summary_conn
        .execute(
            "INSERT INTO conversation_summaries (
                conversation_id, status, agent_name, parent_conversation_id,
                not_fully_idle, killed, step_count, last_modified_time
             ) VALUES (?1, 'CASCADE_RUN_STATUS_IDLE', 'research', ?2, 0, 0, 2, '2026-12-13 19:18:20.000+00:00')",
            rusqlite::params![child_conv, parent_conv],
        )
        .expect("insert stale summary");

    let transcript_path = child_logs.join("transcript.jsonl");
    std::fs::write(
        &transcript_path,
        [
            json!({
                "step_index": 0,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "created_at": "2026-12-13T19:18:16Z",
                "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-13T19:18:16Z sender={parent_conv} priority=HIGH content=Audit PR\n</SYSTEM_MESSAGE>")
            }),
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-13T19:18:17Z",
                "model": "gemini-4-neon-high",
                "tool_calls": [{ "name": "run_command", "args": { "CommandLine": "\"git status\"" } }]
            }),
            json!({
                "step_index": 2,
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-13T19:18:20Z",
                "content": "Command exited with code 0."
            }),
            json!({
                "step_index": 3,
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-13T19:22:05Z",
                "content": "Command exited with code 0."
            }),
        ]
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("\n"),
    )
    .expect("write transcript");

    let lane_key = "user-1::proj-1::acopilot";
    let cmid = "cm-e2e-873";
    let child_id = "subagent-e2e-873";
    let child_key = ads_state::logical_history_key("user-1", "proj-1", child_id);
    let start_ts = ads_contract::time::now_unix_millis();
    {
        let conn = db.connect().expect("conn");
        ads_state::upsert_subagent_session_checked(
            &conn,
            &ads_state::UpsertSubagentSession {
                child_session_id: child_id,
                subagent_id: "sub-bg-873",
                auth_user_id: "user-1",
                session_id: "proj-1",
                parent_namespace: "web-acopilot",
                parent_chat_session_id: "main",
                parent_logical_history_key: lane_key,
                parent_lane_generation: 1,
                parent_client_message_id: cmid,
                child_history_key: &child_key,
                role: "research",
                title: "PR Clean-Room Reviewer",
                prompt: "Audit PR",
                runtime_id: Some("agy"),
                model_id: Some("gemini-4-neon-high"),
                reasoning_effort: None,
                read_only: true,
                transcript_mode: ads_state::SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                status: "running",
                summary: None,
                output: None,
                started_at: start_ts,
                completed_at: None,
                elapsed_ms: None,
                upstream_session_id: Some(child_conv),
                parent_upstream_session_id: Some(parent_conv),
                transcript_path: Some(&transcript_path.to_string_lossy()),
                background_async: true,
                ingested_step_count: 0,
                revision: 1,
                updated_at: start_ts,
            },
        )
        .expect("seed running child");
    }

    let synced = ads_acp::sync_agy_transcript_with_options(
        &transcript_path,
        Some(&acp_dir),
        Some(child_conv),
        "sub-bg-873",
        child_id,
        "Audit PR",
        0,
        None,
        ads_acp::AgyTranscriptSyncOptions {
            allow_short_step_count_finalize: true,
            confirmed_short_step_count: Some(4),
            allow_idle_confirmation_finalize: true,
            confirmed_idle_step_count: Some(4),
        },
    );
    assert!(
        synced.summary_row.is_some(),
        "test fixture must load stale conversation_summaries row"
    );
    assert_eq!(
        synced.terminal_status, None,
        "stale summary overwrite must keep active child running"
    );

    // Because `subagent_sessions.status` remains `running`, `spawn_turn_watchdog` must defer
    // `PostOutputSilence` well past `post_output_idle_timeout`.
    let liveness = ads_acp::AcpTurnLiveness::new();
    liveness.observe_update(&ads_acp::SessionUpdate::AgentMessageChunk {
        content: ads_acp::ContentBlock::text("Waiting for clean-room reviewer subagent."),
    });
    assert!(
        liveness.trailing_output_since_ms() > 0,
        "agent message chunk must arm PostOutputSilence baseline"
    );
    let db_check = db.clone();
    liveness.set_active_background_subagent_check(Arc::new(move || {
        let conn = db_check.connect().ok()?;
        let activity = ads_state::background_subagent_activity_for_parent_turn(
            &conn, "user-1", "proj-1", lane_key, cmid,
        )
        .ok()?;
        Some(ads_acp::BackgroundSubagentState {
            has_running: activity.has_running,
            latest_activity_ms: activity.latest_activity_ms,
        })
    }));
    let timed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let handle = ads_acp::spawn_turn_watchdog(
        Some(Duration::from_secs(5)),
        Some(Duration::from_millis(120)),
        Arc::clone(&liveness),
        Arc::clone(&timed_out),
        cancel_tx,
        stop_rx,
    )
    .expect("watchdog");

    tokio::time::sleep(Duration::from_millis(360)).await;
    assert!(
        !timed_out.load(std::sync::atomic::Ordering::Acquire) && !*cancel_rx.borrow(),
        "PostOutputSilence must stay deferred while clobbered background child remains running"
    );
    let _ = stop_tx.send(true);
    let _ = handle.await;
}

const MOCK_RESUME_CAP_SCRIPT: &str = r#"#!/usr/bin/env python3
import json
import os
import sys

state_file = os.environ["MOCK_RESUME_STATE_FILE"]
mode = os.environ.get("MOCK_RESUME_MODE", "no_caps")
session_counter = 0

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def record(event):
    with open(state_file, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(event) + "\n")

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}
    if method:
        record({"method": method, "pid": os.getpid(), "sessionId": params.get("sessionId")})

    if method == "initialize":
        if mode == "no_caps":
            caps = {"loadSession": False}
        elif mode == "exit_on_load":
            caps = {"loadSession": True, "sessionCapabilities": {}}
        else:
            caps = {"loadSession": True, "sessionCapabilities": {"resume": {}}}
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "mock-resume-cap", "version": "1.0.0"},
                "agentCapabilities": caps,
                "authMethods": [],
            },
        })
    elif method == "session/resume":
        if mode == "exit_on_resume":
            sys.exit(1)
        elif mode == "rpc_error_then_exit_on_resume":
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32000, "message": "stale session"},
            })
            sys.exit(1)
        elif mode == "auth_error_on_resume":
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32001, "message": "Authentication required"},
            })
            sys.exit(1)
        elif mode == "verify_error_on_resume":
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32002, "message": "Verify your account"},
            })
            sys.exit(1)
        else:
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32601, "message": "Method not found"},
            })
    elif method == "session/load":
        if mode == "exit_on_load":
            sys.exit(1)
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {"code": -32601, "message": "Method not found"},
        })
    elif method == "session/new":
        session_counter += 1
        sid = f"fresh-{os.getpid()}-{session_counter}"
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"sessionId": sid, "configOptions": []},
        })
    elif method == "session/prompt":
        sid = params.get("sessionId", "")
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": f"OK:{sid}"},
                },
            },
        })
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
"#;

struct AuthVerifyResumeDriver {
    inner: GenericAcpDriver,
}

impl AcpDriver for AuthVerifyResumeDriver {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn launch_spec(
        &self,
        context: &AcpLaunchContext,
    ) -> ads_acp::AcpResult<ads_acp::AcpLaunchSpec> {
        self.inner.launch_spec(context)
    }

    fn map_rpc_error(
        &self,
        method: &str,
        code: i64,
        message: &str,
        data: Option<Value>,
    ) -> AcpError {
        if code == -32001 {
            return AcpError::authentication_required(method, code, message, data);
        }
        if code == -32002 {
            return AcpError::verification_required(VerificationRequiredDetails {
                method: method.to_string(),
                code: Some(code),
                message: message.to_string(),
                url: "https://accounts.google.com/verify".to_string(),
                link_text: Some("Verify".to_string()),
                learn_more_url: None,
                detected_at: None,
            });
        }
        self.inner.map_rpc_error(method, code, message, data)
    }
}

fn write_resume_cap_mock(dir: &TempDir, name: &str) -> PathBuf {
    let path = dir.path().join(name);
    fs::write(&path, MOCK_RESUME_CAP_SCRIPT).expect("write resume cap mock");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).expect("chmod");
    }
    path
}

fn read_jsonl_events(path: &std::path::Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).expect("parse jsonl event"))
        .collect()
}

fn fast_supervisor_config(fallback_to_new_on_resume_error: bool) -> AcpSupervisorConfig {
    AcpSupervisorConfig {
        session: AcpSessionConfig {
            transport: AcpTransportConfig {
                rpc_timeout: Duration::from_secs(5),
                lifecycle_rpc_timeout: Duration::from_secs(5),
                graceful_exit_timeout: Duration::from_millis(150),
                term_exit_timeout: Duration::from_millis(150),
            },
            ..AcpSessionConfig::default()
        },
        fallback_to_new_on_resume_error,
        ..AcpSupervisorConfig::default()
    }
}

#[tokio::test]
async fn acp_supervisor_skips_unsupported_resume_and_recovers_on_closed_transport() {
    let temp = TempDir::new().expect("temp dir");
    let script = write_resume_cap_mock(&temp, "mock_resume_cap.py");

    let make_driver = |mode: &str, state_file: &std::path::Path| -> Arc<dyn AcpDriver> {
        Arc::new(AuthVerifyResumeDriver {
            inner: GenericAcpDriver::new("mock-resume-cap", script.to_string_lossy().to_string())
                .with_env("MOCK_RESUME_MODE", mode)
                .with_env(
                    "MOCK_RESUME_STATE_FILE",
                    state_file.to_string_lossy().to_string(),
                ),
        })
    };

    // 1. Agent advertising neither `supports_resume` nor `supports_load`:
    //    with fallback enabled, opens via `session/new` without emitting `session/resume` or `session/load`.
    let no_caps_log = temp.path().join("no_caps_fallback.jsonl");
    let no_caps_sup = AcpSessionSupervisor::new(
        make_driver("no_caps", &no_caps_log),
        Arc::new(AutoApprovePermissionHandler),
        fast_supervisor_config(true),
    );
    let no_caps_res = no_caps_sup
        .run_turn(
            SupervisedSessionRequest::new("lane-no-caps", temp.path())
                .with_preferred_session_id("saved-session-1"),
            AcpPromptRequest::text("m1", "hello"),
        )
        .await
        .expect("no-caps fallback should open new session");
    assert_eq!(
        no_caps_res.attach_mode,
        SessionAttachMode::CreatedAfterResumeFallback
    );
    assert!(no_caps_res.turn.response_text.starts_with("OK:fresh-"));
    let no_caps_events = read_jsonl_events(&no_caps_log);
    let no_caps_methods: Vec<&str> = no_caps_events
        .iter()
        .filter_map(|ev| ev["method"].as_str())
        .collect();
    assert!(
        !no_caps_methods.contains(&"session/resume") && !no_caps_methods.contains(&"session/load"),
        "must not send session/resume or session/load when unsupported: {no_caps_methods:?}"
    );
    assert!(no_caps_methods.contains(&"session/new"));
    no_caps_sup.shutdown_all().await;

    // 2. Same agent with fallback disabled returns UnsupportedCapability without sending resume/load/new.
    let no_caps_strict_log = temp.path().join("no_caps_strict.jsonl");
    let no_caps_strict_sup = AcpSessionSupervisor::new(
        make_driver("no_caps", &no_caps_strict_log),
        Arc::new(AutoApprovePermissionHandler),
        fast_supervisor_config(false),
    );
    let strict_err = no_caps_strict_sup
        .run_turn(
            SupervisedSessionRequest::new("lane-no-caps-strict", temp.path())
                .with_preferred_session_id("saved-session-2"),
            AcpPromptRequest::text("m2", "hello"),
        )
        .await
        .expect_err("disabled fallback must fail on unsupported resume/load");
    assert!(
        matches!(strict_err, AcpError::UnsupportedCapability(_)),
        "expected UnsupportedCapability, got {strict_err:?}"
    );
    let strict_methods: Vec<String> = read_jsonl_events(&no_caps_strict_log)
        .into_iter()
        .filter_map(|ev| ev["method"].as_str().map(str::to_string))
        .collect();
    assert_eq!(strict_methods, vec!["initialize".to_string()]);
    no_caps_strict_sup.shutdown_all().await;

    // 3. Direct AcpSession::resume_session also enforces `supports_resume()` without sending RPC.
    let direct_log = temp.path().join("direct_resume.jsonl");
    let direct_session = AcpSession::spawn(
        make_driver("no_caps", &direct_log),
        &AcpLaunchContext {
            session_key: "lane-direct".to_string(),
            workspace_root: temp.path().to_path_buf(),
            ..Default::default()
        },
        Arc::new(AutoApprovePermissionHandler),
        fast_supervisor_config(true).session,
    )
    .await
    .expect("spawn direct session");
    direct_session.initialize().await.expect("init direct");
    let direct_err = direct_session
        .resume_session(
            "saved-direct",
            &AcpSessionContext {
                session_key: "lane-direct".to_string(),
                workspace_root: temp.path().to_path_buf(),
                ..Default::default()
            },
        )
        .await
        .expect_err("direct resume_session must reject unsupported capability");
    assert!(
        matches!(direct_err, AcpError::UnsupportedCapability(_)),
        "expected UnsupportedCapability, got {direct_err:?}"
    );
    let direct_methods: Vec<String> = read_jsonl_events(&direct_log)
        .into_iter()
        .filter_map(|ev| ev["method"].as_str().map(str::to_string))
        .collect();
    assert_eq!(direct_methods, vec!["initialize".to_string()]);
    direct_session.shutdown().await;

    // 4. Subprocess closing transport during `session/resume`, `session/load`, or immediately
    //    after an RPC error on `session/resume` respawns once and falls back to `session/new`.
    for mode in [
        "exit_on_resume",
        "exit_on_load",
        "rpc_error_then_exit_on_resume",
    ] {
        let log_path = temp.path().join(format!("{mode}.jsonl"));
        let sup = AcpSessionSupervisor::new(
            make_driver(mode, &log_path),
            Arc::new(AutoApprovePermissionHandler),
            fast_supervisor_config(true),
        );
        let attached = sup
            .run_turn(
                SupervisedSessionRequest::new(format!("lane-{mode}"), temp.path())
                    .with_preferred_session_id("stale-crash-session"),
                AcpPromptRequest::text("m-crash", "hello"),
            )
            .await
            .unwrap_or_else(|err| panic!("mode {mode} must respawn and recover: {err:?}"));
        assert_eq!(
            attached.attach_mode,
            SessionAttachMode::CreatedAfterResumeFallback,
            "mode {mode} attach mode"
        );
        assert!(attached.turn.response_text.starts_with("OK:fresh-"));
        let events = read_jsonl_events(&log_path);
        let init_pids: Vec<u64> = events
            .iter()
            .filter(|ev| ev["method"] == "initialize")
            .filter_map(|ev| ev["pid"].as_u64())
            .collect();
        assert_eq!(
            init_pids.len(),
            2,
            "mode {mode} must respawn exactly once: {events:?}"
        );
        assert_ne!(init_pids[0], init_pids[1]);
        sup.shutdown_all().await;
    }

    // 5. With fallback disabled, closed transport on `session/resume` propagates the error
    //    without respawning or calling `session/new`.
    let closed_no_fallback_log = temp.path().join("closed_no_fallback.jsonl");
    let closed_no_fallback_sup = AcpSessionSupervisor::new(
        make_driver("exit_on_resume", &closed_no_fallback_log),
        Arc::new(AutoApprovePermissionHandler),
        fast_supervisor_config(false),
    );
    let closed_err = closed_no_fallback_sup
        .run_turn(
            SupervisedSessionRequest::new("lane-closed-strict", temp.path())
                .with_preferred_session_id("stale-crash-strict"),
            AcpPromptRequest::text("m-strict", "hello"),
        )
        .await
        .expect_err("disabled fallback must propagate closed transport error");
    assert!(
        matches!(closed_err, AcpError::Closed { .. } | AcpError::Transport(_)),
        "expected Closed/Transport error, got {closed_err:?}"
    );
    let closed_events = read_jsonl_events(&closed_no_fallback_log);
    assert_eq!(
        closed_events
            .iter()
            .filter(|ev| ev["method"] == "initialize")
            .count(),
        1,
        "must not respawn when fallback is disabled: {closed_events:?}"
    );
    assert!(!closed_events.iter().any(|ev| ev["method"] == "session/new"));
    closed_no_fallback_sup.shutdown_all().await;

    // 6. Auth and verification errors on `session/resume` propagate without fallback even when
    //    the subprocess exits immediately after sending the error.
    for (mode, expect_auth) in [
        ("auth_error_on_resume", true),
        ("verify_error_on_resume", false),
    ] {
        let log_path = temp.path().join(format!("{mode}.jsonl"));
        let sup = AcpSessionSupervisor::new(
            make_driver(mode, &log_path),
            Arc::new(AutoApprovePermissionHandler),
            fast_supervisor_config(true),
        );
        let err = sup
            .run_turn(
                SupervisedSessionRequest::new(format!("lane-{mode}"), temp.path())
                    .with_preferred_session_id("saved-auth-session"),
                AcpPromptRequest::text("m-auth", "hello"),
            )
            .await
            .expect_err("auth/verify error must fail without fallback");
        if expect_auth {
            assert!(
                err.is_auth_required(),
                "expected auth error for {mode}, got {err:?}"
            );
        } else {
            assert!(
                err.is_verification_required(),
                "expected verification error for {mode}, got {err:?}"
            );
        }
        let events = read_jsonl_events(&log_path);
        assert_eq!(
            events
                .iter()
                .filter(|ev| ev["method"] == "initialize")
                .count(),
            1,
            "mode {mode} must not respawn: {events:?}"
        );
        assert!(
            !events.iter().any(|ev| ev["method"] == "session/new"),
            "mode {mode} must not fall back to session/new: {events:?}"
        );
        sup.shutdown_all().await;
    }
}
