use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use ads_contract::native_transcript::NativeTranscriptTurnStatus;
use ads_contract::ws::HistoryEntry;
use ads_state::{
    AppendNativeTurn, AppendSyncEvent, BeginNativeTurn, EnqueuePromptInput, HistoryStore,
    NativeTranscriptStore, NewWebSession, PromptQueueLane, PromptQueueStore, StateDb, StateError,
    SyncEventStore, UpdateNativeTurn, WorkspaceDb, bump_lane_generation, create_session,
    get_lane_generation, get_user_cwd, insert_user, record_login, retry_on_busy,
    retry_on_busy_custom, revoke_session_by_token_hash, set_user_cwd, touch_session,
};
use serde_json::{Map, json};

#[test]
fn opens_a_state_connection_while_another_connection_holds_a_write_lock() {
    let directory = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(directory.path().join("state.db")).expect("state db");
    let writer = db.connect().expect("writer connection");
    writer.execute_batch("BEGIN IMMEDIATE").expect("write lock");

    let started = Instant::now();
    let reader = db.connect().expect("reader connection");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "connection setup must not reacquire WAL mode"
    );
    let mode: String = reader
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("journal mode");
    assert_eq!(mode.to_ascii_lowercase(), "wal");

    writer.execute_batch("ROLLBACK").expect("release lock");
}

#[test]
fn opens_a_workspace_connection_while_another_connection_holds_a_write_lock() {
    let directory = tempfile::tempdir().expect("temp dir");
    let db = WorkspaceDb::open(directory.path().join("workspace.db")).expect("workspace db");
    let writer = db.connect().expect("writer connection");
    writer.execute_batch("BEGIN IMMEDIATE").expect("write lock");

    let started = Instant::now();
    let reader = db.connect().expect("reader connection");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "connection setup must not reacquire WAL mode"
    );
    let mode: String = reader
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("journal mode");
    assert_eq!(mode.to_ascii_lowercase(), "wal");

    writer.execute_batch("ROLLBACK").expect("release lock");
}

#[test]
fn native_transcript_and_sync_events_do_not_hit_busy_snapshot_under_concurrent_writers() {
    let directory = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(directory.path().join("state.db")).expect("state db");
    let transcript_id = "transcript-concurrency-test";
    let writer_id = "writer-concurrency-1";
    let turn_id = "turn-concurrency-1";

    {
        let connection = db.connect().expect("setup connection");
        let store = NativeTranscriptStore::new(&connection, &[]);
        store
            .claim_transcript(transcript_id, writer_id)
            .expect("claim transcript");
        store
            .begin_turn(BeginNativeTurn {
                transcript_id: transcript_id.to_string(),
                turn_id: turn_id.to_string(),
                messages: json!([{ "role": "user", "content": "start" }]),
                entries: json!([{ "kind": "message", "message": { "role": "user", "content": "start" } }]),
                provider: json!({ "provider": "openai", "model": "gpt-5" }),
                writer_id: Some(writer_id.to_string()),
                incremental: true,
            })
            .expect("begin turn");
    }

    let barrier = Arc::new(Barrier::new(4));

    // Thread 1: NativeTranscriptStore hot-path checkpoints (append_turn + save_projection + update_turn)
    // with large JSON payloads that exercise redaction regexes.
    let db_native = db.clone();
    let barrier_native = Arc::clone(&barrier);
    let native_handle = thread::spawn(move || {
        let large_tool_output = json!({
            "stdout": "line of output\n".repeat(400),
            "nested": { "token": "Bearer secret-token-value-1234567890", "items": vec!["data"; 100] }
        })
        .to_string();
        barrier_native.wait();
        for step in 0..40 {
            let connection = db_native.connect().expect("native connection");
            let store = NativeTranscriptStore::new(&connection, &[]);
            let message = json!({
                "role": "tool",
                "toolCallId": format!("call-{step}"),
                "content": large_tool_output,
            });
            store
                .append_turn(AppendNativeTurn {
                    transcript_id: transcript_id.to_string(),
                    turn_id: turn_id.to_string(),
                    writer_id: writer_id.to_string(),
                    status: NativeTranscriptTurnStatus::Running,
                    messages: json!([message]),
                    entries: json!([
                        { "kind": "command", "toolCallId": format!("call-{step}"), "output": large_tool_output },
                        { "kind": "message", "message": message }
                    ]),
                    usage: Some(json!({ "inputTokens": step * 10, "outputTokens": step * 5 })),
                    error_message: None,
                    loop_guard: None,
                })
                .unwrap_or_else(|error| panic!("append_turn failed at step {step}: {error}"));
            if step % 10 == 9 {
                store
                    .save_projection(
                        transcript_id,
                        turn_id,
                        writer_id,
                        &json!([{ "role": "assistant", "content": format!("summary-{step}") }]),
                    )
                    .unwrap_or_else(|error| {
                        panic!("save_projection failed at step {step}: {error}")
                    });
            }
        }
        let connection = db_native.connect().expect("native final connection");
        NativeTranscriptStore::new(&connection, &[])
            .update_turn(UpdateNativeTurn {
                transcript_id: transcript_id.to_string(),
                turn_id: turn_id.to_string(),
                status: NativeTranscriptTurnStatus::Completed,
                messages: json!([{ "role": "assistant", "content": "done" }]),
                entries: json!([{ "kind": "message", "message": { "role": "assistant", "content": "done" } }]),
                usage: None,
                error_message: None,
                writer_id: Some(writer_id.to_string()),
            })
            .expect("finish turn");
    });

    // Thread 2: Continuous coalesced SyncEventStore writes (simulating 250ms delta_snapshot & subagent flushes).
    let db_sync = db.clone();
    let barrier_sync = Arc::clone(&barrier);
    let sync_handle = thread::spawn(move || {
        let store = SyncEventStore::default();
        barrier_sync.wait();
        for rev in 1..=120_i64 {
            let mut connection = db_sync.connect().expect("sync connection");
            store
                .append_coalesced(
                    &mut connection,
                    AppendSyncEvent {
                        namespace: "web-acopilot",
                        lane_key: "user::s::main",
                        event_type: "delta_snapshot",
                        event_id: Some("stream:user::s::main:1:0"),
                        revision: Some(rev),
                        payload: &json!({ "type": "delta_snapshot", "revision": rev, "text": "x".repeat(256) }),
                        ts: Some(1_700_000_000_000 + rev),
                        run_id: None,
                    },
                )
                .unwrap_or_else(|error| panic!("append_coalesced failed at rev {rev}: {error}"));
        }
    });

    // Thread 3: Concurrent HistoryStore + lane generation writes.
    let db_hist = db.clone();
    let barrier_hist = Arc::clone(&barrier);
    let hist_handle = thread::spawn(move || {
        let history = HistoryStore::new("web-acopilot", 200, 64 * 1024);
        barrier_hist.wait();
        for idx in 0..80_i64 {
            let mut connection = db_hist.connect().expect("history connection");
            history
                .add(
                    &connection,
                    "user::s::main",
                    HistoryEntry {
                        role: "status".to_string(),
                        text: format!("event-{idx}"),
                        ts: 1_700_000_000_000 + idx,
                        kind: Some(format!("status:{idx}")),
                    },
                )
                .unwrap_or_else(|error| panic!("history.add failed at {idx}: {error}"));
            if idx % 20 == 0 {
                bump_lane_generation(&mut connection, "web-acopilot", "user::s::main", idx + 1)
                    .expect("bump lane generation");
            } else {
                get_lane_generation(&mut connection, "web-acopilot", "user::s::main", idx + 1)
                    .expect("get lane generation");
            }
        }
    });

    // Thread 4: Concurrent NativeTranscriptStore::list_turns readers.
    let db_reader = db.clone();
    let barrier_reader = Arc::clone(&barrier);
    let reader_handle = thread::spawn(move || {
        barrier_reader.wait();
        for idx in 0..60 {
            let connection = db_reader.connect().expect("reader connection");
            let turns = NativeTranscriptStore::new(&connection, &[])
                .list_turns(transcript_id, Some(writer_id), true)
                .unwrap_or_else(|error| panic!("list_turns failed at {idx}: {error}"));
            assert_eq!(turns.len(), 1);
        }
    });

    native_handle.join().expect("native thread panicked");
    sync_handle.join().expect("sync thread panicked");
    hist_handle.join().expect("history thread panicked");
    reader_handle.join().expect("reader thread panicked");

    let connection = db.connect().expect("verify connection");
    let turns = NativeTranscriptStore::new(&connection, &[])
        .list_turns(transcript_id, Some(writer_id), false)
        .expect("final list_turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, NativeTranscriptTurnStatus::Completed);
}

#[test]
fn list_turns_without_stale_running_turns_does_not_block_on_write_lock() {
    let directory = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(directory.path().join("state.db")).expect("state db");
    let transcript_id = "transcript-readonly-list";
    let writer_id = "writer-1";

    {
        let connection = db.connect().expect("setup connection");
        let store = NativeTranscriptStore::new(&connection, &[]);
        store
            .claim_transcript(transcript_id, writer_id)
            .expect("claim");
        store
            .begin_turn(BeginNativeTurn {
                transcript_id: transcript_id.to_string(),
                turn_id: "turn-1".to_string(),
                messages: json!([{ "role": "user", "content": "hi" }]),
                entries: json!([]),
                provider: json!({ "provider": "openai" }),
                writer_id: Some(writer_id.to_string()),
                incremental: true,
            })
            .expect("begin");
    }

    let writer = db.connect().expect("writer connection");
    writer.execute_batch("BEGIN IMMEDIATE").expect("write lock");

    let started = Instant::now();
    let reader = db.connect().expect("reader connection");
    let turns = NativeTranscriptStore::new(&reader, &[])
        .list_turns(transcript_id, Some(writer_id), true)
        .expect("list_turns should stay read-only when no stale running turns exist");
    assert_eq!(turns.len(), 1);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "list_turns must not wait for the write lock when there are no stale running turns"
    );

    writer.execute_batch("ROLLBACK").expect("release lock");
}

#[test]
fn get_lane_generation_for_existing_lane_does_not_block_on_write_lock() {
    let directory = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(directory.path().join("state.db")).expect("state db");
    {
        let mut connection = db.connect().expect("setup connection");
        let initial = get_lane_generation(&mut connection, "web-acopilot", "lane-1", 100)
            .expect("init lane generation");
        assert_eq!(initial, 1);
    }

    let writer = db.connect().expect("writer connection");
    writer.execute_batch("BEGIN IMMEDIATE").expect("write lock");

    let started = Instant::now();
    let mut reader = db.connect().expect("reader connection");
    let generation = get_lane_generation(&mut reader, "web-acopilot", "lane-1", 200)
        .expect("get_lane_generation should be read-only for existing lanes");
    assert_eq!(generation, 1);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "get_lane_generation must not acquire a write lock when the lane row already exists"
    );

    writer.execute_batch("ROLLBACK").expect("release lock");
}

#[test]
fn state_error_is_busy_matches_sqlite_busy_and_locked_codes() {
    let busy = StateError::Sqlite(rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
        Some("database is locked".to_string()),
    ));
    let busy_snapshot = StateError::Sqlite(rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY_SNAPSHOT),
        Some("database is locked".to_string()),
    ));
    let locked = StateError::Sqlite(rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_LOCKED),
        Some("database table is locked".to_string()),
    ));
    let constraint = StateError::Sqlite(rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
        None,
    ));

    assert!(busy.is_busy());
    assert!(busy_snapshot.is_busy());
    assert!(locked.is_busy());
    assert!(!constraint.is_busy());
    assert!(!StateError::InvalidInput("bad".to_string()).is_busy());
}

#[test]
fn prompt_queue_store_new_and_reads_do_not_block_on_write_lock() {
    let directory = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(directory.path().join("state.db")).expect("state db");
    let writer = db.connect().expect("writer connection");
    writer.execute_batch("BEGIN IMMEDIATE").expect("write lock");

    let started = Instant::now();
    let reader = db.connect().expect("reader connection");
    let store = PromptQueueStore::new(&reader).expect("PromptQueueStore::new must not run DDL");
    assert!(
        store
            .list_recoverable(1_700_000_000_000)
            .expect("list_recoverable")
            .is_empty()
    );
    assert!(
        store
            .get_by_client_message_id("missing")
            .expect("get_by_client_message_id")
            .is_none()
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "PromptQueueStore::new and reads must not block on an active write lock"
    );

    writer.execute_batch("ROLLBACK").expect("release lock");
}

#[test]
fn retry_on_busy_custom_recovers_from_transient_busy_and_short_circuits_non_busy() {
    let attempts = AtomicUsize::new(0);
    let recovered = retry_on_busy_custom(&[1, 2, 5], StateError::is_busy, || {
        let attempt = attempts.fetch_add(1, Ordering::SeqCst);
        if attempt == 0 {
            Err(StateError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                Some("database is locked".to_string()),
            )))
        } else if attempt == 1 {
            Err(StateError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY_SNAPSHOT),
                Some("database is locked".to_string()),
            )))
        } else {
            Ok("ok")
        }
    });
    assert_eq!(recovered.expect("recovered"), ("ok", 2));
    assert_eq!(attempts.load(Ordering::SeqCst), 3);

    let exhausted_attempts = AtomicUsize::new(0);
    let exhausted: Result<((), usize), (StateError, usize)> =
        retry_on_busy_custom(&[1, 1, 1], StateError::is_busy, || {
            exhausted_attempts.fetch_add(1, Ordering::SeqCst);
            Err(StateError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_LOCKED),
                Some("database table is locked".to_string()),
            )))
        });
    let (err, retries) = exhausted.expect_err("should exhaust retries");
    assert!(err.is_busy());
    assert_eq!(retries, 3);
    assert_eq!(exhausted_attempts.load(Ordering::SeqCst), 4);

    let non_busy_attempts = AtomicUsize::new(0);
    let non_busy: Result<((), usize), (StateError, usize)> =
        retry_on_busy_custom(&[10, 20, 30], StateError::is_busy, || {
            non_busy_attempts.fetch_add(1, Ordering::SeqCst);
            Err(StateError::InvalidInput("bad input".to_string()))
        });
    let (err, retries) = non_busy.expect_err("non-busy error should not retry");
    assert!(!err.is_busy());
    assert_eq!(retries, 0);
    assert_eq!(non_busy_attempts.load(Ordering::SeqCst), 1);
}

#[test]
fn concurrent_auth_cwd_and_prompt_queue_writes_recover_without_lock_errors() {
    let directory = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(directory.path().join("state.db")).expect("state db");
    insert_user(&db, "user-1", "admin", "hash-1", 1_700_000_000).expect("seed user");

    let stop_contender = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(4));

    // Thread 1: Auth session & login writes.
    let db_auth = db.clone();
    let barrier_auth = Arc::clone(&barrier);
    let auth_handle = thread::spawn(move || {
        barrier_auth.wait();
        for idx in 0..30_i64 {
            let sid = format!("sess-{idx}");
            let token_hash = format!("tok-{idx}");
            create_session(
                &db_auth,
                NewWebSession {
                    id: &sid,
                    user_id: "user-1",
                    token_hash: &token_hash,
                    created_at: 1_700_000_000 + idx,
                    expires_at: 1_700_003_600 + idx,
                    last_seen_ip: Some("127.0.0.1"),
                    user_agent: Some("stress-test"),
                },
            )
            .unwrap_or_else(|error| panic!("create_session failed at {idx}: {error}"));
            touch_session(
                &db_auth,
                &token_hash,
                1_700_000_100 + idx,
                Some("127.0.0.1"),
                Some("stress-test"),
                None,
            )
            .unwrap_or_else(|error| panic!("touch_session failed at {idx}: {error}"));
            record_login(&db_auth, "user-1", 1_700_000_100 + idx)
                .unwrap_or_else(|error| panic!("record_login failed at {idx}: {error}"));
            revoke_session_by_token_hash(&db_auth, &token_hash, 1_700_000_200 + idx)
                .unwrap_or_else(|error| panic!("revoke_session failed at {idx}: {error}"));
        }
    });

    // Thread 2: CWD persistence writes + reads.
    let db_cwd = db.clone();
    let barrier_cwd = Arc::clone(&barrier);
    let cwd_handle = thread::spawn(move || {
        barrier_cwd.wait();
        for idx in 0..40_i64 {
            let path = format!("/workspace/project-{idx}");
            let updated = set_user_cwd(&db_cwd, "user-1::main", &path)
                .unwrap_or_else(|error| panic!("set_user_cwd failed at {idx}: {error}"));
            assert!(updated);
            let loaded = get_user_cwd(&db_cwd, "user-1::main")
                .unwrap_or_else(|error| panic!("get_user_cwd failed at {idx}: {error}"));
            assert!(loaded.is_some());
        }
    });

    // Thread 3: PromptQueue ownership renewal + enqueues under shared retry_on_busy.
    let db_pq = db.clone();
    let barrier_pq = Arc::clone(&barrier);
    let pq_handle = thread::spawn(move || {
        barrier_pq.wait();
        let lane = PromptQueueLane {
            auth_user_id: "user-1".to_string(),
            session_id: "session-1".to_string(),
            chat_session_id: "acopilot".to_string(),
            history_key: "user-1::session-1::acopilot".to_string(),
            logical_history_key: "user-1::session-1::acopilot".to_string(),
            lane_namespace: "web-acopilot".to_string(),
            lane_generation: 1,
        };
        for idx in 0..30_i64 {
            let now = 1_700_000_000_000 + idx * 100;
            retry_on_busy("test.pq.claim_and_enqueue", || {
                let conn = db_pq.connect()?;
                let store = PromptQueueStore::new(&conn)?;
                let claim = store.claim_ownership("worker-1", 100, now, 30_000, |_| true)?;
                assert!(claim.claimed);
                let mut payload = Map::new();
                payload.insert("text".to_string(), json!(format!("msg-{idx}")));
                store.enqueue(
                    EnqueuePromptInput {
                        client_message_id: format!("cm-stress-{idx}"),
                        lane: lane.clone(),
                        user_id: 1,
                        workspace_root: "/workspace".to_string(),
                        payload,
                        retry_failed: false,
                        retry_original: false,
                        created_at: Some(now),
                        not_before_ms: None,
                    },
                    now,
                )?;
                Ok(())
            })
            .unwrap_or_else(|error| panic!("prompt queue write failed at {idx}: {error}"));
        }
    });

    // Thread 4: Contending SyncEventStore writes and brief IMMEDIATE write locks.
    let db_sync = db.clone();
    let barrier_sync = Arc::clone(&barrier);
    let stop_flag = Arc::clone(&stop_contender);
    let sync_handle = thread::spawn(move || {
        let store = SyncEventStore::default();
        barrier_sync.wait();
        let mut seq = 1_i64;
        while !stop_flag.load(Ordering::Relaxed) && seq <= 120 {
            let mut conn = db_sync.connect().expect("sync conn");
            retry_on_busy("test.sync.append", || {
                store.append_coalesced(
                    &mut conn,
                    AppendSyncEvent {
                        namespace: "web-acopilot",
                        lane_key: "user-1::session-1::acopilot",
                        event_type: "delta_snapshot",
                        event_id: Some("stream:stress"),
                        revision: Some(seq),
                        payload: &json!({ "type": "delta_snapshot", "revision": seq }),
                        ts: Some(1_700_000_000_000 + seq),
                        run_id: None,
                    },
                )
            })
            .unwrap_or_else(|error| panic!("append_coalesced failed at {seq}: {error}"));
            if seq % 15 == 0 {
                let _ = conn.execute_batch("BEGIN IMMEDIATE");
                thread::sleep(Duration::from_millis(10));
                let _ = conn.execute_batch("COMMIT");
            }
            seq += 1;
        }
    });

    auth_handle.join().expect("auth thread");
    cwd_handle.join().expect("cwd thread");
    pq_handle.join().expect("pq thread");
    stop_contender.store(true, Ordering::Relaxed);
    sync_handle.join().expect("sync thread");

    assert_eq!(
        get_user_cwd(&db, "user-1::main").expect("final cwd"),
        Some("/workspace/project-39".to_string())
    );
}
