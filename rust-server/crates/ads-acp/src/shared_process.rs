use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;

use ads_contract::time::now_unix_millis;
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, oneshot, watch};

use crate::bridge::parse_agy_spawn_json_from_text;
use crate::driver::{AcpDriver, AcpLaunchSpec};
use crate::error::{AcpError, AcpResult};
use crate::protocol::{ACP_PROTOCOL_VERSION, InitializeResponse, JsonRpcId, SessionCloseParams};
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
    update_handler: StdMutex<Option<UpdateHandler>>,
    permission_handler: StdMutex<Option<ServerRequestHandler>>,
    close_handler: StdMutex<Option<CloseHandler>>,
    claimed_sessions: StdMutex<HashSet<String>>,
    in_flight_opens: StdMutex<Vec<watch::Receiver<bool>>>,
}

impl SharedConnectionState {
    fn new() -> Self {
        let (disconnect_done_tx, _) = watch::channel(false);
        Self {
            closed: AtomicBool::new(false),
            disconnect_started: AtomicBool::new(false),
            disconnect_done_tx,
            last_io_activity_ms: Arc::new(AtomicI64::new(now_unix_millis())),
            update_handler: StdMutex::new(None),
            permission_handler: StdMutex::new(None),
            close_handler: StdMutex::new(None),
            claimed_sessions: StdMutex::new(HashSet::new()),
            in_flight_opens: StdMutex::new(Vec::new()),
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
    initialized: Option<InitializeResponse>,
    authenticated: HashSet<String>,
    next_conn_id: u64,
    connections: HashMap<u64, Arc<SharedConnectionState>>,
    owners: HashMap<String, SessionOwnership>,
    child_to_parent: HashMap<String, String>,
    in_flight_opens: usize,
    unclaimed_updates: VecDeque<(String, Value)>,
    unclaimed_perms: VecDeque<UnclaimedPermissionRequest>,
}

impl SharedProcessState {
    fn new() -> Self {
        Self {
            accepting: true,
            terminated: false,
            initialized: None,
            authenticated: HashSet::new(),
            next_conn_id: 1,
            connections: HashMap::new(),
            owners: HashMap::new(),
            child_to_parent: HashMap::new(),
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

    fn release_session_locked(&mut self, conn_id: u64, session_id: &str) {
        let should_remove = self
            .owners
            .get(session_id)
            .is_some_and(|owner| owner.conn_id == conn_id);
        if !should_remove {
            return;
        }
        if let Some(owner) = self.owners.remove(session_id) {
            let _ = owner.released_tx.send(true);
        }
        self.child_to_parent
            .retain(|_, parent| parent != session_id);
        if let Some(conn) = self.connections.get(&conn_id) {
            conn.claimed_sessions
                .lock()
                .expect("claimed sessions lock")
                .remove(session_id);
        }
    }

    fn register_child_links_locked(
        &mut self,
        root_session_id: &str,
        update_value: &Value,
    ) -> (Vec<Value>, Vec<UnclaimedPermissionRequest>) {
        let child_ids = extract_child_session_ids_from_update_value(update_value);
        if child_ids.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let mut newly_registered = Vec::new();
        for child_id in child_ids {
            if child_id == root_session_id || self.owners.contains_key(&child_id) {
                continue;
            }
            if self
                .child_to_parent
                .insert(child_id.clone(), root_session_id.to_string())
                .is_none()
            {
                newly_registered.push(child_id);
            }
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

    fn drain_unclaimed_for_opened_locked(
        &mut self,
        opened_session_id: &str,
    ) -> (
        Vec<Value>,
        Vec<UnclaimedPermissionRequest>,
        Vec<UnclaimedPermissionRequest>,
    ) {
        let mut matched_updates = Vec::new();
        let mut remaining_updates = VecDeque::with_capacity(self.unclaimed_updates.len());
        while let Some((sid, params)) = self.unclaimed_updates.pop_front() {
            if sid == opened_session_id {
                matched_updates.push(params);
            } else {
                remaining_updates.push_back((sid, params));
            }
        }
        self.unclaimed_updates = remaining_updates;

        let mut matched_perms = Vec::new();
        let mut reject_perms = Vec::new();
        let mut remaining_perms = VecDeque::with_capacity(self.unclaimed_perms.len());
        while let Some(req) = self.unclaimed_perms.pop_front() {
            if req.session_id == opened_session_id {
                matched_perms.push(req);
            } else if self.in_flight_opens > 0 {
                remaining_perms.push_back(req);
            } else {
                reject_perms.push(req);
            }
        }
        self.unclaimed_perms = remaining_perms;
        (matched_updates, matched_perms, reject_perms)
    }

    fn drain_unmatched_perms_if_no_opens_locked(&mut self) -> Vec<UnclaimedPermissionRequest> {
        if self.in_flight_opens > 0 {
            return Vec::new();
        }
        self.unclaimed_perms.drain(..).collect()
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
        pool: Weak<SharedProcessPool>,
        close_timeout: Duration,
        release_timeout: Duration,
    ) -> Arc<Self> {
        let (terminated_tx, _) = watch::channel(transport.is_closed());
        let process = Arc::new(Self {
            id,
            key,
            transport: transport.clone(),
            state: Arc::new(StdMutex::new(SharedProcessState::new())),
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

        process
    }

    pub(crate) fn is_live(&self) -> bool {
        !self.transport.is_closed()
    }

    fn is_terminated(&self) -> bool {
        self.transport.is_closed() || self.state.lock().expect("shared process state").terminated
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
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let Some(session_id) = session_id else {
            let targets: Vec<(Arc<AtomicI64>, UpdateHandler)> = {
                let state = self.state.lock().expect("shared process state");
                state
                    .connections
                    .values()
                    .filter_map(|conn| {
                        let handler = conn
                            .update_handler
                            .lock()
                            .expect("conn update handler")
                            .clone()?;
                        Some((Arc::clone(&conn.last_io_activity_ms), handler))
                    })
                    .collect()
            };
            let now = now_unix_millis();
            for (activity, handler) in targets {
                activity.store(now, Ordering::Release);
                handler(params.clone(), method.clone());
            }
            return;
        };

        let routed = {
            let mut state = self.state.lock().expect("shared process state");
            if let Some((_conn_id, root_sid, conn)) = state.resolve_owner(&session_id) {
                let (flushed_updates, flushed_perms) = match params.get("update") {
                    Some(update_val) => state.register_child_links_locked(&root_sid, update_val),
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
                    Arc::clone(&conn.last_io_activity_ms),
                    update_handler,
                    perm_handler,
                    flushed_updates,
                    flushed_perms,
                ))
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

        if let Some((activity, update_handler, perm_handler, flushed_updates, flushed_perms)) =
            routed
        {
            activity.store(now_unix_millis(), Ordering::Release);
            if let Some(handler) = update_handler {
                handler(params, method.clone());
                for extra in flushed_updates {
                    handler(extra, method.clone());
                }
            }
            for req in flushed_perms {
                dispatch_unclaimed_permission(req, perm_handler.clone(), Arc::clone(&activity));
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
                if let Some((_conn_id, _root_sid, conn)) = state.resolve_owner(sid) {
                    if let Some(handler) = conn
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
            let connections: Vec<Arc<SharedConnectionState>> =
                state.connections.drain().map(|(_, conn)| conn).collect();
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
            state.child_to_parent.clear();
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
    /// connections and release waiters.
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
        let (close_handlers, unclaimed_perms, released_waiters) = {
            let mut state = self.state.lock().expect("shared process state");
            state.accepting = false;
            state.terminated = true;
            let connections: Vec<Arc<SharedConnectionState>> =
                state.connections.drain().map(|(_, conn)| conn).collect();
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
            state.child_to_parent.clear();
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
        self.transport.close().await;
    }
}

struct OpenInFlightGuard {
    process: Arc<SharedAcpProcess>,
    settled_tx: watch::Sender<bool>,
    active: bool,
}

impl OpenInFlightGuard {
    fn new(process: Arc<SharedAcpProcess>, conn_state: &SharedConnectionState) -> Self {
        let (settled_tx, settled_rx) = watch::channel(false);
        {
            let mut state = process.state.lock().expect("shared process state");
            state.in_flight_opens = state.in_flight_opens.saturating_add(1);
        }
        {
            let mut opens = conn_state
                .in_flight_opens
                .lock()
                .expect("conn in-flight opens lock");
            opens.retain(|rx| !*rx.borrow());
            opens.push(settled_rx);
        }
        Self {
            process,
            settled_tx,
            active: true,
        }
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

    pub(crate) fn cached_initialize(&self) -> Option<InitializeResponse> {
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
        if self.is_closed() {
            return Err(self.closed_error());
        }
        let open_guard = OpenInFlightGuard::new(Arc::clone(&self.process), &self.conn_state);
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
                            state.owners.insert(
                                sid.clone(),
                                SessionOwnership {
                                    conn_id,
                                    released_tx: watch::channel(false).0,
                                },
                            );
                            conn_state
                                .claimed_sessions
                                .lock()
                                .expect("claimed sessions lock")
                                .insert(sid);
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
    /// `session/new` was in flight, called immediately after `AcpSession` commits its `session_id`.
    pub(crate) fn flush_unclaimed_for_session(&self, session_id: &str) {
        let (matched_updates, matched_perms, reject_perms, update_handler, perm_handler) = {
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
        for req in reject_perms {
            let _ = req.responder.send(Err(unowned_session_rpc_error()));
        }
        if !matched_updates.is_empty() {
            self.conn_state.touch_activity();
            if let Some(handler) = update_handler {
                for params in matched_updates {
                    handler(params, "session/update".to_string());
                }
            }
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
        if self.is_closed() {
            if claimed_fresh {
                self.release_session(session_id);
            }
            return Err(self.closed_error());
        }

        let open_guard = OpenInFlightGuard::new(Arc::clone(&self.process), &self.conn_state);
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
            match &result {
                Ok(value) => {
                    conn_state.touch_activity();
                    // If the agent resolved an alternate canonical sessionId, transfer ownership.
                    if let Some(resolved) = value
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && *s != sid_owned)
                    {
                        let mut state = process.state.lock().expect("shared process state");
                        if !state.terminated {
                            if claimed_fresh {
                                state.release_session_locked(conn_id, &sid_owned);
                            }
                            state.owners.insert(
                                resolved.to_string(),
                                SessionOwnership {
                                    conn_id,
                                    released_tx: watch::channel(false).0,
                                },
                            );
                            conn_state
                                .claimed_sessions
                                .lock()
                                .expect("claimed sessions lock")
                                .insert(resolved.to_string());
                        }
                    }
                }
                Err(_) => {
                    if claimed_fresh {
                        let mut state = process.state.lock().expect("shared process state");
                        state.release_session_locked(conn_id, &sid_owned);
                    }
                }
            }
            let rejects = open_guard.finish();
            for req in rejects {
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
                    state.owners.insert(
                        session_id.to_string(),
                        SessionOwnership {
                            conn_id: self.conn_id,
                            released_tx: watch::channel(false).0,
                        },
                    );
                    self.conn_state
                        .claimed_sessions
                        .lock()
                        .expect("claimed sessions lock")
                        .insert(session_id.to_string());
                    return Ok(true);
                }
            };
            if let Some(mut rx) = wait_rx {
                let mut term_rx = self.process.terminated_tx.subscribe();
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return Err(AcpError::rpc(
                        "session/claim",
                        JSON_RPC_INVALID_PARAMS,
                        "Another client has this session open",
                        None,
                    ));
                }
                let wait_res = tokio::time::timeout(remaining, async {
                    tokio::select! {
                        _ = rx.wait_for(|&released| released) => {}
                        _ = term_rx.wait_for(|&terminated| terminated) => {}
                    }
                })
                .await;
                if wait_res.is_err() {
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
        let mut state = self.process.state.lock().expect("shared process state");
        state.release_session_locked(self.conn_id, session_id);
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
        return result_rx.await.unwrap_or_else(|_| Err(closed_err()));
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

    let (is_last, pending_opens) = {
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
        let is_last = state.connections.is_empty();
        if is_last {
            state.accepting = false;
        }
        let pending_opens: Vec<watch::Receiver<bool>> = std::mem::take(
            &mut *conn_state
                .in_flight_opens
                .lock()
                .expect("conn in-flight opens lock"),
        )
        .into_iter()
        .filter(|rx| !*rx.borrow())
        .collect();
        (is_last, pending_opens)
    };

    if is_last || process.is_terminated() {
        process.terminate(true).await;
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

        let should_terminate_empty = {
            let mut state = process.state.lock().expect("shared process state");
            for sid in &owned_sessions {
                state.release_session_locked(conn_id, sid);
            }
            if state.connections.is_empty() && !state.terminated {
                state.accepting = false;
                true
            } else {
                false
            }
        };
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

struct SharedPoolState {
    generation: u64,
    active_by_key: HashMap<SharedProcessKey, Arc<SharedAcpProcess>>,
    live_processes: HashMap<u64, Weak<SharedAcpProcess>>,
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
    /// shared process non-accepting, and returns all live/draining processes for teardown.
    pub(crate) fn begin_drain_all(&self) -> Vec<Arc<SharedAcpProcess>> {
        let processes: Vec<Arc<SharedAcpProcess>> = {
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
            live
        };
        for proc in &processes {
            proc.state.lock().expect("shared process state").accepting = false;
        }
        processes
    }

    /// Connects a new [`SharedConnection`] to an existing accepting process matching `key`, or
    /// spawns and initializes a new shared process under a per-key lock.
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
    ) -> AcpResult<Arc<SharedConnection>> {
        // Fast path: attach directly if an accepting healthy process already exists for `key`.
        if let Some(existing) = {
            let state = self.state.lock().expect("shared pool state lock");
            state.active_by_key.get(&key).cloned()
        } {
            if let Some(conn) = existing.try_attach() {
                return Ok(conn);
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
                return Ok(conn);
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
        let process = SharedAcpProcess::new(
            process_id,
            key.clone(),
            transport,
            Arc::downgrade(self),
            self.close_timeout,
            self.release_timeout,
        )
        .await;

        let registered = {
            let mut state = self.state.lock().expect("shared pool state lock");
            if state.generation != spawn_generation {
                false
            } else {
                state
                    .live_processes
                    .insert(process_id, Arc::downgrade(&process));
                true
            }
        };
        if !registered {
            process.terminate(true).await;
            return Err(AcpError::Cancelled);
        }

        let log_offset = driver.snapshot_log_offset(process.transport.pid());
        let raw_init = match process
            .transport
            .request("initialize", initialize_params, Some(initialize_timeout))
            .await
        {
            Ok(value) => value,
            Err(error) => {
                let mapped = map_driver_error(driver, error, process.transport.pid(), log_offset);
                process.terminate(true).await;
                return Err(mapped);
            }
        };

        let init_response: InitializeResponse = match serde_json::from_value(raw_init) {
            Ok(resp) => resp,
            Err(error) => {
                process.terminate(true).await;
                return Err(AcpError::InvalidResponse {
                    method: "initialize".to_string(),
                    message: error.to_string(),
                });
            }
        };
        if init_response.protocol_version != ACP_PROTOCOL_VERSION {
            process.terminate(true).await;
            return Err(AcpError::InvalidResponse {
                method: "initialize".to_string(),
                message: format!(
                    "unsupported ACP protocol version {} (expected {})",
                    init_response.protocol_version, ACP_PROTOCOL_VERSION
                ),
            });
        }

        let shareable = init_response.agent_capabilities.supports_close();
        let stored_init = {
            let mut proc_state = process.state.lock().expect("shared process state");
            if proc_state.terminated || process.transport.is_closed() {
                false
            } else {
                proc_state.initialized = Some(init_response);
                true
            }
        };
        if !stored_init {
            process.terminate(true).await;
            return Err(process.transport.closed_error());
        }

        let maybe_conn = {
            let mut pool_state = self.state.lock().expect("shared pool state lock");
            if pool_state.generation != spawn_generation || process.is_terminated() {
                None
            } else {
                let conn = process.attach_initial(shareable);
                if shareable {
                    pool_state.active_by_key.insert(key, Arc::clone(&process));
                }
                Some(conn)
            }
        };
        let Some(conn) = maybe_conn else {
            process.terminate(true).await;
            return Err(AcpError::Cancelled);
        };

        Ok(conn)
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

fn extract_child_session_ids_from_update_value(update: &Value) -> Vec<String> {
    let Some(obj) = update.as_object() else {
        return Vec::new();
    };
    let kind = obj
        .get("sessionUpdate")
        .or_else(|| obj.get("session_update"))
        .and_then(Value::as_str)
        .unwrap_or_default();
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
        "tool_call" | "tool_call_update" => {
            if let Some(raw_output) = obj.get("rawOutput").or_else(|| obj.get("raw_output")) {
                extract_spawn_ids_from_json(raw_output, &mut push_id);
            }
            if let Some(content) = obj.get("content").and_then(Value::as_array) {
                for item in content {
                    extract_spawn_ids_from_json(item, &mut push_id);
                }
            }
        }
        _ => {}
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
    fn extracts_child_session_ids_from_all_native_subagent_updates() {
        assert_eq!(
            extract_child_session_ids_from_update_value(&json!({
                "sessionUpdate": "subagent_spawned",
                "subagentSessionId": "child-1"
            })),
            vec!["child-1"]
        );
        assert_eq!(
            extract_child_session_ids_from_update_value(&json!({
                "sessionUpdate": "subagent_update",
                "sessionId": "child-2"
            })),
            vec!["child-2"]
        );
        assert_eq!(
            extract_child_session_ids_from_update_value(&json!({
                "sessionUpdate": "subagent_state_update",
                "subagentSessionId": "child-3",
                "state": "idle"
            })),
            vec!["child-3"]
        );
        assert_eq!(
            extract_child_session_ids_from_update_value(&json!({
                "sessionUpdate": "tool_call_update",
                "rawOutput": {"text": "{\"conversationId\": \"child-4\"}"}
            })),
            vec!["child-4"]
        );
    }
}
