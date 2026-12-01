use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use ads_contract::native_transcript::NativeTranscriptTurnStatus;
use ads_contract::ws::HistoryEntry;
use ads_state::{
    AppendNativeTurn, AppendSyncEvent, BeginNativeTurn, HistoryStore, NativeTranscriptStore,
    StateDb, StateError, SyncEventStore, UpdateNativeTurn, WorkspaceDb, bump_lane_generation,
    get_lane_generation,
};
use serde_json::json;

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
