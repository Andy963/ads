use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::{Mutex, watch};

use crate::bridge::{AcpStreamEvent, PermissionHandler};
use crate::driver::{AcpDriver, AcpLaunchContext, AcpSessionContext};
use crate::error::{AcpError, AcpResult};
use crate::protocol::{ACP_PROTOCOL_VERSION, InitializeRequest};
use crate::session::{
    AcpPromptRequest, AcpSession, AcpSessionConfig, AcpTurnResult, DEFAULT_SESSION_CLOSE_TIMEOUT,
};
use crate::shared_process::{
    ConnectOutcome, ProcessIdentity, SHARED_SESSION_CLOSE_TIMEOUT, SHARED_SESSION_RELEASE_TIMEOUT,
    SharedAcpProcess, SharedProcessKey, SharedProcessPool,
};
use crate::transport::{AcpTransport, StdoutLineInterceptor};

pub const DEFAULT_IDLE_TTL: Duration = Duration::from_secs(30 * 60);
pub const DEFAULT_REAP_INTERVAL: Duration = Duration::from_secs(30);
pub const ACP_SESSION_IDLE_TTL_ENV: &str = "ADS_ACP_SESSION_IDLE_TTL_MS";

pub fn resolve_acp_session_idle_ttl() -> Duration {
    std::env::var(ACP_SESSION_IDLE_TTL_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map_or(DEFAULT_IDLE_TTL, |ms| {
            if ms == 0 {
                Duration::ZERO
            } else {
                Duration::from_millis(ms)
            }
        })
}

#[derive(Debug, Clone)]
pub struct AcpSupervisorConfig {
    pub idle_ttl: Duration,
    pub reap_interval: Duration,
    pub session: AcpSessionConfig,
    /// When `session/resume` or `session/load` fails because the remote session no longer
    /// exists (or times out), fall back to `session/new` automatically if true.
    pub fallback_to_new_on_resume_error: bool,
}

impl Default for AcpSupervisorConfig {
    fn default() -> Self {
        Self {
            idle_ttl: DEFAULT_IDLE_TTL,
            reap_interval: DEFAULT_REAP_INTERVAL,
            session: AcpSessionConfig::default(),
            fallback_to_new_on_resume_error: true,
        }
    }
}

impl AcpSupervisorConfig {
    pub fn from_env() -> Self {
        Self {
            idle_ttl: resolve_acp_session_idle_ttl(),
            reap_interval: DEFAULT_REAP_INTERVAL,
            session: AcpSessionConfig {
                transport: crate::transport::AcpTransportConfig::from_env(),
                ..AcpSessionConfig::default()
            },
            fallback_to_new_on_resume_error: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionAttachMode {
    ReusedLive,
    CreatedNew,
    Resumed,
    Loaded,
    CreatedAfterResumeFallback,
}

impl SessionAttachMode {
    /// Returns true when the turn is attached to a newly created ACP session
    /// (either initial creation or fallback after `session/resume` / `session/load` failed).
    pub fn is_fresh_session(self) -> bool {
        matches!(self, Self::CreatedNew | Self::CreatedAfterResumeFallback)
    }
}

#[derive(Debug, Clone)]
pub struct SupervisedSessionRequest {
    pub session_key: String,
    pub workspace_root: PathBuf,
    pub working_directory: Option<PathBuf>,
    pub mcp_servers: Vec<Value>,
    pub env: HashMap<String, String>,
    pub preferred_session_id: Option<String>,
    pub prefer_load: bool,
    pub expected_epoch: Option<u64>,
}

impl SupervisedSessionRequest {
    pub fn new(session_key: impl Into<String>, workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            session_key: session_key.into(),
            workspace_root: workspace_root.into(),
            working_directory: None,
            mcp_servers: Vec::new(),
            env: HashMap::new(),
            preferred_session_id: None,
            prefer_load: false,
            expected_epoch: None,
        }
    }

    pub fn with_working_directory(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.working_directory = Some(cwd.into());
        self
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    pub fn with_preferred_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.preferred_session_id = Some(session_id.into());
        self
    }

    pub fn with_prefer_load(mut self, prefer_load: bool) -> Self {
        self.prefer_load = prefer_load;
        self
    }

    pub fn with_expected_epoch(mut self, epoch: u64) -> Self {
        self.expected_epoch = Some(epoch);
        self
    }
}

#[derive(Debug, Clone)]
pub struct SupervisedTurnResult {
    pub attach_mode: SessionAttachMode,
    pub replayed_events: Vec<AcpStreamEvent>,
    pub turn: AcpTurnResult,
}

struct ManagedSessionEntry {
    session_lock: Arc<Mutex<()>>,
    acp_session_id: Option<String>,
    session: Option<Arc<AcpSession>>,
    last_active_at: Instant,
    in_flight: bool,
}

impl ManagedSessionEntry {
    fn new() -> Self {
        Self {
            session_lock: Arc::new(Mutex::new(())),
            acp_session_id: None,
            session: None,
            last_active_at: Instant::now(),
            in_flight: false,
        }
    }
}

struct InFlightGuard<'a> {
    entries: &'a StdMutex<HashMap<String, ManagedSessionEntry>>,
    epoch: &'a AtomicU64,
    turn_epoch: u64,
    session_key: String,
    session: Option<Arc<AcpSession>>,
    fresh_uncommitted: bool,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        let mut cleanup_unused: Option<Arc<AcpSession>> = None;
        {
            let mut entries = self.entries.lock().expect("supervisor entries lock");
            if let Some(entry) = entries.get_mut(&self.session_key) {
                entry.in_flight = false;
                entry.last_active_at = Instant::now();
                if let Some(session) = self.session.as_ref() {
                    let is_same = entry
                        .session
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, session));
                    if self.fresh_uncommitted && is_same {
                        if session.has_executed_prompt()
                            && self.epoch.load(Ordering::Acquire) == self.turn_epoch
                        {
                            entry.acp_session_id = session.session_id();
                        } else {
                            entry.session = None;
                            entry.acp_session_id = None;
                            cleanup_unused = Some(Arc::clone(session));
                        }
                    }
                    if session.is_closed()
                        && entry
                            .session
                            .as_ref()
                            .is_some_and(|current| Arc::ptr_eq(current, session))
                    {
                        entry.session = None;
                    }
                }
            }
        }
        if let Some(session) = cleanup_unused
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn(async move {
                let _ = session
                    .close_session_best_effort(DEFAULT_SESSION_CLOSE_TIMEOUT)
                    .await;
                session.shutdown().await;
            });
        }
    }
}

/// Drained sessions and pooled processes returned by [`AcpSessionSupervisor::begin_recycle_all`].
pub(crate) struct RecycleHandle {
    sessions: Vec<Arc<AcpSession>>,
    shared_processes: Vec<Arc<SharedAcpProcess>>,
    initializing_transports: Vec<AcpTransport>,
}

impl RecycleHandle {
    pub(crate) async fn finish(self) {
        for transport in self.initializing_transports {
            transport.close().await;
        }
        for process in self.shared_processes {
            process.terminate(true).await;
        }
        for session in self.sessions {
            session.shutdown().await;
        }
    }
}

/// Manages ACP subprocesses for active ADS sessions/threads (either 1:1 per-session isolation
/// or opt-in pooled shared processes for compatible drivers like Antigravity) with idle TTL
/// reclamation and automatic `session/resume` / `session/load` re-attachment on subsequent turns.
pub struct AcpSessionSupervisor {
    driver: Arc<dyn AcpDriver>,
    permission_handler: Arc<dyn PermissionHandler>,
    config: AcpSupervisorConfig,
    entries: StdMutex<HashMap<String, ManagedSessionEntry>>,
    shared_pool: Arc<SharedProcessPool>,
    epoch: AtomicU64,
    shutdown_tx: watch::Sender<bool>,
}

impl Drop for AcpSessionSupervisor {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl AcpSessionSupervisor {
    pub fn new(
        driver: Arc<dyn AcpDriver>,
        permission_handler: Arc<dyn PermissionHandler>,
        config: AcpSupervisorConfig,
    ) -> Arc<Self> {
        Self::with_shared_timeouts(
            driver,
            permission_handler,
            config,
            SHARED_SESSION_CLOSE_TIMEOUT,
            SHARED_SESSION_RELEASE_TIMEOUT,
        )
    }

    pub fn with_shared_timeouts(
        driver: Arc<dyn AcpDriver>,
        permission_handler: Arc<dyn PermissionHandler>,
        config: AcpSupervisorConfig,
        shared_close_timeout: Duration,
        shared_release_timeout: Duration,
    ) -> Arc<Self> {
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let supervisor = Arc::new(Self {
            driver,
            permission_handler,
            config: config.clone(),
            entries: StdMutex::new(HashMap::new()),
            shared_pool: SharedProcessPool::new(shared_close_timeout, shared_release_timeout),
            epoch: AtomicU64::new(0),
            shutdown_tx,
        });

        if !config.idle_ttl.is_zero() && !config.reap_interval.is_zero() {
            let weak = Arc::downgrade(&supervisor);
            let reap_interval = config.reap_interval;
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(reap_interval);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                ticker.tick().await;
                loop {
                    tokio::select! {
                        _ = ticker.tick() => {
                            let Some(supervisor) = weak.upgrade() else {
                                return;
                            };
                            let _ = supervisor.reap_idle_once().await;
                        }
                        changed = shutdown_rx.changed() => {
                            if changed.is_err() || *shutdown_rx.borrow() {
                                return;
                            }
                        }
                    }
                }
            });
        }

        supervisor
    }

    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Counts distinct live underlying ACP processes currently managed by this supervisor
    /// (including any still-draining pooled processes). Multiple sessions sharing one pooled
    /// process count as `1`.
    pub fn active_process_count(&self) -> usize {
        let mut dedicated_ids = HashSet::new();
        let mut shared_ids = HashSet::new();
        {
            let entries = self.entries.lock().expect("supervisor entries lock");
            for entry in entries.values() {
                let Some(session) = entry.session.as_ref() else {
                    continue;
                };
                if session.transport().is_closed() {
                    continue;
                }
                match session.process_identity() {
                    ProcessIdentity::Dedicated(id) => {
                        dedicated_ids.insert(id);
                    }
                    ProcessIdentity::Shared(id) => {
                        shared_ids.insert(id);
                    }
                }
            }
        }
        for id in self.shared_pool.live_process_ids() {
            shared_ids.insert(id);
        }
        dedicated_ids.len() + shared_ids.len()
    }

    /// Counts live non-closed logical ACP sessions currently cached by this supervisor.
    pub fn active_session_count(&self) -> usize {
        self.entries
            .lock()
            .expect("supervisor entries lock")
            .values()
            .filter(|entry| {
                entry
                    .session
                    .as_ref()
                    .is_some_and(|session| !session.is_closed())
            })
            .count()
    }

    pub fn known_session_id(&self, session_key: &str) -> Option<String> {
        self.entries
            .lock()
            .expect("supervisor entries lock")
            .get(session_key)
            .and_then(|entry| entry.acp_session_id.clone())
    }

    pub fn active_pid(&self, session_key: &str) -> Option<u32> {
        self.entries
            .lock()
            .expect("supervisor entries lock")
            .get(session_key)
            .and_then(|entry| entry.session.as_ref())
            .filter(|session| !session.is_closed())
            .and_then(|session| session.transport().pid())
    }

    /// Returns whether a live, non-closed ACP session is currently cached for `session_key`.
    pub fn has_live_session(&self, session_key: &str) -> bool {
        self.entries
            .lock()
            .expect("supervisor entries lock")
            .get(session_key)
            .is_some_and(|entry| {
                entry
                    .session
                    .as_ref()
                    .is_some_and(|session| !session.is_closed())
            })
    }

    /// Returns whether the currently cached live session for `session_key` runs on a pooled
    /// shared subprocess (`false` when dedicated 1:1 or not live).
    pub fn is_session_shared(&self, session_key: &str) -> bool {
        self.entries
            .lock()
            .expect("supervisor entries lock")
            .get(session_key)
            .and_then(|entry| entry.session.as_ref())
            .is_some_and(|session| !session.is_closed() && session.is_shared())
    }

    pub async fn run_turn(
        &self,
        session_request: SupervisedSessionRequest,
        prompt_request: AcpPromptRequest,
    ) -> AcpResult<SupervisedTurnResult> {
        self.run_turn_with_prompt(session_request, |_| prompt_request)
            .await
    }

    /// Runs a single supervised turn, deferring `AcpPromptRequest` construction until
    /// `spawn_and_attach` determines the concrete `SessionAttachMode` (e.g. `ReusedLive`,
    /// `Resumed`, `Loaded`, `CreatedNew`, or `CreatedAfterResumeFallback`).
    pub async fn run_turn_with_prompt<F>(
        &self,
        session_request: SupervisedSessionRequest,
        build_prompt: F,
    ) -> AcpResult<SupervisedTurnResult>
    where
        F: FnOnce(SessionAttachMode) -> AcpPromptRequest,
    {
        if *self.shutdown_tx.borrow() {
            return Err(AcpError::Cancelled);
        }
        let session_key = session_request.session_key.trim().to_string();
        let session_lock = {
            let mut entries = self.entries.lock().expect("supervisor entries lock");
            let entry = entries
                .entry(session_key.clone())
                .or_insert_with(ManagedSessionEntry::new);
            Arc::clone(&entry.session_lock)
        };
        let _guard = session_lock.lock().await;
        if *self.shutdown_tx.borrow() {
            return Err(AcpError::Cancelled);
        }

        let (existing_live, saved_session_id, turn_epoch) = {
            let mut entries = self.entries.lock().expect("supervisor entries lock");
            if *self.shutdown_tx.borrow() {
                return Err(AcpError::Cancelled);
            }
            let turn_epoch = self.epoch.load(Ordering::Acquire);
            if session_request
                .expected_epoch
                .is_some_and(|expected| expected != turn_epoch)
            {
                return Err(AcpError::Cancelled);
            }
            let entry = entries
                .entry(session_key.clone())
                .or_insert_with(ManagedSessionEntry::new);
            entry.in_flight = true;
            let existing = entry.session.clone().filter(|session| !session.is_closed());
            if existing.is_none() {
                entry.session = None;
            }
            let saved = entry
                .acp_session_id
                .clone()
                .or_else(|| session_request.preferred_session_id.clone());
            (existing, saved, turn_epoch)
        };

        // RAII guard ensures `in_flight` is cleared even if this future is cancelled/dropped.
        let mut in_flight_guard = InFlightGuard {
            entries: &self.entries,
            epoch: &self.epoch,
            turn_epoch,
            session_key: session_key.clone(),
            session: existing_live.clone(),
            fresh_uncommitted: false,
        };

        let (session, attach_mode, replayed_events) = match existing_live {
            Some(session) => (session, SessionAttachMode::ReusedLive, Vec::new()),
            None => {
                self.spawn_and_attach(&session_request, saved_session_id.as_deref())
                    .await?
            }
        };

        let is_fresh = attach_mode.is_fresh_session();
        // Verify neither terminal shutdown nor a concurrent `recycle_all` occurred while
        // spawning/attaching, under the same `entries` lock that `recycle_all` / `shutdown_all`
        // use to advance state and drain sessions.
        let cancelled_during_attach = {
            let mut entries = self.entries.lock().expect("supervisor entries lock");
            if *self.shutdown_tx.borrow() || self.epoch.load(Ordering::Acquire) != turn_epoch {
                true
            } else {
                if let Some(entry) = entries.get_mut(&session_key) {
                    if is_fresh {
                        // Never expose a newly created `acp_session_id` until its first turn
                        // actually executes or completes.
                        entry.acp_session_id = None;
                    } else {
                        entry.acp_session_id = session.session_id();
                    }
                    entry.session = Some(Arc::clone(&session));
                }
                false
            }
        };

        if cancelled_during_attach {
            if is_fresh {
                let _ = session
                    .close_session_best_effort(DEFAULT_SESSION_CLOSE_TIMEOUT)
                    .await;
            }
            session.shutdown().await;
            return Err(AcpError::Cancelled);
        }

        in_flight_guard.session = Some(Arc::clone(&session));
        in_flight_guard.fresh_uncommitted = is_fresh;

        let prompt_request = build_prompt(attach_mode);
        let turn_result = session.prompt(prompt_request).await;
        if is_fresh {
            if session.has_executed_prompt() {
                let mut entries = self.entries.lock().expect("supervisor entries lock");
                if self.epoch.load(Ordering::Acquire) == turn_epoch
                    && let Some(entry) = entries.get_mut(&session_key)
                    && entry
                        .session
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &session))
                {
                    entry.acp_session_id = session.session_id();
                }
                in_flight_guard.fresh_uncommitted = false;
            } else {
                // A freshly created session failed or cancelled before any turn progress:
                // drop it from supervisor state without retaining its unused ID, send
                // best-effort `session/close`, and tear down the subprocess.
                {
                    let mut entries = self.entries.lock().expect("supervisor entries lock");
                    if let Some(entry) = entries.get_mut(&session_key)
                        && entry
                            .session
                            .as_ref()
                            .is_some_and(|current| Arc::ptr_eq(current, &session))
                    {
                        entry.session = None;
                        entry.acp_session_id = None;
                    }
                }
                in_flight_guard.fresh_uncommitted = false;
                let _ = session
                    .close_session_best_effort(DEFAULT_SESSION_CLOSE_TIMEOUT)
                    .await;
                session.shutdown().await;
            }
        }
        drop(in_flight_guard);

        let turn = turn_result?;
        Ok(SupervisedTurnResult {
            attach_mode,
            replayed_events,
            turn,
        })
    }

    /// Reclaims idle sessions whose `last_active_at` exceeds `config.idle_ttl`.
    /// Preserves each session's `acp_session_id` so the next turn re-attaches via `session/resume`.
    pub async fn reap_idle_once(&self) -> usize {
        let now = Instant::now();
        let candidates: Vec<(String, Arc<Mutex<()>>)> = {
            let entries = self.entries.lock().expect("supervisor entries lock");
            entries
                .iter()
                .filter(|(_, entry)| {
                    !entry.in_flight
                        && entry.session.is_some()
                        && now.saturating_duration_since(entry.last_active_at)
                            >= self.config.idle_ttl
                })
                .map(|(key, entry)| (key.clone(), Arc::clone(&entry.session_lock)))
                .collect()
        };

        let mut reclaimed = 0usize;
        for (key, session_lock) in candidates {
            let Ok(_guard) = session_lock.try_lock() else {
                continue;
            };
            let to_close = {
                let entries = self.entries.lock().expect("supervisor entries lock");
                let Some(entry) = entries.get(&key) else {
                    continue;
                };
                if entry.in_flight
                    || Instant::now().saturating_duration_since(entry.last_active_at)
                        < self.config.idle_ttl
                {
                    None
                } else {
                    entry.session.clone()
                }
            };
            if let Some(session) = to_close {
                session.shutdown().await;
                let mut entries = self.entries.lock().expect("supervisor entries lock");
                if let Some(entry) = entries.get_mut(&key)
                    && entry
                        .session
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &session))
                {
                    entry.session = None;
                }
                reclaimed += 1;
            }
        }
        reclaimed
    }

    pub async fn shutdown_session(&self, session_key: &str) {
        self.shutdown_session_inner(session_key, false).await;
    }

    /// Shuts down the active subprocess and forgets any cached `acp_session_id` so the next
    /// turn starts from a fresh `session/new` (used after inactivity timeout or corruption).
    pub async fn discard_session(&self, session_key: &str) {
        self.shutdown_session_inner(session_key, true).await;
    }

    async fn shutdown_session_inner(&self, session_key: &str, clear_session_id: bool) {
        let session_lock = {
            let entries = self.entries.lock().expect("supervisor entries lock");
            entries
                .get(session_key)
                .map(|entry| Arc::clone(&entry.session_lock))
        };
        let Some(session_lock) = session_lock else {
            return;
        };
        let _guard = session_lock.lock().await;
        let session = {
            let entries = self.entries.lock().expect("supervisor entries lock");
            entries
                .get(session_key)
                .and_then(|entry| entry.session.clone())
        };
        if let Some(session) = session {
            session.shutdown().await;
            let mut entries = self.entries.lock().expect("supervisor entries lock");
            if let Some(entry) = entries.get_mut(session_key) {
                if entry
                    .session
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &session))
                {
                    entry.session = None;
                }
                if clear_session_id {
                    entry.acp_session_id = None;
                }
            }
        } else if clear_session_id {
            let mut entries = self.entries.lock().expect("supervisor entries lock");
            if let Some(entry) = entries.get_mut(session_key) {
                entry.acp_session_id = None;
            }
        }
    }

    /// Atomically advances the recycle epoch, drains all currently live sessions and pooled
    /// shared processes, and optionally clears cached session IDs without marking the supervisor
    /// terminally shut down. Callers must await [`RecycleHandle::finish`] on the returned handle.
    pub(crate) fn begin_recycle_all(&self, clear_session_ids: bool) -> RecycleHandle {
        let mut entries = self.entries.lock().expect("supervisor entries lock");
        self.epoch.fetch_add(1, Ordering::AcqRel);
        let (shared_processes, initializing_transports) = self.shared_pool.begin_drain_all();
        let sessions = entries
            .values_mut()
            .filter_map(|entry| {
                if clear_session_ids {
                    entry.acp_session_id = None;
                }
                entry.session.take()
            })
            .collect();
        RecycleHandle {
            sessions,
            shared_processes,
            initializing_transports,
        }
    }

    /// Shuts down all currently live subprocesses (and optionally clears cached session IDs)
    /// without marking the supervisor as terminally shut down. The background idle reaper
    /// remains active and subsequent turns spawn fresh subprocesses cleanly.
    pub async fn recycle_all(&self, clear_session_ids: bool) {
        self.begin_recycle_all(clear_session_ids).finish().await;
    }

    /// Permanently shuts down the supervisor, stops its idle reaper, closes all live
    /// subprocesses, and rejects all future turns with [`AcpError::Cancelled`].
    pub async fn shutdown_all(&self) {
        let recycle = {
            let mut entries = self.entries.lock().expect("supervisor entries lock");
            let _ = self.shutdown_tx.send(true);
            let (shared_processes, initializing_transports) = self.shared_pool.begin_drain_all();
            let sessions = entries
                .values_mut()
                .filter_map(|entry| entry.session.take())
                .collect();
            RecycleHandle {
                sessions,
                shared_processes,
                initializing_transports,
            }
        };
        recycle.finish().await;
    }

    async fn create_session(
        &self,
        launch_ctx: &AcpLaunchContext,
        session_ctx: &AcpSessionContext,
    ) -> AcpResult<Arc<AcpSession>> {
        if self.driver.supports_shared_process(launch_ctx, session_ctx) {
            let launch_spec = self.driver.shared_launch_spec(launch_ctx)?;
            let client_capabilities = self
                .driver
                .client_capabilities(self.config.session.client_capabilities.clone());
            let init_request = InitializeRequest {
                protocol_version: ACP_PROTOCOL_VERSION,
                client_capabilities: client_capabilities.clone(),
                client_info: Some(self.config.session.client_info.clone()),
            };
            let caps_val = serde_json::to_value(&client_capabilities).unwrap();
            let info_val = serde_json::to_value(&self.config.session.client_info).unwrap();
            let key = SharedProcessKey::build(
                self.driver.id(),
                &launch_spec,
                &caps_val,
                &info_val,
                &session_ctx.mcp_servers,
            );
            let driver_for_stdout = Arc::clone(&self.driver);
            let interceptor: StdoutLineInterceptor =
                Arc::new(move |line| driver_for_stdout.intercept_non_json_stdout_line(line));
            let outcome = self
                .shared_pool
                .connect_or_spawn(
                    key,
                    &launch_spec,
                    self.config.session.transport.clone(),
                    Some(interceptor),
                    self.driver.as_ref(),
                    serde_json::to_value(init_request).unwrap(),
                    self.config
                        .session
                        .transport
                        .effective_lifecycle_rpc_timeout(),
                )
                .await?;
            return match outcome {
                ConnectOutcome::Shared(conn) => Ok(AcpSession::from_shared_connection(
                    conn,
                    Arc::clone(&self.driver),
                    Arc::clone(&self.permission_handler),
                    self.config.session.clone(),
                )),
                ConnectOutcome::Dedicated {
                    transport,
                    initialize,
                } => Ok(AcpSession::from_initialized_transport(
                    transport,
                    *initialize,
                    Arc::clone(&self.driver),
                    Arc::clone(&self.permission_handler),
                    self.config.session.clone(),
                )
                .await),
            };
        }

        AcpSession::spawn(
            Arc::clone(&self.driver),
            launch_ctx,
            Arc::clone(&self.permission_handler),
            self.config.session.clone(),
        )
        .await
    }

    async fn spawn_and_attach(
        &self,
        request: &SupervisedSessionRequest,
        saved_session_id: Option<&str>,
    ) -> AcpResult<(Arc<AcpSession>, SessionAttachMode, Vec<AcpStreamEvent>)> {
        let launch_ctx = AcpLaunchContext {
            session_key: request.session_key.clone(),
            workspace_root: request.workspace_root.clone(),
            working_directory: request.working_directory.clone(),
            env: request.env.clone(),
        };
        let session_ctx = AcpSessionContext {
            session_key: request.session_key.clone(),
            workspace_root: request.workspace_root.clone(),
            working_directory: request.working_directory.clone(),
            mcp_servers: request.mcp_servers.clone(),
        };

        let session = self.create_session(&launch_ctx, &session_ctx).await?;

        let init = match session.initialize().await {
            Ok(init) => init,
            Err(error) => {
                session.shutdown().await;
                return Err(error);
            }
        };

        let supports_resume = init.agent_capabilities.supports_resume();
        let supports_load = init.agent_capabilities.supports_load_session();

        if let Some(saved_id) = saved_session_id.filter(|id| !id.trim().is_empty()) {
            if !supports_resume && !supports_load {
                if !self.config.fallback_to_new_on_resume_error {
                    session.shutdown().await;
                    return Err(AcpError::UnsupportedCapability(
                        "session/resume or session/load".to_string(),
                    ));
                }
                return self.fallback_to_new(session, &session_ctx).await;
            }

            let attempt_load_first = (request.prefer_load || !supports_resume) && supports_load;

            if attempt_load_first {
                match session.load_session(saved_id, &session_ctx, None).await {
                    Ok(loaded) => {
                        return Ok((session, SessionAttachMode::Loaded, loaded.replayed_events));
                    }
                    Err(error) => {
                        return self
                            .handle_resume_or_load_error(session, &launch_ctx, &session_ctx, error)
                            .await;
                    }
                }
            } else {
                match session.resume_session(saved_id, &session_ctx).await {
                    Ok(_) => return Ok((session, SessionAttachMode::Resumed, Vec::new())),
                    Err(error) => {
                        if is_method_not_found(&error) && supports_load && !session.is_closed() {
                            match session.load_session(saved_id, &session_ctx, None).await {
                                Ok(loaded) => {
                                    return Ok((
                                        session,
                                        SessionAttachMode::Loaded,
                                        loaded.replayed_events,
                                    ));
                                }
                                Err(load_error) => {
                                    return self
                                        .handle_resume_or_load_error(
                                            session,
                                            &launch_ctx,
                                            &session_ctx,
                                            load_error,
                                        )
                                        .await;
                                }
                            }
                        }
                        return self
                            .handle_resume_or_load_error(session, &launch_ctx, &session_ctx, error)
                            .await;
                    }
                }
            }
        }

        if let Err(error) = session.new_session(&session_ctx).await {
            session.shutdown().await;
            return Err(error);
        }
        Ok((session, SessionAttachMode::CreatedNew, Vec::new()))
    }

    async fn handle_resume_or_load_error(
        &self,
        session: Arc<AcpSession>,
        launch_ctx: &AcpLaunchContext,
        session_ctx: &AcpSessionContext,
        error: AcpError,
    ) -> AcpResult<(Arc<AcpSession>, SessionAttachMode, Vec<AcpStreamEvent>)> {
        if !self.config.fallback_to_new_on_resume_error
            || error.is_auth_required()
            || error.is_verification_required()
        {
            session.shutdown().await;
            return Err(error);
        }
        if error.is_timeout() || session.is_closed() || is_transport_or_closed(&error) {
            // A timed-out or abruptly closed `session/resume` / `session/load` leaves the
            // subprocess either busy on a stale request or already terminated. Recycle it once
            // and open a fresh session so a stale saved session ID never traps or fails the lane.
            return self
                .respawn_fallback_to_new(session, launch_ctx, session_ctx)
                .await;
        }
        match session.new_session(session_ctx).await {
            Ok(_) => Ok((
                session,
                SessionAttachMode::CreatedAfterResumeFallback,
                Vec::new(),
            )),
            Err(new_error)
                if !new_error.is_auth_required()
                    && !new_error.is_verification_required()
                    && (session.is_closed() || is_transport_or_closed(&new_error)) =>
            {
                self.respawn_fallback_to_new(session, launch_ctx, session_ctx)
                    .await
            }
            Err(new_error) => {
                session.shutdown().await;
                Err(new_error)
            }
        }
    }

    async fn respawn_fallback_to_new(
        &self,
        stale_session: Arc<AcpSession>,
        launch_ctx: &AcpLaunchContext,
        session_ctx: &AcpSessionContext,
    ) -> AcpResult<(Arc<AcpSession>, SessionAttachMode, Vec<AcpStreamEvent>)> {
        stale_session.shutdown().await;
        let fresh = self.create_session(launch_ctx, session_ctx).await?;
        if let Err(init_error) = fresh.initialize().await {
            fresh.shutdown().await;
            return Err(init_error);
        }
        self.fallback_to_new(fresh, session_ctx).await
    }

    async fn fallback_to_new(
        &self,
        session: Arc<AcpSession>,
        session_ctx: &AcpSessionContext,
    ) -> AcpResult<(Arc<AcpSession>, SessionAttachMode, Vec<AcpStreamEvent>)> {
        if let Err(new_error) = session.new_session(session_ctx).await {
            session.shutdown().await;
            return Err(new_error);
        }
        Ok((
            session,
            SessionAttachMode::CreatedAfterResumeFallback,
            Vec::new(),
        ))
    }
}

fn is_method_not_found(error: &AcpError) -> bool {
    matches!(error, AcpError::Rpc(details) if details.code == -32601)
}

fn is_transport_or_closed(error: &AcpError) -> bool {
    matches!(error, AcpError::Closed { .. } | AcpError::Transport(_))
}
