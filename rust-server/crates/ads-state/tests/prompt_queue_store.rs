use ads_state::{
    CancelPromptInput, EnqueuePromptInput, PromotePromptInput, PromptIdentityDisposition,
    PromptQueueCancelReason, PromptQueueLane, PromptQueuePromoteReason, PromptQueueStatus,
    PromptQueueStore, ReconcilePromptIdentitiesInput, StateDb, hash_prompt_queue_payload,
};
use serde_json::{Map, Value, json};
use tempfile::tempdir;

fn open_store() -> (tempfile::TempDir, StateDb, rusqlite::Connection) {
    let directory = tempdir().expect("temp dir");
    let db = StateDb::open(directory.path().join("state.db")).expect("state db");
    let connection = db.connect().expect("connection");
    (directory, db, connection)
}

fn lane(generation: i64) -> PromptQueueLane {
    PromptQueueLane {
        auth_user_id: "user-1".to_string(),
        session_id: "session-1".to_string(),
        chat_session_id: "main".to_string(),
        history_key: if generation > 1 {
            "user-1::session-1::main:generation:2".to_string()
        } else {
            "user-1::session-1::main".to_string()
        },
        logical_history_key: "user-1::session-1::main".to_string(),
        lane_namespace: "web-actions".to_string(),
        lane_generation: generation,
    }
}

fn payload(value: Value) -> Map<String, Value> {
    value.as_object().expect("object payload").clone()
}

fn prompt_input(id: &str, generation: i64, text: &str, now: i64) -> EnqueuePromptInput {
    EnqueuePromptInput {
        client_message_id: id.to_string(),
        lane: lane(generation),
        user_id: 42,
        workspace_root: "/work/ads".to_string(),
        payload: payload(json!({ "text": text, "images": [] })),
        retry_failed: false,
        retry_original: false,
        created_at: Some(now),
        not_before_ms: None,
    }
}

#[test]
fn hashes_canonical_payloads_like_typescript() {
    assert_eq!(
        hash_prompt_queue_payload(&payload(json!({
            "z": 1,
            "a": { "b": 2, "c": [3, { "d": 4 }] },
            "replay_incomplete": true
        }))),
        "faa2fca02ad5e90c68e4eeaf7e53fc26b6d70fa8b21890b30c5592322513f4fd"
    );
    assert_eq!(
        hash_prompt_queue_payload(&payload(json!({
            "text": "你好 \"x\"\n",
            "n": 1.5,
            "ok": true,
            "nil": null
        }))),
        "2c9f59b83c81fcefec4417bfc7f2382f2f76ecbca7beef16500959c6e267d6bd"
    );
}

#[test]
fn enqueue_is_idempotent_and_preserves_fifo_positions() {
    let (_directory, _db, connection) = open_store();
    let store = PromptQueueStore::new(&connection).expect("store");

    let first = store
        .enqueue(prompt_input("cm-1", 1, "first", 100), 100)
        .expect("first prompt");
    assert!(!first.duplicate);
    assert_eq!(first.entry.status, PromptQueueStatus::Queued);
    assert_eq!(first.entry.created_at, 100);
    assert_eq!(first.entry.updated_at, 100);

    let duplicate = store
        .enqueue(prompt_input("cm-1", 1, "first", 200), 200)
        .expect("duplicate prompt");
    assert!(duplicate.duplicate);
    assert_eq!(duplicate.entry.created_at, 100);
    assert_eq!(duplicate.entry.updated_at, 100);

    let changed = store
        .enqueue(prompt_input("cm-1", 1, "changed", 300), 300)
        .expect_err("payload change must be rejected");
    assert!(
        changed.to_string().contains("different prompt payload"),
        "unexpected error: {changed}"
    );

    store
        .enqueue(prompt_input("cm-2", 1, "second", 110), 110)
        .expect("second prompt");
    let entries = store.list_lane(&lane(1)).expect("lane entries");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].client_message_id, "cm-1");
    assert_eq!(entries[0].position, 1);
    assert_eq!(entries[1].client_message_id, "cm-2");
    assert_eq!(entries[1].position, 2);

    let logical = store.list_logical_lane(&lane(1)).expect("logical entries");
    assert_eq!(logical.len(), 2);
}

#[test]
fn cancellation_and_reconciliation_match_typescript_dispositions() {
    let (_directory, _db, connection) = open_store();
    let store = PromptQueueStore::new(&connection).expect("store");

    store
        .enqueue(prompt_input("cm-cancel", 1, "cancel me", 100), 100)
        .expect("queued prompt");
    let cancelled = store
        .cancel(
            CancelPromptInput {
                client_message_id: "cm-cancel".to_string(),
                lane: lane(1),
                user_id: 42,
            },
            120,
        )
        .expect("cancel");
    assert!(cancelled.cancelled);
    assert_eq!(cancelled.reason, PromptQueueCancelReason::Cancelled);
    assert_eq!(
        cancelled.entry.expect("cancelled entry").status,
        PromptQueueStatus::Queued
    );
    assert!(
        store
            .get_by_client_message_id("cm-cancel")
            .expect("get cancelled")
            .is_none()
    );

    let repeated = store
        .cancel(
            CancelPromptInput {
                client_message_id: "cm-cancel".to_string(),
                lane: lane(1),
                user_id: 42,
            },
            130,
        )
        .expect("repeat cancel");
    assert!(!repeated.cancelled);
    assert_eq!(repeated.reason, PromptQueueCancelReason::AlreadyCancelled);

    store
        .enqueue(prompt_input("cm-run", 1, "run", 200), 200)
        .expect("queued prompt");
    let claim = store
        .claim_ownership("owner-1", 10, 200, 60_000, |_| true)
        .expect("claim");
    assert!(claim.claimed);
    let running = store
        .get_by_client_message_id("cm-run")
        .expect("get queued")
        .expect("queued entry");
    assert!(
        store
            .mark_running(running.id, "owner-1", 210, 60_000)
            .expect("mark running")
    );
    let not_queued = store
        .cancel(
            CancelPromptInput {
                client_message_id: "cm-run".to_string(),
                lane: lane(1),
                user_id: 42,
            },
            220,
        )
        .expect("cancel running");
    assert!(!not_queued.cancelled);
    assert_eq!(not_queued.reason, PromptQueueCancelReason::NotQueued);

    let before_failure = store
        .reconcile(ReconcilePromptIdentitiesInput {
            lane: lane(1),
            user_id: 42,
            client_message_ids: vec!["cm-run".to_string(), "missing".to_string()],
        })
        .expect("reconcile running");
    assert_eq!(
        before_failure[0].disposition,
        PromptIdentityDisposition::Consumed
    );
    assert_eq!(before_failure[0].retryable, None);
    assert_eq!(
        before_failure[1].disposition,
        PromptIdentityDisposition::Unknown
    );

    assert!(
        store
            .mark_failed(running.id, "boom", "owner-1", 230)
            .expect("mark failed")
    );
    let after_failure = store
        .reconcile(ReconcilePromptIdentitiesInput {
            lane: lane(1),
            user_id: 42,
            client_message_ids: vec!["cm-run".to_string()],
        })
        .expect("reconcile failed");
    assert_eq!(
        after_failure[0].disposition,
        PromptIdentityDisposition::Consumed
    );
    assert_eq!(after_failure[0].retryable, Some(true));

    store
        .enqueue(prompt_input("cm-old", 2, "old", 300), 300)
        .expect("old generation prompt");
    let old = store
        .reconcile(ReconcilePromptIdentitiesInput {
            lane: lane(1),
            user_id: 42,
            client_message_ids: vec!["cm-old".to_string(), "cm-cancel".to_string()],
        })
        .expect("reconcile old generation");
    assert_eq!(old[0].disposition, PromptIdentityDisposition::Obsolete);
    assert_eq!(old[1].disposition, PromptIdentityDisposition::Cancelled);
}

#[test]
fn retries_requeue_failed_attempts_without_replaying_completed_rows() {
    let (_directory, _db, connection) = open_store();
    let store = PromptQueueStore::new(&connection).expect("store");
    store
        .enqueue(prompt_input("cm-retry", 1, "retry", 100), 100)
        .expect("queued prompt");
    store
        .claim_ownership("owner-1", 10, 100, 60_000, |_| true)
        .expect("claim");

    let queued = store
        .get_by_client_message_id("cm-retry")
        .expect("get")
        .expect("entry");
    store
        .mark_running(queued.id, "owner-1", 110, 60_000)
        .expect("running");
    store
        .mark_failed(queued.id, "temporary", "owner-1", 120)
        .expect("failed");

    let mut retry = prompt_input("cm-retry", 1, "retry", 130);
    retry.retry_failed = true;
    let retried = store.enqueue(retry, 130).expect("retry failed prompt");
    assert!(!retried.duplicate);
    assert_eq!(retried.entry.status, PromptQueueStatus::Queued);
    assert_eq!(retried.entry.attempts, 0);
    assert_eq!(retried.entry.last_error, None);

    let mut original = prompt_input("cm-retry", 1, "retry", 140);
    original.retry_original = true;
    let rejected = store
        .enqueue(original, 140)
        .expect_err("identity-only retry requires retry_failed");
    assert!(
        rejected.to_string().contains("explicit replay request"),
        "unexpected error: {rejected}"
    );

    store
        .claim_ownership("owner-1", 10, 140, 60_000, |_| true)
        .expect("reclaim");
    let requeued = store
        .get_by_client_message_id("cm-retry")
        .expect("get requeued")
        .expect("requeued entry");
    store
        .mark_running(requeued.id, "owner-1", 150, 60_000)
        .expect("running again");
    store
        .mark_completed(requeued.id, "owner-1", 160)
        .expect("completed");
    let completed = store
        .get_by_client_message_id("cm-retry")
        .expect("get completed")
        .expect("completed entry");
    assert_eq!(completed.status, PromptQueueStatus::Completed);
    assert!(completed.payload.is_empty());

    let mut replay_completed = prompt_input("cm-retry", 1, "retry", 170);
    replay_completed.retry_failed = true;
    replay_completed.retry_original = true;
    let duplicate = store
        .enqueue(replay_completed, 170)
        .expect("completed identity stays terminal");
    assert!(duplicate.duplicate);
    assert_eq!(duplicate.entry.status, PromptQueueStatus::Completed);
}

#[test]
fn explicit_original_retry_refreshes_controls_without_replacing_immutable_payload() {
    let (_directory, _db, connection) = open_store();
    let store = PromptQueueStore::new(&connection).expect("store");

    let mut initial = prompt_input("cm-controls", 1, "original prompt", 100);
    initial.payload = payload(json!({
        "text": "original prompt",
        "images": [{ "id": "attachment-1", "url": "/image.png" }],
        "agentId": "codex",
        "model": "model-a",
        "model_reasoning_effort": "low",
        "immutable": { "source": "original" }
    }));
    let original = store.enqueue(initial, 100).expect("original prompt");
    let original_hash = original.entry.payload_hash.clone();
    store
        .claim_ownership("owner-1", 10, 100, 60_000, |_| true)
        .expect("claim");
    let queued = store
        .get_by_client_message_id("cm-controls")
        .expect("get original")
        .expect("original entry");
    store
        .mark_running(queued.id, "owner-1", 110, 60_000)
        .expect("running");
    store
        .mark_failed(queued.id, "temporary", "owner-1", 120)
        .expect("failed");

    let mut retry = prompt_input("cm-controls", 1, "tampered prompt", 130);
    retry.payload = payload(json!({
        "text": "tampered prompt",
        "images": [{ "id": "tampered", "url": "/tampered.png" }],
        "agentId": "agy",
        "model": "model-b",
        "model_reasoning_effort": "xhigh",
        "replay_incomplete": true,
        "retry_original": true,
        "immutable": { "source": "tampered" }
    }));
    retry.retry_failed = true;
    retry.retry_original = true;
    let retried = store.enqueue(retry, 130).expect("retry original prompt");
    assert!(!retried.duplicate);
    assert_eq!(retried.entry.status, PromptQueueStatus::Queued);
    assert_eq!(retried.entry.payload["text"], "original prompt");
    assert_eq!(
        retried.entry.payload["images"],
        json!([{ "id": "attachment-1", "url": "/image.png" }])
    );
    assert_eq!(retried.entry.payload["agentId"], "agy");
    assert_eq!(
        retried.entry.payload["immutable"],
        json!({ "source": "original" })
    );
    assert_eq!(retried.entry.payload["model"], "model-b");
    assert_eq!(retried.entry.payload["modelReasoningEffort"], "xhigh");
    assert!(
        retried
            .entry
            .payload
            .get("model_reasoning_effort")
            .is_none()
    );
    assert_eq!(
        retried.entry.payload_hash,
        hash_prompt_queue_payload(&retried.entry.payload)
    );
    assert_ne!(retried.entry.payload_hash, original_hash);

    store
        .claim_ownership("owner-1", 10, 140, 60_000, |_| true)
        .expect("reclaim");
    let requeued = store
        .get_by_client_message_id("cm-controls")
        .expect("get retried")
        .expect("retried entry");
    store
        .mark_running(requeued.id, "owner-1", 150, 60_000)
        .expect("running again");
    store
        .mark_failed(requeued.id, "temporary again", "owner-1", 160)
        .expect("failed again");

    // Switching agentId on retry without an explicit model clears the stale previous-runtime model.
    let mut switched_auto_retry = prompt_input("cm-controls", 1, "another tampered prompt", 170);
    switched_auto_retry.payload = payload(json!({
        "text": "another tampered prompt",
        "agentId": "native",
        "model": "auto",
        "modelReasoningEffort": "high",
        "model_reasoning_effort": "stale-effort"
    }));
    switched_auto_retry.retry_failed = true;
    switched_auto_retry.retry_original = true;
    let retried_again = store
        .enqueue(switched_auto_retry, 170)
        .expect("retry switching agentId with auto model");
    assert_eq!(retried_again.entry.payload["agentId"], "native");
    assert!(
        retried_again.entry.payload.get("model").is_none(),
        "switching agentId without explicit model must drop stale model: {:?}",
        retried_again.entry.payload
    );
    assert_eq!(retried_again.entry.payload["modelReasoningEffort"], "high");
    assert!(
        retried_again
            .entry
            .payload
            .get("model_reasoning_effort")
            .is_none()
    );

    store
        .claim_ownership("owner-1", 10, 180, 60_000, |_| true)
        .expect("reclaim again");
    let requeued_again = store
        .get_by_client_message_id("cm-controls")
        .expect("get retried again")
        .expect("retried entry again");
    store
        .mark_running(requeued_again.id, "owner-1", 190, 60_000)
        .expect("running third attempt");
    store
        .mark_failed(requeued_again.id, "temporary third time", "owner-1", 200)
        .expect("failed third time");

    // Omitting agentId preserves the last runtime and updates model + effort normally.
    let mut same_runtime_retry = prompt_input("cm-controls", 1, "same runtime retry", 205);
    same_runtime_retry.payload = payload(json!({
        "text": "same runtime retry",
        "model": "model-c",
        "modelReasoningEffort": "medium"
    }));
    same_runtime_retry.retry_failed = true;
    same_runtime_retry.retry_original = true;
    let retried_same_runtime = store
        .enqueue(same_runtime_retry, 205)
        .expect("retry preserving agentId");
    assert_eq!(retried_same_runtime.entry.payload["agentId"], "native");
    assert_eq!(retried_same_runtime.entry.payload["model"], "model-c");
    assert_eq!(
        retried_same_runtime.entry.payload["modelReasoningEffort"],
        "medium"
    );

    store
        .claim_ownership("owner-1", 10, 206, 60_000, |_| true)
        .expect("reclaim before invalid");
    let requeued_same = store
        .get_by_client_message_id("cm-controls")
        .expect("get retried same")
        .expect("retried same entry");
    store
        .mark_running(requeued_same.id, "owner-1", 207, 60_000)
        .expect("running fourth attempt");
    store
        .mark_failed(requeued_same.id, "temporary fourth time", "owner-1", 208)
        .expect("failed fourth time");

    let mut invalid_retry = prompt_input("cm-controls", 1, "invalid controls", 210);
    invalid_retry.payload = payload(json!({
        "text": "invalid controls",
        "model": 42,
        "modelReasoningEffort": "   ",
        "model_reasoning_effort": " low "
    }));
    invalid_retry.retry_failed = true;
    invalid_retry.retry_original = true;
    let retried_invalid = store
        .enqueue(invalid_retry, 210)
        .expect("ignore invalid retry controls");
    assert_eq!(retried_invalid.entry.payload["model"], "model-c");
    assert_eq!(retried_invalid.entry.payload["modelReasoningEffort"], "low");
    assert!(
        retried_invalid
            .entry
            .payload
            .get("model_reasoning_effort")
            .is_none()
    );
}

#[test]
fn explicit_original_retry_ignores_case_insensitive_auto_model_placeholders() {
    let (_directory, _db, connection) = open_store();
    let store = PromptQueueStore::new(&connection).expect("store");

    for (index, retry_model) in ["auto", "AUTO"].into_iter().enumerate() {
        let client_message_id = format!("cm-auto-{index}");
        let mut initial = prompt_input(&client_message_id, 1, "original prompt", 100);
        initial.payload = payload(json!({
            "text": "original prompt",
            "model": "original-model",
            "modelReasoningEffort": "low"
        }));
        let original = store.enqueue(initial, 100).expect("original prompt");
        store
            .claim_ownership("owner-1", 10, 100, 60_000, |_| true)
            .expect("claim");
        let queued = store
            .get_by_client_message_id(&client_message_id)
            .expect("get original")
            .expect("original entry");
        store
            .mark_running(queued.id, "owner-1", 110, 60_000)
            .expect("running");
        store
            .mark_failed(queued.id, "temporary", "owner-1", 120)
            .expect("failed");

        let mut retry = prompt_input(&client_message_id, 1, "tampered prompt", 130);
        retry.payload = payload(json!({
            "text": "tampered prompt",
            "model": retry_model,
            "replay_incomplete": true,
            "retry_original": true
        }));
        retry.retry_failed = true;
        retry.retry_original = true;
        let retried = store.enqueue(retry, 130).expect("retry original prompt");

        assert!(!retried.duplicate);
        assert_eq!(retried.entry.payload["model"], "original-model");
        assert_eq!(retried.entry.payload["modelReasoningEffort"], "low");
        assert_eq!(retried.entry.payload_hash, original.entry.payload_hash);
    }
}

#[test]
fn ownership_leases_and_interrupted_rows_are_fenced_by_owner() {
    let (_directory, _db, connection) = open_store();
    let store = PromptQueueStore::new(&connection).expect("store");

    let first = store
        .claim_ownership("owner-1", 10, 1_000, 60_000, |_| true)
        .expect("first claim");
    assert!(first.claimed);
    assert_eq!(first.previous_owner_id, None);

    let blocked = store
        .claim_ownership("owner-2", 20, 1_100, 60_000, |_| true)
        .expect("blocked claim");
    assert!(!blocked.claimed);
    assert_eq!(blocked.previous_owner_id.as_deref(), Some("owner-1"));

    let taken_over = store
        .claim_ownership("owner-2", 20, 70_000, 60_000, |_| true)
        .expect("expired takeover");
    assert!(taken_over.claimed);
    assert_eq!(taken_over.previous_owner_id.as_deref(), Some("owner-1"));
    assert!(
        !store
            .is_ownership_current("owner-1", 70_000)
            .expect("stale owner check")
    );
    assert!(
        store
            .is_ownership_current("owner-2", 70_000)
            .expect("current owner check")
    );

    store
        .enqueue(
            prompt_input("cm-interrupted", 1, "interrupted", 70_100),
            70_100,
        )
        .expect("queued prompt");
    let queued = store
        .get_by_client_message_id("cm-interrupted")
        .expect("get")
        .expect("entry");
    store
        .mark_running(queued.id, "owner-2", 70_200, 60_000)
        .expect("running");
    let interrupted = store
        .list_interrupted(Some("owner-2"), 70_300)
        .expect("interrupted rows");
    assert_eq!(interrupted.len(), 1);
    assert_eq!(interrupted[0].client_message_id, "cm-interrupted");

    assert!(
        !store
            .complete_interrupted(queued.id, "owner-1", Some("owner-2"), 70_400)
            .expect("stale owner cannot complete")
    );
    assert!(
        store
            .fail_interrupted(queued.id, "owner-2", Some("owner-2"), "interrupted", 70_500)
            .expect("current owner fails interrupted")
    );
    let failed = store
        .get_by_client_message_id("cm-interrupted")
        .expect("get failed")
        .expect("failed entry");
    assert_eq!(failed.status, PromptQueueStatus::Failed);
    assert_eq!(failed.last_error.as_deref(), Some("interrupted"));

    assert!(
        store
            .release_ownership("owner-2")
            .expect("release ownership")
    );
    assert!(
        !store
            .is_ownership_current("owner-2", 70_600)
            .expect("released owner")
    );
}

#[test]
fn promote_moves_queued_entry_to_front_while_preserving_running_and_remaining_order() {
    let (_directory, _db, connection) = open_store();
    let store = PromptQueueStore::new(&connection).expect("store");
    let lane = lane(1);

    let first = store
        .enqueue(prompt_input("cm-1", 1, "first", 100), 100)
        .expect("first")
        .entry;
    store
        .enqueue(prompt_input("cm-2", 1, "second", 101), 101)
        .expect("second");
    store
        .enqueue(prompt_input("cm-3", 1, "third", 102), 102)
        .expect("third");
    store
        .enqueue(prompt_input("cm-4", 1, "fourth", 103), 103)
        .expect("fourth");

    store
        .claim_ownership("owner-1", 10, 105, 60_000, |_| true)
        .expect("claim");
    assert!(
        store
            .mark_running(first.id, "owner-1", 110, 60_000)
            .expect("running")
    );

    // Promoting with a mismatched user scope must fail cleanly.
    assert!(
        store
            .promote(
                PromotePromptInput {
                    client_message_id: "cm-1".to_string(),
                    lane: lane.clone(),
                    user_id: 7,
                },
                114,
            )
            .is_err()
    );

    // Promoting the currently running entry returns AlreadyRunning.
    let running_res = store
        .promote(
            PromotePromptInput {
                client_message_id: "cm-1".to_string(),
                lane: lane.clone(),
                user_id: 42,
            },
            115,
        )
        .expect("promote running");
    assert!(!running_res.promoted);
    assert_eq!(running_res.reason, PromptQueuePromoteReason::AlreadyRunning);

    // Promoting cm-4 places it ahead of cm-2 and cm-3, while cm-1 stays running first.
    let promoted = store
        .promote(
            PromotePromptInput {
                client_message_id: "cm-4".to_string(),
                lane: lane.clone(),
                user_id: 42,
            },
            120,
        )
        .expect("promote cm-4");
    assert!(promoted.promoted);
    assert_eq!(promoted.reason, PromptQueuePromoteReason::Promoted);

    let recoverable: Vec<String> = store
        .list_recoverable(200)
        .expect("recoverable")
        .into_iter()
        .map(|entry| entry.client_message_id)
        .collect();
    assert_eq!(recoverable, vec!["cm-4", "cm-2", "cm-3"]);

    let lane_entries: Vec<(String, i64)> = store
        .list_lane(&lane)
        .expect("lane list")
        .into_iter()
        .map(|entry| (entry.client_message_id, entry.position))
        .collect();
    assert_eq!(
        lane_entries,
        vec![
            ("cm-1".to_string(), 1),
            ("cm-4".to_string(), 2),
            ("cm-2".to_string(), 3),
            ("cm-3".to_string(), 4),
        ]
    );

    // Promoting a missing id returns NotQueued.
    let missing = store
        .promote(
            PromotePromptInput {
                client_message_id: "cm-missing".to_string(),
                lane: lane.clone(),
                user_id: 42,
            },
            125,
        )
        .expect("promote missing");
    assert!(!missing.promoted);
    assert_eq!(missing.reason, PromptQueuePromoteReason::NotQueued);
}

#[test]
fn migrates_legacy_prompt_queue_without_not_before_ms_column() {
    let (directory, _db, connection) = open_store();
    connection
        .execute_batch(
            "DROP INDEX IF EXISTS idx_prompt_queue_due;
             DROP TABLE IF EXISTS prompt_queue;
             CREATE TABLE prompt_queue (
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               client_message_id TEXT NOT NULL UNIQUE,
               auth_user_id TEXT NOT NULL,
               user_id INTEGER NOT NULL,
               session_id TEXT NOT NULL,
               chat_session_id TEXT NOT NULL,
               history_key TEXT NOT NULL,
               logical_history_key TEXT NOT NULL,
               lane_namespace TEXT NOT NULL,
               lane_generation INTEGER NOT NULL CHECK(lane_generation >= 1),
               workspace_root TEXT NOT NULL,
               payload_json TEXT NOT NULL,
               payload_hash TEXT NOT NULL,
               status TEXT NOT NULL CHECK(status IN ('queued', 'running', 'completed', 'failed')),
               priority INTEGER NOT NULL DEFAULT 0,
               attempts INTEGER NOT NULL DEFAULT 0 CHECK(attempts >= 0),
               last_error TEXT,
               created_at INTEGER NOT NULL,
               updated_at INTEGER NOT NULL,
               started_at INTEGER,
               completed_at INTEGER,
               lease_owner TEXT,
               lease_expires_at INTEGER
             );
             INSERT INTO prompt_queue (
               client_message_id, auth_user_id, user_id, session_id, chat_session_id,
               history_key, logical_history_key, lane_namespace, lane_generation,
               workspace_root, payload_json, payload_hash, status, created_at, updated_at
             ) VALUES (
               'legacy-1', 'user-1', 42, 'session-1', 'main',
               'user-1::session-1::main', 'user-1::session-1::main', 'web-actions', 1,
               '/work/ads', '{\"text\":\"legacy\"}', 'hash-legacy', 'queued', 100, 100
             );",
        )
        .expect("legacy table setup");

    drop(connection);
    let reopened = StateDb::open(directory.path().join("state.db")).expect("reopen migrated db");
    let connection = reopened.connect().expect("reopened connection");
    let store = PromptQueueStore::new(&connection).expect("migrated store");
    let has_column: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('prompt_queue') WHERE name = 'not_before_ms'",
            [],
            |row| row.get(0),
        )
        .expect("column check");
    assert_eq!(has_column, 1);

    let has_index: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_prompt_queue_due'",
            [],
            |row| row.get(0),
        )
        .expect("index check");
    assert_eq!(has_index, 1);

    let recoverable = store.list_recoverable(150).expect("recoverable");
    assert_eq!(recoverable.len(), 1);
    assert_eq!(recoverable[0].client_message_id, "legacy-1");
    assert_eq!(recoverable[0].not_before_ms, None);
}

#[test]
fn delayed_entries_gate_recoverability_mark_running_promote_and_quota_cancel() {
    let (_directory, _db, connection) = open_store();
    let store = PromptQueueStore::new(&connection).expect("store");
    let lane_1 = lane(1);

    store
        .enqueue(prompt_input("cm-now", 1, "immediate", 100), 100)
        .expect("immediate");

    let mut quota_1_input = prompt_input("quota-1", 1, "resume 1", 101);
    quota_1_input.payload = payload(json!({
        "text": "resume 1",
        "resumeOrigin": "quota_reset",
        "resumeAttempt": 1
    }));
    quota_1_input.not_before_ms = Some(1_000);
    let quota_1 = store.enqueue(quota_1_input, 101).expect("quota-1").entry;
    assert_eq!(quota_1.not_before_ms, Some(1_000));

    let mut delayed_ordinary = prompt_input("cm-later", 1, "later", 102);
    delayed_ordinary.not_before_ms = Some(2_000);
    store.enqueue(delayed_ordinary, 102).expect("cm-later");

    let mut quota_2_input = prompt_input("quota-2", 2, "resume 2", 103);
    quota_2_input.payload = payload(json!({
        "text": "resume 2",
        "resumeOrigin": "quota_reset",
        "resumeAttempt": 2
    }));
    quota_2_input.not_before_ms = Some(3_000);
    store.enqueue(quota_2_input, 103).expect("quota-2");

    store
        .claim_ownership("owner-1", 10, 500, 60_000, |_| true)
        .expect("claim");

    let due_at_500: Vec<String> = store
        .list_recoverable(500)
        .expect("due at 500")
        .into_iter()
        .map(|entry| entry.client_message_id)
        .collect();
    assert_eq!(due_at_500, vec!["cm-now"]);
    assert_eq!(
        store.next_delayed_wakeup_ms(500).expect("wakeup"),
        Some(1_000)
    );
    assert!(
        !store
            .mark_running(quota_1.id, "owner-1", 500, 60_000)
            .expect("mark running future"),
        "future delayed entry must not transition to running before not_before_ms"
    );

    let due_at_1000: Vec<String> = store
        .list_recoverable(1_000)
        .expect("due at 1000")
        .into_iter()
        .map(|entry| entry.client_message_id)
        .collect();
    assert_eq!(due_at_1000, vec!["cm-now", "quota-1"]);
    assert_eq!(
        store.next_delayed_wakeup_ms(1_000).expect("wakeup at 1000"),
        Some(2_000)
    );

    let promoted = store
        .promote(
            PromotePromptInput {
                client_message_id: "quota-1".to_string(),
                lane: lane_1.clone(),
                user_id: 42,
            },
            600,
        )
        .expect("promote quota-1");
    assert!(promoted.promoted);
    let promoted_entry = promoted.entry.expect("promoted entry");
    assert_eq!(promoted_entry.not_before_ms, None);
    assert_eq!(
        promoted_entry.payload.get("manualPromote"),
        Some(&Value::Bool(true))
    );
    assert_eq!(
        promoted_entry.payload_hash,
        hash_prompt_queue_payload(&promoted_entry.payload)
    );
    let due_after_promote: Vec<String> = store
        .list_recoverable(600)
        .expect("due after promote")
        .into_iter()
        .map(|entry| entry.client_message_id)
        .collect();
    assert_eq!(due_after_promote, vec!["quota-1", "cm-now"]);

    let cancelled = store
        .cancel_pending_quota_resumes_for_lane(&lane_1, 42, 650)
        .expect("cancel pending quota resumes");
    assert_eq!(
        cancelled,
        vec!["quota-1".to_string(), "quota-2".to_string()]
    );
    assert!(
        store
            .get_by_client_message_id("quota-1")
            .expect("quota-1 gone")
            .is_none()
    );
    assert!(
        store
            .get_by_client_message_id("quota-2")
            .expect("quota-2 gone")
            .is_none()
    );
    assert!(
        store
            .get_by_client_message_id("cm-now")
            .expect("cm-now kept")
            .is_some()
    );
    assert!(
        store
            .get_by_client_message_id("cm-later")
            .expect("cm-later kept")
            .is_some()
    );
}

#[test]
fn cancel_pending_quota_resumes_for_chat_sessions_preserves_acopilot_and_non_quota_rows() {
    let (_directory, _db, connection) = open_store();
    let store = PromptQueueStore::new(&connection).expect("store");

    let lane_for = |chat_session_id: &str, lane_namespace: &str| PromptQueueLane {
        auth_user_id: "user-1".to_string(),
        session_id: "session-1".to_string(),
        chat_session_id: chat_session_id.to_string(),
        history_key: format!("user-1::session-1::{chat_session_id}"),
        logical_history_key: format!("user-1::session-1::{chat_session_id}"),
        lane_namespace: lane_namespace.to_string(),
        lane_generation: 1,
    };

    let enqueue_row = |id: &str,
                       chat_session_id: &str,
                       lane_namespace: &str,
                       user_id: i64,
                       is_quota: bool,
                       created_at: i64| {
        let input = EnqueuePromptInput {
            client_message_id: id.to_string(),
            lane: lane_for(chat_session_id, lane_namespace),
            user_id,
            workspace_root: "/work/ads".to_string(),
            payload: if is_quota {
                payload(json!({
                    "text": format!("resume {id}"),
                    "resumeOrigin": "quota_reset",
                    "resumeAttempt": 1
                }))
            } else {
                payload(json!({ "text": format!("prompt {id}"), "images": [] }))
            },
            retry_failed: false,
            retry_original: false,
            created_at: Some(created_at),
            not_before_ms: if is_quota { Some(10_000) } else { None },
        };
        store.enqueue(input, created_at).expect("enqueue row")
    };

    enqueue_row("quota-main", "main", "web-actions", 101, true, 100);
    enqueue_row("normal-main", "main", "web-actions", 101, false, 101);
    enqueue_row("quota-chat-2", "chat-2", "web-actions", 102, true, 102);
    enqueue_row("quota-acopilot", "acopilot", "web-acopilot", 201, true, 103);
    enqueue_row(
        "quota-subagent",
        "subagent:child-1",
        "web-actions",
        301,
        true,
        104,
    );

    let empty = store
        .cancel_pending_quota_resumes_for_chat_sessions("user-1", "session-1", &[], 500)
        .expect("empty target list");
    assert!(empty.is_empty());

    let shared_targets = vec!["main".to_string(), "chat-2".to_string()];
    let cancelled = store
        .cancel_pending_quota_resumes_for_chat_sessions("user-1", "session-1", &shared_targets, 600)
        .expect("cancel shared chat sessions");
    assert_eq!(
        cancelled,
        vec!["quota-main".to_string(), "quota-chat-2".to_string()]
    );

    assert!(
        store
            .get_by_client_message_id("quota-main")
            .expect("lookup")
            .is_none()
    );
    assert!(
        store
            .get_by_client_message_id("quota-chat-2")
            .expect("lookup")
            .is_none()
    );
    assert!(
        store
            .get_by_client_message_id("normal-main")
            .expect("lookup")
            .is_some(),
        "ordinary user prompt on shared lane must not be cancelled"
    );
    assert!(
        store
            .get_by_client_message_id("quota-acopilot")
            .expect("lookup")
            .is_some(),
        "independent acopilot quota auto-resume must survive shared main-chat reset"
    );
    assert!(
        store
            .get_by_client_message_id("quota-subagent")
            .expect("lookup")
            .is_some(),
        "subagent lane outside target chat_session_ids must not be cancelled"
    );
}
