use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ads_acp::{
    AgyChildDiscovery, AgyChildEvent, AgyTranscriptSyncOptions, AgyTranscriptSyncResult,
    discover_agy_child_transcript, is_agy_runtime_id, sync_agy_transcript_with_options,
};
use ads_contract::time::now_unix_millis;
use ads_runtime::{LaneTurn, LaneTurnKey, LaneTurnKind};
use ads_state::{
    SUBAGENT_SYNC_TIMEOUT_DISCOVERY_REASON, SUBAGENT_SYNC_TIMEOUT_WATCH_REASON,
    SUBAGENT_TRANSCRIPT_ACP_BRIDGED, StateDb, SubagentSessionRecord, SubagentTimeoutDiscoveryGuard,
    UpdateSyncedSubagentSession, advance_subagent_ingested_steps,
    fail_running_subagent_session_on_timeout, get_subagent_session, history_key_for_generation,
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
const IDLE_CONFIRMATION_QUIET_WINDOW: Duration = Duration::from_secs(30);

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

    fn remove_watcher_if_same(&self, key: &str, tx: &watch::Sender<bool>) {
        let mut watchers = self.watchers.lock().expect("subagent sync watchers mutex");
        if watchers
            .get(key)
            .is_some_and(|existing| existing.same_channel(tx))
        {
            watchers.remove(key);
        }
    }

    #[cfg(test)]
    fn has_watcher(&self, key: &str) -> bool {
        let watchers = self.watchers.lock().expect("subagent sync watchers mutex");
        watchers.contains_key(key)
    }

    pub(crate) fn ensure_watching(
        self: &Arc<Self>,
        db: StateDb,
        ws: Arc<WebSocketHub>,
        state_dir: PathBuf,
        target: AgyWatcherTarget,
    ) {
        self.ensure_watching_with_timeouts(
            db,
            ws,
            state_dir,
            target,
            DISCOVERY_GRACE_TIMEOUT,
            MAX_WATCH_LIFETIME,
            POLL_INTERVAL,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_watching_with_timeouts(
        self: &Arc<Self>,
        db: StateDb,
        ws: Arc<WebSocketHub>,
        state_dir: PathBuf,
        target: AgyWatcherTarget,
        discovery_grace: Duration,
        max_watch_lifetime: Duration,
        poll_interval: Duration,
    ) {
        self.ensure_watching_with_idle_window(
            db,
            ws,
            state_dir,
            target,
            discovery_grace,
            max_watch_lifetime,
            poll_interval,
            IDLE_CONFIRMATION_QUIET_WINDOW,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_watching_with_idle_window(
        self: &Arc<Self>,
        db: StateDb,
        ws: Arc<WebSocketHub>,
        state_dir: PathBuf,
        target: AgyWatcherTarget,
        discovery_grace: Duration,
        max_watch_lifetime: Duration,
        poll_interval: Duration,
        idle_confirmation_window: Duration,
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
            let lock_key = ads_state::logical_history_key(
                &target.auth_user_id,
                &target.session_id,
                &target.child_session_id,
            );
            let watch_started = Instant::now();
            let mut discovery_started = watch_started;
            let mut sync_state = WatcherTickState::default();

            loop {
                if *cancel_rx.borrow() {
                    break;
                }
                if watch_started.elapsed() >= max_watch_lifetime {
                    let lock = registry.lock_for(&lock_key);
                    let guard = lock.lock().await;
                    if !*cancel_rx.borrow() {
                        let _ = settle_timed_out_watcher_locked(
                            &db,
                            &ws,
                            &target,
                            Some(&cancel_rx),
                            WatcherTimeoutKind::WatchLifetime,
                            None,
                        )
                        .await;
                    }
                    registry.remove_watcher_if_same(&key, &tx);
                    drop(guard);
                    drop(lock);
                    registry.prune_lock_if_uncontended(&lock_key);
                    break;
                }

                // Hold per-child `sync_lock` across the tick, any immediate timeout settlement,
                // and watcher deregistration (`sync_lock` -> `watchers` order matches backfill).
                // This prevents a concurrent backfill from colliding with an exiting watcher and
                // lets an aborted `DiscoveryGrace` seamlessly stay alive without stranding a row.
                let lock = registry.lock_for(&lock_key);
                let guard = lock.lock().await;

                if *cancel_rx.borrow() {
                    registry.remove_watcher_if_same(&key, &tx);
                    drop(guard);
                    drop(lock);
                    registry.prune_lock_if_uncontended(&lock_key);
                    break;
                }

                let outcome = sync_child_once_locked(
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
                    idle_confirmation_window,
                )
                .await;

                let should_break = match outcome {
                    SyncTickOutcome::SyncedContinue => {
                        discovery_started = Instant::now();
                        false
                    }
                    SyncTickOutcome::TransientError => {
                        // Preserve `discovery_started` and keep polling (bounded by
                        // `max_watch_lifetime`) so transient DB errors or temporarily unreadable
                        // already-ingested transcripts never strand `running` or clear `active`.
                        false
                    }
                    SyncTickOutcome::NotDiscoveredYet(discovery_guard) => {
                        if discovery_started.elapsed() >= discovery_grace {
                            if *cancel_rx.borrow() {
                                registry.remove_watcher_if_same(&key, &tx);
                                true
                            } else {
                                match settle_timed_out_watcher_locked(
                                    &db,
                                    &ws,
                                    &target,
                                    Some(&cancel_rx),
                                    WatcherTimeoutKind::DiscoveryGrace,
                                    Some(&discovery_guard),
                                )
                                .await
                                {
                                    TimeoutSettlementOutcome::AbortedStillRunning
                                        if !*cancel_rx.borrow() =>
                                    {
                                        // A concurrent writer (e.g. ToolCallUpdate) supplied new
                                        // discovery metadata or progressed the row. Keep this
                                        // watcher alive with a fresh grace window (still bounded
                                        // by `watch_started >= max_watch_lifetime`).
                                        discovery_started = Instant::now();
                                        false
                                    }
                                    TimeoutSettlementOutcome::DbError if !*cancel_rx.borrow() => {
                                        // Retry on the next tick instead of stranding `running`.
                                        false
                                    }
                                    _ => {
                                        registry.remove_watcher_if_same(&key, &tx);
                                        true
                                    }
                                }
                            }
                        } else {
                            false
                        }
                    }
                    SyncTickOutcome::Done => {
                        registry.remove_watcher_if_same(&key, &tx);
                        true
                    }
                };

                drop(guard);
                drop(lock);
                registry.prune_lock_if_uncontended(&lock_key);

                if should_break {
                    break;
                }

                tokio::select! {
                    _ = tokio::time::sleep(poll_interval) => {}
                    changed = cancel_rx.changed() => {
                        if changed.is_err() || *cancel_rx.borrow() {
                            break;
                        }
                    }
                }
            }

            registry.remove_watcher_if_same(&key, &tx);
            registry.prune_lock_if_uncontended(&lock_key);
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatcherTimeoutKind {
    DiscoveryGrace,
    WatchLifetime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimeoutSettlementOutcome {
    Settled,
    NotRunningOrMissing,
    AbortedStillRunning,
    Cancelled,
    DbError,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TranscriptFileSignature {
    len: u64,
    modified_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IdleConfirmationMarker {
    total_step_count: i64,
    last_step_ts: Option<i64>,
    file_sig: Option<TranscriptFileSignature>,
}

#[derive(Debug, Default)]
struct WatcherTickState {
    last_card_fingerprint: Option<String>,
    last_running_step_key: Option<String>,
    flush_lag_ticks: u8,
    flush_lag_step_count: Option<i64>,
    last_observed_step_count: Option<i64>,
    idle_confirmation_marker: Option<IdleConfirmationMarker>,
    idle_confirmation_since: Option<Instant>,
}

fn read_transcript_file_signature(path: &Path) -> Option<TranscriptFileSignature> {
    let meta = std::fs::metadata(path).ok()?;
    let modified_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    Some(TranscriptFileSignature {
        len: meta.len(),
        modified_ms,
    })
}

enum SyncTickOutcome {
    /// Disk transcript was discovered and synced on this tick while the child is still running.
    SyncedContinue,
    /// Transcript has not been discovered yet and no steps have been ingested (`DiscoveryGrace`).
    NotDiscoveredYet(SubagentTimeoutDiscoveryGuard),
    /// Transient DB error or temporarily unreadable already-ingested transcript (`WatchLifetime`).
    TransientError,
    Done,
}

#[cfg(test)]
async fn settle_timed_out_watcher(
    registry: &Arc<SubagentSyncRegistry>,
    db: &StateDb,
    ws: &Arc<WebSocketHub>,
    target: &AgyWatcherTarget,
    cancel_rx: Option<&watch::Receiver<bool>>,
    timeout_kind: WatcherTimeoutKind,
    discovery_guard: Option<&SubagentTimeoutDiscoveryGuard>,
) -> TimeoutSettlementOutcome {
    let lock_key = ads_state::logical_history_key(
        &target.auth_user_id,
        &target.session_id,
        &target.child_session_id,
    );
    let lock = registry.lock_for(&lock_key);
    let guard = lock.lock().await;
    let outcome =
        settle_timed_out_watcher_locked(db, ws, target, cancel_rx, timeout_kind, discovery_guard)
            .await;
    drop(guard);
    drop(lock);
    registry.prune_lock_if_uncontended(&lock_key);
    outcome
}

async fn settle_timed_out_watcher_locked(
    db: &StateDb,
    ws: &Arc<WebSocketHub>,
    target: &AgyWatcherTarget,
    cancel_rx: Option<&watch::Receiver<bool>>,
    timeout_kind: WatcherTimeoutKind,
    discovery_guard: Option<&SubagentTimeoutDiscoveryGuard>,
) -> TimeoutSettlementOutcome {
    if cancel_rx.is_some_and(|rx| *rx.borrow()) {
        return TimeoutSettlementOutcome::Cancelled;
    }

    let db_write = db.clone();
    let ws_write = Arc::clone(ws);
    let user = target.auth_user_id.clone();
    let sess = target.session_id.clone();
    let child_id = target.child_session_id.clone();
    let owned_guard = match timeout_kind {
        WatcherTimeoutKind::DiscoveryGrace => Some(discovery_guard.cloned().unwrap_or_default()),
        WatcherTimeoutKind::WatchLifetime => None,
    };
    let clear_active_on_error = timeout_kind == WatcherTimeoutKind::WatchLifetime;
    let err_msg = match timeout_kind {
        WatcherTimeoutKind::DiscoveryGrace => SUBAGENT_SYNC_TIMEOUT_DISCOVERY_REASON,
        WatcherTimeoutKind::WatchLifetime => SUBAGENT_SYNC_TIMEOUT_WATCH_REASON,
    };

    let (broadcasts, clear_active, outcome) = tokio::task::spawn_blocking(move || {
        let mut conn = match db_write.connect() {
            Ok(c) => c,
            Err(_) => {
                return (
                    Vec::new(),
                    clear_active_on_error,
                    TimeoutSettlementOutcome::DbError,
                );
            }
        };
        let now = now_unix_millis();
        // Perform the conditional `running -> failed` transition FIRST so a concurrently
        // cancelled, deleted, already-failed, progressed, or metadata-updated row is never
        // clobbered and never receives orphaned child history/sync_events.
        let saved = match fail_running_subagent_session_on_timeout(
            &conn,
            &user,
            &sess,
            &child_id,
            owned_guard.as_ref(),
            err_msg,
            now,
        ) {
            Ok(Some(saved)) => saved,
            Ok(None) => {
                // Only clear in-memory active state if the row is missing, no longer running,
                // or the watcher is exiting unconditionally on WatchLifetime.
                match get_subagent_session(&conn, &user, &sess, &child_id) {
                    Ok(Some(row))
                        if row.status == "running"
                            && timeout_kind == WatcherTimeoutKind::DiscoveryGrace =>
                    {
                        return (
                            Vec::new(),
                            false,
                            TimeoutSettlementOutcome::AbortedStillRunning,
                        );
                    }
                    Ok(_) => {
                        return (
                            Vec::new(),
                            true,
                            TimeoutSettlementOutcome::NotRunningOrMissing,
                        );
                    }
                    Err(_) => {
                        return (
                            Vec::new(),
                            clear_active_on_error,
                            TimeoutSettlementOutcome::DbError,
                        );
                    }
                }
            }
            Err(_) => {
                return (
                    Vec::new(),
                    clear_active_on_error,
                    TimeoutSettlementOutcome::DbError,
                );
            }
        };

        let completed_at = saved.completed_at.unwrap_or(now);
        let elapsed_ms = saved
            .elapsed_ms
            .unwrap_or_else(|| completed_at.saturating_sub(saved.started_at));
        let parent_turn = synthetic_parent_turn(&saved);
        let child_cmid = format!("subagent:{}", saved.subagent_id);
        let mut broadcasts: Vec<PreparedLaneBroadcast> = Vec::new();

        if let Some(frame) = persist_subagent_child_event_on_conn(
            &mut conn,
            &ws_write,
            &parent_turn,
            &saved.subagent_id,
            &saved.child_session_id,
            json!({
                "type": "error",
                "clientMessageId": child_cmid,
                "message": err_msg,
                "aborted": false,
                "outcome": "failed",
                "startedAt": saved.started_at,
                "completedAt": completed_at,
                "elapsedMs": elapsed_ms,
                "ts": completed_at,
                "errorInfo": {
                    "code": "acp_subagent_sync_timeout",
                    "retryable": false,
                    "needsReset": false,
                }
            }),
            Some(json!({
                "role": "status",
                "text": err_msg,
                "ts": completed_at,
                "kind": "error",
            })),
        ) {
            broadcasts.push(frame);
        }

        let step_count = saved.ingested_step_count.max(0) as usize;
        let card = build_public_subagent_card_json(&saved, &[], step_count);
        broadcasts.push(persist_subagent_parent_snapshot_on_conn(
            &mut conn,
            &ws_write,
            &parent_turn,
            &saved.subagent_id,
            saved.revision,
            completed_at,
            card,
        ));
        (broadcasts, true, TimeoutSettlementOutcome::Settled)
    })
    .await
    .unwrap_or((
        Vec::new(),
        clear_active_on_error,
        TimeoutSettlementOutcome::DbError,
    ));

    if clear_active {
        ws.set_subagent_active(&target.child_history_key, false);
    }
    for broadcast in broadcasts {
        broadcast.send(ws);
    }
    if clear_active {
        ws.release_subagent_coalescers(&target.child_history_key);
    }

    outcome
}

/// Performs an idempotent on-demand backfill for an AGY subagent record (for example
/// from `GET /api/subagents/{childSessionId}` after a server restart or for historical cards).
pub(crate) async fn backfill_subagent_from_disk(
    db: &StateDb,
    ws: &Arc<WebSocketHub>,
    state_dir: &Path,
    workspace_root: Option<&Path>,
    explicit_data_dirs: &[PathBuf],
    record: &SubagentSessionRecord,
) -> Option<SubagentSessionRecord> {
    if !is_agy_backfill_candidate(record) {
        return None;
    }
    let registry = ws.subagent_sync();
    let lock_key = ads_state::logical_history_key(
        &record.auth_user_id,
        &record.session_id,
        &record.child_session_id,
    );
    let lock = registry.lock_for(&lock_key);
    let guard = lock.lock().await;

    let mut state = WatcherTickState::default();
    let outcome = sync_child_once_locked(
        db,
        ws,
        state_dir,
        &record.auth_user_id,
        &record.session_id,
        &record.child_session_id,
        record.parent_upstream_session_id.as_deref(),
        workspace_root,
        explicit_data_dirs,
        None,
        &mut state,
        true,
        IDLE_CONFIRMATION_QUIET_WINDOW,
    )
    .await;
    let db_clone = db.clone();
    let auth_user_id = record.auth_user_id.clone();
    let session_id = record.session_id.clone();
    let child_session_id = record.child_session_id.clone();
    let refreshed = tokio::task::spawn_blocking(move || {
        let conn = db_clone.connect().ok()?;
        get_subagent_session(&conn, &auth_user_id, &session_id, &child_session_id)
            .ok()
            .flatten()
    })
    .await
    .ok()
    .flatten();

    // Perform the re-arm check and `set_subagent_active(true)` atomically under `sync_lock`
    // ONLY when disk discovery actually succeeded (`SyncedContinue`), so missing transcripts
    // (including pre-populated `acp_bridged` rows) never falsely arm a 60-minute watcher.
    if matches!(outcome, SyncTickOutcome::SyncedContinue)
        && let Some(live_record) = refreshed.as_ref()
        && live_record.status == "running"
    {
        ws.set_subagent_active(&live_record.child_history_key, true);
        registry.ensure_watching(
            db.clone(),
            Arc::clone(ws),
            state_dir.to_path_buf(),
            AgyWatcherTarget {
                auth_user_id: live_record.auth_user_id.clone(),
                session_id: live_record.session_id.clone(),
                child_session_id: live_record.child_session_id.clone(),
                child_history_key: live_record.child_history_key.clone(),
                parent_upstream_session_id: live_record.parent_upstream_session_id.clone(),
                workspace_root: workspace_root.map(Path::to_path_buf),
                explicit_data_dirs: explicit_data_dirs.to_vec(),
            },
        );
    }

    drop(guard);
    drop(lock);
    registry.prune_lock_if_uncontended(&lock_key);
    refreshed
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
    DbError,
    NotDiscovered {
        still_running: bool,
        already_progressed: bool,
        seen_upstream_session_id: Option<String>,
        seen_transcript_path: Option<String>,
    },
    Synced {
        discovery: AgyChildDiscovery,
        synced: Box<AgyTranscriptSyncResult>,
        file_sig: Option<TranscriptFileSignature>,
    },
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn sync_child_once(
    registry: &Arc<SubagentSyncRegistry>,
    db: &StateDb,
    ws: &Arc<WebSocketHub>,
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
        IDLE_CONFIRMATION_QUIET_WINDOW,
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
    ws: &Arc<WebSocketHub>,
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
    idle_confirmation_window: Duration,
) -> SyncTickOutcome {
    if cancel_rx.is_some_and(|rx| *rx.borrow()) {
        return SyncTickOutcome::Done;
    }

    let db_read = db.clone();
    let user = auth_user_id.to_string();
    let sess = session_id.to_string();
    let child_id = child_session_id.to_string();
    let _ = state_dir;
    let explicit_dirs_owned = explicit_data_dirs.to_vec();
    let parent_upstream_override = parent_upstream_session_id.map(str::to_string);
    let workspace_root_owned = workspace_root.map(Path::to_path_buf);
    let last_running_key_owned = tick_state.last_running_step_key.clone();
    let prev_flush_lag_ticks = tick_state.flush_lag_ticks;
    let prev_flush_lag_step_count = tick_state.flush_lag_step_count;
    let prev_idle_marker = tick_state.idle_confirmation_marker.clone();
    let prev_idle_elapsed = tick_state
        .idle_confirmation_since
        .is_some_and(|since| since.elapsed() >= idle_confirmation_window);

    // Phase 1 (offloaded to blocking pool): read DB record + discover & parse disk transcript.
    let read_phase = tokio::task::spawn_blocking(move || {
        let conn = match db_read.connect() {
            Ok(c) => c,
            Err(_) => return ReadPhaseResult::DbError,
        };
        let record = match get_subagent_session(&conn, &user, &sess, &child_id) {
            Ok(Some(record)) => record,
            Ok(None) => return ReadPhaseResult::MissingRecord,
            Err(_) => return ReadPhaseResult::DbError,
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
        drop(conn);

        let data_dirs = collect_candidate_agy_data_dirs(&explicit_dirs_owned);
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
            Some(record.title.as_str()),
            record.started_at,
            &data_dirs,
            &claimed,
        ) else {
            return ReadPhaseResult::NotDiscovered {
                still_running: record.status == "running",
                already_progressed: record.ingested_step_count > 0,
                seen_upstream_session_id: record.upstream_session_id.clone(),
                seen_transcript_path: record.transcript_path.clone(),
            };
        };

        let dedupe_initial_prompt = if child_has_user_entry {
            record.prompt.as_str()
        } else {
            ""
        };
        let file_sig = read_transcript_file_signature(&discovery.transcript_path);
        // Reserve immediate flush-lag and quiet-idle confirmation bypass for historical
        // (non-running) records during on-demand backfill. Live `running` rows always defer to
        // the background watcher's `FLUSH_LAG_GRACE_TICKS` and `IDLE_CONFIRMATION_QUIET_WINDOW`
        // (re-armed by `backfill_subagent_from_disk`), preventing a user opening a drawer during
        // a >=30s tool call from finalizing a sibling-clobbered running child.
        let (
            allow_short_step_count_finalize,
            confirmed_short_step_count,
            allow_idle_confirmation_finalize,
            confirmed_idle_step_count,
        ) = if is_on_demand_backfill {
            if record.status != "running" {
                (true, None, true, None)
            } else {
                (false, None, false, None)
            }
        } else {
            let allow_short = prev_flush_lag_ticks >= FLUSH_LAG_GRACE_TICKS;
            let confirmed_short = allow_short.then_some(prev_flush_lag_step_count).flatten();
            let file_sig_unchanged = prev_idle_marker
                .as_ref()
                .is_some_and(|m| m.file_sig.is_some() && m.file_sig == file_sig);
            let (allow_idle, confirmed_idle) = if prev_idle_elapsed && file_sig_unchanged {
                (true, prev_idle_marker.as_ref().map(|m| m.total_step_count))
            } else {
                (false, None)
            };
            (allow_short, confirmed_short, allow_idle, confirmed_idle)
        };

        let synced = sync_agy_transcript_with_options(
            &discovery.transcript_path,
            Some(&discovery.acp_dir),
            Some(&discovery.upstream_conversation_id),
            &record.subagent_id,
            &record.child_session_id,
            dedupe_initial_prompt,
            record.ingested_step_count,
            last_running_key_owned.as_deref(),
            AgyTranscriptSyncOptions {
                allow_short_step_count_finalize,
                confirmed_short_step_count,
                allow_idle_confirmation_finalize,
                confirmed_idle_step_count,
            },
        );
        ReadPhaseResult::Synced {
            discovery,
            synced: Box::new(synced),
            file_sig,
        }
    })
    .await
    .unwrap_or(ReadPhaseResult::DbError);

    let (discovery, synced, file_sig) = match read_phase {
        ReadPhaseResult::MissingRecord => {
            let child_key =
                ads_state::logical_history_key(auth_user_id, session_id, child_session_id);
            ws.set_subagent_active(&child_key, false);
            ws.release_subagent_coalescers(&child_key);
            return SyncTickOutcome::Done;
        }
        ReadPhaseResult::DbError => {
            return SyncTickOutcome::TransientError;
        }
        ReadPhaseResult::NotDiscovered {
            still_running,
            already_progressed,
            seen_upstream_session_id,
            seen_transcript_path,
        } => {
            if still_running {
                if already_progressed {
                    return SyncTickOutcome::TransientError;
                }
                return SyncTickOutcome::NotDiscoveredYet(SubagentTimeoutDiscoveryGuard {
                    expected_upstream_session_id: seen_upstream_session_id,
                    expected_transcript_path: seen_transcript_path,
                });
            }
            let child_key =
                ads_state::logical_history_key(auth_user_id, session_id, child_session_id);
            ws.set_subagent_active(&child_key, false);
            ws.release_subagent_coalescers(&child_key);
            return SyncTickOutcome::Done;
        }
        ReadPhaseResult::Synced {
            discovery,
            synced,
            file_sig,
        } => (discovery, *synced, file_sig),
    };

    let step_count_changed = tick_state
        .last_observed_step_count
        .is_some_and(|prev| prev != synced.total_step_count);
    tick_state.last_observed_step_count = Some(synced.total_step_count);

    if synced.awaiting_transcript_flush {
        tick_state.flush_lag_ticks = if step_count_changed {
            1
        } else {
            tick_state.flush_lag_ticks.saturating_add(1)
        };
        tick_state.flush_lag_step_count = Some(synced.total_step_count);
    } else if step_count_changed || !synced.awaiting_idle_confirmation {
        tick_state.flush_lag_ticks = 0;
        tick_state.flush_lag_step_count = None;
    }

    if synced.awaiting_idle_confirmation {
        let current_marker = IdleConfirmationMarker {
            total_step_count: synced.total_step_count,
            last_step_ts: synced.last_step_ts,
            file_sig,
        };
        if tick_state.idle_confirmation_marker.as_ref() != Some(&current_marker) {
            tick_state.idle_confirmation_marker = Some(current_marker);
            tick_state.idle_confirmation_since = Some(Instant::now());
        }
    } else {
        tick_state.idle_confirmation_marker = None;
        tick_state.idle_confirmation_since = None;
    }
    tick_state.last_running_step_key = synced.trailing_running_step_key.clone();

    // Check cancellation after disk I/O so we never write after a clear/delete/cancel.
    if cancel_rx.is_some_and(|rx| *rx.borrow()) {
        return SyncTickOutcome::Done;
    }

    // Phase 2 (single blocking SQLite unit): re-verify row existence (zero TOCTOU resurrection),
    // persist child events & update-only session metadata, and collect prepared WS broadcasts.
    let db_write = db.clone();
    let ws_write = Arc::clone(ws);
    let user = auth_user_id.to_string();
    let sess = session_id.to_string();
    let child_id = child_session_id.to_string();
    let parent_upstream_for_write = parent_upstream_session_id.map(str::to_string);
    let prev_fingerprint = tick_state.last_card_fingerprint.clone();

    let write_phase = tokio::task::spawn_blocking(move || {
        let mut conn = match db_write.connect() {
            Ok(c) => c,
            Err(_) => {
                return (
                    SyncTickOutcome::TransientError,
                    Vec::new(),
                    None,
                    prev_fingerprint,
                );
            }
        };
        // Re-check row existence & status right before writing: if the parent conversation
        // or project was cleared/deleted during disk I/O, abort immediately with zero writes.
        let record = match get_subagent_session(&conn, &user, &sess, &child_id) {
            Ok(Some(record)) => record,
            Ok(None) => return (SyncTickOutcome::Done, Vec::new(), Some(false), prev_fingerprint),
            Err(_) => {
                return (
                    SyncTickOutcome::TransientError,
                    Vec::new(),
                    None,
                    prev_fingerprint,
                );
            }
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
                &ws_write,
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
                        &ws_write,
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
                        &ws_write,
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
                    let card = build_public_subagent_card_json(&saved, &synced.card_steps, synced.card_step_count);
                    broadcasts.push(persist_subagent_parent_snapshot_on_conn(
                        &mut conn,
                        &ws_write,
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
                        let card = build_public_subagent_card_json(&saved, &synced.card_steps, synced.card_step_count);
                        broadcasts.push(persist_subagent_parent_snapshot_on_conn(
                            &mut conn,
                            &ws_write,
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
            return (SyncTickOutcome::Done, broadcasts, Some(false), next_fingerprint);
        }

        // Running AGY subagent: emit live parent card update when model, mode, steps, or active tool changed.
        let fp = format!(
            "{}|{}|{}|{}|{}",
            synced.latest_model.as_deref().unwrap_or(""),
            synced.active_step_summary.as_deref().unwrap_or(""),
            synced.card_steps.len(),
            synced.card_step_count,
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
                    let card = build_public_subagent_card_json(&saved, &synced.card_steps, synced.card_step_count);
                    broadcasts.push(persist_subagent_parent_snapshot_on_conn(
                        &mut conn,
                        &ws_write,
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

        (
            SyncTickOutcome::SyncedContinue,
            broadcasts,
            None,
            next_fingerprint,
        )
    })
    .await
    .unwrap_or((SyncTickOutcome::TransientError, Vec::new(), None, None));

    let (outcome, broadcasts, active_override, next_fingerprint) = write_phase;
    tick_state.last_card_fingerprint = next_fingerprint;

    let mut release_child_key = None;
    if let Some(active) = active_override {
        let child_key = ads_state::logical_history_key(auth_user_id, session_id, child_session_id);
        ws.set_subagent_active(&child_key, active);
        if !active {
            release_child_key = Some(child_key);
        }
    }

    for broadcast in broadcasts {
        broadcast.send(ws);
    }

    if let Some(child_key) = release_child_key {
        ws.release_subagent_coalescers(&child_key);
    }

    outcome
}

fn build_public_subagent_card_json(
    record: &SubagentSessionRecord,
    steps: &[Value],
    step_count: usize,
) -> Value {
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
    obj.insert("stepCount".to_string(), json!(step_count.max(steps.len())));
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

/// Resolves the host-default AGY data directories allowed for transcript lookup:
/// - When `explicit_dirs` are supplied (from the live `AgyDriver` or `RuntimeRegistry`), uses ONLY those directories.
/// - Otherwise checks host `$GEMINI_HOME/{antigravity-cli,antigravity-acp}` and `~/.gemini/{antigravity-cli,antigravity-acp}`.
pub(crate) fn collect_candidate_agy_data_dirs(explicit_dirs: &[PathBuf]) -> Vec<PathBuf> {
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

    if let Ok(gemini_home) = std::env::var("GEMINI_HOME") {
        let trimmed = gemini_home.trim();
        if !trimmed.is_empty() {
            let base = PathBuf::from(trimmed);
            push_if_new(base.join("antigravity-cli"));
            push_if_new(base.join("antigravity-acp"));
            push_if_new(base);
        }
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let gemini = home.join(".gemini");
        push_if_new(gemini.join("antigravity-cli"));
        push_if_new(gemini.join("antigravity-acp"));
    }
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ws::WebSocketConfig;
    use ads_acp::agy_transcript_path_for;
    use ads_state::{
        SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT, UpsertSubagentSession,
        upsert_subagent_session_checked,
    };

    #[tokio::test]
    async fn watcher_timeout_settles_running_session_and_backfill_rearms_live_watcher() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = StateDb::open(dir.path().join("state.db")).expect("state db");
        let ws = Arc::new(WebSocketHub::new(WebSocketConfig::default()));
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("state dir");

        let user_id = "user-1";
        let session_id = "proj-865";
        let child_timeout_id = "subagent-timeout-865";
        let child_timeout_key =
            ads_state::logical_history_key(user_id, session_id, child_timeout_id);
        let parent_key = ads_state::logical_history_key(user_id, session_id, "acopilot");
        let started_at = now_unix_millis().saturating_sub(120_000);

        {
            let conn = db.connect().expect("conn");
            upsert_subagent_session_checked(
                &conn,
                &UpsertSubagentSession {
                    child_session_id: child_timeout_id,
                    subagent_id: "call_timeout_865",
                    auth_user_id: user_id,
                    session_id,
                    parent_namespace: "web-acopilot",
                    parent_chat_session_id: "acopilot",
                    parent_logical_history_key: &parent_key,
                    parent_lane_generation: 1,
                    parent_client_message_id: "cm-865",
                    child_history_key: &child_timeout_key,
                    role: "research",
                    title: "PR Clean-Room Reviewer",
                    prompt: "Review PR #865",
                    runtime_id: Some("agy"),
                    model_id: None,
                    reasoning_effort: None,
                    read_only: true,
                    transcript_mode: SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT,
                    status: "running",
                    summary: None,
                    output: None,
                    started_at,
                    completed_at: None,
                    elapsed_ms: None,
                    upstream_session_id: None,
                    parent_upstream_session_id: None,
                    transcript_path: None,
                    background_async: true,
                    ingested_step_count: 0,
                    revision: 1,
                    updated_at: started_at + 1400,
                },
            )
            .expect("upsert timeout row");
        }
        ws.set_subagent_active(&child_timeout_key, true);

        let target = AgyWatcherTarget {
            auth_user_id: user_id.to_string(),
            session_id: session_id.to_string(),
            child_session_id: child_timeout_id.to_string(),
            child_history_key: child_timeout_key.clone(),
            parent_upstream_session_id: None,
            workspace_root: None,
            explicit_data_dirs: Vec::new(),
        };
        let empty_guard = SubagentTimeoutDiscoveryGuard::default();
        let first_outcome = settle_timed_out_watcher(
            ws.subagent_sync(),
            &db,
            &ws,
            &target,
            None,
            WatcherTimeoutKind::DiscoveryGrace,
            Some(&empty_guard),
        )
        .await;
        assert_eq!(first_outcome, TimeoutSettlementOutcome::Settled);

        assert!(!ws.is_subagent_active(&child_timeout_key));
        {
            let conn = db.connect().expect("conn");
            let settled = get_subagent_session(&conn, user_id, session_id, child_timeout_id)
                .expect("get settled")
                .expect("row exists");
            assert_eq!(settled.status, "failed");
            assert!(
                settled.elapsed_ms.unwrap_or(0) >= 100_000,
                "elapsed_ms must reflect real timeout duration, not 1.4s spawn updated_at: {:?}",
                settled.elapsed_ms
            );
            assert!(
                settled
                    .summary
                    .as_deref()
                    .is_some_and(|s| s.contains("timed out")),
                "unexpected summary: {:?}",
                settled.summary
            );
            assert_eq!(settled.revision, 2);
        }

        // Calling settle_timed_out_watcher again on an already-failed row must NOT overwrite it
        // or append a duplicate error entry to child history.
        let child_history_before = ads_state::HistoryStore::new(
            ads_state::WEB_SUBAGENT_NAMESPACE,
            ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
            ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
        )
        .get(&db.connect().expect("conn"), &child_timeout_key)
        .expect("child history")
        .len();
        let duplicate_outcome = settle_timed_out_watcher(
            ws.subagent_sync(),
            &db,
            &ws,
            &target,
            None,
            WatcherTimeoutKind::WatchLifetime,
            None,
        )
        .await;
        assert_eq!(
            duplicate_outcome,
            TimeoutSettlementOutcome::NotRunningOrMissing
        );
        {
            let conn = db.connect().expect("conn");
            let still_same = get_subagent_session(&conn, user_id, session_id, child_timeout_id)
                .expect("get still same")
                .expect("row exists");
            assert_eq!(still_same.revision, 2);
            assert_eq!(
                still_same.summary.as_deref(),
                Some(SUBAGENT_SYNC_TIMEOUT_DISCOVERY_REASON)
            );
            let child_history_after = ads_state::HistoryStore::new(
                ads_state::WEB_SUBAGENT_NAMESPACE,
                ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
                ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
            )
            .get(&conn, &child_timeout_key)
            .expect("child history after")
            .len();
            assert_eq!(child_history_before, child_history_after);
        }

        // 2. Backfill discovers a still-running AGY child (using Role == title + legacy truncated
        //    prompt), sets in_flight=true, and re-arms the live watcher.
        let acp_dir = dir.path().join("antigravity-cli");
        let parent_conv = "parent-live-865";
        let child_conv = "child-live-865";
        let parent_transcript = agy_transcript_path_for(&acp_dir, parent_conv).unwrap();
        let child_transcript = agy_transcript_path_for(&acp_dir, child_conv).unwrap();
        std::fs::create_dir_all(parent_transcript.parent().unwrap()).unwrap();
        std::fs::create_dir_all(child_transcript.parent().unwrap()).unwrap();

        let now_rfc3339 = "2026-12-11T03:00:00Z";
        let live_started_at = ads_acp::parse_agy_timestamp_ms(now_rfc3339).unwrap();
        let child_lines = [
            json!({
                "step_index": 0,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "created_at": now_rfc3339,
                "content": "<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-11T03:00:00Z sender=parent-live-865 priority=HIGH content=You are the PR reviewer.\nUnique tail check for live backfill #865.\n</SYSTEM_MESSAGE>"
            }),
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "status": "RUNNING",
                "created_at": now_rfc3339,
                "model": "gemini-4-neon-xhigh",
                "thinking": "Reading PR diff..."
            }),
        ];
        std::fs::write(
            &child_transcript,
            child_lines
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();

        let parent_lines = [
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": now_rfc3339,
                "tool_calls": [{
                    "name": "invoke_subagent",
                    "args": {
                        "TypeName": "\"research\"",
                        "Role": "\"PR Live Reviewer\"",
                        "Prompt": "\"You are the PR reviewer.\""
                    }
                }]
            }),
            json!({
                "step_index": 2,
                "type": "GENERIC",
                "status": "DONE",
                "created_at": now_rfc3339,
                "content": format!("Created the following subagent:\n{{\"conversationId\":\"{child_conv}\",\"logAbsoluteUri\":\"file://{}\"}}", child_transcript.display())
            }),
        ];
        std::fs::write(
            &parent_transcript,
            parent_lines
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();

        let child_live_id = "subagent-live-865";
        let child_live_key = ads_state::logical_history_key(user_id, session_id, child_live_id);
        let initial_live_record = {
            let conn = db.connect().expect("conn");
            upsert_subagent_session_checked(
                &conn,
                &UpsertSubagentSession {
                    child_session_id: child_live_id,
                    subagent_id: "call_live_865",
                    auth_user_id: user_id,
                    session_id,
                    parent_namespace: "web-acopilot",
                    parent_chat_session_id: "acopilot",
                    parent_logical_history_key: &parent_key,
                    parent_lane_generation: 1,
                    parent_client_message_id: "cm-865-live",
                    child_history_key: &child_live_key,
                    role: "research",
                    title: "PR Live Reviewer",
                    prompt: "[Earlier output truncated]\n\nUnique tail check for live backfill #865.",
                    runtime_id: Some("agy"),
                    model_id: None,
                    reasoning_effort: None,
                    read_only: true,
                    transcript_mode: SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT,
                    status: "running",
                    summary: None,
                    output: None,
                    started_at: live_started_at,
                    completed_at: None,
                    elapsed_ms: None,
                    upstream_session_id: None,
                    parent_upstream_session_id: Some(parent_conv),
                    transcript_path: None,
                    background_async: true,
                    ingested_step_count: 0,
                    revision: 1,
                    updated_at: live_started_at + 1200,
                },
            )
            .expect("upsert live row")
            .0
        };
        assert!(!ws.is_subagent_active(&child_live_key));

        let refreshed = backfill_subagent_from_disk(
            &db,
            &ws,
            &state_dir,
            None,
            std::slice::from_ref(&acp_dir),
            &initial_live_record,
        )
        .await
        .expect("refreshed live record");
        assert_eq!(refreshed.status, "running");
        assert_eq!(refreshed.transcript_mode, SUBAGENT_TRANSCRIPT_ACP_BRIDGED);
        assert_eq!(refreshed.upstream_session_id.as_deref(), Some(child_conv));
        assert!(
            ws.is_subagent_active(&child_live_key),
            "backfill must mark live AGY child active and re-arm watcher"
        );

        // 3. DiscoveryGrace timeout arriving after concurrent discovery must NOT fail the live
        //    child or clear its active state.
        let live_target = AgyWatcherTarget {
            auth_user_id: user_id.to_string(),
            session_id: session_id.to_string(),
            child_session_id: child_live_id.to_string(),
            child_history_key: child_live_key.clone(),
            parent_upstream_session_id: Some(parent_conv.to_string()),
            workspace_root: None,
            explicit_data_dirs: vec![acp_dir.clone()],
        };
        let live_abort_outcome = settle_timed_out_watcher(
            ws.subagent_sync(),
            &db,
            &ws,
            &live_target,
            None,
            WatcherTimeoutKind::DiscoveryGrace,
            Some(&empty_guard),
        )
        .await;
        assert_eq!(
            live_abort_outcome,
            TimeoutSettlementOutcome::AbortedStillRunning
        );
        {
            let conn = db.connect().expect("conn");
            let still_live = get_subagent_session(&conn, user_id, session_id, child_live_id)
                .expect("get still live")
                .expect("row exists");
            assert_eq!(still_live.status, "running");
            assert!(
                ws.is_subagent_active(&child_live_key),
                "DiscoveryGrace abort on already-discovered live child must preserve active=true"
            );
        }

        // 4. Cancelled watcher must NOT settle even if called directly, and sync_child_once on a
        //    missing record clears stale active_subagents state.
        ws.subagent_sync().cancel_all();
        let (cancel_tx, cancel_rx) = watch::channel(true);
        let _ = cancel_tx;
        let cancelled_outcome = settle_timed_out_watcher(
            ws.subagent_sync(),
            &db,
            &ws,
            &live_target,
            Some(&cancel_rx),
            WatcherTimeoutKind::WatchLifetime,
            None,
        )
        .await;
        assert_eq!(cancelled_outcome, TimeoutSettlementOutcome::Cancelled);
        assert_eq!(
            get_subagent_session(
                &db.connect().expect("conn"),
                user_id,
                session_id,
                child_live_id
            )
            .expect("get after cancelled settle")
            .expect("row")
            .status,
            "running"
        );

        let missing_key = ads_state::logical_history_key(user_id, session_id, "subagent-missing");
        ws.set_subagent_active(&missing_key, true);
        let mut tick_state = WatcherTickState::default();
        let missing_outcome = sync_child_once(
            ws.subagent_sync(),
            &db,
            &ws,
            &state_dir,
            user_id,
            session_id,
            "subagent-missing",
            None,
            None,
            &[],
            None,
            &mut tick_state,
            false,
        )
        .await;
        assert!(matches!(missing_outcome, SyncTickOutcome::Done));
        assert!(
            !ws.is_subagent_active(&missing_key),
            "Done on missing record must clear active_subagents"
        );
    }

    #[tokio::test]
    async fn watcher_handles_prepopulated_missing_transcript_and_aborted_discovery_grace_continuation()
     {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = StateDb::open(dir.path().join("state.db")).expect("state db");
        let ws = Arc::new(WebSocketHub::new(WebSocketConfig::default()));
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let acp_dir = dir.path().join("antigravity-cli");
        std::fs::create_dir_all(&acp_dir).expect("acp dir");

        let user_id = "user-1";
        let session_id = "proj-865-grace";
        let parent_key = ads_state::logical_history_key(user_id, session_id, "acopilot");
        let started_at = now_unix_millis().saturating_sub(100_000);

        // 1. Pre-populated `upstream_session_id` + `transcript_path` from spawn metadata (with
        //    `transcript_mode = SUBAGENT_TRANSCRIPT_ACP_BRIDGED` and `ingested_step_count = 0`,
        //    matching `AcpEventBridge`) whose file never materializes on disk must:
        //    - NOT cause `backfill_subagent_from_disk` to mark active or re-arm a watcher, and
        //    - settle `running -> failed` at DiscoveryGrace, clear `active_subagents`, and remove
        //      its watcher entry.
        let prepop_id = "subagent-prepop-missing";
        let prepop_key = ads_state::logical_history_key(user_id, session_id, prepop_id);
        let missing_path = acp_dir
            .join("brain")
            .join("conv-never-created")
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        let prepop_record = {
            let conn = db.connect().expect("conn");
            upsert_subagent_session_checked(
                &conn,
                &UpsertSubagentSession {
                    child_session_id: prepop_id,
                    subagent_id: "call_prepop_missing",
                    auth_user_id: user_id,
                    session_id,
                    parent_namespace: "web-acopilot",
                    parent_chat_session_id: "acopilot",
                    parent_logical_history_key: &parent_key,
                    parent_lane_generation: 1,
                    parent_client_message_id: "cm-prepop",
                    child_history_key: &prepop_key,
                    role: "research",
                    title: "Missing Spawn Transcript",
                    prompt: "Audit PR",
                    runtime_id: Some("agy"),
                    model_id: None,
                    reasoning_effort: None,
                    read_only: true,
                    transcript_mode: SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                    status: "running",
                    summary: None,
                    output: None,
                    started_at,
                    completed_at: None,
                    elapsed_ms: None,
                    upstream_session_id: Some("conv-never-created"),
                    parent_upstream_session_id: None,
                    transcript_path: Some(missing_path.to_string_lossy().as_ref()),
                    background_async: true,
                    ingested_step_count: 0,
                    revision: 1,
                    updated_at: started_at + 1000,
                },
            )
            .expect("upsert prepop missing")
            .0
        };
        assert!(!ws.is_subagent_active(&prepop_key));
        let prepop_backfill = backfill_subagent_from_disk(
            &db,
            &ws,
            &state_dir,
            None,
            std::slice::from_ref(&acp_dir),
            &prepop_record,
        )
        .await
        .expect("prepop backfill");
        assert_eq!(prepop_backfill.status, "running");
        assert!(
            !ws.is_subagent_active(&prepop_key),
            "backfill must not mark active when pre-populated acp_bridged transcript is missing on disk"
        );
        assert!(
            !ws.subagent_sync().has_watcher(&prepop_key),
            "backfill must not arm a watcher when pre-populated acp_bridged transcript is missing on disk"
        );

        ws.set_subagent_active(&prepop_key, true);
        ws.subagent_sync().ensure_watching_with_timeouts(
            db.clone(),
            Arc::clone(&ws),
            state_dir.clone(),
            AgyWatcherTarget {
                auth_user_id: user_id.to_string(),
                session_id: session_id.to_string(),
                child_session_id: prepop_id.to_string(),
                child_history_key: prepop_key.clone(),
                parent_upstream_session_id: None,
                workspace_root: None,
                explicit_data_dirs: vec![acp_dir.clone()],
            },
            Duration::from_millis(60),
            Duration::from_secs(10),
            Duration::from_millis(15),
        );

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let status =
                get_subagent_session(&db.connect().expect("conn"), user_id, session_id, prepop_id)
                    .expect("get prepop")
                    .expect("row")
                    .status;
            if status == "failed" && !ws.subagent_sync().has_watcher(&prepop_key) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "pre-populated missing transcript did not settle to failed and exit watcher (status={status}, has_watcher={})",
                ws.subagent_sync().has_watcher(&prepop_key)
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(!ws.is_subagent_active(&prepop_key));
        assert!(!ws.subagent_sync().has_watcher(&prepop_key));

        // 2. Concurrent metadata update racing with DiscoveryGrace: hold sync_lock so the
        //    watcher's DiscoveryGrace check sees newly populated `upstream_session_id` /
        //    `transcript_path` pointing to a live transcript, aborts settlement, stays alive
        //    (never orphaned!), discovers & syncs the child, and completes when the transcript
        //    finishes.
        let race_id = "subagent-grace-race";
        let race_key = ads_state::logical_history_key(user_id, session_id, race_id);
        let child_conv = "conv-grace-race";
        let child_transcript = agy_transcript_path_for(&acp_dir, child_conv).unwrap();
        std::fs::create_dir_all(child_transcript.parent().unwrap()).unwrap();
        let now_rfc3339 = "2026-12-11T04:00:00Z";
        std::fs::write(
            &child_transcript,
            [
                json!({
                    "step_index": 0,
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "created_at": now_rfc3339,
                    "content": "<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-11T04:00:00Z sender=parent priority=HIGH content=Audit race\n</SYSTEM_MESSAGE>"
                }),
                json!({
                    "step_index": 1,
                    "type": "PLANNER_RESPONSE",
                    "status": "RUNNING",
                    "created_at": now_rfc3339,
                    "model": "gemini-4-neon-xhigh",
                    "thinking": "Still working..."
                }),
            ]
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("\n"),
        )
        .unwrap();

        {
            let conn = db.connect().expect("conn");
            upsert_subagent_session_checked(
                &conn,
                &UpsertSubagentSession {
                    child_session_id: race_id,
                    subagent_id: "call_grace_race",
                    auth_user_id: user_id,
                    session_id,
                    parent_namespace: "web-acopilot",
                    parent_chat_session_id: "acopilot",
                    parent_logical_history_key: &parent_key,
                    parent_lane_generation: 1,
                    parent_client_message_id: "cm-race",
                    child_history_key: &race_key,
                    role: "research",
                    title: "Race Child",
                    prompt: "Audit race",
                    runtime_id: Some("agy"),
                    model_id: None,
                    reasoning_effort: None,
                    read_only: true,
                    transcript_mode: SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT,
                    status: "running",
                    summary: None,
                    output: None,
                    started_at,
                    completed_at: None,
                    elapsed_ms: None,
                    upstream_session_id: None,
                    parent_upstream_session_id: None,
                    transcript_path: None,
                    background_async: true,
                    ingested_step_count: 0,
                    revision: 1,
                    updated_at: started_at + 1000,
                },
            )
            .expect("upsert race row");
        }
        ws.set_subagent_active(&race_key, true);

        // First verify the atomic guard directly: a stale guard (`None`) aborts DiscoveryGrace
        // after a concurrent metadata write (even while still `upstream_snapshot` with 0 steps)
        // without clearing active state.
        let race_target = AgyWatcherTarget {
            auth_user_id: user_id.to_string(),
            session_id: session_id.to_string(),
            child_session_id: race_id.to_string(),
            child_history_key: race_key.clone(),
            parent_upstream_session_id: None,
            workspace_root: None,
            explicit_data_dirs: vec![acp_dir.clone()],
        };
        // Seed `conversation_summaries.db` with RUNNING initially.
        let summary_conn =
            rusqlite::Connection::open(acp_dir.join("conversation_summaries.db")).expect("agy db");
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
                    last_modified_time text NOT NULL DEFAULT ''
                );",
            )
            .expect("agy summary schema");
        summary_conn
            .execute(
                "INSERT INTO conversation_summaries (
                    conversation_id, status, agent_name, parent_conversation_id,
                    not_fully_idle, killed, step_count, last_modified_time
                 ) VALUES (?1, 'CASCADE_RUN_STATUS_RUNNING', 'research', '', 0, 0, 2, '2026-12-11 04:00:00.000+00:00')",
                rusqlite::params![child_conv],
            )
            .expect("insert running summary");

        // Hold sync_lock while starting the watcher so its first tick runs after discovery_grace
        // has elapsed AND after a concurrent ToolCallUpdate (which doesn't take sync_lock) writes
        // new metadata and calls ensure_watching (which hits the existing watcher entry).
        let sync_lock = ws.subagent_sync().lock_for(&race_key);
        let held_guard = sync_lock.lock().await;
        ws.subagent_sync().ensure_watching_with_timeouts(
            db.clone(),
            Arc::clone(&ws),
            state_dir.clone(),
            race_target.clone(),
            Duration::from_millis(50),
            Duration::from_secs(10),
            Duration::from_millis(15),
        );
        assert!(ws.subagent_sync().has_watcher(&race_key));
        tokio::time::sleep(Duration::from_millis(70)).await;
        {
            let conn = db.connect().expect("conn");
            upsert_subagent_session_checked(
                &conn,
                &UpsertSubagentSession {
                    child_session_id: race_id,
                    subagent_id: "call_grace_race",
                    auth_user_id: user_id,
                    session_id,
                    parent_namespace: "web-acopilot",
                    parent_chat_session_id: "acopilot",
                    parent_logical_history_key: &parent_key,
                    parent_lane_generation: 1,
                    parent_client_message_id: "cm-race",
                    child_history_key: &race_key,
                    role: "research",
                    title: "Race Child",
                    prompt: "Audit race",
                    runtime_id: Some("agy"),
                    model_id: None,
                    reasoning_effort: None,
                    read_only: true,
                    transcript_mode: SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT,
                    status: "running",
                    summary: None,
                    output: None,
                    started_at,
                    completed_at: None,
                    elapsed_ms: None,
                    upstream_session_id: Some(child_conv),
                    parent_upstream_session_id: None,
                    transcript_path: Some(child_transcript.to_string_lossy().as_ref()),
                    background_async: true,
                    ingested_step_count: 0,
                    revision: 2,
                    updated_at: started_at + 2000,
                },
            )
            .expect("concurrent ToolCallUpdate upsert");
        }
        // Verify that a DiscoveryGrace settlement using the pre-update guard (`None`) aborts
        // with `AbortedStillRunning` and preserves `active_subagents = true`.
        let stale_guard = SubagentTimeoutDiscoveryGuard::default();
        let abort_outcome = settle_timed_out_watcher_locked(
            &db,
            &ws,
            &race_target,
            None,
            WatcherTimeoutKind::DiscoveryGrace,
            Some(&stale_guard),
        )
        .await;
        assert_eq!(abort_outcome, TimeoutSettlementOutcome::AbortedStillRunning);
        assert!(ws.is_subagent_active(&race_key));

        // Duplicate ensure_watching while existing watcher is registered is a no-op; once
        // sync_lock releases, the existing watcher must discover the live transcript instead of
        // exiting orphaned.
        ws.subagent_sync().ensure_watching_with_timeouts(
            db.clone(),
            Arc::clone(&ws),
            state_dir.clone(),
            race_target.clone(),
            Duration::from_millis(50),
            Duration::from_secs(10),
            Duration::from_millis(15),
        );
        drop(held_guard);
        drop(sync_lock);

        // Wait for the watcher to sync the live running transcript (`acp_bridged`) and stay alive.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let row =
                get_subagent_session(&db.connect().expect("conn"), user_id, session_id, race_id)
                    .expect("get race")
                    .expect("row");
            if row.transcript_mode == SUBAGENT_TRANSCRIPT_ACP_BRIDGED {
                assert_eq!(row.status, "running");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "watcher did not sync live child after grace race: status={} mode={}",
                row.status,
                row.transcript_mode
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(ws.is_subagent_active(&race_key));
        assert!(ws.subagent_sync().has_watcher(&race_key));

        // Now complete the child transcript on disk and update `conversation_summaries.db` to
        // IDLE, confirming the still-alive watcher settles it to `completed`, clears active state,
        // and removes itself from `watchers`.
        std::fs::write(
            &child_transcript,
            [
                json!({
                    "step_index": 0,
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "created_at": now_rfc3339,
                    "content": "<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-11T04:00:00Z sender=parent priority=HIGH content=Audit race\n</SYSTEM_MESSAGE>"
                }),
                json!({
                    "step_index": 1,
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-12-11T04:00:05Z",
                    "model": "gemini-4-neon-xhigh",
                    "content": "All checks passed."
                }),
            ]
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("\n"),
        )
        .unwrap();
        summary_conn
            .execute(
                "UPDATE conversation_summaries
                 SET status = 'CASCADE_RUN_STATUS_IDLE', step_count = 2, last_modified_time = '2026-12-11 04:00:05.000+00:00'
                 WHERE conversation_id = ?1",
                rusqlite::params![child_conv],
            )
            .expect("update summary idle");

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let row =
                get_subagent_session(&db.connect().expect("conn"), user_id, session_id, race_id)
                    .expect("get completed race")
                    .expect("row");
            if row.status == "completed" && !ws.subagent_sync().has_watcher(&race_key) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "watcher did not complete child after transcript finished: status={} has_watcher={}",
                row.status,
                ws.subagent_sync().has_watcher(&race_key)
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(!ws.is_subagent_active(&race_key));
        assert!(!ws.subagent_sync().has_watcher(&race_key));

        // 3. Verify WatchLifetime settles unconditionally and clears active_subagents even on a
        //    progressed (`acp_bridged`) running row whose transcript stopped advancing.
        let watch_id = "subagent-watch-lifetime";
        let watch_key = ads_state::logical_history_key(user_id, session_id, watch_id);
        {
            let conn = db.connect().expect("conn");
            upsert_subagent_session_checked(
                &conn,
                &UpsertSubagentSession {
                    child_session_id: watch_id,
                    subagent_id: "call_watch_lifetime",
                    auth_user_id: user_id,
                    session_id,
                    parent_namespace: "web-acopilot",
                    parent_chat_session_id: "acopilot",
                    parent_logical_history_key: &parent_key,
                    parent_lane_generation: 1,
                    parent_client_message_id: "cm-watch",
                    child_history_key: &watch_key,
                    role: "research",
                    title: "Watch Lifetime Child",
                    prompt: "Long task",
                    runtime_id: Some("agy"),
                    model_id: Some("gemini-4"),
                    reasoning_effort: None,
                    read_only: true,
                    transcript_mode: SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                    status: "running",
                    summary: None,
                    output: None,
                    started_at,
                    completed_at: None,
                    elapsed_ms: None,
                    upstream_session_id: Some("conv-stalled"),
                    parent_upstream_session_id: None,
                    transcript_path: None,
                    background_async: true,
                    ingested_step_count: 2,
                    revision: 2,
                    updated_at: started_at + 5000,
                },
            )
            .expect("upsert watch lifetime row");
        }
        ws.set_subagent_active(&watch_key, true);
        ws.subagent_sync().ensure_watching_with_timeouts(
            db.clone(),
            Arc::clone(&ws),
            state_dir.clone(),
            AgyWatcherTarget {
                auth_user_id: user_id.to_string(),
                session_id: session_id.to_string(),
                child_session_id: watch_id.to_string(),
                child_history_key: watch_key.clone(),
                parent_upstream_session_id: None,
                workspace_root: None,
                explicit_data_dirs: vec![acp_dir.clone()],
            },
            Duration::from_millis(30),
            Duration::from_millis(80),
            Duration::from_millis(15),
        );

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let row =
                get_subagent_session(&db.connect().expect("conn"), user_id, session_id, watch_id)
                    .expect("get watch lifetime")
                    .expect("row");
            if row.status == "failed" && !ws.subagent_sync().has_watcher(&watch_key) {
                assert_eq!(
                    row.summary.as_deref(),
                    Some(SUBAGENT_SYNC_TIMEOUT_WATCH_REASON)
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "WatchLifetime did not settle progressed row: status={} has_watcher={}",
                row.status,
                ws.subagent_sync().has_watcher(&watch_key)
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(!ws.is_subagent_active(&watch_key));
        assert!(!ws.subagent_sync().has_watcher(&watch_key));
    }

    #[tokio::test]
    async fn watcher_completes_idle_not_fully_idle_child_after_parent_send_message_and_keeps_undelivered_running()
     {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = StateDb::open(dir.path().join("state.db")).expect("state db");
        let ws = Arc::new(WebSocketHub::new(WebSocketConfig::default()));
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let acp_dir = dir.path().join("antigravity-cli");
        std::fs::create_dir_all(&acp_dir).expect("acp dir");

        let parent_conv = "parent-conv-870-sync";
        let delivered_conv = "child-conv-870-sync-done";
        let waiting_conv = "child-conv-870-sync-wait";

        let summary_conn =
            rusqlite::Connection::open(acp_dir.join("conversation_summaries.db")).expect("db");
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
            .expect("schema");
        summary_conn
            .execute(
                "INSERT INTO conversation_summaries (
                    conversation_id, status, agent_name, parent_conversation_id,
                    not_fully_idle, killed, step_count, last_modified_time
                 ) VALUES
                   (?1, 'CASCADE_RUN_STATUS_IDLE', 'research', ?3, 1, 0, 5, '2026-12-12 06:14:23.000+00:00'),
                   (?2, 'CASCADE_RUN_STATUS_IDLE', 'research', ?3, 1, 0, 3, '2026-12-12 06:14:23.000+00:00')",
                rusqlite::params![delivered_conv, waiting_conv, parent_conv],
            )
            .expect("seed summaries");
        drop(summary_conn);

        let delivered_transcript = agy_transcript_path_for(&acp_dir, delivered_conv).unwrap();
        let waiting_transcript = agy_transcript_path_for(&acp_dir, waiting_conv).unwrap();
        std::fs::create_dir_all(delivered_transcript.parent().unwrap()).unwrap();
        std::fs::create_dir_all(waiting_transcript.parent().unwrap()).unwrap();

        let started_ts = "2026-12-12T06:05:28Z";
        let started_at = ads_acp::parse_agy_timestamp_ms(started_ts).unwrap();
        let write_steps = |path: &Path, steps: &[Value]| {
            std::fs::write(
                path,
                steps
                    .iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .unwrap();
        };

        write_steps(
            &delivered_transcript,
            &[
                json!({
                    "step_index": 0,
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "created_at": started_ts,
                    "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp={started_ts} sender={parent_conv} priority=HIGH content=Audit PR #869\n</SYSTEM_MESSAGE>")
                }),
                json!({
                    "step_index": 1,
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:08:50Z",
                    "model": "gemini-4-neon-xhigh",
                    "tool_calls": [{ "name": "run_command", "args": { "CommandLine": "\"grep -rn USER_REQUEST rust-server/\"" } }]
                }),
                json!({
                    "step_index": 2,
                    "type": "GENERIC",
                    "status": "RUNNING",
                    "created_at": "2026-12-12T06:08:54Z",
                    "content": format!("Tool is running as a background task with task id: {delivered_conv}/task-2")
                }),
                json!({
                    "step_index": 3,
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:14:20Z",
                    "model": "gemini-4-neon-xhigh",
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
                    "type": "GENERIC",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:14:23Z",
                    "content": format!("Message sent to \"{parent_conv}\".")
                }),
            ],
        );

        write_steps(
            &waiting_transcript,
            &[
                json!({
                    "step_index": 0,
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "created_at": started_ts,
                    "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp={started_ts} sender={parent_conv} priority=HIGH content=Run test suite\n</SYSTEM_MESSAGE>")
                }),
                json!({
                    "step_index": 1,
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:08:50Z",
                    "model": "gemini-4-neon-xhigh",
                    "tool_calls": [{ "name": "run_command", "args": { "CommandLine": "\"cargo test\"" } }]
                }),
                json!({
                    "step_index": 2,
                    "type": "GENERIC",
                    "status": "RUNNING",
                    "created_at": "2026-12-12T06:08:55Z",
                    "content": format!("Tool is running as a background task with task id: {waiting_conv}/task-2")
                }),
            ],
        );

        let user_id = "user-1";
        let session_id = "proj-870";
        let parent_key = ads_state::logical_history_key(user_id, session_id, "acopilot");
        let delivered_child_id = "subagent-870-delivered";
        let delivered_child_key =
            ads_state::logical_history_key(user_id, session_id, delivered_child_id);
        let waiting_child_id = "subagent-870-waiting";
        let waiting_child_key =
            ads_state::logical_history_key(user_id, session_id, waiting_child_id);
        {
            let conn = db.connect().expect("conn");
            upsert_subagent_session_checked(
                &conn,
                &UpsertSubagentSession {
                    child_session_id: delivered_child_id,
                    subagent_id: "call_870_done",
                    auth_user_id: user_id,
                    session_id,
                    parent_namespace: "web-acopilot",
                    parent_chat_session_id: "acopilot",
                    parent_logical_history_key: &parent_key,
                    parent_lane_generation: 1,
                    parent_client_message_id: "cm-870-done",
                    child_history_key: &delivered_child_key,
                    role: "research",
                    title: "Reviewer",
                    prompt: "Audit PR #869",
                    runtime_id: Some("agy"),
                    model_id: None,
                    reasoning_effort: None,
                    read_only: true,
                    transcript_mode: SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT,
                    status: "running",
                    summary: None,
                    output: None,
                    started_at,
                    completed_at: None,
                    elapsed_ms: None,
                    upstream_session_id: Some(delivered_conv),
                    parent_upstream_session_id: Some(parent_conv),
                    transcript_path: Some(&delivered_transcript.to_string_lossy()),
                    background_async: true,
                    ingested_step_count: 0,
                    revision: 1,
                    updated_at: started_at + 1000,
                },
            )
            .expect("seed delivered child");
            upsert_subagent_session_checked(
                &conn,
                &UpsertSubagentSession {
                    child_session_id: waiting_child_id,
                    subagent_id: "call_870_wait",
                    auth_user_id: user_id,
                    session_id,
                    parent_namespace: "web-acopilot",
                    parent_chat_session_id: "acopilot",
                    parent_logical_history_key: &parent_key,
                    parent_lane_generation: 1,
                    parent_client_message_id: "cm-870-wait",
                    child_history_key: &waiting_child_key,
                    role: "research",
                    title: "Test Runner",
                    prompt: "Run test suite",
                    runtime_id: Some("agy"),
                    model_id: None,
                    reasoning_effort: None,
                    read_only: true,
                    transcript_mode: SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT,
                    status: "running",
                    summary: None,
                    output: None,
                    started_at,
                    completed_at: None,
                    elapsed_ms: None,
                    upstream_session_id: Some(waiting_conv),
                    parent_upstream_session_id: Some(parent_conv),
                    transcript_path: Some(&waiting_transcript.to_string_lossy()),
                    background_async: true,
                    ingested_step_count: 0,
                    revision: 1,
                    updated_at: started_at + 1000,
                },
            )
            .expect("seed waiting child");
        }

        // Delivered child transitions to `completed` via watcher and unblocks parent watchdog query.
        ws.set_subagent_active(&delivered_child_key, true);
        ws.subagent_sync().ensure_watching_with_timeouts(
            db.clone(),
            Arc::clone(&ws),
            state_dir.clone(),
            AgyWatcherTarget {
                auth_user_id: user_id.to_string(),
                session_id: session_id.to_string(),
                child_session_id: delivered_child_id.to_string(),
                child_history_key: delivered_child_key.clone(),
                parent_upstream_session_id: Some(parent_conv.to_string()),
                workspace_root: None,
                explicit_data_dirs: vec![acp_dir.clone()],
            },
            Duration::from_secs(5),
            Duration::from_secs(10),
            Duration::from_millis(15),
        );

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let conn = db.connect().expect("conn");
            let row = get_subagent_session(&conn, user_id, session_id, delivered_child_id)
                .expect("get delivered")
                .expect("row");
            if row.status == "completed" && !ws.subagent_sync().has_watcher(&delivered_child_key) {
                assert!(
                    row.output
                        .as_deref()
                        .is_some_and(|out| out.contains("PASS")),
                    "expected delivered report output: {:?}",
                    row.output
                );
                let bg = ads_state::background_subagent_activity_for_parent_turn(
                    &conn,
                    user_id,
                    session_id,
                    &parent_key,
                    "cm-870-done",
                )
                .expect("bg activity");
                assert!(
                    !bg.has_running,
                    "completed child must release has_running for parent PostOutputSilence watchdog"
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "delivered not_fully_idle child did not complete: status={} has_watcher={}",
                row.status,
                ws.subagent_sync().has_watcher(&delivered_child_key)
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(!ws.is_subagent_active(&delivered_child_key));

        // Undelivered child (waiting on its own background task) stays `running`.
        let mut tick_state = WatcherTickState::default();
        let outcome = sync_child_once(
            ws.subagent_sync(),
            &db,
            &ws,
            &state_dir,
            user_id,
            session_id,
            waiting_child_id,
            Some(parent_conv),
            None,
            std::slice::from_ref(&acp_dir),
            None,
            &mut tick_state,
            false,
        )
        .await;
        assert!(matches!(outcome, SyncTickOutcome::SyncedContinue));
        let conn = db.connect().expect("conn");
        let waiting_row = get_subagent_session(&conn, user_id, session_id, waiting_child_id)
            .expect("get waiting")
            .expect("row");
        assert_eq!(waiting_row.status, "running");
        let waiting_bg = ads_state::background_subagent_activity_for_parent_turn(
            &conn,
            user_id,
            session_id,
            &parent_key,
            "cm-870-wait",
        )
        .expect("waiting bg activity");
        assert!(waiting_bg.has_running);
    }

    #[tokio::test]
    async fn watcher_survives_stale_cross_process_summary_overwrite_and_confirms_quiet_outputless_idle()
     {
        let temp = tempfile::tempdir().expect("tempdir");
        let db = StateDb::open(temp.path().join("state.db")).expect("state db");
        let ws = Arc::new(WebSocketHub::new(WebSocketConfig::default()));
        let state_dir = temp.path().join("state");
        let acp_dir = temp.path().join("antigravity-cli");
        std::fs::create_dir_all(&acp_dir).expect("mkdir acp");

        let parent_conv = "parent-conv-873";
        let clobbered_conv = "child-conv-873-clobbered";
        let same_step_conv = "child-conv-873-same-step";
        let aborted_conv = "child-conv-873-aborted";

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
            .expect("schema");
        summary_conn
            .execute(
                "INSERT INTO conversation_summaries (
                    conversation_id, status, agent_name, parent_conversation_id,
                    not_fully_idle, killed, step_count, last_modified_time
                 ) VALUES
                   (?1, 'CASCADE_RUN_STATUS_IDLE', 'research', ?4, 0, 0, 2, '2026-12-13 19:18:20.000+00:00'),
                   (?2, 'CASCADE_RUN_STATUS_IDLE', 'research', ?4, 0, 0, 3, '2026-12-13 19:22:06.000+00:00'),
                   (?3, 'CASCADE_RUN_STATUS_IDLE', 'research', ?4, 0, 0, 4, '2026-12-13 19:22:06.000+00:00')",
                rusqlite::params![clobbered_conv, same_step_conv, aborted_conv, parent_conv],
            )
            .expect("insert summary rows");

        let make_transcript = |conv_id: &str| -> PathBuf {
            let logs = acp_dir
                .join("brain")
                .join(conv_id)
                .join(".system_generated")
                .join("logs");
            std::fs::create_dir_all(&logs).expect("mkdir logs");
            logs.join("transcript.jsonl")
        };
        let write_lines = |path: &Path, lines: &[Value]| {
            std::fs::write(
                path,
                lines
                    .iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .expect("write transcript");
        };

        let clobbered_path = make_transcript(clobbered_conv);
        let mut clobbered_steps = vec![
            json!({
                "step_index": 0,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "created_at": "2026-12-13T19:18:16Z",
                "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-13T19:18:16Z sender={parent_conv} priority=HIGH content=Audit clobbered\n</SYSTEM_MESSAGE>")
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
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-13T19:22:01Z",
                "model": "gemini-4-neon-high",
                "tool_calls": [{ "name": "run_command", "args": { "CommandLine": "\"npm test\"" } }]
            }),
            json!({
                "step_index": 4,
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-13T19:22:05Z",
                "content": "Command exited with code 0."
            }),
        ];
        write_lines(&clobbered_path, &clobbered_steps);

        let same_step_path = make_transcript(same_step_conv);
        let mut same_step_lines = vec![
            json!({
                "step_index": 0,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "created_at": "2026-12-13T19:22:00Z",
                "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-13T19:22:00Z sender={parent_conv} priority=HIGH content=Audit same step\n</SYSTEM_MESSAGE>")
            }),
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-13T19:22:02Z",
                "model": "gemini-4-neon-high",
                "tool_calls": [{ "name": "run_command", "args": { "CommandLine": "\"git diff\"" } }]
            }),
            json!({
                "step_index": 2,
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-13T19:22:05Z",
                "content": "Command exited with code 0."
            }),
        ];
        write_lines(&same_step_path, &same_step_lines);

        let aborted_path = make_transcript(aborted_conv);
        write_lines(&aborted_path, &same_step_lines);

        let user_id = "user-873";
        let session_id = "proj-873";
        let parent_key = ads_state::logical_history_key(user_id, session_id, "acopilot");
        let started_at = now_unix_millis().saturating_sub(10_000);

        let seed_child = |child_id: &str,
                          subagent_id: &str,
                          cmid: &str,
                          conv_id: &str,
                          path: &Path|
         -> SubagentSessionRecord {
            let child_key = ads_state::logical_history_key(user_id, session_id, child_id);
            let conn = db.connect().expect("conn");
            upsert_subagent_session_checked(
                &conn,
                &UpsertSubagentSession {
                    child_session_id: child_id,
                    subagent_id,
                    auth_user_id: user_id,
                    session_id,
                    parent_namespace: "web-acopilot",
                    parent_chat_session_id: "main",
                    parent_logical_history_key: &parent_key,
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
                    transcript_mode: SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                    status: "running",
                    summary: None,
                    output: None,
                    started_at,
                    completed_at: None,
                    elapsed_ms: None,
                    upstream_session_id: Some(conv_id),
                    parent_upstream_session_id: Some(parent_conv),
                    transcript_path: Some(&path.to_string_lossy()),
                    background_async: true,
                    ingested_step_count: 0,
                    revision: 1,
                    updated_at: started_at,
                },
            )
            .expect("seed child")
            .0
        };

        let clobbered_id = "subagent-873-clobbered";
        let clobbered_key = ads_state::logical_history_key(user_id, session_id, clobbered_id);
        let clobbered_rec = seed_child(
            clobbered_id,
            "call_873_clobbered",
            "cm-873-clobbered",
            clobbered_conv,
            &clobbered_path,
        );

        let same_step_id = "subagent-873-same-step";
        let same_step_key = ads_state::logical_history_key(user_id, session_id, same_step_id);
        let same_step_rec = seed_child(
            same_step_id,
            "call_873_same_step",
            "cm-873-same-step",
            same_step_conv,
            &same_step_path,
        );

        let aborted_id = "subagent-873-aborted";
        let aborted_key = ads_state::logical_history_key(user_id, session_id, aborted_id);
        seed_child(
            aborted_id,
            "call_873_aborted",
            "cm-873-aborted",
            aborted_conv,
            &aborted_path,
        );

        // 1. On-demand backfill while running must NOT finalize either clobbered or same-step
        //    clobbered children, even when `transcript.jsonl`'s mtime is older than
        //    `IDLE_CONFIRMATION_QUIET_WINDOW` (for example, during a >=30s tool call).
        let old_mtime = std::time::SystemTime::now()
            .checked_sub(IDLE_CONFIRMATION_QUIET_WINDOW + Duration::from_secs(90))
            .expect("old mtime");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&same_step_path)
            .expect("open same_step_path")
            .set_modified(old_mtime)
            .expect("set old mtime");

        let bf_clobbered = backfill_subagent_from_disk(
            &db,
            &ws,
            &state_dir,
            None,
            std::slice::from_ref(&acp_dir),
            &clobbered_rec,
        )
        .await
        .expect("backfill clobbered");
        assert_eq!(bf_clobbered.status, "running");
        assert_eq!(bf_clobbered.ingested_step_count, 5);
        ws.subagent_sync()
            .cancel_for_keys(std::slice::from_ref(&clobbered_key));

        let bf_same = backfill_subagent_from_disk(
            &db,
            &ws,
            &state_dir,
            None,
            std::slice::from_ref(&acp_dir),
            &same_step_rec,
        )
        .await
        .expect("backfill same step");
        assert_eq!(
            bf_same.status, "running",
            "on-demand backfill on a running child must not bypass quiet confirmation even when mtime > 30s"
        );
        ws.subagent_sync()
            .cancel_for_keys(std::slice::from_ref(&same_step_key));

        // 2. Live watcher on clobbered child stays `running` across quiet duration, ingests new
        //    steps, and completes once the child genuinely finishes.
        ws.set_subagent_active(&clobbered_key, true);
        ws.subagent_sync().ensure_watching_with_idle_window(
            db.clone(),
            Arc::clone(&ws),
            state_dir.clone(),
            AgyWatcherTarget {
                auth_user_id: user_id.to_string(),
                session_id: session_id.to_string(),
                child_session_id: clobbered_id.to_string(),
                child_history_key: clobbered_key.clone(),
                parent_upstream_session_id: Some(parent_conv.to_string()),
                workspace_root: None,
                explicit_data_dirs: vec![acp_dir.clone()],
            },
            Duration::from_secs(5),
            Duration::from_secs(30),
            Duration::from_millis(20),
            Duration::from_millis(120),
        );
        tokio::time::sleep(Duration::from_millis(220)).await;
        {
            let conn = db.connect().expect("conn");
            let row = get_subagent_session(&conn, user_id, session_id, clobbered_id)
                .expect("get clobbered")
                .expect("row");
            assert_eq!(
                row.status, "running",
                "clobbered stale-summary child must stay running even past idle confirmation window"
            );
            let bg = ads_state::background_subagent_activity_for_parent_turn(
                &conn,
                user_id,
                session_id,
                &parent_key,
                "cm-873-clobbered",
            )
            .expect("bg");
            assert!(bg.has_running);
        }

        // Child appends final reply and refreshes summary DB -> completes promptly.
        clobbered_steps.push(json!({
            "step_index": 5,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-13T19:23:00Z",
            "model": "gemini-4-neon-high",
            "content": "Verdict: PASS"
        }));
        write_lines(&clobbered_path, &clobbered_steps);
        summary_conn
            .execute(
                "UPDATE conversation_summaries SET step_count = 6, last_modified_time = '2026-12-13 19:23:01.000+00:00' WHERE conversation_id = ?1",
                rusqlite::params![clobbered_conv],
            )
            .expect("refresh clobbered summary");

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let conn = db.connect().expect("conn");
            let row = get_subagent_session(&conn, user_id, session_id, clobbered_id)
                .expect("get clobbered done")
                .expect("row");
            if row.status == "completed" && !ws.subagent_sync().has_watcher(&clobbered_key) {
                assert_eq!(row.output.as_deref(), Some("Verdict: PASS"));
                break;
            }
            assert!(
                Instant::now() < deadline,
                "clobbered child did not complete after finishing: status={}",
                row.status
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        // 3. Same-step clobber holds during quiet window and resets when transcript grows.
        ws.set_subagent_active(&same_step_key, true);
        ws.subagent_sync().ensure_watching_with_idle_window(
            db.clone(),
            Arc::clone(&ws),
            state_dir.clone(),
            AgyWatcherTarget {
                auth_user_id: user_id.to_string(),
                session_id: session_id.to_string(),
                child_session_id: same_step_id.to_string(),
                child_history_key: same_step_key.clone(),
                parent_upstream_session_id: Some(parent_conv.to_string()),
                workspace_root: None,
                explicit_data_dirs: vec![acp_dir.clone()],
            },
            Duration::from_secs(5),
            Duration::from_secs(30),
            Duration::from_millis(20),
            Duration::from_millis(600),
        );
        tokio::time::sleep(Duration::from_millis(120)).await;
        {
            let conn = db.connect().expect("conn");
            let row = get_subagent_session(&conn, user_id, session_id, same_step_id)
                .expect("get same step")
                .expect("row");
            assert_eq!(row.status, "running");
        }
        // Append step 3 before quiet window expires -> now summary step_count (3) < total (4),
        // so child ingests step 3 and stays `running` indefinitely even well past idle window.
        same_step_lines.push(json!({
            "step_index": 3,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-13T19:22:10Z",
            "model": "gemini-4-neon-high",
            "tool_calls": [{ "name": "read_file", "args": { "Path": "\"src/app.ts\"" } }]
        }));
        write_lines(&same_step_path, &same_step_lines);
        let growth_deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let conn = db.connect().expect("conn");
            let row = get_subagent_session(&conn, user_id, session_id, same_step_id)
                .expect("get same step after growth")
                .expect("row");
            assert_eq!(row.status, "running");
            if row.ingested_step_count == 4 {
                break;
            }
            assert!(
                Instant::now() < growth_deadline,
                "watcher did not ingest appended step 3: ingested_step_count={}",
                row.ingested_step_count
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        tokio::time::sleep(Duration::from_millis(700)).await;
        {
            let conn = db.connect().expect("conn");
            let row = get_subagent_session(&conn, user_id, session_id, same_step_id)
                .expect("get same step past idle window")
                .expect("row");
            assert_eq!(row.status, "running");
            assert_eq!(row.ingested_step_count, 4);
        }
        ws.subagent_sync()
            .cancel_for_keys(std::slice::from_ref(&same_step_key));

        // 4. Genuinely aborted output-less child (`db_steps = 4 > file_lines = 3`, fresh lmt,
        //    zero further writes): flush-lag grace + quiet-stability window must NOT ping-pong
        //    and must settle cleanly to `completed`.
        ws.set_subagent_active(&aborted_key, true);
        ws.subagent_sync().ensure_watching_with_idle_window(
            db.clone(),
            Arc::clone(&ws),
            state_dir.clone(),
            AgyWatcherTarget {
                auth_user_id: user_id.to_string(),
                session_id: session_id.to_string(),
                child_session_id: aborted_id.to_string(),
                child_history_key: aborted_key.clone(),
                parent_upstream_session_id: Some(parent_conv.to_string()),
                workspace_root: None,
                explicit_data_dirs: vec![acp_dir.clone()],
            },
            Duration::from_secs(5),
            Duration::from_secs(30),
            Duration::from_millis(20),
            Duration::from_millis(120),
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let conn = db.connect().expect("conn");
            let row = get_subagent_session(&conn, user_id, session_id, aborted_id)
                .expect("get aborted")
                .expect("row");
            if row.status == "completed" && !ws.subagent_sync().has_watcher(&aborted_key) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "quiet output-less aborted child did not settle: status={} has_watcher={}",
                row.status,
                ws.subagent_sync().has_watcher(&aborted_key)
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(!ws.is_subagent_active(&aborted_key));
    }
}
