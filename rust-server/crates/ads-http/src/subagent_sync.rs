use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ads_acp::{
    AgyChildEvent, AgyTranscriptSyncResult, discover_agy_child_transcript, sync_agy_transcript,
};
use ads_contract::time::now_unix_millis;
use ads_runtime::{LaneTurn, LaneTurnKey, LaneTurnKind};
use ads_state::{
    SUBAGENT_TRANSCRIPT_ACP_BRIDGED, StateDb, SubagentSessionRecord, UpsertSubagentSession,
    advance_subagent_ingested_steps, get_subagent_session, list_subagent_sessions_for_parent,
    upsert_subagent_session,
};
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::ws::{
    WebSocketHub, emit_subagent_child_event_direct, emit_subagent_parent_snapshot,
};

const POLL_INTERVAL: Duration = Duration::from_millis(500);
const MAX_WATCH_LIFETIME: Duration = Duration::from_secs(60 * 60);
const DISCOVERY_GRACE_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug, Clone)]
pub(crate) struct AgyWatcherTarget {
    pub auth_user_id: String,
    pub session_id: String,
    pub child_session_id: String,
    pub child_history_key: String,
    pub parent_upstream_session_id: Option<String>,
    pub explicit_data_dirs: Vec<PathBuf>,
}

#[derive(Debug, Default)]
pub(crate) struct SubagentSyncRegistry {
    watchers: Mutex<HashMap<String, watch::Sender<bool>>>,
    sync_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl SubagentSyncRegistry {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn lock_for(&self, child_history_key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .sync_locks
            .lock()
            .expect("subagent sync locks mutex");
        Arc::clone(
            locks
                .entry(child_history_key.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn prune_lock_if_uncontended(&self, child_history_key: &str) {
        let mut locks = self
            .sync_locks
            .lock()
            .expect("subagent sync locks mutex");
        if let Some(lock) = locks.get(child_history_key)
            && Arc::strong_count(lock) == 1
        {
            locks.remove(child_history_key);
        }
    }

    pub(crate) fn cancel_for_keys(&self, child_history_keys: &[String]) {
        if child_history_keys.is_empty() {
            return;
        }
        let mut watchers = self
            .watchers
            .lock()
            .expect("subagent sync watchers mutex");
        for key in child_history_keys {
            if let Some(tx) = watchers.remove(key.trim()) {
                let _ = tx.send(true);
            }
        }
    }

    pub(crate) fn cancel_all(&self) {
        let senders: Vec<watch::Sender<bool>> = {
            let mut watchers = self
                .watchers
                .lock()
                .expect("subagent sync watchers mutex");
            watchers.drain().map(|(_, tx)| tx).collect()
        };
        for tx in senders {
            let _ = tx.send(true);
        }
    }

    pub(crate) fn ensure_watching(
        self: &Arc<Self>,
        db: StateDb,
        ws: Arc<WebSocketHub>,
        state_dir: PathBuf,
        target: AgyWatcherTarget,
    ) {
        let key = target.child_history_key.trim().to_string();
        if key.is_empty() {
            return;
        }
        let mut cancel_rx = {
            let mut watchers = self
                .watchers
                .lock()
                .expect("subagent sync watchers mutex");
            if watchers.contains_key(&key) {
                return;
            }
            let (tx, rx) = watch::channel(false);
            watchers.insert(key.clone(), tx);
            rx
        };

        let registry = Arc::clone(self);
        tokio::spawn(async move {
            let started = Instant::now();
            let mut last_card_fingerprint: Option<String> = None;

            loop {
                if *cancel_rx.borrow() || started.elapsed() >= MAX_WATCH_LIFETIME {
                    break;
                }

                let outcome = sync_child_once(
                    &registry,
                    &db,
                    &ws,
                    &state_dir,
                    &target.auth_user_id,
                    &target.session_id,
                    &target.child_session_id,
                    target.parent_upstream_session_id.as_deref(),
                    &target.explicit_data_dirs,
                    &mut last_card_fingerprint,
                )
                .await;

                match outcome {
                    SyncTickOutcome::Continue => {}
                    SyncTickOutcome::NotDiscoveredYet => {
                        if started.elapsed() >= DISCOVERY_GRACE_TIMEOUT {
                            break;
                        }
                    }
                    SyncTickOutcome::Done => break,
                }

                tokio::select! {
                    _ = tokio::time::sleep(POLL_INTERVAL) => {}
                    changed = cancel_rx.changed() => {
                        if changed.is_err() || *cancel_rx.borrow() {
                            break;
                        }
                    }
                }
            }

            {
                let mut watchers = registry
                    .watchers
                    .lock()
                    .expect("subagent sync watchers mutex");
                watchers.remove(&key);
            }
            registry.prune_lock_if_uncontended(&key);
        });
    }
}

enum SyncTickOutcome {
    Continue,
    NotDiscoveredYet,
    Done,
}

/// Performs an idempotent on-demand backfill for an AGY subagent record (for example
/// from `GET /api/subagents/{childSessionId}` after a server restart or for historical cards).
pub(crate) async fn backfill_subagent_from_disk(
    db: &StateDb,
    ws: &WebSocketHub,
    state_dir: &Path,
    record: &SubagentSessionRecord,
) -> Option<SubagentSessionRecord> {
    if !is_agy_backfill_candidate(record) {
        return None;
    }
    let registry = ws.subagent_sync();
    let mut unused_fp: Option<String> = None;
    let _ = sync_child_once(
        registry,
        db,
        ws,
        state_dir,
        &record.auth_user_id,
        &record.session_id,
        &record.child_session_id,
        None,
        &[],
        &mut unused_fp,
    )
    .await;
    let db_clone = db.clone();
    let auth_user_id = record.auth_user_id.clone();
    let session_id = record.session_id.clone();
    let child_session_id = record.child_session_id.clone();
    tokio::task::spawn_blocking(move || {
        let conn = db_clone.connect().ok()?;
        get_subagent_session(&conn, &auth_user_id, &session_id, &child_session_id)
            .ok()
            .flatten()
    })
    .await
    .ok()
    .flatten()
}

fn is_agy_backfill_candidate(record: &SubagentSessionRecord) -> bool {
    if record
        .transcript_path
        .as_deref()
        .is_some_and(|p| !p.trim().is_empty())
    {
        return true;
    }
    if record.background_async {
        return true;
    }
    match record.runtime_id.as_deref().map(str::trim) {
        Some(rt) if rt.eq_ignore_ascii_case("agy") => true,
        Some(_) => false,
        None => record.transcript_mode == ads_state::SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT,
    }
}

#[allow(clippy::too_many_arguments)]
async fn sync_child_once(
    registry: &Arc<SubagentSyncRegistry>,
    db: &StateDb,
    ws: &WebSocketHub,
    state_dir: &Path,
    auth_user_id: &str,
    session_id: &str,
    child_session_id: &str,
    parent_upstream_session_id: Option<&str>,
    explicit_data_dirs: &[PathBuf],
    last_card_fingerprint: &mut Option<String>,
) -> SyncTickOutcome {
    let lock_key = ads_state::logical_history_key(auth_user_id, session_id, child_session_id);
    let lock = registry.lock_for(&lock_key);
    let _guard = lock.lock().await;

    let db_read = db.clone();
    let user = auth_user_id.to_string();
    let sess = session_id.to_string();
    let child_id = child_session_id.to_string();
    let loaded = tokio::task::spawn_blocking(move || {
        let conn = db_read.connect().ok()?;
        let record = get_subagent_session(&conn, &user, &sess, &child_id)
            .ok()
            .flatten()?;
        let siblings = list_subagent_sessions_for_parent(
            &conn,
            &user,
            &sess,
            Some(&record.parent_logical_history_key),
            128,
        )
        .unwrap_or_default();
        let claimed: HashSet<String> = siblings
            .into_iter()
            .filter(|s| s.child_session_id != record.child_session_id)
            .filter_map(|s| s.upstream_session_id)
            .collect();
        let child_has_user_entry = ads_state::HistoryStore::new(
            ads_state::WEB_SUBAGENT_NAMESPACE,
            ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
            ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
        )
        .get(&conn, &record.child_history_key)
        .map(|entries| entries.iter().any(|entry| entry.role == "user"))
        .unwrap_or(false);
        Some((record, claimed, child_has_user_entry))
    })
    .await
    .ok()
    .flatten();

    let Some((record, claimed_upstream_ids, child_has_user_entry)) = loaded else {
        return SyncTickOutcome::Done;
    };

    let data_dirs = collect_candidate_agy_data_dirs(state_dir, explicit_data_dirs);
    let record_for_io = record.clone();
    let parent_upstream_owned = parent_upstream_session_id.map(str::to_string);

    let io_result = tokio::task::spawn_blocking(move || {
        let discovery = discover_agy_child_transcript(
            record_for_io.transcript_path.as_deref(),
            record_for_io.upstream_session_id.as_deref(),
            parent_upstream_owned.as_deref(),
            &record_for_io.prompt,
            &record_for_io.role,
            record_for_io.started_at,
            &data_dirs,
            &claimed_upstream_ids,
        )?;
        let dedupe_initial_prompt = if child_has_user_entry {
            record_for_io.prompt.as_str()
        } else {
            ""
        };
        let synced = sync_agy_transcript(
            &discovery.transcript_path,
            Some(&discovery.acp_dir),
            Some(&discovery.upstream_conversation_id),
            &record_for_io.subagent_id,
            &record_for_io.child_session_id,
            dedupe_initial_prompt,
            record_for_io.ingested_step_count,
        );
        Some((discovery, synced))
    })
    .await
    .ok()
    .flatten();

    let Some((discovery, synced)) = io_result else {
        return if record.status == "running" {
            SyncTickOutcome::NotDiscoveredYet
        } else {
            SyncTickOutcome::Done
        };
    };

    let transcript_path_str = discovery.transcript_path.to_string_lossy().to_string();
    let upstream_id_str = discovery.upstream_conversation_id.clone();

    let parent_turn = synthetic_parent_turn(&record);

    // Emit any newly ingested child transcript events in chronological order.
    let had_new_events = !synced.new_events.is_empty();
    for AgyChildEvent {
        event,
        persist_history,
    } in synced.new_events.clone()
    {
        emit_subagent_child_event_direct(
            db,
            ws,
            &parent_turn,
            &record.subagent_id,
            &record.child_session_id,
            event,
            persist_history,
        );
    }

    if let Ok(conn) = db.connect() {
        let _ = advance_subagent_ingested_steps(
            &conn,
            &record.auth_user_id,
            &record.session_id,
            &record.child_session_id,
            synced.new_ingested_step_count,
            Some(&transcript_path_str),
            Some(&upstream_id_str),
        );
    }

    let wants_terminal_transition = synced.terminal_status.is_some_and(|next_status| {
        record.status == "running"
            || (record.status == "failed" && next_status == "completed" && synced.total_step_count > 0)
            || (record.status == "completed"
                && record.transcript_mode != SUBAGENT_TRANSCRIPT_ACP_BRIDGED
                && synced.total_step_count > 0)
    });

    if wants_terminal_transition
        && let Some(final_status) = synced.terminal_status
    {
        let real_started_at = synced
            .first_step_ts
            .filter(|t| *t > 0)
            .map(|t| t.min(record.started_at))
            .unwrap_or(record.started_at);
        let real_completed_at = synced
            .last_step_ts
            .or_else(|| synced.summary_row.as_ref().and_then(|r| r.last_modified_ms))
            .unwrap_or_else(now_unix_millis)
            .max(real_started_at);
        let real_elapsed_ms = real_completed_at.saturating_sub(real_started_at);
        let child_cmid = format!("subagent:{}", record.subagent_id);
        let final_model = synced
            .latest_model
            .clone()
            .or_else(|| record.model_id.clone());

        if record.status == "running" {
            if final_status == "completed" {
                let output_str = synced.final_output.as_deref().unwrap_or("");
                let assistant_items = if output_str.is_empty() {
                    json!([])
                } else {
                    json!([{ "id": format!("{child_cmid}-final"), "text": output_str }])
                };
                emit_subagent_child_event_direct(
                    db,
                    ws,
                    &parent_turn,
                    &record.subagent_id,
                    &record.child_session_id,
                    json!({
                        "type": "result",
                        "ok": true,
                        "clientMessageId": child_cmid,
                        "output": output_str,
                        "assistantItems": assistant_items,
                        "threadId": record.child_session_id,
                        "effectiveModel": final_model,
                        "contextMode": "fresh",
                        "outcome": "completed",
                        "startedAt": real_started_at,
                        "completedAt": real_completed_at,
                        "elapsedMs": real_elapsed_ms,
                        "ts": real_completed_at,
                    }),
                    None,
                );
            } else {
                let is_cancelled = final_status == "cancelled";
                let err_msg = if is_cancelled {
                    "Subagent cancelled."
                } else {
                    "Subagent failed."
                };
                emit_subagent_child_event_direct(
                    db,
                    ws,
                    &parent_turn,
                    &record.subagent_id,
                    &record.child_session_id,
                    json!({
                        "type": "error",
                        "clientMessageId": child_cmid,
                        "message": err_msg,
                        "aborted": is_cancelled,
                        "outcome": if is_cancelled { "stopped" } else { "failed" },
                        "startedAt": real_started_at,
                        "completedAt": real_completed_at,
                        "elapsedMs": real_elapsed_ms,
                        "ts": real_completed_at,
                        "errorInfo": {
                            "code": if is_cancelled { "turn_cancelled" } else { "acp_subagent_error" },
                            "retryable": false,
                            "needsReset": false,
                        }
                    }),
                    Some(json!({
                        "role": "status",
                        "text": err_msg,
                        "ts": real_completed_at,
                        "kind": "error",
                    })),
                );
            }
        }

        let summary_text = synced.card_summary.clone().or_else(|| {
            if final_status == "cancelled" {
                Some("Subagent cancelled.".to_string())
            } else if final_status == "failed" {
                Some("Subagent failed.".to_string())
            } else {
                None
            }
        });
        let output_text = synced.final_output.clone().or_else(|| summary_text.clone());
        let next_revision = record.revision + 1;
        let saved = persist_synced_record(
            db,
            &record,
            final_status,
            final_model.as_deref(),
            summary_text.as_deref(),
            output_text.as_deref(),
            real_started_at,
            Some(real_completed_at),
            Some(real_elapsed_ms),
            &upstream_id_str,
            &transcript_path_str,
            synced.new_ingested_step_count,
            next_revision,
        );
        if let Some(saved) = saved {
            ws.set_subagent_active(&saved.child_history_key, false);
            ws.release_subagent_coalescers(&saved.child_history_key);
            let card = build_public_subagent_card_json(&saved, &synced.card_steps);
            emit_subagent_parent_snapshot(
                db,
                ws,
                &parent_turn,
                &saved.subagent_id,
                &saved.child_session_id,
                saved.revision,
                real_completed_at,
                card,
            );
        }
        return SyncTickOutcome::Done;
    }

    if record.status != "running" {
        // Already terminal and no further transitions needed; if backfill just discovered
        // transcript metadata / model / output for an older row, persist card metadata once.
        let needs_metadata_repair = (record.transcript_mode != SUBAGENT_TRANSCRIPT_ACP_BRIDGED
            && synced.total_step_count > 0)
            || (record.model_id.is_none() && synced.latest_model.is_some())
            || (record.output.is_none() && synced.final_output.is_some())
            || had_new_events;
        if needs_metadata_repair {
            let real_started_at = synced
                .first_step_ts
                .filter(|t| *t > 0)
                .map(|t| t.min(record.started_at))
                .unwrap_or(record.started_at);
            let real_completed_at = synced
                .last_step_ts
                .or(record.completed_at)
                .map(|t| t.max(real_started_at));
            let real_elapsed_ms = real_completed_at.map(|c| c.saturating_sub(real_started_at));
            let final_model = synced
                .latest_model
                .clone()
                .or_else(|| record.model_id.clone());
            let summary_text = synced.card_summary.clone().or_else(|| record.summary.clone());
            let output_text = synced.final_output.clone().or_else(|| record.output.clone());
            if let Some(saved) = persist_synced_record(
                db,
                &record,
                &record.status,
                final_model.as_deref(),
                summary_text.as_deref(),
                output_text.as_deref(),
                real_started_at,
                real_completed_at,
                real_elapsed_ms,
                &upstream_id_str,
                &transcript_path_str,
                synced.new_ingested_step_count,
                record.revision + 1,
            ) {
                let card = build_public_subagent_card_json(&saved, &synced.card_steps);
                emit_subagent_parent_snapshot(
                    db,
                    ws,
                    &parent_turn,
                    &saved.subagent_id,
                    &saved.child_session_id,
                    saved.revision,
                    now_unix_millis(),
                    card,
                );
            }
        }
        return SyncTickOutcome::Done;
    }

    // Running AGY subagent: emit live parent card update when model, mode, steps, or active tool changed.
    let fp = format!(
        "{}|{}|{}|{}",
        synced.latest_model.as_deref().unwrap_or(""),
        synced.active_step_summary.as_deref().unwrap_or(""),
        synced.card_steps.len(),
        synced.new_ingested_step_count
    );
    let metadata_changed = last_card_fingerprint.as_deref() != Some(fp.as_str())
        || record.transcript_mode != SUBAGENT_TRANSCRIPT_ACP_BRIDGED;
    if metadata_changed && (synced.total_step_count > 0 || synced.latest_model.is_some()) {
        *last_card_fingerprint = Some(fp);
        let live_model = synced
            .latest_model
            .clone()
            .or_else(|| record.model_id.clone());
        let live_summary = synced.active_step_summary.clone();
        let real_started_at = synced
            .first_step_ts
            .filter(|t| *t > 0)
            .map(|t| t.min(record.started_at))
            .unwrap_or(record.started_at);
        if let Some(saved) = persist_synced_record(
            db,
            &record,
            "running",
            live_model.as_deref(),
            live_summary.as_deref(),
            None,
            real_started_at,
            None,
            None,
            &upstream_id_str,
            &transcript_path_str,
            synced.new_ingested_step_count,
            record.revision + 1,
        ) {
            let card = build_public_subagent_card_json(&saved, &synced.card_steps);
            emit_subagent_parent_snapshot(
                db,
                ws,
                &parent_turn,
                &saved.subagent_id,
                &saved.child_session_id,
                saved.revision,
                now_unix_millis(),
                card,
            );
        }
    }

    let _ = &synced as &AgyTranscriptSyncResult;
    SyncTickOutcome::Continue
}

#[allow(clippy::too_many_arguments)]
fn persist_synced_record(
    db: &StateDb,
    record: &SubagentSessionRecord,
    status: &str,
    model_id: Option<&str>,
    summary: Option<&str>,
    output: Option<&str>,
    started_at: i64,
    completed_at: Option<i64>,
    elapsed_ms: Option<i64>,
    upstream_session_id: &str,
    transcript_path: &str,
    ingested_step_count: i64,
    revision: i64,
) -> Option<SubagentSessionRecord> {
    let conn = db.connect().ok()?;
    upsert_subagent_session(
        &conn,
        &UpsertSubagentSession {
            child_session_id: &record.child_session_id,
            subagent_id: &record.subagent_id,
            auth_user_id: &record.auth_user_id,
            session_id: &record.session_id,
            parent_namespace: &record.parent_namespace,
            parent_chat_session_id: &record.parent_chat_session_id,
            parent_logical_history_key: &record.parent_logical_history_key,
            parent_lane_generation: record.parent_lane_generation,
            parent_client_message_id: &record.parent_client_message_id,
            child_history_key: &record.child_history_key,
            role: &record.role,
            title: &record.title,
            prompt: &record.prompt,
            runtime_id: record.runtime_id.as_deref().or(Some("agy")),
            model_id,
            read_only: record.read_only,
            transcript_mode: SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
            status,
            summary,
            output,
            started_at,
            completed_at,
            elapsed_ms,
            upstream_session_id: Some(upstream_session_id),
            transcript_path: Some(transcript_path),
            background_async: record.background_async,
            ingested_step_count,
            revision,
            updated_at: now_unix_millis(),
        },
    )
    .ok()
}

fn build_public_subagent_card_json(record: &SubagentSessionRecord, steps: &[Value]) -> Value {
    let mut obj = Map::new();
    obj.insert("id".to_string(), json!(record.subagent_id));
    obj.insert("childSessionId".to_string(), json!(record.child_session_id));
    obj.insert("role".to_string(), json!(record.role));
    obj.insert("title".to_string(), json!(record.title));
    obj.insert("status".to_string(), json!(record.status));
    obj.insert("readOnly".to_string(), json!(record.read_only));
    obj.insert("transcriptMode".to_string(), json!(record.transcript_mode));
    if !record.prompt.trim().is_empty() {
        obj.insert("prompt".to_string(), json!(record.prompt));
    }
    if let Some(rt) = record.runtime_id.as_deref() {
        obj.insert("runtimeId".to_string(), json!(rt));
    }
    if let Some(model) = record.model_id.as_deref() {
        obj.insert("modelId".to_string(), json!(model));
    }
    obj.insert("startedAt".to_string(), json!(record.started_at));
    if let Some(done) = record.completed_at {
        obj.insert("completedAt".to_string(), json!(done));
    }
    if let Some(elapsed) = record.elapsed_ms {
        obj.insert("elapsedMs".to_string(), json!(elapsed));
    }
    if let Some(summary) = record.summary.as_deref() {
        obj.insert("summary".to_string(), json!(summary));
    }
    if let Some(output) = record.output.as_deref() {
        obj.insert("output".to_string(), json!(output));
    }
    obj.insert("steps".to_string(), json!(steps));
    Value::Object(obj)
}

fn synthetic_parent_turn(record: &SubagentSessionRecord) -> LaneTurn {
    LaneTurn {
        key: LaneTurnKey::PromptQueue(0),
        kind: LaneTurnKind::UserPrompt,
        auth_user_id: record.auth_user_id.clone(),
        user_id: 0,
        session_id: record.session_id.clone(),
        lane_namespace: record.parent_namespace.clone(),
        chat_session_id: record.parent_chat_session_id.clone(),
        logical_history_key: record.parent_logical_history_key.clone(),
        lane_generation: record.parent_lane_generation,
        history_key: record.parent_logical_history_key.clone(),
        client_message_id: record.parent_client_message_id.clone(),
        workspace_root: String::new(),
        payload: Map::new(),
        history_display_text: None,
        created_at: record.started_at,
        started_at: Some(record.started_at),
    }
}

pub(crate) fn collect_candidate_agy_data_dirs(
    state_dir: &Path,
    explicit_dirs: &[PathBuf],
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push_if_new = |path: PathBuf| {
        if !path.as_os_str().is_empty() && path.is_dir() && !dirs.iter().any(|d| d == &path) {
            dirs.push(path);
        }
    };
    for dir in explicit_dirs {
        push_if_new(dir.clone());
    }
    let providers_agy_dir = state_dir.join("providers").join("agy");
    if let Ok(entries) = fs::read_dir(&providers_agy_dir) {
        for entry in entries.flatten() {
            let candidate = entry.path().join(ads_acp::AGY_APP_DATA_DIR_NAME);
            push_if_new(candidate);
        }
    }
    for host_dir in ads_acp::resolve_agy_data_dirs(&ads_acp::AgyDriverConfig::default()) {
        push_if_new(host_dir);
    }
    dirs
}
