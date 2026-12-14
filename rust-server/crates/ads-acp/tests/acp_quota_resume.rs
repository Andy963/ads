use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ads_acp::{
    AGY_QUOTA_CONTINUATION_PROMPT, AcpPromptRunner, AcpPromptRunnerConfig, AcpSupervisorConfig,
    AgyDriver, AgyDriverConfig, AgyUsageQuotaBucket, AgyUsageQuotaGroup, AgyUsageQuotaSnapshot,
    build_acp_session_storage_key, load_acp_session_id,
};
use ads_contract::time::now_unix_millis;
use ads_runtime::{LaneTurn, LaneTurnKey, LaneTurnKind, PromptQueueRunner, PromptRunContext};
use ads_state::{HistoryStore, StateDb, WEB_ACOPILOT_NAMESPACE};
use serde_json::{Map, Value, json};

fn write_mock_agy_script(dir: &Path) -> PathBuf {
    let script_path = dir.join("mock-agy-quota.py");
    let script = r#"#!/usr/bin/env python3
import json, os, sys

state_path = os.environ["MOCK_STATE_FILE"]
mode = os.environ.get("MOCK_MODE", "pre_side_effect_quota")

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def load_state():
    if os.path.exists(state_path):
        with open(state_path, "r") as f:
            return json.load(f)
    return {"calls": 0, "resumed_ids": [], "prompts": []}

def save_state(state):
    with open(state_path, "w") as f:
        json.dump(state, f)

active_session = "sess-quota-1"

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": {
                    "loadSession": False,
                    "sessionCapabilities": {"resume": {}},
                },
                "agentInfo": {"name": "mock-agy-quota", "version": "1.0.0"},
                "authMethods": [],
            },
        })
    elif method == "session/new":
        active_session = os.environ.get("MOCK_SESSION_ID", "sess-quota-1")
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": active_session,
                "modes": {
                    "currentModeId": "default",
                    "availableModes": [{"id": "default", "name": "Default"}],
                },
                "configOptions": [],
            },
        })
    elif method == "session/resume":
        active_session = params.get("sessionId") or "sess-quota-1"
        state = load_state()
        state["resumed_ids"].append(active_session)
        save_state(state)
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": active_session,
                "modes": {
                    "currentModeId": "default",
                    "availableModes": [{"id": "default", "name": "Default"}],
                },
                "configOptions": [],
            },
        })
    elif method == "session/set_mode":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "modes": {
                    "currentModeId": params.get("modeId", "default"),
                    "availableModes": [],
                }
            },
        })
    elif method == "session/prompt":
        state = load_state()
        state["calls"] += 1
        call_num = state["calls"]
        prompt_texts = [
            block.get("text", "")
            for block in (params.get("prompt") or [])
            if isinstance(block, dict) and block.get("type") == "text"
        ]
        state["prompts"].append("\n".join(prompt_texts))
        save_state(state)

        session_id = params.get("sessionId", active_session)

        if mode == "pre_side_effect_quota" and call_num == 1:
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {
                            "type": "text",
                            "text": "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 5m.",
                        },
                    },
                },
            })
            send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
        elif mode == "mid_turn_quota_then_ok" and call_num == 1:
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "tc-1",
                        "title": "git status",
                        "status": "in_progress",
                    },
                },
            })
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "tc-1",
                        "status": "completed",
                    },
                },
            })
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {
                            "type": "text",
                            "text": "PR #417 opened and waiting for review.\n⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 2m.",
                        },
                    },
                },
            })
            send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
        elif mode == "rpc_quota_after_tool" and call_num == 1:
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "tc-rpc-1",
                        "title": "cargo check",
                        "status": "in_progress",
                    },
                },
            })
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "tc-rpc-1",
                        "status": "completed",
                    },
                },
            })
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {
                    "code": -32000,
                    "message": "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3m.",
                },
            })
        elif mode == "banner_no_duration":
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {
                            "type": "text",
                            "text": "⚠ Individual quota reached. Please upgrade your subscription to increase your limits.",
                        },
                    },
                },
            })
            send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
        else:
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {
                            "type": "text",
                            "text": "All remaining work completed.",
                        },
                    },
                },
            })
            send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
"#;
    fs::write(&script_path, script).expect("write mock script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&script_path).expect("metadata").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("chmod");
    }
    script_path
}

fn lane_turn(workspace: &Path, client_message_id: &str, payload: Value) -> LaneTurn {
    let now = now_unix_millis();
    LaneTurn {
        key: LaneTurnKey::PromptQueue(1),
        kind: LaneTurnKind::UserPrompt,
        client_message_id: client_message_id.to_string(),
        auth_user_id: "user-1".to_string(),
        user_id: 42,
        session_id: "proj-1".to_string(),
        chat_session_id: "acopilot".to_string(),
        history_key: "user-1::proj-1::acopilot".to_string(),
        logical_history_key: "user-1::proj-1::acopilot".to_string(),
        lane_namespace: WEB_ACOPILOT_NAMESPACE.to_string(),
        lane_generation: 1,
        workspace_root: workspace.to_string_lossy().to_string(),
        payload: payload.as_object().cloned().unwrap_or_else(Map::new),
        history_display_text: None,
        created_at: now,
        started_at: Some(now),
    }
}

fn build_runner(
    db: StateDb,
    script: &Path,
    state_file: &Path,
    mode: &str,
    session_id: &str,
    gemini_dir: &Path,
) -> AcpPromptRunnerConfig {
    let driver = Arc::new(AgyDriver::new(
        AgyDriverConfig::default()
            .with_binary(script.to_string_lossy())
            .with_host_gemini_dir(gemini_dir)
            .with_env("MOCK_STATE_FILE", state_file.to_string_lossy())
            .with_env("MOCK_MODE", mode)
            .with_env("MOCK_SESSION_ID", session_id),
    ));
    let _ = db;
    AcpPromptRunnerConfig::new(driver)
        .with_supervisor_config(AcpSupervisorConfig::default())
        .with_quota_resume_buffer_ms(5_000)
        .with_max_quota_auto_resumes(2)
}

fn format_rfc3339_offset_secs(offset_secs: i64) -> String {
    let target_secs = (now_unix_millis() / 1_000) + offset_secs;
    // Civil date conversion from Unix days (Howard Hinnant's algorithm).
    let z = target_secs.div_euclid(86_400) + 719_468;
    let rem = target_secs.rem_euclid(86_400);
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[tokio::test]
async fn pre_side_effect_quota_banner_schedules_verbatim_retry_preserving_session() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = write_mock_agy_script(dir.path());
    let state_file = dir.path().join("state.json");
    let gemini_dir = dir.path().join("gemini");
    fs::create_dir_all(&gemini_dir).expect("gemini dir");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");
    let config = build_runner(
        db.clone(),
        &script,
        &state_file,
        "pre_side_effect_quota",
        "sess-pre-1",
        &gemini_dir,
    );
    let runner = AcpPromptRunner::new(db.clone(), config);

    let events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let events_sink = Arc::clone(&events);
    let ctx = PromptRunContext::new(Arc::new(move |ev| {
        events_sink.lock().expect("events").push(ev);
    }));

    let before_ms = now_unix_millis();
    let turn = lane_turn(
        dir.path(),
        "cm-pre-1",
        json!({
            "text": "implement feature X",
            "images": [],
            "agentId": "agy",
            "model": "gemini-3-pro",
            "modelReasoningEffort": "high"
        }),
    );
    let outcome = runner.run_lane_turn(turn, ctx).await.expect("run turn");
    assert!(outcome.ok);
    let deferred = outcome
        .deferred_resume
        .expect("deferred resume must be scheduled");
    assert_eq!(deferred.resume_attempt, 1);
    assert_eq!(
        deferred.payload.get("resumeOrigin").and_then(Value::as_str),
        Some("quota_reset")
    );
    assert_eq!(
        deferred.payload.get("resumeMode").and_then(Value::as_str),
        Some("retry_original")
    );
    assert_eq!(
        deferred.payload.get("text").and_then(Value::as_str),
        Some("implement feature X")
    );
    assert_eq!(
        deferred.payload.get("model").and_then(Value::as_str),
        Some("gemini-3-pro")
    );
    assert_eq!(
        deferred
            .payload
            .get("sourceClientMessageId")
            .and_then(Value::as_str),
        Some("cm-pre-1")
    );
    let expected_min = before_ms + (5 * 60 * 1_000) + 5_000 - 2_000;
    assert!(
        deferred.not_before_ms >= expected_min,
        "not_before_ms={} expected >= {}",
        deferred.not_before_ms,
        expected_min
    );

    let storage_key = build_acp_session_storage_key(
        "user-1::proj-1::acopilot",
        &dir.path().to_string_lossy(),
        "agy",
        None,
        WEB_ACOPILOT_NAMESPACE,
    );
    assert_eq!(
        load_acp_session_id(&db, &storage_key).expect("load session id"),
        Some("sess-pre-1".to_string()),
        "persisted ACP session_id must be preserved on quota pause"
    );

    {
        let recorded = events.lock().expect("events");
        let result_event = recorded
            .iter()
            .find(|ev| ev.get("type").and_then(Value::as_str) == Some("result"))
            .expect("result event");
        assert_eq!(result_event.get("quotaPaused"), Some(&Value::Bool(true)));
        assert_eq!(
            result_event.get("resumeMode").and_then(Value::as_str),
            Some("retry_original")
        );
        assert_eq!(
            result_event.get("resumeAtMs").and_then(Value::as_i64),
            Some(deferred.not_before_ms)
        );
    }
    runner.shutdown().await;
}

#[tokio::test]
async fn mid_turn_quota_banner_schedules_continuation_and_resumes_same_session() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = write_mock_agy_script(dir.path());
    let state_file = dir.path().join("state.json");
    let gemini_dir = dir.path().join("gemini");
    fs::create_dir_all(&gemini_dir).expect("gemini dir");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");
    let config = build_runner(
        db.clone(),
        &script,
        &state_file,
        "mid_turn_quota_then_ok",
        "sess-mid-1",
        &gemini_dir,
    );
    let runner = AcpPromptRunner::new(db.clone(), config);

    let ctx = PromptRunContext::new(Arc::new(|_| {}));
    let turn1 = lane_turn(
        dir.path(),
        "cm-mid-1",
        json!({
            "text": "run PR review loop",
            "images": [],
            "agentId": "agy",
            "model": "gemini-3-pro"
        }),
    );
    let outcome1 = runner
        .run_lane_turn(turn1, ctx.clone())
        .await
        .expect("turn 1");
    assert!(outcome1.ok);
    let deferred = outcome1.deferred_resume.expect("deferred continuation");
    assert_eq!(
        deferred.payload.get("resumeMode").and_then(Value::as_str),
        Some("continue_session")
    );
    assert_eq!(
        deferred.payload.get("text").and_then(Value::as_str),
        Some(AGY_QUOTA_CONTINUATION_PROMPT)
    );
    assert_eq!(
        deferred.payload.get("model").and_then(Value::as_str),
        Some("gemini-3-pro")
    );

    let storage_key = build_acp_session_storage_key(
        "user-1::proj-1::acopilot",
        &dir.path().to_string_lossy(),
        "agy",
        None,
        WEB_ACOPILOT_NAMESPACE,
    );
    assert_eq!(
        load_acp_session_id(&db, &storage_key).expect("session id preserved"),
        Some("sess-mid-1".to_string())
    );

    // Execute the deferred continuation payload as turn 2.
    let turn2 = lane_turn(
        dir.path(),
        "quota-resume:mid-1",
        Value::Object(deferred.payload),
    );
    let outcome2 = runner.run_lane_turn(turn2, ctx).await.expect("turn 2");
    assert!(outcome2.ok);
    assert!(outcome2.deferred_resume.is_none());

    let state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).expect("state file")).expect("json");
    assert_eq!(state["calls"].as_u64(), Some(2));
    assert_eq!(
        state["resumed_ids"],
        json!(["sess-mid-1"]),
        "turn 2 must reattach to the exact preserved ACP session_id"
    );
    assert!(
        state["prompts"][1]
            .as_str()
            .unwrap_or("")
            .contains("inspect the workspace, git status/diff"),
        "turn 2 prompt must instruct inspecting current state before acting"
    );
    runner.shutdown().await;
}

#[tokio::test]
async fn usage_fallback_schedules_within_cap_and_rejects_multi_day_weekly_reset() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = write_mock_agy_script(dir.path());
    let state_file = dir.path().join("state.json");
    let gemini_dir = dir.path().join("gemini");
    fs::create_dir_all(&gemini_dir).expect("gemini dir");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");

    // Part A: 5h reset in +1 hour via /usage fallback -> schedules cleanly.
    let reset_1h = format_rfc3339_offset_secs(3_600);
    let snapshot_1h = AgyUsageQuotaSnapshot {
        queried_at: now_unix_millis(),
        groups: vec![AgyUsageQuotaGroup {
            name: "Gemini".to_string(),
            description: None,
            buckets: vec![AgyUsageQuotaBucket {
                id: "5h".to_string(),
                name: "Five Hour".to_string(),
                window: "5h".to_string(),
                remaining_fraction: 0.0,
                remaining_percent: 0,
                reset_time: Some(reset_1h),
            }],
        }],
    };
    let config_ok = build_runner(
        db.clone(),
        &script,
        &state_file,
        "banner_no_duration",
        "sess-usage-1",
        &gemini_dir,
    )
    .with_quota_usage_checker(Arc::new(move |_| {
        let snap = snapshot_1h.clone();
        Box::pin(async move { Ok(snap) })
    }));
    let runner_ok = AcpPromptRunner::new(db.clone(), config_ok);
    let outcome_ok = runner_ok
        .run_lane_turn(
            lane_turn(
                dir.path(),
                "cm-usage-1",
                json!({ "text": "hello", "images": [], "model": "gemini-3-pro" }),
            ),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("usage fallback run");
    assert!(outcome_ok.ok);
    assert!(outcome_ok.deferred_resume.is_some());
    runner_ok.shutdown().await;

    // Part B: weekly reset in +4 days (> 24h cap) -> fails cleanly with agy_quota_exhausted.
    let reset_4d = format_rfc3339_offset_secs(4 * 86_400);
    let snapshot_4d = AgyUsageQuotaSnapshot {
        queried_at: now_unix_millis(),
        groups: vec![AgyUsageQuotaGroup {
            name: "Gemini".to_string(),
            description: None,
            buckets: vec![AgyUsageQuotaBucket {
                id: "weekly".to_string(),
                name: "Weekly".to_string(),
                window: "weekly".to_string(),
                remaining_fraction: 0.0,
                remaining_percent: 0,
                reset_time: Some(reset_4d),
            }],
        }],
    };
    let events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let events_sink = Arc::clone(&events);
    let config_cap = build_runner(
        db.clone(),
        &script,
        &state_file,
        "banner_no_duration",
        "sess-usage-2",
        &gemini_dir,
    )
    .with_quota_usage_checker(Arc::new(move |_| {
        let snap = snapshot_4d.clone();
        Box::pin(async move { Ok(snap) })
    }));
    let runner_cap = AcpPromptRunner::new(db.clone(), config_cap);
    let outcome_cap = runner_cap
        .run_lane_turn(
            lane_turn(
                dir.path(),
                "cm-usage-2",
                json!({ "text": "hello", "images": [], "model": "gemini-3-pro" }),
            ),
            PromptRunContext::new(Arc::new(move |ev| {
                events_sink.lock().expect("events").push(ev);
            })),
        )
        .await
        .expect("weekly cap run");
    assert!(!outcome_cap.ok);
    assert!(outcome_cap.deferred_resume.is_none());
    let error_event = events
        .lock()
        .expect("events")
        .iter()
        .find(|ev| ev.get("type").and_then(Value::as_str) == Some("error"))
        .cloned()
        .expect("error event");
    assert_eq!(
        error_event["errorInfo"]["code"].as_str(),
        Some("agy_quota_exhausted")
    );
    assert_eq!(
        error_event["errorInfo"]["quotaReason"].as_str(),
        Some("reset_window_exceeds_limit")
    );
    assert!(error_event["errorInfo"]["resetAtMs"].as_i64().is_some());
    runner_cap.shutdown().await;
}

#[tokio::test]
async fn max_auto_resumes_cap_and_precheck_reschedule_and_manual_promote_bypass() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = write_mock_agy_script(dir.path());
    let state_file = dir.path().join("state.json");
    let gemini_dir = dir.path().join("gemini");
    fs::create_dir_all(&gemini_dir).expect("gemini dir");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");

    // Part A: Max auto-resumes cap (attempt 2 of 2) stops scheduling and emits quota error.
    let events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let events_sink = Arc::clone(&events);
    let config_max = build_runner(
        db.clone(),
        &script,
        &state_file,
        "pre_side_effect_quota",
        "sess-cap-1",
        &gemini_dir,
    )
    .with_max_quota_auto_resumes(2);
    let runner_max = AcpPromptRunner::new(db.clone(), config_max);
    let outcome_max = runner_max
        .run_lane_turn(
            lane_turn(
                dir.path(),
                "quota-resume:attempt-2",
                json!({
                    "text": "continue",
                    "images": [],
                    "resumeOrigin": "quota_reset",
                    "resumeAttempt": 2
                }),
            ),
            PromptRunContext::new(Arc::new(move |ev| {
                events_sink.lock().expect("events").push(ev);
            })),
        )
        .await
        .expect("max cap run");
    assert!(!outcome_max.ok);
    assert!(outcome_max.deferred_resume.is_none());
    let error_event = events
        .lock()
        .expect("events")
        .iter()
        .find(|ev| ev.get("type").and_then(Value::as_str) == Some("error"))
        .cloned()
        .expect("error event");
    assert_eq!(
        error_event["errorInfo"]["quotaReason"].as_str(),
        Some("max_auto_resumes_reached")
    );
    runner_max.shutdown().await;

    // Part B: Pre-run /usage check reschedules once without burning attempt or persisting duplicate user history,
    // while manualPromote=true bypasses the pre-check and runs immediately.
    let state_file_precheck = dir.path().join("state-precheck.json");
    let checker_calls = Arc::new(AtomicUsize::new(0));
    let checker_calls_ref = Arc::clone(&checker_calls);
    let reset_10m = format_rfc3339_offset_secs(600);
    let config_precheck = build_runner(
        db.clone(),
        &script,
        &state_file_precheck,
        "ok",
        "sess-precheck-1",
        &gemini_dir,
    )
    .with_quota_usage_checker(Arc::new(move |_| {
        checker_calls_ref.fetch_add(1, Ordering::SeqCst);
        let reset = reset_10m.clone();
        Box::pin(async move {
            Ok(AgyUsageQuotaSnapshot {
                queried_at: now_unix_millis(),
                groups: vec![AgyUsageQuotaGroup {
                    name: "Gemini".to_string(),
                    description: None,
                    buckets: vec![AgyUsageQuotaBucket {
                        id: "5h".to_string(),
                        name: "Five Hour".to_string(),
                        window: "5h".to_string(),
                        remaining_fraction: 0.0,
                        remaining_percent: 0,
                        reset_time: Some(reset),
                    }],
                }],
            })
        })
    }));
    let runner_precheck = AcpPromptRunner::new(db.clone(), config_precheck);
    let precheck_turn = lane_turn(
        dir.path(),
        "quota-resume:precheck-1",
        json!({
            "text": "resume task",
            "images": [],
            "model": "gemini-3-pro",
            "resumeOrigin": "quota_reset",
            "resumeMode": "retry_original",
            "resumeAttempt": 1,
            "maxResumeAttempts": 2
        }),
    );
    let precheck_outcome = runner_precheck
        .run_lane_turn(precheck_turn, PromptRunContext::new(Arc::new(|_| {})))
        .await
        .expect("precheck run");
    assert!(precheck_outcome.ok);
    let rescheduled = precheck_outcome
        .deferred_resume
        .expect("precheck must reschedule once");
    assert_eq!(checker_calls.load(Ordering::SeqCst), 1);
    assert_eq!(rescheduled.resume_attempt, 1);
    assert_eq!(
        rescheduled
            .payload
            .get("resumeAttempt")
            .and_then(Value::as_u64),
        Some(1),
        "precheck reschedule must not burn resumeAttempt"
    );
    assert_eq!(
        rescheduled
            .payload
            .get("precheckReschedules")
            .and_then(Value::as_u64),
        Some(1)
    );
    assert!(
        !state_file_precheck.exists(),
        "mock agy subprocess must not be spawned when precheck reschedules"
    );
    let history = HistoryStore::new(WEB_ACOPILOT_NAMESPACE, 200, 100_000);
    let entries = history
        .get(&db.connect().expect("conn"), "user-1::proj-1::acopilot")
        .expect("history");
    assert!(
        !entries.iter().any(|item| item
            .kind
            .as_deref()
            .unwrap_or("")
            .contains("quota-resume:precheck-1")),
        "skipped precheck turn must not pollute history"
    );

    // Now manually promote: bypasses pre-check and runs mock agy immediately.
    let manual_turn = lane_turn(
        dir.path(),
        "quota-resume:manual-now",
        json!({
            "text": "resume task",
            "images": [],
            "model": "gemini-3-pro",
            "resumeOrigin": "quota_reset",
            "resumeMode": "retry_original",
            "resumeAttempt": 1,
            "maxResumeAttempts": 2,
            "manualPromote": true
        }),
    );
    let manual_outcome = runner_precheck
        .run_lane_turn(manual_turn, PromptRunContext::new(Arc::new(|_| {})))
        .await
        .expect("manual promote run");
    assert!(manual_outcome.ok);
    assert!(manual_outcome.deferred_resume.is_none());
    assert_eq!(
        checker_calls.load(Ordering::SeqCst),
        1,
        "manualPromote must bypass the pre-run /usage check"
    );
    let state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file_precheck).expect("state"))
            .expect("json");
    assert_eq!(state["calls"].as_u64(), Some(1));
    runner_precheck.shutdown().await;
}

#[tokio::test]
async fn rpc_quota_exhausted_persists_session_id_and_cannot_schedule_never_marks_completed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = write_mock_agy_script(dir.path());
    let state_file = dir.path().join("state-rpc.json");
    let gemini_dir = dir.path().join("gemini");
    fs::create_dir_all(&gemini_dir).expect("gemini dir");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");

    // Part A: RPC QuotaExhausted on a fresh session after tool calls must persist acp_session_id
    // to kv_state so a fresh runner (post-restart) resumes the exact same ACP session.
    let config_1 = build_runner(
        db.clone(),
        &script,
        &state_file,
        "rpc_quota_after_tool",
        "sess-rpc-1",
        &gemini_dir,
    );
    let runner_1 = AcpPromptRunner::new(db.clone(), config_1);
    let outcome_1 = runner_1
        .run_lane_turn(
            lane_turn(
                dir.path(),
                "cm-rpc-1",
                json!({
                    "text": "run check and fix",
                    "images": [],
                    "agentId": "agy",
                    "model": "gemini-3-pro"
                }),
            ),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("rpc quota run");
    assert!(outcome_1.ok);
    let deferred = outcome_1.deferred_resume.expect("deferred continuation");
    assert_eq!(
        deferred.payload.get("resumeMode").and_then(Value::as_str),
        Some("continue_session")
    );

    let storage_key = build_acp_session_storage_key(
        "user-1::proj-1::acopilot",
        &dir.path().to_string_lossy(),
        "agy",
        None,
        WEB_ACOPILOT_NAMESPACE,
    );
    assert_eq!(
        load_acp_session_id(&db, &storage_key).expect("load persisted session id"),
        Some("sess-rpc-1".to_string()),
        "RPC QuotaExhausted must persist newly created acp_session_id to kv_state"
    );
    runner_1.shutdown().await;

    // Simulate server restart with a brand-new AcpPromptRunner instance and execute deferred payload.
    let config_2 = build_runner(
        db.clone(),
        &script,
        &state_file,
        "ok",
        "sess-should-not-be-created",
        &gemini_dir,
    );
    let runner_2 = AcpPromptRunner::new(db.clone(), config_2);
    let outcome_2 = runner_2
        .run_lane_turn(
            lane_turn(
                dir.path(),
                "quota-resume:rpc-1",
                Value::Object(deferred.payload),
            ),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("post-restart resume");
    assert!(outcome_2.ok);
    assert!(outcome_2.deferred_resume.is_none());
    let state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).expect("state")).expect("json");
    assert_eq!(
        state["resumed_ids"],
        json!(["sess-rpc-1"]),
        "fresh runner after restart must resume persisted sess-rpc-1"
    );
    runner_2.shutdown().await;

    // Part B: Unschedulable mid-turn quota exhaustion (max_quota_auto_resumes = 0) must preserve
    // partial prose as non-terminal history and never record turn_outcome = "completed".
    let state_file_cap = dir.path().join("state-cap-history.json");
    let config_cap = build_runner(
        db.clone(),
        &script,
        &state_file_cap,
        "mid_turn_quota_then_ok",
        "sess-cap-hist",
        &gemini_dir,
    )
    .with_max_quota_auto_resumes(0);
    let runner_cap = AcpPromptRunner::new(db.clone(), config_cap);
    let cap_turn = lane_turn(
        dir.path(),
        "cm-cannot-schedule-1",
        json!({ "text": "do work", "images": [], "model": "gemini-3-pro" }),
    );
    let cap_outcome = runner_cap
        .run_lane_turn(cap_turn.clone(), PromptRunContext::new(Arc::new(|_| {})))
        .await
        .expect("cannot schedule run");
    assert!(!cap_outcome.ok);
    assert!(cap_outcome.deferred_resume.is_none());

    let reconciled = runner_cap
        .reconcile_lane_turn(&cap_turn)
        .await
        .expect("reconcile");
    assert!(
        reconciled.as_ref().is_some_and(|outcome| !outcome.ok),
        "history reconciliation must treat unschedulable quota exhaustion as failed, not completed: {reconciled:?}"
    );
    let history = HistoryStore::new(WEB_ACOPILOT_NAMESPACE, 200, 100_000);
    let entries = history
        .get(&db.connect().expect("conn"), "user-1::proj-1::acopilot")
        .expect("history");
    let user_row = entries
        .iter()
        .find(|row| {
            row.role == "user"
                && row
                    .kind
                    .as_deref()
                    .unwrap_or("")
                    .contains("cm-cannot-schedule-1")
        })
        .expect("user row");
    assert!(
        user_row
            .kind
            .as_deref()
            .unwrap_or("")
            .contains("outcome=failed"),
        "user metadata must record failed outcome: {:?}",
        user_row.kind
    );
    assert!(
        entries.iter().any(|row| {
            row.role == "ai"
                && row.text.contains("PR #417 opened")
                && row
                    .kind
                    .as_deref()
                    .unwrap_or("")
                    .contains("assistant_phase:")
        }),
        "partial non-banner prose must be preserved as an intermediate assistant phase"
    );
    runner_cap.shutdown().await;
}
