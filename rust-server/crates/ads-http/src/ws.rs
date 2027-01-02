use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ads_contract::sync::SyncEventRow;
use ads_contract::ws::HistoryEntry;
use ads_runtime::LaneTurn;
use ads_state::{
    AppendSyncEvent, CancelPromptInput, DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
    DEFAULT_HISTORY_MAX_TEXT_LENGTH, EnqueuePromptInput, HistoryStore, IndexedHistoryEntry,
    PromotePromptInput, PromptHistoryStatus, PromptQueueCancelReason, PromptQueueEntry,
    PromptQueueLane, PromptQueuePromoteReason, PromptQueueStatus, PromptQueueStore,
    REASONING_EFFORTS, ReconcilePromptIdentitiesInput, SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT,
    StateDb, StateError, SyncEventStore, UpdateWebProject, UpsertSubagentSession,
    WEB_SUBAGENT_NAMESPACE, bump_lane_generation, delete_subagent_sessions_for_parent,
    finalize_running_subagent_sessions_for_parent_turn, get_lane_generation, get_subagent_session,
    get_web_project, initialize_model_services, is_subagent_chat_session_id, lane_history_keys,
    logical_history_key, resolve_conversation_model, subagent_chat_session_id, update_web_project,
    upsert_subagent_session_checked,
};
use axum::body::Bytes;
use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, Uri};
use axum::response::{IntoResponse, Response};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::command::{
    ParsedCommandRequest, default_user_cwd, is_blocked_user_slash_command, parse_command_request,
    run_ads_command_line, set_user_cwd,
};
use crate::command_snapshot::CommandSnapshotCoalescer;
use crate::delta_stream::{DeltaStreamCoalescer, DeltaStreamIdentity};
use crate::origin::is_origin_allowed_for_request;
use crate::routes::{PeerIp, require_session};
use crate::{ApiError, AppState};

const DEFAULT_MAX_CLIENTS: usize = 32;
const DEFAULT_PING_INTERVAL_MS: u64 = 30_000;
const DEFAULT_MAX_MISSED_PONGS: u32 = 6;
const DEFAULT_MAX_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_OUTBOUND_QUEUE_CAPACITY: usize = 256;
const OVERFLOW_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
pub const OUTBOUND_QUEUE_OVERFLOW_CLOSE_CODE: u16 = 4429;
const ACTIONS_NAMESPACE: &str = "web-actions";
const ACOPILOT_NAMESPACE: &str = "web-acopilot";
const SUBAGENT_NAMESPACE: &str = WEB_SUBAGENT_NAMESPACE;
const DEFAULT_CHAT_SESSION_ID: &str = "main";
const ACOPILOT_CHAT_SESSION_ID: &str = "acopilot";
const WEB_USER_ID_PREFIX: i64 = 0x7000_0000_0000;

fn workspace_cache_key(auth_user_id: &str, session_id: &str) -> String {
    format!("{}::{}", auth_user_id.trim(), session_id.trim())
}

#[derive(Debug, Clone)]
pub struct WebSocketConfig {
    pub max_clients: usize,
    pub ping_interval_ms: u64,
    pub max_missed_pongs: u32,
    pub max_payload_bytes: usize,
    pub outbound_queue_capacity: usize,
}

impl Default for WebSocketConfig {
    fn default() -> Self {
        Self {
            max_clients: DEFAULT_MAX_CLIENTS,
            ping_interval_ms: DEFAULT_PING_INTERVAL_MS,
            max_missed_pongs: DEFAULT_MAX_MISSED_PONGS,
            max_payload_bytes: DEFAULT_MAX_PAYLOAD_BYTES,
            outbound_queue_capacity: DEFAULT_OUTBOUND_QUEUE_CAPACITY,
        }
    }
}

impl WebSocketConfig {
    pub fn from_env() -> Self {
        let max_clients = env_value("ADS_WEB_MAX_CLIENTS");
        let ping_interval = env_value("ADS_WEB_WS_PING_INTERVAL_MS");
        let max_missed_pongs = env_value("ADS_WEB_WS_MAX_MISSED_PONGS");
        let max_payload = env_value("ADS_WEB_WS_MAX_PAYLOAD_BYTES");
        let outbound_queue_capacity = env_value("ADS_WEB_WS_OUTBOUND_QUEUE_CAPACITY");
        Self {
            max_clients: normalize_env_integer(
                max_clients.as_deref(),
                DEFAULT_MAX_CLIENTS as f64,
                1.0,
            ) as usize,
            ping_interval_ms: normalize_env_number(
                ping_interval.as_deref(),
                DEFAULT_PING_INTERVAL_MS as f64,
                0.0,
            ) as u64,
            max_missed_pongs: normalize_env_integer(
                max_missed_pongs.as_deref(),
                f64::from(DEFAULT_MAX_MISSED_PONGS),
                0.0,
            ) as u32,
            max_payload_bytes: normalize_env_integer(
                max_payload.as_deref(),
                DEFAULT_MAX_PAYLOAD_BYTES as f64,
                1024.0,
            ) as usize,
            outbound_queue_capacity: normalize_env_integer(
                outbound_queue_capacity.as_deref(),
                DEFAULT_OUTBOUND_QUEUE_CAPACITY as f64,
                1.0,
            ) as usize,
        }
    }
}

#[derive(Debug, Default)]
pub struct WebSocketMetrics {
    pub outbound_queue_overflows: AtomicU64,
    pub slow_client_disconnects: AtomicU64,
}

impl WebSocketMetrics {
    pub fn snapshot(&self) -> WebSocketMetricsSnapshot {
        WebSocketMetricsSnapshot {
            outbound_queue_overflows: self.outbound_queue_overflows.load(Ordering::Relaxed),
            slow_client_disconnects: self.slow_client_disconnects.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebSocketMetricsSnapshot {
    pub outbound_queue_overflows: u64,
    pub slow_client_disconnects: u64,
}

const DEFAULT_HISTORY_BOOTSTRAP_LIMIT: usize = 40;
const DEFAULT_HISTORY_PAGE_LIMIT: usize = 40;
const MAX_HISTORY_PAGE_LIMIT: usize = 100;
const MAX_TURN_ALIGNMENT_LOOKBACK: usize = 10;

#[derive(Debug, Clone, Copy)]
struct HistoryConfig {
    max_entries_per_session: usize,
    max_text_length: usize,
    bootstrap_limit: usize,
}

impl HistoryConfig {
    fn from_env() -> Self {
        let max_entries = env_value("ADS_HISTORY_MAX_ENTRIES_PER_SESSION");
        let max_text_length = env_value("ADS_HISTORY_MAX_TEXT_LENGTH");
        let bootstrap_limit = env_value("ADS_HISTORY_BOOTSTRAP_LIMIT");
        let max_entries_per_session = normalize_env_integer(
            max_entries.as_deref(),
            DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION as f64,
            1.0,
        ) as usize;
        let resolved_bootstrap_limit = normalize_env_integer(
            bootstrap_limit.as_deref(),
            DEFAULT_HISTORY_BOOTSTRAP_LIMIT as f64,
            1.0,
        ) as usize;
        Self {
            max_entries_per_session,
            max_text_length: normalize_env_integer(
                max_text_length.as_deref(),
                DEFAULT_HISTORY_MAX_TEXT_LENGTH as f64,
                1.0,
            ) as usize,
            bootstrap_limit: resolved_bootstrap_limit.min(max_entries_per_session),
        }
    }
}

#[derive(Debug, Clone)]
struct LaneBinding {
    auth_user_id: String,
    session_id: String,
    chat_session_id: String,
    namespace: String,
    logical_history_key: String,
    generation: i64,
    history_key: String,
}

impl LaneBinding {
    fn new(
        auth_user_id: impl Into<String>,
        session_id: impl Into<String>,
        chat_session_id: impl Into<String>,
        logical_history_key: impl Into<String>,
        generation: i64,
    ) -> Self {
        let auth_user_id = auth_user_id.into();
        let session_id = session_id.into();
        let chat_session_id = chat_session_id.into();
        let logical_history_key = logical_history_key.into();
        let generation = generation.max(1);
        let history_key = history_key_for_generation(&logical_history_key, generation);
        Self {
            namespace: resolve_namespace(&chat_session_id).to_string(),
            auth_user_id,
            session_id,
            chat_session_id,
            logical_history_key,
            generation,
            history_key,
        }
    }

    fn with_generation(&self, generation: i64) -> Self {
        Self::new(
            self.auth_user_id.clone(),
            self.session_id.clone(),
            self.chat_session_id.clone(),
            self.logical_history_key.clone(),
            generation,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClearHistoryScope {
    Lane,
    Shared,
}

impl ClearHistoryScope {
    fn as_str(self) -> &'static str {
        match self {
            Self::Lane => "lane",
            Self::Shared => "shared",
        }
    }
}

pub(crate) fn subagent_history_store() -> HistoryStore {
    let config = HistoryConfig::from_env();
    HistoryStore::new(
        SUBAGENT_NAMESPACE,
        config.max_entries_per_session,
        config.max_text_length,
    )
}

#[derive(Debug, Clone)]
enum ControlEvent {
    Reset(ResetEvent),
    SwitchChat {
        chat_session_id: String,
        generation: i64,
    },
    Frame(Value),
    AgentsSnapshot(Value),
    LaneFrame {
        chat_session_id: String,
        generation: i64,
        frame: Value,
    },
    Close {
        code: u16,
        reason: String,
    },
}

#[derive(Debug, Clone)]
struct ResetEvent {
    payload: Value,
    lane_generations: HashMap<String, i64>,
}

#[derive(Debug, Clone)]
struct ConnectionRegistration {
    physical_id: String,
    auth_user_id: String,
    session_id: String,
    chat_session_id: String,
    logical_history_key: String,
    workspace_root: Option<String>,
    workspace_cwd: PathBuf,
    generation: i64,
    lane_index: usize,
    sender: tokio::sync::mpsc::Sender<(usize, ControlEvent)>,
    overflow_notify: tokio::sync::watch::Sender<bool>,
}

#[derive(Debug, Clone)]
struct OutboundTarget {
    lane_index: usize,
    sender: tokio::sync::mpsc::Sender<(usize, ControlEvent)>,
    overflow_notify: tokio::sync::watch::Sender<bool>,
}

#[derive(Debug, Clone)]
struct CachedWorkspace {
    cwd: PathBuf,
    connections: usize,
}

#[derive(Debug)]
struct ResetBarrier {
    count: usize,
    done: tokio::sync::watch::Sender<bool>,
}

#[derive(Debug)]
struct CommandCancel {
    token: u64,
    cancelled: tokio::sync::watch::Sender<bool>,
}

struct ResetBarrierGuard {
    hub: Arc<WebSocketHub>,
    key: String,
}

impl Drop for ResetBarrierGuard {
    fn drop(&mut self) {
        self.hub.release_reset_barrier(&self.key);
    }
}

struct CommandCancelGuard {
    hub: Arc<WebSocketHub>,
    key: String,
    token: u64,
    receiver: tokio::sync::watch::Receiver<bool>,
}

impl CommandCancelGuard {
    fn subscribe(&self) -> tokio::sync::watch::Receiver<bool> {
        self.receiver.clone()
    }
}

impl Drop for CommandCancelGuard {
    fn drop(&mut self) {
        let mut cancels = self
            .hub
            .command_cancels
            .lock()
            .expect("websocket command cancel registry lock");
        if cancels
            .get(&self.key)
            .is_some_and(|entry| entry.token == self.token)
        {
            cancels.remove(&self.key);
        }
    }
}

#[derive(Debug)]
pub struct WebSocketHub {
    config: WebSocketConfig,
    clients: AtomicUsize,
    next_connection_id: AtomicU64,
    connections: Mutex<HashMap<u64, ConnectionRegistration>>,
    workspace_cache: Mutex<HashMap<String, CachedWorkspace>>,
    session_workspaces: Mutex<HashMap<String, PathBuf>>,
    seen_chat_sessions: Mutex<HashMap<(String, String), HashSet<String>>>,
    lane_reset_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    reset_barriers: Mutex<HashMap<String, ResetBarrier>>,
    command_cancels: Mutex<HashMap<String, CommandCancel>>,
    delta_coalescers: Mutex<HashMap<String, Arc<DeltaStreamCoalescer>>>,
    command_coalescers: Mutex<HashMap<String, Arc<CommandSnapshotCoalescer>>>,
    latest_sync_seqs: Mutex<HashMap<String, i64>>,
    #[cfg(test)]
    sync_seq_db_lookups: AtomicUsize,
    active_subagents: Mutex<HashSet<String>>,
    subagent_sync: Arc<crate::subagent_sync::SubagentSyncRegistry>,
    next_command_token: AtomicU64,
    metrics: WebSocketMetrics,
}

impl WebSocketHub {
    pub fn new(config: WebSocketConfig) -> Self {
        Self {
            config,
            clients: AtomicUsize::new(0),
            next_connection_id: AtomicU64::new(1),
            connections: Mutex::new(HashMap::new()),
            workspace_cache: Mutex::new(HashMap::new()),
            session_workspaces: Mutex::new(HashMap::new()),
            seen_chat_sessions: Mutex::new(HashMap::new()),
            lane_reset_locks: Mutex::new(HashMap::new()),
            reset_barriers: Mutex::new(HashMap::new()),
            command_cancels: Mutex::new(HashMap::new()),
            delta_coalescers: Mutex::new(HashMap::new()),
            command_coalescers: Mutex::new(HashMap::new()),
            latest_sync_seqs: Mutex::new(HashMap::new()),
            #[cfg(test)]
            sync_seq_db_lookups: AtomicUsize::new(0),
            active_subagents: Mutex::new(HashSet::new()),
            subagent_sync: Arc::new(crate::subagent_sync::SubagentSyncRegistry::new()),
            next_command_token: AtomicU64::new(1),
            metrics: WebSocketMetrics::default(),
        }
    }

    pub(crate) fn subagent_sync(&self) -> &Arc<crate::subagent_sync::SubagentSyncRegistry> {
        &self.subagent_sync
    }

    pub fn cancel_subagent_watchers(&self) {
        self.subagent_sync.cancel_all();
    }

    pub fn config(&self) -> &WebSocketConfig {
        &self.config
    }

    pub fn metrics(&self) -> &WebSocketMetrics {
        &self.metrics
    }

    fn dispatch_targets(&self, targets: Vec<(OutboundTarget, ControlEvent)>) -> usize {
        let mut sent = 0;
        for (target, event) in targets {
            match target.sender.try_send((target.lane_index, event)) {
                Ok(()) => sent += 1,
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    self.metrics
                        .outbound_queue_overflows
                        .fetch_add(1, Ordering::Relaxed);
                    let first_overflow = target.overflow_notify.send_if_modified(|overflowed| {
                        if *overflowed {
                            false
                        } else {
                            *overflowed = true;
                            true
                        }
                    });
                    if first_overflow {
                        self.metrics
                            .slow_client_disconnects
                            .fetch_add(1, Ordering::Relaxed);
                        eprintln!(
                            "[ads-ws] outbound queue full for lane={}, closing slow connection",
                            target.lane_index
                        );
                    }
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {}
            }
        }
        sent
    }

    pub fn active_connection_count(&self) -> usize {
        self.connections
            .lock()
            .expect("websocket connection registry lock")
            .len()
    }

    pub fn active_physical_connection_count(&self) -> usize {
        self.connections
            .lock()
            .expect("websocket connection registry lock")
            .values()
            .map(|entry| entry.physical_id.as_str())
            .collect::<HashSet<_>>()
            .len()
    }

    pub fn has_open_web_client(&self, auth_user_id: &str) -> bool {
        let target = auth_user_id.trim();
        if target.is_empty() {
            return false;
        }
        self.connections
            .lock()
            .expect("websocket connection registry lock")
            .values()
            .any(|entry| entry.auth_user_id == target)
    }

    pub fn broadcast_task_terminal(&self, event: &Value) -> usize {
        let workspace_root = event
            .get("workspaceRoot")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let mut sent_physical = HashSet::new();
        let targets = {
            let connections = self
                .connections
                .lock()
                .expect("websocket connection registry lock");
            connections
                .values()
                .filter_map(|connection| {
                    if !workspace_root.is_empty()
                        && connection
                            .workspace_root
                            .as_deref()
                            .is_some_and(|value| !value.is_empty() && value != workspace_root)
                    {
                        return None;
                    }
                    if !sent_physical.insert(connection.physical_id.as_str()) {
                        return None;
                    }
                    Some((
                        OutboundTarget {
                            lane_index: connection.lane_index,
                            sender: connection.sender.clone(),
                            overflow_notify: connection.overflow_notify.clone(),
                        },
                        ControlEvent::Frame(json!({
                            "type": "task_terminal",
                            "event": event,
                        })),
                    ))
                })
                .collect()
        };
        self.dispatch_targets(targets)
    }

    pub fn broadcast_agents(&self, frame: &Value) -> usize {
        let targets = {
            let connections = self
                .connections
                .lock()
                .expect("websocket connection registry lock");
            connections
                .values()
                .map(|connection| {
                    (
                        OutboundTarget {
                            lane_index: connection.lane_index,
                            sender: connection.sender.clone(),
                            overflow_notify: connection.overflow_notify.clone(),
                        },
                        ControlEvent::AgentsSnapshot(frame.clone()),
                    )
                })
                .collect()
        };
        self.dispatch_targets(targets)
    }

    fn delta_coalescer(&self, namespace: &str, lane_key: &str) -> Arc<DeltaStreamCoalescer> {
        let key = format!("{namespace}::{lane_key}");
        let mut coalescers = self
            .delta_coalescers
            .lock()
            .expect("delta coalescer registry lock");
        coalescers
            .entry(key)
            .or_insert_with(|| Arc::new(DeltaStreamCoalescer::new(namespace, lane_key)))
            .clone()
    }

    fn command_coalescer(&self, namespace: &str, lane_key: &str) -> Arc<CommandSnapshotCoalescer> {
        let key = format!("{namespace}::{lane_key}");
        let mut coalescers = self
            .command_coalescers
            .lock()
            .expect("command coalescer registry lock");
        coalescers
            .entry(key)
            .or_insert_with(|| Arc::new(CommandSnapshotCoalescer::new(namespace, lane_key)))
            .clone()
    }

    pub fn flush_delta_snapshots(&self, db: &StateDb, now: i64) {
        let coalescers: Vec<Arc<DeltaStreamCoalescer>> = self
            .delta_coalescers
            .lock()
            .expect("delta coalescer registry lock")
            .values()
            .cloned()
            .collect();
        for coalescer in coalescers {
            if let Some(seq) = coalescer.flush_due(db, now) {
                self.record_lane_sync_seq(coalescer.namespace(), coalescer.lane_key(), seq);
            }
        }
    }

    pub(crate) fn record_lane_sync_seq(&self, namespace: &str, lane_key: &str, seq: i64) {
        if seq <= 0 {
            return;
        }
        let namespace = namespace.trim();
        let lane_key = lane_key.trim();
        if namespace.is_empty() || lane_key.is_empty() {
            return;
        }
        if namespace == SUBAGENT_NAMESPACE && !self.is_subagent_active(lane_key) {
            return;
        }
        let key = format!("{namespace}::{lane_key}");
        let mut seqs = self
            .latest_sync_seqs
            .lock()
            .expect("latest sync seq registry lock");
        seqs.entry(key)
            .and_modify(|current| *current = (*current).max(seq))
            .or_insert(seq);
    }

    fn observe_lane_sync_seq(&self, namespace: &str, lane_key: &str, seq: i64) {
        if seq < 0 {
            return;
        }
        let namespace = namespace.trim();
        let lane_key = lane_key.trim();
        if namespace.is_empty() || lane_key.is_empty() {
            return;
        }
        if namespace == SUBAGENT_NAMESPACE && !self.is_subagent_active(lane_key) {
            return;
        }
        let key = format!("{namespace}::{lane_key}");
        let mut seqs = self
            .latest_sync_seqs
            .lock()
            .expect("latest sync seq registry lock");
        seqs.entry(key)
            .and_modify(|current| *current = (*current).max(seq))
            .or_insert(seq);
    }

    fn clear_lane_sync_seqs(&self, namespace: &str, lane_keys: &[String]) {
        let namespace = namespace.trim();
        if namespace.is_empty() || lane_keys.is_empty() {
            return;
        }
        let mut seqs = self
            .latest_sync_seqs
            .lock()
            .expect("latest sync seq registry lock");
        for lane_key in lane_keys {
            let lane_key = lane_key.trim();
            if !lane_key.is_empty() {
                seqs.remove(&format!("{namespace}::{lane_key}"));
            }
        }
    }

    fn latest_lane_sync_seq(&self, db: &StateDb, namespace: &str, lane_key: &str) -> i64 {
        let namespace = namespace.trim();
        let lane_key = lane_key.trim();
        if namespace.is_empty() || lane_key.is_empty() {
            return 0;
        }
        let key = format!("{namespace}::{lane_key}");
        if let Some(&seq) = self
            .latest_sync_seqs
            .lock()
            .expect("latest sync seq registry lock")
            .get(&key)
        {
            return seq;
        }
        #[cfg(test)]
        self.sync_seq_db_lookups.fetch_add(1, Ordering::Relaxed);
        let Ok(connection) = db.connect() else {
            return 0;
        };
        let Ok(db_seq) = SyncEventStore::default().get_latest_seq(&connection, namespace, lane_key)
        else {
            return 0;
        };
        if namespace == SUBAGENT_NAMESPACE && !self.is_subagent_active(lane_key) {
            return db_seq;
        }
        let mut seqs = self
            .latest_sync_seqs
            .lock()
            .expect("latest sync seq registry lock");
        let entry = seqs
            .entry(key)
            .and_modify(|current| *current = (*current).max(db_seq))
            .or_insert(db_seq);
        *entry
    }

    #[cfg(test)]
    fn sync_seq_db_lookup_count(&self) -> usize {
        self.sync_seq_db_lookups.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn cached_lane_sync_seq(&self, namespace: &str, lane_key: &str) -> Option<i64> {
        let key = format!("{}::{}", namespace.trim(), lane_key.trim());
        self.latest_sync_seqs
            .lock()
            .expect("latest sync seq registry lock")
            .get(&key)
            .copied()
    }

    pub(crate) fn set_subagent_active(&self, child_history_key: &str, active: bool) {
        let key = child_history_key.trim();
        if key.is_empty() {
            return;
        }
        let mut active_set = self
            .active_subagents
            .lock()
            .expect("active subagent registry lock");
        if active {
            active_set.insert(key.to_string());
        } else {
            active_set.remove(key);
        }
    }

    pub(crate) fn is_subagent_active(&self, child_history_key: &str) -> bool {
        self.active_subagents
            .lock()
            .expect("active subagent registry lock")
            .contains(child_history_key.trim())
    }

    pub(crate) fn release_subagent_coalescers(&self, child_history_key: &str) {
        let key = child_history_key.trim();
        if key.is_empty() {
            return;
        }
        let coalescer_key = format!("{SUBAGENT_NAMESPACE}::{key}");
        self.delta_coalescers
            .lock()
            .expect("delta coalescer registry lock")
            .remove(&coalescer_key);
        self.command_coalescers
            .lock()
            .expect("command coalescer registry lock")
            .remove(&coalescer_key);
        self.latest_sync_seqs
            .lock()
            .expect("latest sync seq registry lock")
            .remove(&coalescer_key);
    }

    pub(crate) fn retire_subagent_lanes(&self, child_history_keys: &[String]) {
        if child_history_keys.is_empty() {
            return;
        }
        self.subagent_sync.cancel_for_keys(child_history_keys);
        let key_set: HashSet<&str> = child_history_keys
            .iter()
            .map(|key| key.trim())
            .filter(|key| !key.is_empty())
            .collect();
        if key_set.is_empty() {
            return;
        }
        {
            let mut active = self
                .active_subagents
                .lock()
                .expect("active subagent registry lock");
            for key in &key_set {
                active.remove(*key);
            }
        }
        {
            let mut deltas = self
                .delta_coalescers
                .lock()
                .expect("delta coalescer registry lock");
            let mut commands = self
                .command_coalescers
                .lock()
                .expect("command coalescer registry lock");
            let mut sync_seqs = self
                .latest_sync_seqs
                .lock()
                .expect("latest sync seq registry lock");
            for key in &key_set {
                let coalescer_key = format!("{SUBAGENT_NAMESPACE}::{key}");
                deltas.remove(&coalescer_key);
                commands.remove(&coalescer_key);
                sync_seqs.remove(&coalescer_key);
            }
        }
        let targets = {
            let connections = self
                .connections
                .lock()
                .expect("websocket connection registry lock");
            connections
                .values()
                .filter(|connection| {
                    is_subagent_chat_session_id(&connection.chat_session_id)
                        && key_set.contains(connection.logical_history_key.as_str())
                })
                .map(|connection| {
                    (
                        OutboundTarget {
                            lane_index: connection.lane_index,
                            sender: connection.sender.clone(),
                            overflow_notify: connection.overflow_notify.clone(),
                        },
                        ControlEvent::Close {
                            code: 4410,
                            reason: "subagent session cleared".to_string(),
                        },
                    )
                })
                .collect::<Vec<_>>()
        };
        if !targets.is_empty() {
            self.dispatch_targets(targets);
        }
    }

    pub(crate) fn delta_snapshot_for(
        &self,
        db: &StateDb,
        namespace: &str,
        lane_key: &str,
    ) -> Option<Value> {
        let key = format!("{namespace}::{lane_key}");
        let existing = self
            .delta_coalescers
            .lock()
            .expect("delta coalescer registry lock")
            .get(&key)
            .cloned();
        existing.and_then(|coalescer| coalescer.snapshot(db))
    }

    fn try_acquire(&self) -> Option<WebSocketClientGuard<'_>> {
        let mut current = self.clients.load(Ordering::Acquire);
        loop {
            if current >= self.config.max_clients {
                return None;
            }
            match self.clients.compare_exchange(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(WebSocketClientGuard { hub: self }),
                Err(next) => current = next,
            }
        }
    }

    fn register_connection(
        &self,
        registration: ConnectionRegistration,
    ) -> WebSocketConnectionGuard<'_> {
        let id = self.next_connection_id.fetch_add(1, Ordering::AcqRel);
        let cache_key = workspace_cache_key(&registration.auth_user_id, &registration.session_id);
        {
            let mut cache = self
                .workspace_cache
                .lock()
                .expect("websocket workspace cache lock");
            let entry = cache
                .entry(cache_key.clone())
                .or_insert_with(|| CachedWorkspace {
                    cwd: registration.workspace_cwd.clone(),
                    connections: 0,
                });
            entry.cwd = registration.workspace_cwd.clone();
            entry.connections = entry.connections.saturating_add(1);
        }
        self.session_workspaces
            .lock()
            .expect("websocket session workspace lock")
            .insert(cache_key, registration.workspace_cwd.clone());
        self.remember_chat_session(
            &registration.auth_user_id,
            &registration.session_id,
            &registration.chat_session_id,
        );
        self.connections
            .lock()
            .expect("websocket connection registry lock")
            .insert(id, registration);
        WebSocketConnectionGuard { hub: self, id }
    }

    fn cached_workspace(&self, auth_user_id: &str, session_id: &str) -> Option<PathBuf> {
        let key = workspace_cache_key(auth_user_id, session_id);
        self.workspace_cache
            .lock()
            .expect("websocket workspace cache lock")
            .get(&key)
            .map(|entry| entry.cwd.clone())
    }

    fn saved_workspace(&self, auth_user_id: &str, session_id: &str) -> Option<PathBuf> {
        let key = workspace_cache_key(auth_user_id, session_id);
        self.session_workspaces
            .lock()
            .expect("websocket session workspace lock")
            .get(&key)
            .cloned()
    }

    fn remember_workspace(&self, auth_user_id: &str, session_id: &str, cwd: PathBuf) {
        let key = workspace_cache_key(auth_user_id, session_id);
        let mut cache = self
            .workspace_cache
            .lock()
            .expect("websocket workspace cache lock");
        let entry = cache.entry(key.clone()).or_insert_with(|| CachedWorkspace {
            cwd: cwd.clone(),
            connections: 0,
        });
        entry.cwd = cwd.clone();
        self.session_workspaces
            .lock()
            .expect("websocket session workspace lock")
            .insert(key, cwd);
    }

    fn release_workspace(&self, auth_user_id: &str, session_id: &str) {
        let key = workspace_cache_key(auth_user_id, session_id);
        let mut cache = self
            .workspace_cache
            .lock()
            .expect("websocket workspace cache lock");
        let remove = cache.get_mut(&key).is_some_and(|entry| {
            entry.connections = entry.connections.saturating_sub(1);
            entry.connections == 0
        });
        if remove {
            cache.remove(&key);
        }
    }

    fn remember_chat_session(&self, auth_user_id: &str, session_id: &str, chat_session_id: &str) {
        let chat_session_id = normalize_chat_session_id(chat_session_id);
        if chat_session_id.is_empty()
            || chat_session_id == ACOPILOT_CHAT_SESSION_ID
            || is_subagent_chat_session_id(&chat_session_id)
        {
            return;
        }
        self.seen_chat_sessions
            .lock()
            .expect("websocket seen session registry lock")
            .entry((auth_user_id.to_string(), session_id.to_string()))
            .or_default()
            .insert(chat_session_id);
    }

    fn shared_chat_session_ids(&self, auth_user_id: &str, session_id: &str) -> Vec<String> {
        let mut chat_session_ids = HashSet::from([DEFAULT_CHAT_SESSION_ID.to_string()]);
        if let Some(seen) = self
            .seen_chat_sessions
            .lock()
            .expect("websocket seen session registry lock")
            .get(&(auth_user_id.to_string(), session_id.to_string()))
        {
            chat_session_ids.extend(seen.iter().cloned());
        }
        for connection in self
            .connections
            .lock()
            .expect("websocket connection registry lock")
            .values()
        {
            if connection.auth_user_id == auth_user_id
                && connection.session_id == session_id
                && connection.chat_session_id != ACOPILOT_CHAT_SESSION_ID
                && !is_subagent_chat_session_id(&connection.chat_session_id)
            {
                chat_session_ids.insert(connection.chat_session_id.clone());
            }
        }
        let mut result = vec![DEFAULT_CHAT_SESSION_ID.to_string()];
        let mut remaining = chat_session_ids
            .into_iter()
            .filter(|value| value != DEFAULT_CHAT_SESSION_ID)
            .collect::<Vec<_>>();
        remaining.sort();
        result.extend(remaining);
        result
    }

    fn update_lane_generation(&self, id: u64, generation: i64) {
        if let Some(connection) = self
            .connections
            .lock()
            .expect("websocket connection registry lock")
            .get_mut(&id)
        {
            connection.generation = generation;
        }
    }

    fn update_lane_binding(&self, id: u64, lane: &LaneBinding) {
        if let Some(connection) = self
            .connections
            .lock()
            .expect("websocket connection registry lock")
            .get_mut(&id)
        {
            connection.chat_session_id = lane.chat_session_id.clone();
            connection.logical_history_key = lane.logical_history_key.clone();
            connection.generation = lane.generation;
        }
    }

    fn broadcast_session_switch(
        &self,
        auth_user_id: &str,
        session_id: &str,
        exclude_id: u64,
        chat_session_id: &str,
        generation: i64,
    ) -> usize {
        let targets = {
            let mut connections = self
                .connections
                .lock()
                .expect("websocket connection registry lock");
            connections
                .iter_mut()
                .filter_map(|(id, connection)| {
                    if *id == exclude_id
                        || connection.auth_user_id != auth_user_id
                        || connection.session_id != session_id
                        || connection.chat_session_id == ACOPILOT_CHAT_SESSION_ID
                        || is_subagent_chat_session_id(&connection.chat_session_id)
                    {
                        return None;
                    }
                    connection.chat_session_id = chat_session_id.to_string();
                    connection.logical_history_key =
                        format!("{auth_user_id}::{session_id}::{chat_session_id}");
                    connection.generation = generation;
                    Some((
                        OutboundTarget {
                            lane_index: connection.lane_index,
                            sender: connection.sender.clone(),
                            overflow_notify: connection.overflow_notify.clone(),
                        },
                        ControlEvent::SwitchChat {
                            chat_session_id: chat_session_id.to_string(),
                            generation,
                        },
                    ))
                })
                .collect()
        };
        self.dispatch_targets(targets)
    }

    fn broadcast_lane_reset(
        &self,
        lane: &LaneBinding,
        exclude_id: u64,
        payload: &Value,
        generation: i64,
    ) -> usize {
        let targets = {
            let mut connections = self
                .connections
                .lock()
                .expect("websocket connection registry lock");
            connections
                .iter_mut()
                .filter_map(|(id, connection)| {
                    if *id == exclude_id
                        || connection.auth_user_id != lane.auth_user_id
                        || connection.session_id != lane.session_id
                        || connection.chat_session_id != lane.chat_session_id
                        || !ads_state::history_key_belongs_to_logical_lane(
                            &connection.logical_history_key,
                            &lane.logical_history_key,
                        )
                    {
                        return None;
                    }
                    connection.generation = generation;
                    let mut lane_generations = HashMap::new();
                    lane_generations.insert(connection.chat_session_id.clone(), generation);
                    Some((
                        OutboundTarget {
                            lane_index: connection.lane_index,
                            sender: connection.sender.clone(),
                            overflow_notify: connection.overflow_notify.clone(),
                        },
                        ControlEvent::Reset(ResetEvent {
                            payload: payload.clone(),
                            lane_generations,
                        }),
                    ))
                })
                .collect()
        };
        self.dispatch_targets(targets)
    }

    fn broadcast_shared_reset(
        &self,
        auth_user_id: &str,
        session_id: &str,
        exclude_id: u64,
        payload: &Value,
        lane_generations: &HashMap<String, i64>,
    ) -> usize {
        let targets = {
            let mut connections = self
                .connections
                .lock()
                .expect("websocket connection registry lock");
            connections
                .iter_mut()
                .filter_map(|(id, connection)| {
                    if *id == exclude_id
                        || connection.auth_user_id != auth_user_id
                        || connection.session_id != session_id
                        || connection.chat_session_id == ACOPILOT_CHAT_SESSION_ID
                        || is_subagent_chat_session_id(&connection.chat_session_id)
                    {
                        return None;
                    }
                    if let Some(generation) = lane_generations.get(&connection.chat_session_id) {
                        connection.generation = *generation;
                    }
                    Some((
                        OutboundTarget {
                            lane_index: connection.lane_index,
                            sender: connection.sender.clone(),
                            overflow_notify: connection.overflow_notify.clone(),
                        },
                        ControlEvent::Reset(ResetEvent {
                            payload: payload.clone(),
                            lane_generations: lane_generations.clone(),
                        }),
                    ))
                })
                .collect()
        };
        self.dispatch_targets(targets)
    }

    pub(crate) fn broadcast_lane_frame(
        &self,
        auth_user_id: &str,
        session_id: &str,
        chat_session_id: &str,
        logical_history_key: &str,
        generation: i64,
        payload: &Value,
    ) -> usize {
        self.broadcast_lane_frame_excluding(
            auth_user_id,
            session_id,
            chat_session_id,
            logical_history_key,
            generation,
            None,
            payload,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn broadcast_lane_frame_excluding(
        &self,
        auth_user_id: &str,
        session_id: &str,
        chat_session_id: &str,
        logical_history_key: &str,
        generation: i64,
        exclude_id: Option<u64>,
        payload: &Value,
    ) -> usize {
        let history_key = history_key_for_generation(logical_history_key, generation);
        if let Some(seq) = payload.get("seq").and_then(Value::as_i64) {
            self.record_lane_sync_seq(resolve_namespace(chat_session_id), &history_key, seq);
        }
        let targets = {
            let connections = self
                .connections
                .lock()
                .expect("websocket connection registry lock");
            connections
                .iter()
                .filter_map(|(id, connection)| {
                    if exclude_id == Some(*id)
                        || connection.auth_user_id != auth_user_id
                        || connection.session_id != session_id
                        || connection.chat_session_id != chat_session_id
                        || connection.logical_history_key != logical_history_key
                        || connection.generation != generation
                        || history_key_for_generation(
                            &connection.logical_history_key,
                            connection.generation,
                        ) != history_key
                    {
                        return None;
                    }
                    Some((
                        OutboundTarget {
                            lane_index: connection.lane_index,
                            sender: connection.sender.clone(),
                            overflow_notify: connection.overflow_notify.clone(),
                        },
                        ControlEvent::LaneFrame {
                            chat_session_id: chat_session_id.to_string(),
                            generation,
                            frame: payload.clone(),
                        },
                    ))
                })
                .collect()
        };
        self.dispatch_targets(targets)
    }

    fn begin_reset_barrier(self: &Arc<Self>, key: String) -> ResetBarrierGuard {
        let mut barriers = self
            .reset_barriers
            .lock()
            .expect("websocket reset barrier registry lock");
        if let Some(barrier) = barriers.get_mut(&key) {
            barrier.count += 1;
        } else {
            let (done, _) = tokio::sync::watch::channel(false);
            barriers.insert(key.clone(), ResetBarrier { count: 1, done });
        }
        drop(barriers);
        ResetBarrierGuard {
            hub: Arc::clone(self),
            key,
        }
    }

    fn release_reset_barrier(&self, key: &str) {
        let completed = {
            let mut barriers = self
                .reset_barriers
                .lock()
                .expect("websocket reset barrier registry lock");
            let Some(barrier) = barriers.get_mut(key) else {
                return;
            };
            barrier.count = barrier.count.saturating_sub(1);
            if barrier.count == 0 {
                barriers.remove(key).map(|barrier| barrier.done)
            } else {
                None
            }
        };
        if let Some(done) = completed {
            let _ = done.send(true);
        }
    }

    async fn wait_for_reset_barriers(
        &self,
        auth_user_id: &str,
        session_id: &str,
        chat_session_id: &str,
    ) {
        let receivers = {
            let barriers = self
                .reset_barriers
                .lock()
                .expect("websocket reset barrier registry lock");
            [
                reset_barrier_key(auth_user_id, session_id, None),
                reset_barrier_key(auth_user_id, session_id, Some(chat_session_id)),
            ]
            .into_iter()
            .filter_map(|key| barriers.get(&key).map(|barrier| barrier.done.subscribe()))
            .collect::<Vec<_>>()
        };
        for mut receiver in receivers {
            if *receiver.borrow() {
                continue;
            }
            let _ = receiver.wait_for(|done| *done).await;
        }
    }

    fn begin_command_cancel(self: &Arc<Self>, history_key: &str) -> CommandCancelGuard {
        let token = self.next_command_token.fetch_add(1, Ordering::AcqRel);
        let (cancelled, receiver) = tokio::sync::watch::channel(false);
        self.command_cancels
            .lock()
            .expect("websocket command cancel registry lock")
            .insert(history_key.to_string(), CommandCancel { token, cancelled });
        CommandCancelGuard {
            hub: Arc::clone(self),
            key: history_key.to_string(),
            token,
            receiver,
        }
    }

    fn cancel_command(&self, history_key: &str) -> bool {
        self.command_cancels
            .lock()
            .expect("websocket command cancel registry lock")
            .get(history_key)
            .is_some_and(|entry| entry.cancelled.send(true).is_ok())
    }

    fn lane_reset_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.lane_reset_locks
            .lock()
            .expect("websocket reset lock registry")
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }
}

struct WebSocketClientGuard<'a> {
    hub: &'a WebSocketHub,
}

impl Drop for WebSocketClientGuard<'_> {
    fn drop(&mut self) {
        self.hub.clients.fetch_sub(1, Ordering::AcqRel);
    }
}

struct WebSocketConnectionGuard<'a> {
    hub: &'a WebSocketHub,
    id: u64,
}

impl WebSocketConnectionGuard<'_> {
    fn id(&self) -> u64 {
        self.id
    }
}

impl Drop for WebSocketConnectionGuard<'_> {
    fn drop(&mut self) {
        let registration = self
            .hub
            .connections
            .lock()
            .expect("websocket connection registry lock")
            .remove(&self.id);
        if let Some(registration) = registration {
            self.hub
                .release_workspace(&registration.auth_user_id, &registration.session_id);
        }
    }
}

#[derive(Debug, Clone)]
struct LaneTag {
    name: &'static str,
    index: usize,
    chat_session_id: String,
    subscribed: Arc<Mutex<Vec<String>>>,
}

#[derive(Debug, Default)]
struct LaneMeta {
    tag: Option<LaneTag>,
}

struct LaneSocket<'a> {
    socket: &'a mut WebSocket,
    meta: &'a mut LaneMeta,
    overflow_rx: Option<tokio::sync::watch::Receiver<bool>>,
}

impl<'a> LaneSocket<'a> {
    fn new(
        socket: &'a mut WebSocket,
        meta: &'a mut LaneMeta,
        overflow_rx: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Self {
        Self {
            socket,
            meta,
            overflow_rx,
        }
    }

    fn rebind(&mut self, chat_session_id: &str) {
        let Some(tag) = self.meta.tag.as_mut() else {
            return;
        };
        let chat_session_id = chat_session_id.trim();
        if chat_session_id.is_empty() || chat_session_id == tag.chat_session_id {
            return;
        }
        tag.chat_session_id = chat_session_id.to_string();
        if let Ok(mut subscribed) = tag.subscribed.lock() {
            if let Some(slot) = subscribed.get_mut(tag.index) {
                *slot = chat_session_id.to_string();
            }
        }
    }

    fn tag_outbound(&self, frame: &mut Value) {
        let Some(tag) = self.meta.tag.as_ref() else {
            return;
        };
        let Some(object) = frame.as_object_mut() else {
            return;
        };
        object.insert("lane".to_string(), json!(tag.name));
        object.insert("chatSessionId".to_string(), json!(tag.chat_session_id));
        if object.get("type").and_then(Value::as_str) == Some("welcome") {
            let subscribed = tag
                .subscribed
                .lock()
                .map(|value| value.clone())
                .unwrap_or_default();
            object.insert("subscribedChatSessionIds".to_string(), json!(subscribed));
        }
    }
}

pub async fn handler(
    State(state): State<AppState>,
    PeerIp(peer_ip): PeerIp,
    headers: HeaderMap,
    uri: Uri,
    upgrade: WebSocketUpgrade,
) -> Response {
    let session = match require_session(&state, &headers, peer_ip).await {
        Ok(session) => session,
        Err(error) => return error.into_response(),
    };
    if !is_origin_allowed_for_request(&headers, &state.allowed_origins) {
        return ApiError::forbidden().into_response();
    }

    let protocols = parse_protocols(&headers);
    let max_payload = state.ws.config().max_payload_bytes;
    let mut upgrade = upgrade
        .max_message_size(max_payload)
        .max_frame_size(max_payload);
    if !protocols.is_empty() {
        upgrade = upgrade.protocols(protocols);
    }
    upgrade.on_upgrade(move |socket| async move {
        serve(socket, state, session, headers, uri).await;
    })
}

async fn serve(
    mut socket: WebSocket,
    state: AppState,
    session: ads_auth::AuthenticatedSession,
    headers: HeaderMap,
    uri: Uri,
) {
    let Some(_client_guard) = state.ws.try_acquire() else {
        let reason = format!("max clients reached ({})", state.ws.config().max_clients);
        close_raw_socket(&mut socket, 4409, &reason).await;
        return;
    };

    let protocols = parse_protocols(&headers);
    let parsed_chat_sessions = parse_ws_chat_sessions(&protocols);
    if parsed_chat_sessions.len() > 1
        && parsed_chat_sessions
            .iter()
            .any(|chat_session_id| is_subagent_chat_session_id(chat_session_id))
    {
        close_raw_socket(&mut socket, 4400, "subagent sessions cannot be multiplexed").await;
        return;
    }
    let session_id = resolve_session_id(&protocols, &state.default_workspace_root);
    let multiplexed_sessions = multiplexed_chat_sessions(&protocols);
    let multiplexed = multiplexed_sessions.is_some();
    let chat_session_ids =
        multiplexed_sessions.unwrap_or_else(|| vec![resolve_chat_session_id(&protocols)]);
    let subscribed_chat_session_ids = Arc::new(Mutex::new(chat_session_ids.clone()));
    let history_config = HistoryConfig::from_env();
    let query = uri.query().unwrap_or("").to_string();
    let physical_id = uuid::Uuid::new_v4().to_string();

    let (control_tx, mut control_rx) = tokio::sync::mpsc::channel::<(usize, ControlEvent)>(
        state.ws.config().outbound_queue_capacity,
    );
    let (overflow_tx, mut overflow_rx) = tokio::sync::watch::channel(false);
    let mut lanes: Vec<LaneRuntime<'_>> = Vec::with_capacity(chat_session_ids.len());

    for (index, chat_session_id) in chat_session_ids.into_iter().enumerate() {
        let logical_history_key =
            format!("{}::{}::{}", session.user.id, session_id, chat_session_id);
        let resume = parse_resume(&query, &chat_session_id, multiplexed);

        let db = state.auth.db().clone();
        let registry_for_db = state.runtime_registry.clone();
        let ws = Arc::clone(&state.ws);
        let allowed_dirs = (*state.allowed_dirs).clone();
        let auth_for_db = session.user.id.clone();
        let lane_for_db = session_id.clone();
        let chat_for_db = chat_session_id.clone();
        let logical_key_for_db = logical_history_key;
        let initial = tokio::task::spawn_blocking(move || {
            let mut connection = db.connect()?;
            let now = ads_contract::time::now_unix_millis();
            let namespace = resolve_namespace(&chat_for_db);
            if namespace == SUBAGENT_NAMESPACE
                && get_subagent_session(&connection, &auth_for_db, &lane_for_db, &chat_for_db)?
                    .is_none()
            {
                return Ok(None);
            }
            let generation = if namespace == SUBAGENT_NAMESPACE {
                1
            } else {
                get_lane_generation(&mut connection, namespace, &logical_key_for_db, now)?
            };
            let lane = LaneBinding::new(
                auth_for_db,
                lane_for_db,
                chat_for_db,
                logical_key_for_db,
                generation,
            );
            let cwd_key = derive_web_user_id(&lane).to_string();
            let mut current_cwd = default_user_cwd(&allowed_dirs);
            // The project workspace wins over the persisted cwd, matching the
            // TypeScript restore order: preferredProjectCwd ?? ... ?? storedCwd.
            let preferred_project_cwd =
                ads_state::get_web_project(&connection, &lane.auth_user_id, &lane.session_id)
                    .unwrap_or_else(|error| {
                        eprintln!("[ads-ws] failed to load project workspace: {error}");
                        None
                    })
                    .map(|project| project.workspace_root);
            let project_workspace_root = preferred_project_cwd.clone();
            let preferred_cwd = match preferred_project_cwd {
                Some(root) => Some(root),
                None => ws
                    .cached_workspace(&lane.auth_user_id, &lane.session_id)
                    .or_else(|| ws.saved_workspace(&lane.auth_user_id, &lane.session_id))
                    .map(|cwd| cwd.to_string_lossy().to_string())
                    .or_else(|| saved_thread_workspace(&db, &lane))
                    .or_else(|| {
                        ads_state::get_user_cwd(&db, &cwd_key).unwrap_or_else(|error| {
                            eprintln!("[ads-ws] failed to load saved cwd: {error}");
                            None
                        })
                    }),
            };
            if let Some(preferred) = preferred_cwd {
                match set_user_cwd(&preferred, &allowed_dirs) {
                    Ok(cwd) => current_cwd = cwd,
                    Err(error) => eprintln!(
                        "[ads-ws] workspace restore failed path={preferred} reason={}",
                        error.message
                    ),
                }
            }
            if namespace != SUBAGENT_NAMESPACE
                && let Err(error) =
                    ads_state::set_user_cwd(&db, &cwd_key, &current_cwd.to_string_lossy())
            {
                eprintln!("[ads-ws] failed to persist initial cwd: {error}");
            }
            Ok::<Option<(LaneBinding, PathBuf, Option<String>)>, StateError>(Some((
                lane,
                current_cwd,
                project_workspace_root,
            )))
        })
        .await;

        let (lane, current_cwd, workspace_root) = match initial {
            Ok(Ok(Some(initial))) => initial,
            Ok(Ok(None)) => {
                close_raw_socket(&mut socket, 4404, "subagent session not found").await;
                return;
            }
            Ok(Err(error)) => {
                eprintln!("[ads-ws] bootstrap binding failed: {error}");
                close_raw_socket(&mut socket, 1011, "bootstrap failed").await;
                return;
            }
            Err(error) => {
                eprintln!("[ads-ws] bootstrap binding worker failed: {error}");
                close_raw_socket(&mut socket, 1011, "bootstrap failed").await;
                return;
            }
        };

        // Register before reading SyncEventStore / HistoryStore / PromptQueueStore so
        // no live `result`, `error`, or `prompt_queue` broadcast can fall through the gap
        // between snapshotting bootstrap state and subscribing to live broadcasts.
        let connection_guard = state.ws.register_connection(ConnectionRegistration {
            physical_id: physical_id.clone(),
            auth_user_id: lane.auth_user_id.clone(),
            session_id: lane.session_id.clone(),
            chat_session_id: lane.chat_session_id.clone(),
            logical_history_key: lane.logical_history_key.clone(),
            workspace_root,
            workspace_cwd: current_cwd.clone(),
            generation: lane.generation,
            lane_index: index,
            sender: control_tx.clone(),
            overflow_notify: overflow_tx.clone(),
        });

        let db_for_bootstrap = state.auth.db().clone();
        let lane_for_bootstrap = lane.clone();
        let cwd_for_bootstrap = current_cwd.clone();
        let bootstrap_loaded = tokio::task::spawn_blocking(move || {
            ads_state::retry_on_busy("ws.bootstrap", || {
                let mut connection = db_for_bootstrap.connect()?;
                load_bootstrap_for_lane(
                    &mut connection,
                    registry_for_db.as_deref(),
                    &lane_for_bootstrap,
                    history_config,
                    &cwd_for_bootstrap,
                    resume,
                    BootstrapWorkspaceMode::FullGit,
                )
            })
        })
        .await;

        let bootstrap = match bootstrap_loaded {
            Ok(Ok(bootstrap)) => bootstrap,
            Ok(Err(error)) => {
                eprintln!("[ads-ws] bootstrap failed: {error}");
                close_raw_socket(&mut socket, 1011, "bootstrap failed").await;
                return;
            }
            Err(error) => {
                eprintln!("[ads-ws] bootstrap worker failed: {error}");
                close_raw_socket(&mut socket, 1011, "bootstrap failed").await;
                return;
            }
        };

        let active_agent_id =
            resolve_lane_active_agent_async(&state, &lane.namespace, &lane.logical_history_key)
                .await;
        let connection = ConnectionContext {
            state: &state,
            lane,
            connection_id: connection_guard.id(),
            history_config,
            current_cwd,
            active_agent_id,
            last_received_at: 0,
            bootstrap_guard: BootstrapDeliveryGuard::default(),
        };
        let meta = LaneMeta {
            tag: multiplexed.then(|| LaneTag {
                name: if is_acopilot_chat_session(&chat_session_id) {
                    "acopilot"
                } else {
                    "actions"
                },
                index,
                chat_session_id: chat_session_id.clone(),
                subscribed: Arc::clone(&subscribed_chat_session_ids),
            }),
        };
        lanes.push(LaneRuntime {
            meta,
            connection,
            _guard: connection_guard,
        });

        let runtime = lanes.last_mut().expect("lane runtime");
        let LaneRuntime {
            meta, connection, ..
        } = runtime;
        let mut lane_socket = LaneSocket::new(&mut socket, meta, Some(overflow_rx.clone()));
        if !send_bootstrap_frames(
            &mut lane_socket,
            &state,
            &bootstrap,
            Some(&connection.lane),
            &connection.active_agent_id,
            &mut connection.bootstrap_guard,
        )
        .await
        {
            return;
        }
    }

    let ping_interval_ms = state.ws.config().ping_interval_ms;
    let max_missed_pongs = state.ws.config().max_missed_pongs;
    let mut ping_timer = (ping_interval_ms > 0).then(|| {
        let period = Duration::from_millis(ping_interval_ms);
        let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval
    });
    let mut awaiting_pong = false;
    let mut missed_pongs = 0_u32;

    loop {
        if *overflow_rx.borrow() {
            close_raw_socket(
                &mut socket,
                OUTBOUND_QUEUE_OVERFLOW_CLOSE_CODE,
                "outbound queue overflow",
            )
            .await;
            break;
        }
        let incoming = async {
            match ping_timer.as_mut() {
                Some(timer) => {
                    tokio::select! {
                        biased;
                        changed = overflow_rx.changed() => Incoming::Overflow(changed),
                        _ = timer.tick() => Incoming::Tick,
                        message = socket.recv() => Incoming::Message(message),
                        event = control_rx.recv() => Incoming::Control(event),
                    }
                }
                None => {
                    tokio::select! {
                        biased;
                        changed = overflow_rx.changed() => Incoming::Overflow(changed),
                        message = socket.recv() => Incoming::Message(message),
                        event = control_rx.recv() => Incoming::Control(event),
                    }
                }
            }
        };
        match incoming.await {
            Incoming::Tick => {
                if awaiting_pong {
                    missed_pongs += 1;
                    if max_missed_pongs > 0 && missed_pongs >= max_missed_pongs {
                        let _ = tokio::time::timeout(
                            OVERFLOW_CLOSE_TIMEOUT,
                            socket.send(Message::Close(None)),
                        )
                        .await;
                        break;
                    }
                } else {
                    missed_pongs = 0;
                }
                awaiting_pong = true;
                if !send_socket_message(
                    &mut socket,
                    Message::Ping(Bytes::new()),
                    Some(&mut overflow_rx),
                )
                .await
                {
                    break;
                }
            }
            Incoming::Message(Some(Ok(Message::Text(text)))) => {
                if !dispatch_text_frame(
                    &mut socket,
                    &mut lanes,
                    text.as_str(),
                    Some(overflow_rx.clone()),
                )
                .await
                {
                    break;
                }
            }
            Incoming::Message(Some(Ok(Message::Binary(bytes)))) => {
                let text = String::from_utf8_lossy(&bytes);
                if !dispatch_text_frame(&mut socket, &mut lanes, &text, Some(overflow_rx.clone()))
                    .await
                {
                    break;
                }
            }
            Incoming::Message(Some(Ok(Message::Ping(payload)))) => {
                if !send_socket_message(&mut socket, Message::Pong(payload), Some(&mut overflow_rx))
                    .await
                {
                    break;
                }
            }
            Incoming::Message(Some(Ok(Message::Pong(_)))) => {
                awaiting_pong = false;
                missed_pongs = 0;
            }
            Incoming::Control(Some((index, event))) => {
                let Some(lane) = lanes.get_mut(index) else {
                    continue;
                };
                let LaneRuntime {
                    meta, connection, ..
                } = lane;
                match event {
                    ControlEvent::Reset(event) => {
                        let mut lane_socket =
                            LaneSocket::new(&mut socket, meta, Some(overflow_rx.clone()));
                        if !apply_lane_reset(&mut lane_socket, connection, &event).await {
                            break;
                        }
                    }
                    ControlEvent::SwitchChat {
                        chat_session_id,
                        generation,
                    } => {
                        let mut lane_socket =
                            LaneSocket::new(&mut socket, meta, Some(overflow_rx.clone()));
                        if !apply_session_switch(
                            &mut lane_socket,
                            connection,
                            &chat_session_id,
                            generation,
                        )
                        .await
                        {
                            break;
                        }
                        lane_socket.rebind(&connection.lane.chat_session_id);
                    }
                    ControlEvent::Frame(frame) => {
                        let mut lane_socket =
                            LaneSocket::new(&mut socket, meta, Some(overflow_rx.clone()));
                        if !send_json(&mut lane_socket, frame).await {
                            break;
                        }
                    }
                    ControlEvent::AgentsSnapshot(frame) => {
                        let frame =
                            reconcile_agents_broadcast_for_connection(connection, frame).await;
                        let mut lane_socket =
                            LaneSocket::new(&mut socket, meta, Some(overflow_rx.clone()));
                        if !send_json(&mut lane_socket, frame).await {
                            break;
                        }
                    }
                    ControlEvent::LaneFrame {
                        chat_session_id,
                        generation,
                        frame,
                    } => {
                        if chat_session_id != connection.lane.chat_session_id
                            || generation != connection.lane.generation
                        {
                            continue;
                        }
                        if !connection.bootstrap_guard.should_forward_live_frame(&frame) {
                            continue;
                        }
                        let mut lane_socket =
                            LaneSocket::new(&mut socket, meta, Some(overflow_rx.clone()));
                        if !send_json(&mut lane_socket, frame).await {
                            break;
                        }
                    }
                    ControlEvent::Close { code, reason } => {
                        close_raw_socket(&mut socket, code, &reason).await;
                        break;
                    }
                }
            }
            Incoming::Control(None) => break,
            Incoming::Overflow(Ok(())) if *overflow_rx.borrow() => {
                close_raw_socket(
                    &mut socket,
                    OUTBOUND_QUEUE_OVERFLOW_CLOSE_CODE,
                    "outbound queue overflow",
                )
                .await;
                break;
            }
            Incoming::Overflow(Ok(())) => {}
            Incoming::Overflow(Err(_)) => break,
            Incoming::Message(Some(Ok(Message::Close(_)))) | Incoming::Message(None) => break,
            Incoming::Message(Some(Err(error))) => {
                eprintln!(
                    "{}",
                    format_ws_receive_error_log(&physical_id, &lanes, &error.to_string())
                );
                break;
            }
        }
    }
}

fn sanitize_ws_log_field(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(max_chars)
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn format_ws_receive_error_log_for_labels(
    physical_id: &str,
    lane_labels: &[(&str, &str)],
    raw_error: &str,
) -> String {
    let sanitized_id = sanitize_ws_log_field(physical_id, 80);
    let formatted_lanes: Vec<String> = lane_labels
        .iter()
        .map(|(namespace, chat_session_id)| {
            format!(
                "{}:{}",
                sanitize_ws_log_field(namespace, 64),
                sanitize_ws_log_field(chat_session_id, 64)
            )
        })
        .collect();
    let sanitized_error = sanitize_ws_log_field(raw_error, 240);
    format!(
        "[ads-ws] receive error closing socket connection_id={} lanes=[{}] error={}",
        if sanitized_id.is_empty() {
            "unknown"
        } else {
            &sanitized_id
        },
        formatted_lanes.join(","),
        if sanitized_error.is_empty() {
            "unknown"
        } else {
            &sanitized_error
        }
    )
}

fn format_ws_receive_error_log(
    physical_id: &str,
    lanes: &[LaneRuntime<'_>],
    raw_error: &str,
) -> String {
    let labels: Vec<(&str, &str)> = lanes
        .iter()
        .map(|lane| {
            (
                lane.connection.lane.namespace.as_str(),
                lane.connection.lane.chat_session_id.as_str(),
            )
        })
        .collect();
    format_ws_receive_error_log_for_labels(physical_id, &labels, raw_error)
}

enum Incoming {
    Message(Option<Result<Message, axum::Error>>),
    Tick,
    Control(Option<(usize, ControlEvent)>),
    Overflow(Result<(), tokio::sync::watch::error::RecvError>),
}

struct Bootstrap {
    session_id: String,
    chat_session_id: String,
    generation: i64,
    latest_seq: i64,
    history_mode: &'static str,
    bootstrap_history: bool,
    completed_client_message_ids: Vec<String>,
    history_payload: Option<Value>,
    replay: Vec<Value>,
    effective_model: Option<String>,
    effective_model_reasoning_effort: Option<String>,
    authoritative: bool,
    thread_id: Option<String>,
    context_mode: &'static str,
    context_usage: Option<ads_acp::SessionContextUsage>,
    workspace: Value,
}

fn load_lane_context_usage_on_conn(
    connection: &rusqlite::Connection,
    registry: Option<&crate::runtimes::RuntimeRegistry>,
    lane: &LaneBinding,
    workspace_root: &Path,
    active_agent_id: &str,
) -> Option<ads_acp::SessionContextUsage> {
    if lane.namespace == SUBAGENT_NAMESPACE {
        return None;
    }
    let active_agent_id = active_agent_id.trim();
    if active_agent_id.is_empty() {
        return None;
    }
    if active_agent_id == crate::runtimes::NATIVE_AGENT_ID {
        let ctx = crate::session_resume::LaneSessionContext {
            auth_user_id: lane.auth_user_id.clone(),
            project_id: lane.session_id.clone(),
            chat_session_id: lane.chat_session_id.clone(),
            namespace: lane.namespace.clone(),
            history_key: lane.history_key.clone(),
            generation: lane.generation,
            workspace_root: workspace_root.to_path_buf(),
            active_agent_id: active_agent_id.to_string(),
        };
        let transcript_id =
            crate::session_resume::resolve_active_native_transcript_id(connection, &ctx);
        let native_wm_key =
            ads_state::build_native_handoff_watermark_key(&lane.history_key, &transcript_id);
        let wm = ads_state::load_context_handoff_watermark(connection, &native_wm_key)
            .ok()
            .flatten()?;
        if wm.session_id.trim() != transcript_id.trim() {
            return None;
        }
        let used = wm.last_context_used.filter(|v| *v > 0)?;
        return Some(ads_acp::SessionContextUsage {
            used: Some(used),
            size: wm.last_context_size.filter(|v| *v > 0),
            model: wm.last_model,
        });
    }
    let runner = registry?.acp_runner_for_agent(active_agent_id)?;
    let storage_key = ads_acp::build_acp_session_storage_key(
        &lane.history_key,
        &workspace_root.to_string_lossy(),
        runner.driver_id(),
        runner.account_id(),
        &lane.namespace,
    );
    let saved_session_id = ads_acp::load_acp_session_id_on_conn(connection, &storage_key)
        .ok()
        .flatten()?;
    let wm = ads_state::load_context_handoff_watermark(connection, &storage_key)
        .ok()
        .flatten()?;
    if wm.session_id.trim() != saved_session_id.trim() {
        return None;
    }
    let used = wm.last_context_used.filter(|v| *v > 0)?;
    Some(ads_acp::SessionContextUsage {
        used: Some(used),
        size: wm.last_context_size.filter(|v| *v > 0),
        model: wm.last_model,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BootstrapWorkspaceMode {
    FullGit,
    PathOnly,
}

fn load_bootstrap_for_lane(
    connection: &mut rusqlite::Connection,
    registry: Option<&crate::runtimes::RuntimeRegistry>,
    lane: &LaneBinding,
    history_config: HistoryConfig,
    workspace_root: &Path,
    resume: Option<(i64, i64)>,
    workspace_mode: BootstrapWorkspaceMode,
) -> Result<Bootstrap, StateError> {
    let is_subagent_lane = lane.namespace == SUBAGENT_NAMESPACE;
    let active_agent_id = if is_subagent_lane {
        String::new()
    } else {
        registry
            .map(|reg| {
                reg.resolve_active_agent_for_namespace(&lane.namespace, &lane.logical_history_key)
            })
            .unwrap_or_else(|| "codex".to_string())
    };
    let (effective_model, effective_model_reasoning_effort) = if is_subagent_lane {
        (None, None)
    } else {
        initialize_model_services(connection)?;
        effective_model_for_lane(
            connection,
            registry,
            &lane.namespace,
            &lane.logical_history_key,
        )
    };
    let authoritative = false;
    let store = SyncEventStore::default();
    let history_store = HistoryStore::new(
        &lane.namespace,
        history_config.max_entries_per_session,
        history_config.max_text_length,
    );
    // Read latest_seq, history existence, resume replay, and (only on snapshot
    // fallback) the newest sanitized history window inside one SQLite read
    // transaction so welcome.latestSeq, history, replay, and BootstrapDeliveryGuard
    // share the exact same snapshot boundary.
    let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
    let mut latest_seq = store.get_latest_seq(&tx, &lane.namespace, &lane.history_key)?;
    let has_history = history_store.has_entries(&tx, &lane.history_key)?;

    let mut resumed = false;
    let mut replay = Vec::new();
    if let Some((after_seq, lane_generation)) = resume {
        if lane_generation == lane.generation && !(after_seq == 0 && has_history) {
            let probe = store.read_after(
                &tx,
                &lane.namespace,
                &lane.history_key,
                Some(after_seq),
                Some(1),
            )?;
            if !probe.truncated && after_seq <= probe.latest_seq {
                resumed = true;
                latest_seq = latest_seq.max(probe.latest_seq);
                let mut cursor = after_seq;
                loop {
                    let page = store.read_after(
                        &tx,
                        &lane.namespace,
                        &lane.history_key,
                        Some(cursor),
                        Some(1000),
                    )?;
                    latest_seq = latest_seq.max(page.latest_seq);
                    for event in &page.events {
                        replay.push(frame_sync_event_for_namespace(&lane.namespace, event));
                        cursor = event.seq;
                    }
                    latest_seq = latest_seq.max(cursor);
                    if !page.has_more || page.events.is_empty() {
                        break;
                    }
                }
            }
        }
    }
    let completed_client_message_ids = if has_history {
        history_store.list_completed_client_message_ids(&tx, &lane.history_key)?
    } else {
        Vec::new()
    };
    let history_payload = if !resumed && has_history {
        if is_subagent_lane {
            let history_entries = history_store.get(&tx, &lane.history_key)?;
            Some(build_subagent_history_bootstrap_payload(
                &history_entries,
                lane.generation,
            ))
        } else {
            let page = load_sanitized_history_window(
                &tx,
                &history_store,
                &lane.history_key,
                None,
                history_config.bootstrap_limit,
            )?;
            Some(build_windowed_history_bootstrap_payload(
                &page,
                lane.generation,
            ))
        }
    } else {
        None
    };
    let context_usage =
        load_lane_context_usage_on_conn(&tx, registry, lane, workspace_root, &active_agent_id);
    tx.commit()?;

    let bootstrap_history = history_payload.is_some();
    let history_mode = if resumed { "resume" } else { "snapshot" };

    Ok(Bootstrap {
        session_id: lane.session_id.clone(),
        chat_session_id: lane.chat_session_id.clone(),
        generation: lane.generation,
        latest_seq,
        history_mode,
        bootstrap_history,
        completed_client_message_ids,
        history_payload,
        replay,
        effective_model,
        effective_model_reasoning_effort,
        authoritative,
        thread_id: None,
        context_mode: "fresh",
        context_usage,
        workspace: if is_subagent_lane {
            json!({ "cwd": workspace_root.to_string_lossy() })
        } else {
            match workspace_mode {
                BootstrapWorkspaceMode::FullGit => workspace_state(workspace_root),
                // Avoid spawning external `git` subprocesses during in-band
                // resets/switches so the WebSocket frame loop stays responsive.
                BootstrapWorkspaceMode::PathOnly => {
                    json!({ "path": workspace_root.to_string_lossy() })
                }
            }
        },
    })
}

async fn send_bootstrap_frames(
    socket: &mut LaneSocket<'_>,
    state: &AppState,
    bootstrap: &Bootstrap,
    prompt_queue_lane: Option<&LaneBinding>,
    active_agent_id: &str,
    bootstrap_guard: &mut BootstrapDeliveryGuard,
) -> bool {
    let is_subagent_lane =
        prompt_queue_lane.is_some_and(|lane| lane.namespace == SUBAGENT_NAMESPACE);
    let is_active = bootstrap_in_flight(state, prompt_queue_lane);
    let prompt_queue_entries = match prompt_queue_lane {
        Some(lane) if !is_subagent_lane => Some(load_prompt_queue_entries(state, lane).await),
        _ => None,
    };
    let in_flight = if is_subagent_lane {
        is_active
    } else {
        match (prompt_queue_lane, prompt_queue_entries.as_ref()) {
            (Some(lane), Some(Some(entries))) => {
                is_active
                    && entries.iter().any(|entry| {
                        entry.lane_generation == lane.generation
                            && entry.status == PromptQueueStatus::Running
                    })
            }
            (Some(_), _) => is_active,
            (None, _) => false,
        }
    };
    if let Some(lane) = prompt_queue_lane
        && !(is_subagent_lane && !in_flight)
    {
        state
            .ws
            .observe_lane_sync_seq(&lane.namespace, &lane.history_key, bootstrap.latest_seq);
    }
    bootstrap_guard.reset(bootstrap.latest_seq, in_flight);
    if !send_json(
        socket,
        build_welcome(
            state,
            bootstrap,
            &bootstrap.chat_session_id,
            in_flight,
            active_agent_id,
        ),
    )
    .await
    {
        return false;
    }
    for frame in &bootstrap.replay {
        if frame.get("type").and_then(Value::as_str) == Some("usage") {
            if !in_flight {
                continue;
            }
            let matches_active_agent = frame
                .get("agentId")
                .or_else(|| frame.get("agent_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|id| !id.is_empty() && id.eq_ignore_ascii_case(active_agent_id));
            if !matches_active_agent {
                continue;
            }
        }
        if !send_json(socket, frame.clone()).await {
            return false;
        }
    }
    if !send_json(socket, build_agents(state, active_agent_id)).await {
        return false;
    }
    if let Some(history_payload) = &bootstrap.history_payload {
        if !send_json(socket, history_payload.clone()).await {
            return false;
        }
    }
    if in_flight {
        if let Some(lane) = prompt_queue_lane {
            let db = state.auth.db().clone();
            let ws = Arc::clone(&state.ws);
            let ns = lane.namespace.clone();
            let hk = lane.history_key.clone();
            let (snapshot, command_snapshot) = tokio::task::spawn_blocking(move || {
                let delta = if is_subagent_lane {
                    ws.delta_snapshot_for(&db, &ns, &hk)
                } else {
                    ws.delta_coalescer(&ns, &hk).snapshot(&db)
                };
                let command = if is_subagent_lane {
                    None
                } else {
                    ws.command_coalescer(&ns, &hk).snapshot(&db)
                };
                (delta, command)
            })
            .await
            .unwrap_or((None, None));
            if let Some(mut snapshot) = snapshot {
                if let Some(record) = snapshot.as_object_mut() {
                    record.insert("bootstrap".to_string(), json!(true));
                }
                if !send_json(socket, snapshot).await {
                    return false;
                }
            }
            if let Some(mut snapshot) = command_snapshot {
                if let Some(record) = snapshot.as_object_mut() {
                    record.insert("bootstrap".to_string(), json!(true));
                }
                if !send_json(socket, snapshot).await {
                    return false;
                }
            }
        }
        if !send_json(
            socket,
            json!({
                "type": "status",
                "message": "上一轮仍在执行，正在等待后端结果。",
                "kind": "status",
                "bootstrap": true,
                "afterSeq": bootstrap.latest_seq,
            }),
        )
        .await
        {
            return false;
        }
    }
    if let Some(Some(entries)) = prompt_queue_entries {
        if !send_json(
            socket,
            json!({
                "type": "prompt_queue_snapshot",
                "entries": entries
                    .into_iter()
                    .filter(|entry| entry.status != PromptQueueStatus::Completed)
                    .map(public_prompt_queue_entry)
                    .collect::<Vec<_>>(),
            }),
        )
        .await
        {
            return false;
        }
    }
    true
}

fn bootstrap_in_flight(state: &AppState, lane: Option<&LaneBinding>) -> bool {
    let Some(lane) = lane else {
        return false;
    };
    if lane.namespace == SUBAGENT_NAMESPACE {
        return state.ws.is_subagent_active(&lane.history_key);
    }
    state
        .prompt_queue
        .as_ref()
        .is_some_and(|service| service.is_lane_active(&lane.history_key))
}

async fn load_prompt_queue_entries(
    state: &AppState,
    lane: &LaneBinding,
) -> Option<Vec<PromptQueueEntry>> {
    let db = state.auth.db().clone();
    let queue_lane = PromptQueueLane {
        auth_user_id: lane.auth_user_id.clone(),
        session_id: lane.session_id.clone(),
        chat_session_id: lane.chat_session_id.clone(),
        history_key: lane.history_key.clone(),
        logical_history_key: lane.logical_history_key.clone(),
        lane_namespace: lane.namespace.clone(),
        lane_generation: lane.generation,
    };
    match tokio::task::spawn_blocking(move || {
        ads_state::retry_on_busy("ws.prompt_queue_list", || {
            let connection = db.connect()?;
            let store = PromptQueueStore::new(&connection)?;
            store.list_logical_lane(&queue_lane)
        })
    })
    .await
    {
        Ok(Ok(entries)) => Some(entries),
        Ok(Err(error)) => {
            eprintln!("[ads-ws] prompt queue snapshot failed: {error}");
            None
        }
        Err(error) => {
            eprintln!("[ads-ws] prompt queue snapshot worker failed: {error}");
            None
        }
    }
}

fn public_prompt_queue_entry(entry: PromptQueueEntry) -> Value {
    let mut frame = Map::new();
    frame.insert(
        "clientMessageId".to_string(),
        json!(entry.client_message_id),
    );
    let resume_origin = entry
        .payload
        .get("resumeOrigin")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let resume_mode = entry
        .payload
        .get("resumeMode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let display_text =
        if resume_origin == Some("quota_reset") && resume_mode == Some("continue_session") {
            entry
                .payload
                .get("historyDisplayText")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .or_else(|| prompt_history_text(&entry.payload))
        } else {
            prompt_history_text(&entry.payload)
        };
    if let Some(text) = display_text {
        frame.insert("text".to_string(), json!(text));
    }
    if entry.payload.get("origin").and_then(Value::as_str) == Some("system") {
        frame.insert("origin".to_string(), json!("system"));
    }
    if let Some(not_before_ms) = entry.not_before_ms {
        frame.insert("notBeforeMs".to_string(), json!(not_before_ms));
    }
    if let Some(origin) = resume_origin {
        frame.insert("resumeOrigin".to_string(), json!(origin));
    }
    if let Some(mode) = resume_mode {
        frame.insert("resumeMode".to_string(), json!(mode));
    }
    if let Some(attempt) = entry.payload.get("resumeAttempt").and_then(Value::as_u64) {
        frame.insert("resumeAttempt".to_string(), json!(attempt));
    }
    if let Some(max_attempts) = entry
        .payload
        .get("maxResumeAttempts")
        .and_then(Value::as_u64)
    {
        frame.insert("maxResumeAttempts".to_string(), json!(max_attempts));
    }
    if let Some(notice) = entry
        .payload
        .get("quotaResetNotice")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        frame.insert("quotaResetNotice".to_string(), json!(notice));
    }
    frame.insert("status".to_string(), json!(entry.status.as_str()));
    frame.insert("position".to_string(), json!(entry.position));
    frame.insert("laneGeneration".to_string(), json!(entry.lane_generation));
    frame.insert("attempts".to_string(), json!(entry.attempts));
    frame.insert("lastError".to_string(), json!(entry.last_error));
    frame.insert("createdAt".to_string(), json!(entry.created_at));
    frame.insert("updatedAt".to_string(), json!(entry.updated_at));
    frame.insert("startedAt".to_string(), json!(entry.started_at));
    frame.insert("completedAt".to_string(), json!(entry.completed_at));
    Value::Object(frame)
}

fn prompt_queue_event_revision(entry: &PromptQueueEntry) -> i64 {
    let status_revision = match entry.status {
        PromptQueueStatus::Queued if entry.not_before_ms.is_some() => 1,
        PromptQueueStatus::Queued => 2,
        PromptQueueStatus::Running => 3,
        PromptQueueStatus::Completed => 4,
        PromptQueueStatus::Failed => 5,
    };
    (entry.attempts.max(0) + 1) * 10 + status_revision
}

pub(crate) fn emit_prompt_queue_snapshot(state: &AppState, fallback: &PromptQueueEntry) {
    let db = state.auth.db().clone();
    let fallback_entry = fallback.clone();
    let loaded = ads_state::retry_on_busy("ws.prompt_queue_snapshot", || {
        let mut connection = db.connect()?;
        let generation = get_lane_generation(
            &mut connection,
            &fallback_entry.lane_namespace,
            &fallback_entry.logical_history_key,
            ads_contract::time::now_unix_millis(),
        )?;
        let history_key =
            history_key_for_generation(&fallback_entry.logical_history_key, generation);
        let lane = PromptQueueLane {
            auth_user_id: fallback_entry.auth_user_id.clone(),
            session_id: fallback_entry.session_id.clone(),
            chat_session_id: fallback_entry.chat_session_id.clone(),
            history_key: history_key.clone(),
            logical_history_key: fallback_entry.logical_history_key.clone(),
            lane_namespace: fallback_entry.lane_namespace.clone(),
            lane_generation: generation,
        };
        let entries = {
            let store = PromptQueueStore::new(&connection)?;
            store.list_logical_lane(&lane)?
        }
        .into_iter()
        .filter(|entry| entry.status != PromptQueueStatus::Completed)
        .collect::<Vec<_>>();
        Ok((generation, history_key, entries))
    });

    let (generation, history_key, entries) = loaded.unwrap_or_else(|error| {
        eprintln!("[ads-ws] prompt queue snapshot emission failed: {error}");
        (
            fallback_entry.lane_generation,
            fallback_entry.history_key.clone(),
            Vec::new(),
        )
    });
    let current = entries
        .iter()
        .find(|entry| entry.client_message_id == fallback_entry.client_message_id)
        .cloned()
        .unwrap_or(fallback_entry);
    let payload = json!({
        "type": "prompt_queue",
        "entry": public_prompt_queue_entry(current.clone()),
        "entries": entries
            .into_iter()
            .map(public_prompt_queue_entry)
            .collect::<Vec<_>>(),
    });
    let seq = ads_state::retry_on_busy("ws.prompt_queue_event", || {
        let mut connection = db.connect()?;
        SyncEventStore::default().append_coalesced(
            &mut connection,
            AppendSyncEvent {
                namespace: &current.lane_namespace,
                lane_key: &history_key,
                event_type: "prompt_queue",
                event_id: Some(&format!("prompt_queue:{}", current.client_message_id)),
                revision: Some(prompt_queue_event_revision(&current)),
                payload: &payload,
                ts: Some(ads_contract::time::now_unix_millis()),
                run_id: None,
            },
        )
    })
    .map_err(|error| {
        eprintln!("[ads-ws] failed to persist prompt queue event: {error}");
        error
    })
    .ok()
    .flatten();
    let framed = match seq {
        Some(seq) => {
            state
                .ws
                .record_lane_sync_seq(&current.lane_namespace, &history_key, seq);
            let mut frame = payload;
            if let Some(record) = frame.as_object_mut() {
                record.insert("seq".to_string(), json!(seq));
            }
            frame
        }
        None => payload,
    };
    state.ws.broadcast_lane_frame(
        &current.auth_user_id,
        &current.session_id,
        &current.chat_session_id,
        &current.logical_history_key,
        generation,
        &framed,
    );
}

pub(crate) fn emit_prompt_event(state: &AppState, entry: &PromptQueueEntry, payload: Value) {
    let notification_kind = payload
        .as_object()
        .and_then(|record| record.get("type"))
        .and_then(Value::as_str)
        .and_then(|event_type| match event_type.trim() {
            "result" => Some(crate::web_push::WebPushNotificationType::AssistantResponse),
            "error" => Some(crate::web_push::WebPushNotificationType::PromptError),
            _ => None,
        });
    let turn = LaneTurn::from_prompt_entry(entry);
    if let Some(watcher_target) = emit_lane_turn_event_with(
        state.auth.db(),
        &state.ws,
        &turn,
        Some(prompt_queue_event_revision(entry)),
        payload,
    ) {
        state.ws.subagent_sync().ensure_watching(
            state.auth.db().clone(),
            Arc::clone(&state.ws),
            state.workspace_state_dir.as_ref().clone(),
            watcher_target,
        );
    }
    let Some(kind) = notification_kind else {
        return;
    };
    let is_web_channel = entry
        .payload
        .get("channel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|channel| !channel.is_empty())
        .map(|channel| channel.eq_ignore_ascii_case("web"))
        .unwrap_or(true);
    if !is_web_channel
        || !state.web_push.is_configured()
        || state.ws.has_open_web_client(&entry.auth_user_id)
    {
        return;
    }
    let lane = if entry.lane_namespace == ads_state::WEB_ACTIONS_NAMESPACE {
        "actions"
    } else {
        "acopilot"
    };
    let project = Path::new(&entry.workspace_root)
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("ADS")
        .to_string();
    let notification = crate::web_push::WebPushNotification {
        kind,
        lane: Some(lane.to_string()),
        project: Some(project),
        session_id: Some(entry.session_id.clone()),
    };
    let web_push = Arc::clone(&state.web_push);
    let user_id = entry.auth_user_id.clone();
    tokio::spawn(async move {
        web_push.notify_user(&user_id, notification).await;
    });
}

pub(crate) fn emit_lane_turn_event_with(
    db: &ads_state::StateDb,
    ws: &WebSocketHub,
    turn: &LaneTurn,
    prompt_queue_revision: Option<i64>,
    payload: Value,
) -> Option<crate::subagent_sync::AgyWatcherTarget> {
    if payload
        .as_object()
        .and_then(|record| record.get("type"))
        .and_then(Value::as_str)
        .map(str::trim)
        == Some("subagent_child_event")
    {
        emit_subagent_child_event(db, ws, turn, payload);
        return None;
    }

    let is_subagent_lane = turn.lane_namespace == SUBAGENT_NAMESPACE;
    let mut framed = if is_subagent_lane {
        payload
    } else {
        project_command_frame(payload)
    };
    let event_type = framed
        .as_object()
        .and_then(|record| record.get("type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if matches!(
        event_type.as_str(),
        "in_flight" | "delta" | "assistant_item" | "subagent" | "result" | "error"
    ) {
        let turn_client_message_id = turn.client_message_id.trim();
        if !turn_client_message_id.is_empty()
            && let Some(record) = framed.as_object_mut()
        {
            let has_client_message_id = record
                .get("clientMessageId")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|value| !value.is_empty());
            if !has_client_message_id {
                record.insert("clientMessageId".to_string(), json!(turn_client_message_id));
            }
        }
    }
    let is_metadata_only_subagent = event_type == "subagent"
        && framed
            .get("metadataOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let mut release_subagent_after_broadcast = false;
    if event_type == "delta" {
        attach_delta_snapshot(db, ws, &turn.lane_namespace, &turn.history_key, &mut framed);
    } else if event_type == "command"
        || event_type == "phase_complete"
        || (event_type == "subagent" && !is_metadata_only_subagent)
    {
        if !is_subagent_lane
            || ws
                .delta_snapshot_for(db, &turn.lane_namespace, &turn.history_key)
                .is_some()
        {
            if let Some(seq) = ws
                .delta_coalescer(&turn.lane_namespace, &turn.history_key)
                .finish_phase(db)
            {
                ws.record_lane_sync_seq(&turn.lane_namespace, &turn.history_key, seq);
            }
        }
    } else if event_type == "result" || event_type == "error" {
        if is_subagent_lane {
            if ws
                .delta_snapshot_for(db, &turn.lane_namespace, &turn.history_key)
                .is_some()
            {
                ws.delta_coalescer(&turn.lane_namespace, &turn.history_key)
                    .finish(db);
            }
            release_subagent_after_broadcast = true;
        } else {
            ws.delta_coalescer(&turn.lane_namespace, &turn.history_key)
                .finish(db);
            ws.command_coalescer(&turn.lane_namespace, &turn.history_key)
                .finish(db);
            finalize_parent_turn_running_subagents(db, ws, turn, &event_type, &framed);
        }
    }
    if event_type == "command" && !is_subagent_lane {
        attach_command_snapshot(db, ws, &turn.lane_namespace, &turn.history_key, &mut framed);
    }
    if event_type == "assistant_item" && !is_subagent_lane {
        persist_assistant_item_history(db, turn, &framed);
    }
    let mut watcher_target = None;
    if event_type == "subagent" && !is_subagent_lane {
        let enrich = enrich_and_persist_subagent_session(db, ws, turn, &mut framed);
        if !enrich.applied {
            // Stale lower-revision frame rejected by SQLite (e.g. late ToolCallUpdate after
            // background sync advanced or finalized the child): do NOT overwrite parent history
            // or broadcast a stale card over WebSocket.
            return None;
        }
        watcher_target = enrich.watcher_target;
        persist_subagent_card_history(db, turn, &framed);
    }
    // Main lanes (`web-acopilot`, `web-actions`) do not render `thought` tokens
    // in the chat transcript. Persisting every reasoning token into Durable
    // `sync_events` quickly exhausts the 2,000-row retention cap and evicts
    // sealed `delta_snapshot` / `subagent` / `assistant_item` rows. Keep
    // broadcasting `thought` live for activity signals and keep persisting
    // child subagent lane `thought` events intact for #799 child threads.
    let should_persist_sync_event = !event_type.is_empty()
        && !ads_state::TRANSIENT_SYNC_EVENT_TYPES.contains(&event_type.as_str())
        && (is_subagent_lane || event_type != "thought");
    if should_persist_sync_event {
        let explicit_event_id = framed
            .as_object()
            .and_then(|record| {
                record
                    .get("eventId")
                    .or_else(|| record.get("event_id"))
                    .and_then(Value::as_str)
            })
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let explicit_revision = framed
            .as_object()
            .and_then(|record| record.get("revision"))
            .and_then(Value::as_i64);
        let seq = ads_state::retry_on_busy("ws.prompt_event", || {
            let mut connection = db.connect()?;
            let store = SyncEventStore::default();
            let ts = ads_contract::time::now_unix_millis();
            if event_type == "prompt_queue" {
                store.append_coalesced(
                    &mut connection,
                    AppendSyncEvent {
                        namespace: &turn.lane_namespace,
                        lane_key: &turn.history_key,
                        event_type: &event_type,
                        event_id: Some(&format!("prompt_queue:{}", turn.client_message_id)),
                        revision: prompt_queue_revision,
                        payload: &framed,
                        ts: Some(ts),
                        run_id: None,
                    },
                )
            } else if explicit_event_id.is_some()
                && (event_type == "subagent" || (is_subagent_lane && event_type == "command"))
            {
                store.append_coalesced(
                    &mut connection,
                    AppendSyncEvent {
                        namespace: &turn.lane_namespace,
                        lane_key: &turn.history_key,
                        event_type: &event_type,
                        event_id: explicit_event_id.as_deref(),
                        revision: explicit_revision,
                        payload: &framed,
                        ts: Some(ts),
                        run_id: None,
                    },
                )
            } else {
                store.append(
                    &mut connection,
                    AppendSyncEvent {
                        namespace: &turn.lane_namespace,
                        lane_key: &turn.history_key,
                        event_type: &event_type,
                        event_id: explicit_event_id.as_deref(),
                        revision: None,
                        payload: &framed,
                        ts: Some(ts),
                        run_id: None,
                    },
                )
            }
        })
        .map_err(|error| {
            eprintln!("[ads-ws] failed to persist prompt event: {error}");
            error
        })
        .ok()
        .flatten();
        if let Some(seq) = seq {
            ws.record_lane_sync_seq(&turn.lane_namespace, &turn.history_key, seq);
            if let Some(record) = framed.as_object_mut() {
                record.insert("seq".to_string(), json!(seq));
            }
        }
    }
    ws.broadcast_lane_frame(
        &turn.auth_user_id,
        &turn.session_id,
        &turn.chat_session_id,
        &turn.logical_history_key,
        turn.lane_generation,
        &framed,
    );
    if release_subagent_after_broadcast {
        ws.release_subagent_coalescers(&turn.history_key);
    }
    watcher_target
}

fn resolve_turn_child_session_id(
    turn: &LaneTurn,
    raw_child_session_id: Option<&str>,
    subagent_id: &str,
) -> Option<String> {
    let raw_valid = raw_child_session_id
        .map(str::trim)
        .filter(|value| is_subagent_chat_session_id(value));
    let trimmed_subagent_id = subagent_id.trim();
    if raw_valid.is_none() && trimmed_subagent_id.is_empty() {
        return None;
    }
    let is_retry = turn.payload.get("replay_incomplete") == Some(&Value::Bool(true))
        || turn.payload.get("retry_original") == Some(&Value::Bool(true));
    if is_retry {
        let attempt_tag = match &turn.key {
            ads_runtime::LaneTurnKey::PromptQueue(id) => format!("q:{id}"),
            ads_runtime::LaneTurnKey::AgentHandoff(id) => format!("h:{id}"),
            ads_runtime::LaneTurnKey::Scheduler(id) => format!("s:{id}"),
        };
        let seed = if !trimmed_subagent_id.is_empty() {
            trimmed_subagent_id
        } else {
            raw_valid.unwrap_or_default()
        };
        return Some(subagent_chat_session_id(
            &format!("{}#retry:{attempt_tag}", turn.client_message_id.trim()),
            seed,
        ));
    }
    if let Some(valid) = raw_valid {
        Some(valid.to_string())
    } else {
        Some(subagent_chat_session_id(
            &turn.client_message_id,
            trimmed_subagent_id,
        ))
    }
}

fn is_terminal_child_error(event: &Value) -> bool {
    let aborted = event
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if aborted {
        return true;
    }
    if let Some(outcome) = event.get("outcome").and_then(Value::as_str)
        && matches!(outcome.trim(), "failed" | "stopped")
    {
        return true;
    }
    let retryable = event
        .get("errorInfo")
        .and_then(|info| info.get("retryable"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    !retryable
}

fn finalize_parent_turn_running_subagents(
    db: &ads_state::StateDb,
    ws: &WebSocketHub,
    parent_turn: &LaneTurn,
    parent_event_type: &str,
    parent_frame: &Value,
) {
    if parent_event_type == "error" && !is_terminal_child_error(parent_frame) {
        return;
    }
    let is_cancelled = parent_frame
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || parent_frame
            .get("outcome")
            .and_then(Value::as_str)
            .is_some_and(|v| v.trim() == "stopped");
    let terminal_status = if is_cancelled { "cancelled" } else { "failed" };
    let reason = if is_cancelled {
        "Subagent cancelled because parent turn stopped."
    } else if parent_event_type == "error" {
        "Subagent stopped because parent turn failed."
    } else {
        "Subagent ended before reporting a terminal status."
    };
    let include_background_async = is_cancelled || parent_event_type == "error";
    let now = ads_contract::time::now_unix_millis();
    let finalized = match ads_state::retry_on_busy("ws.finalize_subagents", || {
        let connection = db.connect()?;
        finalize_running_subagent_sessions_for_parent_turn(
            &connection,
            &parent_turn.auth_user_id,
            &parent_turn.session_id,
            &parent_turn.logical_history_key,
            &parent_turn.client_message_id,
            terminal_status,
            reason,
            now,
            include_background_async,
        )
    }) {
        Ok(records) => records,
        Err(error) => {
            eprintln!("[ads-ws] failed to finalize orphaned running subagents: {error}");
            return;
        }
    };
    let Ok(mut connection) = db.connect() else {
        return;
    };
    let finalized_keys: Vec<String> = finalized
        .iter()
        .map(|record| record.child_history_key.clone())
        .collect();
    ws.subagent_sync().cancel_for_keys(&finalized_keys);

    let existing_step_state_by_kind: HashMap<String, (Value, usize)> = if finalized.is_empty() {
        HashMap::new()
    } else {
        HistoryStore::new(
            &parent_turn.lane_namespace,
            ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
            ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
        )
        .get(&connection, &parent_turn.history_key)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entry| {
            let kind = entry.kind?;
            if !kind.starts_with("subagent:") {
                return None;
            }
            let parsed = serde_json::from_str::<Value>(&entry.text).ok()?;
            let steps = parsed.get("steps")?.as_array()?;
            let explicit_count = parsed
                .get("stepCount")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(0);
            Some((
                kind,
                (Value::Array(steps.clone()), explicit_count.max(steps.len())),
            ))
        })
        .collect()
    };

    let mut broadcasts: Vec<PreparedLaneBroadcast> = Vec::with_capacity(finalized.len() * 2);
    let mut released_child_keys: Vec<String> = Vec::with_capacity(finalized.len());
    for record in finalized {
        ws.set_subagent_active(&record.child_history_key, false);
        released_child_keys.push(record.child_history_key.clone());
        let completed_at = record.completed_at.unwrap_or(now);
        let child_error = json!({
            "type": "error",
            "clientMessageId": format!("subagent:{}", record.subagent_id),
            "message": reason,
            "aborted": is_cancelled,
            "outcome": if is_cancelled { "stopped" } else { "failed" },
            "startedAt": record.started_at,
            "completedAt": completed_at,
            "elapsedMs": record.elapsed_ms.unwrap_or(0),
            "ts": completed_at,
            "errorInfo": {
                "code": if is_cancelled { "turn_cancelled" } else { "subagent_interrupted" },
                "retryable": false,
                "needsReset": false,
            }
        });
        // `finalize_running_subagent_sessions_for_parent_turn` already persisted the
        // error row into child history inside its transaction; persist into child
        // `sync_events` and broadcast without duplicating history.
        if let Some(child_broadcast) = persist_subagent_child_event_on_conn(
            &mut connection,
            ws,
            parent_turn,
            &record.subagent_id,
            &record.child_session_id,
            child_error,
            None,
        ) {
            broadcasts.push(child_broadcast);
        }
        let mut parent_card_map = Map::new();
        parent_card_map.insert("id".to_string(), json!(record.subagent_id));
        parent_card_map.insert("childSessionId".to_string(), json!(record.child_session_id));
        parent_card_map.insert("role".to_string(), json!(record.role));
        parent_card_map.insert("title".to_string(), json!(record.title));
        parent_card_map.insert("status".to_string(), json!(record.status));
        parent_card_map.insert("readOnly".to_string(), json!(record.read_only));
        parent_card_map.insert("transcriptMode".to_string(), json!(record.transcript_mode));
        parent_card_map.insert("prompt".to_string(), json!(record.prompt));
        if let Some(rt) = record.runtime_id.as_deref() {
            parent_card_map.insert("runtimeId".to_string(), json!(rt));
        }
        if let Some(model) = record.model_id.as_deref() {
            parent_card_map.insert("modelId".to_string(), json!(model));
        }
        if let Some(effort) = record.reasoning_effort.as_deref() {
            parent_card_map.insert("reasoningEffort".to_string(), json!(effort));
        }
        parent_card_map.insert("startedAt".to_string(), json!(record.started_at));
        parent_card_map.insert("completedAt".to_string(), json!(completed_at));
        parent_card_map.insert(
            "elapsedMs".to_string(),
            json!(record.elapsed_ms.unwrap_or(0)),
        );
        if let Some(summary) = record.summary.as_deref() {
            parent_card_map.insert("summary".to_string(), json!(summary));
        }
        if let Some(output) = record.output.as_deref() {
            parent_card_map.insert("output".to_string(), json!(output));
        }
        let card_kind = format!("subagent:{}", record.child_session_id);
        let (preserved_steps, preserved_step_count) = existing_step_state_by_kind
            .get(&card_kind)
            .cloned()
            .unwrap_or_else(|| (json!([]), 0));
        if preserved_step_count > 0 {
            parent_card_map.insert("stepCount".to_string(), json!(preserved_step_count));
        }
        parent_card_map.insert("steps".to_string(), preserved_steps);
        let sanitized_card = sanitize_subagent_card_for_history(&parent_card_map);
        broadcasts.push(persist_subagent_parent_snapshot_on_conn(
            &mut connection,
            ws,
            parent_turn,
            &record.subagent_id,
            record.revision,
            completed_at,
            sanitized_card,
        ));
    }
    drop(connection);
    for broadcast in broadcasts {
        broadcast.send(ws);
    }
    for child_key in released_child_keys {
        ws.release_subagent_coalescers(&child_key);
    }
}

pub(crate) struct PreparedLaneBroadcast {
    pub auth_user_id: String,
    pub session_id: String,
    pub chat_session_id: String,
    pub logical_history_key: String,
    pub lane_generation: i64,
    pub frame: Value,
}

impl PreparedLaneBroadcast {
    pub(crate) fn send(&self, ws: &WebSocketHub) {
        ws.broadcast_lane_frame(
            &self.auth_user_id,
            &self.session_id,
            &self.chat_session_id,
            &self.logical_history_key,
            self.lane_generation,
            &self.frame,
        );
    }
}

/// Persists a single synced child subagent event on an existing SQLite connection (inside
/// `spawn_blocking`) and returns the framed WS payload for post-blocking broadcast.
#[allow(clippy::too_many_arguments)]
pub(crate) fn persist_subagent_child_event_on_conn(
    connection: &mut rusqlite::Connection,
    ws: &WebSocketHub,
    parent_turn: &LaneTurn,
    subagent_id: &str,
    child_session_id: &str,
    mut inner_event: Value,
    persist_history: Option<Value>,
) -> Option<PreparedLaneBroadcast> {
    let child_history_key = logical_history_key(
        &parent_turn.auth_user_id,
        &parent_turn.session_id,
        child_session_id,
    );
    if let Some(history_obj) = persist_history.and_then(|v| v.as_object().cloned()) {
        persist_child_history_entry_on_conn(connection, &child_history_key, &history_obj);
    }

    let inner_type = inner_event
        .as_object()
        .and_then(|e| e.get("type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if inner_type.is_empty() || inner_type == "subagent_child_event" {
        return None;
    }
    if inner_type == "result"
        && let Some(obj) = inner_event.as_object_mut()
    {
        obj.insert("threadId".to_string(), json!(child_session_id));
    }

    let mut framed = inner_event;
    if let Some(record) = framed.as_object_mut() {
        record.insert("sessionId".to_string(), json!(parent_turn.session_id));
        record.insert("chatSessionId".to_string(), json!(child_session_id));
        record.insert("laneGeneration".to_string(), json!(1));
        if !record.contains_key("clientMessageId") && !subagent_id.is_empty() {
            record.insert(
                "clientMessageId".to_string(),
                json!(format!("subagent:{subagent_id}")),
            );
        }
    }

    let should_persist_sync = !ads_state::TRANSIENT_SYNC_EVENT_TYPES.contains(&inner_type.as_str());
    if should_persist_sync {
        let explicit_event_id = framed
            .as_object()
            .and_then(|r| {
                r.get("eventId")
                    .or_else(|| r.get("event_id"))
                    .and_then(Value::as_str)
            })
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        let explicit_revision = framed
            .as_object()
            .and_then(|r| r.get("revision"))
            .and_then(Value::as_i64);
        let ts = framed
            .get("ts")
            .and_then(Value::as_i64)
            .filter(|v| *v > 0)
            .unwrap_or_else(ads_contract::time::now_unix_millis);
        let store = SyncEventStore::default();
        let seq = if let Some(ref event_id) = explicit_event_id {
            store
                .append_coalesced(
                    connection,
                    AppendSyncEvent {
                        namespace: SUBAGENT_NAMESPACE,
                        lane_key: &child_history_key,
                        event_type: &inner_type,
                        event_id: Some(event_id),
                        revision: explicit_revision,
                        payload: &framed,
                        ts: Some(ts),
                        run_id: None,
                    },
                )
                .ok()
                .flatten()
        } else {
            store
                .append(
                    connection,
                    AppendSyncEvent {
                        namespace: SUBAGENT_NAMESPACE,
                        lane_key: &child_history_key,
                        event_type: &inner_type,
                        event_id: None,
                        revision: None,
                        payload: &framed,
                        ts: Some(ts),
                        run_id: None,
                    },
                )
                .ok()
                .flatten()
        };
        if let Some(seq) = seq {
            ws.record_lane_sync_seq(SUBAGENT_NAMESPACE, &child_history_key, seq);
            if let Some(obj) = framed.as_object_mut() {
                obj.insert("seq".to_string(), json!(seq));
            }
        }
    }

    Some(PreparedLaneBroadcast {
        auth_user_id: parent_turn.auth_user_id.clone(),
        session_id: parent_turn.session_id.clone(),
        chat_session_id: child_session_id.to_string(),
        logical_history_key: child_history_key,
        lane_generation: 1,
        frame: framed,
    })
}

/// Persists a parent `subagent` card snapshot (both in `HistoryStore` at `parent_turn.history_key`
/// and coalesced `SyncEventStore`) on an existing SQLite connection inside `spawn_blocking` and
/// returns the framed broadcast for async emission.
#[allow(clippy::too_many_arguments)]
pub(crate) fn persist_subagent_parent_snapshot_on_conn(
    connection: &mut rusqlite::Connection,
    ws: &WebSocketHub,
    parent_turn: &LaneTurn,
    subagent_id: &str,
    revision: i64,
    ts: i64,
    subagent_card: Value,
) -> PreparedLaneBroadcast {
    let mut framed = json!({
        "type": "subagent",
        "clientMessageId": parent_turn.client_message_id,
        "eventId": format!("subagent:{subagent_id}"),
        "revision": revision,
        "metadataOnly": true,
        "ts": ts,
        "subagent": subagent_card,
    });
    persist_subagent_card_history_on_conn(connection, parent_turn, &framed);
    let store = SyncEventStore::default();
    let seq = store
        .append_coalesced(
            connection,
            AppendSyncEvent {
                namespace: &parent_turn.lane_namespace,
                lane_key: &parent_turn.history_key,
                event_type: "subagent",
                event_id: Some(&format!("subagent:{subagent_id}")),
                revision: Some(revision),
                payload: &framed,
                ts: Some(ts),
                run_id: None,
            },
        )
        .ok()
        .flatten();
    if let Some(seq) = seq {
        ws.record_lane_sync_seq(&parent_turn.lane_namespace, &parent_turn.history_key, seq);
        if let Some(obj) = framed.as_object_mut() {
            obj.insert("seq".to_string(), json!(seq));
        }
    }
    PreparedLaneBroadcast {
        auth_user_id: parent_turn.auth_user_id.clone(),
        session_id: parent_turn.session_id.clone(),
        chat_session_id: parent_turn.chat_session_id.clone(),
        logical_history_key: parent_turn.logical_history_key.clone(),
        lane_generation: parent_turn.lane_generation,
        frame: framed,
    }
}

fn persist_child_history_entry_on_conn(
    connection: &rusqlite::Connection,
    child_history_key: &str,
    history_obj: &Map<String, Value>,
) {
    let role = history_obj
        .get("role")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let text = history_obj
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let ts = history_obj
        .get("ts")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .unwrap_or_else(ads_contract::time::now_unix_millis);
    let kind = history_obj
        .get("kind")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    if role.is_empty() || text.trim().is_empty() {
        return;
    }
    let store = subagent_history_store();
    let replace_prompt = history_obj
        .get("replaceUserPrompt")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if replace_prompt
        && role == "user"
        && let Some(cmid) = history_obj
            .get("clientMessageId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
    {
        match store.update_user_text_by_client_message_id(
            connection,
            child_history_key,
            cmid,
            &text,
        ) {
            Ok(true) => return,
            Ok(false) => {}
            Err(error) => {
                eprintln!("[ads-ws] failed to replace subagent fallback prompt: {error}");
            }
        }
    }
    if let Err(error) = store.add(
        connection,
        child_history_key,
        HistoryEntry {
            role,
            text,
            ts,
            kind,
        },
    ) {
        eprintln!("[ads-ws] failed to persist subagent child history: {error}");
    }
}

fn emit_subagent_child_event(
    db: &ads_state::StateDb,
    ws: &WebSocketHub,
    parent_turn: &LaneTurn,
    envelope: Value,
) {
    let Some(mut record) = envelope.as_object().cloned() else {
        return;
    };
    let subagent_id = record
        .get("subagentId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("")
        .to_string();
    let Some(child_session_id) = resolve_turn_child_session_id(
        parent_turn,
        record.get("childSessionId").and_then(Value::as_str),
        &subagent_id,
    ) else {
        return;
    };
    let child_history_key = logical_history_key(
        &parent_turn.auth_user_id,
        &parent_turn.session_id,
        &child_session_id,
    );

    let Some(mut inner_event) = record.remove("event") else {
        return;
    };
    let inner_type = inner_event
        .as_object()
        .and_then(|event| event.get("type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if inner_type.is_empty() || inner_type == "subagent_child_event" {
        return;
    }

    // Never let a late/synthetic terminal error (such as parent-turn cancel cleanup)
    // pollute an already-terminal `background_async` subagent thread.
    if inner_type == "error"
        && is_terminal_child_error(&inner_event)
        && let Ok(connection) = db.connect()
        && let Ok(Some(existing)) = get_subagent_session(
            &connection,
            &parent_turn.auth_user_id,
            &parent_turn.session_id,
            &child_session_id,
        )
        && existing.background_async
        && existing.status != "running"
    {
        return;
    }

    if let Some(history_obj) = record
        .remove("persistHistory")
        .and_then(|value| value.as_object().cloned())
    {
        match db.connect() {
            Ok(connection) => {
                persist_child_history_entry_on_conn(&connection, &child_history_key, &history_obj);
            }
            Err(error) => {
                eprintln!("[ads-ws] failed to open db for subagent child history: {error}");
            }
        }
    }
    if inner_type == "result"
        && let Some(obj) = inner_event.as_object_mut()
    {
        obj.insert("threadId".to_string(), json!(child_session_id));
    }

    if inner_type == "in_flight" {
        let active = inner_event
            .get("inFlight")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        ws.set_subagent_active(&child_history_key, active);
    } else if inner_type == "result"
        || (inner_type == "error" && is_terminal_child_error(&inner_event))
    {
        ws.set_subagent_active(&child_history_key, false);
    }

    let mut child_turn = parent_turn.clone();
    child_turn.lane_namespace = SUBAGENT_NAMESPACE.to_string();
    child_turn.chat_session_id = child_session_id.clone();
    child_turn.logical_history_key = child_history_key.clone();
    child_turn.history_key = child_history_key;
    child_turn.lane_generation = 1;
    if !subagent_id.is_empty() {
        child_turn.client_message_id = format!("subagent:{subagent_id}");
    }

    emit_lane_turn_event_with(db, ws, &child_turn, None, inner_event);
}

struct SubagentEnrichResult {
    watcher_target: Option<crate::subagent_sync::AgyWatcherTarget>,
    applied: bool,
}

fn enrich_and_persist_subagent_session(
    db: &ads_state::StateDb,
    ws: &WebSocketHub,
    turn: &LaneTurn,
    framed: &mut Value,
) -> SubagentEnrichResult {
    let now = ads_contract::time::now_unix_millis();
    let revision = framed.get("revision").and_then(Value::as_i64).unwrap_or(1);
    let frame_ts = framed
        .get("ts")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .unwrap_or(now);
    let Some(subagent) = framed.get_mut("subagent").and_then(Value::as_object_mut) else {
        return SubagentEnrichResult {
            watcher_target: None,
            applied: true,
        };
    };

    // Unconditionally strip internal linkage & host filesystem path fields BEFORE any early
    // returns so host paths can never leak over WebSocket or parent history even on malformed frames.
    let upstream_session_id = subagent.remove("upstreamSessionId").and_then(|v| {
        v.as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });
    let transcript_path = subagent.remove("transcriptPath").and_then(|v| {
        v.as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });
    let background_async = subagent
        .remove("backgroundAsync")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let parent_upstream_session_id = subagent.remove("parentUpstreamSessionId").and_then(|v| {
        v.as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });
    let explicit_data_dirs: Vec<PathBuf> = subagent
        .remove("agyDataDirs")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|item| {
            item.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })
        .collect();

    let Some(subagent_id) = subagent
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
    else {
        return SubagentEnrichResult {
            watcher_target: None,
            applied: true,
        };
    };
    let Some(child_session_id) = resolve_turn_child_session_id(
        turn,
        subagent.get("childSessionId").and_then(Value::as_str),
        &subagent_id,
    ) else {
        return SubagentEnrichResult {
            watcher_target: None,
            applied: true,
        };
    };
    subagent.insert("childSessionId".to_string(), json!(child_session_id));

    let transcript_mode = subagent
        .get("transcriptMode")
        .and_then(Value::as_str)
        .map(ads_state::normalize_transcript_mode)
        .unwrap_or(SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT);
    subagent.insert("transcriptMode".to_string(), json!(transcript_mode));

    let read_only = subagent
        .get("readOnly")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    subagent.insert("readOnly".to_string(), json!(read_only));

    let status = subagent
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("running")
        .to_string();
    let role = subagent
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("subagent")
        .to_string();
    let title = subagent
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Subagent task")
        .to_string();
    let prompt = subagent
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let runtime_id = subagent
        .get("runtimeId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let model_id = subagent
        .get("modelId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let reasoning_effort = subagent
        .get("reasoningEffort")
        .and_then(Value::as_str)
        .map(str::to_string);
    let summary = subagent
        .get("summary")
        .and_then(Value::as_str)
        .map(str::to_string);
    let output = subagent
        .get("output")
        .and_then(Value::as_str)
        .map(str::to_string);
    let started_at = subagent
        .get("startedAt")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .unwrap_or(frame_ts);
    let completed_at = subagent
        .get("completedAt")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0);
    let elapsed_ms = subagent
        .get("elapsedMs")
        .and_then(Value::as_i64)
        .filter(|value| *value >= 0);

    let child_history_key =
        logical_history_key(&turn.auth_user_id, &turn.session_id, &child_session_id);

    let mut watcher_target = None;
    let mut applied = true;
    let mut effective_revision = revision;
    if let Ok(connection) = db.connect() {
        match upsert_subagent_session_checked(
            &connection,
            &UpsertSubagentSession {
                child_session_id: &child_session_id,
                subagent_id: &subagent_id,
                auth_user_id: &turn.auth_user_id,
                session_id: &turn.session_id,
                parent_namespace: &turn.lane_namespace,
                parent_chat_session_id: &turn.chat_session_id,
                parent_logical_history_key: &turn.logical_history_key,
                parent_lane_generation: turn.lane_generation,
                parent_client_message_id: &turn.client_message_id,
                child_history_key: &child_history_key,
                role: &role,
                title: &title,
                prompt: &prompt,
                runtime_id: runtime_id.as_deref(),
                model_id: model_id.as_deref(),
                reasoning_effort: reasoning_effort.as_deref(),
                read_only,
                transcript_mode,
                status: &status,
                summary: summary.as_deref(),
                output: output.as_deref(),
                started_at,
                completed_at,
                elapsed_ms,
                upstream_session_id: upstream_session_id.as_deref(),
                parent_upstream_session_id: parent_upstream_session_id.as_deref(),
                transcript_path: transcript_path.as_deref(),
                background_async,
                ingested_step_count: 0,
                revision,
                updated_at: now,
            },
        ) {
            Ok((saved, was_applied)) => {
                applied = was_applied;
                effective_revision = saved.revision;
                let is_running = saved.status == "running";
                if was_applied {
                    ws.set_subagent_active(&child_history_key, is_running);
                    if !is_running {
                        ws.release_subagent_coalescers(&child_history_key);
                    }
                }
                subagent.insert("transcriptMode".to_string(), json!(saved.transcript_mode));
                subagent.insert("readOnly".to_string(), json!(saved.read_only));
                subagent.insert("status".to_string(), json!(saved.status));
                if let Some(rt) = saved.runtime_id.as_deref() {
                    subagent.insert("runtimeId".to_string(), json!(rt));
                }
                if let Some(model) = saved.model_id.as_deref() {
                    subagent.insert("modelId".to_string(), json!(model));
                }
                if let Some(effort) = saved.reasoning_effort.as_deref() {
                    subagent.insert("reasoningEffort".to_string(), json!(effort));
                }
                if is_running
                    && (saved.background_async
                        || ads_acp::is_agy_runtime_id(saved.runtime_id.as_deref()))
                {
                    let workspace_root = (!turn.workspace_root.trim().is_empty())
                        .then(|| PathBuf::from(turn.workspace_root.trim()));
                    watcher_target = Some(crate::subagent_sync::AgyWatcherTarget {
                        auth_user_id: saved.auth_user_id,
                        session_id: saved.session_id,
                        child_session_id: saved.child_session_id,
                        child_history_key: saved.child_history_key,
                        parent_upstream_session_id: parent_upstream_session_id
                            .or(saved.parent_upstream_session_id),
                        workspace_root,
                        explicit_data_dirs,
                    });
                }
            }
            Err(error) => {
                eprintln!("[ads-ws] failed to persist subagent session metadata: {error}");
            }
        }
    }
    if applied && let Some(root) = framed.as_object_mut() {
        root.insert("revision".to_string(), json!(effective_revision));
    }
    SubagentEnrichResult {
        watcher_target,
        applied,
    }
}

fn persist_assistant_item_history(db: &ads_state::StateDb, turn: &LaneTurn, framed: &Value) {
    if turn.payload.get("skipHistoryPersist") == Some(&Value::Bool(true)) {
        return;
    }
    if framed.get("persistHistory").and_then(Value::as_bool) != Some(true) {
        return;
    }
    let client_message_id = framed
        .get("clientMessageId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(turn.client_message_id.trim());
    let Some(assistant_item_id) = framed
        .get("assistantItemId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return;
    };
    let Some(text) = framed
        .get("assistantItemText")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    else {
        return;
    };
    let terminal = framed
        .get("terminal")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ts = framed
        .get("ts")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .unwrap_or_else(ads_contract::time::now_unix_millis);
    let Ok(connection) = db.connect() else {
        return;
    };
    let store = HistoryStore::new(
        &turn.lane_namespace,
        ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
        ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
    );
    if let Err(error) = store.upsert_assistant_phase(
        &connection,
        &turn.history_key,
        client_message_id,
        assistant_item_id,
        text,
        ts,
        terminal,
    ) {
        eprintln!("[ads-ws] failed to persist assistant phase history: {error}");
    }
}

fn truncate_chars_compact(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in raw.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

/// Bounds and sanitizes parent `subagent` card JSON prior to writing to `HistoryStore`
/// so serialized JSON NEVER approaches `DEFAULT_HISTORY_MAX_TEXT_LENGTH` (64 KiB UTF-16)
/// and NEVER leaks internal host paths.
pub(crate) fn sanitize_subagent_card_for_history(subagent: &Map<String, Value>) -> Value {
    let mut clean = subagent.clone();
    for internal in [
        "transcriptPath",
        "parentUpstreamSessionId",
        "agyDataDirs",
        "backgroundAsync",
        "upstreamSessionId",
    ] {
        clean.remove(internal);
    }
    let has_child_thread = clean
        .get("childSessionId")
        .and_then(Value::as_str)
        .is_some_and(|v| !v.trim().is_empty());

    if let Some(prompt) = clean.get("prompt").and_then(Value::as_str)
        && prompt.chars().count() > 2_000
    {
        clean.insert(
            "prompt".to_string(),
            json!(truncate_chars_compact(prompt, 2_000)),
        );
    }
    if let Some(summary) = clean.get("summary").and_then(Value::as_str)
        && summary.chars().count() > 1_200
    {
        clean.insert(
            "summary".to_string(),
            json!(truncate_chars_compact(summary, 1_200)),
        );
    }
    // For first-class child threads, the full output lives in child history; cap card `output`
    // tightly so parent card JSON stays compact and valid even for multi-hundred-KB reports.
    let output_cap = if has_child_thread { 2_000 } else { 12_000 };
    if let Some(output) = clean.get("output").and_then(Value::as_str)
        && output.chars().count() > output_cap
    {
        clean.insert(
            "output".to_string(),
            json!(truncate_chars_compact(output, output_cap)),
        );
    }
    let explicit_step_count = clean
        .get("stepCount")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(0);
    let raw_steps_len = clean
        .get("steps")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let true_step_count = explicit_step_count.max(raw_steps_len);
    if true_step_count > 0 || clean.contains_key("stepCount") {
        clean.insert("stepCount".to_string(), json!(true_step_count));
    }

    if has_child_thread && let Some(steps) = clean.get("steps").and_then(Value::as_array) {
        let skip = steps.len().saturating_sub(64);
        let compact_steps: Vec<Value> = steps
            .iter()
            .skip(skip)
            .filter_map(|step| {
                let obj = step.as_object()?;
                let mut compact = Map::new();
                for k in [
                    "id",
                    "kind",
                    "status",
                    "exitCode",
                    "startedAt",
                    "completedAt",
                ] {
                    if let Some(v) = obj.get(k) {
                        compact.insert(k.to_string(), v.clone());
                    }
                }
                if let Some(title) = obj.get("title").and_then(Value::as_str) {
                    compact.insert(
                        "title".to_string(),
                        json!(truncate_chars_compact(title, 180)),
                    );
                }
                Some(Value::Object(compact))
            })
            .collect();
        clean.insert("steps".to_string(), Value::Array(compact_steps));
    }

    // Final safety guarantee: ensure UTF-16 length stays well below HistoryStore's 64 KiB cap.
    let val = Value::Object(clean);
    if val.to_string().encode_utf16().count() <= 56_000 {
        return val;
    }
    let mut trimmed = val.as_object().cloned().unwrap_or_default();
    trimmed.remove("output");
    trimmed.insert("steps".to_string(), json!([]));
    Value::Object(trimmed)
}

fn persist_subagent_card_history(db: &ads_state::StateDb, turn: &LaneTurn, framed: &Value) {
    let Ok(connection) = db.connect() else {
        return;
    };
    persist_subagent_card_history_on_conn(&connection, turn, framed);
}

fn persist_subagent_card_history_on_conn(
    connection: &rusqlite::Connection,
    turn: &LaneTurn,
    framed: &Value,
) {
    let Some(subagent) = framed.get("subagent").and_then(Value::as_object) else {
        return;
    };
    let status = subagent.get("status").and_then(Value::as_str).unwrap_or("");
    if !matches!(
        status,
        "running" | "completed" | "failed" | "cancelled" | "pass" | "reject" | "incomplete"
    ) {
        return;
    }
    let Some(subagent_key) = subagent
        .get("childSessionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or_else(|| {
            subagent
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
        })
    else {
        return;
    };
    let sanitized = sanitize_subagent_card_for_history(subagent);
    let Ok(text) = serde_json::to_string(&sanitized) else {
        return;
    };
    let ts = subagent
        .get("completedAt")
        .and_then(Value::as_i64)
        .or_else(|| framed.get("ts").and_then(Value::as_i64))
        .or_else(|| subagent.get("startedAt").and_then(Value::as_i64))
        .unwrap_or_else(ads_contract::time::now_unix_millis);
    let kind = format!("subagent:{subagent_key}");
    let store = HistoryStore::new(
        &turn.lane_namespace,
        ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
        ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
    );
    let _ = store.upsert_status_by_kind(connection, &turn.history_key, &kind, &text, ts);
}

fn prompt_queue_cancelled_payload(
    state: &AppState,
    lane: &LaneBinding,
    client_message_id: &str,
    persist: bool,
) -> Value {
    let event_id = format!("prompt_queue_cancelled:{client_message_id}");
    let mut payload = json!({
        "type": "prompt_queue_cancelled",
        "clientMessageId": client_message_id,
        "laneGeneration": lane.generation,
        "eventId": event_id,
    });
    if persist {
        let seq = ads_state::retry_on_busy("ws.prompt_queue_cancelled", || {
            let mut connection = state.auth.db().connect()?;
            SyncEventStore::default().append(
                &mut connection,
                AppendSyncEvent {
                    namespace: &lane.namespace,
                    lane_key: &lane.history_key,
                    event_type: "prompt_queue_cancelled",
                    event_id: Some(&event_id),
                    revision: None,
                    payload: &payload,
                    ts: Some(ads_contract::time::now_unix_millis()),
                    run_id: None,
                },
            )
        })
        .map_err(|error| {
            eprintln!("[ads-ws] failed to persist prompt queue cancellation: {error}");
            error
        })
        .ok()
        .flatten();
        if let Some(seq) = seq {
            state
                .ws
                .record_lane_sync_seq(&lane.namespace, &lane.history_key, seq);
            if let Some(record) = payload.as_object_mut() {
                record.insert("seq".to_string(), json!(seq));
            }
        }
    }
    state.ws.broadcast_lane_frame(
        &lane.auth_user_id,
        &lane.session_id,
        &lane.chat_session_id,
        &lane.logical_history_key,
        lane.generation,
        &payload,
    );
    payload
}

fn attach_command_snapshot(
    db: &ads_state::StateDb,
    ws: &WebSocketHub,
    lane_namespace: &str,
    history_key: &str,
    framed: &mut Value,
) {
    let Some(record) = framed.as_object_mut() else {
        return;
    };
    let Some(Value::Object(_)) = record.get("command") else {
        return;
    };
    let command = record.get("command").cloned().unwrap_or(Value::Null);
    let ts = record.get("ts").and_then(Value::as_i64).unwrap_or(0);
    let position = ws
        .command_coalescer(lane_namespace, history_key)
        .record(db, ts, &command);
    let Some(position) = position else {
        return;
    };
    if let Some(seq) = position.persisted_seq {
        ws.record_lane_sync_seq(lane_namespace, history_key, seq);
    }
    if let Some(command) = record.get_mut("command").and_then(Value::as_object_mut) {
        command.insert("identity".to_string(), json!(position.identity));
        command.insert(
            "outputStartOffset".to_string(),
            json!(position.start_offset),
        );
        command.insert("outputEndOffset".to_string(), json!(position.end_offset));
    }
}

fn attach_delta_snapshot(
    db: &ads_state::StateDb,
    ws: &WebSocketHub,
    lane_namespace: &str,
    history_key: &str,
    framed: &mut Value,
) {
    let Some(record) = framed.as_object_mut() else {
        return;
    };
    let has_source = record
        .get("source")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    if has_source {
        return;
    }
    let delta = record
        .get("delta")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let ts = record.get("ts").and_then(Value::as_i64).unwrap_or(0);
    let identity = DeltaStreamIdentity::new(
        record.get("clientMessageId").and_then(Value::as_str),
        record.get("assistantItemId").and_then(Value::as_str),
    );
    let coalescer = ws.delta_coalescer(lane_namespace, history_key);
    let position = coalescer.append_delta(db, &delta, ts, Some(identity));
    let snapshot_seq = position.as_ref().and_then(|pos| pos.snapshot_seq);
    if let Some(position) = position {
        if let Some(seq) = position.persisted_seq {
            ws.record_lane_sync_seq(lane_namespace, history_key, seq);
        }
        record.insert("streamId".to_string(), json!(position.stream_id));
        record.insert("startOffset".to_string(), json!(position.start_offset));
        record.insert("endOffset".to_string(), json!(position.end_offset));
    }
    let mut after_seq = ws.latest_lane_sync_seq(db, lane_namespace, history_key);
    if let Some(snapshot_seq) = snapshot_seq
        && snapshot_seq > after_seq
    {
        ws.record_lane_sync_seq(lane_namespace, history_key, snapshot_seq);
        after_seq = snapshot_seq;
    }
    record.insert("afterSeq".to_string(), json!(after_seq));
}

fn prompt_history_text(payload: &Map<String, Value>) -> Option<String> {
    let text = payload
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let image_count = payload
        .get("images")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let mut lines = Vec::new();
    if !text.is_empty() {
        lines.push(text.to_string());
    }
    if image_count > 0 && (text.is_empty() || !text.contains("/api/attachments/")) {
        lines.push(format!("Images: {image_count}"));
    }
    let joined = lines.join("\n").trim().to_string();
    (!joined.is_empty()).then_some(joined)
}

async fn resolve_lane_active_agent_async(
    state: &AppState,
    lane_namespace: &str,
    logical_history_key: &str,
) -> String {
    let Some(registry) = state.runtime_registry.clone() else {
        return "codex".to_string();
    };
    let namespace = lane_namespace.to_string();
    let key = logical_history_key.to_string();
    tokio::task::spawn_blocking(move || {
        registry.resolve_active_agent_for_namespace(&namespace, &key)
    })
    .await
    .unwrap_or_else(|_| "codex".to_string())
}

async fn save_lane_agent_async(
    registry: &Arc<crate::runtimes::RuntimeRegistry>,
    logical_history_key: &str,
    agent_id: &str,
) {
    let registry = Arc::clone(registry);
    let key = logical_history_key.to_string();
    let agent_id = agent_id.to_string();
    match tokio::task::spawn_blocking(move || registry.save_lane_agent(&key, &agent_id)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("[ads-ws] failed to persist lane agent: {error}"),
        Err(error) => eprintln!("[ads-ws] lane agent persist worker failed: {error}"),
    }
}

fn build_welcome(
    state: &AppState,
    bootstrap: &Bootstrap,
    chat_session_id: &str,
    in_flight: bool,
    active_agent_id: &str,
) -> Value {
    let mut frame = Map::new();
    frame.insert("type".to_string(), json!("welcome"));
    frame.insert("message".to_string(), json!("ADS WebSocket bridge ready."));
    frame.insert("workspace".to_string(), bootstrap.workspace.clone());
    frame.insert("sessionId".to_string(), json!(bootstrap.session_id));
    frame.insert("chatSessionId".to_string(), json!(chat_session_id));
    frame.insert("inFlight".to_string(), json!(in_flight));
    frame.insert(
        "bootstrapHistory".to_string(),
        json!(bootstrap.bootstrap_history),
    );
    frame.insert("historyMode".to_string(), json!(bootstrap.history_mode));
    frame.insert(
        "completedClientMessageIds".to_string(),
        json!(bootstrap.completed_client_message_ids),
    );
    frame.insert("latestSeq".to_string(), json!(bootstrap.latest_seq));
    frame.insert(
        "maxClients".to_string(),
        json!(state.ws.config().max_clients),
    );
    frame.insert("laneGeneration".to_string(), json!(bootstrap.generation));
    frame.insert(
        "threadId".to_string(),
        bootstrap
            .thread_id
            .as_deref()
            .map(|id| json!(id))
            .unwrap_or(Value::Null),
    );
    if let Some(model) = bootstrap.effective_model.as_deref() {
        frame.insert("effectiveModel".to_string(), json!(model));
    }
    if let Some(effort) = bootstrap.effective_model_reasoning_effort.as_deref() {
        frame.insert("effectiveModelReasoningEffort".to_string(), json!(effort));
    }
    if bootstrap.authoritative {
        frame.insert("authoritative".to_string(), json!(true));
    }
    frame.insert("activeAgentId".to_string(), json!(active_agent_id));
    frame.insert("contextMode".to_string(), json!(bootstrap.context_mode));
    frame.insert(
        "contextUsage".to_string(),
        bootstrap
            .context_usage
            .as_ref()
            .map(|usage| json!(usage))
            .unwrap_or(Value::Null),
    );
    frame.insert(
        "serverNowMs".to_string(),
        json!(ads_contract::time::now_unix_millis()),
    );
    Value::Object(frame)
}

fn build_agents(state: &AppState, active_agent_id: &str) -> Value {
    if let Some(registry) = state.runtime_registry.as_ref() {
        let agents = registry.list_agents();
        return json!({
            "type": "agents",
            "activeAgentId": active_agent_id,
            "agents": agents,
            "threadId": null,
        });
    }
    json!({
        "type": "agents",
        "activeAgentId": active_agent_id,
        "agents": [{ "id": "codex", "name": "Codex", "ready": true }],
        "threadId": null,
    })
}

#[derive(Debug, Clone, Copy, Default)]
struct BootstrapDeliveryGuard {
    covered_seq: i64,
    in_flight: bool,
    seen_post_bootstrap_event: bool,
}

impl BootstrapDeliveryGuard {
    fn reset(&mut self, covered_seq: i64, in_flight: bool) {
        self.covered_seq = covered_seq.max(0);
        self.in_flight = in_flight;
        self.seen_post_bootstrap_event = false;
    }

    fn should_forward_live_frame(&mut self, frame: &Value) -> bool {
        let seq = frame
            .as_object()
            .and_then(|record| record.get("seq"))
            .and_then(Value::as_i64)
            .filter(|seq| *seq > 0);
        if let Some(seq) = seq {
            if seq <= self.covered_seq {
                return false;
            }
            self.seen_post_bootstrap_event = true;
            return true;
        }
        let event_type = frame
            .as_object()
            .and_then(|record| record.get("type"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if event_type == "delta" {
            if !self.in_flight && !self.seen_post_bootstrap_event {
                return false;
            }
            let after_seq = frame
                .as_object()
                .and_then(|record| record.get("afterSeq"))
                .and_then(Value::as_i64);
            if self.covered_seq > 0 && after_seq.is_some_and(|after| after < self.covered_seq) {
                return false;
            }
        }
        true
    }
}

struct ConnectionContext<'a> {
    state: &'a AppState,
    lane: LaneBinding,
    connection_id: u64,
    history_config: HistoryConfig,
    current_cwd: PathBuf,
    active_agent_id: String,
    last_received_at: i64,
    bootstrap_guard: BootstrapDeliveryGuard,
}

struct LaneRuntime<'a> {
    meta: LaneMeta,
    connection: ConnectionContext<'a>,
    _guard: WebSocketConnectionGuard<'a>,
}

async fn dispatch_text_frame(
    socket: &mut WebSocket,
    lanes: &mut [LaneRuntime<'_>],
    text: &str,
    overflow_rx: Option<tokio::sync::watch::Receiver<bool>>,
) -> bool {
    let target = if lanes.len() <= 1 {
        0
    } else {
        let chat_session_id = serde_json::from_str::<Value>(text)
            .ok()
            .as_ref()
            .map(frame_chat_session_id)
            .unwrap_or_default();
        let target = if chat_session_id.is_empty() {
            lanes.iter().position(|lane| {
                lane.meta
                    .tag
                    .as_ref()
                    .is_some_and(|tag| tag.name == "actions")
            })
        } else {
            lanes.iter().position(|lane| {
                lane.meta
                    .tag
                    .as_ref()
                    .is_some_and(|tag| tag.chat_session_id == chat_session_id)
            })
        };
        match target {
            Some(index) => index,
            None => return true,
        }
    };
    let LaneRuntime {
        meta, connection, ..
    } = &mut lanes[target];
    let mut lane_socket = LaneSocket::new(socket, meta, overflow_rx);
    let ok = handle_text_frame(&mut lane_socket, text, connection).await;
    lane_socket.rebind(&connection.lane.chat_session_id);
    ok
}

fn frame_chat_session_id(frame: &Value) -> String {
    let Some(object) = frame.as_object() else {
        return String::new();
    };
    let payload = object.get("payload").and_then(Value::as_object);
    object
        .get("chat_session_id")
        .filter(|value| !value.is_null())
        .or_else(|| object.get("chatSessionId").filter(|value| !value.is_null()))
        .or_else(|| {
            payload
                .and_then(|payload| payload.get("chatSessionId"))
                .filter(|value| !value.is_null())
        })
        .map(node_string)
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn is_acopilot_chat_session(chat_session_id: &str) -> bool {
    normalize_chat_session_id(chat_session_id) == ACOPILOT_CHAT_SESSION_ID
}

fn multiplexed_chat_sessions(protocols: &[String]) -> Option<Vec<String>> {
    let sessions = parse_ws_chat_sessions(protocols);
    if sessions
        .iter()
        .any(|chat_session_id| is_subagent_chat_session_id(chat_session_id))
    {
        return None;
    }
    let acopilot = sessions
        .iter()
        .filter(|chat_session_id| is_acopilot_chat_session(chat_session_id))
        .count();
    let actions = sessions.len().saturating_sub(acopilot);
    (sessions.len() == 2 && acopilot == 1 && actions == 1).then_some(sessions)
}

fn parse_ws_chat_sessions(protocols: &[String]) -> Vec<String> {
    let mut sessions = Vec::new();
    let mut index = 0;
    while index < protocols.len() {
        let entry = &protocols[index];
        let mut value = None;
        if let Some(candidate) = entry.strip_prefix("ads-chat.") {
            value = Some(candidate.to_string());
        } else if let Some(candidate) = entry.strip_prefix("ads-chat:") {
            value = Some(candidate.to_string());
        } else if entry == "ads-chat" {
            if let Some(next) = protocols.get(index + 1) {
                value = Some(next.clone());
                index += 1;
            }
        }
        if let Some(value) = value {
            let normalized = normalize_chat_session_id(&value);
            if !normalized.is_empty() && !sessions.contains(&normalized) {
                sessions.push(normalized);
            }
        }
        index += 1;
    }
    sessions
}

async fn handle_text_frame(
    socket: &mut LaneSocket<'_>,
    text: &str,
    connection: &mut ConnectionContext<'_>,
) -> bool {
    let now = ads_contract::time::now_unix_millis();
    let received_at = if now > connection.last_received_at {
        now
    } else {
        connection.last_received_at.saturating_add(1)
    };
    connection.last_received_at = received_at;

    let parsed: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => {
            return send_json(
                socket,
                json!({ "type": "error", "message": "Invalid JSON message" }),
            )
            .await;
        }
    };
    let Some(frame) = parsed.as_object() else {
        return send_json(
            socket,
            json!({ "type": "error", "message": "Invalid message payload" }),
        )
        .await;
    };
    let Some(frame_type) = frame.get("type").and_then(Value::as_str) else {
        return send_json(
            socket,
            json!({ "type": "error", "message": "Invalid message payload" }),
        )
        .await;
    };
    let chat_session_id_for_frame = match frame.get("chat_session_id") {
        Some(Value::String(value)) => Some(value.as_str()),
        Some(_) => {
            return send_json(
                socket,
                json!({ "type": "error", "message": "Invalid message payload" }),
            )
            .await;
        }
        None => None,
    };
    if frame
        .get("client_message_id")
        .is_some_and(|value| !value.is_string())
    {
        return send_json(
            socket,
            json!({ "type": "error", "message": "Invalid message payload" }),
        )
        .await;
    }
    let supplied_client_message_id = frame
        .get("client_message_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let client_message_id = supplied_client_message_id.or_else(|| {
        matches!(frame_type, "prompt" | "command")
            .then(|| format!("server-{}", uuid::Uuid::new_v4()))
    });

    if !matches!(frame_type, "ping" | "pong" | "switch_chat_session")
        && chat_session_id_for_frame.is_some_and(|value| {
            normalize_chat_session_id(value) != connection.lane.chat_session_id
        })
    {
        let mut payload = Map::new();
        payload.insert("type".to_string(), json!("error"));
        payload.insert("code".to_string(), json!("session_changed"));
        if let Some(client_message_id) = frame.get("client_message_id") {
            payload.insert("clientMessageId".to_string(), client_message_id.clone());
        }
        payload.insert(
            "chat_session_id".to_string(),
            json!(chat_session_id_for_frame),
        );
        payload.insert(
            "message".to_string(),
            json!("This input belongs to a previous chat session and was not applied."),
        );
        return send_json(socket, Value::Object(payload)).await;
    }

    if connection.lane.namespace == SUBAGENT_NAMESPACE && !matches!(frame_type, "ping" | "pong") {
        return send_json(
            socket,
            json!({
                "type": "error",
                "message": "子会话当前为只读视图，请在父会话中交互。",
                "errorInfo": {
                    "code": "subagent_read_only",
                    "retryable": false,
                    "needsReset": false,
                },
            }),
        )
        .await;
    }

    if matches!(
        frame_type,
        "prompt"
            | "command"
            | "cancel_prompt"
            | "promote_prompt"
            | "interrupt"
            | "set_agent"
            | "model_override"
            | "prompt_reconcile"
            | "retry_agent_message"
    ) {
        connection
            .state
            .ws
            .wait_for_reset_barriers(
                &connection.lane.auth_user_id,
                &connection.lane.session_id,
                &connection.lane.chat_session_id,
            )
            .await;
        refresh_lane_generation(connection).await;
    }

    match frame_type {
        "ping" => send_json(socket, json!({ "type": "pong", "ts": received_at })).await,
        "interrupt" => {
            let aborted = abort_prompt_queue_lane(connection)
                + usize::from(
                    connection
                        .state
                        .ws
                        .cancel_command(&connection.lane.history_key),
                )
                + cancel_pending_quota_resumes_for_connection(connection);
            if aborted == 0 {
                send_json(
                    socket,
                    json!({
                        "type": "error",
                        "message": "当前没有正在执行的任务",
                        "errorInfo": {
                            "code": "no_active_turn",
                            "retryable": false,
                            "needsReset": false,
                        },
                    }),
                )
                .await
            } else {
                true
            }
        }
        "switch_chat_session" => {
            finish_delta_stream(connection);
            let target = resolve_switch_target(frame);
            switch_chat_and_reply(socket, connection, &target).await
        }
        "clear_history" => {
            supersede_prompt_queue_lane(connection);
            finish_delta_stream(connection);
            let is_new_session = frame
                .get("payload")
                .and_then(|p| p.get("mode"))
                .and_then(Value::as_str)
                .is_some_and(|mode| mode.trim().eq_ignore_ascii_case("new_session"));
            let scope =
                resolve_clear_history_scope(&connection.lane.chat_session_id, frame.get("payload"));
            match scope {
                ClearHistoryScope::Lane => {
                    reset_lane_and_reply(socket, connection, is_new_session).await
                }
                ClearHistoryScope::Shared => {
                    reset_shared_and_reply(socket, connection, is_new_session).await
                }
            }
        }
        "history_page" => handle_history_page(socket, connection, frame.get("payload")).await,
        "session_list" => handle_session_list(socket, connection, frame.get("payload")).await,
        "task_resume" => handle_task_resume(socket, connection, frame.get("payload")).await,
        "prompt" => {
            handle_prompt_message(
                socket,
                connection,
                frame.get("payload"),
                client_message_id.as_deref(),
                received_at,
            )
            .await
        }
        "command" => {
            if let Some(keep_alive) = preflight_command(
                socket,
                connection,
                frame.get("payload"),
                client_message_id.as_deref(),
                received_at,
            )
            .await
            {
                return keep_alive;
            }
            handle_command_message(socket, connection, frame.get("payload")).await
        }
        "cancel_prompt" => {
            handle_cancel_prompt(socket, connection, frame, client_message_id.as_deref()).await
        }
        "promote_prompt" => {
            handle_promote_prompt(socket, connection, frame, client_message_id.as_deref()).await
        }
        "prompt_reconcile" => {
            handle_prompt_reconcile(socket, connection, frame.get("payload")).await
        }
        "retry_agent_message" => {
            handle_retry_agent_message(socket, connection, frame.get("payload")).await
        }
        "set_agent" => handle_set_agent(socket, connection, frame.get("payload")).await,
        "model_override" => {
            handle_model_override(
                socket,
                connection,
                frame.get("payload"),
                client_message_id.as_deref(),
            )
            .await
        }
        _ => true,
    }
}

fn finish_delta_stream(connection: &ConnectionContext<'_>) {
    let db = connection.state.auth.db();
    connection
        .state
        .ws
        .delta_coalescer(&connection.lane.namespace, &connection.lane.history_key)
        .finish(db);
    connection
        .state
        .ws
        .command_coalescer(&connection.lane.namespace, &connection.lane.history_key)
        .finish(db);
}

fn prompt_queue_lane(lane: &LaneBinding) -> PromptQueueLane {
    PromptQueueLane {
        auth_user_id: lane.auth_user_id.clone(),
        session_id: lane.session_id.clone(),
        chat_session_id: lane.chat_session_id.clone(),
        history_key: lane.history_key.clone(),
        logical_history_key: lane.logical_history_key.clone(),
        lane_namespace: lane.namespace.clone(),
        lane_generation: lane.generation,
    }
}

async fn refresh_lane_generation(connection: &mut ConnectionContext<'_>) {
    let db = connection.state.auth.db().clone();
    let lane = connection.lane.clone();
    let loaded = tokio::task::spawn_blocking(move || {
        let mut database = db.connect()?;
        get_lane_generation(
            &mut database,
            &lane.namespace,
            &lane.logical_history_key,
            ads_contract::time::now_unix_millis(),
        )
    })
    .await;
    match loaded {
        Ok(Ok(generation)) if generation != connection.lane.generation => {
            connection.lane = connection.lane.with_generation(generation);
            connection
                .state
                .ws
                .update_lane_binding(connection.connection_id, &connection.lane);
        }
        Ok(Ok(_)) => {}
        Ok(Err(error)) => eprintln!("[ads-ws] failed to refresh lane generation: {error}"),
        Err(error) => eprintln!("[ads-ws] lane generation worker failed: {error}"),
    }
}

fn abort_prompt_queue_lane(connection: &ConnectionContext<'_>) -> usize {
    let lane = prompt_queue_lane(&connection.lane);
    connection
        .state
        .prompt_queue
        .as_ref()
        .map_or(0, |service| service.abort_lane(&lane))
}

fn abort_prompt_queue_lane_except(
    connection: &ConnectionContext<'_>,
    exclude_client_message_id: &str,
) -> usize {
    let lane = prompt_queue_lane(&connection.lane);
    connection.state.prompt_queue.as_ref().map_or(0, |service| {
        service.abort_lane_except(&lane, exclude_client_message_id)
    })
}

fn cancel_pending_quota_resumes_for_connection(connection: &ConnectionContext<'_>) -> usize {
    let Some(service) = connection.state.prompt_queue.as_ref() else {
        return 0;
    };
    let lane = prompt_queue_lane(&connection.lane);
    let user_id = derive_web_user_id(&connection.lane);
    match service.cancel_pending_quota_resumes(&lane, user_id) {
        Ok(cancelled_ids) => {
            for cancelled_id in &cancelled_ids {
                prompt_queue_cancelled_payload(
                    connection.state,
                    &connection.lane,
                    cancelled_id,
                    true,
                );
            }
            cancelled_ids.len()
        }
        Err(error) => {
            eprintln!("[ads-ws] failed to cancel pending quota resumes: {error}");
            0
        }
    }
}

fn supersede_prompt_queue_lane(connection: &ConnectionContext<'_>) -> usize {
    let _ = cancel_pending_quota_resumes_for_connection(connection);
    abort_prompt_queue_lane(connection)
}

pub(crate) fn derive_web_user_id_for_parts(
    auth_user_id: &str,
    session_id: &str,
    chat_session_id: &str,
    generation: i64,
) -> i64 {
    let generation_suffix = if generation > 1 {
        format!(":generation:{generation}")
    } else {
        String::new()
    };
    let storage_chat_key = format!("{session_id}:{chat_session_id}{generation_suffix}");
    let digest = Sha256::digest(format!("{auth_user_id}::{storage_chat_key}").as_bytes());
    let value = digest[..6]
        .iter()
        .fold(0_u64, |value, byte| (value << 8) | u64::from(*byte));
    WEB_USER_ID_PREFIX + i64::try_from(value).unwrap_or(0)
}

fn derive_web_user_id(lane: &LaneBinding) -> i64 {
    derive_web_user_id_for_parts(
        &lane.auth_user_id,
        &lane.session_id,
        &lane.chat_session_id,
        lane.generation,
    )
}

fn saved_thread_workspace(db: &StateDb, lane: &LaneBinding) -> Option<String> {
    let connection = db.connect().ok()?;
    let salt = connection
        .query_row(
            "SELECT value FROM kv_state WHERE namespace = 'thread_storage' AND key = 'salt'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()??;
    let user_hash = hex::encode(Sha256::digest(
        format!("{}:{salt}", derive_web_user_id(lane)).as_bytes(),
    ));
    let namespace = resolve_namespace(&lane.chat_session_id);
    connection
        .query_row(
            "SELECT cwd FROM thread_state WHERE namespace = ?1 AND user_hash = ?2",
            rusqlite::params![namespace, user_hash],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .ok()?
        .flatten()
        .map(|cwd| cwd.trim().to_string())
        .filter(|cwd| !cwd.is_empty())
}

fn normalize_prompt_queue_payload(payload: Option<&Value>) -> Map<String, Value> {
    match payload {
        Some(Value::Object(payload)) => payload.clone(),
        Some(Value::String(text)) => Map::from_iter([("text".to_string(), json!(text))]),
        _ => Map::from_iter([("text".to_string(), json!(""))]),
    }
}

fn prompt_history_status_for_lane(
    state: &AppState,
    lane: &LaneBinding,
    history_config: HistoryConfig,
    client_message_id: &str,
) -> Option<&'static str> {
    let connection = state.auth.db().connect().ok()?;
    let history = HistoryStore::new(
        &lane.namespace,
        history_config.max_entries_per_session,
        history_config.max_text_length,
    );
    history
        .prompt_status(&connection, &lane.history_key, client_message_id)
        .ok()
        .flatten()
        .map(PromptHistoryStatus::as_str)
}

fn build_prompt_rejection_error_frame(
    client_message_id: &str,
    retry_original: bool,
    message: &str,
) -> Value {
    if retry_original {
        json!({
            "type": "error",
            "clientMessageId": client_message_id,
            "message": message,
        })
    } else {
        json!({
            "type": "error",
            "clientMessageId": client_message_id,
            "rejectedBeforeAck": true,
            "message": message,
        })
    }
}

async fn handle_prompt_message(
    socket: &mut LaneSocket<'_>,
    connection: &mut ConnectionContext<'_>,
    payload: Option<&Value>,
    client_message_id: Option<&str>,
    received_at: i64,
) -> bool {
    let Some(client_message_id) = client_message_id else {
        return send_json(
            socket,
            json!({ "type": "error", "message": "Missing client message id" }),
        )
        .await;
    };
    let mut queue_payload = normalize_prompt_queue_payload(payload);
    let replay_incomplete = queue_payload.get("replay_incomplete") == Some(&Value::Bool(true));
    let retry_original = queue_payload.get("retry_original") == Some(&Value::Bool(true));
    let Some(service) = connection.state.prompt_queue.as_ref() else {
        return send_json(
            socket,
            build_prompt_rejection_error_frame(
                client_message_id,
                retry_original,
                "Prompt queue is unavailable",
            ),
        )
        .await;
    };
    let interrupt_mode = queue_payload
        .remove("mode")
        .and_then(|value| {
            value
                .as_str()
                .map(|raw| raw.eq_ignore_ascii_case("interrupt"))
        })
        .unwrap_or(false);
    let text = prompt_history_text(&queue_payload);
    let retries_original = retry_original && replay_incomplete;
    if text.is_none() && !retries_original {
        let message = if matches!(payload, Some(Value::String(_))) {
            "Payload must be a text prompt"
        } else {
            "payload 不能为空"
        };
        return send_json(
            socket,
            build_prompt_rejection_error_frame(client_message_id, retry_original, message),
        )
        .await;
    }

    if let Some(history_status) = prompt_history_status_for_lane(
        connection.state,
        &connection.lane,
        connection.history_config,
        client_message_id,
    ) {
        if !replay_incomplete || history_status == "completed" {
            let mut ack = json!({
                "type": "ack",
                "client_message_id": client_message_id,
                "duplicate": true,
                "queue_status": history_status,
            });
            if replay_incomplete {
                ack["reason"] = json!(if history_status == "completed" {
                    "turn_already_completed"
                } else {
                    "turn_in_flight"
                });
            }
            return send_json(socket, ack).await;
        }
    }

    if let Some(registry) = connection.state.runtime_registry.as_ref() {
        let explicit_agent_id = queue_payload
            .get("agentId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let requested_agent_id = match explicit_agent_id {
            Some(explicit) => explicit,
            None => {
                connection.active_agent_id = resolve_lane_active_agent_async(
                    connection.state,
                    &connection.lane.namespace,
                    &connection.lane.logical_history_key,
                )
                .await;
                connection.active_agent_id.clone()
            }
        };
        if registry.is_agent_dispatchable(&requested_agent_id).is_err() {
            registry.ensure_probed().await;
            if let Err(message) = registry.is_agent_dispatchable(&requested_agent_id) {
                return send_json(
                    socket,
                    build_prompt_rejection_error_frame(client_message_id, retry_original, &message),
                )
                .await;
            }
        }
        let effective_agent_id = registry
            .resolve_runtime_agent_id(&requested_agent_id)
            .unwrap_or(requested_agent_id);
        let explicit_model = queue_payload
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("auto"))
            .map(str::to_string);
        if let Some(explicit_model) = explicit_model
            && registry.is_agent_ready(&effective_agent_id).is_ok()
        {
            let db = connection.state.auth.db().clone();
            let registry_for_model = Arc::clone(registry);
            let agent_for_model = effective_agent_id.clone();
            let model_for_lookup = explicit_model.clone();
            let resolved_model = tokio::task::spawn_blocking(move || {
                let conn = db.connect().map_err(|error| error.to_string())?;
                initialize_model_services(&conn).map_err(|error| error.to_string())?;
                registry_for_model
                    .resolve_catalog_model_for_agent(&conn, &agent_for_model, &model_for_lookup)
                    .map_err(|error| error.to_string())
            })
            .await;
            match resolved_model {
                Ok(Ok(Some(_))) => {}
                Ok(Ok(None)) => {
                    let message = format!(
                        "Model '{explicit_model}' is not available for runtime '{effective_agent_id}'."
                    );
                    return send_json(
                        socket,
                        build_prompt_rejection_error_frame(
                            client_message_id,
                            retry_original,
                            &message,
                        ),
                    )
                    .await;
                }
                Ok(Err(error)) => {
                    let message = format!("Model validation failed: {error}");
                    return send_json(
                        socket,
                        build_prompt_rejection_error_frame(
                            client_message_id,
                            retry_original,
                            &message,
                        ),
                    )
                    .await;
                }
                Err(error) => {
                    let message = format!("Model validation failed: {error}");
                    return send_json(
                        socket,
                        build_prompt_rejection_error_frame(
                            client_message_id,
                            retry_original,
                            &message,
                        ),
                    )
                    .await;
                }
            }
        }
        if !replay_incomplete
            && !retry_original
            && effective_agent_id != connection.active_agent_id
            && registry.is_agent_ready(&effective_agent_id).is_ok()
        {
            connection.active_agent_id = effective_agent_id.clone();
            save_lane_agent_async(
                registry,
                &connection.lane.logical_history_key,
                &effective_agent_id,
            )
            .await;
        }
        queue_payload.insert("agentId".to_string(), json!(effective_agent_id));
    }

    let _ = cancel_pending_quota_resumes_for_connection(connection);
    let lane = prompt_queue_lane(&connection.lane);
    let enqueued = service.enqueue(EnqueuePromptInput {
        client_message_id: client_message_id.to_string(),
        lane: lane.clone(),
        user_id: derive_web_user_id(&connection.lane),
        workspace_root: connection.current_cwd.to_string_lossy().to_string(),
        payload: queue_payload,
        retry_failed: replay_incomplete,
        retry_original,
        created_at: Some(received_at),
        not_before_ms: None,
    });
    let enqueued = match enqueued {
        Ok(enqueued) => enqueued,
        Err(error) => {
            return send_json(
                socket,
                build_prompt_rejection_error_frame(
                    client_message_id,
                    retry_original,
                    &error.to_string(),
                ),
            )
            .await;
        }
    };
    if interrupt_mode && !enqueued.duplicate && enqueued.entry.status == PromptQueueStatus::Queued {
        if let Ok(promoted) = service.promote(PromotePromptInput {
            client_message_id: client_message_id.to_string(),
            lane: lane.clone(),
            user_id: derive_web_user_id(&connection.lane),
        }) {
            if promoted.promoted {
                let _ = abort_prompt_queue_lane_except(connection, client_message_id);
                let _ = connection
                    .state
                    .ws
                    .cancel_command(&connection.lane.history_key);
            }
        }
    }
    let current = service
        .get_snapshot(&lane)
        .ok()
        .and_then(|entries| {
            entries
                .into_iter()
                .find(|entry| entry.client_message_id == client_message_id)
        })
        .unwrap_or(enqueued.entry);
    send_json(
        socket,
        json!({
            "type": "ack",
            "client_message_id": current.client_message_id,
            "duplicate": enqueued.duplicate,
            "queue_status": current.status.as_str(),
            "queue_position": current.position,
            "queue_attempts": current.attempts,
        }),
    )
    .await
}

async fn attach_lane_context_usage_to_agents_frame(
    frame: &mut Value,
    state: &AppState,
    lane: &LaneBinding,
    workspace_root: &Path,
    active_agent_id: &str,
) {
    let db = state.auth.db().clone();
    let registry = state.runtime_registry.clone();
    let lane = lane.clone();
    let workspace_root = workspace_root.to_path_buf();
    let agent_for_usage = active_agent_id.to_string();
    let context_usage = tokio::task::spawn_blocking(move || {
        let conn = db.connect().ok()?;
        load_lane_context_usage_on_conn(
            &conn,
            registry.as_deref(),
            &lane,
            &workspace_root,
            &agent_for_usage,
        )
    })
    .await
    .ok()
    .flatten();
    if let Some(obj) = frame.as_object_mut() {
        obj.insert(
            "contextUsage".to_string(),
            context_usage.map(|u| json!(u)).unwrap_or(Value::Null),
        );
    }
}

async fn handle_set_agent(
    socket: &mut LaneSocket<'_>,
    connection: &mut ConnectionContext<'_>,
    payload: Option<&Value>,
) -> bool {
    let requested = match payload {
        Some(Value::String(value)) => value.trim().to_string(),
        Some(Value::Object(map)) => map
            .get("agentId")
            .or_else(|| map.get("agent_id"))
            .or_else(|| map.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string(),
        _ => String::new(),
    };
    if requested.is_empty() {
        if !send_json(
            socket,
            json!({ "type": "error", "message": "Agent ID is required." }),
        )
        .await
        {
            return false;
        }
        let mut frame = build_agents(connection.state, &connection.active_agent_id);
        attach_lane_context_usage_to_agents_frame(
            &mut frame,
            connection.state,
            &connection.lane,
            &connection.current_cwd,
            &connection.active_agent_id,
        )
        .await;
        return send_json(socket, frame).await;
    }

    if let Some(registry) = connection.state.runtime_registry.as_ref() {
        registry.ensure_probed().await;
        if let Err(message) = registry.is_agent_ready(&requested) {
            if !send_json(socket, json!({ "type": "error", "message": message })).await {
                return false;
            }
            let mut frame = build_agents(connection.state, &connection.active_agent_id);
            attach_lane_context_usage_to_agents_frame(
                &mut frame,
                connection.state,
                &connection.lane,
                &connection.current_cwd,
                &connection.active_agent_id,
            )
            .await;
            return send_json(socket, frame).await;
        }
        let canonical = registry
            .resolve_runtime_agent_id(&requested)
            .unwrap_or(requested);
        connection.active_agent_id = resolve_lane_active_agent_async(
            connection.state,
            &connection.lane.namespace,
            &connection.lane.logical_history_key,
        )
        .await;
        if canonical != connection.active_agent_id {
            let _ = cancel_pending_quota_resumes_for_connection(connection);
        }
        connection.active_agent_id = canonical.clone();
        save_lane_agent_async(registry, &connection.lane.logical_history_key, &canonical).await;
        let mut frame = build_agents(connection.state, &connection.active_agent_id);
        attach_lane_context_usage_to_agents_frame(
            &mut frame,
            connection.state,
            &connection.lane,
            &connection.current_cwd,
            &connection.active_agent_id,
        )
        .await;
        return send_json(socket, frame).await;
    }

    if requested != "codex" {
        if !send_json(
            socket,
            json!({ "type": "error", "message": format!("Unknown runtime agent '{requested}'.") }),
        )
        .await
        {
            return false;
        }
    } else {
        connection.active_agent_id = resolve_lane_active_agent_async(
            connection.state,
            &connection.lane.namespace,
            &connection.lane.logical_history_key,
        )
        .await;
        if requested != connection.active_agent_id {
            let _ = cancel_pending_quota_resumes_for_connection(connection);
        }
        connection.active_agent_id = requested;
    }
    let mut frame = build_agents(connection.state, &connection.active_agent_id);
    attach_lane_context_usage_to_agents_frame(
        &mut frame,
        connection.state,
        &connection.lane,
        &connection.current_cwd,
        &connection.active_agent_id,
    )
    .await;
    send_json(socket, frame).await
}

async fn handle_model_override(
    socket: &mut LaneSocket<'_>,
    connection: &mut ConnectionContext<'_>,
    payload: Option<&Value>,
    client_message_id: Option<&str>,
) -> bool {
    let is_passive_sync = payload.and_then(Value::as_object).is_some_and(|map| {
        map.get("source")
            .and_then(Value::as_str)
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("sync"))
            || map.get("userInitiated").and_then(Value::as_bool) == Some(false)
    });
    let requested_model = payload
        .and_then(Value::as_object)
        .and_then(|map| {
            map.get("model")
                .or_else(|| map.get("modelId"))
                .or_else(|| map.get("model_id"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let requested_effort = payload
        .and_then(Value::as_object)
        .and_then(|map| {
            map.get("model_reasoning_effort")
                .or_else(|| map.get("modelReasoningEffort"))
                .or_else(|| map.get("reasoning_effort"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    let build_failure = |code: &str, message: String, requested: &str, active_agent_id: &str| {
        let mut frame = Map::new();
        frame.insert("type".to_string(), json!("result"));
        frame.insert("ok".to_string(), json!(false));
        frame.insert("kind".to_string(), json!("model_override"));
        if is_passive_sync {
            frame.insert("source".to_string(), json!("sync"));
        }
        if !active_agent_id.trim().is_empty() {
            frame.insert("activeAgentId".to_string(), json!(active_agent_id.trim()));
        }
        frame.insert("output".to_string(), json!(message));
        frame.insert(
            "errorInfo".to_string(),
            json!({
                "code": code,
                "retryable": false,
                "needsReset": false,
                "requestedModel": requested,
            }),
        );
        if let Some(id) = client_message_id {
            frame.insert("client_message_id".to_string(), json!(id));
            frame.insert("clientMessageId".to_string(), json!(id));
        }
        Value::Object(frame)
    };

    if requested_model.is_empty() || requested_model.eq_ignore_ascii_case("auto") {
        return send_json(
            socket,
            build_failure(
                "conversation_model_unavailable",
                "Model selection is required.".to_string(),
                &requested_model,
                &connection.active_agent_id,
            ),
        )
        .await;
    }

    let previous_active_agent_id = connection.active_agent_id.clone();

    if let Some(registry) = connection.state.runtime_registry.as_ref() {
        registry.ensure_probed().await;
    }

    let normalized_effort = match requested_effort.as_deref() {
        Some(raw) => {
            let lowered = raw.to_ascii_lowercase();
            if REASONING_EFFORTS.contains(&lowered.as_str()) {
                lowered
            } else {
                return send_json(
                    socket,
                    build_failure(
                        "conversation_model_unavailable",
                        format!("Unsupported reasoning effort '{raw}'."),
                        &requested_model,
                        &connection.active_agent_id,
                    ),
                )
                .await;
            }
        }
        None => "high".to_string(),
    };

    if connection.state.runtime_registry.is_some() {
        connection.active_agent_id = resolve_lane_active_agent_async(
            connection.state,
            &connection.lane.namespace,
            &connection.lane.logical_history_key,
        )
        .await;
    }

    let agent_id = if let Some(registry) = connection.state.runtime_registry.as_ref() {
        if let Err(message) = registry.is_agent_ready(&connection.active_agent_id) {
            return send_json(
                socket,
                build_failure(
                    "runtime_unavailable",
                    message,
                    &requested_model,
                    &connection.active_agent_id,
                ),
            )
            .await;
        }
        registry
            .resolve_runtime_agent_id(&connection.active_agent_id)
            .unwrap_or_else(|| connection.active_agent_id.clone())
    } else {
        connection.active_agent_id.clone()
    };
    connection.active_agent_id = agent_id.clone();

    let agent_changed = connection.active_agent_id != previous_active_agent_id;

    let db = connection.state.auth.db().clone();
    let registry = connection.state.runtime_registry.clone();
    let model_for_lookup = requested_model.clone();
    let agent_for_lookup = agent_id.clone();
    let resolved = tokio::task::spawn_blocking(move || {
        let conn = db.connect().map_err(|error| error.to_string())?;
        initialize_model_services(&conn).map_err(|error| error.to_string())?;
        let (resolved_id, label) = if let Some(registry) = registry.as_deref() {
            registry
                .resolve_catalog_model_for_agent(&conn, &agent_for_lookup, &model_for_lookup)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| {
                    format!(
                        "Model '{model_for_lookup}' is not available for runtime '{agent_for_lookup}'."
                    )
                })?
        } else {
            let model = resolve_conversation_model(&conn, &model_for_lookup)
                .map_err(|error| error.to_string())?;
            let label = if !model.display_name.trim().is_empty() {
                model.display_name.trim().to_string()
            } else {
                model.model_id.clone()
            };
            (model.id, label)
        };
        Ok::<(String, String), String>((resolved_id, label))
    })
    .await;

    match resolved {
        Ok(Ok((resolved_id, label))) => {
            if connection.state.runtime_registry.is_some() && agent_changed {
                let mut agents_frame = build_agents(connection.state, &connection.active_agent_id);
                attach_lane_context_usage_to_agents_frame(
                    &mut agents_frame,
                    connection.state,
                    &connection.lane,
                    &connection.current_cwd,
                    &connection.active_agent_id,
                )
                .await;
                if !send_json(socket, agents_frame).await {
                    return false;
                }
            }
            if !is_passive_sync {
                let _ = cancel_pending_quota_resumes_for_connection(connection);
            }
            let mut frame = Map::new();
            frame.insert("type".to_string(), json!("result"));
            frame.insert("ok".to_string(), json!(true));
            frame.insert("kind".to_string(), json!("model_override"));
            if is_passive_sync {
                frame.insert("source".to_string(), json!("sync"));
            }
            frame.insert("model".to_string(), json!(resolved_id));
            frame.insert("model_display_name".to_string(), json!(label));
            frame.insert(
                "model_reasoning_effort".to_string(),
                json!(normalized_effort),
            );
            frame.insert(
                "activeAgentId".to_string(),
                json!(connection.active_agent_id),
            );
            frame.insert("effectiveModel".to_string(), json!(resolved_id));
            frame.insert(
                "effectiveModelReasoningEffort".to_string(),
                json!(normalized_effort),
            );
            frame.insert(
                "output".to_string(),
                json!(format!("Model switched to {label} ({normalized_effort})")),
            );
            if let Some(id) = client_message_id {
                frame.insert("client_message_id".to_string(), json!(id));
                frame.insert("clientMessageId".to_string(), json!(id));
            }
            send_json(socket, Value::Object(frame)).await
        }
        Ok(Err(message)) => {
            if let Some(registry) = connection.state.runtime_registry.as_ref()
                && agent_changed
            {
                let mut agents_frame = build_agents_with_default_model(
                    connection.state,
                    registry,
                    &connection.active_agent_id,
                )
                .await;
                attach_lane_context_usage_to_agents_frame(
                    &mut agents_frame,
                    connection.state,
                    &connection.lane,
                    &connection.current_cwd,
                    &connection.active_agent_id,
                )
                .await;
                if !send_json(socket, agents_frame).await {
                    return false;
                }
            }
            send_json(
                socket,
                build_failure(
                    "conversation_model_unavailable",
                    message,
                    &requested_model,
                    &agent_id,
                ),
            )
            .await
        }
        Err(error) => {
            if let Some(registry) = connection.state.runtime_registry.as_ref()
                && agent_changed
            {
                let mut agents_frame = build_agents_with_default_model(
                    connection.state,
                    registry,
                    &connection.active_agent_id,
                )
                .await;
                attach_lane_context_usage_to_agents_frame(
                    &mut agents_frame,
                    connection.state,
                    &connection.lane,
                    &connection.current_cwd,
                    &connection.active_agent_id,
                )
                .await;
                if !send_json(socket, agents_frame).await {
                    return false;
                }
            }
            send_json(
                socket,
                build_failure(
                    "conversation_model_unavailable",
                    format!("Model switch failed: {error}"),
                    &requested_model,
                    &agent_id,
                ),
            )
            .await
        }
    }
}

async fn default_catalog_model_for_agent_async(
    state: &AppState,
    registry: &Arc<crate::runtimes::RuntimeRegistry>,
    agent_id: &str,
) -> Option<String> {
    let db = state.auth.db().clone();
    let registry = Arc::clone(registry);
    let agent_for_model = agent_id.to_string();
    tokio::task::spawn_blocking(move || {
        let conn = db.connect().ok()?;
        initialize_model_services(&conn).ok()?;
        registry
            .default_catalog_model_for_agent(&conn, &agent_for_model)
            .ok()
            .flatten()
            .map(|(id, _)| id)
    })
    .await
    .ok()
    .flatten()
}

async fn build_agents_with_default_model(
    state: &AppState,
    registry: &Arc<crate::runtimes::RuntimeRegistry>,
    active_agent_id: &str,
) -> Value {
    let mut frame = build_agents(state, active_agent_id);
    if let Some(model_id) =
        default_catalog_model_for_agent_async(state, registry, active_agent_id).await
        && let Some(map) = frame.as_object_mut()
    {
        map.insert("effectiveModel".to_string(), json!(model_id));
        map.insert("effectiveModelReasoningEffort".to_string(), json!("high"));
    }
    frame
}

async fn reconcile_agents_broadcast_for_connection(
    connection: &mut ConnectionContext<'_>,
    mut frame: Value,
) -> Value {
    let Some(registry) = connection.state.runtime_registry.as_ref() else {
        return frame;
    };
    let desired = resolve_lane_active_agent_async(
        connection.state,
        &connection.lane.namespace,
        &connection.lane.logical_history_key,
    )
    .await;
    let agent_changed = desired != connection.active_agent_id;
    if agent_changed {
        connection.active_agent_id = desired.clone();
    }
    if let Some(map) = frame.as_object_mut() {
        // Refresh the `agents` array from live registry state so queued snapshots never
        // advertise stale readiness alongside the lane's pinned active runtime.
        map.insert("agents".to_string(), json!(registry.list_agents()));
        if agent_changed {
            map.insert("activeAgentId".to_string(), json!(desired));
            if let Some(model_id) =
                default_catalog_model_for_agent_async(connection.state, registry, &desired).await
            {
                map.insert("effectiveModel".to_string(), json!(model_id));
                map.insert("effectiveModelReasoningEffort".to_string(), json!("high"));
            }
        }
    }
    if agent_changed {
        attach_lane_context_usage_to_agents_frame(
            &mut frame,
            connection.state,
            &connection.lane,
            &connection.current_cwd,
            &connection.active_agent_id,
        )
        .await;
    }
    frame
}

async fn handle_command_message(
    socket: &mut LaneSocket<'_>,
    connection: &mut ConnectionContext<'_>,
    payload: Option<&Value>,
) -> bool {
    let request = match parse_command_request(payload) {
        Ok(request) => request,
        Err(message) => {
            add_command_history(connection, message, Some("error")).await;
            emit_lane_event(connection, json!({ "type": "error", "message": message })).await;
            return true;
        }
    };

    if let Some(slash) = request.slash.as_ref() {
        match slash.command.as_str() {
            "pwd" => {
                let output = format!("当前工作目录: {}", connection.current_cwd.to_string_lossy());
                emit_lane_event(
                    connection,
                    json!({ "type": "result", "ok": true, "output": output, "kind": "status" }),
                )
                .await;
                add_command_history(connection, output, Some("status")).await;
                return true;
            }
            "clear" => {
                supersede_prompt_queue_lane(connection);
                clear_command_history(connection).await;
                emit_lane_event(
                    connection,
                    json!({
                        "type": "result",
                        "ok": true,
                        "output": "已清空当前会话历史",
                        "kind": "clear_history",
                    }),
                )
                .await;
                return true;
            }
            "cd" => return handle_cd_command(socket, connection, &request).await,
            _ => {}
        }
    }

    if is_blocked_user_slash_command(request.normalized_slash.as_deref()) {
        return true;
    }
    execute_command_line(socket, connection, &request).await
}

async fn preflight_command(
    socket: &mut LaneSocket<'_>,
    connection: &ConnectionContext<'_>,
    payload: Option<&Value>,
    client_message_id: Option<&str>,
    received_at: i64,
) -> Option<bool> {
    let client_message_id = client_message_id?;
    let command = persistent_command_text(payload)?;
    let kind = ads_state::build_client_message_history_kind(client_message_id, None);
    let outcome = append_history(
        connection,
        HistoryEntry {
            role: "user".to_string(),
            text: command.clone(),
            ts: received_at,
            kind: Some(kind.clone()),
        },
    )
    .await;
    match outcome {
        Some(ads_state::HistoryAddOutcome::Inserted) => {}
        Some(ads_state::HistoryAddOutcome::Duplicate) => {
            return Some(
                send_json(
                    socket,
                    json!({
                        "type": "ack",
                        "client_message_id": client_message_id,
                        "duplicate": true,
                    }),
                )
                .await,
            );
        }
        Some(ads_state::HistoryAddOutcome::Invalid) | None => {
            return Some(
                send_json(
                    socket,
                    json!({ "type": "error", "message": "消息保存失败，请重试" }),
                )
                .await,
            );
        }
    }
    let framed = persist_lane_event(
        connection,
        json!({
            "type": "user",
            "clientMessageId": client_message_id,
            "text": command,
            "ts": received_at,
            "eventId": format!("user:{client_message_id}"),
            "kind": kind,
        }),
    )
    .await;
    if !send_json(socket, framed.clone()).await {
        return Some(false);
    }
    let lane = &connection.lane;
    connection.state.ws.broadcast_lane_frame_excluding(
        &lane.auth_user_id,
        &lane.session_id,
        &lane.chat_session_id,
        &lane.logical_history_key,
        lane.generation,
        Some(connection.connection_id),
        &framed,
    );
    if !send_json(
        socket,
        json!({
            "type": "ack",
            "client_message_id": client_message_id,
            "duplicate": false,
        }),
    )
    .await
    {
        return Some(false);
    }
    None
}

fn persistent_command_text(payload: Option<&Value>) -> Option<String> {
    let raw = match payload {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Object(record)) => record.get("command").and_then(Value::as_str)?.to_string(),
        _ => return None,
    };
    let command = raw.trim().to_string();
    if command.is_empty() {
        return None;
    }
    let silent = payload
        .and_then(Value::as_object)
        .and_then(|record| record.get("silent"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if silent || is_cd_command_line(&command) {
        return None;
    }
    Some(command)
}

fn is_cd_command_line(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("/cd") else {
        return false;
    };
    rest.chars()
        .next()
        .is_none_or(|value| !(value.is_ascii_alphanumeric() || value == '_'))
}

async fn handle_cd_command(
    socket: &mut LaneSocket<'_>,
    connection: &mut ConnectionContext<'_>,
    request: &ParsedCommandRequest,
) -> bool {
    let body = request
        .slash
        .as_ref()
        .map(|slash| slash.body.as_str())
        .unwrap_or_default();
    if body.is_empty() {
        let output = "用法: /cd <path>";
        add_command_history(connection, output, Some("error")).await;
        emit_lane_event(
            connection,
            json!({ "type": "result", "ok": false, "output": output }),
        )
        .await;
        return true;
    }

    let current_cwd = match set_user_cwd(body, connection.state.allowed_dirs.as_slice()) {
        Ok(path) => path,
        Err(error) => {
            let output = format!("错误: {}", error.message);
            add_command_history(connection, output.clone(), Some("error")).await;
            emit_lane_event(
                connection,
                json!({ "type": "result", "ok": false, "output": output }),
            )
            .await;
            return true;
        }
    };

    let previous_cwd = connection.current_cwd.clone();
    connection.current_cwd = current_cwd.clone();
    connection.state.ws.remember_workspace(
        &connection.lane.auth_user_id,
        &connection.lane.session_id,
        current_cwd.clone(),
    );
    let cwd_key = derive_web_user_id(&connection.lane).to_string();
    let cwd_value = current_cwd.to_string_lossy().to_string();
    let db = connection.state.auth.db().clone();
    let persist =
        tokio::task::spawn_blocking(move || ads_state::set_user_cwd(&db, &cwd_key, &cwd_value))
            .await;
    match persist {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => eprintln!("[ads-ws] failed to persist cwd: {error}"),
        Err(error) => eprintln!("[ads-ws] cwd persist worker failed: {error}"),
    }

    let mut message = format!("已切换到: {}", current_cwd.to_string_lossy());
    if previous_cwd != current_cwd {
        message.push_str("\n提示: 代理上下文已切换到新目录");
    } else {
        message.push_str("\n提示: 已在相同目录，无需重置会话");
    }
    if !request.silent {
        if !send_json(
            socket,
            json!({ "type": "result", "ok": true, "output": message, "kind": "status" }),
        )
        .await
        {
            return false;
        }
        add_command_history(connection, message, Some("status")).await;
    }
    emit_workspace_state(connection).await;
    true
}

async fn execute_command_line(
    socket: &mut LaneSocket<'_>,
    connection: &mut ConnectionContext<'_>,
    request: &ParsedCommandRequest,
) -> bool {
    let guard = Arc::clone(&connection.state.ws).begin_command_cancel(&connection.lane.history_key);
    let cancelled = guard.subscribe();
    let command = request.command.clone();
    let cwd = connection.current_cwd.clone();
    let run = tokio::task::spawn_blocking(move || run_ads_command_line(&command, &cwd));

    tokio::select! {
        joined = run => {
            match joined {
                Ok(result) => {
                    emit_lane_event(
                        connection,
                        json!({
                            "type": "result",
                            "ok": result.ok,
                            "kind": "execute",
                            "command": request.command,
                        }),
                    ).await;
                    add_command_history(
                        connection,
                        format_command_history_text(&request.command, &result.output),
                        Some("execute"),
                    ).await;
                    emit_workspace_state(connection).await;
                }
                Err(error) => {
                    let message = error.to_string();
                    emit_lane_event(
                        connection,
                        json!({
                            "type": "result",
                            "ok": false,
                            "kind": "execute",
                            "command": request.command,
                        }),
                    ).await;
                    add_command_history(
                        connection,
                        format_command_history_text(&request.command, &message),
                        Some("execute"),
                    ).await;
                }
            }
        }
        _ = wait_for_cancellation(cancelled) => {
            let output = "已中断，输出可能不完整";
            emit_lane_event(
                connection,
                json!({
                    "type": "result",
                    "ok": false,
                    "kind": "execute",
                    "command": request.command,
                }),
            ).await;
            add_command_history(
                connection,
                format_command_history_text(&request.command, output),
                Some("execute"),
            ).await;
        }
    }

    drop(guard);
    let _ = socket;
    true
}

async fn wait_for_cancellation(mut receiver: tokio::sync::watch::Receiver<bool>) {
    loop {
        if *receiver.borrow() {
            return;
        }
        if receiver.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn format_command_history_text(command: &str, output: &str) -> String {
    let command = command.trim();
    let output = output.trim_end();
    if output.is_empty() {
        format!("$ {command}")
    } else {
        format!("$ {command}\n{output}")
    }
}

async fn add_command_history(
    connection: &ConnectionContext<'_>,
    text: impl Into<String>,
    kind: Option<&str>,
) {
    let entry = HistoryEntry {
        role: "status".to_string(),
        text: text.into(),
        ts: ads_contract::time::now_unix_millis(),
        kind: kind.map(str::to_string),
    };
    let _ = append_history(connection, entry).await;
}

async fn append_history(
    connection: &ConnectionContext<'_>,
    entry: HistoryEntry,
) -> Option<ads_state::HistoryAddOutcome> {
    let db = connection.state.auth.db().clone();
    let lane = connection.lane.clone();
    let config = connection.history_config;
    let result = tokio::task::spawn_blocking(move || {
        let database = db.connect()?;
        let store = HistoryStore::new(
            lane.namespace,
            config.max_entries_per_session,
            config.max_text_length,
        );
        store.add(&database, &lane.history_key, entry)
    })
    .await;
    match result {
        Ok(Ok(outcome)) => Some(outcome),
        Ok(Err(error)) => {
            eprintln!("[ads-ws] failed to add command history: {error}");
            None
        }
        Err(error) => {
            eprintln!("[ads-ws] command history worker failed: {error}");
            None
        }
    }
}

async fn clear_command_history(connection: &ConnectionContext<'_>) {
    let db = connection.state.auth.db().clone();
    let lane = connection.lane.clone();
    let config = connection.history_config;
    let result = tokio::task::spawn_blocking(move || {
        let database = db.connect()?;
        let store = HistoryStore::new(
            lane.namespace,
            config.max_entries_per_session,
            config.max_text_length,
        );
        store.clear(&database, &lane.history_key)?;
        delete_subagent_sessions_for_parent(
            &database,
            &lane.auth_user_id,
            &lane.session_id,
            &lane.logical_history_key,
        )
    })
    .await;
    match result {
        Ok(Ok(deleted_subagent_keys)) => {
            if !deleted_subagent_keys.is_empty() {
                connection
                    .state
                    .ws
                    .retire_subagent_lanes(&deleted_subagent_keys);
            }
        }
        Ok(Err(error)) => eprintln!("[ads-ws] failed to clear command history: {error}"),
        Err(error) => eprintln!("[ads-ws] command history worker failed: {error}"),
    }
}

async fn persist_lane_event(connection: &ConnectionContext<'_>, payload: Value) -> Value {
    let lane = connection.lane.clone();
    let db = connection.state.auth.db().clone();
    let ws = Arc::clone(&connection.state.ws);
    let namespace = lane.namespace.clone();
    let history_key = lane.history_key.clone();
    tokio::task::spawn_blocking(move || {
        let mut framed = project_command_frame(payload);
        let event_type = framed
            .as_object()
            .and_then(|record| record.get("type"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        let explicit_event_id = framed
            .as_object()
            .and_then(|record| {
                record
                    .get("eventId")
                    .or_else(|| record.get("event_id"))
                    .and_then(Value::as_str)
            })
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        if !event_type.is_empty()
            && !ads_state::TRANSIENT_SYNC_EVENT_TYPES.contains(&event_type.as_str())
            && let Ok(mut database) = db.connect()
        {
            let seq = SyncEventStore::default()
                .append(
                    &mut database,
                    AppendSyncEvent {
                        namespace: &namespace,
                        lane_key: &history_key,
                        event_type: &event_type,
                        event_id: explicit_event_id.as_deref(),
                        revision: None,
                        payload: &framed,
                        ts: Some(ads_contract::time::now_unix_millis()),
                        run_id: None,
                    },
                )
                .map_err(|error| {
                    eprintln!("[ads-ws] failed to persist command event: {error}");
                    error
                })
                .ok()
                .flatten();
            if let Some(seq) = seq {
                ws.record_lane_sync_seq(&namespace, &history_key, seq);
                if let Some(record) = framed.as_object_mut() {
                    record.insert("seq".to_string(), json!(seq));
                }
            }
        }
        framed
    })
    .await
    .unwrap_or_else(|error| {
        eprintln!("[ads-ws] command event worker failed: {error}");
        json!({ "type": "error", "message": "Failed to emit command event" })
    })
}

async fn emit_lane_event(connection: &ConnectionContext<'_>, payload: Value) {
    let framed = persist_lane_event(connection, payload).await;
    let lane = &connection.lane;
    connection.state.ws.broadcast_lane_frame(
        &lane.auth_user_id,
        &lane.session_id,
        &lane.chat_session_id,
        &lane.logical_history_key,
        lane.generation,
        &framed,
    );
}

async fn emit_workspace_state(connection: &ConnectionContext<'_>) {
    let cwd = connection.current_cwd.clone();
    let data = tokio::task::spawn_blocking(move || workspace_state(&cwd))
        .await
        .unwrap_or_else(|error| {
            eprintln!("[ads-ws] workspace state worker failed: {error}");
            json!({ "path": connection.current_cwd.to_string_lossy() })
        });
    emit_lane_event(connection, json!({ "type": "workspace", "data": data })).await;
}

fn read_prompt_ids(value: Option<&Value>) -> Vec<String> {
    let Some(values) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    values
        .iter()
        .filter_map(|value| {
            let id = match value {
                Value::String(value) => value.trim().to_string(),
                Value::Null => String::new(),
                other => node_string(other).trim().to_string(),
            };
            (!id.is_empty() && seen.insert(id.clone())).then_some(id)
        })
        .collect()
}

fn cancel_prompt_for_lane(
    connection: &ConnectionContext<'_>,
    client_message_id: &str,
) -> Result<ads_state::CancelPromptResult, String> {
    let Some(service) = connection.state.prompt_queue.as_ref() else {
        return Err("Prompt queue is unavailable".to_string());
    };
    service
        .cancel(CancelPromptInput {
            client_message_id: client_message_id.to_string(),
            lane: prompt_queue_lane(&connection.lane),
            user_id: derive_web_user_id(&connection.lane),
        })
        .map_err(|error| error.to_string())
}

async fn handle_cancel_prompt(
    socket: &mut LaneSocket<'_>,
    connection: &mut ConnectionContext<'_>,
    frame: &Map<String, Value>,
    frame_client_message_id: Option<&str>,
) -> bool {
    let payload = frame.get("payload").and_then(Value::as_object);
    let client_message_id = frame_client_message_id
        .map(str::to_string)
        .or_else(|| {
            payload
                .and_then(|payload| {
                    payload
                        .get("clientMessageId")
                        .or_else(|| payload.get("client_message_id"))
                })
                .map(node_string)
        })
        .unwrap_or_default()
        .trim()
        .to_string();
    if client_message_id.is_empty() {
        return send_json(
            socket,
            json!({ "type": "error", "message": "Missing client message id for prompt cancellation" }),
        )
        .await;
    }
    if connection.state.prompt_queue.is_none() {
        return send_json(
            socket,
            json!({
                "type": "ack",
                "client_message_id": client_message_id,
                "queue_status": "cancelled",
                "duplicate": true,
            }),
        )
        .await;
    }
    let result = match cancel_prompt_for_lane(connection, &client_message_id) {
        Ok(result) => result,
        Err(error) => {
            return send_json(
                socket,
                json!({ "type": "error", "message": error, "client_message_id": client_message_id }),
            )
            .await;
        }
    };
    if result.cancelled {
        prompt_queue_cancelled_payload(
            connection.state,
            &connection.lane,
            &client_message_id,
            true,
        );
    } else if result.reason == PromptQueueCancelReason::AlreadyCancelled {
        prompt_queue_cancelled_payload(
            connection.state,
            &connection.lane,
            &client_message_id,
            false,
        );
    }
    send_json(
        socket,
        json!({
            "type": "ack",
            "client_message_id": client_message_id,
            "queue_status": if result.reason == PromptQueueCancelReason::NotQueued {
                "consumed"
            } else {
                "cancelled"
            },
            "duplicate": !result.cancelled,
        }),
    )
    .await
}

async fn handle_promote_prompt(
    socket: &mut LaneSocket<'_>,
    connection: &mut ConnectionContext<'_>,
    frame: &Map<String, Value>,
    frame_client_message_id: Option<&str>,
) -> bool {
    let payload = frame.get("payload").and_then(Value::as_object);
    let client_message_id = frame_client_message_id
        .map(str::to_string)
        .or_else(|| {
            payload
                .and_then(|payload| {
                    payload
                        .get("clientMessageId")
                        .or_else(|| payload.get("client_message_id"))
                })
                .map(node_string)
        })
        .unwrap_or_default()
        .trim()
        .to_string();
    if client_message_id.is_empty() {
        return send_json(
            socket,
            json!({ "type": "error", "message": "Missing client message id for prompt promotion" }),
        )
        .await;
    }
    let Some(service) = connection.state.prompt_queue.as_ref() else {
        return send_json(
            socket,
            json!({ "type": "error", "message": "Prompt queue is unavailable" }),
        )
        .await;
    };
    let result = match service.promote(PromotePromptInput {
        client_message_id: client_message_id.clone(),
        lane: prompt_queue_lane(&connection.lane),
        user_id: derive_web_user_id(&connection.lane),
    }) {
        Ok(result) => result,
        Err(error) => {
            return send_json(
                socket,
                json!({ "type": "error", "message": error.to_string(), "client_message_id": client_message_id }),
            )
            .await;
        }
    };
    if result.promoted {
        let _ = abort_prompt_queue_lane_except(connection, &client_message_id);
        let _ = connection
            .state
            .ws
            .cancel_command(&connection.lane.history_key);
    }
    let queue_status = match result.reason {
        PromptQueuePromoteReason::Promoted => "promoted",
        PromptQueuePromoteReason::AlreadyRunning => "running",
        PromptQueuePromoteReason::NotQueued => "not_queued",
    };
    send_json(
        socket,
        json!({
            "type": "ack",
            "client_message_id": client_message_id,
            "queue_status": queue_status,
            "promoted": result.promoted,
        }),
    )
    .await
}

async fn handle_retry_agent_message(
    socket: &mut LaneSocket<'_>,
    _connection: &ConnectionContext<'_>,
    _payload: Option<&Value>,
) -> bool {
    send_json(
        socket,
        json!({
            "type": "agent_message_retry_error",
            "message": "Cross-lane agent handoffs are retired; reviews now run inline as subagents."
        }),
    )
    .await
}

async fn handle_prompt_reconcile(
    socket: &mut LaneSocket<'_>,
    connection: &mut ConnectionContext<'_>,
    payload: Option<&Value>,
) -> bool {
    let payload = payload.and_then(Value::as_object);
    let client_message_ids = read_prompt_ids(payload.and_then(|payload| {
        payload
            .get("clientMessageIds")
            .or_else(|| payload.get("client_message_ids"))
    }));
    let cancel_client_message_ids = read_prompt_ids(payload.and_then(|payload| {
        payload
            .get("cancelClientMessageIds")
            .or_else(|| payload.get("cancel_client_message_ids"))
    }));
    if client_message_ids.len() > 5_000 || cancel_client_message_ids.len() > 5_000 {
        return send_json(
            socket,
            json!({ "type": "prompt_reconcile_error", "message": "Too many prompt identities to reconcile" }),
        )
        .await;
    }
    let Some(service) = connection.state.prompt_queue.as_ref() else {
        return send_json(
            socket,
            json!({ "type": "prompt_reconcile_error", "message": "Prompt reconciliation is unavailable" }),
        )
        .await;
    };

    for client_message_id in &cancel_client_message_ids {
        let result = match cancel_prompt_for_lane(connection, client_message_id) {
            Ok(result) => result,
            Err(error) => {
                return send_json(
                    socket,
                    json!({ "type": "prompt_reconcile_error", "message": error }),
                )
                .await;
            }
        };
        if result.cancelled {
            prompt_queue_cancelled_payload(
                connection.state,
                &connection.lane,
                client_message_id,
                true,
            );
        } else if result.reason == PromptQueueCancelReason::AlreadyCancelled {
            prompt_queue_cancelled_payload(
                connection.state,
                &connection.lane,
                client_message_id,
                false,
            );
        }
    }

    let mut identities = client_message_ids;
    for client_message_id in cancel_client_message_ids {
        if !identities.contains(&client_message_id) {
            identities.push(client_message_id);
        }
    }
    let reconciled = service.reconcile(ReconcilePromptIdentitiesInput {
        lane: prompt_queue_lane(&connection.lane),
        user_id: derive_web_user_id(&connection.lane),
        client_message_ids: identities,
    });
    match reconciled {
        Ok(identities) => {
            send_json(
                socket,
                json!({
                    "type": "prompt_reconcile_result",
                    "identities": serde_json::to_value(identities).unwrap_or_else(|_| json!([])),
                }),
            )
            .await
        }
        Err(error) => {
            send_json(
                socket,
                json!({ "type": "prompt_reconcile_error", "message": error.to_string() }),
            )
            .await
        }
    }
}

fn resolve_switch_target(frame: &Map<String, Value>) -> String {
    let raw = frame
        .get("payload")
        .and_then(Value::as_object)
        .and_then(|payload| payload.get("chatSessionId"))
        .map_or_else(String::new, node_string);
    let normalized = normalize_chat_session_id(&raw);
    if normalized.is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        normalized
    }
}

fn node_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(value) => value.clone(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::Array(values) => values.iter().map(node_string).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

async fn switch_chat_and_reply(
    socket: &mut LaneSocket<'_>,
    connection: &mut ConnectionContext<'_>,
    target_chat_session_id: &str,
) -> bool {
    if is_subagent_chat_session_id(target_chat_session_id) {
        return send_json(
            socket,
            json!({
                "type": "error",
                "message": "Cannot switch a primary conversation lane to a subagent child session",
                "errorInfo": {
                    "code": "invalid_chat_session",
                    "retryable": false,
                    "needsReset": false,
                }
            }),
        )
        .await;
    }
    let state = connection.state;
    let shared_gate = state.ws.lane_reset_lock(&reset_gate_key(
        &connection.lane.auth_user_id,
        &connection.lane.session_id,
    ));
    let _shared_guard = shared_gate.lock().await;
    let publish_selection = connection.lane.chat_session_id != ACOPILOT_CHAT_SESSION_ID
        && target_chat_session_id != ACOPILOT_CHAT_SESSION_ID;
    let db = state.auth.db().clone();
    let registry_for_db = state.runtime_registry.clone();
    let current_lane = connection.lane.clone();
    let target_chat_session_id = target_chat_session_id.to_string();
    let workspace_root = connection.current_cwd.clone();
    let history_config = connection.history_config;
    let switched = tokio::task::spawn_blocking(move || {
        resolve_switched_lane_binding(
            &db,
            &current_lane,
            &target_chat_session_id,
            publish_selection,
        )
    })
    .await;

    let (next_lane, project_changed) = match switched {
        Ok(Ok(switched)) => switched,
        Ok(Err(error)) => {
            eprintln!("[ads-ws] switch_chat_session failed: {error}");
            let _ = send_json(
                socket,
                json!({ "type": "error", "message": "Failed to switch chat session" }),
            )
            .await;
            close_socket(socket, 1012, "session selection failed").await;
            return false;
        }
        Err(error) => {
            eprintln!("[ads-ws] switch_chat_session worker failed: {error}");
            let _ = send_json(
                socket,
                json!({ "type": "error", "message": "Failed to switch chat session" }),
            )
            .await;
            close_socket(socket, 1012, "session selection failed").await;
            return false;
        }
    };

    if next_lane.chat_session_id != connection.lane.chat_session_id {
        supersede_prompt_queue_lane(connection);
    }
    connection.lane = next_lane;
    // Update the live lane binding before reading bootstrap state so broadcasts on the
    // destination session cannot slip between SyncEventStore snapshotting and subscription.
    state
        .ws
        .update_lane_binding(connection.connection_id, &connection.lane);
    state.ws.remember_chat_session(
        &connection.lane.auth_user_id,
        &connection.lane.session_id,
        &connection.lane.chat_session_id,
    );
    let db_for_bootstrap = state.auth.db().clone();
    let lane_for_bootstrap = connection.lane.clone();
    let bootstrap_loaded = tokio::task::spawn_blocking(move || {
        ads_state::retry_on_busy("ws.switch_chat_session_bootstrap", || {
            let mut connection = db_for_bootstrap.connect()?;
            load_bootstrap_for_lane(
                &mut connection,
                registry_for_db.as_deref(),
                &lane_for_bootstrap,
                history_config,
                &workspace_root,
                None,
                BootstrapWorkspaceMode::PathOnly,
            )
        })
    })
    .await;
    let bootstrap = match bootstrap_loaded {
        Ok(Ok(bootstrap)) => bootstrap,
        Ok(Err(error)) => {
            eprintln!("[ads-ws] switch_chat_session bootstrap failed: {error}");
            let _ = send_json(
                socket,
                json!({ "type": "error", "message": "Failed to switch chat session" }),
            )
            .await;
            close_socket(socket, 1012, "session selection failed").await;
            return false;
        }
        Err(error) => {
            eprintln!("[ads-ws] switch_chat_session bootstrap worker failed: {error}");
            let _ = send_json(
                socket,
                json!({ "type": "error", "message": "Failed to switch chat session" }),
            )
            .await;
            close_socket(socket, 1012, "session selection failed").await;
            return false;
        }
    };
    if project_changed {
        state.ws.broadcast_session_switch(
            &connection.lane.auth_user_id,
            &connection.lane.session_id,
            connection.connection_id,
            &connection.lane.chat_session_id,
            connection.lane.generation,
        );
    }
    socket.rebind(&connection.lane.chat_session_id);
    connection.active_agent_id = resolve_lane_active_agent_async(
        state,
        &connection.lane.namespace,
        &connection.lane.logical_history_key,
    )
    .await;
    send_bootstrap_frames(
        socket,
        state,
        &bootstrap,
        Some(&connection.lane),
        &connection.active_agent_id,
        &mut connection.bootstrap_guard,
    )
    .await
}

async fn apply_session_switch(
    socket: &mut LaneSocket<'_>,
    connection: &mut ConnectionContext<'_>,
    chat_session_id: &str,
    generation: i64,
) -> bool {
    let state = connection.state;
    let logical_history_key = format!(
        "{}::{}::{}",
        connection.lane.auth_user_id, connection.lane.session_id, chat_session_id
    );
    if chat_session_id != connection.lane.chat_session_id {
        supersede_prompt_queue_lane(connection);
    }
    connection.lane = LaneBinding::new(
        connection.lane.auth_user_id.clone(),
        connection.lane.session_id.clone(),
        chat_session_id,
        logical_history_key,
        generation,
    );
    state
        .ws
        .update_lane_binding(connection.connection_id, &connection.lane);
    state.ws.remember_chat_session(
        &connection.lane.auth_user_id,
        &connection.lane.session_id,
        &connection.lane.chat_session_id,
    );

    let db = state.auth.db().clone();
    let registry_for_db = state.runtime_registry.clone();
    let lane_for_db = connection.lane.clone();
    let workspace_root = connection.current_cwd.clone();
    let history_config = connection.history_config;
    let loaded = tokio::task::spawn_blocking(move || {
        ads_state::retry_on_busy("ws.session_switch_bootstrap", || {
            let mut connection = db.connect()?;
            load_bootstrap_for_lane(
                &mut connection,
                registry_for_db.as_deref(),
                &lane_for_db,
                history_config,
                &workspace_root,
                None,
                BootstrapWorkspaceMode::PathOnly,
            )
        })
    })
    .await;
    let bootstrap = match loaded {
        Ok(Ok(bootstrap)) => bootstrap,
        Ok(Err(error)) => {
            eprintln!("[ads-ws] peer session switch failed: {error}");
            return send_json(
                socket,
                json!({ "type": "error", "message": "Failed to switch chat session" }),
            )
            .await;
        }
        Err(error) => {
            eprintln!("[ads-ws] peer session switch worker failed: {error}");
            return send_json(
                socket,
                json!({ "type": "error", "message": "Failed to switch chat session" }),
            )
            .await;
        }
    };
    socket.rebind(&connection.lane.chat_session_id);
    connection.active_agent_id = resolve_lane_active_agent_async(
        state,
        &connection.lane.namespace,
        &connection.lane.logical_history_key,
    )
    .await;
    send_bootstrap_frames(
        socket,
        state,
        &bootstrap,
        Some(&connection.lane),
        &connection.active_agent_id,
        &mut connection.bootstrap_guard,
    )
    .await
}

fn resolve_switched_lane_binding(
    db: &StateDb,
    current_lane: &LaneBinding,
    target_chat_session_id: &str,
    publish_selection: bool,
) -> Result<(LaneBinding, bool), StateError> {
    let mut connection = db.connect()?;
    let now = ads_contract::time::now_unix_millis();
    let mut project_changed = false;
    if publish_selection {
        if let Some(project) = get_web_project(
            &connection,
            &current_lane.auth_user_id,
            &current_lane.session_id,
        )? {
            if project.chat_session_id != target_chat_session_id {
                update_web_project(
                    &connection,
                    UpdateWebProject {
                        user_id: &current_lane.auth_user_id,
                        project_id: &current_lane.session_id,
                        name: None,
                        chat_session_id: Some(target_chat_session_id),
                    },
                    now,
                )?;
                project_changed = true;
            }
        }
    }

    let namespace = resolve_namespace(target_chat_session_id);
    let logical_history_key = format!(
        "{}::{}::{}",
        current_lane.auth_user_id, current_lane.session_id, target_chat_session_id
    );
    let generation = get_lane_generation(&mut connection, namespace, &logical_history_key, now)?;
    let next_lane = LaneBinding::new(
        current_lane.auth_user_id.clone(),
        current_lane.session_id.clone(),
        target_chat_session_id,
        logical_history_key,
        generation,
    );
    Ok((next_lane, project_changed))
}

fn resolve_clear_history_scope(
    chat_session_id: &str,
    payload: Option<&Value>,
) -> ClearHistoryScope {
    if normalize_chat_session_id(chat_session_id) == ACOPILOT_CHAT_SESSION_ID {
        return ClearHistoryScope::Lane;
    }
    let scope = payload
        .and_then(Value::as_object)
        .and_then(|payload| payload.get("scope"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if scope == "shared" || scope == "project" {
        ClearHistoryScope::Shared
    } else {
        ClearHistoryScope::Lane
    }
}

fn reset_gate_key(auth_user_id: &str, session_id: &str) -> String {
    format!("reset::{auth_user_id}::{session_id}")
}

fn reset_barrier_key(
    auth_user_id: &str,
    session_id: &str,
    chat_session_id: Option<&str>,
) -> String {
    match chat_session_id {
        None => format!("{auth_user_id}\u{0}{session_id}\u{0}shared"),
        Some(chat_session_id) => {
            format!("{auth_user_id}\u{0}{session_id}\u{0}lane\u{0}{chat_session_id}")
        }
    }
}

async fn reset_shared_and_reply(
    socket: &mut LaneSocket<'_>,
    connection: &mut ConnectionContext<'_>,
    is_new_session: bool,
) -> bool {
    let state = connection.state;
    let _barrier = Arc::clone(&state.ws).begin_reset_barrier(reset_barrier_key(
        &connection.lane.auth_user_id,
        &connection.lane.session_id,
        None,
    ));
    let shared_gate = state.ws.lane_reset_lock(&reset_gate_key(
        &connection.lane.auth_user_id,
        &connection.lane.session_id,
    ));
    let _shared_guard = shared_gate.lock().await;
    refresh_lane_generation(connection).await;
    connection.active_agent_id = resolve_lane_active_agent_async(
        connection.state,
        &connection.lane.namespace,
        &connection.lane.logical_history_key,
    )
    .await;
    discard_active_acp_session_for_lane(
        state.runtime_registry.as_deref(),
        state.auth.db(),
        &connection.lane,
        &connection.current_cwd,
        &connection.active_agent_id,
        !is_new_session,
    )
    .await;
    let chat_session_ids = state
        .ws
        .shared_chat_session_ids(&connection.lane.auth_user_id, &connection.lane.session_id);
    if let Some(service) = state.prompt_queue.as_ref() {
        let _ = service.cancel_pending_quota_resumes_for_chat_sessions(
            &connection.lane.auth_user_id,
            &connection.lane.session_id,
            &chat_session_ids,
        );
    }
    let db = state.auth.db().clone();
    let registry_for_db = state.runtime_registry.clone();
    let source_lane = connection.lane.clone();
    let workspace_root = connection.current_cwd.clone();
    let workspace_state_dir = state.workspace_state_dir.as_ref().clone();
    let history_config = connection.history_config;
    let archive_native =
        is_new_session || connection.active_agent_id != crate::runtimes::NATIVE_AGENT_ID;
    let reset = tokio::task::spawn_blocking(move || {
        finalize_native_session_before_reset(
            &db,
            registry_for_db.as_deref(),
            &source_lane,
            &workspace_root,
            archive_native,
        );
        reset_shared_state(
            &db,
            registry_for_db.as_deref(),
            &source_lane,
            &chat_session_ids,
            history_config,
            &workspace_root,
            &workspace_state_dir,
        )
    })
    .await;

    let SharedResetResult {
        next_lane,
        lane_generations,
        bootstrap,
        deleted_subagent_keys,
        cleared_sync_lanes,
    } = match reset {
        Ok(Ok(reset)) => reset,
        Ok(Err(error)) => {
            eprintln!("[ads-ws] shared clear_history failed: {error}");
            return send_json(
                socket,
                json!({ "type": "error", "message": "Failed to clear history" }),
            )
            .await;
        }
        Err(error) => {
            eprintln!("[ads-ws] shared clear_history worker failed: {error}");
            return send_json(
                socket,
                json!({ "type": "error", "message": "Failed to clear history" }),
            )
            .await;
        }
    };
    for (namespace, sync_keys) in &cleared_sync_lanes {
        state.ws.clear_lane_sync_seqs(namespace, sync_keys);
    }
    state.ws.observe_lane_sync_seq(
        &next_lane.namespace,
        &next_lane.history_key,
        bootstrap.latest_seq,
    );
    if !deleted_subagent_keys.is_empty() {
        state.ws.retire_subagent_lanes(&deleted_subagent_keys);
    }

    connection.lane = next_lane;
    state
        .ws
        .update_lane_generation(connection.connection_id, connection.lane.generation);
    let mut lane_generations_payload = Map::new();
    for (chat_session_id, generation) in &lane_generations {
        lane_generations_payload.insert(chat_session_id.clone(), json!(generation));
    }
    let reset_payload = json!({
        "type": "session_reset",
        "source": "clear_history",
        "sourceChatSessionId": connection.lane.chat_session_id,
        "scope": ClearHistoryScope::Shared.as_str(),
        "laneGeneration": connection.lane.generation,
        "laneGenerations": Value::Object(lane_generations_payload),
    });
    state.ws.broadcast_shared_reset(
        &connection.lane.auth_user_id,
        &connection.lane.session_id,
        connection.connection_id,
        &reset_payload,
        &lane_generations,
    );
    if !send_json(socket, reset_payload).await {
        return false;
    }
    if !send_bootstrap_frames(
        socket,
        state,
        &bootstrap,
        None,
        &connection.active_agent_id,
        &mut connection.bootstrap_guard,
    )
    .await
    {
        return false;
    }
    send_json(
        socket,
        json!({
            "type": "result",
            "ok": true,
            "output": "\u{5df2}\u{6e05}\u{7a7a}\u{5386}\u{53f2}\u{7f13}\u{5b58}\u{5e76}\u{91cd}\u{7f6e}\u{4f1a}\u{8bdd}",
            "kind": "clear_history"
        }),
    )
    .await
}

async fn reset_lane_and_reply(
    socket: &mut LaneSocket<'_>,
    connection: &mut ConnectionContext<'_>,
    is_new_session: bool,
) -> bool {
    let state = connection.state;
    let _barrier = Arc::clone(&state.ws).begin_reset_barrier(reset_barrier_key(
        &connection.lane.auth_user_id,
        &connection.lane.session_id,
        Some(&connection.lane.chat_session_id),
    ));
    let shared_gate = state.ws.lane_reset_lock(&reset_gate_key(
        &connection.lane.auth_user_id,
        &connection.lane.session_id,
    ));
    let _shared_guard = shared_gate.lock().await;
    let reset_lock = state
        .ws
        .lane_reset_lock(&connection.lane.logical_history_key);
    let _reset_guard = reset_lock.lock().await;
    refresh_lane_generation(connection).await;
    connection.active_agent_id = resolve_lane_active_agent_async(
        connection.state,
        &connection.lane.namespace,
        &connection.lane.logical_history_key,
    )
    .await;
    discard_active_acp_session_for_lane(
        state.runtime_registry.as_deref(),
        state.auth.db(),
        &connection.lane,
        &connection.current_cwd,
        &connection.active_agent_id,
        !is_new_session,
    )
    .await;
    let db = state.auth.db().clone();
    let registry_for_db = state.runtime_registry.clone();
    let current_lane = connection.lane.clone();
    let workspace_root = connection.current_cwd.clone();
    let workspace_state_dir = state.workspace_state_dir.as_ref().clone();
    let history_config = connection.history_config;
    let archive_native =
        is_new_session || connection.active_agent_id != crate::runtimes::NATIVE_AGENT_ID;
    let reset = tokio::task::spawn_blocking(move || {
        finalize_native_session_before_reset(
            &db,
            registry_for_db.as_deref(),
            &current_lane,
            &workspace_root,
            archive_native,
        );
        reset_lane_state(
            &db,
            registry_for_db.as_deref(),
            &current_lane,
            history_config,
            &workspace_root,
            &workspace_state_dir,
        )
    })
    .await;

    let LaneResetResult {
        next_lane,
        bootstrap,
        deleted_subagent_keys,
        cleared_sync_keys,
    } = match reset {
        Ok(Ok(reset)) => reset,
        Ok(Err(error)) => {
            eprintln!("[ads-ws] clear_history failed: {error}");
            return send_json(
                socket,
                json!({ "type": "error", "message": "Failed to clear history" }),
            )
            .await;
        }
        Err(error) => {
            eprintln!("[ads-ws] clear_history worker failed: {error}");
            return send_json(
                socket,
                json!({ "type": "error", "message": "Failed to clear history" }),
            )
            .await;
        }
    };
    state
        .ws
        .clear_lane_sync_seqs(&next_lane.namespace, &cleared_sync_keys);
    state.ws.observe_lane_sync_seq(
        &next_lane.namespace,
        &next_lane.history_key,
        bootstrap.latest_seq,
    );
    if !deleted_subagent_keys.is_empty() {
        state.ws.retire_subagent_lanes(&deleted_subagent_keys);
    }

    connection.lane = next_lane;
    state
        .ws
        .update_lane_generation(connection.connection_id, connection.lane.generation);
    let generation = connection.lane.generation;
    let reset_payload = json!({
        "type": "session_reset",
        "source": "clear_history",
        "sourceChatSessionId": connection.lane.chat_session_id,
        "scope": ClearHistoryScope::Lane.as_str(),
        "laneGeneration": generation,
    });
    state.ws.broadcast_lane_reset(
        &connection.lane,
        connection.connection_id,
        &reset_payload,
        generation,
    );
    if !send_json(socket, reset_payload).await {
        return false;
    }
    if !send_bootstrap_frames(
        socket,
        state,
        &bootstrap,
        None,
        &connection.active_agent_id,
        &mut connection.bootstrap_guard,
    )
    .await
    {
        return false;
    }
    send_json(
        socket,
        json!({
            "type": "result",
            "ok": true,
            "output": "\u{5df2}\u{6e05}\u{7a7a}\u{5386}\u{53f2}\u{7f13}\u{5b58}\u{5e76}\u{91cd}\u{7f6e}\u{4f1a}\u{8bdd}",
            "kind": "clear_history"
        }),
    )
    .await
}

async fn apply_lane_reset(
    socket: &mut LaneSocket<'_>,
    connection: &mut ConnectionContext<'_>,
    event: &ResetEvent,
) -> bool {
    let Some(generation) = event
        .lane_generations
        .get(&connection.lane.chat_session_id)
        .copied()
    else {
        return true;
    };
    connection.lane = connection.lane.with_generation(generation);
    connection
        .state
        .ws
        .update_lane_generation(connection.connection_id, connection.lane.generation);
    connection.active_agent_id = resolve_lane_active_agent_async(
        connection.state,
        &connection.lane.namespace,
        &connection.lane.logical_history_key,
    )
    .await;
    if !send_json(socket, event.payload.clone()).await {
        return false;
    }

    let db = connection.state.auth.db().clone();
    let registry_for_db = connection.state.runtime_registry.clone();
    let lane_for_db = connection.lane.clone();
    let workspace_root = connection.current_cwd.clone();
    let history_config = connection.history_config;
    let loaded = tokio::task::spawn_blocking(move || {
        ads_state::retry_on_busy("ws.lane_reset_bootstrap", || {
            let mut connection = db.connect()?;
            load_bootstrap_for_lane(
                &mut connection,
                registry_for_db.as_deref(),
                &lane_for_db,
                history_config,
                &workspace_root,
                None,
                BootstrapWorkspaceMode::PathOnly,
            )
        })
    })
    .await;
    let mut bootstrap = match loaded {
        Ok(Ok(bootstrap)) => bootstrap,
        Ok(Err(error)) => {
            eprintln!("[ads-ws] lane reset bootstrap failed: {error}");
            return send_json(
                socket,
                json!({ "type": "error", "message": "Failed to reload lane state" }),
            )
            .await;
        }
        Err(error) => {
            eprintln!("[ads-ws] lane reset worker failed: {error}");
            return send_json(
                socket,
                json!({ "type": "error", "message": "Failed to reload lane state" }),
            )
            .await;
        }
    };
    if event.payload.get("source").and_then(Value::as_str) == Some("task_resume") {
        let resumed_thread_id = event
            .payload
            .get("threadId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        decorate_resumed_bootstrap(&mut bootstrap, resumed_thread_id.as_deref());
    }
    send_bootstrap_frames(
        socket,
        connection.state,
        &bootstrap,
        None,
        &connection.active_agent_id,
        &mut connection.bootstrap_guard,
    )
    .await
}

fn lane_session_context(
    connection: &ConnectionContext<'_>,
) -> crate::session_resume::LaneSessionContext {
    crate::session_resume::LaneSessionContext {
        auth_user_id: connection.lane.auth_user_id.clone(),
        project_id: connection.lane.session_id.clone(),
        chat_session_id: connection.lane.chat_session_id.clone(),
        namespace: connection.lane.namespace.clone(),
        history_key: connection.lane.history_key.clone(),
        generation: connection.lane.generation,
        workspace_root: connection.current_cwd.clone(),
        active_agent_id: connection.active_agent_id.clone(),
    }
}

fn decorate_resumed_bootstrap(bootstrap: &mut Bootstrap, thread_id: Option<&str>) {
    bootstrap.authoritative = true;
    bootstrap.bootstrap_history = true;
    bootstrap.context_mode = "thread_resumed";
    bootstrap.thread_id = thread_id.map(str::to_string);
    let mut history_payload = bootstrap.history_payload.take().unwrap_or_else(|| {
        json!({
            "type": "history",
            "items": [],
            "laneGeneration": bootstrap.generation,
        })
    });
    if let Some(obj) = history_payload.as_object_mut() {
        obj.insert("authoritative".to_string(), json!(true));
        obj.insert("contextMode".to_string(), json!("thread_resumed"));
        if let Some(tid) = thread_id {
            obj.insert("threadId".to_string(), json!(tid));
        }
    }
    bootstrap.history_payload = Some(history_payload);
}

async fn discard_active_acp_session_for_lane(
    registry: Option<&crate::runtimes::RuntimeRegistry>,
    db: &StateDb,
    lane: &LaneBinding,
    workspace_root: &Path,
    active_agent_id: &str,
    clear_persisted_state: bool,
) {
    let Some(registry) = registry else {
        return;
    };
    let Some(runner) = registry.acp_runner_for_agent(active_agent_id) else {
        return;
    };
    let storage_key = ads_acp::build_acp_session_storage_key(
        &lane.history_key,
        &workspace_root.to_string_lossy(),
        runner.driver_id(),
        runner.account_id(),
        &lane.namespace,
    );
    runner.discard_session(&storage_key).await;
    if clear_persisted_state {
        let db = db.clone();
        let driver_id = runner.driver_id().to_string();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = ads_acp::clear_acp_session_state_and_usage(&db, &storage_key, &driver_id);
        })
        .await;
    }
}

fn finalize_native_session_before_reset(
    db: &StateDb,
    registry: Option<&crate::runtimes::RuntimeRegistry>,
    lane: &LaneBinding,
    workspace_root: &Path,
    archive_instead_of_delete: bool,
) {
    let Ok(mut conn) = db.connect() else {
        return;
    };
    let ctx = crate::session_resume::LaneSessionContext {
        auth_user_id: lane.auth_user_id.clone(),
        project_id: lane.session_id.clone(),
        chat_session_id: lane.chat_session_id.clone(),
        namespace: lane.namespace.clone(),
        history_key: lane.history_key.clone(),
        generation: lane.generation,
        workspace_root: workspace_root.to_path_buf(),
        active_agent_id: crate::runtimes::NATIVE_AGENT_ID.to_string(),
    };
    let transcript_id = crate::session_resume::resolve_active_native_transcript_id(&conn, &ctx);
    let now = ads_contract::time::now_unix_millis();
    if archive_instead_of_delete {
        crate::session_resume::backfill_legacy_native_sessions_for_user(
            &mut conn,
            &lane.auth_user_id,
            &lane.session_id,
            workspace_root,
        );
        let _ = ads_state::archive_native_session(&conn, &lane.auth_user_id, &transcript_id, now);
    } else {
        if let Some(registry) = registry {
            registry.cancel_native_background_compaction(&transcript_id);
        }
        let store = ads_state::NativeTranscriptStore::new(&conn, &[]);
        let _ = store.clear(&transcript_id, None);
        let _ = ads_state::delete_native_session(&conn, &lane.auth_user_id, &transcript_id);
        let _ = ads_state::clear_native_transcript_override(&conn, &lane.history_key);
        let native_wm_key =
            ads_state::build_native_handoff_watermark_key(&lane.history_key, &transcript_id);
        let _ = ads_state::clear_context_handoff_watermark(&conn, &native_wm_key);
        let _ = ads_state::clear_session_context_usage(&conn, "native", &transcript_id);
    }
}

async fn handle_session_list(
    socket: &mut LaneSocket<'_>,
    connection: &mut ConnectionContext<'_>,
    payload: Option<&Value>,
) -> bool {
    refresh_lane_generation(connection).await;
    connection.active_agent_id = resolve_lane_active_agent_async(
        connection.state,
        &connection.lane.namespace,
        &connection.lane.logical_history_key,
    )
    .await;
    let query: crate::session_resume::SessionListQuery = payload
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let db = connection.state.auth.db().clone();
    let registry = connection.state.runtime_registry.clone();
    let ctx = lane_session_context(connection);

    let result = tokio::task::spawn_blocking(move || {
        crate::session_resume::list_resumable_sessions_for_lane(
            &db,
            registry.as_deref(),
            &ctx,
            &query,
        )
    })
    .await;

    let response = match result {
        Ok(resp) => resp,
        Err(error) => crate::session_resume::SessionListResponse {
            items: Vec::new(),
            next_cursor: None,
            appended: false,
            hidden: crate::session_resume::ResumableSessionsHiddenDto::default(),
            degraded: Vec::new(),
            error: Some(format!("Failed to list sessions: {error}")),
        },
    };
    send_json(
        socket,
        json!({
            "type": "session_list_result",
            "items": response.items,
            "nextCursor": response.next_cursor,
            "appended": response.appended,
            "hidden": response.hidden,
            "degraded": response.degraded,
            "error": response.error,
        }),
    )
    .await
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoryPageQuery {
    #[serde(alias = "before_id")]
    before_id: Option<i64>,
    limit: Option<usize>,
    #[serde(alias = "request_id")]
    request_id: Option<String>,
}

async fn handle_history_page(
    socket: &mut LaneSocket<'_>,
    connection: &mut ConnectionContext<'_>,
    payload: Option<&Value>,
) -> bool {
    refresh_lane_generation(connection).await;
    let payload_request_id = payload
        .and_then(|value| value.get("requestId"))
        .and_then(Value::as_str)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let query: HistoryPageQuery = payload
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default();
    let request_id = query
        .request_id
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or(payload_request_id);
    let generation = connection.lane.generation;

    let Some(before_id) = query.before_id.filter(|value| *value > 0) else {
        return send_json(
            socket,
            json!({
                "type": "history_page_result",
                "requestId": request_id,
                "laneGeneration": generation,
                "items": [],
                "hasMore": false,
                "beforeId": Value::Null,
                "error": "beforeId must be a positive integer",
            }),
        )
        .await;
    };

    let limit = query
        .limit
        .unwrap_or(DEFAULT_HISTORY_PAGE_LIMIT)
        .clamp(1, MAX_HISTORY_PAGE_LIMIT);
    let db = connection.state.auth.db().clone();
    let namespace = connection.lane.namespace.clone();
    let history_key = connection.lane.history_key.clone();
    let history_config = connection.history_config;

    let loaded =
        tokio::task::spawn_blocking(move || -> Result<SanitizedHistoryPage, StateError> {
            ads_state::retry_on_busy("ws.history_page", || {
                let mut conn = db.connect()?;
                let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
                let history_store = HistoryStore::new(
                    &namespace,
                    history_config.max_entries_per_session,
                    history_config.max_text_length,
                );
                let page = load_sanitized_history_window(
                    &tx,
                    &history_store,
                    &history_key,
                    Some(before_id),
                    limit,
                )?;
                tx.commit()?;
                Ok(page)
            })
        })
        .await;

    match loaded {
        Ok(Ok(page)) => {
            send_json(
                socket,
                json!({
                    "type": "history_page_result",
                    "requestId": request_id,
                    "laneGeneration": generation,
                    "items": page.items,
                    "hasMore": page.has_more,
                    "beforeId": page.before_id,
                }),
            )
            .await
        }
        Ok(Err(error)) => {
            send_json(
                socket,
                json!({
                    "type": "history_page_result",
                    "requestId": request_id,
                    "laneGeneration": generation,
                    "items": [],
                    "hasMore": false,
                    "beforeId": Value::Null,
                    "error": format!("Failed to load history page: {error}"),
                }),
            )
            .await
        }
        Err(error) => {
            send_json(
                socket,
                json!({
                    "type": "history_page_result",
                    "requestId": request_id,
                    "laneGeneration": generation,
                    "items": [],
                    "hasMore": false,
                    "beforeId": Value::Null,
                    "error": format!("History page worker failed: {error}"),
                }),
            )
            .await
        }
    }
}

async fn handle_task_resume(
    socket: &mut LaneSocket<'_>,
    connection: &mut ConnectionContext<'_>,
    payload: Option<&Value>,
) -> bool {
    refresh_lane_generation(connection).await;
    connection.active_agent_id = resolve_lane_active_agent_async(
        connection.state,
        &connection.lane.namespace,
        &connection.lane.logical_history_key,
    )
    .await;
    let state = connection.state;
    let requested_session_id = payload
        .and_then(|p| {
            p.get("threadId")
                .or_else(|| p.get("thread_id"))
                .or_else(|| p.get("sessionId"))
                .or_else(|| p.get("session_id"))
                .or_else(|| p.get("thread"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);

    if bootstrap_in_flight(state, Some(&connection.lane)) {
        return send_json(
            socket,
            json!({
                "type": "error",
                "message": "当前对话正在生成，结束后才能恢复其它会话",
                "errorInfo": {
                    "code": "resume_busy",
                    "retryable": true,
                    "needsReset": false,
                },
            }),
        )
        .await;
    }

    let _barrier = Arc::clone(&state.ws).begin_reset_barrier(reset_barrier_key(
        &connection.lane.auth_user_id,
        &connection.lane.session_id,
        Some(&connection.lane.chat_session_id),
    ));
    let shared_gate = state.ws.lane_reset_lock(&reset_gate_key(
        &connection.lane.auth_user_id,
        &connection.lane.session_id,
    ));
    let _shared_guard = shared_gate.lock().await;
    let reset_lock = state
        .ws
        .lane_reset_lock(&connection.lane.logical_history_key);
    let _reset_guard = reset_lock.lock().await;

    // Re-read the authoritative lane generation and active agent under the reset
    // locks so a concurrent peer-tab reset + turn start cannot be missed on a stale
    // generation.
    refresh_lane_generation(connection).await;
    connection.active_agent_id = resolve_lane_active_agent_async(
        connection.state,
        &connection.lane.namespace,
        &connection.lane.logical_history_key,
    )
    .await;

    if bootstrap_in_flight(state, Some(&connection.lane)) {
        return send_json(
            socket,
            json!({
                "type": "error",
                "message": "当前对话正在生成，结束后才能恢复其它会话",
                "errorInfo": {
                    "code": "resume_busy",
                    "retryable": true,
                    "needsReset": false,
                },
            }),
        )
        .await;
    }

    let db = state.auth.db().clone();
    let registry_for_prepare = state.runtime_registry.clone();
    let ctx = lane_session_context(connection);
    let history_config = connection.history_config;
    let prepared_res = tokio::task::spawn_blocking(move || {
        crate::session_resume::prepare_session_resume(
            &db,
            registry_for_prepare.as_deref(),
            &ctx,
            requested_session_id.as_deref(),
            history_config.max_entries_per_session,
            history_config.max_text_length,
        )
    })
    .await;

    let prepared = match prepared_res {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(message)) => {
            return send_json(
                socket,
                json!({
                    "type": "error",
                    "message": message,
                    "errorInfo": {
                        "code": "resume_failed",
                        "retryable": false,
                        "needsReset": false,
                    },
                }),
            )
            .await;
        }
        Err(error) => {
            return send_json(
                socket,
                json!({
                    "type": "error",
                    "message": format!("恢复会话失败：{error}"),
                    "errorInfo": {
                        "code": "resume_failed",
                        "retryable": true,
                        "needsReset": false,
                    },
                }),
            )
            .await;
        }
    };

    supersede_prompt_queue_lane(connection);
    finish_delta_stream(connection);

    if let (Some(old_key), Some(registry)) = (
        prepared.old_acp_storage_key.as_deref(),
        state.runtime_registry.as_deref(),
    ) {
        if let Some(runner) = registry.acp_runner_for_agent(&prepared.agent_id) {
            runner.discard_session(old_key).await;
        }
    }

    let db = state.auth.db().clone();
    let registry_for_db = state.runtime_registry.clone();
    let current_lane = connection.lane.clone();
    let workspace_root = connection.current_cwd.clone();
    let workspace_state_dir = state.workspace_state_dir.as_ref().clone();
    let target_session_id = prepared.target_session_id.clone();
    let target_title = prepared.target_title.clone();
    let backfill_entries = prepared.backfill_entries;
    let context_usage = prepared.context_usage;
    let agent_id = prepared.agent_id.clone();
    let acp_driver_id = prepared.acp_driver_id;
    let acp_account_id = prepared.acp_account_id;

    let applied = tokio::task::spawn_blocking(move || -> Result<LaneResetResult, StateError> {
        finalize_native_session_before_reset(&db, None, &current_lane, &workspace_root, true);
        let LaneResetResult {
            next_lane,
            deleted_subagent_keys,
            cleared_sync_keys,
            ..
        } = reset_lane_state(
            &db,
            registry_for_db.as_deref(),
            &current_lane,
            history_config,
            &workspace_root,
            &workspace_state_dir,
        )?;

        let mut db_conn = db.connect()?;
        let history_store = HistoryStore::new(
            &next_lane.namespace,
            history_config.max_entries_per_session,
            history_config.max_text_length,
        );
        if !backfill_entries.is_empty() {
            history_store.replace_entries(&db_conn, &next_lane.history_key, &backfill_entries)?;
        }
        let resumed_tip_id = history_store
            .latest_entry_id(&db_conn, &next_lane.history_key)?
            .unwrap_or(0);
        let watermark_now = ads_contract::time::now_unix_millis();
        let resumed_context_used = context_usage.as_ref().and_then(|u| u.used);
        let resumed_context_size = context_usage.as_ref().and_then(|u| u.size);
        let resumed_context_model = context_usage.as_ref().and_then(|u| u.model.clone());

        if let Some(driver_id) = acp_driver_id.as_deref() {
            let new_storage_key = ads_acp::build_acp_session_storage_key(
                &next_lane.history_key,
                &workspace_root.to_string_lossy(),
                driver_id,
                acp_account_id.as_deref(),
                &next_lane.namespace,
            );
            if let Some(runner) = registry_for_db
                .as_deref()
                .and_then(|reg| reg.acp_runner_for_agent(&agent_id))
            {
                runner.bind_session_id(&new_storage_key, &target_session_id)?;
            } else {
                ads_acp::save_acp_session_id(&db, &new_storage_key, &target_session_id)?;
            }
            ads_state::save_context_handoff_watermark(
                &db_conn,
                &new_storage_key,
                &ads_state::ContextHandoffWatermark {
                    session_id: target_session_id.clone(),
                    last_seen_history_id: resumed_tip_id,
                    last_context_used: resumed_context_used,
                    last_context_size: resumed_context_size,
                    last_model: resumed_context_model.clone(),
                    updated_at: watermark_now,
                },
            )?;
            if resumed_context_used.is_some() || resumed_context_size.is_some() {
                let _ = ads_state::save_session_context_usage(
                    &db_conn,
                    driver_id,
                    &target_session_id,
                    &ads_state::SessionContextUsageSnapshot {
                        used: resumed_context_used,
                        size: resumed_context_size,
                        model: resumed_context_model.clone(),
                        updated_at: watermark_now,
                    },
                );
            }
        } else if agent_id == crate::runtimes::NATIVE_AGENT_ID {
            ads_state::save_native_transcript_override(
                &db_conn,
                &next_lane.history_key,
                &target_session_id,
                watermark_now,
            )?;
            let native_wm_key = ads_state::build_native_handoff_watermark_key(
                &next_lane.history_key,
                &target_session_id,
            );
            ads_state::save_context_handoff_watermark(
                &db_conn,
                &native_wm_key,
                &ads_state::ContextHandoffWatermark {
                    session_id: target_session_id.clone(),
                    last_seen_history_id: resumed_tip_id,
                    last_context_used: resumed_context_used,
                    last_context_size: resumed_context_size,
                    last_model: resumed_context_model.clone(),
                    updated_at: watermark_now,
                },
            )?;
            if resumed_context_used.is_some() || resumed_context_size.is_some() {
                let _ = ads_state::save_session_context_usage(
                    &db_conn,
                    "native",
                    &target_session_id,
                    &ads_state::SessionContextUsageSnapshot {
                        used: resumed_context_used,
                        size: resumed_context_size,
                        model: resumed_context_model,
                        updated_at: watermark_now,
                    },
                );
            }
        }

        let mut bootstrap = load_bootstrap_for_lane(
            &mut db_conn,
            registry_for_db.as_deref(),
            &next_lane,
            history_config,
            &workspace_root,
            None,
            BootstrapWorkspaceMode::PathOnly,
        )?;
        decorate_resumed_bootstrap(&mut bootstrap, Some(&target_session_id));
        Ok(LaneResetResult {
            next_lane,
            bootstrap,
            deleted_subagent_keys,
            cleared_sync_keys,
        })
    })
    .await;

    let LaneResetResult {
        next_lane,
        bootstrap,
        deleted_subagent_keys,
        cleared_sync_keys,
    } = match applied {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => {
            eprintln!("[ads-ws] task_resume failed: {error}");
            return send_json(
                socket,
                json!({
                    "type": "error",
                    "message": format!("恢复会话失败：{error}"),
                    "errorInfo": { "code": "resume_failed", "retryable": true, "needsReset": false },
                }),
            )
            .await;
        }
        Err(error) => {
            eprintln!("[ads-ws] task_resume worker failed: {error}");
            return send_json(
                socket,
                json!({
                    "type": "error",
                    "message": format!("恢复会话失败：{error}"),
                    "errorInfo": { "code": "resume_failed", "retryable": true, "needsReset": false },
                }),
            )
            .await;
        }
    };
    state
        .ws
        .clear_lane_sync_seqs(&next_lane.namespace, &cleared_sync_keys);
    state.ws.observe_lane_sync_seq(
        &next_lane.namespace,
        &next_lane.history_key,
        bootstrap.latest_seq,
    );

    if !deleted_subagent_keys.is_empty() {
        state.ws.retire_subagent_lanes(&deleted_subagent_keys);
    }

    connection.lane = next_lane;
    state
        .ws
        .update_lane_generation(connection.connection_id, connection.lane.generation);
    let generation = connection.lane.generation;
    let reset_payload = json!({
        "type": "session_reset",
        "source": "task_resume",
        "sourceChatSessionId": connection.lane.chat_session_id,
        "scope": ClearHistoryScope::Lane.as_str(),
        "laneGeneration": generation,
        "threadId": prepared.target_session_id,
        "title": target_title,
    });
    state.ws.broadcast_lane_reset(
        &connection.lane,
        connection.connection_id,
        &reset_payload,
        generation,
    );
    if !send_json(socket, reset_payload).await {
        return false;
    }
    send_bootstrap_frames(
        socket,
        state,
        &bootstrap,
        None,
        &connection.active_agent_id,
        &mut connection.bootstrap_guard,
    )
    .await
}

struct SharedResetResult {
    next_lane: LaneBinding,
    lane_generations: HashMap<String, i64>,
    bootstrap: Bootstrap,
    deleted_subagent_keys: Vec<String>,
    cleared_sync_lanes: Vec<(&'static str, Vec<String>)>,
}

struct LaneResetResult {
    next_lane: LaneBinding,
    bootstrap: Bootstrap,
    deleted_subagent_keys: Vec<String>,
    cleared_sync_keys: Vec<String>,
}

fn reset_shared_state(
    db: &StateDb,
    registry: Option<&crate::runtimes::RuntimeRegistry>,
    source_lane: &LaneBinding,
    chat_session_ids: &[String],
    history_config: HistoryConfig,
    workspace_root: &Path,
    workspace_state_dir: &Path,
) -> Result<SharedResetResult, StateError> {
    let mut connection = db.connect()?;
    let now = ads_contract::time::now_unix_millis();
    let mut lane_generations = HashMap::new();
    let mut deleted_subagent_keys = Vec::new();
    let mut cleared_sync_lanes = Vec::new();
    for chat_session_id in chat_session_ids {
        let logical_history_key = format!(
            "{}::{}::{}",
            source_lane.auth_user_id, source_lane.session_id, chat_session_id
        );
        let namespace = resolve_namespace(chat_session_id);
        let current_generation =
            get_lane_generation(&mut connection, namespace, &logical_history_key, now)?;
        let next_generation =
            bump_lane_generation(&mut connection, namespace, &logical_history_key, now)?;
        let history_store = HistoryStore::new(
            namespace,
            history_config.max_entries_per_session,
            history_config.max_text_length,
        );
        history_store.clear_logical_lane(&connection, &logical_history_key)?;
        let sync_keys = lane_history_keys(&logical_history_key, current_generation);
        SyncEventStore::default().clear_lanes(&mut connection, namespace, &sync_keys)?;
        let _ = ads_state::clear_context_handoff_watermarks_matching(&mut connection, |key| {
            sync_keys.iter().any(|lane_key| {
                key.starts_with(&format!("{lane_key}::"))
                    || key.starts_with(&format!("native::{lane_key}::"))
            })
        });
        ads_runtime::cleanup_lane_handoff_snapshots(workspace_state_dir, &sync_keys);
        cleared_sync_lanes.push((namespace, sync_keys));
        let deleted = delete_subagent_sessions_for_parent(
            &connection,
            &source_lane.auth_user_id,
            &source_lane.session_id,
            &logical_history_key,
        )?;
        deleted_subagent_keys.extend(deleted);
        lane_generations.insert(chat_session_id.clone(), next_generation);
    }

    let source_generation = lane_generations
        .get(&source_lane.chat_session_id)
        .copied()
        .ok_or_else(|| {
            StateError::InvalidInput("Shared reset did not include the source lane".to_string())
        })?;
    let next_lane = source_lane.with_generation(source_generation);
    let bootstrap = load_bootstrap_for_lane(
        &mut connection,
        registry,
        &next_lane,
        history_config,
        workspace_root,
        None,
        BootstrapWorkspaceMode::PathOnly,
    )?;
    Ok(SharedResetResult {
        next_lane,
        lane_generations,
        bootstrap,
        deleted_subagent_keys,
        cleared_sync_lanes,
    })
}

fn reset_lane_state(
    db: &StateDb,
    registry: Option<&crate::runtimes::RuntimeRegistry>,
    lane: &LaneBinding,
    history_config: HistoryConfig,
    workspace_root: &Path,
    workspace_state_dir: &Path,
) -> Result<LaneResetResult, StateError> {
    let mut connection = db.connect()?;
    let now = ads_contract::time::now_unix_millis();
    let current_generation = get_lane_generation(
        &mut connection,
        &lane.namespace,
        &lane.logical_history_key,
        now,
    )?;
    let next_generation = bump_lane_generation(
        &mut connection,
        &lane.namespace,
        &lane.logical_history_key,
        now,
    )?;

    let history_store = HistoryStore::new(
        &lane.namespace,
        history_config.max_entries_per_session,
        history_config.max_text_length,
    );
    history_store.clear_logical_lane(&connection, &lane.logical_history_key)?;
    let sync_keys = lane_history_keys(&lane.logical_history_key, current_generation);
    SyncEventStore::default().clear_lanes(&mut connection, &lane.namespace, &sync_keys)?;
    let _ = ads_state::clear_context_handoff_watermarks_matching(&mut connection, |key| {
        sync_keys.iter().any(|lane_key| {
            key.starts_with(&format!("{lane_key}::"))
                || key.starts_with(&format!("native::{lane_key}::"))
        })
    });
    ads_runtime::cleanup_lane_handoff_snapshots(workspace_state_dir, &sync_keys);
    let deleted_subagent_keys = delete_subagent_sessions_for_parent(
        &connection,
        &lane.auth_user_id,
        &lane.session_id,
        &lane.logical_history_key,
    )?;

    let next_lane = LaneBinding::new(
        lane.auth_user_id.clone(),
        lane.session_id.clone(),
        lane.chat_session_id.clone(),
        lane.logical_history_key.clone(),
        next_generation,
    );
    let bootstrap = load_bootstrap_for_lane(
        &mut connection,
        registry,
        &next_lane,
        history_config,
        workspace_root,
        None,
        BootstrapWorkspaceMode::PathOnly,
    )?;
    Ok(LaneResetResult {
        next_lane,
        bootstrap,
        deleted_subagent_keys,
        cleared_sync_keys: sync_keys,
    })
}

async fn wait_for_overflow(overflow_rx: &mut tokio::sync::watch::Receiver<bool>) {
    loop {
        if *overflow_rx.borrow() {
            return;
        }
        if overflow_rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn send_socket_message(
    socket: &mut WebSocket,
    message: Message,
    overflow_rx: Option<&mut tokio::sync::watch::Receiver<bool>>,
) -> bool {
    let Some(overflow_rx) = overflow_rx else {
        return socket.send(message).await.is_ok();
    };
    if *overflow_rx.borrow() {
        return false;
    }
    tokio::select! {
        biased;
        () = wait_for_overflow(overflow_rx) => false,
        result = socket.send(message) => result.is_ok(),
    }
}

async fn send_json(socket: &mut LaneSocket<'_>, mut frame: Value) -> bool {
    socket.tag_outbound(&mut frame);
    send_socket_message(
        socket.socket,
        Message::Text(frame.to_string().into()),
        socket.overflow_rx.as_mut(),
    )
    .await
}

async fn close_raw_socket(socket: &mut WebSocket, code: u16, reason: &str) {
    let _ = tokio::time::timeout(
        OVERFLOW_CLOSE_TIMEOUT,
        socket.send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.to_string().into(),
        }))),
    )
    .await;
}

async fn close_socket(socket: &mut LaneSocket<'_>, code: u16, reason: &str) {
    close_raw_socket(socket.socket, code, reason).await;
}

fn parse_protocols(headers: &HeaderMap) -> Vec<String> {
    headers
        .get("sec-websocket-protocol")
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_protocol_token(protocols: &[String], token_name: &str) -> Option<String> {
    let dot_prefix = format!("{token_name}.");
    let colon_prefix = format!("{token_name}:");
    for (index, entry) in protocols.iter().enumerate() {
        if let Some(value) = entry.strip_prefix(&dot_prefix) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
        if let Some(value) = entry.strip_prefix(&colon_prefix) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
        if entry == token_name {
            if let Some(next) = protocols.get(index + 1) {
                let next = next.trim();
                if !next.is_empty() {
                    return Some(next.to_string());
                }
            }
        }
    }
    None
}

fn resolve_session_id(protocols: &[String], workspace_root: &Path) -> String {
    let requested = parse_protocol_token(protocols, "ads-session").unwrap_or_default();
    if requested.is_empty() {
        return random_hex(4);
    }
    if requested == "default" {
        return ads_state::derive_project_session_id(&workspace_root.to_string_lossy());
    }
    requested
}

fn resolve_chat_session_id(protocols: &[String]) -> String {
    let requested = parse_protocol_token(protocols, "ads-chat").unwrap_or_default();
    let normalized = normalize_chat_session_id(&requested);
    if normalized.is_empty() {
        DEFAULT_CHAT_SESSION_ID.to_string()
    } else {
        normalized
    }
}

fn normalize_chat_session_id(value: &str) -> String {
    match value.trim() {
        "acopilot" | "advisor" | "planner" => ACOPILOT_CHAT_SESSION_ID.to_string(),
        other => other.to_string(),
    }
}

fn resolve_namespace(chat_session_id: &str) -> &'static str {
    let normalized = normalize_chat_session_id(chat_session_id);
    if normalized == ACOPILOT_CHAT_SESSION_ID {
        ACOPILOT_NAMESPACE
    } else if is_subagent_chat_session_id(&normalized) {
        SUBAGENT_NAMESPACE
    } else {
        ACTIONS_NAMESPACE
    }
}

fn history_key_for_generation(logical_history_key: &str, generation: i64) -> String {
    if generation > 1 {
        format!("{logical_history_key}:generation:{generation}")
    } else {
        logical_history_key.to_string()
    }
}

fn random_hex(bytes: usize) -> String {
    use rand::RngCore;
    let mut buffer = vec![0_u8; bytes];
    rand::rngs::OsRng.fill_bytes(&mut buffer);
    hex::encode(buffer)
}

fn parse_resume(query: &str, chat_session_id: &str, scoped_only: bool) -> Option<(i64, i64)> {
    let mut after_seq = None;
    let mut generation = None;
    let mut scoped_after_seq = None;
    let mut scoped_generation = None;
    let after_seq_key = format!("afterSeq.{chat_session_id}");
    let generation_key = format!("laneGeneration.{chat_session_id}");
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if key == after_seq_key {
            scoped_after_seq = parse_non_negative_int(&value);
        } else if key == generation_key {
            scoped_generation = parse_non_negative_int(&value);
        } else if key == "afterSeq" {
            after_seq = parse_non_negative_int(&value);
        } else if key == "laneGeneration" {
            generation = parse_non_negative_int(&value);
        }
    }
    let after_seq = scoped_after_seq.or(if scoped_only { None } else { after_seq })?;
    let generation = scoped_generation.or(if scoped_only { None } else { generation })?;
    (generation >= 1).then_some((after_seq, generation))
}

fn parse_non_negative_int(value: &str) -> Option<i64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse::<i64>().ok()
}

fn effective_model_for_lane(
    connection: &rusqlite::Connection,
    registry: Option<&crate::runtimes::RuntimeRegistry>,
    _lane_namespace: &str,
    logical_history_key: &str,
) -> (Option<String>, Option<String>) {
    if let Some(registry) = registry {
        return registry.resolve_default_model_for_lane(connection, logical_history_key);
    }
    (None, None)
}

fn workspace_state(workspace_root: &Path) -> Value {
    let modified = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(workspace_root)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| {
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(strip_git_status_prefix)
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let branch = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(workspace_root)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_default();
    json!({
        "path": workspace_root.to_string_lossy(),
        "modified": modified,
        "branch": branch,
    })
}

fn strip_git_status_prefix(line: &str) -> String {
    let trimmed = line.trim();
    let bytes = trimmed.as_bytes();
    let mut index = 0;
    while index < bytes.len()
        && index < 2
        && (bytes[index].is_ascii_uppercase() || bytes[index] == b'?')
    {
        index += 1;
    }
    if index > 0 && bytes.get(index).is_some_and(u8::is_ascii_whitespace) {
        trimmed[index..].trim().to_string()
    } else {
        trimmed.to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct WireHistoryEntry {
    id: i64,
    role: String,
    text: String,
    ts: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SanitizedHistoryPage {
    items: Vec<WireHistoryEntry>,
    has_more: bool,
    before_id: Option<i64>,
}

fn build_subagent_history_bootstrap_payload(entries: &[HistoryEntry], generation: i64) -> Value {
    json!({
        "type": "history",
        "items": entries,
        "laneGeneration": generation,
    })
}

fn build_windowed_history_bootstrap_payload(page: &SanitizedHistoryPage, generation: i64) -> Value {
    json!({
        "type": "history",
        "items": page.items,
        "laneGeneration": generation,
        "hasMore": page.has_more,
        "beforeId": page.before_id,
    })
}

fn is_user_turn_boundary(entry: &WireHistoryEntry) -> bool {
    entry.role == "user"
        && ads_state::parse_prompt_execution_metadata(entry.kind.as_deref())
            .origin
            .as_deref()
            != Some("system")
}

fn sanitize_single_history_entry(entry: HistoryEntry) -> Option<HistoryEntry> {
    let kind = normalized_kind(&entry);
    if kind == "thought"
        || kind == "plan"
        || kind == "reasoning"
        || kind == "commentary"
        || kind == "assistant_commentary"
        || kind.starts_with("plan:")
        || kind.starts_with("reasoning:")
        || kind.starts_with("commentary:")
        || kind.starts_with("assistant_commentary:")
        || entry.role == "thought"
        || entry.role == "reasoning"
        || entry.role == "commentary"
    {
        return None;
    }
    let text = strip_command_history_output(&entry.text, entry.kind.as_deref());
    let text = if entry.role == "ai" {
        strip_leading_translation(&text)
    } else {
        text
    };
    Some(HistoryEntry { text, ..entry })
}

fn load_sanitized_history_window(
    connection: &rusqlite::Connection,
    history_store: &HistoryStore,
    session_id: &str,
    before_id: Option<i64>,
    limit: usize,
) -> Result<SanitizedHistoryPage, StateError> {
    if limit == 0 {
        return Ok(SanitizedHistoryPage::default());
    }
    let latest_cd_id = history_store.latest_cd_entry_id(connection, session_id)?;
    let mut cursor = before_id;
    let mut raw_has_more = true;
    let mut skipping_trailing_status = before_id.is_none();
    let mut collected_desc: Vec<WireHistoryEntry> = Vec::new();
    let mut has_older_visible = false;

    while raw_has_more {
        let target_satisfied = collected_desc.len() >= limit
            && (collected_desc.last().is_some_and(is_user_turn_boundary)
                || collected_desc.len() >= limit.saturating_add(MAX_TURN_ALIGNMENT_LOOKBACK));
        let batch_size = if target_satisfied {
            16
        } else if collected_desc.len() < limit {
            (limit - collected_desc.len()).saturating_mul(2).max(16)
        } else {
            MAX_TURN_ALIGNMENT_LOOKBACK.max(16)
        };
        let window = history_store.get_window(connection, session_id, cursor, batch_size)?;
        raw_has_more = window.has_more;
        if window.entries.is_empty() {
            break;
        }
        cursor = window.oldest_id;

        for IndexedHistoryEntry { id, entry } in window.entries.into_iter().rev() {
            if skipping_trailing_status {
                if entry.text.trim().is_empty()
                    || (entry.role == "status"
                        && entry.kind.as_deref() == Some("status")
                        && !is_replayable_builtin_status(&entry))
                {
                    continue;
                }
                skipping_trailing_status = false;
            }
            if entry.role == "user" && is_cd_command(&entry.text) && Some(id) != latest_cd_id {
                continue;
            }
            let Some(sanitized) = sanitize_single_history_entry(entry) else {
                continue;
            };
            let wire = WireHistoryEntry {
                id,
                role: sanitized.role,
                text: sanitized.text,
                ts: sanitized.ts,
                kind: sanitized.kind,
            };
            let satisfied = collected_desc.len() >= limit
                && (collected_desc.last().is_some_and(is_user_turn_boundary)
                    || collected_desc.len() >= limit.saturating_add(MAX_TURN_ALIGNMENT_LOOKBACK));
            if satisfied {
                has_older_visible = true;
                raw_has_more = false;
                break;
            }
            collected_desc.push(wire);
        }
    }

    collected_desc.reverse();
    let next_before_id = if has_older_visible {
        collected_desc.first().map(|item| item.id)
    } else {
        None
    };
    Ok(SanitizedHistoryPage {
        items: collected_desc,
        has_more: has_older_visible,
        before_id: next_before_id,
    })
}

#[cfg(test)]
fn history_bootstrap_entries(entries: &[HistoryEntry]) -> Vec<HistoryEntry> {
    let trimmed = trim_trailing_fresh_status_notices(entries);
    let mut sanitized = trimmed
        .into_iter()
        .filter_map(sanitize_single_history_entry)
        .collect::<Vec<_>>();

    let last_cd = sanitized
        .iter()
        .rposition(|entry| entry.role == "user" && is_cd_command(&entry.text));
    if let Some(last_cd) = last_cd {
        sanitized = sanitized
            .into_iter()
            .enumerate()
            .filter(|(index, entry)| {
                *index == last_cd || !(entry.role == "user" && is_cd_command(&entry.text))
            })
            .map(|(_, entry)| entry)
            .collect();
    }
    sanitized
}

#[cfg(test)]
fn trim_trailing_fresh_status_notices(entries: &[HistoryEntry]) -> Vec<HistoryEntry> {
    let mut end = entries.len();
    while end > 0 {
        let entry = &entries[end - 1];
        if entry.text.trim().is_empty() {
            end -= 1;
            continue;
        }
        if entry.role == "status"
            && entry.kind.as_deref() == Some("status")
            && !is_replayable_builtin_status(entry)
        {
            end -= 1;
            continue;
        }
        break;
    }
    entries[..end].to_vec()
}

fn is_replayable_builtin_status(entry: &HistoryEntry) -> bool {
    let text = entry.text.trim();
    text.starts_with("当前工作目录:") || text.starts_with("已切换到:")
}

fn normalized_kind(entry: &HistoryEntry) -> String {
    entry.kind.as_deref().unwrap_or("").trim().to_lowercase()
}

fn strip_command_history_output(text: &str, kind: Option<&str>) -> String {
    if kind.unwrap_or("").trim().to_lowercase() != "execute" {
        return text.to_string();
    }
    text.split(['\r', '\n']).next().unwrap_or("").to_string()
}

fn strip_leading_translation(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let lines = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect::<Vec<_>>();
    let mut index = 0;
    while index < lines.len() && lines[index].trim().is_empty() {
        index += 1;
    }
    if index >= lines.len() || !is_translation_header(lines[index]) {
        return text.to_string();
    }
    index += 1;
    while index < lines.len() && lines[index].trim().is_empty() {
        index += 1;
    }
    lines[index..].join(newline)
}

fn is_translation_header(line: &str) -> bool {
    let trimmed = line.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    for header in ["idiomatic english", "english translation"] {
        if let Some(rest) = lower.strip_prefix(header) {
            let rest = rest.trim_start();
            if rest.starts_with(':') || rest.starts_with('：') {
                return true;
            }
        }
    }
    false
}

fn is_cd_command(text: &str) -> bool {
    let trimmed = text.trim();
    if !trimmed
        .get(..3)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("/cd"))
    {
        return false;
    }
    match trimmed.as_bytes().get(3) {
        None => true,
        Some(byte) => !(byte.is_ascii_alphanumeric() || *byte == b'_'),
    }
}

#[cfg(test)]
fn collect_completed_client_message_ids(entries: &[HistoryEntry]) -> Vec<String> {
    let mut completed = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut current = String::new();
    for entry in entries {
        if entry.role == "user" {
            current = ads_state::history_client_message_id(entry.kind.as_deref());
            continue;
        }
        if current.is_empty() {
            continue;
        }
        if (entry.role == "ai"
            && !ads_state::is_intermediate_assistant_history_kind(entry.kind.as_deref()))
            || (entry.role == "status" && entry.kind.as_deref() == Some("error"))
        {
            if seen.insert(current.clone()) {
                completed.push(current.clone());
            }
            current.clear();
        }
    }
    completed
}

pub(crate) fn frame_sync_event_for_namespace(namespace: &str, event: &SyncEventRow) -> Value {
    let projected = if namespace == SUBAGENT_NAMESPACE {
        event.payload.clone()
    } else {
        project_command_frame(event.payload.clone())
    };
    let mut frame = match projected {
        Value::Object(map) => map,
        _ => {
            let mut map = Map::new();
            map.insert("type".to_string(), json!(event.event_type));
            map
        }
    };
    if !frame.contains_key("ts") && event.ts > 0 {
        frame.insert("ts".to_string(), json!(event.ts));
    }
    frame.insert("seq".to_string(), json!(event.seq));
    Value::Object(frame)
}

#[allow(dead_code)]
fn frame_sync_event(event: &SyncEventRow) -> Value {
    frame_sync_event_for_namespace(ACOPILOT_NAMESPACE, event)
}

const FRAME_FIELDS: [&str; 18] = [
    "type",
    "ts",
    "seq",
    "eventId",
    "event_id",
    "snapshotSeq",
    "revision",
    "active",
    "afterSeq",
    "bootstrap",
    "runId",
    "kind",
    "ok",
    "clientMessageId",
    "client_message_id",
    "sessionId",
    "chatSessionId",
    "laneGeneration",
];

const COMMAND_FIELDS: [&str; 10] = [
    "id",
    "identity",
    "command",
    "status",
    "exit_code",
    "revision",
    "startOffset",
    "endOffset",
    "outputStartOffset",
    "outputEndOffset",
];

fn project_command_frame(payload: Value) -> Value {
    let Some(frame) = payload.as_object() else {
        return payload;
    };
    match frame.get("type").and_then(Value::as_str) {
        Some("command" | "command_snapshot") => {
            let mut projected = pick_fields(frame, &FRAME_FIELDS);
            if let Some(command) = frame.get("command").and_then(Value::as_object) {
                projected.insert(
                    "command".to_string(),
                    Value::Object(pick_fields(command, &COMMAND_FIELDS)),
                );
            }
            Value::Object(projected)
        }
        Some("result") if frame.get("kind").and_then(Value::as_str) == Some("execute") => {
            let mut projected = pick_fields(frame, &FRAME_FIELDS);
            let command = match frame.get("command") {
                Some(Value::String(value)) => Some(value.clone()),
                Some(Value::Object(value)) => value
                    .get("command")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                _ => None,
            };
            if let Some(command) = command.filter(|value| !value.is_empty()) {
                projected.insert("command".to_string(), Value::String(command));
            }
            Value::Object(projected)
        }
        Some("history") => {
            let mut projected = frame.clone();
            if let Some(items) = projected.get_mut("items").and_then(Value::as_array_mut) {
                for item in items {
                    let Some(entry) = item.as_object_mut() else {
                        continue;
                    };
                    if entry.get("kind").and_then(Value::as_str) != Some("execute") {
                        continue;
                    }
                    let Some(text) = entry.get("text").and_then(Value::as_str) else {
                        continue;
                    };
                    let first_line = text
                        .split(['\r', '\n'])
                        .next()
                        .unwrap_or_default()
                        .to_string();
                    entry.insert("text".to_string(), Value::String(first_line));
                }
            }
            Value::Object(projected)
        }
        _ => payload,
    }
}

fn pick_fields(source: &Map<String, Value>, fields: &[&str]) -> Map<String, Value> {
    let mut result = Map::new();
    for field in fields {
        if let Some(value) = source.get(*field) {
            result.insert((*field).to_string(), value.clone());
        }
    }
    result
}

fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn normalize_env_number(raw: Option<&str>, fallback: f64, minimum: f64) -> f64 {
    let parsed = match raw {
        None => fallback,
        Some(raw) if raw.trim().is_empty() => 0.0,
        Some(raw) => raw
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
            .unwrap_or(fallback),
    };
    parsed.max(minimum)
}

fn normalize_env_integer(raw: Option<&str>, fallback: f64, minimum: f64) -> f64 {
    normalize_env_number(raw, fallback, minimum).floor()
}

#[cfg(test)]
mod tests {
    use ads_state::logical_history_key;
    use axum::http::HeaderValue;
    use tempfile::tempdir;

    use super::*;

    fn test_state() -> (StateDb, tempfile::TempDir) {
        let directory = tempdir().expect("temp dir");
        let db = StateDb::open(directory.path().join("state.db")).expect("state db");
        (db, directory)
    }

    fn protocol_headers(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            "sec-websocket-protocol",
            HeaderValue::from_str(value).expect("valid protocol header"),
        );
        headers
    }

    #[test]
    fn normalizes_websocket_environment_like_node() {
        assert_eq!(normalize_env_number(None, 30_000.0, 0.0), 30_000.0);
        assert_eq!(normalize_env_number(Some("-1"), 30_000.0, 0.0), 0.0);
        assert_eq!(normalize_env_number(Some(""), 30_000.0, 0.0), 0.0);
        assert_eq!(normalize_env_number(Some("12.5"), 30_000.0, 0.0), 12.5);
        assert_eq!(
            normalize_env_number(Some("not-a-number"), 30_000.0, 0.0),
            30_000.0
        );
        assert_eq!(normalize_env_integer(Some("2.9"), 32.0, 1.0), 2.0);
        assert_eq!(normalize_env_integer(Some("0"), 32.0, 1.0), 1.0);
        assert_eq!(
            normalize_env_integer(None, 16_777_216.0, 1024.0),
            16_777_216.0
        );
    }

    #[test]
    fn workspace_cache_is_scoped_and_released_with_connections() {
        let hub = WebSocketHub::new(WebSocketConfig::default());
        let register = |auth_user_id: &str, session_id: &str, chat_session_id: &str, cwd: &str| {
            let (sender, _receiver) = tokio::sync::mpsc::channel(8);
            let (overflow_notify, _) = tokio::sync::watch::channel(false);
            hub.register_connection(ConnectionRegistration {
                physical_id: uuid::Uuid::new_v4().to_string(),
                auth_user_id: auth_user_id.to_string(),
                session_id: session_id.to_string(),
                chat_session_id: chat_session_id.to_string(),
                logical_history_key: logical_history_key(auth_user_id, session_id, chat_session_id),
                workspace_root: None,
                workspace_cwd: PathBuf::from(cwd),
                generation: 1,
                sender,
                lane_index: 0,
                overflow_notify,
            })
        };

        let first = register("user-1", "session-1", "main", "/workspace/main");
        assert_eq!(
            hub.cached_workspace("user-1", "session-1"),
            Some(PathBuf::from("/workspace/main"))
        );
        let second = register("user-1", "session-1", "acopilot", "/workspace/shared");
        assert_eq!(
            hub.cached_workspace("user-1", "session-1"),
            Some(PathBuf::from("/workspace/shared"))
        );
        assert_eq!(hub.cached_workspace("user-2", "session-1"), None);

        drop(first);
        assert_eq!(
            hub.cached_workspace("user-1", "session-1"),
            Some(PathBuf::from("/workspace/shared"))
        );
        drop(second);
        assert_eq!(hub.cached_workspace("user-1", "session-1"), None);
        assert_eq!(
            hub.saved_workspace("user-1", "session-1"),
            Some(PathBuf::from("/workspace/shared"))
        );
        assert_eq!(hub.saved_workspace("user-2", "session-1"), None);
    }

    #[test]
    fn restores_cross_process_thread_storage_cwd() {
        let (db, _directory) = test_state();
        let lane = LaneBinding::new(
            "user-1".to_string(),
            "session-1".to_string(),
            "acopilot".to_string(),
            logical_history_key("user-1", "session-1", "acopilot"),
            1,
        );
        let user_hash = hex::encode(Sha256::digest(
            format!("{}:thread-storage-salt", derive_web_user_id(&lane)).as_bytes(),
        ));
        let connection = db.connect().expect("connection");
        connection
            .execute(
                "INSERT INTO kv_state (namespace, key, value, updated_at)
                 VALUES ('thread_storage', 'salt', 'thread-storage-salt', 1)",
                [],
            )
            .expect("salt");
        connection
            .execute(
                "INSERT INTO thread_state (namespace, user_hash, thread_id, cwd, updated_at)
                 VALUES (?1, ?2, 'thread-1', '/saved/project', 2)",
                rusqlite::params![resolve_namespace(&lane.chat_session_id), user_hash],
            )
            .expect("thread state");
        assert_eq!(
            saved_thread_workspace(&db, &lane).as_deref(),
            Some("/saved/project")
        );
    }

    #[test]
    fn truncated_replay_falls_back_to_a_history_snapshot() {
        let (db, _directory) = test_state();
        let mut connection = db.connect().expect("connection");
        let lane = LaneBinding::new("user-1", "project-1", "main", "user-1::project-1::main", 1);
        HistoryStore::new(
            &lane.namespace,
            DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
            DEFAULT_HISTORY_MAX_TEXT_LENGTH,
        )
        .add(
            &connection,
            &lane.history_key,
            HistoryEntry {
                role: "ai".to_string(),
                text: "snapshot".to_string(),
                ts: 1,
                kind: None,
            },
        )
        .expect("history");
        SyncEventStore::default()
            .append(
                &mut connection,
                AppendSyncEvent {
                    namespace: &lane.namespace,
                    lane_key: &lane.history_key,
                    event_type: "message",
                    event_id: Some("event-1"),
                    revision: None,
                    payload: &json!({"type":"message","text":"old"}),
                    ts: Some(1),
                    run_id: None,
                },
            )
            .expect("event");
        connection
            .execute(
                "INSERT INTO sync_lane_state (namespace, lane_key, trimmed_through_seq)
                 VALUES (?1, ?2, 2)",
                rusqlite::params![lane.namespace, lane.history_key],
            )
            .expect("watermark");

        let bootstrap = load_bootstrap_for_lane(
            &mut connection,
            None,
            &lane,
            HistoryConfig {
                max_entries_per_session: DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
                max_text_length: DEFAULT_HISTORY_MAX_TEXT_LENGTH,
                bootstrap_limit: DEFAULT_HISTORY_BOOTSTRAP_LIMIT,
            },
            Path::new("/tmp"),
            Some((1, 1)),
            BootstrapWorkspaceMode::FullGit,
        )
        .expect("bootstrap");
        assert_eq!(bootstrap.history_mode, "snapshot");
        assert!(bootstrap.history_payload.is_some());
        assert!(bootstrap.replay.is_empty());
    }

    #[test]
    fn broadcasts_task_terminal_to_matching_and_unscoped_workspaces() {
        let hub = WebSocketHub::new(WebSocketConfig::default());
        let (matching_tx, mut matching_rx) = tokio::sync::mpsc::channel(8);
        let (other_tx, mut other_rx) = tokio::sync::mpsc::channel(8);
        let (unscoped_tx, mut unscoped_rx) = tokio::sync::mpsc::channel(8);
        for (lane_index, (physical_id, workspace_root, sender)) in [
            (
                "physical-matching",
                Some("/work/a".to_string()),
                matching_tx,
            ),
            ("physical-other", Some("/work/b".to_string()), other_tx),
            ("physical-unscoped", None, unscoped_tx),
        ]
        .into_iter()
        .enumerate()
        {
            let (overflow_notify, _) = tokio::sync::watch::channel(false);
            std::mem::forget(hub.register_connection(ConnectionRegistration {
                physical_id: physical_id.to_string(),
                auth_user_id: "user-1".to_string(),
                session_id: "project-1".to_string(),
                chat_session_id: "main".to_string(),
                logical_history_key: "user-1::project-1::main".to_string(),
                workspace_root,
                workspace_cwd: PathBuf::from("/workspace"),
                generation: 1,
                sender,
                lane_index,
                overflow_notify,
            }));
        }

        let event = json!({ "taskId": "task-1", "workspaceRoot": "/work/a" });
        assert_eq!(hub.broadcast_task_terminal(&event), 2);
        assert!(matches!(
            matching_rx.try_recv().expect("matching frame"),
            (_, ControlEvent::Frame(frame)) if frame["type"] == "task_terminal" && frame["event"] == event
        ));
        assert!(matches!(
            unscoped_rx.try_recv().expect("unscoped frame"),
            (_, ControlEvent::Frame(frame)) if frame["event"]["taskId"] == "task-1"
        ));
        assert!(other_rx.try_recv().is_err());
    }

    #[test]
    fn disconnects_slow_clients_when_the_bounded_queue_is_full() {
        let hub = WebSocketHub::new(WebSocketConfig {
            outbound_queue_capacity: 1,
            ..WebSocketConfig::default()
        });
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let (overflow_notify, overflow_receiver) = tokio::sync::watch::channel(false);
        std::mem::forget(hub.register_connection(ConnectionRegistration {
            physical_id: "physical-slow".to_string(),
            auth_user_id: "user-1".to_string(),
            session_id: "project-1".to_string(),
            chat_session_id: "main".to_string(),
            logical_history_key: "user-1::project-1::main".to_string(),
            workspace_root: None,
            workspace_cwd: PathBuf::from("/workspace"),
            generation: 1,
            lane_index: 0,
            sender,
            overflow_notify,
        }));

        let payload = json!({ "type": "delta", "seq": 1 });
        assert_eq!(
            hub.broadcast_lane_frame(
                "user-1",
                "project-1",
                "main",
                "user-1::project-1::main",
                1,
                &payload,
            ),
            1
        );
        assert_eq!(
            hub.broadcast_lane_frame(
                "user-1",
                "project-1",
                "main",
                "user-1::project-1::main",
                1,
                &payload,
            ),
            0
        );
        assert_eq!(
            hub.broadcast_lane_frame(
                "user-1",
                "project-1",
                "main",
                "user-1::project-1::main",
                1,
                &payload,
            ),
            0
        );
        assert_eq!(receiver.len(), 1);
        assert!(*overflow_receiver.borrow());
        assert_eq!(hub.metrics().snapshot().outbound_queue_overflows, 2);
        assert_eq!(hub.metrics().snapshot().slow_client_disconnects, 1);
    }

    #[test]
    fn parses_and_normalizes_protocol_tokens() {
        let protocols = parse_protocols(&protocol_headers(
            "ads-v1, ads-session.test-session, ads-chat.acopilot",
        ));
        assert_eq!(
            parse_protocol_token(&protocols, "ads-session").as_deref(),
            Some("test-session")
        );
        assert_eq!(
            resolve_chat_session_id(&protocols),
            ACOPILOT_CHAT_SESSION_ID
        );

        let colon = parse_protocols(&protocol_headers("ads-chat:advisor"));
        assert_eq!(resolve_chat_session_id(&colon), ACOPILOT_CHAT_SESSION_ID);

        let adjacent = parse_protocols(&protocol_headers("ads-session, next-token"));
        assert_eq!(
            parse_protocol_token(&adjacent, "ads-session").as_deref(),
            Some("next-token")
        );
    }

    #[test]
    fn resolves_the_default_session_from_the_workspace_root() {
        let root = Path::new("/tmp/example-workspace");
        let protocols = parse_protocols(&protocol_headers("ads-session.default"));
        assert_eq!(
            resolve_session_id(&protocols, root),
            ads_state::derive_project_session_id("/tmp/example-workspace")
        );

        let randomized = resolve_session_id(&[], root);
        assert_eq!(randomized.len(), 8);
        assert!(randomized.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }

    #[test]
    fn parses_scoped_and_unscoped_resume_cursors() {
        assert_eq!(
            parse_resume(
                "afterSeq.main=12&laneGeneration.main=4&afterSeq=1&laneGeneration=2",
                "main",
                false
            ),
            Some((12, 4))
        );
        assert_eq!(
            parse_resume("afterSeq=7&laneGeneration=3", "acopilot", false),
            Some((7, 3))
        );
        assert_eq!(
            parse_resume(
                "afterSeq.acopilot=0&laneGeneration.acopilot=1",
                "acopilot",
                false
            ),
            Some((0, 1))
        );
        assert_eq!(parse_resume("afterSeq=7", "main", false), None);
        assert_eq!(
            parse_resume("afterSeq=-1&laneGeneration=1", "main", false),
            None
        );
        assert_eq!(
            parse_resume("afterSeq=7&laneGeneration=0", "main", false),
            None
        );
    }

    #[test]
    fn projects_command_frames_like_the_typescript_server() {
        let projected = project_command_frame(json!({
            "type": "command",
            "ts": 5,
            "seq": 9,
            "command": {
                "id": "cmd-1",
                "command": "ls",
                "status": "running",
                "unknown": "dropped"
            },
            "unknown": "dropped"
        }));
        assert_eq!(
            projected,
            json!({
                "type": "command",
                "ts": 5,
                "seq": 9,
                "command": {
                    "id": "cmd-1",
                    "command": "ls",
                    "status": "running"
                }
            })
        );

        let result = project_command_frame(json!({
            "type": "result",
            "kind": "execute",
            "ok": true,
            "command": { "command": "ls -la", "status": "completed" }
        }));
        assert_eq!(result["command"], json!("ls -la"));
        assert_eq!(result["ok"], json!(true));
    }

    #[test]
    fn truncates_execute_history_to_the_first_line() {
        let projected = project_command_frame(json!({
            "type": "history",
            "items": [
                { "kind": "execute", "text": "first line\r\nsecond line" },
                { "kind": "message", "text": "kept\nas is" }
            ]
        }));
        assert_eq!(projected["items"][0]["text"], json!("first line"));
        assert_eq!(projected["items"][1]["text"], json!("kept\nas is"));
    }

    #[test]
    fn frames_sync_events_with_sequence_and_timestamp() {
        let event = SyncEventRow {
            seq: 11,
            namespace: ACTIONS_NAMESPACE.to_string(),
            lane_key: "user::session::main".to_string(),
            event_type: "delta".to_string(),
            event_id: None,
            revision: 1,
            payload: json!({ "type": "delta", "delta": "chunk" }),
            ts: 1_700_000_000_000,
            run_id: None,
        };
        assert_eq!(
            frame_sync_event(&event),
            json!({
                "type": "delta",
                "delta": "chunk",
                "ts": 1_700_000_000_000_i64,
                "seq": 11
            })
        );
    }

    #[test]
    fn strips_porcelain_status_prefixes() {
        assert_eq!(strip_git_status_prefix("?? rust-server/"), "rust-server/");
        assert_eq!(strip_git_status_prefix(" M src/lib.rs"), "src/lib.rs");
        assert_eq!(strip_git_status_prefix("MM Cargo.toml"), "Cargo.toml");
        assert_eq!(strip_git_status_prefix("plain"), "plain");
    }

    #[test]
    fn sanitizes_history_bootstrap_entries_like_the_typescript_server() {
        let entries = vec![
            HistoryEntry {
                role: "user".to_string(),
                text: "hello".to_string(),
                ts: 1,
                kind: Some("client_message_id:cm-1".to_string()),
            },
            HistoryEntry {
                role: "ai".to_string(),
                text: "English translation: hi\n\nworld".to_string(),
                ts: 2,
                kind: None,
            },
            HistoryEntry {
                role: "ai".to_string(),
                text: "$ ls\noutput".to_string(),
                ts: 3,
                kind: Some("execute".to_string()),
            },
            HistoryEntry {
                role: "thought".to_string(),
                text: "hidden".to_string(),
                ts: 4,
                kind: None,
            },
            HistoryEntry {
                role: "ai".to_string(),
                text: "plan detail".to_string(),
                ts: 5,
                kind: Some("plan:step".to_string()),
            },
            HistoryEntry {
                role: "ai".to_string(),
                text: "hidden commentary".to_string(),
                ts: 51,
                kind: Some("commentary".to_string()),
            },
            HistoryEntry {
                role: "reasoning".to_string(),
                text: "hidden reasoning role".to_string(),
                ts: 52,
                kind: None,
            },
            HistoryEntry {
                role: "ai".to_string(),
                text: "hidden commentary step".to_string(),
                ts: 53,
                kind: Some("commentary:step".to_string()),
            },
            HistoryEntry {
                role: "user".to_string(),
                text: "/cd /tmp".to_string(),
                ts: 6,
                kind: None,
            },
            HistoryEntry {
                role: "user".to_string(),
                text: "/cd /var".to_string(),
                ts: 7,
                kind: None,
            },
            HistoryEntry {
                role: "status".to_string(),
                text: "working".to_string(),
                ts: 8,
                kind: Some("status".to_string()),
            },
        ];

        let sanitized = history_bootstrap_entries(&entries);
        assert_eq!(
            sanitized
                .iter()
                .map(|entry| (entry.role.as_str(), entry.text.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("user", "hello"),
                ("ai", "world"),
                ("ai", "$ ls"),
                ("user", "/cd /var"),
            ]
        );
    }

    #[test]
    fn collects_completed_client_message_ids_in_order() {
        let entries = vec![
            HistoryEntry {
                role: "user".to_string(),
                text: "one".to_string(),
                ts: 1,
                kind: Some("client_message_id:cm-1;prompt_meta=x".to_string()),
            },
            HistoryEntry {
                role: "ai".to_string(),
                text: "answer".to_string(),
                ts: 2,
                kind: None,
            },
            HistoryEntry {
                role: "user".to_string(),
                text: "two".to_string(),
                ts: 3,
                kind: Some("client_message_id:cm-2".to_string()),
            },
            HistoryEntry {
                role: "status".to_string(),
                text: "failed".to_string(),
                ts: 4,
                kind: Some("error".to_string()),
            },
        ];
        assert_eq!(
            collect_completed_client_message_ids(&entries),
            vec!["cm-1".to_string(), "cm-2".to_string()]
        );
    }

    #[test]
    fn keeps_replayable_status_notices_at_the_trailing_edge() {
        let entries = vec![
            HistoryEntry {
                role: "user".to_string(),
                text: "hello".to_string(),
                ts: 1,
                kind: None,
            },
            HistoryEntry {
                role: "status".to_string(),
                text: "当前工作目录: /tmp".to_string(),
                ts: 2,
                kind: Some("status".to_string()),
            },
        ];
        assert_eq!(trim_trailing_fresh_status_notices(&entries).len(), 2);
    }

    #[test]
    fn resolves_clear_history_scope_like_the_typescript_server() {
        assert_eq!(
            resolve_clear_history_scope("main", None),
            ClearHistoryScope::Lane
        );
        assert_eq!(
            resolve_clear_history_scope("main", Some(&json!({ "scope": " lane " }))),
            ClearHistoryScope::Lane
        );
        assert_eq!(
            resolve_clear_history_scope("main", Some(&json!({ "scope": "shared" }))),
            ClearHistoryScope::Shared
        );
        assert_eq!(
            resolve_clear_history_scope("main", Some(&json!({ "scope": "PROJECT" }))),
            ClearHistoryScope::Shared
        );
        assert_eq!(
            resolve_clear_history_scope("main", Some(&json!({ "scope": "unknown" }))),
            ClearHistoryScope::Lane
        );
        assert_eq!(
            resolve_clear_history_scope("acopilot", Some(&json!({ "scope": "shared" }))),
            ClearHistoryScope::Lane
        );
        assert_eq!(
            resolve_clear_history_scope("planner", Some(&json!({ "scope": "project" }))),
            ClearHistoryScope::Lane
        );
    }

    #[test]
    fn resolves_switch_targets_like_the_typescript_server() {
        let explicit = json!({
            "type": "switch_chat_session",
            "payload": { "chatSessionId": "  planner  " }
        });
        assert_eq!(
            resolve_switch_target(explicit.as_object().unwrap()),
            "acopilot"
        );

        let numeric = json!({
            "type": "switch_chat_session",
            "payload": { "chatSessionId": 42 }
        });
        assert_eq!(resolve_switch_target(numeric.as_object().unwrap()), "42");

        let object = json!({
            "type": "switch_chat_session",
            "payload": { "chatSessionId": { "ignored": true } }
        });
        assert_eq!(
            resolve_switch_target(object.as_object().unwrap()),
            "[object Object]"
        );

        let missing = json!({ "type": "switch_chat_session", "payload": {} });
        let generated = resolve_switch_target(missing.as_object().unwrap());
        assert!(uuid::Uuid::parse_str(&generated).is_ok());
    }

    #[test]
    fn tracks_seen_non_acopilot_chat_sessions_for_shared_resets() {
        let hub = WebSocketHub::new(WebSocketConfig::default());
        let (sender, _receiver) = tokio::sync::mpsc::channel(8);
        let (overflow_notify, _) = tokio::sync::watch::channel(false);
        let registration = |chat_session_id: &str| ConnectionRegistration {
            physical_id: format!("physical-{chat_session_id}"),
            auth_user_id: "user-1".to_string(),
            session_id: "project-1".to_string(),
            chat_session_id: chat_session_id.to_string(),
            logical_history_key: format!("user-1::project-1::{chat_session_id}"),
            workspace_root: None,
            workspace_cwd: PathBuf::from("/workspace"),
            generation: 1,
            sender: sender.clone(),
            lane_index: 0,
            overflow_notify: overflow_notify.clone(),
        };

        let main = hub.register_connection(registration("main"));
        let custom = hub.register_connection(registration("custom"));
        let advisor = hub.register_connection(registration("acopilot"));
        assert_eq!(
            hub.shared_chat_session_ids("user-1", "project-1"),
            vec!["main".to_string(), "custom".to_string()]
        );
        drop(custom);
        drop(advisor);
        drop(main);
        assert_eq!(
            hub.shared_chat_session_ids("user-1", "project-1"),
            vec!["main".to_string(), "custom".to_string()]
        );
    }

    #[test]
    fn enforces_max_clients_and_releases_slots() {
        let hub = WebSocketHub::new(WebSocketConfig {
            max_clients: 1,
            ..WebSocketConfig::default()
        });
        let guard = hub.try_acquire().expect("first client");
        assert!(hub.try_acquire().is_none());
        drop(guard);
        assert!(hub.try_acquire().is_some());
    }

    #[tokio::test]
    async fn reset_barrier_blocks_waiter_until_every_reset_finishes() {
        let hub = Arc::new(WebSocketHub::new(WebSocketConfig::default()));
        let key = reset_barrier_key("user-1", "session-1", Some("main"));
        let first = Arc::clone(&hub).begin_reset_barrier(key.clone());
        let second = Arc::clone(&hub).begin_reset_barrier(key);

        let waiting_hub = Arc::clone(&hub);
        let waiter = tokio::spawn(async move {
            waiting_hub
                .wait_for_reset_barriers("user-1", "session-1", "main")
                .await;
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());

        drop(first);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());

        drop(second);
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("barrier released")
            .expect("waiter joined");
    }

    #[tokio::test]
    async fn shared_reset_barrier_also_blocks_lane_waits_and_other_lanes() {
        let hub = Arc::new(WebSocketHub::new(WebSocketConfig::default()));
        let guard =
            Arc::clone(&hub).begin_reset_barrier(reset_barrier_key("user-1", "session-1", None));
        let waiting_hub = Arc::clone(&hub);
        let waiter = tokio::spawn(async move {
            waiting_hub
                .wait_for_reset_barriers("user-1", "session-1", "other")
                .await;
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());
        drop(guard);
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("barrier released")
            .expect("waiter joined");
    }

    #[test]
    fn derives_web_user_ids_like_the_typescript_server() {
        let lane = |generation| {
            LaneBinding::new(
                "user-1",
                "session-1",
                "main",
                "user-1::session-1::main",
                generation,
            )
        };
        assert_eq!(derive_web_user_id(&lane(1)), 318_554_378_648_853);
        assert_eq!(derive_web_user_id(&lane(2)), 381_911_671_915_757);
        assert_eq!(derive_web_user_id(&lane(3)), 213_577_774_969_931);
    }

    #[test]
    fn derives_prompt_history_status_from_the_last_terminal_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = StateDb::open(dir.path().join("state.db")).expect("state db");
        let connection = db.connect().expect("connection");
        let store = HistoryStore::new(ACTIONS_NAMESPACE, 200, 64 * 1024);
        let mk = |role: &str, kind: Option<&str>, ts: i64| HistoryEntry {
            role: role.to_string(),
            text: format!("entry-{ts}"),
            ts,
            kind: kind.map(str::to_string),
        };

        store
            .replace_entries(
                &connection,
                "lane-running",
                &[mk("user", Some("client_message_id:cm-1"), 1)],
            )
            .expect("replace running");
        assert_eq!(
            store
                .prompt_status(&connection, "lane-running", "cm-1")
                .expect("status")
                .map(PromptHistoryStatus::as_str),
            Some("running")
        );

        store
            .replace_entries(
                &connection,
                "lane-failed",
                &[
                    mk("user", Some("client_message_id:cm-1"), 1),
                    mk("ai", None, 2),
                    mk("status", Some("error"), 3),
                ],
            )
            .expect("replace failed");
        assert_eq!(
            store
                .prompt_status(&connection, "lane-failed", "cm-1")
                .expect("status")
                .map(PromptHistoryStatus::as_str),
            Some("failed")
        );

        store
            .replace_entries(
                &connection,
                "lane-completed",
                &[
                    mk("user", Some("client_message_id:cm-1"), 1),
                    mk("status", Some("error"), 2),
                    mk("ai", None, 3),
                ],
            )
            .expect("replace completed");
        assert_eq!(
            store
                .prompt_status(&connection, "lane-completed", "cm-1")
                .expect("status")
                .map(PromptHistoryStatus::as_str),
            Some("completed")
        );

        let phase_kind =
            ads_state::build_assistant_phase_history_kind("cm-1", "cm-1-assistant-1", false);
        let terminal_kind =
            ads_state::build_assistant_phase_history_kind("cm-1", "cm-1-assistant-2", true);
        store
            .replace_entries(
                &connection,
                "lane-phase",
                &[
                    mk("user", Some("client_message_id:cm-1"), 1),
                    mk("ai", Some(phase_kind.as_str()), 2),
                ],
            )
            .expect("replace phase");
        assert_eq!(
            store
                .prompt_status(&connection, "lane-phase", "cm-1")
                .expect("status")
                .map(PromptHistoryStatus::as_str),
            Some("running")
        );

        store
            .add(
                &connection,
                "lane-phase",
                mk("ai", Some(terminal_kind.as_str()), 3),
            )
            .expect("add terminal");
        assert_eq!(
            store
                .prompt_status(&connection, "lane-phase", "cm-1")
                .expect("status")
                .map(PromptHistoryStatus::as_str),
            Some("completed")
        );

        store
            .replace_entries(&connection, "lane-missing", &[mk("user", None, 1)])
            .expect("replace missing");
        assert_eq!(
            store
                .prompt_status(&connection, "lane-missing", "cm-1")
                .expect("status"),
            None
        );
    }

    #[test]
    fn parses_multiplexed_chat_sessions_in_protocol_order() {
        let protocols = vec![
            "ads-v1".to_string(),
            "ads-session.main".to_string(),
            "ads-chat.main".to_string(),
            "ads-chat.acopilot".to_string(),
        ];
        assert_eq!(
            parse_ws_chat_sessions(&protocols),
            vec!["main".to_string(), "acopilot".to_string()]
        );
        assert_eq!(
            multiplexed_chat_sessions(&protocols),
            Some(vec!["main".to_string(), "acopilot".to_string()])
        );
    }

    #[test]
    fn rejects_protocol_sets_without_exactly_one_actions_and_one_acopilot_lane() {
        assert_eq!(
            multiplexed_chat_sessions(&["ads-chat.acopilot".to_string()]),
            None
        );
        assert_eq!(
            multiplexed_chat_sessions(&["ads-chat.main".to_string(), "ads-chat.other".to_string()]),
            None
        );
        assert_eq!(
            multiplexed_chat_sessions(&[
                "ads-chat.acopilot".to_string(),
                "ads-chat.advisor".to_string()
            ]),
            None
        );
    }

    #[test]
    fn routes_frames_by_scoped_chat_session() {
        assert_eq!(
            frame_chat_session_id(&json!({"type": "delta", "chat_session_id": "main"})),
            "main"
        );
        assert_eq!(
            frame_chat_session_id(&json!({"type": "delta", "chatSessionId": "acopilot"})),
            "acopilot"
        );
        assert_eq!(
            frame_chat_session_id(&json!({"type": "prompt", "payload": {"chatSessionId": "work"}})),
            "work"
        );
        assert_eq!(frame_chat_session_id(&json!({"type": "ping"})), "");
        assert_eq!(
            frame_chat_session_id(
                &json!({"type": "delta", "chat_session_id": null, "chatSessionId": "main"})
            ),
            "main"
        );
    }

    #[test]
    fn ignores_unscoped_resume_cursors_for_multiplexed_lanes() {
        assert_eq!(
            parse_resume("afterSeq=7&laneGeneration=3", "main", true),
            None
        );
        assert_eq!(
            parse_resume(
                "afterSeq.main=7&laneGeneration.main=3&afterSeq=1&laneGeneration=2",
                "main",
                true
            ),
            Some((7, 3))
        );
    }

    fn make_registration(auth_user_id: &str) -> ConnectionRegistration {
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let (overflow_notify, _) = tokio::sync::watch::channel(false);
        ConnectionRegistration {
            physical_id: format!("phys-{auth_user_id}"),
            auth_user_id: auth_user_id.to_string(),
            session_id: "sess-1".to_string(),
            chat_session_id: "acopilot".to_string(),
            logical_history_key: format!("{auth_user_id}::sess-1::acopilot"),
            workspace_root: Some("/tmp/ads".to_string()),
            workspace_cwd: PathBuf::from("/tmp/ads"),
            generation: 1,
            sender: tx,
            lane_index: 0,
            overflow_notify,
        }
    }

    #[test]
    fn tracks_open_web_clients_per_user() {
        let hub = WebSocketHub::new(WebSocketConfig::default());
        assert!(!hub.has_open_web_client("user-1"));
        assert!(!hub.has_open_web_client("   "));

        // Other users' browser sockets do not count as user-1's web client.
        let _other_user = hub.register_connection(make_registration("user-2"));
        assert!(!hub.has_open_web_client("user-1"));
        assert!(hub.has_open_web_client("user-2"));

        {
            let _web_client = hub.register_connection(make_registration("user-1"));
            assert!(hub.has_open_web_client("user-1"));
        }
        // Guard drop simulates disconnect.
        assert!(!hub.has_open_web_client("user-1"));
    }

    #[tokio::test]
    async fn emit_prompt_event_dispatches_and_suppresses_web_push_correctly() {
        use crate::web_push::{
            WebPushConfig, WebPushFuture, WebPushHttpRequest, WebPushService, WebPushTransport,
        };
        use ads_auth::{AuthConfig, AuthService};
        use ads_state::{
            PromptQueueEntry, PromptQueueStatus, StateDb, StoredWebPushSubscription, WorkspaceDb,
        };
        use base64::Engine;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use ring::agreement::{self, EphemeralPrivateKey};
        use ring::rand::{SecureRandom, SystemRandom};
        use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
        use std::collections::HashSet;
        use tempfile::tempdir;

        struct RecordingTransport {
            sent: std::sync::Mutex<Vec<WebPushHttpRequest>>,
        }
        impl WebPushTransport for RecordingTransport {
            fn send<'a>(&'a self, request: WebPushHttpRequest) -> WebPushFuture<'a> {
                self.sent.lock().expect("sent lock").push(request);
                Box::pin(async move { Ok(201) })
            }
        }

        let rng = SystemRandom::new();
        let pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).expect("pkcs8");
        let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .expect("kp");
        let der = pkcs8.as_ref();
        let priv_pos = der
            .windows(2)
            .position(|w| w == [0x04u8, 0x20])
            .expect("priv marker")
            + 2;
        let config = WebPushConfig {
            public_key: Some(URL_SAFE_NO_PAD.encode(kp.public_key().as_ref())),
            private_key: Some(URL_SAFE_NO_PAD.encode(&der[priv_pos..priv_pos + 32])),
            subject: Some("mailto:ops@example.com".to_string()),
        };
        let ua = EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).expect("ua");
        let ua_pub = ua.compute_public_key().expect("ua pub");
        let mut auth_secret = [0u8; 16];
        rng.fill(&mut auth_secret).expect("auth");

        let dir = tempdir().expect("tempdir");
        let db = StateDb::open(dir.path().join("state.db")).expect("state db");
        let workspace_db =
            Arc::new(WorkspaceDb::open(dir.path().join("workspaces.db")).expect("ws db"));
        let auth = Arc::new(AuthService::new(
            db.clone(),
            AuthConfig {
                session_ttl_seconds: 3_600,
                session_pepper: "pepper".to_string(),
                sliding_sessions: false,
                login_max_attempts: 5,
                login_base_lockout: std::time::Duration::from_secs(1),
                ..AuthConfig::default()
            },
        ));
        let transport = Arc::new(RecordingTransport {
            sent: std::sync::Mutex::new(Vec::new()),
        });
        let web_push = Arc::new(WebPushService::with_transport(
            db.clone(),
            config,
            Arc::clone(&transport) as Arc<dyn WebPushTransport>,
        ));
        web_push
            .save_subscription(
                "user-1",
                &StoredWebPushSubscription {
                    endpoint: "https://web.push.apple.com/device-1".to_string(),
                    p256dh: URL_SAFE_NO_PAD.encode(ua_pub.as_ref()),
                    auth: URL_SAFE_NO_PAD.encode(auth_secret),
                },
            )
            .expect("save sub");

        let ws = Arc::new(WebSocketHub::new(WebSocketConfig::default()));
        let login_semaphore = Arc::new(tokio::sync::Semaphore::new(auth.login_max_concurrency()));
        let state = AppState {
            auth,
            login_semaphore,
            cookie_secure: crate::CookieSecureMode::Never,
            trusted_proxies: Arc::new(crate::TrustedProxies::default()),
            allowed_dirs: Arc::new(vec![dir.path().to_path_buf()]),
            allowed_origins: Arc::new(HashSet::new()),
            client_dir: None,
            workspace_db,
            default_workspace_root: Arc::new(dir.path().to_path_buf()),
            workspace_state_dir: Arc::new(dir.path().to_path_buf()),
            ws: Arc::clone(&ws),
            prompt_queue: None,
            schedule_compiler: None,
            scheduler: None,
            pull_request_manager: Arc::new(crate::routes::pull_requests::PullRequestManager::new(
                Arc::new(crate::routes::pull_requests::DefaultGhRunner),
            )),
            issue_manager: Arc::new(crate::routes::issues::IssueManager::new(Arc::new(
                crate::routes::pull_requests::DefaultGhRunner,
            ))),
            web_push,
            runtime_registry: None,
            credential_store: None,
            started_at: std::time::Instant::now(),
        };

        let make_entry = |channel: Option<&str>| {
            let mut payload = serde_json::Map::new();
            payload.insert("text".to_string(), json!("hi"));
            if let Some(channel) = channel {
                payload.insert("channel".to_string(), json!(channel));
            }
            PromptQueueEntry {
                id: 1,
                client_message_id: "cm-1".to_string(),
                auth_user_id: "user-1".to_string(),
                user_id: 1,
                session_id: "sess-1".to_string(),
                chat_session_id: "acopilot".to_string(),
                history_key: "user-1::sess-1::acopilot".to_string(),
                logical_history_key: "user-1::sess-1::acopilot".to_string(),
                lane_namespace: ads_state::WEB_ACOPILOT_NAMESPACE.to_string(),
                lane_generation: 1,
                workspace_root: "/home/andy/repos/ads".to_string(),
                payload,
                payload_hash: "hash-1".to_string(),
                status: PromptQueueStatus::Running,
                position: 0,
                attempts: 1,
                last_error: None,
                created_at: 1,
                updated_at: 1,
                started_at: Some(1),
                completed_at: None,
                not_before_ms: None,
            }
        };

        // 1. No open web client -> "result" and "error" each dispatch one push notification.
        emit_prompt_event(
            &state,
            &make_entry(None),
            json!({ "type": "result", "text": "done" }),
        );
        emit_prompt_event(
            &state,
            &make_entry(Some("web")),
            json!({ "type": "error", "message": "boom" }),
        );
        // Non-terminal event ("delta") and non-web channel ("other") must NOT dispatch.
        emit_prompt_event(
            &state,
            &make_entry(None),
            json!({ "type": "delta", "delta": "x" }),
        );
        emit_prompt_event(
            &state,
            &make_entry(Some("other")),
            json!({ "type": "result", "text": "non-web" }),
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(transport.sent.lock().expect("sent").len(), 2);

        // 2. Open web client suppresses push dispatch.
        let _browser = ws.register_connection(make_registration("user-1"));
        emit_prompt_event(
            &state,
            &make_entry(None),
            json!({ "type": "result", "text": "fg" }),
        );
        emit_prompt_event(
            &state,
            &make_entry(Some("web")),
            json!({ "type": "error", "message": "fg-err" }),
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(transport.sent.lock().expect("sent").len(), 2);
    }

    #[test]
    fn emit_lane_turn_event_attaches_client_message_id_to_delta_snapshot_and_result() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = StateDb::open(dir.path().join("state.db")).expect("state db");
        let hub = WebSocketHub::new(WebSocketConfig::default());
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let (overflow_notify, _) = tokio::sync::watch::channel(false);
        let _guard = hub.register_connection(ConnectionRegistration {
            physical_id: "phys-turn-identity".to_string(),
            auth_user_id: "user-1".to_string(),
            session_id: "sess-1".to_string(),
            chat_session_id: "acopilot".to_string(),
            logical_history_key: "user-1::sess-1::acopilot".to_string(),
            workspace_root: Some("/tmp/ads".to_string()),
            workspace_cwd: PathBuf::from("/tmp/ads"),
            generation: 1,
            sender: tx,
            lane_index: 0,
            overflow_notify,
        });
        let turn = LaneTurn {
            kind: ads_runtime::LaneTurnKind::UserPrompt,
            key: ads_runtime::LaneTurnKey::PromptQueue(1),
            client_message_id: "turn-cm-1".to_string(),
            auth_user_id: "user-1".to_string(),
            user_id: 1,
            session_id: "sess-1".to_string(),
            chat_session_id: "acopilot".to_string(),
            history_key: "user-1::sess-1::acopilot".to_string(),
            logical_history_key: "user-1::sess-1::acopilot".to_string(),
            lane_namespace: ads_state::WEB_ACOPILOT_NAMESPACE.to_string(),
            lane_generation: 1,
            workspace_root: "/tmp/ads".to_string(),
            payload: Map::new(),
            history_display_text: None,
            created_at: 1_000,
            started_at: None,
        };

        emit_lane_turn_event_with(
            &db,
            &hub,
            &turn,
            None,
            json!({
                "type": "delta",
                "delta": "Inspecting code...",
                "assistantItemId": "msg-phase-1",
                "ts": 1_001,
            }),
        );
        emit_lane_turn_event_with(
            &db,
            &hub,
            &turn,
            None,
            json!({
                "type": "command",
                "command": { "id": "cmd-1", "command": "cargo test", "status": "completed" },
                "ts": 1_002,
            }),
        );
        emit_lane_turn_event_with(
            &db,
            &hub,
            &turn,
            None,
            json!({
                "type": "result",
                "ok": true,
                "output": "Done",
                "assistantItems": [{ "id": "msg-phase-2", "text": "Done" }],
                "ts": 1_003,
            }),
        );

        let mut frames = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            if let (_, ControlEvent::LaneFrame { frame: value, .. }) = frame {
                frames.push(value);
            }
        }
        let delta_frame = frames
            .iter()
            .find(|frame| frame["type"] == "delta")
            .expect("delta frame");
        assert_eq!(delta_frame["clientMessageId"], "turn-cm-1");
        assert_eq!(delta_frame["assistantItemId"], "msg-phase-1");
        let result_frame = frames
            .iter()
            .find(|frame| frame["type"] == "result")
            .expect("result frame");
        assert_eq!(result_frame["clientMessageId"], "turn-cm-1");

        let connection = db.connect().expect("connection");
        let snapshots = SyncEventStore::default()
            .read_coalesced(
                &connection,
                ads_state::WEB_ACOPILOT_NAMESPACE,
                "user-1::sess-1::acopilot",
                Some(crate::delta_stream::DELTA_SNAPSHOT_EVENT_TYPE),
            )
            .expect("snapshots");
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].payload["clientMessageId"], "turn-cm-1");
        assert_eq!(snapshots[0].payload["assistantItemId"], "msg-phase-1");
        assert_eq!(snapshots[0].payload["active"], false);
    }

    #[test]
    fn emit_lane_turn_event_attaches_monotonic_seq_to_persisted_events_and_not_transient() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = StateDb::open(dir.path().join("state.db")).expect("state db");
        let hub = WebSocketHub::new(WebSocketConfig::default());
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let (overflow_notify, _) = tokio::sync::watch::channel(false);
        let _guard = hub.register_connection(ConnectionRegistration {
            physical_id: "phys-seq-live".to_string(),
            auth_user_id: "user-1".to_string(),
            session_id: "sess-1".to_string(),
            chat_session_id: "main".to_string(),
            logical_history_key: "user-1::sess-1::main".to_string(),
            workspace_root: Some("/tmp/ads".to_string()),
            workspace_cwd: PathBuf::from("/tmp/ads"),
            generation: 1,
            sender: tx,
            lane_index: 0,
            overflow_notify,
        });
        let turn = LaneTurn {
            kind: ads_runtime::LaneTurnKind::UserPrompt,
            key: ads_runtime::LaneTurnKey::PromptQueue(7),
            client_message_id: "turn-seq-7".to_string(),
            auth_user_id: "user-1".to_string(),
            user_id: 1,
            session_id: "sess-1".to_string(),
            chat_session_id: "main".to_string(),
            history_key: "user-1::sess-1::main".to_string(),
            logical_history_key: "user-1::sess-1::main".to_string(),
            lane_namespace: ads_state::WEB_ACTIONS_NAMESPACE.to_string(),
            lane_generation: 1,
            workspace_root: "/tmp/ads".to_string(),
            payload: Map::new(),
            history_display_text: None,
            created_at: 1_000,
            started_at: Some(1_050),
        };

        for payload in [
            json!({ "type": "in_flight", "inFlight": true, "startedAt": 1_050 }),
            json!({ "type": "delta", "delta": "thinking", "ts": 1_060 }),
            json!({ "type": "command", "command": { "id": "c1", "command": "ls", "status": "completed" }, "ts": 1_070 }),
            json!({ "type": "assistant_item", "assistantItemId": "ai-1", "assistantItemText": "hi", "ts": 1_080 }),
            json!({ "type": "phase_complete", "phase": "assistant", "ts": 1_090 }),
            json!({ "type": "result", "ok": true, "output": "hi", "ts": 1_100 }),
            json!({ "type": "error", "message": "boom", "ts": 1_110 }),
        ] {
            emit_lane_turn_event_with(&db, &hub, &turn, None, payload);
        }

        let mut frames = Vec::new();
        while let Ok((_, ControlEvent::LaneFrame { frame: value, .. })) = rx.try_recv() {
            frames.push(value);
        }
        assert_eq!(frames.len(), 7);

        let mut last_seq = 0_i64;
        for frame in &frames {
            let kind = frame["type"].as_str().expect("frame type");
            if kind == "delta" {
                assert!(
                    frame.get("seq").is_none(),
                    "transient delta frame must not carry seq: {frame}"
                );
            } else {
                let seq = frame["seq"].as_i64().unwrap_or_else(|| {
                    panic!("persisted live frame '{kind}' missing seq: {frame}")
                });
                assert!(
                    seq > last_seq,
                    "expected monotonic seq for '{kind}': {seq} <= {last_seq}"
                );
                last_seq = seq;
            }
        }
    }

    #[test]
    fn bootstrap_delivery_guard_drops_covered_seq_and_pre_bootstrap_idle_deltas() {
        let mut idle_guard = BootstrapDeliveryGuard::default();
        idle_guard.reset(10, false);

        // Pre-bootstrap frames (seq <= 10 or delta before post-bootstrap event) are dropped.
        assert!(!idle_guard.should_forward_live_frame(&json!({ "type": "delta", "delta": "old" })));
        assert!(!idle_guard.should_forward_live_frame(&json!({ "type": "result", "seq": 10 })));
        assert!(idle_guard.should_forward_live_frame(&json!({ "type": "agents", "agents": [] })));

        // First post-bootstrap sequenced event unlocks subsequent deltas at or past covered_seq.
        assert!(idle_guard.should_forward_live_frame(&json!({ "type": "in_flight", "seq": 11 })));
        assert!(!idle_guard.should_forward_live_frame(
            &json!({ "type": "delta", "delta": "stale", "afterSeq": 9 })
        ));
        assert!(idle_guard.should_forward_live_frame(
            &json!({ "type": "delta", "delta": "new", "afterSeq": 11 })
        ));

        // Active in-flight bootstrap forwards current/post-bootstrap deltas immediately,
        // while dropping stale pre-bootstrap deltas (`afterSeq < covered_seq`) and covered seqs.
        let mut active_guard = BootstrapDeliveryGuard::default();
        active_guard.reset(20, true);
        assert!(!active_guard.should_forward_live_frame(
            &json!({ "type": "delta", "delta": "stale-phase", "afterSeq": 19 })
        ));
        assert!(active_guard.should_forward_live_frame(
            &json!({ "type": "delta", "delta": "same-boundary", "afterSeq": 20 })
        ));
        assert!(
            active_guard.should_forward_live_frame(
                &json!({ "type": "delta", "delta": "untagged-reasoning" })
            )
        );
        assert!(!active_guard.should_forward_live_frame(&json!({ "type": "command", "seq": 20 })));
        assert!(
            active_guard.should_forward_live_frame(&json!({ "type": "prompt_queue", "seq": 21 }))
        );
    }

    #[test]
    fn load_bootstrap_for_lane_resume_keeps_latest_seq_aligned_with_replay_tail() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = StateDb::open(dir.path().join("state.db")).expect("state db");
        let mut connection = db.connect().expect("connection");
        let lane = LaneBinding::new("user-1", "sess-1", "main", "user-1::sess-1::main", 1);
        let store = SyncEventStore::default();
        let mut last_seq = 0_i64;
        for (event_type, payload) in [
            (
                "in_flight",
                json!({ "type": "in_flight", "inFlight": true }),
            ),
            (
                "result",
                json!({ "type": "result", "ok": true, "output": "done" }),
            ),
            (
                "prompt_queue",
                json!({ "type": "prompt_queue", "entry": { "clientMessageId": "cm-1", "status": "completed" } }),
            ),
        ] {
            last_seq = store
                .append(
                    &mut connection,
                    AppendSyncEvent {
                        namespace: &lane.namespace,
                        lane_key: &lane.history_key,
                        event_type,
                        event_id: None,
                        revision: None,
                        payload: &payload,
                        ts: Some(1_000),
                        run_id: None,
                    },
                )
                .expect("append")
                .expect("seq");
        }

        let bootstrap = load_bootstrap_for_lane(
            &mut connection,
            None,
            &lane,
            HistoryConfig {
                max_entries_per_session: DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
                max_text_length: DEFAULT_HISTORY_MAX_TEXT_LENGTH,
                bootstrap_limit: DEFAULT_HISTORY_BOOTSTRAP_LIMIT,
            },
            dir.path(),
            Some((1, 1)),
            BootstrapWorkspaceMode::FullGit,
        )
        .expect("resume bootstrap");
        assert_eq!(bootstrap.history_mode, "resume");
        assert_eq!(bootstrap.latest_seq, last_seq);
        assert_eq!(bootstrap.replay.len(), 2);
        assert_eq!(
            bootstrap
                .replay
                .last()
                .and_then(|frame| frame.get("seq"))
                .and_then(Value::as_i64),
            Some(last_seq)
        );
    }

    #[test]
    fn sanitize_subagent_card_preserves_true_step_count_across_cap_and_size_fallback() {
        let raw_steps: Vec<Value> = (0..80usize)
            .map(|idx| {
                json!({
                    "id": format!("step-{idx}"),
                    "kind": "read",
                    "title": format!("Read file {idx}"),
                    "status": "completed",
                })
            })
            .collect();
        let mut card = Map::new();
        card.insert("id".to_string(), json!("sub-80"));
        card.insert("childSessionId".to_string(), json!("subagent-child-80"));
        card.insert("steps".to_string(), Value::Array(raw_steps));

        let sanitized = sanitize_subagent_card_for_history(&card);
        let steps = sanitized["steps"].as_array().expect("sanitized steps");
        assert_eq!(steps.len(), 64);
        assert_eq!(steps[0]["id"], json!("step-16"));
        assert_eq!(steps[63]["id"], json!("step-79"));
        assert_eq!(sanitized["stepCount"], json!(80));

        // Explicit higher stepCount survives both normal compaction and 56 KiB overflow fallback.
        let mut oversized = Map::new();
        oversized.insert("id".to_string(), json!("sub-huge"));
        oversized.insert("childSessionId".to_string(), json!("subagent-child-huge"));
        oversized.insert("stepCount".to_string(), json!(95));
        oversized.insert("steps".to_string(), json!([]));
        oversized.insert("extraBlob".to_string(), json!("x".repeat(60_000)));

        let fallback = sanitize_subagent_card_for_history(&oversized);
        assert_eq!(fallback["steps"], json!([]));
        assert_eq!(fallback["stepCount"], json!(95));
    }

    #[test]
    fn windowed_bootstrap_aligns_turn_boundary_paginates_without_gaps_and_preserves_resume() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = StateDb::open(dir.path().join("state.db")).expect("state db");
        let mut connection = db.connect().expect("connection");
        let lane = LaneBinding {
            auth_user_id: "user-1".to_string(),
            session_id: "proj-1".to_string(),
            chat_session_id: "acopilot".to_string(),
            namespace: "web-acopilot".to_string(),
            logical_history_key: "user-1::proj-1::acopilot".to_string(),
            history_key: "user-1::proj-1::acopilot".to_string(),
            generation: 1,
        };
        let history_store = HistoryStore::new(
            &lane.namespace,
            DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
            DEFAULT_HISTORY_MAX_TEXT_LENGTH,
        );

        // Oldest rows are legacy filtered thoughts that must not cause a phantom `hasMore: true`.
        for idx in 0..4 {
            history_store
                .add(
                    &connection,
                    &lane.history_key,
                    HistoryEntry {
                        role: "status".to_string(),
                        text: format!("legacy thought {idx}"),
                        ts: idx + 1,
                        kind: Some("thought".to_string()),
                    },
                )
                .expect("thought");
        }
        history_store
            .add(
                &connection,
                &lane.history_key,
                HistoryEntry {
                    role: "user".to_string(),
                    text: "/cd /tmp/old".to_string(),
                    ts: 10,
                    kind: None,
                },
            )
            .expect("old cd");

        // Insert 25 turns (50 visible rows) with explicit client_message_id metadata.
        for turn in 1..=25 {
            history_store
                .add(
                    &connection,
                    &lane.history_key,
                    HistoryEntry {
                        role: "user".to_string(),
                        text: format!("question {turn}"),
                        ts: 100 + turn * 2,
                        kind: Some(format!("client_message_id:cm-{turn}")),
                    },
                )
                .expect("user");
            history_store
                .add(
                    &connection,
                    &lane.history_key,
                    HistoryEntry {
                        role: "ai".to_string(),
                        text: format!("answer {turn}"),
                        ts: 101 + turn * 2,
                        kind: None,
                    },
                )
                .expect("ai");
        }
        history_store
            .add(
                &connection,
                &lane.history_key,
                HistoryEntry {
                    role: "user".to_string(),
                    text: "/cd /tmp/latest".to_string(),
                    ts: 900,
                    kind: None,
                },
            )
            .expect("latest cd");
        history_store
            .add(
                &connection,
                &lane.history_key,
                HistoryEntry {
                    role: "status".to_string(),
                    text: "transient tail status".to_string(),
                    ts: 901,
                    kind: Some("status".to_string()),
                },
            )
            .expect("trailing status");

        let sync_store = SyncEventStore::default();
        let last_seq = sync_store
            .append(
                &mut connection,
                AppendSyncEvent {
                    namespace: &lane.namespace,
                    lane_key: &lane.history_key,
                    event_type: "result",
                    event_id: None,
                    revision: None,
                    payload: &json!({ "type": "result", "ok": true, "output": "answer 25" }),
                    ts: Some(1_000),
                    run_id: None,
                },
            )
            .expect("sync event")
            .expect("seq");

        let config = HistoryConfig {
            max_entries_per_session: DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
            max_text_length: DEFAULT_HISTORY_MAX_TEXT_LENGTH,
            bootstrap_limit: 9,
        };
        let bootstrap = load_bootstrap_for_lane(
            &mut connection,
            None,
            &lane,
            config,
            dir.path(),
            None,
            BootstrapWorkspaceMode::PathOnly,
        )
        .expect("snapshot bootstrap");
        assert_eq!(bootstrap.history_mode, "snapshot");
        assert_eq!(bootstrap.latest_seq, last_seq);
        assert_eq!(bootstrap.completed_client_message_ids.len(), 25);

        let payload = bootstrap.history_payload.expect("history payload");
        assert_eq!(payload["hasMore"], json!(true));
        let first_items = payload["items"].as_array().expect("items");
        // Requested 9 entries; trailing status is stripped and /cd + 4 turns = 9 items,
        // or aligns one step back to start cleanly on a user turn boundary.
        assert_eq!(first_items[0]["role"], json!("user"));
        assert_eq!(
            first_items.last().and_then(|item| item["text"].as_str()),
            Some("/cd /tmp/latest")
        );
        let mut cursor = payload["beforeId"].as_i64();
        assert_eq!(cursor, first_items[0]["id"].as_i64());

        // Paginate backward until exhausted and confirm exact 1:1 parity with full history_bootstrap_entries.
        let mut pages: Vec<Vec<WireHistoryEntry>> = vec![
            first_items
                .iter()
                .map(|item| WireHistoryEntry {
                    id: item["id"].as_i64().expect("id"),
                    role: item["role"].as_str().expect("role").to_string(),
                    text: item["text"].as_str().expect("text").to_string(),
                    ts: item["ts"].as_i64().expect("ts"),
                    kind: item
                        .get("kind")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                })
                .collect(),
        ];
        while let Some(before) = cursor {
            let page = load_sanitized_history_window(
                &connection,
                &history_store,
                &lane.history_key,
                Some(before),
                10,
            )
            .expect("older page");
            assert!(!page.items.is_empty());
            assert!(page.items.iter().all(|item| item.id < before));
            cursor = if page.has_more { page.before_id } else { None };
            pages.push(page.items);
        }

        pages.reverse();
        let stitched: Vec<(String, String)> = pages
            .into_iter()
            .flatten()
            .map(|item| (item.role, item.text))
            .collect();
        let full_raw = history_store
            .get(&connection, &lane.history_key)
            .expect("full raw");
        let expected: Vec<(String, String)> = history_bootstrap_entries(&full_raw)
            .into_iter()
            .map(|item| (item.role, item.text))
            .collect();
        assert_eq!(stitched, expected);

        // Warm afterSeq resume skips snapshot history while keeping completed client message IDs intact.
        let resumed = load_bootstrap_for_lane(
            &mut connection,
            None,
            &lane,
            config,
            dir.path(),
            Some((last_seq, 1)),
            BootstrapWorkspaceMode::PathOnly,
        )
        .expect("resume bootstrap");
        assert_eq!(resumed.history_mode, "resume");
        assert!(resumed.history_payload.is_none());
        assert_eq!(resumed.completed_client_message_ids.len(), 25);
        assert_eq!(resumed.latest_seq, last_seq);
    }

    #[test]
    fn format_ws_receive_error_log_sanitizes_control_chars_and_bounds_length() {
        let noisy = format!("frame error:\n\t{}\r\nend", "x".repeat(400));
        let formatted = format_ws_receive_error_log_for_labels(
            "conn-123\nforged",
            &[("web-acopilot", "acopilot\r\ninjected")],
            &noisy,
        );
        assert!(formatted.starts_with(
            "[ads-ws] receive error closing socket connection_id=conn-123 forged lanes=[web-acopilot:acopilot injected] error=frame error:"
        ));
        assert!(!formatted.contains('\n'));
        assert!(!formatted.contains('\r'));
        assert!(!formatted.contains('\t'));
        assert!(formatted.len() < 420);
    }

    #[test]
    fn build_prompt_rejection_error_frame_omits_rejected_before_ack_for_retry_original() {
        let fresh = build_prompt_rejection_error_frame("cmid-1", false, "Agent unavailable");
        assert_eq!(fresh["type"], "error");
        assert_eq!(fresh["clientMessageId"], "cmid-1");
        assert_eq!(fresh["rejectedBeforeAck"], true);
        assert_eq!(fresh["message"], "Agent unavailable");

        let retry = build_prompt_rejection_error_frame("cmid-1", true, "Agent unavailable");
        assert_eq!(retry["type"], "error");
        assert_eq!(retry["clientMessageId"], "cmid-1");
        assert!(retry.get("rejectedBeforeAck").is_none());
        assert_eq!(retry["message"], "Agent unavailable");
    }

    #[test]
    fn attach_delta_snapshot_tracks_after_seq_without_per_chunk_db_lookups() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = StateDb::open(dir.path().join("state.db")).expect("state db");
        let ws = WebSocketHub::new(WebSocketConfig::default());
        let namespace = ACTIONS_NAMESPACE;
        let logical_key = "user-1::session-1::main";
        let history_key = logical_key;

        // Pre-existing persisted event in SQLite before any live delta arrives.
        let initial_seq = {
            let mut conn = db.connect().expect("conn");
            SyncEventStore::default()
                .append(
                    &mut conn,
                    AppendSyncEvent {
                        namespace,
                        lane_key: history_key,
                        event_type: "prompt_queue",
                        event_id: Some("prompt_queue:cm-1"),
                        revision: None,
                        payload: &json!({ "type": "prompt_queue" }),
                        ts: Some(1_000),
                        run_id: None,
                    },
                )
                .expect("append initial")
                .expect("initial seq")
        };

        // First delta flushes a new `delta_snapshot` row (AUTOINCREMENT seq > initial_seq),
        // seeding the in-memory cache with 0 `get_latest_seq` lookups.
        let mut first_delta = json!({
            "type": "delta",
            "delta": "Hello ",
            "ts": 1_100,
            "clientMessageId": "cm-1",
        });
        attach_delta_snapshot(&db, &ws, namespace, history_key, &mut first_delta);
        let first_after_seq = first_delta["afterSeq"].as_i64().expect("afterSeq");
        assert!(first_after_seq > initial_seq);
        assert_eq!(ws.sync_seq_db_lookup_count(), 0);

        // Subsequent rapid chunks stay inside the 750ms coalescing window and must not
        // perform any `get_latest_seq` SQLite lookups.
        for chunk in ["world", "!", " chunk-3", " chunk-4"] {
            let mut frame = json!({
                "type": "delta",
                "delta": chunk,
                "ts": 1_101,
                "clientMessageId": "cm-1",
            });
            attach_delta_snapshot(&db, &ws, namespace, history_key, &mut frame);
            assert_eq!(frame["afterSeq"].as_i64(), Some(first_after_seq));
        }
        assert_eq!(ws.sync_seq_db_lookup_count(), 0);

        // Command snapshot persistence advances the cached seq without any extra DB read.
        let mut command_frame = json!({
            "type": "command",
            "ts": 1_200,
            "command": {
                "id": "cmd-1",
                "command": "cargo test",
                "status": "running",
                "outputDelta": "running..."
            }
        });
        attach_command_snapshot(&db, &ws, namespace, history_key, &mut command_frame);
        let mut after_cmd_delta = json!({
            "type": "delta",
            "delta": " after-cmd",
            "ts": 1_201,
            "clientMessageId": "cm-1",
        });
        attach_delta_snapshot(&db, &ws, namespace, history_key, &mut after_cmd_delta);
        let after_cmd_seq = after_cmd_delta["afterSeq"].as_i64().expect("afterSeq");
        assert!(after_cmd_seq > first_after_seq);
        assert_eq!(ws.sync_seq_db_lookup_count(), 0);

        // Ensure a pending un-flushed chunk exists even if earlier DB writes took > 750 ms
        // under heavy parallel test load, then verify timer flush advances the cached seq.
        let mut pending_delta = json!({
            "type": "delta",
            "delta": " pending-for-timer",
            "ts": 1_201,
            "clientMessageId": "cm-1",
        });
        attach_delta_snapshot(&db, &ws, namespace, history_key, &mut pending_delta);
        let seq_before_timer_flush = pending_delta["afterSeq"].as_i64().expect("afterSeq");
        assert!(seq_before_timer_flush >= after_cmd_seq);
        assert_eq!(ws.sync_seq_db_lookup_count(), 0);

        let future_now = ads_contract::time::now_unix_millis() + 10_000;
        ws.flush_delta_snapshots(&db, future_now);
        let db_latest = {
            let conn = db.connect().expect("conn");
            SyncEventStore::default()
                .get_latest_seq(&conn, namespace, history_key)
                .expect("latest")
        };
        assert!(db_latest > seq_before_timer_flush);
        let mut after_flush_delta = json!({
            "type": "delta",
            "delta": " after-flush",
            "ts": 1_202,
            "clientMessageId": "cm-1",
        });
        attach_delta_snapshot(&db, &ws, namespace, history_key, &mut after_flush_delta);
        assert_eq!(after_flush_delta["afterSeq"].as_i64(), Some(db_latest));
        assert_eq!(ws.sync_seq_db_lookup_count(), 0);

        // Warm-cache race guard: if a coalescer flush committed a newer `delta_snapshot` seq
        // before `flush_delta_snapshots` recorded it in `latest_sync_seqs`, the next live delta
        // must still catch up to `position.snapshot_seq` instead of emitting a stale `afterSeq`.
        let race_now = ads_contract::time::now_unix_millis() + 20_000;
        let raced_seq = ws
            .delta_coalescer(namespace, history_key)
            .flush_due(&db, race_now)
            .expect("direct flush_due persists new snapshot seq");
        assert!(raced_seq > db_latest);
        assert_eq!(
            ws.cached_lane_sync_seq(namespace, history_key),
            Some(db_latest)
        );
        let mut after_race_delta = json!({
            "type": "delta",
            "delta": " after-race",
            "ts": 1_203,
            "clientMessageId": "cm-1",
        });
        attach_delta_snapshot(&db, &ws, namespace, history_key, &mut after_race_delta);
        assert_eq!(after_race_delta["afterSeq"].as_i64(), Some(raced_seq));
        assert_eq!(
            ws.cached_lane_sync_seq(namespace, history_key),
            Some(raced_seq)
        );
        assert_eq!(ws.sync_seq_db_lookup_count(), 0);

        // Broadcasting a persisted frame with a higher `seq` (e.g. subagent sync) also advances cache.
        let synthetic_seq = raced_seq + 5;
        ws.broadcast_lane_frame(
            "user-1",
            "session-1",
            "main",
            logical_key,
            1,
            &json!({ "type": "subagent", "seq": synthetic_seq }),
        );
        let mut after_broadcast_delta = json!({
            "type": "delta",
            "delta": " after-subagent",
            "ts": 1_204,
            "clientMessageId": "cm-1",
        });
        attach_delta_snapshot(&db, &ws, namespace, history_key, &mut after_broadcast_delta);
        assert_eq!(
            after_broadcast_delta["afterSeq"].as_i64(),
            Some(synthetic_seq)
        );
        assert_eq!(ws.sync_seq_db_lookup_count(), 0);

        // Cold hub fallback: when a restarted hub sees deltas without a fresh flush, it performs
        // at most one DB `get_latest_seq` lookup and caches it for all subsequent chunks.
        let cold_ws = WebSocketHub::new(WebSocketConfig::default());
        let mut empty_delta_1 = json!({ "type": "delta", "delta": "", "ts": 1_300 });
        attach_delta_snapshot(&db, &cold_ws, namespace, history_key, &mut empty_delta_1);
        assert_eq!(empty_delta_1["afterSeq"].as_i64(), Some(raced_seq));
        assert_eq!(cold_ws.sync_seq_db_lookup_count(), 1);

        let mut empty_delta_2 = json!({ "type": "delta", "delta": "", "ts": 1_301 });
        attach_delta_snapshot(&db, &cold_ws, namespace, history_key, &mut empty_delta_2);
        assert_eq!(empty_delta_2["afterSeq"].as_i64(), Some(raced_seq));
        assert_eq!(cold_ws.sync_seq_db_lookup_count(), 1);

        // Clearing sync lanes evicts stale cache so cleared lanes fall back to DB (`0`).
        {
            let mut conn = db.connect().expect("conn");
            SyncEventStore::default()
                .clear_lanes(&mut conn, namespace, &[history_key.to_string()])
                .expect("clear lanes");
        }
        cold_ws.clear_lane_sync_seqs(namespace, &[history_key.to_string()]);
        let mut post_clear_delta = json!({ "type": "delta", "delta": "", "ts": 1_400 });
        attach_delta_snapshot(&db, &cold_ws, namespace, history_key, &mut post_clear_delta);
        assert_eq!(post_clear_delta["afterSeq"].as_i64(), Some(0));
        assert_eq!(cold_ws.sync_seq_db_lookup_count(), 2);
    }

    #[test]
    fn subagent_sync_persistence_records_seq_immediately_and_evicts_completed_subagents() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = StateDb::open(dir.path().join("state.db")).expect("state db");
        let ws = WebSocketHub::new(WebSocketConfig::default());
        let parent_logical = "user-1::session-1::main";
        let child_session_id = "subagent:sub-1";
        let child_history_key = logical_history_key("user-1", "session-1", child_session_id);
        let parent_turn = LaneTurn {
            key: ads_runtime::LaneTurnKey::PromptQueue(1),
            kind: ads_runtime::LaneTurnKind::UserPrompt,
            client_message_id: "cm-parent".to_string(),
            auth_user_id: "user-1".to_string(),
            user_id: 1,
            session_id: "session-1".to_string(),
            chat_session_id: "main".to_string(),
            history_key: parent_logical.to_string(),
            logical_history_key: parent_logical.to_string(),
            lane_namespace: ACTIONS_NAMESPACE.to_string(),
            lane_generation: 1,
            workspace_root: dir.path().to_string_lossy().to_string(),
            payload: serde_json::Map::new(),
            history_display_text: None,
            created_at: 2_000,
            started_at: Some(2_000),
        };

        // Mark subagent active while streaming and persist child + parent rows inside conn helpers
        // WITHOUT calling `broadcast.send(&ws)` yet.
        ws.set_subagent_active(&child_history_key, true);
        let (child_broadcast, parent_broadcast) = {
            let mut conn = db.connect().expect("conn");
            let child = persist_subagent_child_event_on_conn(
                &mut conn,
                &ws,
                &parent_turn,
                "sub-1",
                child_session_id,
                json!({ "type": "status", "message": "working", "ts": 2_000 }),
                None,
            )
            .expect("child broadcast");
            let parent = persist_subagent_parent_snapshot_on_conn(
                &mut conn,
                &ws,
                &parent_turn,
                "sub-1",
                1,
                2_001,
                json!({ "id": "sub-1", "status": "running" }),
            );
            (child, parent)
        };

        let child_seq = child_broadcast.frame["seq"].as_i64().expect("child seq");
        let parent_seq = parent_broadcast.frame["seq"].as_i64().expect("parent seq");
        assert_eq!(
            ws.cached_lane_sync_seq(SUBAGENT_NAMESPACE, &child_history_key),
            Some(child_seq)
        );
        assert_eq!(
            ws.cached_lane_sync_seq(ACTIONS_NAMESPACE, parent_logical),
            Some(parent_seq)
        );

        // Live parent delta emitted before `parent_broadcast.send(&ws)` already carries `parent_seq`.
        let mut parent_delta = json!({
            "type": "delta",
            "delta": "parent streaming",
            "ts": 2_002,
            "clientMessageId": "cm-parent",
        });
        attach_delta_snapshot(
            &db,
            &ws,
            ACTIONS_NAMESPACE,
            parent_logical,
            &mut parent_delta,
        );
        assert!(parent_delta["afterSeq"].as_i64().unwrap_or(0) >= parent_seq);

        // Terminal subagent turn event via `emit_lane_turn_event_with` must evict the child cache
        // entry AFTER persisting and broadcasting the terminal frame.
        let child_turn = LaneTurn {
            key: ads_runtime::LaneTurnKey::PromptQueue(2),
            kind: ads_runtime::LaneTurnKind::UserPrompt,
            client_message_id: "subagent:sub-1".to_string(),
            auth_user_id: "user-1".to_string(),
            user_id: 1,
            session_id: "session-1".to_string(),
            chat_session_id: child_session_id.to_string(),
            history_key: child_history_key.clone(),
            logical_history_key: child_history_key.clone(),
            lane_namespace: SUBAGENT_NAMESPACE.to_string(),
            lane_generation: 1,
            workspace_root: dir.path().to_string_lossy().to_string(),
            payload: serde_json::Map::new(),
            history_display_text: None,
            created_at: 2_000,
            started_at: Some(2_000),
        };
        emit_lane_turn_event_with(
            &db,
            &ws,
            &child_turn,
            None,
            json!({ "type": "result", "ok": true, "output": "done" }),
        );
        assert_eq!(
            ws.cached_lane_sync_seq(SUBAGENT_NAMESPACE, &child_history_key),
            None
        );

        // Once inactive, late/terminal broadcasts and historical opens must not re-insert into cache.
        ws.set_subagent_active(&child_history_key, false);
        child_broadcast.send(&ws);
        ws.observe_lane_sync_seq(SUBAGENT_NAMESPACE, &child_history_key, child_seq + 10);
        assert_eq!(
            ws.cached_lane_sync_seq(SUBAGENT_NAMESPACE, &child_history_key),
            None
        );
    }

    #[test]
    fn reset_lane_and_shared_state_clean_up_handoff_snapshots_and_watermarks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let db = StateDb::open(state_dir.join("state.db")).expect("state db");
        let history_config = HistoryConfig {
            max_entries_per_session: 100,
            max_text_length: 8_192,
            bootstrap_limit: 50,
        };

        let lane_a = LaneBinding::new(
            "user-1".to_string(),
            "session-1".to_string(),
            "acopilot".to_string(),
            "user-1::session-1::acopilot".to_string(),
            1,
        );
        let other_history_key = "user-1::session-2::acopilot::gen1".to_string();

        // Seed snapshot + watermark for `lane_a` and an unrelated lane.
        let sample_entries = vec![ads_state::IndexedHistoryEntry {
            id: 1,
            entry: ads_contract::ws::HistoryEntry {
                role: "user".to_string(),
                text: "Prior message".to_string(),
                ts: 1_000,
                kind: None,
            },
        }];
        let snap_a = ads_runtime::write_omitted_history_snapshot(
            &state_dir,
            &lane_a.history_key,
            &sample_entries,
            "cm-cur",
        )
        .expect("write snap a");
        let snap_other = ads_runtime::write_omitted_history_snapshot(
            &state_dir,
            &other_history_key,
            &sample_entries,
            "cm-cur",
        )
        .expect("write snap other");
        let wm_a_key = format!("{}::codex::default::acopilot", lane_a.history_key);
        let wm_other_key = format!("{other_history_key}::codex::default::acopilot");
        {
            let conn = db.connect().expect("conn");
            for key in [&wm_a_key, &wm_other_key] {
                ads_state::save_context_handoff_watermark(
                    &conn,
                    key,
                    &ads_state::ContextHandoffWatermark {
                        session_id: "sess-1".to_string(),
                        last_seen_history_id: 1,
                        last_context_used: None,
                        last_context_size: None,
                        last_model: None,
                        updated_at: 1_000,
                    },
                )
                .expect("save wm");
            }
        }

        // 1. `reset_lane_state` deletes lane_a snapshot + watermark while preserving unrelated lane.
        let reset1 = reset_lane_state(&db, None, &lane_a, history_config, dir.path(), &state_dir)
            .expect("reset lane");
        assert!(!snap_a.exists());
        assert!(snap_other.exists());
        {
            let conn = db.connect().expect("conn");
            assert!(
                ads_state::load_context_handoff_watermark(&conn, &wm_a_key)
                    .expect("load wm a")
                    .is_none()
            );
            assert!(
                ads_state::load_context_handoff_watermark(&conn, &wm_other_key)
                    .expect("load wm other")
                    .is_some()
            );
        }

        // 2. Re-seed on next generation and verify `reset_shared_state` also cleans both.
        let snap_a2 = ads_runtime::write_omitted_history_snapshot(
            &state_dir,
            &reset1.next_lane.history_key,
            &sample_entries,
            "cm-cur2",
        )
        .expect("write snap a2");
        let wm_a2_key = format!("native::{}::tx-1", reset1.next_lane.history_key);
        {
            let conn = db.connect().expect("conn");
            ads_state::save_context_handoff_watermark(
                &conn,
                &wm_a2_key,
                &ads_state::ContextHandoffWatermark {
                    session_id: "tx-1".to_string(),
                    last_seen_history_id: 1,
                    last_context_used: None,
                    last_context_size: None,
                    last_model: None,
                    updated_at: 2_000,
                },
            )
            .expect("save wm a2");
        }
        let _reset2 = reset_shared_state(
            &db,
            None,
            &reset1.next_lane,
            &["acopilot".to_string()],
            history_config,
            dir.path(),
            &state_dir,
        )
        .expect("reset shared");
        assert!(!snap_a2.exists());
        assert!(snap_other.exists());
        {
            let conn = db.connect().expect("conn");
            assert!(
                ads_state::load_context_handoff_watermark(&conn, &wm_a2_key)
                    .expect("load wm a2")
                    .is_none()
            );
            assert!(
                ads_state::load_context_handoff_watermark(&conn, &wm_other_key)
                    .expect("load wm other 2")
                    .is_some()
            );
        }
    }
}
