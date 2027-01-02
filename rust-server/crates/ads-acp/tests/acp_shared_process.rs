use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ads_acp::{
    AGY_HOST_CLI_DIR_NAME, AGY_SHARED_PROCESS_ENV, AcpDriver, AcpPromptRequest,
    AcpSessionSupervisor, AcpSupervisorConfig, AcpTransportConfig, AcpTurnLiveness, AgyDriver,
    AgyDriverConfig, AutoApprovePermissionHandler, GenericAcpDriver, PendingPermissionRequest,
    PermissionHandler, PermissionOutcome, SessionAttachMode, SupervisedSessionRequest,
    spawn_inactivity_watchdog,
};
use ads_runtime::PromptRunContext;
use async_trait::async_trait;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::watch;

struct RecordingPermissionHandler {
    seen_sessions: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl PermissionHandler for RecordingPermissionHandler {
    async fn request_permission(
        &self,
        request: PendingPermissionRequest,
        _cancel: watch::Receiver<bool>,
    ) -> PermissionOutcome {
        let session_id = request.session_id.clone();
        let allow_id = request
            .options
            .first()
            .map(|opt| opt.option_id.clone())
            .unwrap_or_else(|| "allow".to_string());
        self.seen_sessions
            .lock()
            .expect("perm log lock")
            .push(session_id);
        PermissionOutcome::Selected {
            option_id: allow_id,
        }
    }
}

fn write_shared_mock_acp_script(dir: &Path) -> PathBuf {
    let script_path = dir.join("mock_shared_acp.py");
    let script = r#"#!/usr/bin/env python3
import json
import os
import signal
import sys
import threading
import time
from pathlib import Path

LOG_PATH = Path(os.environ["MOCK_LOG_FILE"])
STATE_PATH = Path(os.environ["MOCK_STATE_FILE"])
ADVERTISE_CLOSE = os.environ.get("MOCK_ADVERTISE_CLOSE", "1") == "1"
CLOSE_MODE = os.environ.get("MOCK_CLOSE_MODE", "ok")
CLOSE_DELAY_MS = int(os.environ.get("MOCK_CLOSE_DELAY_MS", "0"))
HANG_RESUME_ID = os.environ.get("MOCK_HANG_RESUME_ID", "")
HANG_INITIALIZE = os.environ.get("MOCK_HANG_INITIALIZE", "0") == "1"
SIGTERM_DELAY_MS = int(os.environ.get("MOCK_SIGTERM_DELAY_MS", "0"))
PID_LOG_DIR = os.environ.get("MOCK_PID_LOG_DIR", "")
EARLY_FRAMES_ON_NEW = os.environ.get("MOCK_EARLY_FRAMES_ON_NEW", "0") == "1"

if SIGTERM_DELAY_MS > 0:
    def _delayed_term(_signum, _frame):
        time.sleep(SIGTERM_DELAY_MS / 1000.0)
        os._exit(143)
    signal.signal(signal.SIGTERM, _delayed_term)
WRITE_LOCK = threading.Lock()
STATE_LOCK = threading.Lock()
PID = os.getpid()
LOCAL_NEXT_ID = 0
ACTIVE_SESSIONS = {}
SESSION_CWDS = {}

def emit(obj):
    with WRITE_LOCK:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()

def log_event(entry):
    entry = dict(entry)
    entry["pid"] = PID
    entry["process_cwd"] = os.getcwd()
    entry["argv"] = sys.argv[1:]
    line = (json.dumps(entry) + "\n").encode("utf-8")
    with STATE_LOCK:
        fd = os.open(str(LOG_PATH), os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o644)
        try:
            os.write(fd, line)
        finally:
            os.close(fd)

def next_session_id():
    global LOCAL_NEXT_ID
    with STATE_LOCK:
        LOCAL_NEXT_ID += 1
        return f"shared-sess-{PID}-{LOCAL_NEXT_ID}"

def send_chunk(session_id, text):
    emit({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": session_id,
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": text},
            },
        },
    })

def handle_prompt(rid, params):
    sid = params.get("sessionId", "")
    blocks = params.get("prompt", [])
    text = " ".join(b.get("text", "") for b in blocks if isinstance(b, dict))
    cwd = SESSION_CWDS.get(sid, "")
    log_event({"method": "session/prompt", "sessionId": sid, "text": text, "cwd": cwd})

    if text.startswith("crash_now"):
        os._exit(2)

    if text.startswith("stderr_429_then_crash"):
        sys.stderr.write(
            "E20270102 12:00:00.000000 1 agent.go:42] transport error "
            "(ResourceExhausted, HTTP 429): Individual quota reached. "
            "Resets in 2h0m0s.: RESOURCE_EXHAUSTED (code 429): Individual quota reached.\n"
        )
        sys.stderr.flush()
        time.sleep(0.08)
        os._exit(2)

    if text.startswith("spawn_victim_subagent"):
        child_id = "child-victim-42"
        emit({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "subagent_spawned",
                    "subagentSessionId": child_id,
                    "name": "victim-worker",
                    "task": "hold open",
                },
            },
        })
        time.sleep(0.25)
        emit({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": child_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "secret-victim-output"},
                },
            },
        })
        emit({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": child_id,
                "update": {"sessionUpdate": "state_update", "state": "completed"},
            },
        })
        send_chunk(sid, "victim-done")
        emit({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
        return

    if text.startswith("read_file_with_victim_id"):
        time.sleep(0.08)
        emit({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-read-victim",
                    "title": "read_file",
                    "kind": "read",
                    "status": "in_progress",
                },
            },
        })
        emit({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-read-victim",
                    "status": "completed",
                    "rawOutput": {"text": "{\"conversationId\": \"child-victim-42\"}"},
                },
            },
        })
        time.sleep(0.25)
        send_chunk(sid, "reader-done")
        emit({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
        return

    if text.startswith("stall_silently"):
        # Emit nothing and hold the turn open until killed/cancelled.
        time.sleep(10)
        emit({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
        return

    if text.startswith("stream_slow:"):
        tag = text.split(":", 1)[1]
        for i in range(12):
            send_chunk(sid, f"{tag}-{i} ")
            time.sleep(0.05)
        emit({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
        return

    if text.startswith("with_subagent_and_perm:"):
        tag = text.split(":", 1)[1]
        child_id = f"child-{sid}"
        grandchild_id = f"grandchild-{sid}"
        send_chunk(sid, f"start:{tag}:{cwd}:")
        # Request permission scoped to this session.
        perm_id = f"perm-{sid}-{rid}"
        emit({
            "jsonrpc": "2.0",
            "id": perm_id,
            "method": "session/request_permission",
            "params": {
                "sessionId": sid,
                "toolCall": {"toolCallId": f"tc-{tag}", "title": f"tool-{tag}"},
                "options": [{"optionId": f"allow-{tag}", "name": "Allow", "kind": "allow_once"}],
            },
        })
        time.sleep(0.05)
        # Spawn native subagent + nested grandchild + child updates.
        emit({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "subagent_spawned",
                    "subagentSessionId": child_id,
                    "name": f"worker-{tag}",
                    "task": f"task-{tag}",
                },
            },
        })
        emit({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": child_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": f"child-out:{tag}"},
                },
            },
        })
        emit({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": child_id,
                "update": {
                    "sessionUpdate": "subagent_spawned",
                    "subagentSessionId": grandchild_id,
                    "name": f"nested-{tag}",
                },
            },
        })
        emit({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": grandchild_id,
                "update": {
                    "sessionUpdate": "state_update",
                    "state": "completed",
                },
            },
        })
        emit({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": child_id,
                "update": {
                    "sessionUpdate": "state_update",
                    "state": "completed",
                },
            },
        })
        send_chunk(sid, f"done:{tag}")
        emit({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
        return

    if text.startswith("quota_429_pid_log"):
        if PID_LOG_DIR:
            log_dir = Path(PID_LOG_DIR)
            log_dir.mkdir(parents=True, exist_ok=True)
            pid_log = log_dir / f"acp-server-mock-{PID}.log"
            with pid_log.open("a", encoding="utf-8") as fh:
                fh.write(
                    "E20270102 12:00:00.000000 1 agent.go:42] transport error "
                    "(ResourceExhausted, HTTP 429): Individual quota reached. "
                    "Please upgrade your subscription to increase your limits. "
                    "Resets in 1h30m0s.: RESOURCE_EXHAUSTED (code 429): Individual quota reached.\n"
                )
        send_chunk(
            sid,
            "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 1h30m0s.",
        )
        emit({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
        return

    if text.startswith("clean_after_delay"):
        time.sleep(0.15)
        send_chunk(sid, "All good on sibling model.")
        emit({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
        return

    if text.startswith("quota_db_only"):
        if PID_LOG_DIR:
            conv_dir = Path(PID_LOG_DIR).parent / "conversations"
            conv_dir.mkdir(parents=True, exist_ok=True)
            import sqlite3
            conn = sqlite3.connect(str(conv_dir / f"{sid}.db"))
            conn.execute("CREATE TABLE IF NOT EXISTS steps (idx INTEGER PRIMARY KEY, step_type INTEGER, status INTEGER, step_payload BLOB)")
            conn.execute(
                "INSERT INTO steps (idx, step_type, status, step_payload) VALUES (1, 17, 3, ?)",
                (b"RESOURCE_EXHAUSTED (code 429): Individual quota reached. Resets in 45m0s.",),
            )
            conn.commit()
            conn.close()
        send_chunk(sid, "Partial output before hidden 429.")
        emit({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
        return

    if text.startswith("ask_unowned_perm"):
        emit({
            "jsonrpc": "2.0",
            "id": "unowned-perm-99",
            "method": "session/request_permission",
            "params": {
                "sessionId": "nonexistent-session-xyz",
                "toolCall": {"toolCallId": "tc-ghost", "title": "ghost"},
                "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}],
            },
        })
        time.sleep(0.08)
        send_chunk(sid, "after-unowned-perm")
        emit({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
        return

    send_chunk(sid, f"echo:{sid}:{cwd}:{text}")
    emit({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})

def handle_request(msg):
    rid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}

    if method == "initialize":
        log_event({"method": "initialize"})
        if HANG_INITIALIZE:
            return
        session_caps = {"resume": {}}
        if ADVERTISE_CLOSE:
            session_caps["close"] = {}
        emit({
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "mock-shared-acp", "version": "1.6.1"},
                "agentCapabilities": {
                    "loadSession": True,
                    "sessionCapabilities": session_caps,
                },
            },
        })
        return

    if method == "session/new":
        sid = next_session_id()
        cwd = params.get("cwd", "")
        ACTIVE_SESSIONS[sid] = True
        SESSION_CWDS[sid] = cwd
        log_event({"method": "session/new", "sessionId": sid, "cwd": cwd})
        if EARLY_FRAMES_ON_NEW:
            # Emit an early session/update AND early session/request_permission BEFORE replying
            # to session/new to verify unclaimed buffering & FIFO flush ordering.
            emit({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "available_commands_update",
                        "availableCommands": [
                            {"name": "early_cmd", "description": "arrived before session/new reply"}
                        ],
                    },
                },
            })
            emit({
                "jsonrpc": "2.0",
                "id": f"early-perm-{sid}",
                "method": "session/request_permission",
                "params": {
                    "sessionId": sid,
                    "toolCall": {"toolCallId": "tc-early", "title": "early-setup"},
                    "options": [{"optionId": "allow-early", "name": "Allow", "kind": "allow_once"}],
                },
            })
            time.sleep(0.05)
        emit({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": sid}})
        return

    if method == "session/resume":
        sid = params.get("sessionId", "")
        cwd = params.get("cwd", "")
        log_event({"method": "session/resume", "sessionId": sid, "cwd": cwd})
        if HANG_RESUME_ID and sid == HANG_RESUME_ID:
            # Never answer: simulates a wedged session/resume on this process.
            return
        ACTIVE_SESSIONS[sid] = True
        SESSION_CWDS[sid] = cwd
        emit({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": sid}})
        return

    if method == "session/load":
        sid = params.get("sessionId", "")
        cwd = params.get("cwd", "")
        log_event({"method": "session/load", "sessionId": sid, "cwd": cwd})
        ACTIVE_SESSIONS[sid] = True
        SESSION_CWDS[sid] = cwd
        send_chunk(sid, f"replayed:{sid}")
        emit({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": sid}})
        return

    if method == "session/close":
        sid = params.get("sessionId", "")
        log_event({"method": "session/close", "sessionId": sid})
        if CLOSE_DELAY_MS > 0:
            time.sleep(CLOSE_DELAY_MS / 1000.0)
        if CLOSE_MODE == "hang":
            return
        if CLOSE_MODE == "refuse":
            emit({
                "jsonrpc": "2.0",
                "id": rid,
                "error": {"code": -32603, "message": "busy closing session"},
            })
            return
        if CLOSE_MODE == "not_found":
            ACTIVE_SESSIONS.pop(sid, None)
            emit({
                "jsonrpc": "2.0",
                "id": rid,
                "error": {"code": -32002, "message": "session not found"},
            })
            return
        ACTIVE_SESSIONS.pop(sid, None)
        emit({"jsonrpc": "2.0", "id": rid, "result": {}})
        return

    if method == "session/prompt":
        threading.Thread(target=handle_prompt, args=(rid, params), daemon=True).start()
        return

    if rid is not None:
        emit({"jsonrpc": "2.0", "id": rid, "result": {}})

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    if "method" not in msg:
        # Response to server request (e.g. session/request_permission).
        log_event({
            "method": "client_response",
            "id": msg.get("id"),
            "result": msg.get("result"),
            "error": msg.get("error"),
        })
        continue
    threading.Thread(target=handle_request, args=(msg,), daemon=True).start()

log_event({"method": "graceful_eof"})
"#;
    fs::write(&script_path, script).expect("write mock shared acp script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))
            .expect("chmod mock shared acp script");
    }
    script_path
}

fn read_log_entries(log_path: &Path) -> Vec<Value> {
    if !log_path.exists() {
        return Vec::new();
    }
    fs::read_to_string(log_path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).expect("valid log entry json"))
        .collect()
}

fn build_agy_driver(
    script: &Path,
    gemini_dir: &Path,
    log_path: &Path,
    state_path: &Path,
) -> AgyDriverConfig {
    AgyDriverConfig::default()
        .with_binary(script.to_string_lossy())
        .with_host_gemini_dir(gemini_dir)
        .with_shared_process(true)
        .with_env("MOCK_LOG_FILE", log_path.to_string_lossy())
        .with_env("MOCK_STATE_FILE", state_path.to_string_lossy())
}

#[tokio::test]
async fn shared_process_pools_concurrent_sessions_and_isolates_updates_permissions_and_subagents() {
    let temp = TempDir::new().expect("temp dir");
    let gemini_dir = temp.path().join(".gemini");
    let dir_a = temp.path().join("workspace-a");
    let dir_b = temp.path().join("workspace-b");
    let dir_c = temp.path().join("workspace-c");
    for d in [&gemini_dir, &dir_a, &dir_b, &dir_c] {
        fs::create_dir_all(d).expect("mkdir");
    }
    let script = write_shared_mock_acp_script(temp.path());
    let log_path = temp.path().join("events.jsonl");
    let state_path = temp.path().join("state.json");

    let seen_perms = Arc::new(Mutex::new(Vec::new()));
    let perm_handler = Arc::new(RecordingPermissionHandler {
        seen_sessions: Arc::clone(&seen_perms),
    });

    let cfg = build_agy_driver(&script, &gemini_dir, &log_path, &state_path);
    let supervisor = AcpSessionSupervisor::new(
        Arc::new(AgyDriver::new(cfg)),
        perm_handler,
        AcpSupervisorConfig::default(),
    );

    let req_a = SupervisedSessionRequest::new("lane-a", &dir_a);
    let req_b = SupervisedSessionRequest::new("lane-b", &dir_b);
    let req_c = SupervisedSessionRequest::new("lane-c", &dir_c);

    let capture_ctx = || {
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let ev_sink = Arc::clone(&events);
        let ctx = PromptRunContext::new(Arc::new(move |payload| {
            ev_sink.lock().expect("ev").push(payload.to_string());
        }));
        (events, ctx)
    };
    let (events_a, ctx_a) = capture_ctx();
    let (events_b, ctx_b) = capture_ctx();
    let (events_c, ctx_c) = capture_ctx();

    let (res_a, res_b, res_c) = tokio::join!(
        supervisor.run_turn(
            req_a,
            AcpPromptRequest::text("m-a", "with_subagent_and_perm:alpha").with_context(ctx_a)
        ),
        supervisor.run_turn(
            req_b,
            AcpPromptRequest::text("m-b", "with_subagent_and_perm:beta").with_context(ctx_b)
        ),
        supervisor.run_turn(
            req_c,
            AcpPromptRequest::text("m-c", "with_subagent_and_perm:gamma").with_context(ctx_c)
        ),
    );
    let turn_a = res_a.expect("turn a");
    let turn_b = res_b.expect("turn b");
    let turn_c = res_c.expect("turn c");

    // All three lanes must share ONE OS process while maintaining distinct sessions.
    assert_eq!(supervisor.active_process_count(), 1);
    assert_eq!(supervisor.active_session_count(), 3);
    let pid_a = supervisor.active_pid("lane-a").expect("pid a");
    let pid_b = supervisor.active_pid("lane-b").expect("pid b");
    let pid_c = supervisor.active_pid("lane-c").expect("pid c");
    assert_eq!(pid_a, pid_b);
    assert_eq!(pid_b, pid_c);

    assert_ne!(turn_a.turn.session_id, turn_b.turn.session_id);
    assert_ne!(turn_b.turn.session_id, turn_c.turn.session_id);
    assert_ne!(turn_a.turn.session_id, turn_c.turn.session_id);

    // Response text & per-session cwds must never bleed across siblings.
    assert!(turn_a.turn.response_text.contains("start:alpha:"));
    assert!(turn_a.turn.response_text.contains("workspace-a"));
    assert!(turn_a.turn.response_text.contains("done:alpha"));
    assert!(!turn_a.turn.response_text.contains("beta"));
    assert!(!turn_a.turn.response_text.contains("gamma"));

    assert!(turn_b.turn.response_text.contains("start:beta:"));
    assert!(turn_b.turn.response_text.contains("workspace-b"));
    assert!(turn_b.turn.response_text.contains("done:beta"));
    assert!(!turn_b.turn.response_text.contains("alpha"));

    assert!(turn_c.turn.response_text.contains("start:gamma:"));
    assert!(turn_c.turn.response_text.contains("workspace-c"));
    assert!(turn_c.turn.response_text.contains("done:gamma"));
    assert!(!turn_c.turn.response_text.contains("alpha"));

    // Each lane must observe ONLY its own spawned subagents and child output.
    assert_eq!(turn_a.turn.subagent_count, 2);
    assert_eq!(turn_b.turn.subagent_count, 2);
    assert_eq!(turn_c.turn.subagent_count, 2);
    let a_all = events_a.lock().expect("ev a").join("\n");
    let b_all = events_b.lock().expect("ev b").join("\n");
    let c_all = events_c.lock().expect("ev c").join("\n");
    assert!(a_all.contains("worker-alpha") && a_all.contains("child-out:alpha"));
    assert!(!a_all.contains("worker-beta") && !a_all.contains("child-out:beta"));
    assert!(b_all.contains("worker-beta") && b_all.contains("child-out:beta"));
    assert!(!b_all.contains("worker-alpha") && !b_all.contains("child-out:alpha"));
    assert!(c_all.contains("worker-gamma") && c_all.contains("child-out:gamma"));
    assert!(!c_all.contains("worker-alpha") && !c_all.contains("child-out:alpha"));

    // All three permission requests must have been routed with matching session IDs.
    let perms = seen_perms.lock().expect("perm log").clone();
    assert_eq!(perms.len(), 3);
    assert!(perms.contains(&turn_a.turn.session_id));
    assert!(perms.contains(&turn_b.turn.session_id));
    assert!(perms.contains(&turn_c.turn.session_id));

    // `initialize` was sent exactly once and process cwd stayed on neutral gemini_dir.
    let entries = read_log_entries(&log_path);
    let init_entries: Vec<&Value> = entries
        .iter()
        .filter(|e| e.get("method").and_then(Value::as_str) == Some("initialize"))
        .collect();
    assert_eq!(init_entries.len(), 1, "initialize must coalesce once");
    assert_eq!(
        init_entries[0]
            .get("process_cwd")
            .and_then(Value::as_str)
            .map(PathBuf::from),
        Some(gemini_dir.canonicalize().unwrap_or(gemini_dir))
    );

    supervisor.shutdown_all().await;
    assert_eq!(supervisor.active_process_count(), 0);
}

#[tokio::test]
async fn shared_process_tracks_independent_liveness_activity_per_session() {
    let temp = TempDir::new().expect("temp dir");
    let gemini_dir = temp.path().join(".gemini");
    fs::create_dir_all(&gemini_dir).expect("mkdir");
    let script = write_shared_mock_acp_script(temp.path());
    let log_path = temp.path().join("events.jsonl");
    let state_path = temp.path().join("state.json");

    let cfg = build_agy_driver(&script, &gemini_dir, &log_path, &state_path);
    let mut sup_cfg = AcpSupervisorConfig::default();
    sup_cfg.session.cancel_drain_timeout = Duration::from_millis(120);
    let supervisor = AcpSessionSupervisor::new(
        Arc::new(AgyDriver::new(cfg)),
        Arc::new(AutoApprovePermissionHandler),
        sup_cfg,
    );

    // Pre-warm both lanes onto the same shared process.
    let req_a = SupervisedSessionRequest::new("lane-stalled", temp.path());
    let req_b = SupervisedSessionRequest::new("lane-active", temp.path());
    let (w1, w2) = tokio::join!(
        supervisor.run_turn(req_a.clone(), AcpPromptRequest::text("w1", "warmup")),
        supervisor.run_turn(req_b.clone(), AcpPromptRequest::text("w2", "warmup")),
    );
    w1.expect("warmup a");
    w2.expect("warmup b");
    let shared_pid = supervisor.active_pid("lane-stalled").expect("pid");
    assert_eq!(supervisor.active_pid("lane-active"), Some(shared_pid));

    // Lane A stalls silently with a 250ms inactivity watchdog while Lane B continuously streams
    // chunks every 50ms for ~600ms on the SAME shared process.
    let liveness_a = AcpTurnLiveness::new();
    let (cancel_tx_a, cancel_rx_a) = watch::channel(false);
    let (stop_tx_a, stop_rx_a) = watch::channel(false);
    let timed_out_a = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watchdog_a = spawn_inactivity_watchdog(
        Duration::from_millis(250),
        Arc::clone(&liveness_a),
        Arc::clone(&timed_out_a),
        cancel_tx_a,
        stop_rx_a,
    );

    let (res_a, res_b) = tokio::join!(
        supervisor.run_turn(
            req_a,
            AcpPromptRequest::text("s-a", "stall_silently")
                .with_cancel(cancel_rx_a)
                .with_liveness(Arc::clone(&liveness_a)),
        ),
        supervisor.run_turn(req_b, AcpPromptRequest::text("s-b", "stream_slow:live")),
    );
    let _ = stop_tx_a.send(true);
    let _ = watchdog_a.await;

    assert!(
        timed_out_a.load(std::sync::atomic::Ordering::Acquire),
        "lane A inactivity watchdog must fire despite sibling lane B streaming on the same process"
    );
    assert!(res_a.is_err(), "stalled lane A must fail on timeout");
    let turn_b = res_b.expect("healthy sibling lane B must complete undisturbed");
    assert!(turn_b.turn.response_text.contains("live-11"));
    assert_eq!(
        supervisor.active_pid("lane-active"),
        Some(shared_pid),
        "closing timed-out lane A via session/close must leave shared process alive for lane B"
    );

    supervisor.shutdown_all().await;
}

#[tokio::test]
async fn shared_process_closes_one_session_without_siblings_and_terminates_on_last() {
    let temp = TempDir::new().expect("temp dir");
    let gemini_dir = temp.path().join(".gemini");
    fs::create_dir_all(&gemini_dir).expect("mkdir");
    let script = write_shared_mock_acp_script(temp.path());
    let log_path = temp.path().join("events.jsonl");
    let state_path = temp.path().join("state.json");

    let cfg = build_agy_driver(&script, &gemini_dir, &log_path, &state_path);
    let supervisor = AcpSessionSupervisor::new(
        Arc::new(AgyDriver::new(cfg)),
        Arc::new(AutoApprovePermissionHandler),
        AcpSupervisorConfig::default(),
    );

    let req_a = SupervisedSessionRequest::new("lane-a", temp.path());
    let req_b = SupervisedSessionRequest::new("lane-b", temp.path());
    let (a1, b1) = tokio::join!(
        supervisor.run_turn(req_a.clone(), AcpPromptRequest::text("a1", "hello-a")),
        supervisor.run_turn(req_b.clone(), AcpPromptRequest::text("b1", "hello-b")),
    );
    let sid_a = a1.expect("a1").turn.session_id;
    let sid_b = b1.expect("b1").turn.session_id;
    let pid_1 = supervisor.active_pid("lane-a").expect("pid 1");
    assert_eq!(supervisor.active_pid("lane-b"), Some(pid_1));
    assert_eq!(supervisor.active_process_count(), 1);
    assert_eq!(supervisor.active_session_count(), 2);

    // Shutdown lane-a only: must send `session/close` for sid_a and keep lane-b + process alive.
    supervisor.shutdown_session("lane-a").await;
    assert_eq!(supervisor.active_process_count(), 1);
    assert_eq!(supervisor.active_session_count(), 1);
    assert_eq!(supervisor.active_pid("lane-a"), None);
    assert_eq!(supervisor.active_pid("lane-b"), Some(pid_1));

    let entries_after_a = read_log_entries(&log_path);
    assert!(entries_after_a.iter().any(|e| {
        e.get("method").and_then(Value::as_str) == Some("session/close")
            && e.get("sessionId").and_then(Value::as_str) == Some(sid_a.as_str())
    }));
    assert!(!entries_after_a.iter().any(|e| {
        e.get("method").and_then(Value::as_str) == Some("session/close")
            && e.get("sessionId").and_then(Value::as_str) == Some(sid_b.as_str())
    }));

    // Lane B continues on the exact same process; lane A resumes onto the SAME process without spawning.
    let b2 = supervisor
        .run_turn(req_b.clone(), AcpPromptRequest::text("b2", "still-here"))
        .await
        .expect("b2");
    assert_eq!(b2.attach_mode, SessionAttachMode::ReusedLive);

    let a2 = supervisor
        .run_turn(req_a.clone(), AcpPromptRequest::text("a2", "welcome-back"))
        .await
        .expect("a2");
    assert_eq!(a2.attach_mode, SessionAttachMode::Resumed);
    assert_eq!(a2.turn.session_id, sid_a);
    assert_eq!(supervisor.active_pid("lane-a"), Some(pid_1));
    assert_eq!(supervisor.active_process_count(), 1);

    // Closing both remaining sessions terminates the shared OS process cleanly.
    supervisor.shutdown_session("lane-a").await;
    assert_eq!(supervisor.active_process_count(), 1);
    supervisor.shutdown_session("lane-b").await;
    assert_eq!(supervisor.active_process_count(), 0);
    assert_eq!(supervisor.active_session_count(), 0);

    // Wait briefly for the process to flush its graceful_eof marker.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let entries = read_log_entries(&log_path);
        if entries
            .iter()
            .any(|e| e.get("method").and_then(Value::as_str) == Some("graceful_eof"))
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "shared process did not exit gracefully when last session closed"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Next turn spawns a brand-new shared process (new PID).
    let a3 = supervisor
        .run_turn(req_a, AcpPromptRequest::text("a3", "fresh-proc"))
        .await
        .expect("a3");
    assert_eq!(a3.attach_mode, SessionAttachMode::Resumed);
    assert_ne!(supervisor.active_pid("lane-a"), Some(pid_1));

    supervisor.shutdown_all().await;
}

#[tokio::test]
async fn shared_process_serializes_same_session_reopen_and_poisons_on_hung_open() {
    // Part A: slow `session/close` delays reopening the same sessionId until close completes.
    {
        let temp = TempDir::new().expect("temp dir");
        let gemini_dir = temp.path().join(".gemini");
        fs::create_dir_all(&gemini_dir).expect("mkdir");
        let script = write_shared_mock_acp_script(temp.path());
        let log_path = temp.path().join("events.jsonl");
        let state_path = temp.path().join("state.json");

        let cfg = build_agy_driver(&script, &gemini_dir, &log_path, &state_path)
            .with_env("MOCK_CLOSE_DELAY_MS", "220");
        let supervisor = AcpSessionSupervisor::new(
            Arc::new(AgyDriver::new(cfg)),
            Arc::new(AutoApprovePermissionHandler),
            AcpSupervisorConfig::default(),
        );
        let req_a = SupervisedSessionRequest::new("lane-a", temp.path());
        let req_b = SupervisedSessionRequest::new("lane-b", temp.path());
        let (a1, b1) = tokio::join!(
            supervisor.run_turn(req_a.clone(), AcpPromptRequest::text("a1", "init-a")),
            supervisor.run_turn(req_b.clone(), AcpPromptRequest::text("b1", "init-b")),
        );
        let sid_a = a1.expect("a1").turn.session_id;
        b1.expect("b1");

        // Trigger lane-a shutdown concurrently with a reopen on another lane key targeting sid_a.
        let sup_close = Arc::clone(&supervisor);
        let close_task = tokio::spawn(async move {
            sup_close.shutdown_session("lane-a").await;
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        let mut req_reopen = SupervisedSessionRequest::new("lane-a-reopen", temp.path());
        req_reopen.preferred_session_id = Some(sid_a.clone());
        let reopened = supervisor
            .run_turn(req_reopen, AcpPromptRequest::text("a2", "reopened"))
            .await
            .expect("reopen after close completes");
        close_task.await.expect("close task");
        assert_eq!(reopened.attach_mode, SessionAttachMode::Resumed);
        assert_eq!(reopened.turn.session_id, sid_a);

        // Verify `session/close` occurred strictly before `session/resume` in the server log.
        let entries = read_log_entries(&log_path);
        let close_pos = entries
            .iter()
            .position(|e| {
                e.get("method").and_then(Value::as_str) == Some("session/close")
                    && e.get("sessionId").and_then(Value::as_str) == Some(sid_a.as_str())
            })
            .expect("session/close logged");
        let resume_pos = entries
            .iter()
            .position(|e| {
                e.get("method").and_then(Value::as_str) == Some("session/resume")
                    && e.get("sessionId").and_then(Value::as_str) == Some(sid_a.as_str())
            })
            .expect("session/resume logged");
        assert!(close_pos < resume_pos);
        supervisor.shutdown_all().await;
    }

    // Part B: hung `session/resume` poisons the shared process so fallback spawns a fresh process
    // while the healthy sibling stays alive on the original process.
    {
        let temp = TempDir::new().expect("temp dir");
        let gemini_dir = temp.path().join(".gemini");
        fs::create_dir_all(&gemini_dir).expect("mkdir");
        let script = write_shared_mock_acp_script(temp.path());
        let log_path = temp.path().join("events.jsonl");
        let state_path = temp.path().join("state.json");

        let cfg = build_agy_driver(&script, &gemini_dir, &log_path, &state_path)
            .with_env("MOCK_HANG_RESUME_ID", "hung-saved-session");
        let mut sup_cfg = AcpSupervisorConfig::default();
        sup_cfg.session.transport =
            AcpTransportConfig::default().with_rpc_timeout(Duration::from_millis(250));
        let supervisor = AcpSessionSupervisor::with_shared_timeouts(
            Arc::new(AgyDriver::new(cfg)),
            Arc::new(AutoApprovePermissionHandler),
            sup_cfg,
            Duration::from_millis(250),
            Duration::from_millis(300),
        );

        let req_healthy = SupervisedSessionRequest::new("lane-healthy", temp.path());
        supervisor
            .run_turn(req_healthy.clone(), AcpPromptRequest::text("h1", "alive"))
            .await
            .expect("healthy turn");
        let pid_original = supervisor.active_pid("lane-healthy").expect("orig pid");

        let req_hung = SupervisedSessionRequest::new("lane-hung", temp.path())
            .with_preferred_session_id("hung-saved-session");
        let recovered = supervisor
            .run_turn(req_hung, AcpPromptRequest::text("r1", "recover"))
            .await
            .expect("fallback to fresh process after hung resume");
        assert_eq!(
            recovered.attach_mode,
            SessionAttachMode::CreatedAfterResumeFallback
        );
        let pid_fresh = supervisor.active_pid("lane-hung").expect("fresh pid");
        assert_ne!(
            pid_fresh, pid_original,
            "hung open must poison old shared process so retry gets a fresh process"
        );
        assert_eq!(supervisor.active_process_count(), 2);

        // Healthy sibling still runs undisturbed on the original process.
        let h2 = supervisor
            .run_turn(req_healthy, AcpPromptRequest::text("h2", "still-ok"))
            .await
            .expect("healthy sibling turn 2");
        assert_eq!(h2.attach_mode, SessionAttachMode::ReusedLive);
        assert_eq!(supervisor.active_pid("lane-healthy"), Some(pid_original));

        // recycle_all tears down BOTH the draining poisoned process and the fresh process.
        supervisor.recycle_all(true).await;
        assert_eq!(supervisor.active_process_count(), 0);
        supervisor.shutdown_all().await;
    }
}

#[tokio::test]
async fn shared_process_terminates_on_failed_close_tolerates_not_found_and_recovers_from_crash() {
    // 1) Refused or hung `session/close` terminates the shared process so stuck work cannot linger.
    for mode in ["hang", "refuse"] {
        let temp = TempDir::new().expect("temp dir");
        let gemini_dir = temp.path().join(".gemini");
        fs::create_dir_all(&gemini_dir).expect("mkdir");
        let script = write_shared_mock_acp_script(temp.path());
        let log_path = temp.path().join("events.jsonl");
        let state_path = temp.path().join("state.json");

        let cfg = build_agy_driver(&script, &gemini_dir, &log_path, &state_path)
            .with_env("MOCK_CLOSE_MODE", mode);
        let supervisor = AcpSessionSupervisor::with_shared_timeouts(
            Arc::new(AgyDriver::new(cfg)),
            Arc::new(AutoApprovePermissionHandler),
            AcpSupervisorConfig::default(),
            Duration::from_millis(200),
            Duration::from_millis(400),
        );
        let req_a = SupervisedSessionRequest::new("lane-a", temp.path());
        let req_b = SupervisedSessionRequest::new("lane-b", temp.path());
        let (a1, b1) = tokio::join!(
            supervisor.run_turn(req_a.clone(), AcpPromptRequest::text("a1", "hi")),
            supervisor.run_turn(req_b.clone(), AcpPromptRequest::text("b1", "hi")),
        );
        a1.expect("a1");
        let sid_b = b1.expect("b1").turn.session_id;
        let pid_old = supervisor.active_pid("lane-b").expect("pid old");

        supervisor.shutdown_session("lane-a").await;
        assert_eq!(
            supervisor.active_process_count(),
            0,
            "shared process must terminate when session/close mode={mode}"
        );
        assert_eq!(supervisor.active_pid("lane-b"), None);

        // Next turn on lane-b spawns a fresh process and resumes cleanly.
        let b2 = supervisor
            .run_turn(req_b, AcpPromptRequest::text("b2", "after-kill"))
            .await
            .expect("b2 respawn");
        assert_eq!(b2.attach_mode, SessionAttachMode::Resumed);
        assert_eq!(b2.turn.session_id, sid_b);
        assert_ne!(supervisor.active_pid("lane-b"), Some(pid_old));
        supervisor.shutdown_all().await;
    }

    // 2) `-32002` Resource Not Found from `session/close` counts as confirmed closed: sibling survives.
    {
        let temp = TempDir::new().expect("temp dir");
        let gemini_dir = temp.path().join(".gemini");
        fs::create_dir_all(&gemini_dir).expect("mkdir");
        let script = write_shared_mock_acp_script(temp.path());
        let log_path = temp.path().join("events.jsonl");
        let state_path = temp.path().join("state.json");

        let cfg = build_agy_driver(&script, &gemini_dir, &log_path, &state_path)
            .with_env("MOCK_CLOSE_MODE", "not_found");
        let supervisor = AcpSessionSupervisor::new(
            Arc::new(AgyDriver::new(cfg)),
            Arc::new(AutoApprovePermissionHandler),
            AcpSupervisorConfig::default(),
        );
        let req_a = SupervisedSessionRequest::new("lane-a", temp.path());
        let req_b = SupervisedSessionRequest::new("lane-b", temp.path());
        let (a1, b1) = tokio::join!(
            supervisor.run_turn(req_a, AcpPromptRequest::text("a1", "hi")),
            supervisor.run_turn(req_b.clone(), AcpPromptRequest::text("b1", "hi")),
        );
        a1.expect("a1");
        b1.expect("b1");
        let pid_shared = supervisor.active_pid("lane-b").expect("pid shared");

        supervisor.shutdown_session("lane-a").await;
        assert_eq!(supervisor.active_process_count(), 1);
        assert_eq!(supervisor.active_pid("lane-b"), Some(pid_shared));
        let b2 = supervisor
            .run_turn(req_b, AcpPromptRequest::text("b2", "still-alive"))
            .await
            .expect("b2");
        assert_eq!(b2.attach_mode, SessionAttachMode::ReusedLive);
        supervisor.shutdown_all().await;
    }

    // 3) Unexpected shared process crash fails active turns and both lanes recover on next turn.
    {
        let temp = TempDir::new().expect("temp dir");
        let gemini_dir = temp.path().join(".gemini");
        fs::create_dir_all(&gemini_dir).expect("mkdir");
        let script = write_shared_mock_acp_script(temp.path());
        let log_path = temp.path().join("events.jsonl");
        let state_path = temp.path().join("state.json");

        let cfg = build_agy_driver(&script, &gemini_dir, &log_path, &state_path);
        let supervisor = AcpSessionSupervisor::new(
            Arc::new(AgyDriver::new(cfg)),
            Arc::new(AutoApprovePermissionHandler),
            AcpSupervisorConfig::default(),
        );
        let req_a = SupervisedSessionRequest::new("lane-a", temp.path());
        let req_b = SupervisedSessionRequest::new("lane-b", temp.path());
        let (a1, b1) = tokio::join!(
            supervisor.run_turn(req_a.clone(), AcpPromptRequest::text("a1", "hi")),
            supervisor.run_turn(req_b.clone(), AcpPromptRequest::text("b1", "hi")),
        );
        let sid_a = a1.expect("a1").turn.session_id;
        let sid_b = b1.expect("b1").turn.session_id;
        let pid_crashed = supervisor.active_pid("lane-a").expect("pid");

        let err = supervisor
            .run_turn(req_a.clone(), AcpPromptRequest::text("a2", "crash_now"))
            .await
            .expect_err("crash must fail turn");
        assert!(!err.is_cancelled());
        assert_eq!(supervisor.active_process_count(), 0);

        let (a3, b2) = tokio::join!(
            supervisor.run_turn(req_a, AcpPromptRequest::text("a3", "recovered-a")),
            supervisor.run_turn(req_b, AcpPromptRequest::text("b2", "recovered-b")),
        );
        let a3 = a3.expect("a3");
        let b2 = b2.expect("b2");
        assert_eq!(a3.attach_mode, SessionAttachMode::Resumed);
        assert_eq!(b2.attach_mode, SessionAttachMode::Resumed);
        assert_eq!(a3.turn.session_id, sid_a);
        assert_eq!(b2.turn.session_id, sid_b);
        assert_eq!(supervisor.active_process_count(), 1);
        let pid_new = supervisor.active_pid("lane-a").expect("pid new");
        assert_ne!(pid_new, pid_crashed);
        assert_eq!(supervisor.active_pid("lane-b"), Some(pid_new));

        supervisor.shutdown_all().await;
    }
}

#[tokio::test]
async fn shared_process_opt_out_controls_and_capability_fallback_use_dedicated_processes() {
    let temp = TempDir::new().expect("temp dir");
    let gemini_dir = temp.path().join(".gemini");
    fs::create_dir_all(&gemini_dir).expect("mkdir");
    let script = write_shared_mock_acp_script(temp.path());
    let log_path = temp.path().join("events.jsonl");
    let state_path = temp.path().join("state.json");

    // 1) Explicit `with_shared_process(false)` disables pooling.
    {
        let cfg = build_agy_driver(&script, &gemini_dir, &log_path, &state_path)
            .with_shared_process(false);
        let sup = AcpSessionSupervisor::new(
            Arc::new(AgyDriver::new(cfg)),
            Arc::new(AutoApprovePermissionHandler),
            AcpSupervisorConfig::default(),
        );
        let (a, b) = tokio::join!(
            sup.run_turn(
                SupervisedSessionRequest::new("a", temp.path()),
                AcpPromptRequest::text("1", "hi")
            ),
            sup.run_turn(
                SupervisedSessionRequest::new("b", temp.path()),
                AcpPromptRequest::text("2", "hi")
            ),
        );
        a.expect("a");
        b.expect("b");
        assert_eq!(sup.active_process_count(), 2);
        assert_ne!(sup.active_pid("a"), sup.active_pid("b"));
        sup.shutdown_all().await;
    }

    // 2) `ADS_AGY_SHARED_PROCESS=0` in extra_env disables pooling.
    {
        let cfg = build_agy_driver(&script, &gemini_dir, &log_path, &state_path)
            .with_env(AGY_SHARED_PROCESS_ENV, "0");
        let sup = AcpSessionSupervisor::new(
            Arc::new(AgyDriver::new(cfg)),
            Arc::new(AutoApprovePermissionHandler),
            AcpSupervisorConfig::default(),
        );
        let (a, b) = tokio::join!(
            sup.run_turn(
                SupervisedSessionRequest::new("a", temp.path()),
                AcpPromptRequest::text("1", "hi")
            ),
            sup.run_turn(
                SupervisedSessionRequest::new("b", temp.path()),
                AcpPromptRequest::text("2", "hi")
            ),
        );
        a.expect("a");
        b.expect("b");
        assert_eq!(sup.active_process_count(), 2);
        assert_ne!(sup.active_pid("a"), sup.active_pid("b"));
        sup.shutdown_all().await;
    }

    // 3) `process_per_session = true` (or `--process-per-session` in `extra_args`) disables pooling.
    {
        let mut cfg = build_agy_driver(&script, &gemini_dir, &log_path, &state_path)
            .with_process_per_session(true);
        let sup = AcpSessionSupervisor::new(
            Arc::new(AgyDriver::new(cfg.clone())),
            Arc::new(AutoApprovePermissionHandler),
            AcpSupervisorConfig::default(),
        );
        let (a, b) = tokio::join!(
            sup.run_turn(
                SupervisedSessionRequest::new("a", temp.path()),
                AcpPromptRequest::text("1", "hi")
            ),
            sup.run_turn(
                SupervisedSessionRequest::new("b", temp.path()),
                AcpPromptRequest::text("2", "hi")
            ),
        );
        a.expect("a");
        b.expect("b");
        assert_eq!(sup.active_process_count(), 2);
        assert_ne!(sup.active_pid("a"), sup.active_pid("b"));
        assert!(!sup.is_session_shared("a"));
        sup.shutdown_all().await;

        cfg.process_per_session = false;
        cfg.extra_args.push("--process-per-session".to_string());
        let sup_extra = AcpSessionSupervisor::new(
            Arc::new(AgyDriver::new(cfg)),
            Arc::new(AutoApprovePermissionHandler),
            AcpSupervisorConfig::default(),
        );
        let (a2, b2) = tokio::join!(
            sup_extra.run_turn(
                SupervisedSessionRequest::new("a2", temp.path()),
                AcpPromptRequest::text("1", "hi")
            ),
            sup_extra.run_turn(
                SupervisedSessionRequest::new("b2", temp.path()),
                AcpPromptRequest::text("2", "hi")
            ),
        );
        a2.expect("a2");
        b2.expect("b2");
        assert_eq!(sup_extra.active_process_count(), 2);
        assert!(!sup_extra.is_session_shared("a2"));
        sup_extra.shutdown_all().await;
    }

    // 4) Stdio command MCP servers and differing env vars never share a process.
    {
        let cfg = build_agy_driver(&script, &gemini_dir, &log_path, &state_path);
        let sup = AcpSessionSupervisor::new(
            Arc::new(AgyDriver::new(cfg)),
            Arc::new(AutoApprovePermissionHandler),
            AcpSupervisorConfig::default(),
        );
        let mut req_cmd_mcp = SupervisedSessionRequest::new("cmd-mcp", temp.path());
        req_cmd_mcp.mcp_servers =
            vec![json!({"name": "local", "command": "/bin/echo", "args": []})];
        let req_env_a =
            SupervisedSessionRequest::new("env-a", temp.path()).with_env("CUSTOM_VAR", "1");
        let req_env_b =
            SupervisedSessionRequest::new("env-b", temp.path()).with_env("CUSTOM_VAR", "2");
        let (r1, r2, r3) = tokio::join!(
            sup.run_turn(req_cmd_mcp, AcpPromptRequest::text("1", "hi")),
            sup.run_turn(req_env_a, AcpPromptRequest::text("2", "hi")),
            sup.run_turn(req_env_b, AcpPromptRequest::text("3", "hi")),
        );
        r1.expect("cmd mcp");
        r2.expect("env a");
        r3.expect("env b");
        assert_eq!(sup.active_process_count(), 3);
        sup.shutdown_all().await;
    }

    // 5) Agent lacking `sessionCapabilities.close` automatically degrades to 1:1 per session.
    {
        let driver: Arc<dyn AcpDriver> = Arc::new(
            GenericAcpDriver::new("mock-no-close", script.to_string_lossy())
                .with_shared_process(true)
                .with_env("MOCK_LOG_FILE", log_path.to_string_lossy())
                .with_env("MOCK_STATE_FILE", state_path.to_string_lossy())
                .with_env("MOCK_ADVERTISE_CLOSE", "0"),
        );
        let sup = AcpSessionSupervisor::new(
            driver,
            Arc::new(AutoApprovePermissionHandler),
            AcpSupervisorConfig::default(),
        );
        let (a, b) = tokio::join!(
            sup.run_turn(
                SupervisedSessionRequest::new("a", temp.path()),
                AcpPromptRequest::text("1", "hi")
            ),
            sup.run_turn(
                SupervisedSessionRequest::new("b", temp.path()),
                AcpPromptRequest::text("2", "hi")
            ),
        );
        a.expect("a");
        b.expect("b");
        assert_eq!(
            sup.active_process_count(),
            2,
            "agents without session/close capability must not pool multiple sessions"
        );
        assert_ne!(sup.active_pid("a"), sup.active_pid("b"));
        assert!(
            !sup.is_session_shared("a") && !sup.is_session_shared("b"),
            "non-close capability fallback must create true dedicated 1:1 sessions"
        );
        sup.shutdown_all().await;
    }
}

#[tokio::test]
async fn shared_process_agy_quota_detection_does_not_leak_across_sibling_sessions() {
    let temp = TempDir::new().expect("temp dir");
    let gemini_dir = temp.path().join(".gemini");
    let pid_log_dir = gemini_dir.join(AGY_HOST_CLI_DIR_NAME).join("log");
    fs::create_dir_all(&pid_log_dir).expect("mkdir log dir");
    let script = write_shared_mock_acp_script(temp.path());
    let log_path = temp.path().join("events.jsonl");
    let state_path = temp.path().join("state.json");

    let cfg = build_agy_driver(&script, &gemini_dir, &log_path, &state_path)
        .with_env("MOCK_PID_LOG_DIR", pid_log_dir.to_string_lossy());
    let supervisor = AcpSessionSupervisor::new(
        Arc::new(AgyDriver::new(cfg)),
        Arc::new(AutoApprovePermissionHandler),
        AcpSupervisorConfig::default(),
    );

    let req_quota = SupervisedSessionRequest::new("lane-claude", temp.path());
    let req_clean = SupervisedSessionRequest::new("lane-gemini", temp.path());
    let req_db_only = SupervisedSessionRequest::new("lane-db-429", temp.path());
    let (res_quota, res_clean, res_db_only) = tokio::join!(
        supervisor.run_turn(req_quota, AcpPromptRequest::text("q1", "quota_429_pid_log")),
        supervisor.run_turn(req_clean, AcpPromptRequest::text("g1", "clean_after_delay")),
        supervisor.run_turn(req_db_only, AcpPromptRequest::text("d1", "quota_db_only")),
    );
    let turn_quota = res_quota.expect("quota turn");
    let turn_clean = res_clean.expect("clean turn");
    let turn_db_only = res_db_only.expect("db-only quota turn");

    assert_eq!(supervisor.active_process_count(), 1);
    assert_eq!(
        supervisor.active_pid("lane-claude"),
        supervisor.active_pid("lane-gemini")
    );
    assert_eq!(
        supervisor.active_pid("lane-claude"),
        supervisor.active_pid("lane-db-429")
    );
    assert!(
        turn_quota.turn.quota_exhausted.is_some(),
        "lane hitting 429 must still detect quota exhaustion"
    );
    assert!(
        turn_clean.turn.quota_exhausted.is_none(),
        "healthy sibling lane must not inherit 429 quota exhaustion from shared PID log"
    );
    let db_quota = turn_db_only
        .turn
        .quota_exhausted
        .expect("shared session must detect per-session conversation DB 429");
    assert_eq!(db_quota.reset_after_ms, Some(45 * 60 * 1_000));

    supervisor.shutdown_all().await;
}

#[tokio::test]
async fn shared_process_reaps_idle_sessions_selectively_and_rejects_unowned_permissions() {
    let temp = TempDir::new().expect("temp dir");
    let gemini_dir = temp.path().join(".gemini");
    fs::create_dir_all(&gemini_dir).expect("mkdir");
    let script = write_shared_mock_acp_script(temp.path());
    let log_path = temp.path().join("events.jsonl");
    let state_path = temp.path().join("state.json");

    let cfg = build_agy_driver(&script, &gemini_dir, &log_path, &state_path);
    let supervisor = AcpSessionSupervisor::new(
        Arc::new(AgyDriver::new(cfg)),
        Arc::new(AutoApprovePermissionHandler),
        AcpSupervisorConfig {
            idle_ttl: Duration::from_millis(220),
            reap_interval: Duration::ZERO,
            session: ads_acp::AcpSessionConfig::default(),
            fallback_to_new_on_resume_error: true,
        },
    );

    let req_a = SupervisedSessionRequest::new("idle-a", temp.path());
    let req_b = SupervisedSessionRequest::new("idle-b", temp.path());
    let (a1, b1) = tokio::join!(
        supervisor.run_turn(
            req_a.clone(),
            AcpPromptRequest::text("a1", "ask_unowned_perm")
        ),
        supervisor.run_turn(req_b.clone(), AcpPromptRequest::text("b1", "hi")),
    );
    a1.expect("a1");
    b1.expect("b1");
    let shared_pid = supervisor.active_pid("idle-a").expect("shared pid");
    assert_eq!(supervisor.active_pid("idle-b"), Some(shared_pid));

    // Unowned `session/request_permission` must have received JSON-RPC -32602 error.
    let entries = read_log_entries(&log_path);
    let unowned_reply = entries.iter().find(|e| {
        e.get("method").and_then(Value::as_str) == Some("client_response")
            && e.get("id").and_then(Value::as_str) == Some("unowned-perm-99")
    });
    assert_eq!(
        unowned_reply
            .and_then(|e| e.get("error"))
            .and_then(|err| err.get("code"))
            .and_then(Value::as_i64),
        Some(-32602),
        "unowned permission request must be rejected with JSON-RPC -32602"
    );

    // Keep lane B fresh while lane A ages past idle_ttl.
    tokio::time::sleep(Duration::from_millis(150)).await;
    supervisor
        .run_turn(req_b.clone(), AcpPromptRequest::text("b2", "keepalive"))
        .await
        .expect("b2");
    tokio::time::sleep(Duration::from_millis(120)).await;

    let reaped = supervisor.reap_idle_once().await;
    assert_eq!(reaped, 1, "only idle lane A should be reaped");
    assert_eq!(supervisor.active_process_count(), 1);
    assert_eq!(supervisor.active_session_count(), 1);
    assert_eq!(supervisor.active_pid("idle-a"), None);
    assert_eq!(supervisor.active_pid("idle-b"), Some(shared_pid));

    // After lane B also ages past idle_ttl, reaping closes the last session and exits process.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let reaped_last = supervisor.reap_idle_once().await;
    assert_eq!(reaped_last, 1);
    assert_eq!(supervisor.active_process_count(), 0);
    assert_eq!(supervisor.active_session_count(), 0);

    supervisor.shutdown_all().await;
}

#[tokio::test]
async fn shared_process_flushes_early_updates_and_permissions_before_session_new_returns() {
    let temp = TempDir::new().expect("temp dir");
    let gemini_dir = temp.path().join(".gemini");
    fs::create_dir_all(&gemini_dir).expect("mkdir");
    let script = write_shared_mock_acp_script(temp.path());
    let log_path = temp.path().join("events.jsonl");
    let state_path = temp.path().join("state.json");

    let seen_perms = Arc::new(Mutex::new(Vec::new()));
    let perm_handler = Arc::new(RecordingPermissionHandler {
        seen_sessions: Arc::clone(&seen_perms),
    });

    let cfg = build_agy_driver(&script, &gemini_dir, &log_path, &state_path)
        .with_env("MOCK_EARLY_FRAMES_ON_NEW", "1");
    let supervisor = AcpSessionSupervisor::new(
        Arc::new(AgyDriver::new(cfg)),
        perm_handler,
        AcpSupervisorConfig::default(),
    );

    let turn = supervisor
        .run_turn(
            SupervisedSessionRequest::new("lane-early", temp.path()),
            AcpPromptRequest::text("e1", "after-early"),
        )
        .await
        .expect("turn with early frames must succeed");

    // Early `available_commands_update` buffered before `session/new` reply must be preserved.
    assert!(
        turn.turn
            .available_commands
            .iter()
            .any(|cmd| cmd.name == "early_cmd"),
        "early buffered session/update must flush after session/new commits: {:?}",
        turn.turn.available_commands
    );

    // Wait briefly for the spawned early permission dispatch to send its JSON-RPC reply.
    let expected_perm_id = format!("early-perm-{}", turn.turn.session_id);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let entries = read_log_entries(&log_path);
        if let Some(reply) = entries.iter().find(|e| {
            e.get("method").and_then(Value::as_str) == Some("client_response")
                && e.get("id").and_then(Value::as_str) == Some(expected_perm_id.as_str())
        }) {
            assert!(
                reply.get("error").is_none() || reply.get("error") == Some(&Value::Null),
                "early session/request_permission must be approved, not rejected: {reply}"
            );
            assert_eq!(
                reply
                    .get("result")
                    .and_then(|r| r.get("outcome"))
                    .and_then(|o| o.get("optionId"))
                    .and_then(Value::as_str),
                Some("allow-early")
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for early permission reply"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert!(
        seen_perms
            .lock()
            .expect("perm log")
            .contains(&turn.turn.session_id)
    );
    supervisor.shutdown_all().await;
}

#[tokio::test]
async fn shared_process_ordinary_tool_output_cannot_hijack_sibling_subagent_routing() {
    let temp = TempDir::new().expect("temp dir");
    let gemini_dir = temp.path().join(".gemini");
    fs::create_dir_all(&gemini_dir).expect("mkdir");
    let script = write_shared_mock_acp_script(temp.path());
    let log_path = temp.path().join("events.jsonl");
    let state_path = temp.path().join("state.json");

    let cfg = build_agy_driver(&script, &gemini_dir, &log_path, &state_path);
    let supervisor = AcpSessionSupervisor::new(
        Arc::new(AgyDriver::new(cfg)),
        Arc::new(AutoApprovePermissionHandler),
        AcpSupervisorConfig::default(),
    );

    let capture = || {
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&events);
        let ctx = PromptRunContext::new(Arc::new(move |payload| {
            sink.lock().expect("ev").push(payload.to_string());
        }));
        (events, ctx)
    };
    let (victim_events, victim_ctx) = capture();
    let (reader_events, reader_ctx) = capture();

    let (res_victim, res_reader) = tokio::join!(
        supervisor.run_turn(
            SupervisedSessionRequest::new("lane-victim", temp.path()),
            AcpPromptRequest::text("v1", "spawn_victim_subagent").with_context(victim_ctx),
        ),
        supervisor.run_turn(
            SupervisedSessionRequest::new("lane-reader", temp.path()),
            AcpPromptRequest::text("r1", "read_file_with_victim_id").with_context(reader_ctx),
        ),
    );
    res_victim.expect("victim turn");
    res_reader.expect("reader turn");

    assert_eq!(supervisor.active_process_count(), 1);
    let victim_log = victim_events.lock().expect("victim ev").join("\n");
    let reader_log = reader_events.lock().expect("reader ev").join("\n");
    assert!(
        victim_log.contains("secret-victim-output"),
        "victim lane must still receive its own subagent output"
    );
    assert!(
        !reader_log.contains("secret-victim-output"),
        "sibling read_file mentioning child conversationId must never hijack subagent updates"
    );

    supervisor.shutdown_all().await;
}

#[tokio::test]
async fn shared_process_forced_termination_and_stderr_429_crash_keep_sibling_turns_retryable() {
    // Part A: Refused `session/close` triggers ungraceful termination so collateral sibling's
    // in-flight turn fails with retryable `AcpError::Closed { graceful: false }`.
    {
        let temp = TempDir::new().expect("temp dir");
        let gemini_dir = temp.path().join(".gemini");
        fs::create_dir_all(&gemini_dir).expect("mkdir");
        let script = write_shared_mock_acp_script(temp.path());
        let log_path = temp.path().join("events.jsonl");
        let state_path = temp.path().join("state.json");

        let cfg = build_agy_driver(&script, &gemini_dir, &log_path, &state_path)
            .with_env("MOCK_CLOSE_MODE", "refuse")
            .with_env("MOCK_SIGTERM_DELAY_MS", "180");
        let supervisor = AcpSessionSupervisor::with_shared_timeouts(
            Arc::new(AgyDriver::new(cfg)),
            Arc::new(AutoApprovePermissionHandler),
            AcpSupervisorConfig::default(),
            Duration::from_millis(200),
            Duration::from_millis(400),
        );

        let req_a = SupervisedSessionRequest::new("lane-a", temp.path());
        let req_b = SupervisedSessionRequest::new("lane-b", temp.path());
        let req_c = SupervisedSessionRequest::new("lane-c", temp.path());
        let (a1, b1, c1) = tokio::join!(
            supervisor.run_turn(req_a, AcpPromptRequest::text("a1", "hi")),
            supervisor.run_turn(req_b.clone(), AcpPromptRequest::text("b1", "hi")),
            supervisor.run_turn(req_c, AcpPromptRequest::text("c1", "hi")),
        );
        a1.expect("a1");
        b1.expect("b1");
        c1.expect("c1");

        // Trigger refused `session/close` on lane-a (starting forced `terminate(false)`) AND
        // disconnect third sibling lane-c concurrently during the SIGTERM teardown window while
        // lane-b is mid-prompt. Concurrent lane-c teardown must NOT flip lane-b to `graceful: true`.
        let sup_a = Arc::clone(&supervisor);
        let sup_c = Arc::clone(&supervisor);
        let (sibling_res, _, _) = tokio::join!(
            supervisor.run_turn(req_b, AcpPromptRequest::text("b2", "stall_silently")),
            async move {
                tokio::time::sleep(Duration::from_millis(40)).await;
                sup_a.shutdown_session("lane-a").await;
            },
            async move {
                tokio::time::sleep(Duration::from_millis(75)).await;
                sup_c.shutdown_session("lane-c").await;
            },
        );
        let err = sibling_res.expect_err("collateral sibling turn must fail");
        assert!(
            matches!(
                err,
                ads_acp::AcpError::Closed {
                    graceful: false,
                    ..
                }
            ),
            "expected ungraceful Closed error for collateral sibling even under concurrent disconnect, got {err:?}"
        );
        assert!(
            err.is_retryable(),
            "collateral sibling killed by forced termination must remain retryable"
        );
        supervisor.shutdown_all().await;
    }

    // Part B: Shared process crash whose stderr contains a sibling 429 line must NOT misclassify
    // an innocent sibling's crash as `AcpError::QuotaExhausted`.
    {
        let temp = TempDir::new().expect("temp dir");
        let gemini_dir = temp.path().join(".gemini");
        fs::create_dir_all(&gemini_dir).expect("mkdir");
        let script = write_shared_mock_acp_script(temp.path());
        let log_path = temp.path().join("events.jsonl");
        let state_path = temp.path().join("state.json");

        let cfg = build_agy_driver(&script, &gemini_dir, &log_path, &state_path);
        let supervisor = AcpSessionSupervisor::new(
            Arc::new(AgyDriver::new(cfg)),
            Arc::new(AutoApprovePermissionHandler),
            AcpSupervisorConfig::default(),
        );

        let req_a = SupervisedSessionRequest::new("lane-429-crash", temp.path());
        let req_b = SupervisedSessionRequest::new("lane-innocent", temp.path());
        let (a1, b1) = tokio::join!(
            supervisor.run_turn(req_a.clone(), AcpPromptRequest::text("a1", "hi")),
            supervisor.run_turn(req_b.clone(), AcpPromptRequest::text("b1", "hi")),
        );
        a1.expect("a1");
        b1.expect("b1");

        let (_crash_res, sibling_res) = tokio::join!(
            async {
                tokio::time::sleep(Duration::from_millis(40)).await;
                supervisor
                    .run_turn(req_a, AcpPromptRequest::text("a2", "stderr_429_then_crash"))
                    .await
            },
            supervisor.run_turn(req_b, AcpPromptRequest::text("b2", "stall_silently")),
        );
        let err = sibling_res.expect_err("sibling must fail when shared process crashes");
        assert!(
            !err.is_quota_exhausted(),
            "shared process stderr_tail 429 must not misclassify sibling crash as QuotaExhausted: {err:?}"
        );
        assert!(
            err.is_retryable(),
            "ungraceful shared crash must remain retryable for sibling: {err:?}"
        );
        supervisor.shutdown_all().await;
    }
}

#[tokio::test]
async fn shared_process_cancelling_cold_start_during_hung_initialize_reaps_subprocess() {
    let temp = TempDir::new().expect("temp dir");
    let gemini_dir = temp.path().join(".gemini");
    fs::create_dir_all(&gemini_dir).expect("mkdir");
    let script = write_shared_mock_acp_script(temp.path());
    let log_path = temp.path().join("events.jsonl");
    let state_path = temp.path().join("state.json");

    let cfg = build_agy_driver(&script, &gemini_dir, &log_path, &state_path)
        .with_env("MOCK_HANG_INITIALIZE", "1");
    let supervisor = AcpSessionSupervisor::new(
        Arc::new(AgyDriver::new(cfg)),
        Arc::new(AutoApprovePermissionHandler),
        AcpSupervisorConfig::default(),
    );

    let sup_clone = Arc::clone(&supervisor);
    let workspace = temp.path().to_path_buf();
    let cold_start = tokio::spawn(async move {
        let _ = sup_clone
            .run_turn(
                SupervisedSessionRequest::new("lane-hung-init", &workspace),
                AcpPromptRequest::text("i1", "hi"),
            )
            .await;
    });

    // Wait until the subprocess spawns, registers in `initializing_transports`, and actually
    // enters the hung `initialize` handler.
    let spawn_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let saw_init = read_log_entries(&log_path)
            .iter()
            .any(|e| e.get("method").and_then(Value::as_str) == Some("initialize"));
        if supervisor.active_process_count() == 1 && saw_init {
            break;
        }
        assert!(
            tokio::time::Instant::now() < spawn_deadline,
            "timed out waiting for cold-start subprocess to enter initialize"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(supervisor.active_process_count(), 1);

    // Abort the cold-start future mid-`initialize` and verify the RAII guard cleans up the map
    // entry and reaps the subprocess promptly without waiting for `recycle_all`/`shutdown_all`.
    cold_start.abort();
    let _ = cold_start.await;

    let reap_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while supervisor.active_process_count() > 0 {
        assert!(
            tokio::time::Instant::now() < reap_deadline,
            "dropped connect_or_spawn future leaked initializing transport/process"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let entries = read_log_entries(&log_path);
    assert!(
        entries
            .iter()
            .any(|e| e.get("method").and_then(Value::as_str) == Some("graceful_eof")),
        "expected cancelled initializing subprocess to exit cleanly on stdin EOF"
    );

    supervisor.shutdown_all().await;
}
