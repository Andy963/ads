use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;

use ads_contract::time::now_unix_millis;
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, oneshot, watch};

use crate::bridge::{is_subagent_tool_call, parse_agy_spawn_json_from_text};
use crate::driver::{AcpDriver, AcpLaunchSpec};
use crate::error::{AcpError, AcpResult};
use crate::protocol::{
    ACP_PROTOCOL_VERSION, InitializeResponse, JsonRpcId, SessionCloseParams, ToolCallInfo,
    is_terminal_tool_call_status,
};
use crate::transport::{
    AcpTransport, AcpTransportConfig, PendingRpc, ServerRequestFuture, ServerRequestHandler,
    StdoutLineInterceptor, Subscription,
};

/// Bounded timeout for `session/close` when detaching a single session from a shared process
/// that still serves sibling sessions.
pub const SHARED_SESSION_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Bounded wait when reopening a `sessionId` still held by a closing or abandoned connection.
pub const SHARED_SESSION_RELEASE_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_UNCLAIMED_UPDATES: usize = 128;
const MAX_UNCLAIMED_PERM_REQUESTS: usize = 64;
const MAX_TRACKED_SUBAGENT_TOOLS_PER_SESSION: usize = 256;
const JSON_RPC_INVALID_PARAMS: i64 = -32602;
const JSON_RPC_RESOURCE_NOT_FOUND: i64 = -32002;

type UpdateHandler = Arc<dyn Fn(Value, String) + Send + Sync>;
type CloseHandler = Arc<dyn Fn(AcpError) + Send + Sync>;

/// Canonical identity of an underlying ACP subprocess used to count distinct live OS processes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum ProcessIdentity {
    Dedicated(String),
    Shared(u64),
}

/// Outcome of [`SharedProcessPool::connect_or_spawn`]. Agents that advertise `session/close`
/// share a pooled [`SharedConnection`]; agents that do not advertise `session/close` degrade
/// to a true 1:1 dedicated [`AcpTransport`] with its already-completed [`InitializeResponse`].
pub(crate) enum ConnectOutcome {
    Shared(Arc<SharedConnection>),
    Dedicated {
        transport: AcpTransport,
        initialize: Box<InitializeResponse>,
    },
}

/// Canonical pooling key. Two sessions may share a pooled subprocess only when every field matches.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SharedProcessKey {
    pub driver_id: String,
    pub binary: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub clear_env: bool,
    pub client_capabilities_json: String,
    pub client_info_json: String,
    pub mcp_servers_json: Vec<String>,
}

impl SharedProcessKey {
    pub fn build(
        driver_id: &str,
        launch_spec: &AcpLaunchSpec,
        client_capabilities: &Value,
        client_info: &Value,
        mcp_servers: &[Value],
    ) -> Self {
        let mut env: Vec<(String, String)> = launch_spec
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        env.sort();
        let mut mcp_servers_json: Vec<String> = mcp_servers.iter().map(canonical_json).collect();
        mcp_servers_json.sort();
        Self {
            driver_id: driver_id.to_string(),
            binary: launch_spec.binary.clone(),
            args: launch_spec.args.clone(),
            env,
            clear_env: launch_spec.clear_env,
            client_capabilities_json: canonical_json(client_capabilities),
            client_info_json: canonical_json(client_info),
            mcp_servers_json,
        }
    }
}

/// Returns `true` if a JSON-serialized ACP MCP server descriptor spawns a stdio command server.
/// `agy` keeps stdio command MCP servers alive until the process exits rather than `session/close`,
/// so sessions requesting one must use a dedicated subprocess.
pub fn is_command_mcp_server(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|obj| obj.contains_key("command"))
}

pub(crate) fn canonical_json(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by_key(|(a, _)| *a);
            let parts: Vec<String> = entries
                .into_iter()
                .map(|(k, v)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_string()),
                        canonical_json(v)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

struct SessionOwnership {
    conn_id: u64,
    released_tx: watch::Sender<bool>,
}

struct UnclaimedPermissionRequest {
    session_id: String,
    params: Value,
    method: String,
    rpc_id: JsonRpcId,
    responder: oneshot::Sender<AcpResult<Value>>,
}

struct SharedConnectionState {
    closed: AtomicBool,
    disconnect_started: AtomicBool,
    disconnect_done_tx: watch::Sender<bool>,
    last_io_activity_ms: Arc<AtomicI64>,
    /// Serializes buffered-flush vs live `session/update` delivery on this connection so wire
    /// FIFO order is strictly preserved. Lock order invariant: when both locks are taken,
    /// `update_delivery_lock` is ALWAYS acquired BEFORE `SharedProcessState` (never vice versa).
    update_delivery_lock: StdMutex<()>,
    update_handler: StdMutex<Option<UpdateHandler>>,
    permission_handler: StdMutex<Option<ServerRequestHandler>>,
    close_handler: StdMutex<Option<CloseHandler>>,
}

impl SharedConnectionState {
    fn new() -> Self {
        let (disconnect_done_tx, _) = watch::channel(false);
        Self {
            closed: AtomicBool::new(false),
            disconnect_started: AtomicBool::new(false),
            disconnect_done_tx,
            last_io_activity_ms: Arc::new(AtomicI64::new(now_unix_millis())),
            update_delivery_lock: StdMutex::new(()),
            update_handler: StdMutex::new(None),
            permission_handler: StdMutex::new(None),
            close_handler: StdMutex::new(None),
        }
    }

    fn touch_activity(&self) {
        self.last_io_activity_ms
            .store(now_unix_millis(), Ordering::Release);
    }
}

struct SharedProcessState {
    accepting: bool,
    terminated: bool,
    termination_error: Option<AcpError>,
    initialized: InitializeResponse,
    authenticated: HashSet<String>,
    next_conn_id: u64,
    connections: HashMap<u64, Arc<SharedConnectionState>>,
    conn_in_flight_opens: HashMap<u64, Vec<watch::Receiver<bool>>>,
    owners: HashMap<String, SessionOwnership>,
    /// Sessions newly claimed in an open helper task whose buffered early frames must remain
    /// queued in strict FIFO order until `AcpSession` commits `session_id` and flushes them.
    buffering_until_flush: HashSet<String>,
    child_to_parent: HashMap<String, String>,
    /// Per-session active subagent-spawning `toolCallId`s so ordinary tool calls (e.g. `read_file`
    /// printing JSON containing a sibling's conversationId) can never register child links.
    subagent_tool_call_ids: HashMap<String, HashSet<String>>,
    in_flight_opens: usize,
    unclaimed_updates: VecDeque<(String, Value)>,
    unclaimed_perms: VecDeque<UnclaimedPermissionRequest>,
}

impl SharedProcessState {
    fn new(initialized: InitializeResponse) -> Self {
        Self {
            accepting: true,
            terminated: false,
            termination_error: None,
            initialized,
            authenticated: HashSet::new(),
            next_conn_id: 1,
            connections: HashMap::new(),
            conn_in_flight_opens: HashMap::new(),
            owners: HashMap::new(),
            buffering_until_flush: HashSet::new(),
            child_to_parent: HashMap::new(),
            subagent_tool_call_ids: HashMap::new(),
            in_flight_opens: 0,
            unclaimed_updates: VecDeque::new(),
            unclaimed_perms: VecDeque::new(),
        }
    }

    fn resolve_owner(&self, session_id: &str) -> Option<(u64, String, Arc<SharedConnectionState>)> {
        if let Some(ownership) = self.owners.get(session_id)
            && let Some(conn) = self.connections.get(&ownership.conn_id)
        {
            return Some((ownership.conn_id, session_id.to_string(), Arc::clone(conn)));
        }
        if let Some(parent_id) = self.child_to_parent.get(session_id)
            && let Some(ownership) = self.owners.get(parent_id)
            && let Some(conn) = self.connections.get(&ownership.conn_id)
        {
            return Some((ownership.conn_id, parent_id.clone(), Arc::clone(conn)));
        }
        None
    }

    fn belongs_to_root(&self, candidate_sid: &str, root_session_id: &str) -> bool {
        candidate_sid == root_session_id
            || self
                .child_to_parent
                .get(candidate_sid)
                .is_some_and(|parent| parent == root_session_id)
    }

    fn insert_owner_locked(&mut self, session_id: String, conn_id: u64) {
        // Clear any stale child mapping so a top-level session is never shadowed.
        self.child_to_parent.remove(&session_id);
        self.owners.insert(
            session_id,
            SessionOwnership {
                conn_id,
                released_tx: watch::channel(false).0,
            },
        );
    }

    fn release_session_locked(
        &mut self,
        conn_id: u64,
        session_id: &str,
    ) -> Vec<UnclaimedPermissionRequest> {
        let should_remove = self
            .owners
            .get(session_id)
            .is_some_and(|owner| owner.conn_id == conn_id);
        if !should_remove {
            return Vec::new();
        }
        if let Some(owner) = self.owners.remove(session_id) {
            let _ = owner.released_tx.send(true);
        }
        self.buffering_until_flush.remove(session_id);
        self.subagent_tool_call_ids.remove(session_id);

        // Drop any buffered updates and reject any buffered permissions for this released session
        // (and its child subagents) before clearing `child_to_parent`.
        let mut rejected_perms = Vec::new();
        let mut remaining_updates = VecDeque::with_capacity(self.unclaimed_updates.len());
        while let Some((sid, params)) = self.unclaimed_updates.pop_front() {
            if !self.belongs_to_root(&sid, session_id) {
                remaining_updates.push_back((sid, params));
            }
        }
        self.unclaimed_updates = remaining_updates;

        let mut remaining_perms = VecDeque::with_capacity(self.unclaimed_perms.len());
        while let Some(req) = self.unclaimed_perms.pop_front() {
            if self.belongs_to_root(&req.session_id, session_id) {
                rejected_perms.push(req);
            } else {
                remaining_perms.push_back(req);
            }
        }
        self.unclaimed_perms = remaining_perms;

        self.child_to_parent
            .retain(|_, parent| parent != session_id);
        rejected_perms
    }

    fn register_child_links_locked(
        &mut self,
        root_session_id: &str,
        update_value: &Value,
    ) -> (Vec<Value>, Vec<UnclaimedPermissionRequest>) {
        let child_ids = self.extract_scoped_child_session_ids_locked(root_session_id, update_value);
        if child_ids.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let mut newly_registered = Vec::new();
        for child_id in child_ids {
            if child_id == root_session_id
                || self.owners.contains_key(&child_id)
                || self.child_to_parent.contains_key(&child_id)
            {
                // Never overwrite an existing top-level owner or another parent's active child link.
                continue;
            }
            self.child_to_parent
                .insert(child_id.clone(), root_session_id.to_string());
            newly_registered.push(child_id);
        }
        if newly_registered.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let newly_set: HashSet<String> = newly_registered.into_iter().collect();
        let mut matched_updates = Vec::new();
        let mut remaining_updates = VecDeque::with_capacity(self.unclaimed_updates.len());
        while let Some((sid, params)) = self.unclaimed_updates.pop_front() {
            if newly_set.contains(&sid) {
                matched_updates.push(params);
            } else {
                remaining_updates.push_back((sid, params));
            }
        }
        self.unclaimed_updates = remaining_updates;

        let mut matched_perms = Vec::new();
        let mut remaining_perms = VecDeque::with_capacity(self.unclaimed_perms.len());
        while let Some(req) = self.unclaimed_perms.pop_front() {
            if newly_set.contains(&req.session_id) {
                matched_perms.push(req);
            } else {
                remaining_perms.push_back(req);
            }
        }
        self.unclaimed_perms = remaining_perms;
        (matched_updates, matched_perms)
    }

    fn extract_scoped_child_session_ids_locked(
        &mut self,
        root_session_id: &str,
        update: &Value,
    ) -> Vec<String> {
        let Some(obj) = update.as_object() else {
            return Vec::new();
        };
        let kind = obj
            .get("sessionUpdate")
            .or_else(|| obj.get("session_update"))
            .and_then(Value::as_str)
            .unwrap_or_default();

        if kind == "tool_call" || kind == "tool_call_update" {
            let Ok(tool_call) = serde_json::from_value::<ToolCallInfo>(update.clone()) else {
                return Vec::new();
            };
            let tool_id = tool_call.tool_call_id.trim();
            let looks_like_subagent = is_subagent_tool_call(&tool_call)
                || tool_call
                    .title
                    .as_deref()
                    .is_some_and(is_run_subagent_title);
            let is_tracked = !tool_id.is_empty()
                && self
                    .subagent_tool_call_ids
                    .get(root_session_id)
                    .is_some_and(|set| set.contains(tool_id));

            if looks_like_subagent && !tool_id.is_empty() {
                let tracked = self
                    .subagent_tool_call_ids
                    .entry(root_session_id.to_string())
                    .or_default();
                if tracked.len() < MAX_TRACKED_SUBAGENT_TOOLS_PER_SESSION {
                    tracked.insert(tool_id.to_string());
                }
            }
            if !looks_like_subagent && !is_tracked {
                return Vec::new();
            }
            let ids = extract_spawn_ids_from_tool_update(obj);
            if is_terminal_tool_call_status(tool_call.status.as_deref())
                && !tool_id.is_empty()
                && let Some(tracked) = self.subagent_tool_call_ids.get_mut(root_session_id)
            {
                tracked.remove(tool_id);
            }
            return ids;
        }

        extract_child_session_ids_from_non_tool_update(kind, obj)
    }

    fn drain_unclaimed_for_opened_locked(
        &mut self,
        opened_session_id: &str,
    ) -> (
        Vec<Value>,
        Vec<UnclaimedPermissionRequest>,
        Vec<UnclaimedPermissionRequest>,
    ) {
        self.buffering_until_flush.remove(opened_session_id);

        // Preserve FIFO order while registering any child links discovered in buffered updates
        // so early child updates buffered behind a parent spawn frame also flush in order.
        let mut matched_updates = Vec::new();
        let mut pending_updates = std::mem::take(&mut self.unclaimed_updates);
        let mut remaining_updates = VecDeque::with_capacity(pending_updates.len());
        while let Some((sid, params)) = pending_updates.pop_front() {
            if self.belongs_to_root(&sid, opened_session_id) {
                if let Some(update_val) = params.get("update") {
                    self.extract_and_link_children_without_drain_locked(
                        opened_session_id,
                        update_val,
                    );
                }
                matched_updates.push(params);
            } else {
                remaining_updates.push_back((sid, params));
            }
        }
        self.unclaimed_updates = remaining_updates;

        let mut matched_perms = Vec::new();
        let mut reject_perms = Vec::new();
        let pending_perms = std::mem::take(&mut self.unclaimed_perms);
        let mut remaining_perms = VecDeque::with_capacity(pending_perms.len());
        for req in pending_perms {
            if self.belongs_to_root(&req.session_id, opened_session_id) {
                matched_perms.push(req);
            } else if self.in_flight_opens > 0 || self.resolve_owner(&req.session_id).is_some() {
                remaining_perms.push_back(req);
            } else {
                reject_perms.push(req);
            }
        }
        self.unclaimed_perms = remaining_perms;
        (matched_updates, matched_perms, reject_perms)
    }

    fn extract_and_link_children_without_drain_locked(
        &mut self,
        root_session_id: &str,
        update_value: &Value,
    ) {
        let child_ids = self.extract_scoped_child_session_ids_locked(root_session_id, update_value);
        for child_id in child_ids {
            if child_id == root_session_id
                || self.owners.contains_key(&child_id)
                || self.child_to_parent.contains_key(&child_id)
            {
                continue;
            }
            self.child_to_parent
                .insert(child_id, root_session_id.to_string());
        }
    }

    fn drain_unmatched_perms_if_no_opens_locked(&mut self) -> Vec<UnclaimedPermissionRequest> {
        if self.in_flight_opens > 0 {
            return Vec::new();
        }
        let pending_perms = std::mem::take(&mut self.unclaimed_perms);
        let mut keep = VecDeque::with_capacity(pending_perms.len());
        let mut reject = Vec::new();
        for req in pending_perms {
            // Preserve buffered permission requests whose session already has a live owner
            // (awaiting `flush_unclaimed_for_session`) and only reject genuinely unowned ones.
            if self.resolve_owner(&req.session_id).is_some() {
                keep.push_back(req);
            } else {
                reject.push(req);
            }
        }
        self.unclaimed_perms = keep;
        reject
    }
}

enum SharedTransportSub {
    Notification(&'static str, Subscription),
    ServerRequest(&'static str, Subscription),
    Close(Subscription),
}

pub(crate) struct SharedAcpProcess {
    id: u64,
    key: SharedProcessKey,
    transport: AcpTransport,
    state: Arc<StdMutex<SharedProcessState>>,
    terminated_tx: watch::Sender<bool>,
    auth_mutex: AsyncMutex<()>,
    pool: Weak<SharedProcessPool>,
    subscriptions: StdMutex<Vec<SharedTransportSub>>,
    close_timeout: Duration,
    release_timeout: Duration,
}

impl SharedAcpProcess {
    async fn new(
        id: u64,
        key: SharedProcessKey,
        transport: AcpTransport,
        initialized: InitializeResponse,
        pool: Weak<SharedProcessPool>,
        close_timeout: Duration,
        release_timeout: Duration,
    ) -> Arc<Self> {
        let (terminated_tx, _) = watch::channel(transport.is_closed());
        let process = Arc::new(Self {
            id,
            key,
            transport: transport.clone(),
            state: Arc::new(StdMutex::new(SharedProcessState::new(initialized))),
            terminated_tx,
            auth_mutex: AsyncMutex::new(()),
            pool,
            subscriptions: StdMutex::new(Vec::new()),
            close_timeout,
            release_timeout,
        });

        // Register transport handlers capturing ONLY Weak<SharedAcpProcess> so no reference
        // cycle exists between TransportInner and SharedAcpProcess.
        let weak_for_update = Arc::downgrade(&process);
        let update_sub = transport
            .on_notification("session/update", move |params, method| {
                if let Some(proc) = weak_for_update.upgrade() {
                    proc.route_session_update(params, method);
                }
            })
            .await;

        let weak_for_perm = Arc::downgrade(&process);
        let perm_sub = transport
            .on_server_request(
                "session/request_permission",
                move |params, method, rpc_id| {
                    let weak_for_perm = weak_for_perm.clone();
                    async move {
                        let Some(proc) = weak_for_perm.upgrade() else {
                            return Err(unowned_session_rpc_error());
                        };
                        proc.route_permission_request(params, method, rpc_id).await
                    }
                },
            )
            .await;

        let weak_for_close = Arc::downgrade(&process);
        let close_sub = transport
            .on_close(move |error| {
                if let Some(proc) = weak_for_close.upgrade() {
                    proc.handle_transport_closed(error);
                }
            })
            .await;

        {
            let mut subs = process
                .subscriptions
                .lock()
                .expect("shared transport subscriptions lock");
            subs.push(SharedTransportSub::Notification(
                "session/update",
                update_sub,
            ));
            subs.push(SharedTransportSub::ServerRequest(
                "session/request_permission",
                perm_sub,
            ));
            subs.push(SharedTransportSub::Close(close_sub));
        }

        if transport.is_closed() {
            process.handle_transport_closed(transport.closed_error());
        }

        process
    }

    pub(crate) fn is_live(&self) -> bool {
        !self.transport.is_closed()
    }

    fn is_terminated(&self) -> bool {
        self.transport.is_closed() || self.state.lock().expect("shared process state").terminated
    }

    fn termination_error_or_transport(&self) -> AcpError {
        if let Some(err) = self
            .state
            .lock()
            .expect("shared process state")
            .termination_error
            .clone()
        {
            return err;
        }
        self.transport.closed_error()
    }

    fn evict_from_pool(&self) {
        if let Some(pool) = self.pool.upgrade() {
            pool.evict_active_if_matches(&self.key, self.id);
        }
    }

    fn mark_not_accepting(&self) {
        {
            let mut state = self.state.lock().expect("shared process state");
            state.accepting = false;
        }
        self.evict_from_pool();
    }

    fn try_attach(self: &Arc<Self>) -> Option<Arc<SharedConnection>> {
        if self.transport.is_closed() {
            return None;
        }
        let mut state = self.state.lock().expect("shared process state");
        if !state.accepting || state.terminated {
            return None;
        }
        let conn_id = state.next_conn_id;
        state.next_conn_id = state.next_conn_id.saturating_add(1);
        let conn_state = Arc::new(SharedConnectionState::new());
        state.connections.insert(conn_id, Arc::clone(&conn_state));
        Some(Arc::new(SharedConnection {
            conn_id,
            process: Arc::clone(self),
            conn_state,
        }))
    }

    fn attach_initial(self: &Arc<Self>, keep_accepting: bool) -> Arc<SharedConnection> {
        let mut state = self.state.lock().expect("shared process state");
        let conn_id = state.next_conn_id;
        state.next_conn_id = state.next_conn_id.saturating_add(1);
        let conn_state = Arc::new(SharedConnectionState::new());
        state.connections.insert(conn_id, Arc::clone(&conn_state));
        state.accepting = keep_accepting;
        Arc::new(SharedConnection {
            conn_id,
            process: Arc::clone(self),
            conn_state,
        })
    }

    fn route_session_update(&self, params: Value, method: String) {
        // Drop malformed `session/update` notifications lacking a non-empty `sessionId` rather
        // than broadcasting them across siblings and falsely refreshing sibling liveness.
        let Some(session_id) = params
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            return;
        };

        let routed = {
            let mut state = self.state.lock().expect("shared process state");
            if let Some((_conn_id, root_sid, conn)) = state.resolve_owner(&session_id) {
                if state.buffering_until_flush.contains(&root_sid) {
                    if state.unclaimed_updates.len() >= MAX_UNCLAIMED_UPDATES {
                        state.unclaimed_updates.pop_front();
                    }
                    state
                        .unclaimed_updates
                        .push_back((session_id, params.clone()));
                    None
                } else {
                    let (flushed_updates, flushed_perms) = match params.get("update") {
                        Some(update_val) => {
                            state.register_child_links_locked(&root_sid, update_val)
                        }
                        None => (Vec::new(), Vec::new()),
                    };
                    let update_handler = conn
                        .update_handler
                        .lock()
                        .expect("conn update handler")
                        .clone();
                    let perm_handler = conn
                        .permission_handler
                        .lock()
                        .expect("conn perm handler")
                        .clone();
                    Some((
                        conn,
                        update_handler,
                        perm_handler,
                        flushed_updates,
                        flushed_perms,
                    ))
                }
            } else {
                if state.in_flight_opens > 0 || !state.owners.is_empty() {
                    if state.unclaimed_updates.len() >= MAX_UNCLAIMED_UPDATES {
                        state.unclaimed_updates.pop_front();
                    }
                    state
                        .unclaimed_updates
                        .push_back((session_id, params.clone()));
                }
                None
            }
        };

        if let Some((conn, update_handler, perm_handler, flushed_updates, flushed_perms)) = routed {
            {
                let _delivery_guard = conn
                    .update_delivery_lock
                    .lock()
                    .expect("conn update delivery lock");
                conn.touch_activity();
                if let Some(handler) = update_handler {
                    handler(params, method.clone());
                    for extra in flushed_updates {
                        handler(extra, method.clone());
                    }
                }
            }
            for req in flushed_perms {
                dispatch_unclaimed_permission(
                    req,
                    perm_handler.clone(),
                    Arc::clone(&conn.last_io_activity_ms),
                );
            }
        }
    }

    fn route_permission_request(
        &self,
        params: Value,
        method: String,
        rpc_id: JsonRpcId,
    ) -> ServerRequestFuture {
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        enum RouteDecision {
            Direct(Arc<AtomicI64>, ServerRequestHandler),
            Wait(oneshot::Receiver<AcpResult<Value>>),
            Reject,
        }

        let decision = {
            let mut state = self.state.lock().expect("shared process state");
            if let Some(sid) = session_id.as_deref() {
                if let Some((_conn_id, root_sid, conn)) = state.resolve_owner(sid) {
                    if state.buffering_until_flush.contains(&root_sid) {
                        if state.unclaimed_perms.len() >= MAX_UNCLAIMED_PERM_REQUESTS
                            && let Some(evicted) = state.unclaimed_perms.pop_front()
                        {
                            let _ = evicted.responder.send(Err(unowned_session_rpc_error()));
                        }
                        let (tx, rx) = oneshot::channel();
                        state.unclaimed_perms.push_back(UnclaimedPermissionRequest {
                            session_id: sid.to_string(),
                            params: params.clone(),
                            method: method.clone(),
                            rpc_id: rpc_id.clone(),
                            responder: tx,
                        });
                        RouteDecision::Wait(rx)
                    } else if let Some(handler) = conn
                        .permission_handler
                        .lock()
                        .expect("conn perm handler")
                        .clone()
                    {
                        RouteDecision::Direct(Arc::clone(&conn.last_io_activity_ms), handler)
                    } else {
                        RouteDecision::Reject
                    }
                } else if state.in_flight_opens > 0 {
                    if state.unclaimed_perms.len() >= MAX_UNCLAIMED_PERM_REQUESTS
                        && let Some(evicted) = state.unclaimed_perms.pop_front()
                    {
                        let _ = evicted.responder.send(Err(unowned_session_rpc_error()));
                    }
                    let (tx, rx) = oneshot::channel();
                    state.unclaimed_perms.push_back(UnclaimedPermissionRequest {
                        session_id: sid.to_string(),
                        params: params.clone(),
                        method: method.clone(),
                        rpc_id: rpc_id.clone(),
                        responder: tx,
                    });
                    RouteDecision::Wait(rx)
                } else {
                    RouteDecision::Reject
                }
            } else {
                RouteDecision::Reject
            }
        };

        Box::pin(async move {
            match decision {
                RouteDecision::Direct(activity, handler) => {
                    activity.store(now_unix_millis(), Ordering::Release);
                    handler(params, method, rpc_id).await
                }
                RouteDecision::Wait(rx) => rx
                    .await
                    .unwrap_or_else(|_| Err(unowned_session_rpc_error())),
                RouteDecision::Reject => Err(unowned_session_rpc_error()),
            }
        })
    }

    fn handle_transport_closed(&self, error: AcpError) {
        self.evict_from_pool();
        let (close_handlers, unclaimed_perms, released_waiters) = {
            let mut state = self.state.lock().expect("shared process state");
            state.accepting = false;
            state.terminated = true;
            if state.termination_error.is_none() {
                state.termination_error = Some(error.clone());
            }
            let connections: Vec<Arc<SharedConnectionState>> =
                state.connections.drain().map(|(_, conn)| conn).collect();
            state.conn_in_flight_opens.clear();
            let mut close_handlers = Vec::with_capacity(connections.len());
            for conn in connections {
                conn.closed.store(true, Ordering::Release);
                *conn.update_handler.lock().expect("conn update handler") = None;
                *conn.permission_handler.lock().expect("conn perm handler") = None;
                if let Some(cb) = conn
                    .close_handler
                    .lock()
                    .expect("conn close handler")
                    .take()
                {
                    close_handlers.push(cb);
                }
                let _ = conn.disconnect_done_tx.send(true);
            }
            let released_waiters: Vec<watch::Sender<bool>> = state
                .owners
                .drain()
                .map(|(_, owner)| owner.released_tx)
                .collect();
            state.buffering_until_flush.clear();
            state.child_to_parent.clear();
            state.subagent_tool_call_ids.clear();
            state.unclaimed_updates.clear();
            let unclaimed_perms: Vec<UnclaimedPermissionRequest> =
                state.unclaimed_perms.drain(..).collect();
            (close_handlers, unclaimed_perms, released_waiters)
        };
        let _ = self.terminated_tx.send(true);
        for waiter in released_waiters {
            let _ = waiter.send(true);
        }
        for req in unclaimed_perms {
            let _ = req.responder.send(Err(unowned_session_rpc_error()));
        }
        for cb in close_handlers {
            cb(error.clone());
        }
    }

    /// Terminates the underlying shared OS subprocess immediately and notifies all attached
    /// connections and release waiters. When `graceful` is `false`, escalates without marking
    /// `graceful_close_requested` so collateral sibling turns fail with retryable
    /// `AcpError::Closed { graceful: false, .. }`.
    pub(crate) async fn terminate(&self, graceful: bool) {
        self.evict_from_pool();
        let error = if self.transport.is_closed() {
            self.transport.closed_error()
        } else {
            AcpError::Closed {
                exit_code: graceful.then_some(0),
                graceful,
                stderr_tail: self.transport.stderr_tail(),
            }
        };
        let (effective_graceful, close_handlers, unclaimed_perms, released_waiters) = {
            let mut state = self.state.lock().expect("shared process state");
            state.accepting = false;
            state.terminated = true;
            if state.termination_error.is_none() {
                state.termination_error = Some(error.clone());
            }
            let effective_graceful = matches!(
                state.termination_error,
                Some(AcpError::Closed { graceful: true, .. })
            );
            let connections: Vec<Arc<SharedConnectionState>> =
                state.connections.drain().map(|(_, conn)| conn).collect();
            state.conn_in_flight_opens.clear();
            let mut close_handlers = Vec::with_capacity(connections.len());
            for conn in connections {
                conn.closed.store(true, Ordering::Release);
                *conn.update_handler.lock().expect("conn update handler") = None;
                *conn.permission_handler.lock().expect("conn perm handler") = None;
                if let Some(cb) = conn
                    .close_handler
                    .lock()
                    .expect("conn close handler")
                    .take()
                {
                    close_handlers.push(cb);
                }
                let _ = conn.disconnect_done_tx.send(true);
            }
            let released_waiters: Vec<watch::Sender<bool>> = state
                .owners
                .drain()
                .map(|(_, owner)| owner.released_tx)
                .collect();
            state.buffering_until_flush.clear();
            state.child_to_parent.clear();
            state.subagent_tool_call_ids.clear();
            state.unclaimed_updates.clear();
            let unclaimed_perms: Vec<UnclaimedPermissionRequest> =
                state.unclaimed_perms.drain(..).collect();
            (
                effective_graceful,
                close_handlers,
                unclaimed_perms,
                released_waiters,
            )
        };
        let _ = self.terminated_tx.send(true);
        for waiter in released_waiters {
            let _ = waiter.send(true);
        }
        for req in unclaimed_perms {
            let _ = req.responder.send(Err(unowned_session_rpc_error()));
        }
        for cb in close_handlers {
            cb(error.clone());
        }
        let subs = std::mem::take(
            &mut *self
                .subscriptions
                .lock()
                .expect("shared transport subscriptions lock"),
        );
        for sub in subs {
            match sub {
                SharedTransportSub::Notification(method, token) => {
                    self.transport.off_notification(method, token).await;
                }
                SharedTransportSub::ServerRequest(method, token) => {
                    self.transport.off_server_request(method, token).await;
                }
                SharedTransportSub::Close(token) => {
                    self.transport.off_close(token).await;
                }
            }
        }
        if effective_graceful {
            self.transport.close().await;
        } else {
            self.transport.close_ungraceful().await;
        }
    }
}

struct OpenInFlightGuard {
    process: Arc<SharedAcpProcess>,
    settled_tx: watch::Sender<bool>,
    active: bool,
}

impl OpenInFlightGuard {
    /// Atomically verifies the connection and shared process are still open and registers an
    /// in-flight open handle under the single `process.state` lock so concurrent `disconnect()`
    /// cannot race past it.
    fn try_new(
        process: Arc<SharedAcpProcess>,
        conn_id: u64,
        conn_state: &SharedConnectionState,
    ) -> Option<Self> {
        let (settled_tx, settled_rx) = watch::channel(false);
        {
            let mut state = process.state.lock().expect("shared process state");
            if state.terminated
                || conn_state.closed.load(Ordering::Acquire)
                || !state.connections.contains_key(&conn_id)
            {
                return None;
            }
            state.in_flight_opens = state.in_flight_opens.saturating_add(1);
            let opens = state.conn_in_flight_opens.entry(conn_id).or_default();
            opens.retain(|rx| !*rx.borrow());
            opens.push(settled_rx);
        }
        Some(Self {
            process,
            settled_tx,
            active: true,
        })
    }

    fn finish(mut self) -> Vec<UnclaimedPermissionRequest> {
        self.active = false;
        let reject_perms = {
            let mut state = self.process.state.lock().expect("shared process state");
            state.in_flight_opens = state.in_flight_opens.saturating_sub(1);
            state.drain_unmatched_perms_if_no_opens_locked()
        };
        let _ = self.settled_tx.send(true);
        reject_perms
    }
}

impl Drop for OpenInFlightGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let reject_perms = {
            let mut state = self.process.state.lock().expect("shared process state");
            state.in_flight_opens = state.in_flight_opens.saturating_sub(1);
            state.drain_unmatched_perms_if_no_opens_locked()
        };
        let _ = self.settled_tx.send(true);
        for req in reject_perms {
            let _ = req.responder.send(Err(unowned_session_rpc_error()));
        }
    }
}

/// Logical per-session connection multiplexed onto a [`SharedAcpProcess`].
pub(crate) struct SharedConnection {
    conn_id: u64,
    process: Arc<SharedAcpProcess>,
    conn_state: Arc<SharedConnectionState>,
}

impl Drop for SharedConnection {
    fn drop(&mut self) {
        if !self.conn_state.disconnect_started.load(Ordering::Acquire) {
            let process = Arc::clone(&self.process);
            let conn_id = self.conn_id;
            let conn_state = Arc::clone(&self.conn_state);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    disconnect_connection_inner(process, conn_id, conn_state, None).await;
                });
            } else {
                conn_state.closed.store(true, Ordering::Release);
                let _ = conn_state.disconnect_done_tx.send(true);
            }
        }
    }
}

impl SharedConnection {
    pub(crate) fn process_id(&self) -> u64 {
        self.process.id
    }

    pub(crate) fn raw_transport(&self) -> &AcpTransport {
        &self.process.transport
    }

    pub(crate) fn pid(&self) -> Option<u32> {
        self.process.transport.pid()
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.conn_state.closed.load(Ordering::Acquire) || self.process.is_terminated()
    }

    pub(crate) fn closed_error(&self) -> AcpError {
        if let Some(err) = self
            .process
            .state
            .lock()
            .expect("shared process state")
            .termination_error
            .clone()
        {
            return err;
        }
        if self.process.transport.is_closed() {
            self.process.transport.closed_error()
        } else {
            AcpError::Closed {
                exit_code: Some(0),
                graceful: true,
                stderr_tail: None,
            }
        }
    }

    pub(crate) fn io_activity_handle(&self) -> Arc<AtomicI64> {
        Arc::clone(&self.conn_state.last_io_activity_ms)
    }

    pub(crate) fn cached_initialize(&self) -> InitializeResponse {
        self.process
            .state
            .lock()
            .expect("shared process state")
            .initialized
            .clone()
    }

    pub(crate) fn set_update_handler<F>(&self, handler: F)
    where
        F: Fn(Value, String) + Send + Sync + 'static,
    {
        *self
            .conn_state
            .update_handler
            .lock()
            .expect("conn update handler") = Some(Arc::new(handler));
    }

    pub(crate) fn set_permission_handler<F, Fut>(&self, handler: F)
    where
        F: Fn(Value, String, JsonRpcId) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = AcpResult<Value>> + Send + 'static,
    {
        let boxed: ServerRequestHandler =
            Arc::new(move |params, method, id| Box::pin(handler(params, method, id)));
        *self
            .conn_state
            .permission_handler
            .lock()
            .expect("conn perm handler") = Some(boxed);
    }

    pub(crate) fn set_close_handler<F>(&self, handler: F)
    where
        F: Fn(AcpError) + Send + Sync + 'static,
    {
        *self
            .conn_state
            .close_handler
            .lock()
            .expect("conn close handler") = Some(Arc::new(handler));
    }

    pub(crate) fn clear_handlers(&self) {
        *self
            .conn_state
            .update_handler
            .lock()
            .expect("conn update handler") = None;
        *self
            .conn_state
            .permission_handler
            .lock()
            .expect("conn perm handler") = None;
        *self
            .conn_state
            .close_handler
            .lock()
            .expect("conn close handler") = None;
    }

    pub(crate) async fn authenticate(&self, method_id: &str) -> AcpResult<Value> {
        if self.is_closed() {
            return Err(self.closed_error());
        }
        let _auth_guard = self.process.auth_mutex.lock().await;
        if self.is_closed() {
            return Err(self.closed_error());
        }
        if self
            .process
            .state
            .lock()
            .expect("shared process state")
            .authenticated
            .contains(method_id)
        {
            return Ok(json!({}));
        }
        let result = self
            .process
            .transport
            .request("authenticate", json!({ "methodId": method_id }), None)
            .await;
        match result {
            Ok(value) => {
                self.conn_state.touch_activity();
                self.process
                    .state
                    .lock()
                    .expect("shared process state")
                    .authenticated
                    .insert(method_id.to_string());
                Ok(value)
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn invalidate_auth_cache(&self) {
        self.process
            .state
            .lock()
            .expect("shared process state")
            .authenticated
            .clear();
    }

    /// Sends `session/new` while keeping the underlying `PendingRpc` alive in a helper task even
    /// if the caller times out or drops its future, so any late `sessionId` is cleanly claimed
    /// and closed rather than orphaned inside the shared process.
    pub(crate) async fn open_session_new(
        &self,
        params: Value,
        timeout: Duration,
    ) -> AcpResult<Value> {
        let Some(open_guard) =
            OpenInFlightGuard::try_new(Arc::clone(&self.process), self.conn_id, &self.conn_state)
        else {
            return Err(self.closed_error());
        };
        let pending = self
            .process
            .transport
            .start_request("session/new", params)
            .await?;

        let (result_tx, result_rx) = oneshot::channel();
        let process = Arc::clone(&self.process);
        let conn_id = self.conn_id;
        let conn_state = Arc::clone(&self.conn_state);
        tokio::spawn(async move {
            let result = pending.wait(Some(Duration::ZERO)).await;
            let reject_perms = match &result {
                Ok(value) => {
                    let opened_sid = value
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    if let Some(sid) = opened_sid {
                        let mut state = process.state.lock().expect("shared process state");
                        if !state.terminated {
                            state.insert_owner_locked(sid.clone(), conn_id);
                            if !conn_state.closed.load(Ordering::Acquire) {
                                // Keep newly arriving frames in FIFO order behind any early
                                // buffered frames until `AcpSession::new_session` commits
                                // `session_id` and flushes them.
                                state.buffering_until_flush.insert(sid);
                            }
                        }
                    }
                    open_guard.finish()
                }
                Err(_) => open_guard.finish(),
            };
            for req in reject_perms {
                let _ = req.responder.send(Err(unowned_session_rpc_error()));
            }
            if result.is_ok() {
                conn_state.touch_activity();
            }
            let _ = result_tx.send(result);
        });

        await_open_oneshot(
            "session/new",
            result_rx,
            timeout,
            &self.process,
            &self.conn_state,
        )
        .await
    }

    /// Flushes any early `session/update` or `session/request_permission` frames buffered while
    /// `session/new` (or a canonicalized `session/resume`/`session/load`) was in flight, called
    /// immediately after `AcpSession` commits its `session_id`.
    pub(crate) fn flush_unclaimed_for_session(&self, session_id: &str) {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return;
        }
        let (matched_updates, matched_perms, reject_perms, update_handler, perm_handler) = {
            // Acquire `update_delivery_lock` BEFORE `process.state` (matching lock-order
            // invariant) so live `route_session_update` frames arriving after we clear
            // `buffering_until_flush` wait until all buffered updates finish delivering in FIFO order.
            let _delivery_guard = self
                .conn_state
                .update_delivery_lock
                .lock()
                .expect("conn update delivery lock");
            let (updates, perms, rejects, update_handler, perm_handler) = {
                let mut state = self.process.state.lock().expect("shared process state");
                let (updates, perms, rejects) = state.drain_unclaimed_for_opened_locked(session_id);
                let update_handler = self
                    .conn_state
                    .update_handler
                    .lock()
                    .expect("conn update handler")
                    .clone();
                let perm_handler = self
                    .conn_state
                    .permission_handler
                    .lock()
                    .expect("conn perm handler")
                    .clone();
                (updates, perms, rejects, update_handler, perm_handler)
            };
            if !updates.is_empty() {
                self.conn_state.touch_activity();
                if let Some(handler) = update_handler.as_ref() {
                    for params in &updates {
                        handler(params.clone(), "session/update".to_string());
                    }
                }
            }
            (updates, perms, rejects, update_handler, perm_handler)
        };
        let _ = (matched_updates, update_handler);
        for req in reject_perms {
            let _ = req.responder.send(Err(unowned_session_rpc_error()));
        }
        for req in matched_perms {
            dispatch_unclaimed_permission(
                req,
                perm_handler.clone(),
                Arc::clone(&self.conn_state.last_io_activity_ms),
            );
        }
    }

    /// Claims ownership of `session_id` (waiting for any prior closing/abandoned owner up to
    /// `release_timeout`) before issuing `session/resume` or `session/load`.
    pub(crate) async fn open_session_existing(
        &self,
        method: &'static str,
        session_id: &str,
        params: Value,
        timeout: Duration,
    ) -> AcpResult<Value> {
        if self.is_closed() {
            return Err(self.closed_error());
        }
        let claimed_fresh = self.claim_session(session_id).await?;
        let Some(open_guard) =
            OpenInFlightGuard::try_new(Arc::clone(&self.process), self.conn_id, &self.conn_state)
        else {
            if claimed_fresh {
                self.release_session(session_id);
            }
            return Err(self.closed_error());
        };
        let pending = match self.process.transport.start_request(method, params).await {
            Ok(pending) => pending,
            Err(error) => {
                if claimed_fresh {
                    self.release_session(session_id);
                }
                let rejects = open_guard.finish();
                for req in rejects {
                    let _ = req.responder.send(Err(unowned_session_rpc_error()));
                }
                return Err(error);
            }
        };

        let (result_tx, result_rx) = oneshot::channel();
        let process = Arc::clone(&self.process);
        let conn_id = self.conn_id;
        let conn_state = Arc::clone(&self.conn_state);
        let sid_owned = session_id.to_string();
        tokio::spawn(async move {
            let result = pending.wait(Some(Duration::ZERO)).await;
            let mut released_perms = Vec::new();
            match &result {
                Ok(value) => {
                    conn_state.touch_activity();
                    // If the agent resolved an alternate canonical sessionId, transfer ownership
                    // and buffer early frames for the resolved ID until committed & flushed.
                    if let Some(resolved) = value
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && *s != sid_owned)
                    {
                        let mut state = process.state.lock().expect("shared process state");
                        if !state.terminated {
                            if claimed_fresh {
                                released_perms
                                    .extend(state.release_session_locked(conn_id, &sid_owned));
                            }
                            state.insert_owner_locked(resolved.to_string(), conn_id);
                            if !conn_state.closed.load(Ordering::Acquire) {
                                state.buffering_until_flush.insert(resolved.to_string());
                            }
                        }
                    }
                }
                Err(_) => {
                    if claimed_fresh {
                        let mut state = process.state.lock().expect("shared process state");
                        released_perms.extend(state.release_session_locked(conn_id, &sid_owned));
                    }
                }
            }
            let rejects = open_guard.finish();
            for req in released_perms.into_iter().chain(rejects) {
                let _ = req.responder.send(Err(unowned_session_rpc_error()));
            }
            let _ = result_tx.send(result);
        });

        await_open_oneshot(method, result_rx, timeout, &self.process, &self.conn_state).await
    }

    async fn claim_session(&self, session_id: &str) -> AcpResult<bool> {
        let deadline = tokio::time::Instant::now() + self.process.release_timeout;
        loop {
            let wait_rx = {
                let mut state = self.process.state.lock().expect("shared process state");
                if state.terminated || self.conn_state.closed.load(Ordering::Acquire) {
                    return Err(self.closed_error());
                }
                if let Some(existing) = state.owners.get(session_id) {
                    if existing.conn_id == self.conn_id {
                        return Ok(false);
                    }
                    Some(existing.released_tx.subscribe())
                } else {
                    state.insert_owner_locked(session_id.to_string(), self.conn_id);
                    return Ok(true);
                }
            };
            if let Some(mut rx) = wait_rx {
                let mut term_rx = self.process.terminated_tx.subscribe();
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                let timed_out = if remaining.is_zero() {
                    true
                } else {
                    tokio::time::timeout(remaining, async {
                        tokio::select! {
                            _ = rx.wait_for(|&released| released) => {}
                            _ = term_rx.wait_for(|&terminated| terminated) => {}
                        }
                    })
                    .await
                    .is_err()
                };
                if timed_out {
                    let accepting = self
                        .process
                        .state
                        .lock()
                        .expect("shared process state")
                        .accepting;
                    if !accepting {
                        // Process was already poisoned while waiting on an abandoned open:
                        // surface a timeout so supervisor respawns onto a fresh process.
                        return Err(AcpError::Timeout {
                            method: "session/claim".to_string(),
                            timeout: self.process.release_timeout,
                        });
                    }
                    return Err(AcpError::rpc(
                        "session/claim",
                        JSON_RPC_INVALID_PARAMS,
                        "Another client has this session open",
                        None,
                    ));
                }
            }
        }
    }

    pub(crate) fn release_session(&self, session_id: &str) {
        let rejected = {
            let mut state = self.process.state.lock().expect("shared process state");
            state.release_session_locked(self.conn_id, session_id)
        };
        for req in rejected {
            let _ = req.responder.send(Err(unowned_session_rpc_error()));
        }
    }

    pub(crate) async fn start_request(&self, method: &str, params: Value) -> AcpResult<PendingRpc> {
        if self.is_closed() {
            return Err(self.closed_error());
        }
        self.process.transport.start_request(method, params).await
    }

    pub(crate) async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> AcpResult<Value> {
        if self.is_closed() {
            return Err(self.closed_error());
        }
        let closing_session_id = (method == "session/close")
            .then(|| {
                params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .flatten();

        let result = self
            .process
            .transport
            .request(method, params, timeout)
            .await;
        match &result {
            Ok(_) => {
                self.conn_state.touch_activity();
                if let Some(sid) = closing_session_id.as_deref() {
                    self.release_session(sid);
                }
            }
            Err(error) => {
                if error.is_auth_required() {
                    self.invalidate_auth_cache();
                }
                if let Some(sid) = closing_session_id.as_deref()
                    && is_resource_not_found_error(error)
                {
                    self.release_session(sid);
                }
            }
        }
        result
    }

    pub(crate) async fn notify(&self, method: &str, params: Value) -> AcpResult<()> {
        if self.is_closed() {
            return Err(self.closed_error());
        }
        self.process.transport.notify(method, params).await
    }

    pub(crate) async fn disconnect(&self, cancel_session_id: Option<String>) {
        disconnect_connection_inner(
            Arc::clone(&self.process),
            self.conn_id,
            Arc::clone(&self.conn_state),
            cancel_session_id,
        )
        .await;
    }
}

async fn await_open_oneshot(
    method: &str,
    result_rx: oneshot::Receiver<AcpResult<Value>>,
    timeout: Duration,
    process: &Arc<SharedAcpProcess>,
    conn_state: &Arc<SharedConnectionState>,
) -> AcpResult<Value> {
    let closed_err = || {
        if let Some(err) = process
            .state
            .lock()
            .expect("shared process state")
            .termination_error
            .clone()
        {
            return err;
        }
        if process.transport.is_closed() {
            process.transport.closed_error()
        } else {
            AcpError::Closed {
                exit_code: Some(0),
                graceful: true,
                stderr_tail: None,
            }
        }
    };
    if timeout.is_zero() {
        let res = result_rx.await.unwrap_or_else(|_| Err(closed_err()));
        return if conn_state.closed.load(Ordering::Acquire) {
            Err(closed_err())
        } else {
            res
        };
    }
    match tokio::time::timeout(timeout, result_rx).await {
        Ok(Ok(res)) => {
            if conn_state.closed.load(Ordering::Acquire) {
                Err(closed_err())
            } else {
                res
            }
        }
        Ok(Err(_)) => Err(closed_err()),
        Err(_) => {
            // An open RPC exceeded its lifecycle timeout: stop routing new sessions or
            // respawn fallbacks onto this process while leaving healthy siblings intact.
            process.mark_not_accepting();
            Err(AcpError::Timeout {
                method: method.to_string(),
                timeout,
            })
        }
    }
}

async fn disconnect_connection_inner(
    process: Arc<SharedAcpProcess>,
    conn_id: u64,
    conn_state: Arc<SharedConnectionState>,
    cancel_session_id: Option<String>,
) {
    if conn_state
        .disconnect_started
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        let mut done_rx = conn_state.disconnect_done_tx.subscribe();
        let _ = done_rx.wait_for(|&done| done).await;
        return;
    }

    if let Some(sid) = cancel_session_id.filter(|s| !s.trim().is_empty())
        && !process.is_terminated()
    {
        let _ = process
            .transport
            .notify("session/cancel", json!({ "sessionId": sid }))
            .await;
    }

    let (is_last, pending_opens, rejected_unflushed_perms) = {
        let mut state = process.state.lock().expect("shared process state");
        conn_state.closed.store(true, Ordering::Release);
        *conn_state
            .update_handler
            .lock()
            .expect("conn update handler") = None;
        *conn_state
            .permission_handler
            .lock()
            .expect("conn perm handler") = None;
        *conn_state.close_handler.lock().expect("conn close handler") = None;
        state.connections.remove(&conn_id);

        // Immediately reject any buffered permission requests belonging to this disconnecting
        // connection's unflushed sessions so the agent never stalls waiting for approval before
        // `session/close`.
        let conn_owned_sids: Vec<String> = state
            .owners
            .iter()
            .filter(|(_, owner)| owner.conn_id == conn_id)
            .map(|(sid, _)| sid.clone())
            .collect();
        for sid in &conn_owned_sids {
            state.buffering_until_flush.remove(sid);
        }
        let mut rejected_perms = Vec::new();
        let pending_perms = std::mem::take(&mut state.unclaimed_perms);
        let mut remaining_perms = VecDeque::with_capacity(pending_perms.len());
        for req in pending_perms {
            if conn_owned_sids
                .iter()
                .any(|root| state.belongs_to_root(&req.session_id, root))
            {
                rejected_perms.push(req);
            } else {
                remaining_perms.push_back(req);
            }
        }
        state.unclaimed_perms = remaining_perms;

        let is_last = state.connections.is_empty();
        if is_last {
            state.accepting = false;
        }
        let pending_opens: Vec<watch::Receiver<bool>> = state
            .conn_in_flight_opens
            .remove(&conn_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|rx| !*rx.borrow())
            .collect();
        (is_last, pending_opens, rejected_perms)
    };

    for req in rejected_unflushed_perms {
        let _ = req.responder.send(Err(unowned_session_rpc_error()));
    }

    if is_last || process.is_terminated() {
        let graceful = !process.is_terminated();
        process.terminate(graceful).await;
        let _ = conn_state.disconnect_done_tx.send(true);
        return;
    }

    let detach_cleanup = !pending_opens.is_empty();
    let cleanup_task = async move {
        if !pending_opens.is_empty() {
            let wait_opens = async {
                for mut rx in pending_opens {
                    let mut term_rx = process.terminated_tx.subscribe();
                    tokio::select! {
                        _ = rx.wait_for(|&settled| settled) => {}
                        _ = term_rx.wait_for(|&terminated| terminated) => break,
                    }
                }
            };
            tokio::pin!(wait_opens);
            if tokio::time::timeout(process.release_timeout, &mut wait_opens)
                .await
                .is_err()
            {
                // The shared process is stuck on an open request. Poison it so new sessions and
                // retries spawn a fresh process without disturbing healthy siblings, then keep
                // waiting for the stuck request or process exit before releasing ownership.
                process.mark_not_accepting();
                wait_opens.await;
            }
        }

        let owned_sessions: Vec<String> = {
            let state = process.state.lock().expect("shared process state");
            state
                .owners
                .iter()
                .filter(|(_, owner)| owner.conn_id == conn_id)
                .map(|(sid, _)| sid.clone())
                .collect()
        };

        if !owned_sessions.is_empty() && !process.is_terminated() {
            let close_all = async {
                let mut all_confirmed = true;
                for sid in &owned_sessions {
                    if process.is_terminated() {
                        break;
                    }
                    let params = serde_json::to_value(SessionCloseParams {
                        session_id: sid.clone(),
                    })
                    .unwrap();
                    let res = process
                        .transport
                        .request("session/close", params, Some(process.close_timeout))
                        .await;
                    let confirmed = match res {
                        Ok(_) => true,
                        Err(ref err) if is_resource_not_found_error(err) => true,
                        Err(_) if process.is_terminated() => true,
                        Err(_) => false,
                    };
                    if !confirmed {
                        all_confirmed = false;
                        break;
                    }
                }
                all_confirmed
            };
            let mut term_rx = process.terminated_tx.subscribe();
            let confirmed = tokio::select! {
                _ = term_rx.wait_for(|&terminated| terminated) => true,
                res = tokio::time::timeout(process.close_timeout, close_all) => res.unwrap_or(false),
            };
            if !confirmed && !process.is_terminated() {
                eprintln!(
                    "[ads-acp] shared ACP agent did not close session(s) cleanly; terminating shared process pid={:?}",
                    process.transport.pid()
                );
                process.terminate(false).await;
            }
        }

        let (should_terminate_empty, rejected_perms) = {
            let mut state = process.state.lock().expect("shared process state");
            let mut rejected = Vec::new();
            for sid in &owned_sessions {
                rejected.extend(state.release_session_locked(conn_id, sid));
            }
            let empty = if state.connections.is_empty() && !state.terminated {
                state.accepting = false;
                true
            } else {
                false
            };
            (empty, rejected)
        };
        for req in rejected_perms {
            let _ = req.responder.send(Err(unowned_session_rpc_error()));
        }
        if should_terminate_empty {
            process.terminate(true).await;
        }
    };

    if detach_cleanup {
        tokio::spawn(cleanup_task);
    } else {
        cleanup_task.await;
    }
    let _ = conn_state.disconnect_done_tx.send(true);
}

struct InitializingTransportGuard {
    pool: Arc<SharedProcessPool>,
    process_id: u64,
    defused: bool,
}

impl InitializingTransportGuard {
    fn defuse(&mut self) {
        self.defused = true;
    }
}

impl Drop for InitializingTransportGuard {
    fn drop(&mut self) {
        if self.defused {
            return;
        }
        let transport = self
            .pool
            .state
            .lock()
            .expect("shared pool state lock")
            .initializing_transports
            .get(&self.process_id)
            .cloned();
        if let Some(transport) = transport {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let pool = Arc::clone(&self.pool);
                let process_id = self.process_id;
                handle.spawn(async move {
                    transport.close().await;
                    pool.state
                        .lock()
                        .expect("shared pool state lock")
                        .initializing_transports
                        .remove(&process_id);
                });
            } else {
                self.pool
                    .state
                    .lock()
                    .expect("shared pool state lock")
                    .initializing_transports
                    .remove(&self.process_id);
            }
        }
    }
}

struct SharedPoolState {
    generation: u64,
    active_by_key: HashMap<SharedProcessKey, Arc<SharedAcpProcess>>,
    live_processes: HashMap<u64, Weak<SharedAcpProcess>>,
    initializing_transports: HashMap<u64, AcpTransport>,
}

/// Manages pooled [`SharedAcpProcess`] instances for a single [`crate::AcpSessionSupervisor`].
pub(crate) struct SharedProcessPool {
    next_process_id: AtomicU64,
    key_locks: StdMutex<HashMap<SharedProcessKey, Arc<AsyncMutex<()>>>>,
    state: StdMutex<SharedPoolState>,
    close_timeout: Duration,
    release_timeout: Duration,
}

impl SharedProcessPool {
    pub(crate) fn new(close_timeout: Duration, release_timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            next_process_id: AtomicU64::new(1),
            key_locks: StdMutex::new(HashMap::new()),
            state: StdMutex::new(SharedPoolState {
                generation: 0,
                active_by_key: HashMap::new(),
                live_processes: HashMap::new(),
                initializing_transports: HashMap::new(),
            }),
            close_timeout,
            release_timeout,
        })
    }

    pub(crate) fn live_process_ids(&self) -> Vec<u64> {
        let mut state = self.state.lock().expect("shared pool state lock");
        let mut ids = Vec::new();
        state
            .live_processes
            .retain(|id, weak| match weak.upgrade() {
                Some(proc) if proc.is_live() => {
                    ids.push(*id);
                    true
                }
                _ => false,
            });
        state.initializing_transports.retain(|id, transport| {
            if !transport.is_closed() {
                ids.push(*id);
                true
            } else {
                false
            }
        });
        ids
    }

    fn evict_active_if_matches(&self, key: &SharedProcessKey, process_id: u64) {
        let mut state = self.state.lock().expect("shared pool state lock");
        if state
            .active_by_key
            .get(key)
            .is_some_and(|current| current.id == process_id)
        {
            state.active_by_key.remove(key);
        }
    }

    /// Atomically advances the pool generation, clears all active pool bindings, marks every live
    /// shared process non-accepting, and returns all live/draining processes and in-flight
    /// initializing transports for teardown.
    pub(crate) fn begin_drain_all(&self) -> (Vec<Arc<SharedAcpProcess>>, Vec<AcpTransport>) {
        let (processes, init_transports) = {
            let mut state = self.state.lock().expect("shared pool state lock");
            state.generation = state.generation.saturating_add(1);
            state.active_by_key.clear();
            let mut live = Vec::new();
            state.live_processes.retain(|_, weak| {
                if let Some(proc) = weak.upgrade() {
                    if !proc.is_terminated() {
                        live.push(proc);
                    }
                    true
                } else {
                    false
                }
            });
            let init_transports: Vec<AcpTransport> = state
                .initializing_transports
                .drain()
                .map(|(_, transport)| transport)
                .collect();
            (live, init_transports)
        };
        for proc in &processes {
            proc.state.lock().expect("shared process state").accepting = false;
        }
        (processes, init_transports)
    }

    /// Connects a new [`SharedConnection`] to an existing accepting process matching `key`, or
    /// spawns and initializes a new process under a per-key lock. Agents that do not advertise
    /// `sessionCapabilities.close` are returned as [`ConnectOutcome::Dedicated`] without ever
    /// entering the shared pool.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn connect_or_spawn(
        self: &Arc<Self>,
        key: SharedProcessKey,
        launch_spec: &AcpLaunchSpec,
        transport_config: AcpTransportConfig,
        stdout_line_interceptor: Option<StdoutLineInterceptor>,
        driver: &dyn AcpDriver,
        initialize_params: Value,
        initialize_timeout: Duration,
    ) -> AcpResult<ConnectOutcome> {
        // Fast path: attach directly if an accepting healthy process already exists for `key`.
        if let Some(existing) = {
            let state = self.state.lock().expect("shared pool state lock");
            state.active_by_key.get(&key).cloned()
        } {
            if let Some(conn) = existing.try_attach() {
                return Ok(ConnectOutcome::Shared(conn));
            }
            self.evict_active_if_matches(&key, existing.id);
        }

        let key_lock = {
            let mut locks = self.key_locks.lock().expect("shared pool key locks");
            locks.retain(|existing_key, lock| existing_key == &key || Arc::strong_count(lock) > 1);
            Arc::clone(
                locks
                    .entry(key.clone())
                    .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
            )
        };
        let _key_guard = key_lock.lock().await;

        // Re-check under the per-key lock in case a concurrent caller just finished spawning.
        if let Some(existing) = {
            let state = self.state.lock().expect("shared pool state lock");
            state.active_by_key.get(&key).cloned()
        } {
            if let Some(conn) = existing.try_attach() {
                return Ok(ConnectOutcome::Shared(conn));
            }
            self.evict_active_if_matches(&key, existing.id);
        }

        let spawn_generation = self
            .state
            .lock()
            .expect("shared pool state lock")
            .generation;
        let transport = AcpTransport::spawn_with_interceptor(
            launch_spec,
            transport_config,
            stdout_line_interceptor,
        )
        .await?;

        let process_id = self.next_process_id.fetch_add(1, Ordering::AcqRel);
        let registered = {
            let mut state = self.state.lock().expect("shared pool state lock");
            if state.generation != spawn_generation {
                false
            } else {
                state
                    .initializing_transports
                    .insert(process_id, transport.clone());
                true
            }
        };
        if !registered {
            transport.close().await;
            return Err(AcpError::Cancelled);
        }
        let mut init_guard = InitializingTransportGuard {
            pool: Arc::clone(self),
            process_id,
            defused: false,
        };

        let log_offset = driver.snapshot_log_offset(transport.pid());
        let raw_init = match transport
            .request("initialize", initialize_params, Some(initialize_timeout))
            .await
        {
            Ok(value) => value,
            Err(error) => {
                let cancelled = {
                    let mut state = self.state.lock().expect("shared pool state lock");
                    state.initializing_transports.remove(&process_id);
                    state.generation != spawn_generation
                };
                init_guard.defuse();
                if cancelled {
                    transport.close().await;
                    return Err(AcpError::Cancelled);
                }
                let mapped = map_driver_error(driver, error, transport.pid(), log_offset);
                transport.close().await;
                return Err(mapped);
            }
        };

        let init_response: InitializeResponse = match serde_json::from_value(raw_init) {
            Ok(resp) => resp,
            Err(error) => {
                self.state
                    .lock()
                    .expect("shared pool state lock")
                    .initializing_transports
                    .remove(&process_id);
                init_guard.defuse();
                transport.close().await;
                return Err(AcpError::InvalidResponse {
                    method: "initialize".to_string(),
                    message: error.to_string(),
                });
            }
        };
        if init_response.protocol_version != ACP_PROTOCOL_VERSION {
            self.state
                .lock()
                .expect("shared pool state lock")
                .initializing_transports
                .remove(&process_id);
            init_guard.defuse();
            transport.close().await;
            return Err(AcpError::InvalidResponse {
                method: "initialize".to_string(),
                message: format!(
                    "unsupported ACP protocol version {} (expected {})",
                    init_response.protocol_version, ACP_PROTOCOL_VERSION
                ),
            });
        }

        if !init_response.agent_capabilities.supports_close() {
            enum DedicatedCheck {
                Ok,
                Cancelled,
                Closed(AcpError),
            }
            let check = {
                let mut pool_state = self.state.lock().expect("shared pool state lock");
                pool_state.initializing_transports.remove(&process_id);
                if pool_state.generation != spawn_generation {
                    DedicatedCheck::Cancelled
                } else if transport.is_closed() {
                    DedicatedCheck::Closed(transport.closed_error())
                } else {
                    DedicatedCheck::Ok
                }
            };
            init_guard.defuse();
            return match check {
                DedicatedCheck::Ok => Ok(ConnectOutcome::Dedicated {
                    transport,
                    initialize: Box::new(init_response),
                }),
                DedicatedCheck::Cancelled => {
                    transport.close().await;
                    Err(AcpError::Cancelled)
                }
                DedicatedCheck::Closed(err) => {
                    transport.close().await;
                    Err(err)
                }
            };
        }

        let process = SharedAcpProcess::new(
            process_id,
            key.clone(),
            transport,
            init_response,
            Arc::downgrade(self),
            self.close_timeout,
            self.release_timeout,
        )
        .await;

        enum PublishOutcome {
            Ready(Arc<SharedConnection>),
            Cancelled,
            Closed(AcpError),
        }
        let outcome = {
            let mut pool_state = self.state.lock().expect("shared pool state lock");
            pool_state.initializing_transports.remove(&process_id);
            if pool_state.generation != spawn_generation {
                PublishOutcome::Cancelled
            } else if process.is_terminated() {
                PublishOutcome::Closed(process.termination_error_or_transport())
            } else {
                let conn = process.attach_initial(true);
                pool_state
                    .live_processes
                    .insert(process_id, Arc::downgrade(&process));
                pool_state.active_by_key.insert(key, Arc::clone(&process));
                PublishOutcome::Ready(conn)
            }
        };
        init_guard.defuse();

        match outcome {
            PublishOutcome::Ready(conn) => Ok(ConnectOutcome::Shared(conn)),
            PublishOutcome::Cancelled => {
                process.terminate(true).await;
                Err(AcpError::Cancelled)
            }
            PublishOutcome::Closed(err) => {
                process.terminate(false).await;
                Err(err)
            }
        }
    }
}

fn map_driver_error(
    driver: &dyn AcpDriver,
    error: AcpError,
    pid: Option<u32>,
    log_offset: Option<u64>,
) -> AcpError {
    let mapped = match error {
        AcpError::Rpc(details) => driver.map_rpc_error(
            &details.method,
            details.code,
            &details.message,
            details.data,
        ),
        other => other,
    };
    driver.enrich_error_scoped(mapped, pid, log_offset, false)
}

fn unowned_session_rpc_error() -> AcpError {
    AcpError::rpc(
        "session/request_permission",
        JSON_RPC_INVALID_PARAMS,
        "No client has this session open",
        None,
    )
}

fn is_resource_not_found_error(error: &AcpError) -> bool {
    matches!(error, AcpError::Rpc(details) if details.code == JSON_RPC_RESOURCE_NOT_FOUND)
}

fn dispatch_unclaimed_permission(
    req: UnclaimedPermissionRequest,
    handler: Option<ServerRequestHandler>,
    activity: Arc<AtomicI64>,
) {
    let Some(handler) = handler else {
        let _ = req.responder.send(Err(unowned_session_rpc_error()));
        return;
    };
    activity.store(now_unix_millis(), Ordering::Release);
    tokio::spawn(async move {
        let outcome = handler(req.params, req.method, req.rpc_id).await;
        let _ = req.responder.send(outcome);
    });
}

fn is_run_subagent_title(title: &str) -> bool {
    let lower = title.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "run invoke_subagent"
            | "running invoke_subagent"
            | "run spawn_agent"
            | "running spawn_agent"
            | "run delegate_task"
            | "running delegate_task"
            | "run subagent"
            | "running subagent"
    )
}

fn extract_child_session_ids_from_non_tool_update(
    kind: &str,
    obj: &serde_json::Map<String, Value>,
) -> Vec<String> {
    let mut ids = Vec::new();
    let mut push_id = |raw: Option<&str>| {
        if let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty())
            && !ids.iter().any(|existing| existing == trimmed)
        {
            ids.push(trimmed.to_string());
        }
    };

    match kind {
        "subagent_spawned" | "subagent_state_update" => {
            push_id(
                obj.get("subagentSessionId")
                    .or_else(|| obj.get("subagent_session_id"))
                    .and_then(Value::as_str),
            );
        }
        "subagent_update" => {
            push_id(
                obj.get("sessionId")
                    .or_else(|| obj.get("session_id"))
                    .and_then(Value::as_str),
            );
        }
        "session_message" => {
            push_id(
                obj.get("recipientSessionId")
                    .or_else(|| obj.get("recipient_session_id"))
                    .and_then(Value::as_str),
            );
            push_id(
                obj.get("senderSessionId")
                    .or_else(|| obj.get("sender_session_id"))
                    .and_then(Value::as_str),
            );
        }
        _ => {}
    }

    ids
}

fn extract_spawn_ids_from_tool_update(obj: &serde_json::Map<String, Value>) -> Vec<String> {
    let mut ids = Vec::new();
    let mut push_id = |raw: Option<&str>| {
        if let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty())
            && !ids.iter().any(|existing| existing == trimmed)
        {
            ids.push(trimmed.to_string());
        }
    };
    if let Some(raw_output) = obj.get("rawOutput").or_else(|| obj.get("raw_output")) {
        extract_spawn_ids_from_json(raw_output, &mut push_id);
    }
    if let Some(content) = obj.get("content").and_then(Value::as_array) {
        for item in content {
            extract_spawn_ids_from_json(item, &mut push_id);
        }
    }
    ids
}

fn extract_spawn_ids_from_json(value: &Value, push_id: &mut impl FnMut(Option<&str>)) {
    match value {
        Value::String(text) => {
            let (parsed_id, _) = parse_agy_spawn_json_from_text(text);
            push_id(parsed_id.as_deref());
        }
        Value::Object(map) => {
            for key in [
                "conversationId",
                "conversation_id",
                "subagentSessionId",
                "subagent_session_id",
            ] {
                if let Some(id) = map.get(key).and_then(Value::as_str) {
                    push_id(Some(id));
                }
            }
            if let Some(text) = map.get("text").and_then(Value::as_str) {
                let (parsed_id, _) = parse_agy_spawn_json_from_text(text);
                push_id(parsed_id.as_deref());
            }
            if let Some(inner) = map.get("content") {
                extract_spawn_ids_from_json(inner, push_id);
            }
        }
        Value::Array(items) => {
            for item in items {
                extract_spawn_ids_from_json(item, push_id);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_init() -> InitializeResponse {
        serde_json::from_value(json!({ "protocolVersion": 1 })).expect("init")
    }

    #[test]
    fn canonical_json_sorts_object_keys_recursively() {
        let a = json!({ "b": 1, "a": { "z": true, "m": [2, 1] } });
        let b = json!({ "a": { "m": [2, 1], "z": true }, "b": 1 });
        assert_eq!(canonical_json(&a), canonical_json(&b));
    }

    #[test]
    fn shared_process_key_matches_regardless_of_env_or_mcp_order() {
        let mut spec_a = AcpLaunchSpec::new("agy").with_args(["acp", "--stdio"]);
        spec_a.env.insert("B".to_string(), "2".to_string());
        spec_a.env.insert("A".to_string(), "1".to_string());
        spec_a.clear_env = true;

        let mut spec_b = AcpLaunchSpec::new("agy").with_args(["acp", "--stdio"]);
        spec_b.env.insert("A".to_string(), "1".to_string());
        spec_b.env.insert("B".to_string(), "2".to_string());
        spec_b.clear_env = true;

        let caps = json!({"fs": {"readTextFile": false}});
        let info = json!({"name": "ads", "version": "1"});
        let mcp_a = vec![
            json!({"url": "http://127.0.0.1:2", "name": "two"}),
            json!({"name": "one", "url": "http://127.0.0.1:1"}),
        ];
        let mcp_b = vec![
            json!({"url": "http://127.0.0.1:1", "name": "one"}),
            json!({"name": "two", "url": "http://127.0.0.1:2"}),
        ];

        assert_eq!(
            SharedProcessKey::build("agy", &spec_a, &caps, &info, &mcp_a),
            SharedProcessKey::build("agy", &spec_b, &caps, &info, &mcp_b),
        );
    }

    #[test]
    fn child_link_extraction_scopes_tool_calls_and_never_overwrites_existing_parent() {
        let mut state = SharedProcessState::new(empty_init());
        state.insert_owner_locked("parent-a".to_string(), 1);
        state.insert_owner_locked("parent-b".to_string(), 2);

        // Native subagent updates link to parent-a.
        let _ = state.register_child_links_locked(
            "parent-a",
            &json!({
                "sessionUpdate": "subagent_spawned",
                "subagentSessionId": "child-1"
            }),
        );
        assert_eq!(
            state.child_to_parent.get("child-1").map(String::as_str),
            Some("parent-a")
        );

        // Ordinary tool calls mentioning a sibling's subagent ID must NOT register or hijack links.
        let _ = state.register_child_links_locked(
            "parent-b",
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-read-1",
                "title": "read_file",
                "kind": "read",
                "rawOutput": {"text": "{\"conversationId\": \"child-1\"}"}
            }),
        );
        let _ = state.register_child_links_locked(
            "parent-b",
            &json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-read-1",
                "status": "completed",
                "rawOutput": {"text": "{\"conversationId\": \"child-999\"}"}
            }),
        );
        assert_eq!(
            state.child_to_parent.get("child-1").map(String::as_str),
            Some("parent-a")
        );
        assert!(!state.child_to_parent.contains_key("child-999"));

        // Even a native subagent event from parent-b cannot overwrite parent-a's live child link.
        let _ = state.register_child_links_locked(
            "parent-b",
            &json!({
                "sessionUpdate": "subagent_spawned",
                "subagentSessionId": "child-1"
            }),
        );
        assert_eq!(
            state.child_to_parent.get("child-1").map(String::as_str),
            Some("parent-a")
        );

        // Genuine `invoke_subagent` tool_call + subsequent untitled tool_call_update DOES register.
        let _ = state.register_child_links_locked(
            "parent-b",
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-spawn-1",
                "title": "invoke_subagent",
                "status": "in_progress"
            }),
        );
        let _ = state.register_child_links_locked(
            "parent-b",
            &json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-spawn-1",
                "status": "completed",
                "rawOutput": {"text": "{\"conversationId\": \"child-4\"}"}
            }),
        );
        assert_eq!(
            state.child_to_parent.get("child-4").map(String::as_str),
            Some("parent-b")
        );
        assert!(
            !state
                .subagent_tool_call_ids
                .get("parent-b")
                .is_some_and(|set| set.contains("tc-spawn-1"))
        );
    }
}
