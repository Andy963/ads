use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ads_acp::{
    ACP_THREAD_NAMESPACE, AcpDriver, AcpError, AcpLaunchContext, AcpPromptRequest, AcpPromptRunner,
    AcpPromptRunnerConfig, AcpSession, AcpSessionConfig, AcpSessionContext, AcpSessionLifecycle,
    AcpSessionSupervisor, AcpStreamEvent, AcpSupervisorConfig, AcpTransportConfig,
    AutoApprovePermissionHandler, ContentBlock, DesiredConfigAlignment, GenericAcpDriver,
    InteractivePermissionBroker, PermissionDecision, SessionAttachMode, SessionMode, StopReason,
    SupervisedSessionRequest, build_acp_session_storage_key, load_acp_session_id,
};
use ads_runtime::{LaneTurn, LaneTurnKey, LaneTurnKind, PromptQueueRunner, PromptRunContext};
use ads_state::StateDb;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::watch;

fn mock_server_bin() -> &'static str {
    env!("CARGO_BIN_EXE_ads-acp-mock-server")
}

fn build_mock_driver(state_dir: &Path) -> Arc<dyn AcpDriver> {
    Arc::new(
        GenericAcpDriver::new("mock-acp", mock_server_bin())
            .with_env(
                "ADS_MOCK_STATE_DIR",
                state_dir.to_string_lossy().to_string(),
            )
            .with_extra_session_new_param("driverTag", json!("phase1-test"))
            .with_model_alias("beta-alias", "model-beta")
            .with_thought_level_alias("extra-high", "xhigh"),
    )
}

fn read_rpc_log(state_dir: &Path) -> Vec<Value> {
    let Ok(content) = fs::read_to_string(state_dir.join("rpc_log.jsonl")) else {
        return Vec::new();
    };
    content
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).expect("valid rpc log entry"))
        .collect()
}

async fn wait_for_pending_permission(
    broker: &InteractivePermissionBroker,
    timeout: Duration,
) -> String {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(req) = broker.pending_requests().into_iter().next() {
            return req.request_id;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for pending permission request"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn end_to_end_initialize_new_prompt_and_ordered_streaming_updates() {
    let temp = TempDir::new().expect("temp dir");
    let driver = build_mock_driver(temp.path());
    let permission = Arc::new(AutoApprovePermissionHandler);
    let session = AcpSession::spawn(
        driver,
        &AcpLaunchContext {
            session_key: "thread-1".to_string(),
            workspace_root: temp.path().to_path_buf(),
            ..Default::default()
        },
        permission,
        AcpSessionConfig::default(),
    )
    .await
    .expect("spawn session");

    let init = session.initialize().await.expect("initialize");
    assert_eq!(init.protocol_version, 1);
    assert!(init.agent_capabilities.supports_load_session());
    assert!(init.agent_capabilities.supports_resume());
    assert!(init.agent_capabilities.prompt_capabilities.embedded_context);
    assert_eq!(session.lifecycle(), AcpSessionLifecycle::Initialized);

    let new_resp = session
        .new_session(&AcpSessionContext {
            session_key: "thread-1".to_string(),
            workspace_root: temp.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .expect("session/new");
    assert_eq!(new_resp.session_id, "sess-1");
    assert_eq!(session.lifecycle(), AcpSessionLifecycle::Ready);
    assert_eq!(
        session.config_option_by_category("model").unwrap().id,
        "opt_model"
    );
    assert_eq!(
        session
            .config_option_by_category("thought_level")
            .unwrap()
            .id,
        "opt_thought"
    );

    let emitted = Arc::new(Mutex::new(Vec::<Value>::new()));
    let emitted_handle = Arc::clone(&emitted);
    let context = PromptRunContext::new(Arc::new(move |frame| {
        emitted_handle.lock().expect("emitted lock").push(frame);
    }));

    let result = session
        .prompt(
            AcpPromptRequest::with_blocks(
                "msg-1",
                vec![
                    ContentBlock::text("full_stream"),
                    ContentBlock::text_resource(
                        "file:///workspace/README.md",
                        Some("text/markdown".to_string()),
                        "# Hello",
                    ),
                ],
            )
            .with_context(context),
        )
        .await
        .expect("session/prompt");

    assert_eq!(result.stop_reason, StopReason::EndTurn);
    assert_eq!(
        result.response_text,
        "Intro Done(resources=file:///workspace/README.md,tag=phase1-test)"
    );
    assert_eq!(result.thought_text, "Thinking step 1. Thinking step 2.");
    assert_eq!(result.available_commands.len(), 2);
    assert_eq!(result.available_commands[0].name, "plan");
    assert_eq!(result.usage.as_ref().and_then(|u| u.used), Some(1024));
    assert_eq!(session.lifecycle(), AcpSessionLifecycle::Ready);

    // Verify strict ordered event sequence without drops or duplicates.
    let event_tags: Vec<&str> = result
        .events
        .iter()
        .map(|event| match event {
            AcpStreamEvent::AvailableCommands { .. } => "available_commands",
            AcpStreamEvent::ConfigOptionsUpdated { .. } => "config_options",
            AcpStreamEvent::ThoughtDelta { .. } => "thought",
            AcpStreamEvent::Plan { .. } => "plan",
            AcpStreamEvent::MessageDelta { .. } => "delta",
            AcpStreamEvent::ToolCall {
                is_update: false, ..
            } => "tool_call",
            AcpStreamEvent::ToolCall {
                is_update: true, ..
            } => "tool_call_update",
            AcpStreamEvent::UsageUpdated { .. } => "usage",
            AcpStreamEvent::CompactionUpdated { .. } => "compaction",
            AcpStreamEvent::ModeChanged { .. } => "mode",
            AcpStreamEvent::RawUpdate { .. } => "raw",
        })
        .collect();
    assert_eq!(
        event_tags,
        vec![
            "available_commands",
            "config_options",
            "thought",
            "thought",
            "plan",
            "delta",
            "tool_call",
            "tool_call_update",
            "tool_call_update",
            "delta",
            "usage",
            "compaction",
        ]
    );

    // Verify ADS streaming frames preserve order and rotate assistantItemId across tool calls.
    let frames = emitted.lock().expect("emitted lock").clone();
    let deltas: Vec<&Value> = frames.iter().filter(|f| f["type"] == "delta").collect();
    assert_eq!(deltas.len(), 2);
    assert_eq!(deltas[0]["delta"], "Intro ");
    assert_eq!(deltas[0]["assistantItemId"], "msg-1-assistant-1");
    assert_eq!(
        deltas[1]["delta"],
        "Done(resources=file:///workspace/README.md,tag=phase1-test)"
    );
    assert_eq!(deltas[1]["assistantItemId"], "msg-1-assistant-2");

    let commands: Vec<&Value> = frames.iter().filter(|f| f["type"] == "command").collect();
    assert_eq!(commands.len(), 3);
    assert_eq!(commands[0]["command"]["status"], "pending");
    assert_eq!(commands[1]["command"]["status"], "in_progress");
    assert_eq!(commands[1]["command"]["command"], "Read README.md");
    assert_eq!(commands[2]["command"]["status"], "completed");
    assert_eq!(commands[2]["command"]["rawOutput"]["bytes"], 128);

    session.shutdown().await;
}

#[tokio::test]
async fn config_option_alignment_is_idempotent_and_applies_model_before_thought_level() {
    let temp = TempDir::new().expect("temp dir");
    let driver = build_mock_driver(temp.path());
    let session = AcpSession::spawn(
        driver,
        &AcpLaunchContext {
            session_key: "thread-config".to_string(),
            workspace_root: temp.path().to_path_buf(),
            ..Default::default()
        },
        Arc::new(AutoApprovePermissionHandler),
        AcpSessionConfig::default(),
    )
    .await
    .expect("spawn session");

    session.initialize().await.expect("initialize");
    session
        .new_session(&AcpSessionContext {
            session_key: "thread-config".to_string(),
            workspace_root: temp.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .expect("new_session");

    // `xhigh` (mapped from `extra-high`) is rejected by the mock server unless `model-beta`
    // (mapped from `beta-alias`) is applied strictly FIRST.
    let desired = DesiredConfigAlignment {
        mode: Some(SessionMode::Plan),
        model: Some("beta-alias".to_string()),
        thought_level: Some("extra-high".to_string()),
        extra_options: Vec::new(),
    };

    let turn1 = session
        .prompt(AcpPromptRequest::text("m1", "echo_session").with_alignment(desired.clone()))
        .await
        .expect("turn 1");
    assert!(turn1.alignment.mode_changed);
    assert_eq!(
        turn1.alignment.applied_config_ids,
        vec!["opt_model".to_string(), "opt_thought".to_string()]
    );
    assert!(turn1.alignment.skipped_config_ids.is_empty());
    assert_eq!(
        turn1.response_text,
        "turn=1 model=model-beta thought=xhigh mode=plan tag=phase1-test"
    );

    let rpc_log_after_turn1 = read_rpc_log(temp.path());
    let config_calls_1: Vec<(&str, &str)> = rpc_log_after_turn1
        .iter()
        .filter(|entry| entry["method"] == "session/set_config_option")
        .map(|entry| {
            (
                entry["params"]["configId"].as_str().unwrap(),
                entry["params"]["value"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        config_calls_1,
        vec![("opt_model", "model-beta"), ("opt_thought", "xhigh")]
    );

    // Second turn with identical alignment MUST be idempotent (0 set_mode / set_config_option RPCs).
    let turn2 = session
        .prompt(AcpPromptRequest::text("m2", "echo_session").with_alignment(desired))
        .await
        .expect("turn 2");
    assert!(!turn2.alignment.mode_changed);
    assert!(turn2.alignment.applied_config_ids.is_empty());
    assert_eq!(
        turn2.alignment.skipped_config_ids,
        vec!["opt_model".to_string(), "opt_thought".to_string()]
    );

    let rpc_log_after_turn2 = read_rpc_log(temp.path());
    let set_config_count = rpc_log_after_turn2
        .iter()
        .filter(|entry| entry["method"] == "session/set_config_option")
        .count();
    let set_mode_count = rpc_log_after_turn2
        .iter()
        .filter(|entry| entry["method"] == "session/set_mode")
        .count();
    assert_eq!(
        set_config_count, 2,
        "expected no redundant set_config_option RPCs"
    );
    assert_eq!(set_mode_count, 1, "expected no redundant set_mode RPCs");

    session.shutdown().await;
}

#[tokio::test]
async fn permission_requests_suspend_until_allow_deny_and_cleanup_on_cancel_or_crash() {
    let temp = TempDir::new().expect("temp dir");
    let driver = build_mock_driver(temp.path());
    let perm_events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let perm_events_handle = Arc::clone(&perm_events);
    let broker = InteractivePermissionBroker::with_emitter(Arc::new(move |frame| {
        perm_events_handle.lock().expect("perm events").push(frame);
    }));

    let session = AcpSession::spawn(
        Arc::clone(&driver),
        &AcpLaunchContext {
            session_key: "thread-perm".to_string(),
            workspace_root: temp.path().to_path_buf(),
            ..Default::default()
        },
        broker.clone(),
        AcpSessionConfig::default(),
    )
    .await
    .expect("spawn session");
    session.initialize().await.expect("initialize");
    session
        .new_session(&AcpSessionContext {
            session_key: "thread-perm".to_string(),
            workspace_root: temp.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .expect("new_session");

    // 1) Allow path
    let allow_session = Arc::clone(&session);
    let allow_task = tokio::spawn(async move {
        allow_session
            .prompt(AcpPromptRequest::text("p1", "need_permission"))
            .await
    });
    let req_id = wait_for_pending_permission(&broker, Duration::from_secs(3)).await;
    assert_eq!(broker.pending_count(), 1);
    assert!(broker.respond(&req_id, PermissionDecision::AllowOnce));
    let allow_result = allow_task.await.expect("join").expect("allow turn");
    assert_eq!(allow_result.response_text, "ALLOWED:opt-allow-once");
    assert_eq!(broker.pending_count(), 0);

    // 2) Deny path
    let deny_session = Arc::clone(&session);
    let deny_task = tokio::spawn(async move {
        deny_session
            .prompt(AcpPromptRequest::text("p2", "need_permission"))
            .await
    });
    let req_id = wait_for_pending_permission(&broker, Duration::from_secs(3)).await;
    assert!(broker.respond(&req_id, PermissionDecision::DenyOnce));
    let deny_result = deny_task.await.expect("join").expect("deny turn");
    assert_eq!(deny_result.response_text, "DENIED:opt-reject-once");
    assert_eq!(broker.pending_count(), 0);

    // 3) Turn cancellation cleans up pending permission automatically
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let cancel_session = Arc::clone(&session);
    let cancel_task = tokio::spawn(async move {
        cancel_session
            .prompt(AcpPromptRequest::text("p3", "need_permission").with_cancel(cancel_rx))
            .await
    });
    let _req_id = wait_for_pending_permission(&broker, Duration::from_secs(3)).await;
    assert_eq!(broker.pending_count(), 1);
    cancel_tx.send(true).expect("send cancel");
    let cancel_result = cancel_task.await.expect("join").expect("cancelled turn");
    assert_eq!(cancel_result.stop_reason, StopReason::Cancelled);
    assert_eq!(cancel_result.response_text, "PERM_CANCELLED");
    assert_eq!(broker.pending_count(), 0);
    assert_eq!(session.lifecycle(), AcpSessionLifecycle::Ready);

    // 4) Subprocess exit while permission is pending cleans up without hanging
    let crash_result = session
        .prompt(AcpPromptRequest::text("p4", "need_permission_then_crash"))
        .await;
    assert!(matches!(
        crash_result,
        Err(AcpError::Closed {
            exit_code: Some(99),
            graceful: false,
            ..
        })
    ));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(broker.pending_count(), 0);

    let recorded = perm_events.lock().expect("perm events");
    let resolved_cancelled = recorded
        .iter()
        .filter(|e| e["type"] == "permission_resolved" && e["status"] == "cancelled")
        .count();
    assert!(
        resolved_cancelled >= 2,
        "expected cancelled permission_resolved events for cancel and crash"
    );
}

#[tokio::test]
async fn cancel_drains_trailing_updates_and_returns_session_to_idle() {
    let temp = TempDir::new().expect("temp dir");
    let driver = build_mock_driver(temp.path());
    let session = AcpSession::spawn(
        driver,
        &AcpLaunchContext {
            session_key: "thread-cancel".to_string(),
            workspace_root: temp.path().to_path_buf(),
            ..Default::default()
        },
        Arc::new(AutoApprovePermissionHandler),
        AcpSessionConfig::default(),
    )
    .await
    .expect("spawn session");
    session.initialize().await.expect("initialize");
    session
        .new_session(&AcpSessionContext {
            session_key: "thread-cancel".to_string(),
            workspace_root: temp.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .expect("new_session");

    let (first_chunk_tx, first_chunk_rx) = tokio::sync::oneshot::channel::<()>();
    let first_chunk_tx = Arc::new(Mutex::new(Some(first_chunk_tx)));
    let context = PromptRunContext::new(Arc::new(move |frame| {
        if frame["type"] == "delta"
            && frame["delta"] == "part-1 "
            && let Some(tx) = first_chunk_tx.lock().expect("tx").take()
        {
            let _ = tx.send(());
        }
    }));
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let session_for_turn = Arc::clone(&session);
    let turn_task = tokio::spawn(async move {
        session_for_turn
            .prompt(
                AcpPromptRequest::text("c1", "cancel_with_trailing")
                    .with_context(context)
                    .with_cancel(cancel_rx),
            )
            .await
    });

    tokio::time::timeout(Duration::from_secs(3), first_chunk_rx)
        .await
        .expect("first chunk arrived")
        .expect("channel ok");
    cancel_tx.send(true).expect("trigger cancel");

    let cancelled = turn_task.await.expect("join").expect("cancel result");
    assert_eq!(cancelled.stop_reason, StopReason::Cancelled);
    assert_eq!(cancelled.response_text, "part-1 trailing-1 trailing-2");
    assert_eq!(session.lifecycle(), AcpSessionLifecycle::Ready);

    // Session is back to idle and handles subsequent turns cleanly.
    let followup = session
        .prompt(AcpPromptRequest::text("c2", "echo_session"))
        .await
        .expect("followup turn after cancel");
    assert_eq!(followup.stop_reason, StopReason::EndTurn);
    assert!(followup.response_text.contains("turn=1"));

    session.shutdown().await;
}

#[tokio::test]
async fn supervisor_isolates_sessions_reclaims_idle_gracefully_and_resumes_on_next_turn() {
    let temp = TempDir::new().expect("temp dir");
    let driver = build_mock_driver(temp.path());
    let supervisor = AcpSessionSupervisor::new(
        driver,
        Arc::new(AutoApprovePermissionHandler),
        AcpSupervisorConfig {
            // Keep TTL well above CI subprocess startup time so both idle sessions
            // are active together before idle reclamation begins.
            idle_ttl: Duration::from_millis(800),
            reap_interval: Duration::from_millis(40),
            session: AcpSessionConfig::default(),
            fallback_to_new_on_resume_error: true,
        },
    );

    let req_a = SupervisedSessionRequest::new("thread-a", temp.path());
    let req_b = SupervisedSessionRequest::new("thread-b", temp.path());

    let (turn_a1, turn_b1) = tokio::join!(
        supervisor.run_turn(req_a.clone(), AcpPromptRequest::text("a1", "echo_session")),
        supervisor.run_turn(req_b.clone(), AcpPromptRequest::text("b1", "echo_session")),
    );
    let turn_a1 = turn_a1.expect("turn a1");
    let turn_b1 = turn_b1.expect("turn b1");
    let pid_a1 = supervisor.active_pid("thread-a").expect("pid a1");

    assert_eq!(turn_a1.attach_mode, SessionAttachMode::CreatedNew);
    assert_eq!(turn_b1.attach_mode, SessionAttachMode::CreatedNew);
    assert_eq!(supervisor.active_process_count(), 2);

    let pid_b1 = supervisor.active_pid("thread-b").expect("pid b1");
    assert_ne!(pid_a1, pid_b1, "sessions must run in isolated subprocesses");

    let saved_id_a = supervisor
        .known_session_id("thread-a")
        .expect("saved session id");
    assert_eq!(saved_id_a, turn_a1.turn.session_id);

    // Wait for background idle TTL reaper to reclaim idle processes gracefully.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while supervisor.active_process_count() > 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for idle TTL reclamation"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Verify graceful stdin-EOF shutdown marker was flushed by both subprocesses.
    let markers =
        fs::read_to_string(temp.path().join("shutdown_marker.txt")).expect("shutdown marker");
    let eof_count = markers
        .lines()
        .filter(|line| line.trim() == "graceful_eof")
        .count();
    assert_eq!(
        eof_count, 2,
        "expected graceful stdin-EOF shutdown for both idle sessions"
    );

    // Next turn on thread-a spawns a fresh subprocess and re-attaches via `session/resume`.
    let turn_a2 = supervisor
        .run_turn(req_a.clone(), AcpPromptRequest::text("a2", "echo_session"))
        .await
        .expect("turn a2");
    assert_eq!(turn_a2.attach_mode, SessionAttachMode::Resumed);
    assert_eq!(turn_a2.turn.session_id, saved_id_a);
    assert!(
        turn_a2.turn.response_text.contains("turn=2"),
        "expected resumed turn count=2, got {}",
        turn_a2.turn.response_text
    );
    let pid_a2 = supervisor.active_pid("thread-a").expect("pid a2");
    assert_ne!(pid_a2, pid_a1);

    // Verify `session/load` replays prior history when explicitly requested.
    supervisor.shutdown_session("thread-a").await;
    let turn_a3 = supervisor
        .run_turn(
            req_a.with_prefer_load(true),
            AcpPromptRequest::text("a3", "echo_session"),
        )
        .await
        .expect("turn a3 via load");
    assert_eq!(turn_a3.attach_mode, SessionAttachMode::Loaded);
    assert!(
        turn_a3.replayed_events.len() >= 2,
        "expected replayed assistant chunks from session/load"
    );
    assert!(turn_a3.turn.response_text.contains("turn=3"));

    supervisor.shutdown_all().await;
    assert_eq!(supervisor.active_process_count(), 0);
}

#[tokio::test]
async fn failure_modes_crash_malformed_frame_timeout_auth_and_process_group_cleanup() {
    // 1) Subprocess crash mid-turn
    {
        let temp = TempDir::new().expect("temp dir");
        let session = AcpSession::spawn(
            build_mock_driver(temp.path()),
            &AcpLaunchContext {
                session_key: "crash".to_string(),
                workspace_root: temp.path().to_path_buf(),
                ..Default::default()
            },
            Arc::new(AutoApprovePermissionHandler),
            AcpSessionConfig::default(),
        )
        .await
        .expect("spawn");
        session.initialize().await.expect("init");
        session
            .new_session(&AcpSessionContext {
                session_key: "crash".to_string(),
                workspace_root: temp.path().to_path_buf(),
                ..Default::default()
            })
            .await
            .expect("new");
        let err = session
            .prompt(AcpPromptRequest::text("m1", "crash_mid_turn"))
            .await
            .expect_err("expected crash error");
        match err {
            AcpError::Closed {
                exit_code,
                graceful,
                stderr_tail,
            } => {
                assert_eq!(exit_code, Some(42));
                assert!(!graceful);
                assert!(
                    stderr_tail
                        .as_deref()
                        .is_some_and(|s| s.contains("simulated fatal crash"))
                );
            }
            other => panic!("expected AcpError::Closed, got {other:?}"),
        }
    }

    // 2) Malformed JSON-RPC frame surfaces structured error without hanging
    {
        let temp = TempDir::new().expect("temp dir");
        let session = AcpSession::spawn(
            build_mock_driver(temp.path()),
            &AcpLaunchContext {
                session_key: "malformed".to_string(),
                workspace_root: temp.path().to_path_buf(),
                ..Default::default()
            },
            Arc::new(AutoApprovePermissionHandler),
            AcpSessionConfig::default(),
        )
        .await
        .expect("spawn");
        session.initialize().await.expect("init");
        session
            .new_session(&AcpSessionContext {
                session_key: "malformed".to_string(),
                workspace_root: temp.path().to_path_buf(),
                ..Default::default()
            })
            .await
            .expect("new");
        let err = session
            .prompt(AcpPromptRequest::text("m1", "malformed_frame"))
            .await
            .expect_err("expected malformed frame error");
        assert!(
            err.is_malformed_frame(),
            "expected MalformedFrame, got {err:?}"
        );
        assert!(session.is_closed());
    }

    // 3) RPC timeout surfaces structured error without hanging
    {
        let temp = TempDir::new().expect("temp dir");
        let config = AcpSessionConfig {
            prompt_timeout: Duration::from_millis(120),
            ..Default::default()
        };
        let session = AcpSession::spawn(
            build_mock_driver(temp.path()),
            &AcpLaunchContext {
                session_key: "timeout".to_string(),
                workspace_root: temp.path().to_path_buf(),
                ..Default::default()
            },
            Arc::new(AutoApprovePermissionHandler),
            config,
        )
        .await
        .expect("spawn");
        session.initialize().await.expect("init");
        session
            .new_session(&AcpSessionContext {
                session_key: "timeout".to_string(),
                workspace_root: temp.path().to_path_buf(),
                ..Default::default()
            })
            .await
            .expect("new");
        let err = session
            .prompt(AcpPromptRequest::text("m1", "hang_timeout"))
            .await
            .expect_err("expected timeout error");
        assert!(err.is_timeout(), "expected Timeout, got {err:?}");
        assert!(
            session.is_closed(),
            "timed-out prompt must close transport so desynchronized process is never reused"
        );
    }

    // 3b) Dropping AcpSession without explicit shutdown() still terminates subprocess cleanly
    #[cfg(unix)]
    {
        let temp = TempDir::new().expect("temp dir");
        let session = AcpSession::spawn(
            build_mock_driver(temp.path()),
            &AcpLaunchContext {
                session_key: "drop-cleanup".to_string(),
                workspace_root: temp.path().to_path_buf(),
                ..Default::default()
            },
            Arc::new(AutoApprovePermissionHandler),
            AcpSessionConfig::default(),
        )
        .await
        .expect("spawn");
        session.initialize().await.expect("init");
        let pid = session.transport().pid().expect("pid") as i32;
        drop(session);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "subprocess leaked when AcpSession was dropped without explicit shutdown()"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    // 4) Driver RPC error mapping (-32000 -> AuthenticationRequired)
    {
        let temp = TempDir::new().expect("temp dir");
        let driver = Arc::new(
            GenericAcpDriver::new("mock-auth", mock_server_bin())
                .with_env(
                    "ADS_MOCK_STATE_DIR",
                    temp.path().to_string_lossy().to_string(),
                )
                .with_env("ADS_MOCK_REQUIRE_AUTH", "1"),
        );
        let session = AcpSession::spawn(
            driver,
            &AcpLaunchContext {
                session_key: "auth".to_string(),
                workspace_root: temp.path().to_path_buf(),
                ..Default::default()
            },
            Arc::new(AutoApprovePermissionHandler),
            AcpSessionConfig::default(),
        )
        .await
        .expect("spawn");
        let err = session
            .initialize()
            .await
            .expect_err("expected auth required error");
        assert!(
            err.is_auth_required(),
            "expected AuthenticationRequired, got {err:?}"
        );
        session.shutdown().await;
    }

    // 5) Stubborn process + grandchild process-group cleanup leaves no leaked child processes
    #[cfg(unix)]
    {
        let temp = TempDir::new().expect("temp dir");
        let driver = Arc::new(
            GenericAcpDriver::new("mock-stubborn", mock_server_bin())
                .with_env(
                    "ADS_MOCK_STATE_DIR",
                    temp.path().to_string_lossy().to_string(),
                )
                .with_env("ADS_MOCK_IGNORE_STDIN_EOF", "1")
                .with_env("ADS_MOCK_IGNORE_SIGTERM", "1")
                .with_env("ADS_MOCK_SPAWN_GRANDCHILD", "1"),
        );
        let config = AcpSessionConfig {
            transport: AcpTransportConfig {
                rpc_timeout: Duration::from_secs(5),
                lifecycle_rpc_timeout: Duration::from_secs(5),
                graceful_exit_timeout: Duration::from_millis(80),
                term_exit_timeout: Duration::from_millis(80),
            },
            ..Default::default()
        };
        let session = AcpSession::spawn(
            driver,
            &AcpLaunchContext {
                session_key: "stubborn".to_string(),
                workspace_root: temp.path().to_path_buf(),
                ..Default::default()
            },
            Arc::new(AutoApprovePermissionHandler),
            config,
        )
        .await
        .expect("spawn");
        session.initialize().await.expect("init");
        let leader_pid = session.transport().pid().expect("leader pid") as i32;
        let grandchild_pid: i32 = fs::read_to_string(temp.path().join("grandchild_pid.txt"))
            .expect("grandchild pid file")
            .trim()
            .parse()
            .expect("valid grandchild pid");

        session.shutdown().await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let leader_dead = unsafe { libc::kill(leader_pid, 0) } != 0;
            let grandchild_dead = unsafe { libc::kill(grandchild_pid, 0) } != 0;
            if leader_dead && grandchild_dead {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "leaked process after shutdown: leader_dead={leader_dead}, grandchild_dead={grandchild_dead}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[tokio::test]
async fn supervisor_recycle_all_preserves_reaper_and_shutdown_remains_terminal() {
    let temp = TempDir::new().expect("temp dir");
    let driver = build_mock_driver(temp.path());
    let supervisor = AcpSessionSupervisor::new(
        driver,
        Arc::new(AutoApprovePermissionHandler),
        AcpSupervisorConfig {
            idle_ttl: Duration::from_millis(250),
            reap_interval: Duration::from_millis(50),
            ..Default::default()
        },
    );

    let req = SupervisedSessionRequest::new("thread-recycle", temp.path());
    let turn1 = supervisor
        .run_turn(req.clone(), AcpPromptRequest::text("m1", "echo_session"))
        .await
        .expect("turn 1");
    let pid1 = supervisor.active_pid("thread-recycle").expect("pid 1");
    assert_eq!(turn1.attach_mode, SessionAttachMode::CreatedNew);
    assert!(supervisor.known_session_id("thread-recycle").is_some());

    // Non-terminal recycle with clear_session_ids=true drops the live process and cached ID,
    // while keeping the supervisor and background idle reaper alive.
    supervisor.recycle_all(true).await;
    assert_eq!(supervisor.active_process_count(), 0);
    assert!(supervisor.known_session_id("thread-recycle").is_none());

    let turn2 = supervisor
        .run_turn(req.clone(), AcpPromptRequest::text("m2", "echo_session"))
        .await
        .expect("turn 2 after recycle_all(true) must succeed");
    assert_eq!(turn2.attach_mode, SessionAttachMode::CreatedNew);
    let pid2 = supervisor.active_pid("thread-recycle").expect("pid 2");
    assert_ne!(pid2, pid1, "recycled turn must spawn a fresh subprocess");
    let saved_id_2 = supervisor
        .known_session_id("thread-recycle")
        .expect("saved session id after turn 2");

    // Verify background idle TTL reaper is still active after recycle_all.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while supervisor.active_process_count() > 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "idle reaper must remain active after recycle_all"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Spawn a fresh live process, then verify recycle_all(false) retains known_session_id so
    // the next turn re-attaches via session/resume on a brand-new subprocess.
    let turn3 = supervisor
        .run_turn(req.clone(), AcpPromptRequest::text("m3", "echo_session"))
        .await
        .expect("turn 3");
    assert_eq!(turn3.attach_mode, SessionAttachMode::Resumed);
    assert_eq!(turn3.turn.session_id, saved_id_2);
    let pid3 = supervisor.active_pid("thread-recycle").expect("pid 3");

    supervisor.recycle_all(false).await;
    assert_eq!(supervisor.active_process_count(), 0);
    assert_eq!(
        supervisor.known_session_id("thread-recycle").as_deref(),
        Some(saved_id_2.as_str())
    );

    let turn4 = supervisor
        .run_turn(req.clone(), AcpPromptRequest::text("m4", "echo_session"))
        .await
        .expect("turn 4 after recycle_all(false) must resume cleanly");
    assert_eq!(turn4.attach_mode, SessionAttachMode::Resumed);
    assert_eq!(turn4.turn.session_id, saved_id_2);
    let pid4 = supervisor.active_pid("thread-recycle").expect("pid 4");
    assert_ne!(pid4, pid3);

    // Terminal shutdown_all must still reject all future turns with AcpError::Cancelled.
    supervisor.shutdown_all().await;
    assert_eq!(supervisor.active_process_count(), 0);
    let err = supervisor
        .run_turn(req, AcpPromptRequest::text("m5", "echo_session"))
        .await
        .expect_err("shutdown_all must permanently reject future turns");
    assert!(matches!(err, AcpError::Cancelled), "got {err:?}");
}

#[tokio::test]
async fn supervisor_recycle_all_discards_session_racing_during_attach_and_runner_recovers() {
    let temp = TempDir::new().expect("temp dir");
    let started_gate = temp.path().join("attach-started.txt");
    let release_gate = temp.path().join("attach-release.txt");
    let prompt_started = temp.path().join("prompt-started.txt");
    let script_path = temp.path().join("gated-acp.py");
    let script = format!(
        r#"#!/usr/bin/env python3
import json, os, sys, threading, time

started_gate = {started_gate:?}
release_gate = {release_gate:?}
prompt_started = {prompt_started:?}
cancel_events = {{}}

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def handle_prompt(req_id, sid, text):
    if text.strip().endswith("block_prompt"):
        ev = cancel_events.setdefault(sid, threading.Event())
        with open(prompt_started, "w") as fh:
            fh.write(str(os.getpid()))
        ev.wait(timeout=10.0)
        send({{"jsonrpc": "2.0", "id": req_id, "result": {{"stopReason": "cancelled"}}}})
        return
    send({{
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {{
            "sessionId": sid,
            "update": {{
                "sessionUpdate": "agent_message_chunk",
                "content": {{"type": "text", "text": f"ok pid={{os.getpid()}} {{text}}"}}
            }}
        }}
    }})
    send({{"jsonrpc": "2.0", "id": req_id, "result": {{"stopReason": "end_turn"}}}})

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {{}}
    if method == "initialize":
        send({{
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {{
                "protocolVersion": 1,
                "agentInfo": {{"name": "gated-acp", "version": "1.0.0"}},
                "agentCapabilities": {{}},
                "authMethods": []
            }}
        }})
    elif method == "session/new":
        if os.environ.get("GATE_NEW_SESSION") == "1" and not os.path.exists(release_gate):
            with open(started_gate, "w") as fh:
                fh.write(str(os.getpid()))
            deadline = time.time() + 10.0
            while not os.path.exists(release_gate) and time.time() < deadline:
                time.sleep(0.01)
        send({{
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {{
                "sessionId": f"sess-{{os.getpid()}}",
                "configOptions": []
            }}
        }})
    elif method == "session/set_mode":
        send({{"jsonrpc": "2.0", "id": req_id, "result": {{}}}})
    elif method == "session/cancel":
        sid = params.get("sessionId")
        if sid is not None:
            cancel_events.setdefault(sid, threading.Event()).set()
    elif method == "session/prompt":
        sid = params.get("sessionId", "sess-unknown")
        blocks = params.get("prompt") or []
        text = " ".join(b.get("text", "") for b in blocks if isinstance(b, dict))
        threading.Thread(target=handle_prompt, args=(req_id, sid, text), daemon=True).start()
"#,
        started_gate = started_gate.to_string_lossy(),
        release_gate = release_gate.to_string_lossy(),
        prompt_started = prompt_started.to_string_lossy(),
    );
    fs::write(&script_path, script).expect("write gated script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&script_path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("chmod");
    }

    // Part 1: recycle_all during spawn_and_attach discards the racing session without leaking
    // it into supervisor entries, and the next turn succeeds cleanly.
    let gated_driver: Arc<dyn AcpDriver> = Arc::new(
        GenericAcpDriver::new("gated-acp", script_path.to_string_lossy().to_string())
            .with_env("GATE_NEW_SESSION", "1"),
    );
    let supervisor = AcpSessionSupervisor::new(
        gated_driver,
        Arc::new(AutoApprovePermissionHandler),
        AcpSupervisorConfig::default(),
    );
    let req = SupervisedSessionRequest::new("thread-race", temp.path());
    let sup_clone = Arc::clone(&supervisor);
    let req_clone = req.clone();
    let racing_turn = tokio::spawn(async move {
        sup_clone
            .run_turn(req_clone, AcpPromptRequest::text("race-1", "hello"))
            .await
    });

    let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !started_gate.exists() && tokio::time::Instant::now() < wait_deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        started_gate.exists(),
        "racing turn should have entered session/new"
    );

    supervisor.recycle_all(true).await;
    fs::write(&release_gate, "go\n").expect("release gate");

    let racing_err = racing_turn
        .await
        .expect("join racing turn")
        .expect_err("turn racing with recycle_all must be cancelled");
    assert!(
        matches!(racing_err, AcpError::Cancelled),
        "expected Cancelled, got {racing_err:?}"
    );
    assert_eq!(
        supervisor.active_process_count(),
        0,
        "stale session that finished attach after recycle_all must not stay cached"
    );
    assert!(
        supervisor.known_session_id("thread-race").is_none(),
        "stale session ID from racing attach must not stay cached"
    );

    let after_race = supervisor
        .run_turn(req, AcpPromptRequest::text("race-2", "after-recycle"))
        .await
        .expect("subsequent turn after racing recycle_all must succeed");
    assert!(after_race.turn.response_text.contains("after-recycle"));
    supervisor.shutdown_all().await;

    // Part 2: AcpPromptRunner::recycle cancels an in-flight turn, clears persisted SQLite
    // web_acp_thread bindings for this runner while preserving unrelated drivers, and remains
    // usable afterward.
    let db = StateDb::open(temp.path().join("state.db")).expect("state db");
    let unrelated_codex_key =
        "user-1::proj-1::acopilot:generation:1::/tmp::codex::default::acopilot";
    {
        let conn = db.connect().expect("conn");
        conn.execute(
            "INSERT INTO kv_state (namespace, key, value, updated_at) VALUES (?1, ?2, ?3, 1000)",
            rusqlite::params![ACP_THREAD_NAMESPACE, unrelated_codex_key, "codex-sess-keep"],
        )
        .expect("seed unrelated codex thread");
    }
    let runner_driver: Arc<dyn AcpDriver> = Arc::new(GenericAcpDriver::new(
        "gated-acp",
        script_path.to_string_lossy().to_string(),
    ));
    let runner = Arc::new(AcpPromptRunner::new(
        db.clone(),
        AcpPromptRunnerConfig::new(runner_driver).with_agent_id("gated-acp"),
    ));

    let make_turn = |id: i64, cmid: &str, text: &str| {
        let mut payload = serde_json::Map::new();
        payload.insert("text".to_string(), json!(text));
        LaneTurn {
            kind: LaneTurnKind::UserPrompt,
            key: LaneTurnKey::PromptQueue(id),
            client_message_id: cmid.to_string(),
            auth_user_id: "user-1".to_string(),
            user_id: 1,
            session_id: "proj-1".to_string(),
            chat_session_id: "acopilot".to_string(),
            history_key: "user-1::proj-1::acopilot:generation:1".to_string(),
            logical_history_key: "user-1::proj-1::acopilot".to_string(),
            lane_namespace: ads_state::WEB_ACOPILOT_NAMESPACE.to_string(),
            lane_generation: 1,
            workspace_root: temp.path().to_string_lossy().to_string(),
            payload,
            history_display_text: None,
            created_at: 1_000 + id,
            started_at: None,
        }
    };

    let events_1 = Arc::new(Mutex::new(Vec::<Value>::new()));
    let events_1_ref = Arc::clone(&events_1);
    let runner_bg = Arc::clone(&runner);
    let turn_1 = make_turn(1, "cmid-1", "block_prompt");
    let inflight = tokio::spawn(async move {
        runner_bg
            .run_lane_turn(
                turn_1,
                PromptRunContext::new(Arc::new(move |ev| {
                    events_1_ref.lock().expect("events 1").push(ev);
                })),
            )
            .await
    });

    let wait_prompt = tokio::time::Instant::now() + Duration::from_secs(5);
    while !prompt_started.exists() && tokio::time::Instant::now() < wait_prompt {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        prompt_started.exists(),
        "in-flight prompt should have started"
    );

    runner.recycle().await;
    let outcome_1 = inflight
        .await
        .expect("join inflight turn")
        .expect("turn 1 state result");
    assert!(
        !outcome_1.ok,
        "in-flight turn should be cancelled by recycle"
    );
    assert!(
        events_1
            .lock()
            .expect("events 1")
            .iter()
            .any(|ev| ev["type"] == "error" && ev["errorInfo"]["code"] == "turn_cancelled"),
        "expected turn_cancelled for in-flight turn during recycle"
    );

    let events_2 = Arc::new(Mutex::new(Vec::<Value>::new()));
    let events_2_ref = Arc::clone(&events_2);
    let outcome_2 = runner
        .run_lane_turn(
            make_turn(2, "cmid-2", "post-recycle-hello"),
            PromptRunContext::new(Arc::new(move |ev| {
                events_2_ref.lock().expect("events 2").push(ev);
            })),
        )
        .await
        .expect("turn 2 state result");
    assert!(
        outcome_2.ok,
        "subsequent turn after AcpPromptRunner::recycle must succeed, error={:?}",
        outcome_2.error
    );
    let result_ev = events_2
        .lock()
        .expect("events 2")
        .iter()
        .find(|ev| ev["type"] == "result")
        .cloned()
        .expect("result event after recycle");
    assert_eq!(result_ev["contextMode"], json!("fresh"));
    assert!(
        result_ev["output"]
            .as_str()
            .unwrap_or_default()
            .contains("post-recycle-hello"),
        "unexpected output: {result_ev}"
    );
    let saved_thread_id_2 = result_ev["threadId"]
        .as_str()
        .expect("threadId after turn 2")
        .to_string();

    // A second recycle must wipe the persisted web_acp_thread row for this runner while
    // leaving unrelated driver bindings (codex) intact.
    runner.recycle().await;
    {
        let conn = db.connect().expect("conn");
        let remaining_keys: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT key FROM kv_state WHERE namespace = ?1 ORDER BY key ASC")
                .expect("stmt");
            stmt.query_map([ACP_THREAD_NAMESPACE], |row| row.get(0))
                .expect("rows")
                .collect::<Result<Vec<_>, _>>()
                .expect("collect keys")
        };
        assert_eq!(
            remaining_keys,
            vec![unrelated_codex_key.to_string()],
            "recycle must delete only this runner's persisted ACP thread rows"
        );
    }

    let events_3 = Arc::new(Mutex::new(Vec::<Value>::new()));
    let events_3_ref = Arc::clone(&events_3);
    let outcome_3 = runner
        .run_lane_turn(
            make_turn(3, "cmid-3", "after-persisted-clear"),
            PromptRunContext::new(Arc::new(move |ev| {
                events_3_ref.lock().expect("events 3").push(ev);
            })),
        )
        .await
        .expect("turn 3 state result");
    assert!(outcome_3.ok, "turn 3 failed: {:?}", outcome_3.error);
    let result_ev_3 = events_3
        .lock()
        .expect("events 3")
        .iter()
        .find(|ev| ev["type"] == "result")
        .cloned()
        .expect("result event after second recycle");
    assert_eq!(result_ev_3["contextMode"], json!("fresh"));
    assert_ne!(
        result_ev_3["threadId"].as_str(),
        Some(saved_thread_id_2.as_str()),
        "turn after persisted session clear must allocate a fresh session"
    );

    runner.shutdown().await;
}

#[tokio::test]
async fn fresh_acp_session_failure_before_first_turn_does_not_retain_or_persist_session_id() {
    let temp = TempDir::new().expect("temp dir");
    let rpc_log = temp.path().join("fresh-fail-rpc.jsonl");
    let counter_file = temp.path().join("session-counter.txt");
    let script_path = temp.path().join("mock-fresh-cleanup.py");
    let script = r#"#!/usr/bin/env python3
import json, os, sys

rpc_log = os.environ["MOCK_RPC_LOG"]
counter_file = os.environ["MOCK_COUNTER_FILE"]

def record(obj):
    with open(rpc_log, "a") as fh:
        fh.write(json.dumps(obj) + "\n")

def next_session_id():
    n = 0
    if os.path.exists(counter_file):
        with open(counter_file, "r") as fh:
            raw = fh.read().strip()
            if raw.isdigit():
                n = int(raw)
    n += 1
    with open(counter_file, "w") as fh:
        fh.write(str(n))
    return f"fresh-sess-{n}"

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

active_sid = None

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
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "mock-fresh-cleanup", "version": "1.0.0"},
                "agentCapabilities": {
                    "loadSession": False,
                    "sessionCapabilities": {"resume": {}, "close": {}}
                },
                "authMethods": []
            }
        })
    elif method == "session/new":
        active_sid = next_session_id()
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": active_sid,
                "modes": {
                    "currentModeId": "default",
                    "availableModes": [{"id": "default", "name": "Default"}]
                },
                "configOptions": [{
                    "id": "model",
                    "name": "Model",
                    "category": "model",
                    "type": "select",
                    "currentValue": "good-model",
                    "options": [
                        {"value": "good-model", "name": "Good Model"},
                        {"value": "reject-model", "name": "Reject Model"}
                    ]
                }]
            }
        })
    elif method == "session/resume":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {"code": -32001, "message": "Session not found"}
        })
    elif method == "session/set_mode":
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "session/set_config_option":
        if params.get("value") == "reject-model":
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32602, "message": "Model rejected before prompt"}
            })
        else:
            send({"jsonrpc": "2.0", "id": req_id, "result": {"configOptions": []}})
    elif method == "session/close":
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "session/prompt":
        sid = params.get("sessionId") or active_sid or "unknown"
        blocks = params.get("prompt") or []
        text = " ".join(b.get("text", "") for b in blocks if isinstance(b, dict))
        if "fail_immediately" in text:
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32000, "message": "Immediate prompt rejection"}
            })
        elif "quota_immediately" in text:
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {
                    "code": -32000,
                    "message": "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3m."
                }
            })
        else:
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": f"ok:{sid}:{text}"}
                    }
                }
            })
            send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
    elif req_id is not None:
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
"#;
    fs::write(&script_path, script).expect("write mock cleanup script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&script_path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("chmod");
    }

    let read_log = || -> Vec<Value> {
        fs::read_to_string(&rpc_log)
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<Value>(l).expect("json"))
            .collect()
    };

    let driver: Arc<dyn AcpDriver> = Arc::new(
        GenericAcpDriver::new("mock-fresh", script_path.to_string_lossy().to_string())
            .with_env("MOCK_RPC_LOG", rpc_log.to_string_lossy().to_string())
            .with_env(
                "MOCK_COUNTER_FILE",
                counter_file.to_string_lossy().to_string(),
            ),
    );
    let supervisor = AcpSessionSupervisor::new(
        Arc::clone(&driver),
        Arc::new(AutoApprovePermissionHandler),
        AcpSupervisorConfig::default(),
    );

    // 1. CreatedNew failing during align_config (before session/prompt) must neither retain
    //    acp_session_id nor leave the subprocess cached, and must send best-effort session/close.
    let err_align = supervisor
        .run_turn(
            SupervisedSessionRequest::new("lane-align-fail", temp.path()),
            AcpPromptRequest::text("m1", "hello").with_alignment(DesiredConfigAlignment {
                model: Some("reject-model".to_string()),
                ..DesiredConfigAlignment::default()
            }),
        )
        .await
        .expect_err("align_config error must fail turn");
    assert!(
        matches!(err_align, AcpError::Rpc { .. }),
        "got {err_align:?}"
    );
    assert_eq!(supervisor.known_session_id("lane-align-fail"), None);
    assert_eq!(supervisor.active_process_count(), 0);
    assert!(
        read_log().iter().any(|e| {
            e["method"] == "session/close" && e["params"]["sessionId"] == "fresh-sess-1"
        }),
        "unused session from align_config failure must receive session/close"
    );

    // 2. CreatedNew cancelled before session/prompt executes must drop unused session ID.
    let (_cancel_tx, cancel_rx) = watch::channel(true);
    let err_cancel = supervisor
        .run_turn(
            SupervisedSessionRequest::new("lane-cancel-fail", temp.path()),
            AcpPromptRequest::text("m2", "hello").with_cancel(cancel_rx),
        )
        .await
        .expect_err("pre-cancelled turn must fail");
    assert!(matches!(err_cancel, AcpError::Cancelled));
    assert_eq!(supervisor.known_session_id("lane-cancel-fail"), None);
    assert_eq!(supervisor.active_process_count(), 0);
    assert!(
        read_log().iter().any(|e| {
            e["method"] == "session/close" && e["params"]["sessionId"] == "fresh-sess-2"
        }),
        "pre-cancelled fresh session must receive session/close"
    );

    // 3. CreatedAfterResumeFallback failing immediately on session/prompt with zero updates
    //    must neither retain the fallback session ID nor keep the subprocess cached.
    let err_fallback = supervisor
        .run_turn(
            SupervisedSessionRequest::new("lane-fallback-fail", temp.path())
                .with_preferred_session_id("stale-missing-id"),
            AcpPromptRequest::text("m3", "fail_immediately"),
        )
        .await
        .expect_err("immediate RPC failure must fail turn");
    assert!(
        matches!(err_fallback, AcpError::Rpc { .. }),
        "got {err_fallback:?}"
    );
    assert_eq!(supervisor.known_session_id("lane-fallback-fail"), None);
    assert_eq!(supervisor.active_process_count(), 0);
    assert!(
        read_log().iter().any(|e| {
            e["method"] == "session/close" && e["params"]["sessionId"] == "fresh-sess-3"
        }),
        "unused CreatedAfterResumeFallback session must receive session/close"
    );

    // 4. Positive control: a turn that succeeds commits `known_session_id`, and a later failure
    //    on that established session preserves its `known_session_id`.
    let ok_turn = supervisor
        .run_turn(
            SupervisedSessionRequest::new("lane-established", temp.path()),
            AcpPromptRequest::text("m4", "normal_turn"),
        )
        .await
        .expect("normal turn");
    assert_eq!(ok_turn.attach_mode, SessionAttachMode::CreatedNew);
    assert_eq!(
        supervisor.known_session_id("lane-established").as_deref(),
        Some("fresh-sess-4")
    );
    let _ = supervisor
        .run_turn(
            SupervisedSessionRequest::new("lane-established", temp.path()),
            AcpPromptRequest::text("m5", "fail_immediately"),
        )
        .await
        .expect_err("second turn failure");
    assert_eq!(
        supervisor.known_session_id("lane-established").as_deref(),
        Some("fresh-sess-4"),
        "established session ID must remain retained when a subsequent turn fails"
    );
    supervisor.shutdown_all().await;

    // 5. End-to-end via AcpPromptRunner: immediate RPC QuotaExhausted on a fresh session with
    //    zero turn progress must NOT persist the unused session ID into SQLite kv_state.
    let db = StateDb::open(temp.path().join("state-fresh-quota.db")).expect("state db");
    let agy_cfg = ads_acp::AgyDriverConfig::default()
        .with_binary(script_path.to_string_lossy().as_ref())
        .with_host_gemini_dir(temp.path().join("gemini"))
        .with_env("MOCK_RPC_LOG", rpc_log.to_string_lossy().to_string())
        .with_env(
            "MOCK_COUNTER_FILE",
            counter_file.to_string_lossy().to_string(),
        );
    let agy_driver: Arc<dyn AcpDriver> = Arc::new(ads_acp::AgyDriver::new(agy_cfg));
    let runner = AcpPromptRunner::new(
        db.clone(),
        AcpPromptRunnerConfig::new(agy_driver).with_agent_id("agy"),
    );
    let mut payload = serde_json::Map::new();
    payload.insert("text".to_string(), json!("quota_immediately"));
    payload.insert("images".to_string(), json!([]));
    let turn = LaneTurn {
        kind: LaneTurnKind::UserPrompt,
        key: LaneTurnKey::PromptQueue(99),
        client_message_id: "cm-immediate-quota".to_string(),
        auth_user_id: "user-1".to_string(),
        user_id: 1,
        session_id: "proj-1".to_string(),
        chat_session_id: "acopilot".to_string(),
        history_key: "user-1::proj-1::acopilot:generation:1".to_string(),
        logical_history_key: "user-1::proj-1::acopilot".to_string(),
        lane_namespace: ads_state::WEB_ACOPILOT_NAMESPACE.to_string(),
        lane_generation: 1,
        workspace_root: temp.path().to_string_lossy().to_string(),
        payload,
        history_display_text: None,
        created_at: 2_000,
        started_at: None,
    };
    let outcome = runner
        .run_lane_turn(turn, PromptRunContext::new(Arc::new(|_| {})))
        .await
        .expect("runner immediate quota");
    assert!(outcome.ok);
    assert!(
        outcome.deferred_resume.is_some(),
        "immediate quota exhaustion should schedule retry_original"
    );
    let storage_key = build_acp_session_storage_key(
        "user-1::proj-1::acopilot:generation:1",
        &temp.path().to_string_lossy(),
        "agy",
        None,
        ads_state::WEB_ACOPILOT_NAMESPACE,
    );
    assert_eq!(
        load_acp_session_id(&db, &storage_key).expect("load kv"),
        None,
        "unused fresh session failing immediately with zero turn progress must not persist acp_session_id"
    );
    assert!(
        read_log().iter().any(|e| {
            e["method"] == "session/close" && e["params"]["sessionId"] == "fresh-sess-5"
        }),
        "unused fresh session from immediate RPC quota error must receive session/close"
    );
    runner.shutdown().await;
}

#[tokio::test]
async fn cross_runtime_round_trip_injects_full_then_delta_then_none_and_preserves_watermark_on_failure()
 {
    let temp = TempDir::new().expect("temp dir");
    let db = StateDb::open(temp.path().join("state-handoff.db")).expect("state db");
    let prompt_log = temp.path().join("handoff-prompts.jsonl");
    let script_path = temp.path().join("mock-handoff-acp.py");
    let script = r#"#!/usr/bin/env python3
import json, os, sys

prompt_log = os.environ["MOCK_HANDOFF_LOG"]
agent_tag = os.environ["MOCK_AGENT_TAG"]

def record(obj):
    with open(prompt_log, "a") as fh:
        fh.write(json.dumps(obj) + "\n")

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

active_sid = None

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
                "agentInfo": {"name": f"mock-{agent_tag}", "version": "1.0.0"},
                "agentCapabilities": {
                    "loadSession": False,
                    "sessionCapabilities": {"resume": {}, "close": {}}
                },
                "authMethods": []
            }
        })
    elif method == "session/new":
        active_sid = f"{agent_tag}-sess-1"
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": active_sid,
                "configOptions": []
            }
        })
    elif method == "session/resume":
        active_sid = params.get("sessionId") or f"{agent_tag}-sess-1"
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": active_sid,
                "configOptions": []
            }
        })
    elif method == "session/set_mode" or method == "session/close":
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "session/prompt":
        sid = params.get("sessionId") or active_sid or "unknown"
        blocks = params.get("prompt") or []
        text = "\n".join(b.get("text", "") for b in blocks if isinstance(b, dict))
        record({"agent": agent_tag, "sessionId": sid, "text": text})
        if text.strip().startswith("FAIL_THIS_TURN"):
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32000, "message": "simulated permanent error"}
            })
        else:
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "usage_update",
                        "used": 1200,
                        "size": 200000
                    }
                }
            })
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": f"reply-from-{agent_tag}"}
                    }
                }
            })
            send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
    elif req_id is not None:
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
"#;
    fs::write(&script_path, script).expect("write handoff script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&script_path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("chmod");
    }

    let make_runner = |driver_id: &str| {
        let driver: Arc<dyn AcpDriver> = Arc::new(
            GenericAcpDriver::new(driver_id, script_path.to_string_lossy().to_string())
                .with_env("MOCK_HANDOFF_LOG", prompt_log.to_string_lossy().to_string())
                .with_env("MOCK_AGENT_TAG", driver_id),
        );
        AcpPromptRunner::new(
            db.clone(),
            AcpPromptRunnerConfig::new(driver).with_agent_id(driver_id),
        )
    };

    let agy_runner = make_runner("agy");
    let codex_runner = make_runner("codex");
    let workspace_str = temp.path().to_string_lossy().to_string();
    let history_key = "user-1::proj-handoff::acopilot:generation:1";

    let make_turn = |id: i64, cmid: &str, agent: &str, text: &str| {
        let mut payload = serde_json::Map::new();
        payload.insert("text".to_string(), json!(text));
        payload.insert("agentId".to_string(), json!(agent));
        LaneTurn {
            kind: LaneTurnKind::UserPrompt,
            key: LaneTurnKey::PromptQueue(id),
            client_message_id: cmid.to_string(),
            auth_user_id: "user-1".to_string(),
            user_id: 1,
            session_id: "proj-handoff".to_string(),
            chat_session_id: "acopilot".to_string(),
            history_key: history_key.to_string(),
            logical_history_key: "user-1::proj-handoff::acopilot".to_string(),
            lane_namespace: ads_state::WEB_ACOPILOT_NAMESPACE.to_string(),
            lane_generation: 1,
            workspace_root: workspace_str.clone(),
            payload,
            history_display_text: None,
            created_at: 10_000 + id,
            started_at: None,
        }
    };

    let read_prompts = || -> Vec<Value> {
        fs::read_to_string(&prompt_log)
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<Value>(l).expect("json"))
            .collect()
    };

    // Turn 1 (AGY): initial lane goal -> clean prompt, zero handoff.
    let out1 = agy_runner
        .run_lane_turn(
            make_turn(1, "cm-1", "agy", "TURN1_AGY_GOAL"),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("turn 1");
    assert!(out1.ok);
    let prompts = read_prompts();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0]["text"], json!("TURN1_AGY_GOAL"));

    // Turn 2 (Switch to Codex): fresh Codex session -> FULL handoff containing Turn 1.
    let out2 = codex_runner
        .run_lane_turn(
            make_turn(2, "cm-2", "codex", "TURN2_CODEX_WORK"),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("turn 2");
    assert!(out2.ok);
    let prompts = read_prompts();
    assert_eq!(prompts.len(), 2);
    let t2 = prompts[1]["text"].as_str().expect("t2");
    assert!(
        t2.contains("<ads_context_handoff mode=\"full\" target=\"codex\">"),
        "{t2}"
    );
    assert!(t2.contains("TURN1_AGY_GOAL"), "{t2}");
    assert!(t2.contains("reply-from-agy"), "{t2}");
    assert!(t2.starts_with("TURN2_CODEX_WORK\n\n"), "{t2}");

    // Turn 3 (Round-trip back to AGY): resumes existing AGY session -> DELTA handoff with ONLY Turn 2!
    let out3 = agy_runner
        .run_lane_turn(
            make_turn(3, "cm-3", "agy", "TURN3_BACK_TO_AGY"),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("turn 3");
    assert!(out3.ok);
    let prompts = read_prompts();
    assert_eq!(prompts.len(), 3);
    let t3 = prompts[2]["text"].as_str().expect("t3");
    assert!(
        t3.contains("<ads_context_handoff mode=\"delta\" target=\"agy\">"),
        "{t3}"
    );
    assert!(
        !t3.contains("TURN1_AGY_GOAL"),
        "Delta handoff must not duplicate already-seen Turn 1: {t3}"
    );
    assert!(t3.contains("TURN2_CODEX_WORK"), "{t3}");
    assert!(t3.contains("reply-from-codex"), "{t3}");
    assert!(t3.starts_with("TURN3_BACK_TO_AGY\n\n"), "{t3}");

    // Turn 4 (Consecutive turn on AGY): watermark is up to date -> NONE (zero handoff overhead).
    let out4 = agy_runner
        .run_lane_turn(
            make_turn(4, "cm-4", "agy", "TURN4_AGY_FOLLOWUP"),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("turn 4");
    assert!(out4.ok);
    let prompts = read_prompts();
    assert_eq!(prompts.len(), 4);
    assert_eq!(
        prompts[3]["text"],
        json!("TURN4_AGY_FOLLOWUP"),
        "consecutive turn on same runtime must not inject handoff"
    );

    // Verify usage metadata persisted on AGY watermark.
    let agy_key = build_acp_session_storage_key(
        history_key,
        &workspace_str,
        "agy",
        None,
        ads_state::WEB_ACOPILOT_NAMESPACE,
    );
    let agy_wm = {
        let conn = db.connect().expect("conn");
        ads_state::load_context_handoff_watermark(&conn, &agy_key)
            .expect("load wm")
            .expect("agy watermark saved")
    };
    assert_eq!(agy_wm.last_context_used, Some(1200));
    assert_eq!(agy_wm.last_context_size, Some(200_000));

    // Turn 5 (Return to Codex and FAIL): must deliver Delta (Turns 3..4) and NOT advance Codex watermark.
    let codex_key = build_acp_session_storage_key(
        history_key,
        &workspace_str,
        "codex",
        None,
        ads_state::WEB_ACOPILOT_NAMESPACE,
    );
    let codex_wm_before = {
        let conn = db.connect().expect("conn");
        ads_state::load_context_handoff_watermark(&conn, &codex_key)
            .expect("load codex wm")
            .expect("codex wm")
    };
    let out5 = codex_runner
        .run_lane_turn(
            make_turn(5, "cm-5", "codex", "FAIL_THIS_TURN"),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("turn 5");
    assert!(!out5.ok, "turn 5 must fail");
    let codex_wm_after_fail = {
        let conn = db.connect().expect("conn");
        ads_state::load_context_handoff_watermark(&conn, &codex_key)
            .expect("load codex wm after fail")
            .expect("codex wm")
    };
    assert_eq!(
        codex_wm_after_fail.last_seen_history_id, codex_wm_before.last_seen_history_id,
        "failed turn must not advance watermark"
    );

    // Turn 6 (Retry on Codex): still receives Delta with Turns 3..4 (plus Turn 5 failure context).
    let out6 = codex_runner
        .run_lane_turn(
            make_turn(6, "cm-6", "codex", "TURN6_CODEX_RETRY"),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("turn 6");
    assert!(out6.ok);
    let prompts = read_prompts();
    assert_eq!(prompts.len(), 6);
    let t6 = prompts[5]["text"].as_str().expect("t6");
    assert!(
        t6.contains("<ads_context_handoff mode=\"delta\" target=\"codex\">"),
        "{t6}"
    );
    assert!(t6.contains("TURN3_BACK_TO_AGY"), "{t6}");
    assert!(t6.contains("TURN4_AGY_FOLLOWUP"), "{t6}");
    assert!(t6.contains("Turn Error:"), "{t6}");
    assert!(
        !t6.contains("TURN2_CODEX_WORK"),
        "must not duplicate Turn 2: {t6}"
    );
    assert!(t6.starts_with("TURN6_CODEX_RETRY\n\n"), "{t6}");

    agy_runner.shutdown().await;
    codex_runner.shutdown().await;
}

#[tokio::test]
async fn pre_side_effect_quota_pause_preserves_watermark_and_rollover_resets_stale_usage() {
    let temp = TempDir::new().expect("temp dir");
    let db = StateDb::open(temp.path().join("state-quota-wm.db")).expect("state db");
    let prompt_log = temp.path().join("quota-wm-prompts.jsonl");
    let mode_file = temp.path().join("mock-mode.txt");
    let script_path = temp.path().join("mock-quota-wm.py");
    let script = r#"#!/usr/bin/env python3
import json, os, sys

prompt_log = os.environ["MOCK_PROMPT_LOG"]
mode_file = os.environ["MOCK_MODE_FILE"]

def read_mode():
    if os.path.exists(mode_file):
        with open(mode_file, "r") as fh:
            return fh.read().strip()
    return "normal"

def record(obj):
    with open(prompt_log, "a") as fh:
        fh.write(json.dumps(obj) + "\n")

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

active_sid = None

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}
    mode = read_mode()

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "mock-agy-wm", "version": "1.0.0"},
                "agentCapabilities": {
                    "loadSession": False,
                    "sessionCapabilities": {"resume": {}, "close": {}}
                },
                "authMethods": []
            }
        })
    elif method == "session/new":
        active_sid = "agy-sess-rollover-2" if mode == "rollover_no_usage" else "agy-sess-1"
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"sessionId": active_sid, "configOptions": []}
        })
    elif method == "session/resume":
        if mode == "rollover_no_usage":
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32001, "message": "Session expired"}
            })
        else:
            active_sid = params.get("sessionId") or "agy-sess-1"
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {"sessionId": active_sid, "configOptions": []}
            })
    elif method == "session/set_mode" or method == "session/close":
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "session/prompt":
        sid = params.get("sessionId") or active_sid or "unknown"
        blocks = params.get("prompt") or []
        text = "\n".join(b.get("text", "") for b in blocks if isinstance(b, dict))
        record({"mode": mode, "sessionId": sid, "text": text})
        if mode == "pre_side_effect_rpc_quota":
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {
                    "code": -32000,
                    "message": "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3m."
                }
            })
        elif mode == "rollover_no_usage":
            # Emit reply WITHOUT usage_update to verify old session usage is NOT carried over.
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "fresh rollover ok"}
                    }
                }
            })
            send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
        else:
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "usage_update",
                        "used": 42000,
                        "size": 200000
                    }
                }
            })
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "agy ok"}
                    }
                }
            })
            send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
    elif req_id is not None:
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
"#;
    fs::write(&script_path, script).expect("write quota wm script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&script_path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("chmod");
    }

    let make_agy_runner = || {
        let cfg = ads_acp::AgyDriverConfig::default()
            .with_binary(script_path.to_string_lossy().as_ref())
            .with_host_gemini_dir(temp.path().join("gemini"))
            .with_env("MOCK_PROMPT_LOG", prompt_log.to_string_lossy().as_ref())
            .with_env("MOCK_MODE_FILE", mode_file.to_string_lossy().as_ref());
        let driver: Arc<dyn AcpDriver> = Arc::new(ads_acp::AgyDriver::new(cfg));
        AcpPromptRunner::new(
            db.clone(),
            AcpPromptRunnerConfig::new(driver).with_agent_id("agy"),
        )
    };

    let workspace_str = temp.path().to_string_lossy().to_string();
    let history_key = "user-1::proj-qwm::acopilot:generation:1";
    let storage_key = build_acp_session_storage_key(
        history_key,
        &workspace_str,
        "agy",
        None,
        ads_state::WEB_ACOPILOT_NAMESPACE,
    );

    let make_turn = |id: i64, cmid: &str, payload: serde_json::Map<String, Value>| LaneTurn {
        kind: LaneTurnKind::UserPrompt,
        key: LaneTurnKey::PromptQueue(id),
        client_message_id: cmid.to_string(),
        auth_user_id: "user-1".to_string(),
        user_id: 1,
        session_id: "proj-qwm".to_string(),
        chat_session_id: "acopilot".to_string(),
        history_key: history_key.to_string(),
        logical_history_key: "user-1::proj-qwm::acopilot".to_string(),
        lane_namespace: ads_state::WEB_ACOPILOT_NAMESPACE.to_string(),
        lane_generation: 1,
        workspace_root: workspace_str.clone(),
        payload,
        history_display_text: None,
        created_at: 20_000 + id,
        started_at: None,
    };

    // 1. Establish AGY session with usage (used=42000, size=200000).
    fs::write(&mode_file, "normal").expect("mode normal");
    let runner1 = make_agy_runner();
    let mut p1 = serde_json::Map::new();
    p1.insert("text".to_string(), json!("INITIAL_AGY_TURN"));
    p1.insert("images".to_string(), json!([]));
    let out1 = runner1
        .run_lane_turn(
            make_turn(1, "cm-q1", p1),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("turn 1");
    assert!(out1.ok);
    let wm_after_1 = {
        let conn = db.connect().expect("conn");
        ads_state::load_context_handoff_watermark(&conn, &storage_key)
            .expect("load wm 1")
            .expect("wm 1")
    };
    assert_eq!(wm_after_1.session_id, "agy-sess-1");
    assert_eq!(wm_after_1.last_context_used, Some(42_000));
    assert_eq!(wm_after_1.last_context_size, Some(200_000));

    // 2. Seed an intervening Codex turn in HistoryStore so AGY has a pending cross-runtime Delta.
    {
        let conn = db.connect().expect("conn");
        let history = ads_state::HistoryStore::new(
            ads_state::WEB_ACOPILOT_NAMESPACE,
            ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
            ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
        );
        history
            .add(
                &conn,
                history_key,
                ads_contract::ws::HistoryEntry {
                    role: "user".to_string(),
                    text: "CODEX_MIDDLE_CHANGE".to_string(),
                    ts: 25_000,
                    kind: Some(ads_state::build_client_message_history_kind(
                        "cm-codex-mid",
                        Some(&ads_state::PromptExecutionMetadata {
                            agent_id: Some("codex".to_string()),
                            effective_agent_id: Some("codex".to_string()),
                            turn_outcome: Some("completed".to_string()),
                            ..ads_state::PromptExecutionMetadata::default()
                        }),
                    )),
                },
            )
            .expect("seed codex user");
        history
            .add(
                &conn,
                history_key,
                ads_contract::ws::HistoryEntry {
                    role: "ai".to_string(),
                    text: "CODEX_MIDDLE_DONE".to_string(),
                    ts: 26_000,
                    kind: None,
                },
            )
            .expect("seed codex ai");
    }

    // 3. Return to AGY and hit pre-side-effect RPC QuotaExhausted (is_mid_turn == false -> retry_original).
    //    Watermark MUST NOT advance past `wm_after_1.last_seen_history_id`.
    fs::write(&mode_file, "pre_side_effect_rpc_quota").expect("mode quota");
    let mut p2 = serde_json::Map::new();
    p2.insert("text".to_string(), json!("AGY_AFTER_CODEX_QUOTA"));
    p2.insert("images".to_string(), json!([]));
    let out2 = runner1
        .run_lane_turn(
            make_turn(2, "cm-q2", p2),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("turn 2 quota");
    assert!(out2.ok);
    let deferred = out2.deferred_resume.expect("deferred retry_original");
    assert_eq!(
        deferred.payload.get("resumeMode").and_then(Value::as_str),
        Some("retry_original")
    );
    let wm_after_quota = {
        let conn = db.connect().expect("conn");
        ads_state::load_context_handoff_watermark(&conn, &storage_key)
            .expect("load wm quota")
            .expect("wm quota")
    };
    assert_eq!(
        wm_after_quota.last_seen_history_id, wm_after_1.last_seen_history_id,
        "pre-side-effect quota pause must NOT advance last_seen_history_id"
    );

    // 4. Execute deferred retry_original once quota clears -> MUST still inject Delta with Codex turn!
    fs::write(&mode_file, "normal").expect("mode normal");
    let out3 = runner1
        .run_lane_turn(
            make_turn(3, "quota-resume:cm-q2", deferred.payload),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("turn 3 retry");
    assert!(out3.ok);
    let logged: Vec<Value> = fs::read_to_string(&prompt_log)
        .expect("read log")
        .lines()
        .map(|l| serde_json::from_str(l).expect("json"))
        .collect();
    let retry_text = logged
        .last()
        .and_then(|v| v["text"].as_str())
        .expect("retry prompt text");
    assert!(
        retry_text.contains("<ads_context_handoff mode=\"delta\" target=\"agy\">")
            && retry_text.contains("CODEX_MIDDLE_CHANGE")
            && retry_text.contains("CODEX_MIDDLE_DONE"),
        "deferred retry_original after pre-side-effect quota pause must preserve pending delta: {retry_text}"
    );
    runner1.shutdown().await;

    // 5. Fresh runner where `session/resume` expires -> CreatedAfterResumeFallback to `agy-sess-rollover-2`
    //    emitting NO usage_update -> old session's 42000/200000 usage must NOT carry over!
    fs::write(&mode_file, "rollover_no_usage").expect("mode rollover");
    let runner2 = make_agy_runner();
    let mut p4 = serde_json::Map::new();
    p4.insert("text".to_string(), json!("AFTER_ROLLOVER_NO_USAGE"));
    p4.insert("images".to_string(), json!([]));
    let out4 = runner2
        .run_lane_turn(
            make_turn(4, "cm-q4", p4),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("turn 4 rollover");
    assert!(out4.ok);
    let wm_after_rollover = {
        let conn = db.connect().expect("conn");
        ads_state::load_context_handoff_watermark(&conn, &storage_key)
            .expect("load wm rollover")
            .expect("wm rollover")
    };
    assert_eq!(wm_after_rollover.session_id, "agy-sess-rollover-2");
    assert_eq!(
        wm_after_rollover.last_context_used, None,
        "stale usage from old session must not carry over to rolled-over session"
    );
    assert_eq!(
        wm_after_rollover.last_context_size, None,
        "stale context size from old session must not carry over to rolled-over session"
    );
    runner2.shutdown().await;
}

#[tokio::test]
async fn acp_context_overflow_reactive_and_proactive_rollover_and_snapshot() {
    use ads_acp::prompt_runner::{
        AcpPromptRunner, AcpPromptRunnerConfig, build_acp_session_storage_key,
    };
    use ads_runtime::{
        LaneTurn, LaneTurnKey, LaneTurnKind, PromptQueueRunner, PromptRunContext,
        strip_context_handoff_prefix,
    };
    use ads_state::{
        ContextHandoffWatermark, HistoryStore, StateDb, load_context_handoff_watermark,
        save_context_handoff_watermark,
    };
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let state_dir = temp.path().join("state");
    fs::create_dir_all(&workspace).expect("workspace dir");
    fs::create_dir_all(&state_dir).expect("state dir");
    let db = StateDb::open(state_dir.join("state.db")).expect("state db");
    let prompt_log = temp.path().join("overflow_prompts.jsonl");
    let mode_file = temp.path().join("overflow_mode.txt");
    let counter_file = temp.path().join("overflow_counter.txt");

    let script_path = temp.path().join("mock_overflow_acp.py");
    let script = r#"#!/usr/bin/env python3
import json, os, sys

log_path = os.environ["ADS_TEST_PROMPT_LOG"]
mode_path = os.environ["ADS_TEST_MODE_FILE"]
counter_path = os.environ["ADS_TEST_COUNTER_FILE"]

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def next_sid():
    n = 0
    if os.path.exists(counter_path):
        raw = open(counter_path, "r", encoding="utf-8").read().strip()
        if raw.isdigit():
            n = int(raw)
    n += 1
    with open(counter_path, "w", encoding="utf-8") as f:
        f.write(str(n))
    return f"sess-ovf-{n}"

def cur_mode():
    if os.path.exists(mode_path):
        return open(mode_path, "r", encoding="utf-8").read().strip()
    return "normal"

current_sid = None

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": mid,
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": {"loadSession": True, "sessionCapabilities": {"resume": {}}},
                "agentInfo": {"name": "mock-overflow", "version": "1.0"}
            }
        })
    elif method == "session/new":
        current_sid = next_sid()
        send({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": current_sid}})
    elif method in ("session/resume", "session/load"):
        current_sid = params.get("sessionId") or next_sid()
        send({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": current_sid}})
    elif method in ("session/set_mode", "session/set_config_option", "session/close"):
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
    elif method == "session/prompt":
        blocks = params.get("prompt") or []
        text = "\n".join(b.get("text", "") for b in blocks if b.get("type") == "text")
        mode = cur_mode()
        with open(log_path, "a", encoding="utf-8") as f:
            f.write(json.dumps({"sid": current_sid, "mode": mode, "text": text}) + "\n")

        if mode == "overflow_on_sess_1" and current_sid == "sess-ovf-1":
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "error": {
                    "code": -32000,
                    "message": "This model's maximum context length is 128000 tokens.",
                    "data": {"status": 400, "error": {"code": "context_length_exceeded"}}
                }
            })
            continue

        if mode == "always_overflow":
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "error": {
                    "code": -32000,
                    "message": "prompt is too long: 250000 tokens > 200000 maximum"
                }
            })
            continue

        if mode == "partial_then_overflow":
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": current_sid,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "Partial work started..."}
                    }
                }
            })
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "error": {
                    "code": -32000,
                    "message": "context_length_exceeded after partial output"
                }
            })
            continue

        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": current_sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": f"OK_FROM_{current_sid}"}
                }
            }
        })
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": current_sid,
                "update": {
                    "sessionUpdate": "usage_update",
                    "used": 12000,
                    "size": 200000
                }
            }
        })
        send({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}})
    else:
        if mid is not None:
            send({"jsonrpc": "2.0", "id": mid, "result": {}})
"#;
    fs::write(&script_path, script).expect("write mock script");
    let mut perms = fs::metadata(&script_path).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_path, perms).expect("chmod");

    let make_runner = || {
        let driver_cfg = ads_acp::AgyDriverConfig::default()
            .with_binary(script_path.to_string_lossy().as_ref())
            .with_host_gemini_dir(temp.path().join("gemini"))
            .with_env("ADS_TEST_PROMPT_LOG", prompt_log.to_string_lossy().as_ref())
            .with_env("ADS_TEST_MODE_FILE", mode_file.to_string_lossy().as_ref())
            .with_env(
                "ADS_TEST_COUNTER_FILE",
                counter_file.to_string_lossy().as_ref(),
            );
        let driver: Arc<dyn AcpDriver> = Arc::new(ads_acp::AgyDriver::new(driver_cfg));
        let mut cfg = AcpPromptRunnerConfig::new(driver)
            .with_agent_id("codex")
            .with_workspace_state_dir(state_dir.clone());
        // Zero transient retries to verify reactive rollover works independently of retry count.
        cfg.upstream_retry_count = 0;
        AcpPromptRunner::new(db.clone(), cfg)
    };

    let workspace_str = workspace.to_string_lossy().to_string();
    let make_turn = |id: i64, history_key: &str, cmid: &str, text: &str| {
        let mut payload = serde_json::Map::new();
        payload.insert("text".to_string(), json!(text));
        payload.insert("images".to_string(), json!([]));
        LaneTurn {
            kind: LaneTurnKind::UserPrompt,
            key: LaneTurnKey::PromptQueue(id),
            client_message_id: cmid.to_string(),
            auth_user_id: "u-ovf".to_string(),
            user_id: 1,
            session_id: "s-ovf".to_string(),
            chat_session_id: "acopilot".to_string(),
            history_key: history_key.to_string(),
            logical_history_key: history_key.to_string(),
            lane_namespace: ads_state::WEB_ACOPILOT_NAMESPACE.to_string(),
            lane_generation: 1,
            workspace_root: workspace_str.clone(),
            payload,
            history_display_text: None,
            created_at: 1000 + id * 100,
            started_at: Some(1000 + id * 100),
        }
    };

    let history_key = "u-ovf::s-ovf::acopilot::gen1";
    let storage_key = build_acp_session_storage_key(
        history_key,
        &workspace_str,
        "agy",
        None,
        ads_state::WEB_ACOPILOT_NAMESPACE,
    );

    // 1. Turn 1 establishes existing session `sess-ovf-1`.
    fs::write(&mode_file, "normal").expect("mode normal");
    let runner = make_runner();
    let out1 = runner
        .run_lane_turn(
            make_turn(1, history_key, "cm-ovf-1", "PRIMARY_GOAL_TURN_1"),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("turn 1");
    assert!(out1.ok);

    // 2. Turn 2 hits context_length_exceeded on existing `sess-ovf-1` -> reactive rollover
    //    discards `sess-ovf-1`, emits `type: "context"` notice, opens `sess-ovf-2` with Full handoff!
    fs::write(&mode_file, "overflow_on_sess_1").expect("mode overflow");
    let events2 = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let events2_ref = Arc::clone(&events2);
    let out2 = runner
        .run_lane_turn(
            make_turn(2, history_key, "cm-ovf-2", "TRIGGER_REACTIVE_ROLLOVER"),
            PromptRunContext::new(Arc::new(move |ev| {
                events2_ref.lock().expect("ev").push(ev);
            })),
        )
        .await
        .expect("turn 2");
    assert!(
        out2.ok,
        "reactive rollover must recover turn 2: {:?}",
        out2.error
    );
    assert!(
        events2
            .lock()
            .expect("ev2")
            .iter()
            .any(|ev| ev["type"] == "context" && ev["id"] == "cm-ovf-2-rollover-reactive"),
        "expected reactive rollover context notice event"
    );
    let logged: Vec<serde_json::Value> = fs::read_to_string(&prompt_log)
        .expect("log")
        .lines()
        .map(|l| serde_json::from_str(l).expect("json"))
        .collect();
    assert_eq!(logged.len(), 3, "turn1 + overflow attempt + fresh retry");
    assert_eq!(logged[1]["sid"], "sess-ovf-1");
    assert_eq!(logged[2]["sid"], "sess-ovf-2");
    let rollover_text = logged[2]["text"].as_str().expect("rollover text");
    assert!(
        rollover_text.starts_with("TRIGGER_REACTIVE_ROLLOVER\n\n")
            && rollover_text.contains("<ads_context_handoff mode=\"full\" target=\"codex\">")
            && rollover_text.contains("PRIMARY_GOAL_TURN_1"),
        "fresh session after reactive rollover must receive Full handoff after user text: {rollover_text}"
    );

    // 3. Mid-turn partial output before context overflow (`unsafe_to_retry`) must NOT roll over.
    fs::write(&mode_file, "partial_then_overflow").expect("mode partial");
    let events3 = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let events3_ref = Arc::clone(&events3);
    let out3 = runner
        .run_lane_turn(
            make_turn(3, history_key, "cm-ovf-3", "MID_TURN_OVERFLOW"),
            PromptRunContext::new(Arc::new(move |ev| {
                events3_ref.lock().expect("ev").push(ev);
            })),
        )
        .await
        .expect("turn 3");
    assert!(!out3.ok, "partial-output overflow must fail without replay");
    assert!(
        events3
            .lock()
            .expect("ev3")
            .iter()
            .any(|ev| ev["type"] == "error" && ev["errorInfo"]["code"] == "acp_context_overflow"),
        "expected acp_context_overflow error code"
    );
    let count_after_3 = fs::read_to_string(&prompt_log)
        .expect("log")
        .lines()
        .count();
    assert_eq!(
        count_after_3, 4,
        "must not retry or roll over once output streamed"
    );

    // 4. Fresh lane overflowing on its very first attempt must NOT loop.
    fs::write(&mode_file, "always_overflow").expect("mode always");
    let events4 = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let events4_ref = Arc::clone(&events4);
    let out4 = runner
        .run_lane_turn(
            make_turn(
                4,
                "u-ovf::s-ovf::acopilot::fresh-lane",
                "cm-ovf-4",
                "HUGE_SINGLE_TURN",
            ),
            PromptRunContext::new(Arc::new(move |ev| {
                events4_ref.lock().expect("ev").push(ev);
            })),
        )
        .await
        .expect("turn 4");
    assert!(!out4.ok);
    assert!(
        events4
            .lock()
            .expect("ev4")
            .iter()
            .any(|ev| ev["type"] == "error" && ev["errorInfo"]["code"] == "acp_context_overflow"),
        "fresh-session overflow must report acp_context_overflow"
    );
    let count_after_4 = fs::read_to_string(&prompt_log)
        .expect("log")
        .lines()
        .count();
    assert_eq!(
        count_after_4, 5,
        "fresh session overflow must attempt once only"
    );

    // 5. Proactive rollover at >= 92% projected context usage + omitted history snapshot file.
    fs::write(&mode_file, "normal").expect("mode normal");
    {
        let conn = db.connect().expect("conn");
        let history = HistoryStore::new(ads_state::WEB_ACOPILOT_NAMESPACE, 200, 32_768);
        for idx in 0..160 {
            history
                .add(
                    &conn,
                    history_key,
                    ads_contract::ws::HistoryEntry {
                        role: "ai".to_string(),
                        text: format!("HISTORY_PADDING_{idx}: {}", "p".repeat(600)),
                        ts: 20_000 + idx,
                        kind: None,
                    },
                )
                .expect("seed history");
        }
        let latest_id = history
            .latest_entry_id(&conn, history_key)
            .expect("latest")
            .unwrap_or(0);
        // Set watermark near full (186k / 200k = 93% >= 92%) for currently active `sess-ovf-2`.
        save_context_handoff_watermark(
            &conn,
            &storage_key,
            &ContextHandoffWatermark {
                session_id: "sess-ovf-2".to_string(),
                last_seen_history_id: latest_id,
                last_context_used: Some(186_000),
                last_context_size: Some(200_000),
                last_model: Some("gpt-5".to_string()),
                updated_at: 30_000,
            },
        )
        .expect("seed near-full watermark");
    }
    let events5 = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let events5_ref = Arc::clone(&events5);
    let out5 = runner
        .run_lane_turn(
            make_turn(5, history_key, "cm-ovf-5", "PROACTIVE_TURN_5"),
            PromptRunContext::new(Arc::new(move |ev| {
                events5_ref.lock().expect("ev").push(ev);
            })),
        )
        .await
        .expect("turn 5");
    assert!(
        out5.ok,
        "proactive rollover turn must succeed: {:?}",
        out5.error
    );
    assert!(
        events5
            .lock()
            .expect("ev5")
            .iter()
            .any(|ev| ev["type"] == "context" && ev["id"] == "cm-ovf-5-rollover-proactive"),
        "expected proactive rollover context notice event"
    );

    let logged_final: Vec<serde_json::Value> = fs::read_to_string(&prompt_log)
        .expect("log")
        .lines()
        .map(|l| serde_json::from_str(l).expect("json"))
        .collect();
    let last_entry = logged_final.last().expect("last prompt");
    assert_ne!(
        last_entry["sid"], "sess-ovf-2",
        "proactive rollover must open a fresh ACP session without calling old session"
    );
    let proactive_text = last_entry["text"].as_str().expect("proactive prompt");
    assert!(
        proactive_text.contains("<ads_context_handoff mode=\"full\" target=\"codex\">"),
        "{proactive_text}"
    );
    let expected_snap = ads_runtime::handoff_snapshot_path(&state_dir, history_key);
    let canonical_snap = fs::canonicalize(&expected_snap).expect("snapshot file must exist");
    assert!(
        proactive_text.contains(&canonical_snap.to_string_lossy().to_string()),
        "omitted handoff must cite snapshot path: {proactive_text}"
    );
    assert_eq!(
        strip_context_handoff_prefix(proactive_text),
        "PROACTIVE_TURN_5"
    );
    let wm_final = {
        let conn = db.connect().expect("conn");
        load_context_handoff_watermark(&conn, &storage_key)
            .expect("load wm")
            .expect("wm present")
    };
    assert_eq!(wm_final.session_id, last_entry["sid"].as_str().unwrap());
    assert_eq!(wm_final.last_context_used, Some(12_000));

    runner.shutdown().await;
}

#[tokio::test]
async fn acp_repeated_pre_answer_stream_eof_recovers_with_bounded_rollover_and_guards() {
    let temp = TempDir::new().expect("temp dir");
    let db = StateDb::open(temp.path().join("state-eof-recovery.db")).expect("state db");
    let prompt_log = temp.path().join("eof-prompts.jsonl");
    let mode_file = temp.path().join("eof-mode.txt");
    let attempt_file = temp.path().join("eof-attempt.txt");
    let next_id_file = temp.path().join("eof-next-id.txt");
    let fail_sid_file = temp.path().join("eof-fail-sid.txt");
    let script_path = temp.path().join("mock-eof-recovery.py");
    let script = r#"
import json, os, sys
from pathlib import Path

log_path = Path(os.environ["EOF_LOG"])
mode_path = Path(os.environ["EOF_MODE"])
attempt_path = Path(os.environ["EOF_ATTEMPT"])
next_id_path = Path(os.environ["EOF_NEXT_ID"])
fail_sid_path = Path(os.environ["EOF_FAIL_SID"])

def read_int(path):
    if not path.exists():
        return 0
    return int(path.read_text().strip() or "0")

def next_sid():
    val = read_int(next_id_path) + 1
    next_id_path.write_text(str(val))
    return f"sess-eof-{val}"

def read_fail_sid():
    if not fail_sid_path.exists():
        return ""
    return fail_sid_path.read_text().strip()

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": mid,
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": {"loadSession": True, "sessionCapabilities": {"resume": {}}},
            },
        })
    elif method == "session/new":
        sid = next_sid()
        send({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": sid, "configOptions": []}})
    elif method in ("session/resume", "session/load"):
        sid = params.get("sessionId") or next_sid()
        send({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": sid, "configOptions": []}})
    elif method == "session/prompt":
        sid = params.get("sessionId")
        blocks = params.get("prompt") or []
        text = "\n".join(b.get("text", "") for b in blocks if b.get("type") == "text")
        mode = mode_path.read_text().strip()
        n = read_int(attempt_path) + 1
        attempt_path.write_text(str(n))
        with log_path.open("a", encoding="utf-8") as fh:
            fh.write(json.dumps({"n": n, "sid": sid, "mode": mode, "text": text}) + "\n")

        if mode == "once_eof_then_ok":
            if n == 1:
                send({
                    "jsonrpc": "2.0",
                    "id": mid,
                    "error": {"code": -32603, "message": "stream reading error: unexpected EOF"},
                })
                continue
        elif mode == "eof_on_fail_sid":
            if sid == read_fail_sid():
                send({
                    "jsonrpc": "2.0",
                    "id": mid,
                    "error": {"code": -32603, "message": "stream reading error: http2: unexpected EOF"},
                })
                continue
        elif mode == "always_eof":
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "error": {"code": -32603, "message": "agent executor error: generating and executing: unexpected EOF"},
            })
            continue
        elif mode == "mid_turn_eof":
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": sid,
                    "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "partial before eof"}},
                },
            })
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "error": {"code": -32603, "message": "stream reading error: unexpected EOF"},
            })
            continue
        elif mode == "http_502_quoting_eof":
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "error": {"code": -32603, "message": "HTTP 502 Bad Gateway: stream reading error: unexpected EOF"},
            })
            continue

        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": f"ok:{sid}"}},
            },
        })
        send({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}})
    else:
        if mid is not None:
            send({"jsonrpc": "2.0", "id": mid, "result": {}})
"#;
    fs::write(&script_path, script).expect("write mock script");

    let workspace = temp.path().join("repo");
    fs::create_dir_all(&workspace).expect("mkdir repo");
    let workspace_str = workspace.to_string_lossy().to_string();
    let state_dir = temp.path().join("ads-state");
    fs::create_dir_all(&state_dir).expect("mkdir state");

    let make_runner = |retry_count: usize| {
        let driver = Arc::new(
            GenericAcpDriver::new("agy", "python3")
                .with_args([script_path.to_string_lossy().to_string()])
                .with_env("EOF_LOG", prompt_log.to_string_lossy().to_string())
                .with_env("EOF_MODE", mode_file.to_string_lossy().to_string())
                .with_env("EOF_ATTEMPT", attempt_file.to_string_lossy().to_string())
                .with_env("EOF_NEXT_ID", next_id_file.to_string_lossy().to_string())
                .with_env("EOF_FAIL_SID", fail_sid_file.to_string_lossy().to_string()),
        );
        AcpPromptRunner::new(
            db.clone(),
            AcpPromptRunnerConfig::new(driver)
                .with_agent_id("agy")
                .with_upstream_retry_count(retry_count)
                .with_retry_backoff_ms(Some(vec![1, 1, 1]))
                .with_workspace_state_dir(state_dir.clone()),
        )
    };

    let make_turn = |id: i64, history_key: &str, cm_id: &str, text: &str| {
        let mut payload = serde_json::Map::new();
        payload.insert("text".to_string(), json!(text));
        LaneTurn {
            kind: LaneTurnKind::UserPrompt,
            key: LaneTurnKey::PromptQueue(id),
            client_message_id: cm_id.to_string(),
            auth_user_id: "u-eof".to_string(),
            user_id: 1,
            session_id: "s-eof".to_string(),
            chat_session_id: "acopilot".to_string(),
            history_key: history_key.to_string(),
            logical_history_key: history_key.to_string(),
            lane_namespace: ads_state::WEB_ACOPILOT_NAMESPACE.to_string(),
            lane_generation: 1,
            workspace_root: workspace_str.clone(),
            payload,
            history_display_text: None,
            created_at: 1_000 + id * 100,
            started_at: Some(1_000 + id * 100),
        }
    };

    let read_log = || -> Vec<serde_json::Value> {
        fs::read_to_string(&prompt_log)
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("json log"))
            .collect()
    };

    // 1. Establish session `sess-eof-1` on lane-A.
    let lane_a = "u-eof::s-eof::acopilot::lane-a";
    fs::write(&mode_file, "normal").expect("mode normal");
    fs::write(&attempt_file, "0").expect("reset attempt");
    let runner = make_runner(3);
    let out1 = runner
        .run_lane_turn(
            make_turn(1, lane_a, "cm-eof-1", "PRIMARY_EOF_GOAL"),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("turn 1");
    assert!(out1.ok);

    // 2. Single transient pre-answer stream EOF -> 1 confirmation retry succeeds on SAME session.
    fs::write(&mode_file, "once_eof_then_ok").expect("mode once");
    fs::write(&attempt_file, "0").expect("reset attempt");
    let events2 = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let events2_ref = Arc::clone(&events2);
    let out2 = runner
        .run_lane_turn(
            make_turn(2, lane_a, "cm-eof-2", "SINGLE_BLIP"),
            PromptRunContext::new(Arc::new(move |ev| {
                events2_ref.lock().expect("ev2").push(ev);
            })),
        )
        .await
        .expect("turn 2");
    assert!(
        out2.ok,
        "single EOF blip should recover on confirmation retry"
    );
    assert!(
        !events2
            .lock()
            .expect("ev2")
            .iter()
            .any(|ev| ev["type"] == "context"),
        "single blip must NOT roll over"
    );
    let log_after_2 = read_log();
    assert_eq!(
        log_after_2.len(),
        3,
        "turn 1 + 1 EOF + 1 confirmation retry"
    );
    assert_eq!(log_after_2[2]["sid"], "sess-eof-1");

    // 3. Repeated pre-answer stream EOF on established `sess-eof-1` (in-turn) -> confirmation retry
    //    fails too, then immediately rolls over to fresh session with Full handoff after user text!
    fs::write(&fail_sid_file, "sess-eof-1").expect("fail sid");
    fs::write(&mode_file, "eof_on_fail_sid").expect("mode eof_on_fail_sid");
    fs::write(&attempt_file, "0").expect("reset attempt");
    let events3 = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let events3_ref = Arc::clone(&events3);
    let out3 = runner
        .run_lane_turn(
            make_turn(3, lane_a, "cm-eof-3", "RECOVER_BROKEN_EOF"),
            PromptRunContext::new(Arc::new(move |ev| {
                events3_ref.lock().expect("ev3").push(ev);
            })),
        )
        .await
        .expect("turn 3");
    assert!(
        out3.ok,
        "repeated EOF should recover via broken-session rollover: {:?}",
        out3.error
    );
    assert!(
        events3
            .lock()
            .expect("ev3")
            .iter()
            .any(|ev| ev["type"] == "context" && ev["id"] == "cm-eof-3-rollover-broken-eof"),
        "expected broken-eof rollover context notice"
    );
    let log_after_3 = read_log();
    assert_eq!(
        log_after_3.len(),
        6,
        "3 prior + 2 EOF on sess-1 + 1 fresh session"
    );
    assert_eq!(log_after_3[3]["sid"], "sess-eof-1");
    assert_eq!(log_after_3[4]["sid"], "sess-eof-1");
    let fresh_sid = log_after_3[5]["sid"]
        .as_str()
        .expect("fresh sid")
        .to_string();
    assert_ne!(fresh_sid, "sess-eof-1");
    let rollover_text = log_after_3[5]["text"].as_str().expect("rollover text");
    assert!(
        rollover_text.starts_with("RECOVER_BROKEN_EOF\n\n")
            && rollover_text.contains("<ads_context_handoff mode=\"full\" target=\"agy\">")
            && rollover_text.contains("PRIMARY_EOF_GOAL"),
        "broken-eof rollover must place user text before Full handoff: {rollover_text}"
    );

    // 4. Mid-turn EOF after partial output must NOT retry or roll over.
    fs::write(&mode_file, "mid_turn_eof").expect("mode mid_turn_eof");
    fs::write(&attempt_file, "0").expect("reset attempt");
    let before_4 = read_log().len();
    let out4 = runner
        .run_lane_turn(
            make_turn(4, lane_a, "cm-eof-4", "MID_TURN_DROP"),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("turn 4");
    assert!(!out4.ok, "mid-turn EOF must fail without replay");
    assert_eq!(
        read_log().len(),
        before_4 + 1,
        "mid-turn EOF must attempt once only"
    );

    // 5. Active background subagent in the lane blocks broken-session rollover/discard.
    {
        let conn = db.connect().expect("conn");
        ads_state::upsert_subagent_session(
            &conn,
            &ads_state::UpsertSubagentSession {
                child_session_id: "subagent-cm-eof-1-bg-child-1",
                subagent_id: "bg-child-1",
                auth_user_id: "u-eof",
                session_id: "s-eof",
                parent_namespace: ads_state::WEB_ACOPILOT_NAMESPACE,
                parent_chat_session_id: "acopilot",
                parent_logical_history_key: lane_a,
                parent_lane_generation: 1,
                parent_client_message_id: "cm-eof-1",
                child_history_key: "u-eof::s-eof::subagent::bg-child-1",
                role: "Worker",
                title: "Background worker",
                prompt: "Run background check",
                runtime_id: Some("agy"),
                model_id: None,
                reasoning_effort: None,
                read_only: true,
                transcript_mode: ads_state::SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT,
                status: "running",
                summary: None,
                output: None,
                started_at: 100,
                completed_at: None,
                elapsed_ms: None,
                upstream_session_id: Some("conv-bg-eof"),
                parent_upstream_session_id: None,
                transcript_path: None,
                background_async: true,
                ingested_step_count: 0,
                revision: 1,
                updated_at: 100,
            },
        )
        .expect("seed running bg subagent");
    }
    fs::write(&mode_file, "always_eof").expect("mode always_eof");
    fs::write(&attempt_file, "0").expect("reset attempt");
    let before_5 = read_log().len();
    let events5 = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let events5_ref = Arc::clone(&events5);
    let out5 = runner
        .run_lane_turn(
            make_turn(5, lane_a, "cm-eof-5", "BLOCKED_BY_BG"),
            PromptRunContext::new(Arc::new(move |ev| {
                events5_ref.lock().expect("ev5").push(ev);
            })),
        )
        .await
        .expect("turn 5");
    assert!(!out5.ok);
    assert!(
        !events5
            .lock()
            .expect("ev5")
            .iter()
            .any(|ev| ev["type"] == "context"),
        "active background subagent must block broken-session rollover"
    );
    // Capped at 1 confirmation retry (2 attempts total, NOT 4!) and session preserved.
    assert_eq!(read_log().len(), before_5 + 2);

    // 6. Brand-new lane repeating EOF caps confirmation retries to 1 (2 attempts total) and NEVER rolls over.
    let lane_fresh = "u-eof::s-eof::acopilot::lane-fresh";
    fs::write(&mode_file, "always_eof").expect("mode always_eof");
    fs::write(&attempt_file, "0").expect("reset attempt");
    let before_6 = read_log().len();
    let events6 = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let events6_ref = Arc::clone(&events6);
    let out6 = runner
        .run_lane_turn(
            make_turn(6, lane_fresh, "cm-eof-6", "FRESH_LANE_EOF"),
            PromptRunContext::new(Arc::new(move |ev| {
                events6_ref.lock().expect("ev6").push(ev);
            })),
        )
        .await
        .expect("turn 6");
    assert!(!out6.ok);
    assert_eq!(
        read_log().len(),
        before_6 + 2,
        "fresh lane stream EOF must cap at 1 confirmation retry (2 attempts)"
    );
    assert!(
        !events6
            .lock()
            .expect("ev6")
            .iter()
            .any(|ev| ev["type"] == "context"),
        "fresh lane must never roll over"
    );

    // 7. HTTP 502 quoting EOF uses normal retry budget (all 4 attempts) and never triggers broken-EOF rollover.
    let lane_http = "u-eof::s-eof::acopilot::lane-http";
    fs::write(&mode_file, "normal").expect("mode normal");
    assert!(
        runner
            .run_lane_turn(
                make_turn(7, lane_http, "cm-http-1", "ESTABLISH_HTTP_LANE"),
                PromptRunContext::new(Arc::new(|_| {})),
            )
            .await
            .expect("turn 7")
            .ok
    );
    fs::write(&mode_file, "http_502_quoting_eof").expect("mode http502");
    fs::write(&attempt_file, "0").expect("reset attempt");
    let before_8 = read_log().len();
    let events8 = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let events8_ref = Arc::clone(&events8);
    let out8 = runner
        .run_lane_turn(
            make_turn(8, lane_http, "cm-http-2", "HTTP_502_QUOTING_EOF"),
            PromptRunContext::new(Arc::new(move |ev| {
                events8_ref.lock().expect("ev8").push(ev);
            })),
        )
        .await
        .expect("turn 8");
    assert!(!out8.ok);
    assert_eq!(
        read_log().len(),
        before_8 + 4,
        "HTTP 502 quoting EOF must follow normal 4-attempt transient retry policy"
    );
    assert!(
        !events8
            .lock()
            .expect("ev8")
            .iter()
            .any(|ev| ev["type"] == "context"),
        "HTTP 502 must never trigger broken-session rollover"
    );

    // 8. Cross-turn recovery when upstream_retry_count = 0 (Turn 9 establishes, Turn 10 fails once,
    //    Turn 11 immediately rolls over to a fresh session with Full handoff).
    let runner_zero = make_runner(0);
    let lane_cross = "u-eof::s-eof::acopilot::lane-cross";
    fs::write(&mode_file, "normal").expect("mode normal");
    assert!(
        runner_zero
            .run_lane_turn(
                make_turn(9, lane_cross, "cm-cross-1", "CROSS_TURN_GOAL"),
                PromptRunContext::new(Arc::new(|_| {})),
            )
            .await
            .expect("turn 9")
            .ok
    );
    let cross_sid = read_log()
        .last()
        .expect("cross sid")
        .get("sid")
        .and_then(|v| v.as_str())
        .expect("sid str")
        .to_string();
    fs::write(&fail_sid_file, &cross_sid).expect("cross fail sid");
    fs::write(&mode_file, "eof_on_fail_sid").expect("mode eof_on_fail_sid");
    let out10 = runner_zero
        .run_lane_turn(
            make_turn(10, lane_cross, "cm-cross-2", "FIRST_CROSS_DROP"),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("turn 10");
    assert!(
        !out10.ok,
        "first cross-turn EOF with retry=0 fails and records streak"
    );

    let events11 = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let events11_ref = Arc::clone(&events11);
    let out11 = runner_zero
        .run_lane_turn(
            make_turn(11, lane_cross, "cm-cross-3", "SECOND_CROSS_RECOVER"),
            PromptRunContext::new(Arc::new(move |ev| {
                events11_ref.lock().expect("ev11").push(ev);
            })),
        )
        .await
        .expect("turn 11");
    assert!(
        out11.ok,
        "second cross-turn EOF with retry=0 must recover via rollover: {:?}",
        out11.error
    );
    assert!(
        events11
            .lock()
            .expect("ev11")
            .iter()
            .any(|ev| ev["type"] == "context" && ev["id"] == "cm-cross-3-rollover-broken-eof"),
        "expected cross-turn broken-eof rollover context notice"
    );
    let recovered_cross_sid = read_log()
        .last()
        .expect("recovered cross")
        .get("sid")
        .and_then(|v| v.as_str())
        .expect("sid str")
        .to_string();
    assert_ne!(recovered_cross_sid, cross_sid);

    // 9. Intervening non-EOF failure (HTTP 502) clears any recorded pre-answer EOF streak so the
    //    subsequent single pre-answer EOF does NOT immediately roll over.
    let lane_clear = "u-eof::s-eof::acopilot::lane-clear";
    fs::write(&mode_file, "normal").expect("mode normal");
    assert!(
        runner_zero
            .run_lane_turn(
                make_turn(12, lane_clear, "cm-clear-1", "ESTABLISH_CLEAR_LANE"),
                PromptRunContext::new(Arc::new(|_| {})),
            )
            .await
            .expect("turn 12")
            .ok
    );
    let clear_sid = read_log()
        .last()
        .expect("clear sid")
        .get("sid")
        .and_then(|v| v.as_str())
        .expect("sid str")
        .to_string();
    fs::write(&fail_sid_file, &clear_sid).expect("clear fail sid");
    fs::write(&mode_file, "eof_on_fail_sid").expect("mode eof_on_fail_sid");
    assert!(
        !runner_zero
            .run_lane_turn(
                make_turn(13, lane_clear, "cm-clear-2", "FIRST_EOF_BEFORE_502"),
                PromptRunContext::new(Arc::new(|_| {})),
            )
            .await
            .expect("turn 13")
            .ok
    );
    // Intervening non-EOF failure (HTTP 502) must clear the recorded EOF streak.
    fs::write(&mode_file, "http_502_quoting_eof").expect("mode http502");
    assert!(
        !runner_zero
            .run_lane_turn(
                make_turn(14, lane_clear, "cm-clear-3", "INTERVENING_HTTP_502"),
                PromptRunContext::new(Arc::new(|_| {})),
            )
            .await
            .expect("turn 14")
            .ok
    );
    // Next pre-answer EOF is now Drop #1 again -> must NOT roll over on `retry=0`.
    fs::write(&mode_file, "eof_on_fail_sid").expect("mode eof_on_fail_sid");
    let events15 = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let events15_ref = Arc::clone(&events15);
    let out15 = runner_zero
        .run_lane_turn(
            make_turn(15, lane_clear, "cm-clear-4", "EOF_AFTER_502"),
            PromptRunContext::new(Arc::new(move |ev| {
                events15_ref.lock().expect("ev15").push(ev);
            })),
        )
        .await
        .expect("turn 15");
    assert!(
        !out15.ok,
        "EOF after intervening non-EOF error must not immediately roll over"
    );
    assert!(
        !events15
            .lock()
            .expect("ev15")
            .iter()
            .any(|ev| ev["type"] == "context"),
        "intervening HTTP 502 must clear pre-answer EOF streak"
    );

    runner.shutdown().await;
    runner_zero.shutdown().await;
}

#[tokio::test]
async fn agy_silent_end_turn_pre_answer_eof_banner_resets_wedged_session_without_in_turn_replay() {
    let temp = TempDir::new().expect("temp dir");
    let db = StateDb::open(temp.path().join("state-agy-banner-eof.db")).expect("state db");
    let host_gemini_dir = temp.path().join("gemini-home");
    let conv_dir = host_gemini_dir
        .join("antigravity-cli")
        .join("conversations");
    fs::create_dir_all(&conv_dir).expect("mkdir conversations");
    let prompt_log = temp.path().join("agy-banner-prompts.jsonl");
    let mode_file = temp.path().join("agy-banner-mode.txt");
    let next_id_file = temp.path().join("agy-banner-next-id.txt");

    // Executable fake `agy` binary writing real `steps` rows to `conversations/<sid>.db`.
    let fake_agy = temp.path().join("fake-agy");
    let script = r#"#!/usr/bin/env python3
import json, os, sqlite3, sys
from pathlib import Path

conv_dir = Path(os.environ["FAKE_AGY_CONV_DIR"])
log_path = Path(os.environ["FAKE_AGY_LOG"])
mode_path = Path(os.environ["FAKE_AGY_MODE"])
next_id_path = Path(os.environ["FAKE_AGY_NEXT_ID"])

def next_sid():
    val = int(next_id_path.read_text().strip() or "0") + 1 if next_id_path.exists() else 1
    next_id_path.write_text(str(val))
    return f"agy-conv-{val}"

def append_steps(sid, rows):
    db_path = conv_dir / f"{sid}.db"
    con = sqlite3.connect(str(db_path))
    con.execute("CREATE TABLE IF NOT EXISTS steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL DEFAULT 0, status INTEGER NOT NULL DEFAULT 0, step_payload BLOB)")
    max_idx = con.execute("SELECT COALESCE(MAX(idx), -1) FROM steps").fetchone()[0]
    for offset, (stype, status, payload) in enumerate(rows, start=1):
        con.execute("INSERT INTO steps (idx, step_type, status, step_payload) VALUES (?, ?, ?, ?)", (max_idx + offset, stype, status, payload))
    con.commit()
    con.close()

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": mid,
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": {"loadSession": True, "sessionCapabilities": {"resume": {}}},
            },
        })
    elif method == "session/new":
        sid = next_sid()
        send({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": sid, "configOptions": []}})
    elif method in ("session/resume", "session/load"):
        sid = params.get("sessionId") or next_sid()
        send({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": sid, "configOptions": []}})
    elif method == "session/prompt":
        sid = params.get("sessionId")
        blocks = params.get("prompt") or []
        text = "\n".join(b.get("text", "") for b in blocks if b.get("type") == "text")
        mode = mode_path.read_text().strip()
        with log_path.open("a", encoding="utf-8") as fh:
            fh.write(json.dumps({"sid": sid, "mode": mode, "text": text}) + "\n")

        if mode == "mid_turn_partial_rpc_eof_on_conv_2" and sid == "agy-conv-2":
            append_steps(
                sid,
                [
                    (14, 3, text.encode("utf-8")),
                    (15, 7, b"partial prose before http2 eof"),
                    (17, 3, b"stream reading error: http2: unexpected EOF"),
                ],
            )
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "Updated schema.sql and started editing"},
                    },
                },
            })
            send({
                "jsonrpc": "2.0",
                "id": mid,
                "error": {"code": -32603, "message": "stream reading error: http2: unexpected EOF"},
            })
            continue

        if mode == "banner_eof_on_conv_1" and sid == "agy-conv-1":
            append_steps(
                sid,
                [
                    (14, 3, text.encode("utf-8")),
                    (15, 7, b"aborted planner step"),
                    (17, 3, b"There was a network issue connecting to the server, please try again.\x12>agent executor error: generating and executing: unexpected EOF2"),
                ],
            )
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "There was a network issue connecting to the server, please try again."},
                    },
                },
            })
            send({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}})
            continue

        append_steps(
            sid,
            [
                (14, 3, text.encode("utf-8")),
                (15, 3, f"ok:{sid}".encode("utf-8")),
            ],
        )
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": f"ok:{sid}"}},
            },
        })
        send({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}})
    else:
        if mid is not None:
            send({"jsonrpc": "2.0", "id": mid, "result": {}})
"#;
    fs::write(&fake_agy, script).expect("write fake agy");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&fake_agy).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_agy, perms).expect("chmod");
    }

    let workspace = temp.path().join("repo");
    fs::create_dir_all(&workspace).expect("mkdir repo");
    let workspace_str = workspace.to_string_lossy().to_string();
    let state_dir = temp.path().join("ads-state");
    fs::create_dir_all(&state_dir).expect("mkdir state");

    let agy_cfg = ads_acp::AgyDriverConfig::default()
        .with_binary(fake_agy.to_string_lossy().to_string())
        .with_host_gemini_dir(host_gemini_dir)
        .with_env("FAKE_AGY_CONV_DIR", conv_dir.to_string_lossy().to_string())
        .with_env("FAKE_AGY_LOG", prompt_log.to_string_lossy().to_string())
        .with_env("FAKE_AGY_MODE", mode_file.to_string_lossy().to_string())
        .with_env(
            "FAKE_AGY_NEXT_ID",
            next_id_file.to_string_lossy().to_string(),
        );
    let runner = AcpPromptRunner::new(
        db.clone(),
        AcpPromptRunnerConfig::new(Arc::new(ads_acp::AgyDriver::new(agy_cfg)))
            .with_agent_id("agy")
            .with_upstream_retry_count(3)
            .with_retry_backoff_ms(Some(vec![1, 1, 1]))
            .with_workspace_state_dir(state_dir),
    );

    let history_key = "u-agy-b::s-agy-b::acopilot::gen1";
    let storage_key = build_acp_session_storage_key(
        history_key,
        &workspace_str,
        "agy",
        None,
        ads_state::WEB_ACOPILOT_NAMESPACE,
    );
    let make_turn = |id: i64, cm_id: &str, text: &str| {
        let mut payload = serde_json::Map::new();
        payload.insert("text".to_string(), json!(text));
        LaneTurn {
            kind: LaneTurnKind::UserPrompt,
            key: LaneTurnKey::PromptQueue(id),
            client_message_id: cm_id.to_string(),
            auth_user_id: "u-agy-b".to_string(),
            user_id: 1,
            session_id: "s-agy-b".to_string(),
            chat_session_id: "acopilot".to_string(),
            history_key: history_key.to_string(),
            logical_history_key: history_key.to_string(),
            lane_namespace: ads_state::WEB_ACOPILOT_NAMESPACE.to_string(),
            lane_generation: 1,
            workspace_root: workspace_str.clone(),
            payload,
            history_display_text: None,
            created_at: 1_000 + id * 100,
            started_at: Some(1_000 + id * 100),
        }
    };

    // 1. Establish `agy-conv-1`.
    fs::write(&mode_file, "normal").expect("normal");
    let out1 = runner
        .run_lane_turn(
            make_turn(1, "cm-b-1", "ESTABLISH_AGY_GOAL"),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("turn 1");
    assert!(out1.ok);
    assert_eq!(
        load_acp_session_id(&db, &storage_key)
            .expect("load sid")
            .as_deref(),
        Some("agy-conv-1")
    );

    // 2. First silent `end_turn` network-banner drop -> detected via DB, does NOT replay in-turn,
    //    and preserves `agy-conv-1` for now.
    fs::write(&mode_file, "banner_eof_on_conv_1").expect("banner eof");
    let out2 = runner
        .run_lane_turn(
            make_turn(2, "cm-b-2", "FIRST_BANNER_DROP"),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("turn 2");
    assert!(!out2.ok, "first silent end_turn EOF banner must fail");
    assert_eq!(
        load_acp_session_id(&db, &storage_key)
            .expect("load sid")
            .as_deref(),
        Some("agy-conv-1"),
        "first drop keeps session reusable"
    );

    // 3. Second consecutive silent `end_turn` network-banner drop -> does NOT replay in-turn
    //    (preserving output fence), but discards wedged `agy-conv-1` and clears binding!
    let out3 = runner
        .run_lane_turn(
            make_turn(3, "cm-b-3", "SECOND_BANNER_DROP"),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("turn 3");
    assert!(
        !out3.ok,
        "second streamed banner drop must not replay in-turn"
    );
    assert!(
        out3.error
            .as_deref()
            .is_some_and(|msg| msg.contains("Reset wedged ACP session")),
        "expected reset hint in error message: {:?}",
        out3.error
    );
    assert!(
        load_acp_session_id(&db, &storage_key)
            .expect("load sid")
            .is_none(),
        "wedged session binding must be cleared after second consecutive pre-answer EOF"
    );

    // 4. Next turn automatically opens fresh `agy-conv-2` with Full handoff after user text!
    let out4 = runner
        .run_lane_turn(
            make_turn(4, "cm-b-4", "RECOVER_ON_FRESH_AGY"),
            PromptRunContext::new(Arc::new(|_| {})),
        )
        .await
        .expect("turn 4");
    assert!(
        out4.ok,
        "next turn after reset must recover on fresh session: {:?}",
        out4.error
    );
    assert_eq!(
        load_acp_session_id(&db, &storage_key)
            .expect("load sid")
            .as_deref(),
        Some("agy-conv-2")
    );
    let logged: Vec<serde_json::Value> = fs::read_to_string(&prompt_log)
        .expect("read log")
        .lines()
        .map(|line| serde_json::from_str(line).expect("json"))
        .collect();
    assert_eq!(
        logged.len(),
        4,
        "no duplicate in-turn replay on streamed banners"
    );
    let final_text = logged[3]["text"].as_str().expect("final text");
    assert!(
        final_text.starts_with("RECOVER_ON_FRESH_AGY\n\n")
            && final_text.contains("<ads_context_handoff mode=\"full\" target=\"agy\">")
            && final_text.contains("ESTABLISH_AGY_GOAL"),
        "recovered turn must carry Full handoff after user text: {final_text}"
    );

    // 5. Mid-turn partial prose RPC EOF on `agy-conv-2` (where DB records aborted PLANNER status=7
    //    + ERROR_MESSAGE EOF) must NEVER be mislabeled `preAnswer=true` and must NEVER discard or
    //    clear the persisted `agy-conv-2` binding even across two consecutive occurrences.
    fs::write(&mode_file, "mid_turn_partial_rpc_eof_on_conv_2").expect("mid turn mode");
    for (turn_id, cm_id) in [(5, "cm-b-5"), (6, "cm-b-6")] {
        let out = runner
            .run_lane_turn(
                make_turn(turn_id, cm_id, "MID_TURN_PARTIAL_DROP"),
                PromptRunContext::new(Arc::new(|_| {})),
            )
            .await
            .expect("mid turn run");
        assert!(
            !out.ok,
            "mid-turn partial prose RPC EOF must fail without replay"
        );
        assert!(
            !out.error
                .as_deref()
                .is_some_and(|msg| msg.contains("Reset wedged ACP session")),
            "mid-turn partial prose must never trigger wedged-session reset: {:?}",
            out.error
        );
        assert_eq!(
            load_acp_session_id(&db, &storage_key)
                .expect("load sid")
                .as_deref(),
            Some("agy-conv-2"),
            "mid-turn partial prose drop must preserve persisted session binding"
        );
    }

    runner.shutdown().await;
}
