use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ads_acp::{
    AgyChildDiscovery, AgyChildEvent, AgyTranscriptSyncResult, agy_account_id_from_runtime_id,
    discover_agy_child_transcript, is_agy_runtime_id, resolve_agy_profile_dir, sync_agy_transcript,
};
use ads_contract::time::now_unix_millis;
use ads_runtime::{LaneTurn, LaneTurnKey, LaneTurnKind};
use ads_state::{
    SUBAGENT_TRANSCRIPT_ACP_BRIDGED, StateDb, SubagentSessionRecord, UpdateSyncedSubagentSession,
    advance_subagent_ingested_steps, get_subagent_session, history_key_for_generation,
    list_all_claimed_upstream_session_ids, update_synced_subagent_session,
};
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::ws::{
    PreparedLaneBroadcast, WebSocketHub, persist_subagent_child_event_on_conn,
    persist_subagent_parent_snapshot_on_conn, sanitize_subagent_card_for_history,
};

const POLL_INTERVAL: Duration = Duration::from_millis(500);
const MAX_WATCH_LIFETIME: Duration = Duration::from_secs(60 * 60);
const DISCOVERY_GRACE_TIMEOUT: Duration = Duration::from_secs(90);
const FLUSH_LAG_GRACE_TICKS: u8 = 2;

#[derive(Debug, Clone)]
pub(crate) struct AgyWatcherTarget {
    pub auth_user_id: String,
    pub session_id: String,
    pub child_session_id: String,
    pub child_history_key: String,
    pub parent_upstream_session_id: Option<String>,
    pub workspace_root: Option<PathBuf>,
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
        let mut locks = self.sync_locks.lock().expect("subagent sync locks mutex");
        Arc::clone(
            locks
                .entry(child_history_key.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn prune_lock_if_uncontended(&self, child_history_key: &str) {
        let mut locks = self.sync_locks.lock().expect("subagent sync locks mutex");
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
        let mut watchers = self.watchers.lock().expect("subagent sync watchers mutex");
        for key in child_history_keys {
            if let Some(tx) = watchers.remove(key.trim()) {
                let _ = tx.send(true);
            }
        }
    }

    pub(crate) fn cancel_all(&self) {
        let senders: Vec<watch::Sender<bool>> = {
            let mut watchers = self.watchers.lock().expect("subagent sync watchers mutex");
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
        let (tx, mut cancel_rx) = {
            let mut watchers = self.watchers.lock().expect("subagent sync watchers mutex");
            if watchers.contains_key(&key) {
                return;
            }
            let (tx, rx) = watch::channel(false);
            watchers.insert(key.clone(), tx.clone());
            (tx, rx)
        };

        let registry = Arc::clone(self);
        tokio::spawn(async move {
            let started = Instant::now();
            let mut sync_state = WatcherTickState::default();
            let mut timed_out = false;

            loop {
                if *cancel_rx.borrow() {
                    break;
                }
                if started.elapsed() >= MAX_WATCH_LIFETIME {
                    timed_out = true;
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
                    target.workspace_root.as_deref(),
                    &target.explicit_data_dirs,
                    Some(&cancel_rx),
                    &mut sync_state,
                    false,
                )
                .await;

                match outcome {
                    SyncTickOutcome::Continue => {}
                    SyncTickOutcome::NotDiscoveredYet => {
                        if started.elapsed() >= DISCOVERY_GRACE_TIMEOUT {
                            timed_out = true;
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

            if timed_out {
                ws.set_subagent_active(&key, false);
                ws.release_subagent_coalescers(&key);
            }

            {
                let mut watchers = registry
                    .watchers
                    .lock()
                    .expect("subagent sync watchers mutex");
                if watchers
                    .get(&key)
                    .is_some_and(|existing| existing.same_channel(&tx))
                {
                    watchers.remove(&key);
                }
            }
            registry.prune_lock_if_uncontended(&key);
        });
    }
}

#[derive(Debug, Default)]
struct WatcherTickState {
    last_card_fingerprint: Option<String>,
    last_running_step_key: Option<String>,
    flush_lag_ticks: u8,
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
    workspace_root: Option<&Path>,
    record: &SubagentSessionRecord,
) -> Option<SubagentSessionRecord> {
    if !is_agy_backfill_candidate(record) {
        return None;
    }
    let registry = ws.subagent_sync();
    let mut state = WatcherTickState::default();
    let _ = sync_child_once(
        registry,
        db,
        ws,
        state_dir,
        &record.auth_user_id,
        &record.session_id,
        &record.child_session_id,
        record.parent_upstream_session_id.as_deref(),
        workspace_root,
        &[],
        None,
        &mut state,
        true,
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
    if is_agy_runtime_id(record.runtime_id.as_deref()) {
        return true;
    }
    record.runtime_id.is_none()
        && record.transcript_mode == ads_state::SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT
}

enum ReadPhaseResult {
    MissingRecord,
    NotDiscovered {
        still_running: bool,
    },
    Synced {
        discovery: AgyChildDiscovery,
        synced: Box<AgyTranscriptSyncResult>,
    },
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
    workspace_root: Option<&Path>,
    explicit_data_dirs: &[PathBuf],
    cancel_rx: Option<&watch::Receiver<bool>>,
    tick_state: &mut WatcherTickState,
    is_on_demand_backfill: bool,
) -> SyncTickOutcome {
    let lock_key = ads_state::logical_history_key(auth_user_id, session_id, child_session_id);
    let lock = registry.lock_for(&lock_key);
    let guard = lock.lock().await;

    let outcome = sync_child_once_locked(
        db,
        ws,
        state_dir,
        auth_user_id,
        session_id,
        child_session_id,
        parent_upstream_session_id,
        workspace_root,
        explicit_data_dirs,
        cancel_rx,
        tick_state,
        is_on_demand_backfill,
    )
    .await;

    drop(guard);
    drop(lock);
    registry.prune_lock_if_uncontended(&lock_key);
    outcome
}

#[allow(clippy::too_many_arguments)]
async fn sync_child_once_locked(
    db: &StateDb,
    ws: &WebSocketHub,
    state_dir: &Path,
    auth_user_id: &str,
    session_id: &str,
    child_session_id: &str,
    parent_upstream_session_id: Option<&str>,
    workspace_root: Option<&Path>,
    explicit_data_dirs: &[PathBuf],
    cancel_rx: Option<&watch::Receiver<bool>>,
    tick_state: &mut WatcherTickState,
    is_on_demand_backfill: bool,
) -> SyncTickOutcome {
    if cancel_rx.is_some_and(|rx| *rx.borrow()) {
        return SyncTickOutcome::Done;
    }

    let db_read = db.clone();
    let user = auth_user_id.to_string();
    let sess = session_id.to_string();
    let child_id = child_session_id.to_string();
    let state_dir_owned = state_dir.to_path_buf();
    let explicit_dirs_owned = explicit_data_dirs.to_vec();
    let parent_upstream_override = parent_upstream_session_id.map(str::to_string);
    let workspace_root_owned = workspace_root.map(Path::to_path_buf);
    let last_running_key_owned = tick_state.last_running_step_key.clone();
    let allow_short_finalize =
        is_on_demand_backfill || tick_state.flush_lag_ticks >= FLUSH_LAG_GRACE_TICKS;

    // Phase 1 (offloaded to blocking pool): read DB record + discover & parse disk transcript.
    let read_phase = tokio::task::spawn_blocking(move || {
        let conn = match db_read.connect() {
            Ok(c) => c,
            Err(_) => return ReadPhaseResult::MissingRecord,
        };
        let Some(record) = get_subagent_session(&conn, &user, &sess, &child_id)
            .ok()
            .flatten()
        else {
            return ReadPhaseResult::MissingRecord;
        };
        if record.status == "cancelled" {
            return ReadPhaseResult::MissingRecord;
        }
        let claimed = list_all_claimed_upstream_session_ids(&conn, &record.child_session_id)
            .unwrap_or_default();
        let child_has_user_entry = ads_state::HistoryStore::new(
            ads_state::WEB_SUBAGENT_NAMESPACE,
            ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
            ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
        )
        .get(&conn, &record.child_history_key)
        .map(|entries| entries.iter().any(|entry| entry.role == "user"))
        .unwrap_or(false);
        let default_agy_account_id = crate::runtimes::load_default_agy_account_id_from_conn(&conn)
            .ok()
            .flatten();
        drop(conn);

        let data_dirs = collect_candidate_agy_data_dirs_with_default(
            &state_dir_owned,
            record.runtime_id.as_deref(),
            &explicit_dirs_owned,
            default_agy_account_id.as_deref(),
        );
        let effective_parent_upstream = parent_upstream_override
            .as_deref()
            .or(record.parent_upstream_session_id.as_deref());

        let Some(discovery) = discover_agy_child_transcript(
            record.transcript_path.as_deref(),
            record.upstream_session_id.as_deref(),
            effective_parent_upstream,
            workspace_root_owned.as_deref(),
            &record.prompt,
            &record.role,
            record.started_at,
            &data_dirs,
            &claimed,
        ) else {
            return ReadPhaseResult::NotDiscovered {
                still_running: record.status == "running",
            };
        };

        let dedupe_initial_prompt = if child_has_user_entry {
            record.prompt.as_str()
        } else {
            ""
        };
        let synced = sync_agy_transcript(
            &discovery.transcript_path,
            Some(&discovery.acp_dir),
            Some(&discovery.upstream_conversation_id),
            &record.subagent_id,
            &record.child_session_id,
            dedupe_initial_prompt,
            record.ingested_step_count,
            last_running_key_owned.as_deref(),
            allow_short_finalize,
        );
        ReadPhaseResult::Synced {
            discovery,
            synced: Box::new(synced),
        }
    })
    .await
    .unwrap_or(ReadPhaseResult::MissingRecord);

    let (discovery, synced) = match read_phase {
        ReadPhaseResult::MissingRecord => return SyncTickOutcome::Done,
        ReadPhaseResult::NotDiscovered { still_running } => {
            return if still_running {
                SyncTickOutcome::NotDiscoveredYet
            } else {
                SyncTickOutcome::Done
            };
        }
        ReadPhaseResult::Synced { discovery, synced } => (discovery, *synced),
    };

    if synced.awaiting_transcript_flush {
        tick_state.flush_lag_ticks = tick_state.flush_lag_ticks.saturating_add(1);
    } else {
        tick_state.flush_lag_ticks = 0;
    }
    tick_state.last_running_step_key = synced.trailing_running_step_key.clone();

    // Check cancellation after disk I/O so we never write after a clear/delete/cancel.
    if cancel_rx.is_some_and(|rx| *rx.borrow()) {
        return SyncTickOutcome::Done;
    }

    // Phase 2 (single blocking SQLite unit): re-verify row existence (zero TOCTOU resurrection),
    // persist child events & update-only session metadata, and collect prepared WS broadcasts.
    let db_write = db.clone();
    let user = auth_user_id.to_string();
    let sess = session_id.to_string();
    let child_id = child_session_id.to_string();
    let parent_upstream_for_write = parent_upstream_session_id.map(str::to_string);
    let prev_fingerprint = tick_state.last_card_fingerprint.clone();

    let write_phase = tokio::task::spawn_blocking(move || {
        let mut conn = match db_write.connect() {
            Ok(c) => c,
            Err(_) => return (SyncTickOutcome::Continue, Vec::new(), None, prev_fingerprint),
        };
        // Re-check row existence & status right before writing: if the parent conversation
        // or project was cleared/deleted during disk I/O, abort immediately with zero writes.
        let Some(record) = get_subagent_session(&conn, &user, &sess, &child_id)
            .ok()
            .flatten()
        else {
            return (SyncTickOutcome::Done, Vec::new(), Some(false), prev_fingerprint);
        };
        if record.status == "cancelled" {
            return (SyncTickOutcome::Done, Vec::new(), Some(false), prev_fingerprint);
        }

        let transcript_path_str = discovery.transcript_path.to_string_lossy().to_string();
        let upstream_id_str = discovery.upstream_conversation_id.clone();
        let parent_turn = synthetic_parent_turn(&record);
        let mut broadcasts: Vec<PreparedLaneBroadcast> = Vec::new();
        let mut next_fingerprint = prev_fingerprint;

        let had_new_events = !synced.new_events.is_empty();
        for AgyChildEvent {
            event,
            persist_history,
        } in synced.new_events.clone()
        {
            if let Some(frame) = persist_subagent_child_event_on_conn(
                &mut conn,
                &parent_turn,
                &record.subagent_id,
                &record.child_session_id,
                event,
                persist_history,
            ) {
                broadcasts.push(frame);
            }
        }

        let _ = advance_subagent_ingested_steps(
            &conn,
            &record.auth_user_id,
            &record.session_id,
            &record.child_session_id,
            synced.new_ingested_step_count,
            Some(&transcript_path_str),
            Some(&upstream_id_str),
        );

        let wants_terminal_transition = synced.terminal_status.is_some_and(|next_status| {
            record.status == "running"
                || (record.status == "failed"
                    && next_status == "completed"
                    && synced.total_step_count > 0)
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
                    if let Some(frame) = persist_subagent_child_event_on_conn(
                        &mut conn,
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
                    ) {
                        broadcasts.push(frame);
                    }
                } else {
                    let is_cancelled = final_status == "cancelled";
                    let err_msg = if is_cancelled {
                        "Subagent cancelled."
                    } else {
                        "Subagent failed."
                    };
                    if let Some(frame) = persist_subagent_child_event_on_conn(
                        &mut conn,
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
                    ) {
                        broadcasts.push(frame);
                    }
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
            let recovering_restart_failure =
                record.status == "failed" && final_status == "completed";
            match update_synced_subagent_session(
                &conn,
                &UpdateSyncedSubagentSession {
                    auth_user_id: &record.auth_user_id,
                    session_id: &record.session_id,
                    child_session_id: &record.child_session_id,
                    model_id: final_model.as_deref(),
                    reasoning_effort: record.reasoning_effort.as_deref(),
                    transcript_mode: SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                    status: final_status,
                    summary: summary_text.as_deref(),
                    output: output_text.as_deref(),
                    started_at: real_started_at,
                    completed_at: Some(real_completed_at),
                    elapsed_ms: Some(real_elapsed_ms),
                    upstream_session_id: Some(&upstream_id_str),
                    parent_upstream_session_id: parent_upstream_for_write.as_deref(),
                    transcript_path: Some(&transcript_path_str),
                    ingested_step_count: synced.new_ingested_step_count,
                    updated_at: now_unix_millis(),
                    clear_restart_error_summary: recovering_restart_failure,
                },
            ) {
                Ok(Some(saved)) => {
                    let card = build_public_subagent_card_json(&saved, &synced.card_steps);
                    broadcasts.push(persist_subagent_parent_snapshot_on_conn(
                        &mut conn,
                        &parent_turn,
                        &saved.subagent_id,
                        saved.revision,
                        real_completed_at,
                        card,
                    ));
                }
                Ok(None) => {
                    broadcasts.clear();
                }
                Err(_) => {}
            }
            return (SyncTickOutcome::Done, broadcasts, Some(false), next_fingerprint);
        }

        if record.status != "running" {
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
                match update_synced_subagent_session(
                    &conn,
                    &UpdateSyncedSubagentSession {
                        auth_user_id: &record.auth_user_id,
                        session_id: &record.session_id,
                        child_session_id: &record.child_session_id,
                        model_id: final_model.as_deref(),
                        reasoning_effort: record.reasoning_effort.as_deref(),
                        transcript_mode: SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                        status: &record.status,
                        summary: summary_text.as_deref(),
                        output: output_text.as_deref(),
                        started_at: real_started_at,
                        completed_at: real_completed_at,
                        elapsed_ms: real_elapsed_ms,
                        upstream_session_id: Some(&upstream_id_str),
                        parent_upstream_session_id: parent_upstream_for_write.as_deref(),
                        transcript_path: Some(&transcript_path_str),
                        ingested_step_count: synced.new_ingested_step_count,
                        updated_at: now_unix_millis(),
                        clear_restart_error_summary: false,
                    },
                ) {
                    Ok(Some(saved)) => {
                        let card = build_public_subagent_card_json(&saved, &synced.card_steps);
                        broadcasts.push(persist_subagent_parent_snapshot_on_conn(
                            &mut conn,
                            &parent_turn,
                            &saved.subagent_id,
                            saved.revision,
                            now_unix_millis(),
                            card,
                        ));
                    }
                    Ok(None) => {
                        broadcasts.clear();
                    }
                    Err(_) => {}
                }
            }
            return (SyncTickOutcome::Done, broadcasts, None, next_fingerprint);
        }

        // Running AGY subagent: emit live parent card update when model, mode, steps, or active tool changed.
        let fp = format!(
            "{}|{}|{}|{}",
            synced.latest_model.as_deref().unwrap_or(""),
            synced.active_step_summary.as_deref().unwrap_or(""),
            synced.card_steps.len(),
            synced.new_ingested_step_count
        );
        let metadata_changed = next_fingerprint.as_deref() != Some(fp.as_str())
            || record.transcript_mode != SUBAGENT_TRANSCRIPT_ACP_BRIDGED;
        if metadata_changed && (synced.total_step_count > 0 || synced.latest_model.is_some()) {
            next_fingerprint = Some(fp);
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
            match update_synced_subagent_session(
                &conn,
                &UpdateSyncedSubagentSession {
                    auth_user_id: &record.auth_user_id,
                    session_id: &record.session_id,
                    child_session_id: &record.child_session_id,
                    model_id: live_model.as_deref(),
                    reasoning_effort: record.reasoning_effort.as_deref(),
                    transcript_mode: SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                    status: "running",
                    summary: live_summary.as_deref(),
                    output: None,
                    started_at: real_started_at,
                    completed_at: None,
                    elapsed_ms: None,
                    upstream_session_id: Some(&upstream_id_str),
                    parent_upstream_session_id: parent_upstream_for_write.as_deref(),
                    transcript_path: Some(&transcript_path_str),
                    ingested_step_count: synced.new_ingested_step_count,
                    updated_at: now_unix_millis(),
                    clear_restart_error_summary: false,
                },
            ) {
                Ok(Some(saved)) => {
                    let card = build_public_subagent_card_json(&saved, &synced.card_steps);
                    broadcasts.push(persist_subagent_parent_snapshot_on_conn(
                        &mut conn,
                        &parent_turn,
                        &saved.subagent_id,
                        saved.revision,
                        now_unix_millis(),
                        card,
                    ));
                }
                Ok(None) => {
                    return (
                        SyncTickOutcome::Done,
                        Vec::new(),
                        Some(false),
                        next_fingerprint,
                    );
                }
                Err(_) => {}
            }
        }

        (SyncTickOutcome::Continue, broadcasts, None, next_fingerprint)
    })
    .await
    .unwrap_or((SyncTickOutcome::Continue, Vec::new(), None, None));

    let (outcome, broadcasts, active_override, next_fingerprint) = write_phase;
    tick_state.last_card_fingerprint = next_fingerprint;

    if let Some(active) = active_override {
        let child_key = ads_state::logical_history_key(auth_user_id, session_id, child_session_id);
        ws.set_subagent_active(&child_key, active);
        if !active {
            ws.release_subagent_coalescers(&child_key);
        }
    }

    for broadcast in broadcasts {
        broadcast.send(ws);
    }

    outcome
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
    if let Some(effort) = record.reasoning_effort.as_deref() {
        obj.insert("reasoningEffort".to_string(), json!(effort));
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
    sanitize_subagent_card_for_history(&obj)
}

fn synthetic_parent_turn(record: &SubagentSessionRecord) -> LaneTurn {
    let history_key = history_key_for_generation(
        &record.parent_logical_history_key,
        record.parent_lane_generation,
    );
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
        history_key,
        client_message_id: record.parent_client_message_id.clone(),
        workspace_root: String::new(),
        payload: Map::new(),
        history_display_text: None,
        created_at: record.started_at,
        started_at: Some(record.started_at),
    }
}

/// Resolves the strictly account-scoped AGY data directories allowed for transcript lookup:
/// - When `explicit_dirs` are supplied (from the live `AgyDriver`), uses ONLY those directories.
/// - When `runtime_id` is an isolated account (`"agy:<account_id>"`), uses ONLY that account's
///   hashed profile directory (`<state_dir>/providers/agy/<sha256(account_id)>`) and never scans
///   sibling accounts or host `~/.gemini`.
/// - When `runtime_id` is host default (`"agy"` or `None`), uses only the default profile dir
///   and host `$GEMINI_HOME` / `~/.gemini`, never scanning isolated sibling accounts.
#[allow(dead_code)]
pub(crate) fn collect_candidate_agy_data_dirs(
    state_dir: &Path,
    runtime_id: Option<&str>,
    explicit_dirs: &[PathBuf],
) -> Vec<PathBuf> {
    collect_candidate_agy_data_dirs_with_default(state_dir, runtime_id, explicit_dirs, None)
}

pub(crate) fn collect_candidate_agy_data_dirs_with_default(
    state_dir: &Path,
    runtime_id: Option<&str>,
    explicit_dirs: &[PathBuf],
    default_account_id: Option<&str>,
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push_if_new = |path: PathBuf| {
        if !path.as_os_str().is_empty() && path.is_dir() && !dirs.iter().any(|d| d == &path) {
            dirs.push(path);
        }
    };

    if !explicit_dirs.is_empty() {
        for dir in explicit_dirs {
            push_if_new(dir.clone());
        }
        return dirs;
    }

    if let Some(account_id) = agy_account_id_from_runtime_id(runtime_id) {
        let profile_dir = resolve_agy_profile_dir(state_dir, account_id);
        push_if_new(profile_dir.join("antigravity-acp"));
        push_if_new(profile_dir.join("antigravity-cli"));
        push_if_new(profile_dir);
        return dirs;
    }

    // Legacy `"agy"` or runtime-less record: check current managed default profile dir (if any),
    // legacy `"default"` isolated dir, and host `$GEMINI_HOME` / `~/.gemini`.
    if let Some(account_id) = default_account_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let current_default_profile = resolve_agy_profile_dir(state_dir, account_id);
        push_if_new(current_default_profile.join("antigravity-acp"));
        push_if_new(current_default_profile.join("antigravity-cli"));
        push_if_new(current_default_profile);
    }
    let default_profile = resolve_agy_profile_dir(state_dir, "default");
    push_if_new(default_profile.join("antigravity-acp"));
    push_if_new(default_profile.join("antigravity-cli"));
    if let Ok(gemini_home) = std::env::var("GEMINI_HOME") {
        let trimmed = gemini_home.trim();
        if !trimmed.is_empty() {
            let base = PathBuf::from(trimmed);
            push_if_new(base.join("antigravity-acp"));
            push_if_new(base.join("antigravity-cli"));
            push_if_new(base);
        }
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let gemini = home.join(".gemini");
        push_if_new(gemini.join("antigravity-acp"));
        push_if_new(gemini.join("antigravity-cli"));
    }
    dirs
}
