use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use ads_contract::time::now_unix_millis;
use ads_runtime::PromptRunContext;
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, watch};

use crate::bridge::{AcpEventBridge, AcpStreamEvent, PendingPermissionRequest, PermissionHandler};
use crate::driver::{AcpDriver, AcpLaunchContext, AcpSessionContext, PromptTurnObservation};
use crate::error::{AcpError, AcpResult, QuotaExhaustedDetails};
use crate::protocol::{
    ACP_PROTOCOL_VERSION, AgentCapabilities, AvailableCommand, ClientCapabilities, ConfigOption,
    ConfigOptionsState, ContentBlock, ImplementationInfo, InitializeRequest, InitializeResponse,
    PermissionOptionKind, PermissionOutcome, RequestPermissionParams, RequestPermissionResponse,
    SessionCancelParams, SessionCloseParams, SessionLoadRequest, SessionLoadResponse, SessionMode,
    SessionModeState, SessionNewRequest, SessionNewResponse, SessionPromptRequest,
    SessionPromptResponse, SessionResumeRequest, SessionResumeResponse,
    SessionSetConfigOptionRequest, SessionSetConfigOptionResponse, SessionSetModeRequest,
    SessionSetModeResponse, SessionUpdate, SessionUpdateNotification, StopReason,
    TOOL_EXTRA_SCHEDULE_CANCELLED, TOOL_EXTRA_SCHEDULE_WAIT_SECONDS, UsageUpdateInfo,
    is_terminal_tool_call_status, strip_reserved_ads_extras_from_update,
};
use crate::shared_process::{ProcessIdentity, SharedConnection};
use crate::transport::{
    AcpTransport, AcpTransportConfig, PendingRpc, StdoutLineInterceptor, Subscription,
};

pub const DEFAULT_CANCEL_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);
/// Bounded timeout for best-effort `session/close` cleanup on throwaway or unused sessions.
pub const DEFAULT_SESSION_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
/// Upper bound for bounded watchdog grace granted to a non-daemon one-shot `schedule` timer.
pub const MAX_SCHEDULE_WAIT_GRACE: Duration = Duration::from_secs(30 * 60);
const MAX_WATCHDOG_POLL_INTERVAL: Duration = Duration::from_secs(5);
const TIMEOUT_KIND_NONE: u8 = 0;
const TIMEOUT_KIND_INACTIVITY: u8 = 1;
const TIMEOUT_KIND_POST_OUTPUT_SILENCE: u8 = 2;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackgroundSubagentState {
    pub has_running: bool,
    pub latest_activity_ms: i64,
}

/// Callback querying durable `background_async` subagent state for the active turn.
/// Returning `None` signals a transient lookup error and fails closed (defers timeout).
pub type ActiveSubagentCheck = Arc<dyn Fn() -> Option<BackgroundSubagentState> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchdogTimeoutKind {
    None,
    Inactivity,
    PostOutputSilence,
}

/// Activity-aware, tool-paused liveness tracker modeled after T3 Code's `watchPromptInactivity`.
///
/// Tracks incoming ACP wire activity (stdout/stderr + all `session/update` notifications,
/// including `Unknown` frames) and pauses inactivity checks before `session/prompt` begins,
/// while any tool call is in flight, or while a permission prompt is awaiting resolution.
///
/// Additionally tracks trailing assistant text output (`trailing_output_since_ms`) so the
/// watchdog can detect an upstream ACP process that finishes streaming text and then stalls
/// silently without returning `session/prompt`, while never firing while thinking, tool calls,
/// permissions, or native/background subagents are active.
pub struct AcpTurnLiveness {
    prompt_started: AtomicBool,
    last_activity_ms: AtomicI64,
    trailing_output_since_ms: AtomicI64,
    scheduled_wakeup_until_ms: AtomicI64,
    parent_session_id: StdMutex<Option<String>>,
    transport_activity: StdMutex<Option<Arc<AtomicI64>>>,
    in_flight_tools: StdMutex<HashSet<String>>,
    in_flight_subagents: StdMutex<HashSet<String>>,
    seen_subagents: StdMutex<HashSet<String>>,
    pending_permissions: AtomicUsize,
    active_background_subagent_check: StdMutex<Option<ActiveSubagentCheck>>,
    timeout_kind: AtomicU8,
}

impl Default for AcpTurnLiveness {
    fn default() -> Self {
        Self {
            prompt_started: AtomicBool::new(false),
            last_activity_ms: AtomicI64::new(now_unix_millis()),
            trailing_output_since_ms: AtomicI64::new(0),
            scheduled_wakeup_until_ms: AtomicI64::new(0),
            parent_session_id: StdMutex::new(None),
            transport_activity: StdMutex::new(None),
            in_flight_tools: StdMutex::new(HashSet::new()),
            in_flight_subagents: StdMutex::new(HashSet::new()),
            seen_subagents: StdMutex::new(HashSet::new()),
            pending_permissions: AtomicUsize::new(0),
            active_background_subagent_check: StdMutex::new(None),
            timeout_kind: AtomicU8::new(TIMEOUT_KIND_NONE),
        }
    }
}

impl AcpTurnLiveness {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn set_parent_session_id(&self, session_id: impl Into<String>) {
        let trimmed = session_id.into().trim().to_string();
        *self
            .parent_session_id
            .lock()
            .expect("liveness parent session lock") = (!trimmed.is_empty()).then_some(trimmed);
    }

    fn is_parent_session_id(&self, candidate: &str) -> bool {
        self.parent_session_id
            .lock()
            .expect("liveness parent session lock")
            .as_deref()
            .is_some_and(|parent| parent == candidate)
    }

    pub fn set_active_background_subagent_check(&self, check: ActiveSubagentCheck) {
        *self
            .active_background_subagent_check
            .lock()
            .expect("liveness background subagent check lock") = Some(check);
    }

    fn background_subagent_check(&self) -> Option<ActiveSubagentCheck> {
        self.active_background_subagent_check
            .lock()
            .expect("liveness background subagent check lock")
            .clone()
    }

    pub fn touch(&self) {
        self.last_activity_ms
            .store(now_unix_millis(), Ordering::Release);
    }

    fn advance_last_activity_to(&self, next: i64) {
        if next > 0 {
            self.last_activity_ms.fetch_max(next, Ordering::AcqRel);
        }
    }

    fn clear_trailing_output(&self) {
        self.trailing_output_since_ms.store(0, Ordering::Release);
    }

    fn advance_trailing_output_from(&self, expected: i64, next: i64) {
        if expected > 0 && next > expected {
            let _ = self.trailing_output_since_ms.compare_exchange(
                expected,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }

    pub fn trailing_output_since_ms(&self) -> i64 {
        self.trailing_output_since_ms.load(Ordering::Acquire)
    }

    pub fn scheduled_wakeup_until_ms(&self) -> i64 {
        self.scheduled_wakeup_until_ms.load(Ordering::Acquire)
    }

    fn clear_scheduled_wakeup(&self) {
        self.scheduled_wakeup_until_ms.store(0, Ordering::Release);
    }

    fn clear_scheduled_wakeup_if_matches(&self, expected: i64) {
        if expected > 0 {
            let _ = self.scheduled_wakeup_until_ms.compare_exchange(
                expected,
                0,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }

    fn extend_scheduled_wakeup_by_secs(&self, wait_seconds: u64) {
        if wait_seconds == 0 {
            return;
        }
        let capped_secs = wait_seconds.min(MAX_SCHEDULE_WAIT_GRACE.as_secs());
        let capped_ms = i64::try_from(capped_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
        let deadline = now_unix_millis().saturating_add(capped_ms);
        self.scheduled_wakeup_until_ms
            .fetch_max(deadline, Ordering::AcqRel);
    }

    pub fn timeout_kind(&self) -> WatchdogTimeoutKind {
        match self.timeout_kind.load(Ordering::Acquire) {
            TIMEOUT_KIND_INACTIVITY => WatchdogTimeoutKind::Inactivity,
            TIMEOUT_KIND_POST_OUTPUT_SILENCE => WatchdogTimeoutKind::PostOutputSilence,
            _ => WatchdogTimeoutKind::None,
        }
    }

    fn set_timeout_kind(&self, kind: WatchdogTimeoutKind) {
        let raw = match kind {
            WatchdogTimeoutKind::None => TIMEOUT_KIND_NONE,
            WatchdogTimeoutKind::Inactivity => TIMEOUT_KIND_INACTIVITY,
            WatchdogTimeoutKind::PostOutputSilence => TIMEOUT_KIND_POST_OUTPUT_SILENCE,
        };
        self.timeout_kind.store(raw, Ordering::Release);
    }

    pub(crate) fn mark_prompt_started(
        &self,
        parent_session_id: &str,
        transport_activity: Arc<AtomicI64>,
    ) {
        self.set_parent_session_id(parent_session_id);
        *self
            .transport_activity
            .lock()
            .expect("liveness transport lock") = Some(transport_activity);
        self.in_flight_tools
            .lock()
            .expect("liveness tools lock")
            .clear();
        self.in_flight_subagents
            .lock()
            .expect("liveness subagents lock")
            .clear();
        self.seen_subagents
            .lock()
            .expect("liveness seen subagents lock")
            .clear();
        self.clear_trailing_output();
        self.clear_scheduled_wakeup();
        self.set_timeout_kind(WatchdogTimeoutKind::None);
        self.touch();
        self.prompt_started.store(true, Ordering::Release);
    }

    pub(crate) fn mark_prompt_ended(&self) {
        self.prompt_started.store(false, Ordering::Release);
        self.clear_trailing_output();
        self.clear_scheduled_wakeup();
        *self
            .parent_session_id
            .lock()
            .expect("liveness parent session lock") = None;
        *self
            .transport_activity
            .lock()
            .expect("liveness transport lock") = None;
        self.in_flight_tools
            .lock()
            .expect("liveness tools lock")
            .clear();
        self.in_flight_subagents
            .lock()
            .expect("liveness subagents lock")
            .clear();
        self.seen_subagents
            .lock()
            .expect("liveness seen subagents lock")
            .clear();
    }

    fn observe_subagent_spawned(&self, info: &crate::protocol::SubagentSpawnedInfo) {
        let id = info.subagent_session_id.trim();
        if id.is_empty() || self.is_parent_session_id(id) {
            return;
        }
        self.clear_trailing_output();
        self.seen_subagents
            .lock()
            .expect("liveness seen subagents lock")
            .insert(id.to_string());
        self.in_flight_subagents
            .lock()
            .expect("liveness subagents lock")
            .insert(id.to_string());
    }

    fn observe_subagent_update(&self, info: &crate::protocol::SubagentUpdateInfo) {
        let id = info.session_id.trim();
        if id.is_empty() || self.is_parent_session_id(id) {
            return;
        }
        if let Some(state_update) = info.state.as_ref() {
            if is_active_subagent_state(&state_update.state) {
                self.clear_trailing_output();
            }
            self.record_subagent_state(id, &state_update.state);
        } else {
            let newly_seen = self
                .seen_subagents
                .lock()
                .expect("liveness seen subagents lock")
                .insert(id.to_string());
            if newly_seen {
                self.clear_trailing_output();
                self.in_flight_subagents
                    .lock()
                    .expect("liveness subagents lock")
                    .insert(id.to_string());
            }
        }
    }

    fn observe_subagent_state_update(&self, info: &crate::protocol::SubagentStateUpdateInfo) {
        let id = info.subagent_session_id.trim();
        if id.is_empty() || self.is_parent_session_id(id) {
            return;
        }
        if let Some(state_str) = extract_subagent_state_str(&info.state) {
            if is_active_subagent_state(state_str) {
                self.clear_trailing_output();
            }
            self.record_subagent_state(id, state_str);
        }
    }

    fn mark_subagent_active(&self, subagent_session_id: &str) {
        let id = subagent_session_id.trim();
        if id.is_empty() || self.is_parent_session_id(id) {
            return;
        }
        self.seen_subagents
            .lock()
            .expect("liveness seen subagents lock")
            .insert(id.to_string());
        self.in_flight_subagents
            .lock()
            .expect("liveness subagents lock")
            .insert(id.to_string());
    }

    pub fn observe_update(&self, update: &SessionUpdate) {
        self.touch();
        match update {
            SessionUpdate::AgentMessageChunk { content } => {
                if let Some(text) = content.as_text() {
                    if !text.trim().is_empty() {
                        self.trailing_output_since_ms
                            .store(now_unix_millis(), Ordering::Release);
                    } else if !text.is_empty() {
                        // Refresh already-armed trailing output on whitespace streaming chunks,
                        // but never arm the post-output guard from whitespace-only pre-tool output.
                        let current = self.trailing_output_since_ms.load(Ordering::Acquire);
                        if current > 0 {
                            self.advance_trailing_output_from(current, now_unix_millis());
                        }
                    }
                }
            }
            SessionUpdate::AgentThoughtChunk { content } => {
                if content.as_text().is_some_and(|text| !text.is_empty()) {
                    self.clear_trailing_output();
                }
            }
            SessionUpdate::ToolCall(info) | SessionUpdate::ToolCallUpdate(info) => {
                self.clear_trailing_output();
                let id = info.tool_call_id.trim();
                let terminal = is_terminal_tool_call_status(info.status.as_deref());
                if !id.is_empty() {
                    let mut tools = self.in_flight_tools.lock().expect("liveness tools lock");
                    if terminal {
                        tools.remove(id);
                    } else {
                        tools.insert(id.to_string());
                    }
                }
                if terminal {
                    if info
                        .extra
                        .get(TOOL_EXTRA_SCHEDULE_CANCELLED)
                        .and_then(Value::as_bool)
                        == Some(true)
                    {
                        self.clear_scheduled_wakeup();
                    } else if let Some(wait_seconds) = info
                        .extra
                        .get(TOOL_EXTRA_SCHEDULE_WAIT_SECONDS)
                        .and_then(Value::as_u64)
                        .filter(|secs| *secs > 0)
                    {
                        self.extend_scheduled_wakeup_by_secs(wait_seconds);
                    }
                }
            }
            SessionUpdate::SubagentSpawned(info) => {
                self.observe_subagent_spawned(info);
            }
            SessionUpdate::SubagentUpdate(info) => {
                self.observe_subagent_update(info);
            }
            SessionUpdate::SubagentStateUpdate(info) => {
                self.observe_subagent_state_update(info);
            }
            SessionUpdate::SessionMessage(info) => {
                self.clear_trailing_output();
                if let Some(recipient) = info
                    .recipient_session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    && !self.is_parent_session_id(recipient)
                {
                    let known_child = self
                        .seen_subagents
                        .lock()
                        .expect("liveness seen subagents lock")
                        .contains(recipient);
                    if known_child {
                        self.in_flight_subagents
                            .lock()
                            .expect("liveness subagents lock")
                            .insert(recipient.to_string());
                    }
                }
            }
            SessionUpdate::Plan { .. }
            | SessionUpdate::SessionMessageChunk(_)
            | SessionUpdate::CompactionUpdate(_) => {
                self.clear_trailing_output();
            }
            _ => {}
        }
    }

    pub fn observe_child_session_update(&self, child_session_id: &str, update: &SessionUpdate) {
        self.touch();
        let id = child_session_id.trim();
        if id.is_empty() || self.is_parent_session_id(id) {
            return;
        }
        match update {
            SessionUpdate::StateUpdate(state_update) => {
                if is_active_subagent_state(&state_update.state) {
                    self.clear_trailing_output();
                }
                self.record_subagent_state(id, &state_update.state);
            }
            SessionUpdate::SubagentSpawned(info) => {
                self.observe_subagent_spawned(info);
            }
            SessionUpdate::SubagentUpdate(info) => {
                self.observe_subagent_update(info);
            }
            SessionUpdate::SubagentStateUpdate(info) => {
                self.observe_subagent_state_update(info);
            }
            SessionUpdate::AgentMessageChunk { content }
            | SessionUpdate::AgentThoughtChunk { content } => {
                if content.as_text().is_some_and(|text| !text.is_empty()) {
                    self.clear_trailing_output();
                    self.mark_subagent_active(id);
                }
            }
            SessionUpdate::ToolCall(_) | SessionUpdate::Plan { .. } => {
                self.clear_trailing_output();
                self.mark_subagent_active(id);
            }
            SessionUpdate::ToolCallUpdate(info) => {
                if !is_terminal_tool_call_status(info.status.as_deref()) {
                    self.clear_trailing_output();
                    self.mark_subagent_active(id);
                } else {
                    let is_active = self
                        .in_flight_subagents
                        .lock()
                        .expect("liveness subagents lock")
                        .contains(id);
                    if is_active {
                        self.clear_trailing_output();
                    }
                }
            }
            SessionUpdate::SessionMessage(info) => {
                // Mirror `AcpEventBridge` outbound-direction guards so a completed child's
                // reply back to the parent session never re-marks that child as in-flight.
                let recipient = info
                    .recipient_session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty());
                let sender = info
                    .sender_session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty());
                self.clear_trailing_output();
                if let Some(rcpt) = recipient
                    && rcpt != id
                {
                    if !self.is_parent_session_id(rcpt) {
                        let known_nested = self
                            .seen_subagents
                            .lock()
                            .expect("liveness seen subagents lock")
                            .contains(rcpt);
                        if known_nested {
                            self.mark_subagent_active(rcpt);
                        }
                    }
                    return;
                }
                if sender == Some(id) && recipient != Some(id) {
                    return;
                }
                self.mark_subagent_active(id);
            }
            SessionUpdate::SessionMessageChunk(_) => {
                // Direction is not carried on chunks; clear trailing output without reopening
                // an already-idle child session.
                self.clear_trailing_output();
            }
            _ => {}
        }
    }

    fn record_subagent_state(&self, subagent_session_id: &str, raw_state: &str) {
        let state = raw_state.trim();
        if state.is_empty() || self.is_parent_session_id(subagent_session_id) {
            return;
        }
        self.seen_subagents
            .lock()
            .expect("liveness seen subagents lock")
            .insert(subagent_session_id.to_string());
        let transitioned_from_active_to_terminal = {
            let mut active = self
                .in_flight_subagents
                .lock()
                .expect("liveness subagents lock");
            if is_terminal_subagent_state(state) {
                active.remove(subagent_session_id)
            } else {
                if is_active_subagent_state(state) {
                    active.insert(subagent_session_id.to_string());
                }
                false
            }
        };
        if transitioned_from_active_to_terminal {
            // Clear any stale pre-completion interim parent text so the parent gets a fresh
            // post-output window once the active native subagent finishes, while ignoring
            // duplicate terminal notifications for already-idle subagents.
            self.clear_trailing_output();
        }
    }

    pub fn enter_permission(self: &Arc<Self>) -> PermissionLivenessGuard {
        self.pending_permissions.fetch_add(1, Ordering::AcqRel);
        self.clear_trailing_output();
        self.touch();
        PermissionLivenessGuard {
            liveness: Arc::clone(self),
        }
    }

    pub fn is_paused(&self) -> bool {
        !self.prompt_started.load(Ordering::Acquire)
            || self.pending_permissions.load(Ordering::Acquire) > 0
            || !self
                .in_flight_tools
                .lock()
                .expect("liveness tools lock")
                .is_empty()
    }

    pub fn in_flight_tool_count(&self) -> usize {
        self.in_flight_tools
            .lock()
            .expect("liveness tools lock")
            .len()
    }

    pub fn in_flight_subagent_count(&self) -> usize {
        self.in_flight_subagents
            .lock()
            .expect("liveness subagents lock")
            .len()
    }

    pub fn pending_permission_count(&self) -> usize {
        self.pending_permissions.load(Ordering::Acquire)
    }

    pub fn last_activity_ms(&self) -> i64 {
        let local = self.last_activity_ms.load(Ordering::Acquire);
        let wire = self
            .transport_activity
            .lock()
            .expect("liveness transport lock")
            .as_ref()
            .map(|handle| handle.load(Ordering::Acquire))
            .unwrap_or(0);
        local.max(wire)
    }
}

pub struct PermissionLivenessGuard {
    liveness: Arc<AcpTurnLiveness>,
}

impl Drop for PermissionLivenessGuard {
    fn drop(&mut self) {
        // Clear trailing output before releasing the permission pause so any chunk emitted
        // during a long approval wait cannot immediately trip the post-output guard.
        self.liveness.clear_trailing_output();
        self.liveness.touch();
        let mut current = self.liveness.pending_permissions.load(Ordering::Acquire);
        while current > 0 {
            match self.liveness.pending_permissions.compare_exchange_weak(
                current,
                current - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(next) => current = next,
            }
        }
    }
}

fn is_active_subagent_state(state: &str) -> bool {
    matches!(
        state.trim().to_ascii_lowercase().as_str(),
        "running" | "requires_action" | "in_progress"
    )
}

fn is_terminal_subagent_state(state: &str) -> bool {
    matches!(
        state.trim().to_ascii_lowercase().as_str(),
        "idle" | "completed" | "failed" | "cancelled" | "canceled" | "unknown" | "done" | "error"
    )
}

fn extract_subagent_state_str(value: &Value) -> Option<&str> {
    match value {
        Value::String(raw) => Some(raw.as_str()),
        Value::Object(map) => map.get("state").and_then(Value::as_str),
        _ => None,
    }
}

/// Spawns an activity-aware inactivity watchdog that pauses while the session is attaching,
/// executing tool calls, or awaiting permission approval, and cancels only after `idle_timeout`
/// elapses with no ACP wire/stderr activity.
pub fn spawn_inactivity_watchdog(
    idle_timeout: Duration,
    liveness: Arc<AcpTurnLiveness>,
    timed_out: Arc<AtomicBool>,
    cancel_tx: watch::Sender<bool>,
    stop_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    spawn_turn_watchdog(
        Some(idle_timeout),
        None,
        liveness,
        timed_out,
        cancel_tx,
        stop_rx,
    )
    .unwrap_or_else(|| tokio::spawn(async {}))
}

/// Spawns a unified ACP turn watchdog supporting both the general inactivity window
/// (`idle_timeout`) and the shorter post-output silence guard (`post_output_idle_timeout`).
///
/// Returns `None` when both timeouts are `None` or zero.
pub fn spawn_turn_watchdog(
    idle_timeout: Option<Duration>,
    post_output_idle_timeout: Option<Duration>,
    liveness: Arc<AcpTurnLiveness>,
    timed_out: Arc<AtomicBool>,
    cancel_tx: watch::Sender<bool>,
    mut stop_rx: watch::Receiver<bool>,
) -> Option<tokio::task::JoinHandle<()>> {
    let idle = idle_timeout.filter(|d| !d.is_zero());
    let post_output = post_output_idle_timeout.filter(|d| !d.is_zero());
    let shortest = match (idle, post_output) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };
    let poll_interval = (shortest / 4).clamp(Duration::from_millis(25), MAX_WATCHDOG_POLL_INTERVAL);
    let idle_ms = idle.map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    let post_output_ms = post_output.map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));

    Some(tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(poll_interval) => {
                    if *stop_rx.borrow() || liveness.is_paused() {
                        continue;
                    }
                    let now = now_unix_millis();
                    let scheduled_until = liveness.scheduled_wakeup_until_ms();
                    if scheduled_until > 0 {
                        if now < scheduled_until {
                            let capped_now = now.min(scheduled_until);
                            liveness.advance_last_activity_to(capped_now);
                            let trailing_since = liveness.trailing_output_since_ms();
                            if trailing_since > 0 {
                                liveness.advance_trailing_output_from(trailing_since, capped_now);
                            }
                            continue;
                        }
                        liveness.clear_scheduled_wakeup_if_matches(scheduled_until);
                        liveness.advance_last_activity_to(scheduled_until);
                        let trailing_since = liveness.trailing_output_since_ms();
                        if trailing_since > 0 {
                            liveness.advance_trailing_output_from(trailing_since, scheduled_until);
                        }
                    }
                    if let Some(limit_ms) = idle_ms {
                        let last_activity = liveness.last_activity_ms();
                        if now.saturating_sub(last_activity) >= limit_ms {
                            let mut effective_activity = last_activity;
                            if let Some(check) = liveness.background_subagent_check() {
                                let bg_state = tokio::task::spawn_blocking(move || check())
                                    .await
                                    .ok()
                                    .flatten();
                                // Fail closed on transient DB/join errors: defer one poll tick
                                // rather than risking a false-positive kill.
                                let Some(bg) = bg_state else {
                                    continue;
                                };
                                let after_check_now = now_unix_millis();
                                if bg.latest_activity_ms > effective_activity {
                                    let clamped = bg.latest_activity_ms.min(after_check_now);
                                    if clamped > effective_activity {
                                        liveness.advance_last_activity_to(clamped);
                                        effective_activity = clamped;
                                    }
                                    if after_check_now.saturating_sub(effective_activity) < limit_ms {
                                        continue;
                                    }
                                }
                            }
                            if *stop_rx.borrow()
                                || liveness.is_paused()
                                || liveness.scheduled_wakeup_until_ms() > now_unix_millis()
                                || liveness.last_activity_ms() > effective_activity
                            {
                                continue;
                            }
                            liveness.set_timeout_kind(WatchdogTimeoutKind::Inactivity);
                            timed_out.store(true, Ordering::Release);
                            let _ = cancel_tx.send(true);
                            return;
                        }
                    }
                    if let Some(limit_ms) = post_output_ms
                        && liveness.in_flight_subagent_count() == 0
                    {
                        let trailing_since = liveness.trailing_output_since_ms();
                        if trailing_since > 0
                            && now.saturating_sub(trailing_since) >= limit_ms
                        {
                            let mut expected_since = trailing_since;
                            if let Some(check) = liveness.background_subagent_check() {
                                let bg_state = tokio::task::spawn_blocking(move || check())
                                    .await
                                    .ok()
                                    .flatten();
                                // Fail closed on transient DB/join errors: defer one poll tick
                                // rather than risking a false-positive kill.
                                let Some(bg) = bg_state else {
                                    continue;
                                };
                                let after_check_now = now_unix_millis();
                                if bg.has_running {
                                    // Advance the baseline while a background child is still
                                    // running so the parent receives a full post-output window
                                    // once the child completes.
                                    liveness.advance_trailing_output_from(
                                        trailing_since,
                                        after_check_now,
                                    );
                                    continue;
                                }
                                if bg.latest_activity_ms > trailing_since {
                                    let effective_since = bg.latest_activity_ms.min(after_check_now);
                                    if effective_since > trailing_since {
                                        liveness.advance_trailing_output_from(
                                            trailing_since,
                                            effective_since,
                                        );
                                        expected_since = effective_since;
                                    }
                                    if after_check_now.saturating_sub(expected_since) < limit_ms {
                                        continue;
                                    }
                                }
                            }
                            // Re-verify liveness after blocking check so concurrent progress
                            // or turn completion never triggers a spurious cancel.
                            if *stop_rx.borrow()
                                || liveness.is_paused()
                                || liveness.in_flight_subagent_count() > 0
                                || liveness.scheduled_wakeup_until_ms() > now_unix_millis()
                                || liveness.trailing_output_since_ms() != expected_since
                            {
                                continue;
                            }
                            liveness.set_timeout_kind(WatchdogTimeoutKind::PostOutputSilence);
                            timed_out.store(true, Ordering::Release);
                            let _ = cancel_tx.send(true);
                            return;
                        }
                    }
                }
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        return;
                    }
                }
            }
        }
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpSessionLifecycle {
    Created,
    Initialized,
    Ready,
    Prompting,
    Cancelling,
    Closed,
}

#[derive(Debug, Clone)]
pub struct AcpSessionConfig {
    pub client_info: ImplementationInfo,
    pub client_capabilities: ClientCapabilities,
    pub transport: AcpTransportConfig,
    /// Optional timeout for `session/prompt`. `Duration::ZERO` disables timeout.
    pub prompt_timeout: Duration,
    /// Maximum time to wait for `session/prompt` to finish draining trailing updates
    /// after `session/cancel` is sent.
    pub cancel_drain_timeout: Duration,
}

impl Default for AcpSessionConfig {
    fn default() -> Self {
        Self {
            client_info: ImplementationInfo {
                name: "ads-acp-kernel".to_string(),
                title: Some("ADS ACP v1 Kernel".to_string()),
                version: env!("CARGO_PKG_VERSION").to_string(),
            },
            client_capabilities: ClientCapabilities::default(),
            transport: AcpTransportConfig::default(),
            prompt_timeout: Duration::ZERO,
            cancel_drain_timeout: DEFAULT_CANCEL_DRAIN_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DesiredConfigAlignment {
    pub mode: Option<SessionMode>,
    pub model: Option<String>,
    pub thought_level: Option<String>,
    pub extra_options: Vec<(String, String)>,
}

impl DesiredConfigAlignment {
    pub fn is_empty(&self) -> bool {
        self.mode.is_none()
            && self.model.is_none()
            && self.thought_level.is_none()
            && self.extra_options.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigAlignmentReport {
    pub mode_changed: bool,
    pub applied_config_ids: Vec<String>,
    pub skipped_config_ids: Vec<String>,
}

#[derive(Clone)]
pub struct AcpPromptRequest {
    pub client_message_id: String,
    pub prompt: Vec<ContentBlock>,
    pub alignment: Option<DesiredConfigAlignment>,
    pub extra: Map<String, Value>,
    pub context: Option<PromptRunContext>,
    pub cancel: Option<watch::Receiver<bool>>,
    pub liveness: Option<Arc<AcpTurnLiveness>>,
    pub retry_fence: Option<Arc<AtomicBool>>,
    pub phase_index_offset: usize,
}

impl AcpPromptRequest {
    pub fn text(client_message_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            client_message_id: client_message_id.into(),
            prompt: vec![ContentBlock::text(text)],
            alignment: None,
            extra: Map::new(),
            context: None,
            cancel: None,
            liveness: None,
            retry_fence: None,
            phase_index_offset: 0,
        }
    }

    pub fn with_blocks(client_message_id: impl Into<String>, prompt: Vec<ContentBlock>) -> Self {
        Self {
            client_message_id: client_message_id.into(),
            prompt,
            alignment: None,
            extra: Map::new(),
            context: None,
            cancel: None,
            liveness: None,
            retry_fence: None,
            phase_index_offset: 0,
        }
    }

    pub fn with_alignment(mut self, alignment: DesiredConfigAlignment) -> Self {
        self.alignment = Some(alignment);
        self
    }

    pub fn with_context(mut self, context: PromptRunContext) -> Self {
        self.context = Some(context);
        self
    }

    pub fn with_cancel(mut self, cancel: watch::Receiver<bool>) -> Self {
        self.cancel = Some(cancel);
        self
    }

    pub fn with_liveness(mut self, liveness: Arc<AcpTurnLiveness>) -> Self {
        self.liveness = Some(liveness);
        self
    }

    pub fn with_retry_fence(mut self, retry_fence: Arc<AtomicBool>) -> Self {
        self.retry_fence = Some(retry_fence);
        self
    }

    pub fn with_phase_index_offset(mut self, offset: usize) -> Self {
        self.phase_index_offset = offset;
        self
    }
}

#[derive(Debug, Clone)]
pub struct AcpTurnResult {
    pub session_id: String,
    pub stop_reason: StopReason,
    pub response_text: String,
    pub thought_text: String,
    pub usage: Option<UsageUpdateInfo>,
    pub response_usage: Option<Value>,
    pub events: Vec<AcpStreamEvent>,
    pub subagent_count: usize,
    pub alignment: ConfigAlignmentReport,
    pub config_options: Vec<ConfigOption>,
    pub available_commands: Vec<AvailableCommand>,
    pub quota_exhausted: Option<QuotaExhaustedDetails>,
}

#[derive(Debug, Clone)]
pub struct LoadedSessionResult {
    pub response: SessionLoadResponse,
    pub replayed_events: Vec<AcpStreamEvent>,
}

struct SessionRuntimeState {
    lifecycle: AcpSessionLifecycle,
    initialize_response: Option<InitializeResponse>,
    session_id: Option<String>,
    has_executed_prompt: bool,
    modes: Option<SessionModeState>,
    config_options: ConfigOptionsState,
    available_commands: Vec<AvailableCommand>,
    active_bridge: Option<Arc<StdMutex<AcpEventBridge>>>,
    active_liveness: Option<Arc<AcpTurnLiveness>>,
    active_permission_cancel: Option<watch::Sender<bool>>,
    close_cancel_tx: watch::Sender<bool>,
    subscriptions: Vec<SubscriptionHandle>,
}

enum SubscriptionHandle {
    Notification(&'static str, Subscription),
    ServerRequest(&'static str, Subscription),
    Close(Subscription),
}

struct LoadSessionGuard<'a> {
    state: &'a StdMutex<SessionRuntimeState>,
    previous_session_id: Option<String>,
    committed: bool,
}

impl Drop for LoadSessionGuard<'_> {
    fn drop(&mut self) {
        let mut guard = self.state.lock().expect("session state lock");
        guard.active_bridge = None;
        if !self.committed {
            guard.session_id = self.previous_session_id.take();
        }
    }
}

#[derive(Clone)]
pub(crate) enum SessionTransport {
    Dedicated(AcpTransport),
    Shared(Arc<SharedConnection>),
}

impl SessionTransport {
    fn is_shared(&self) -> bool {
        matches!(self, Self::Shared(_))
    }

    fn process_identity(&self) -> ProcessIdentity {
        match self {
            Self::Dedicated(transport) => {
                ProcessIdentity::Dedicated(transport.instance_id().to_string())
            }
            Self::Shared(conn) => ProcessIdentity::Shared(conn.process_id()),
        }
    }

    fn raw_transport(&self) -> &AcpTransport {
        match self {
            Self::Dedicated(transport) => transport,
            Self::Shared(conn) => conn.raw_transport(),
        }
    }

    fn pid(&self) -> Option<u32> {
        match self {
            Self::Dedicated(transport) => transport.pid(),
            Self::Shared(conn) => conn.pid(),
        }
    }

    fn is_closed(&self) -> bool {
        match self {
            Self::Dedicated(transport) => transport.is_closed(),
            Self::Shared(conn) => conn.is_closed(),
        }
    }

    fn closed_error(&self) -> AcpError {
        match self {
            Self::Dedicated(transport) => transport.closed_error(),
            Self::Shared(conn) => conn.closed_error(),
        }
    }

    fn io_activity_handle(&self) -> Arc<AtomicI64> {
        match self {
            Self::Dedicated(transport) => transport.io_activity_handle(),
            Self::Shared(conn) => conn.io_activity_handle(),
        }
    }

    async fn start_request(&self, method: &str, params: Value) -> AcpResult<PendingRpc> {
        match self {
            Self::Dedicated(transport) => transport.start_request(method, params).await,
            Self::Shared(conn) => conn.start_request(method, params).await,
        }
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> AcpResult<Value> {
        match self {
            Self::Dedicated(transport) => transport.request(method, params, timeout).await,
            Self::Shared(conn) => conn.request(method, params, timeout).await,
        }
    }

    async fn notify(&self, method: &str, params: Value) -> AcpResult<()> {
        match self {
            Self::Dedicated(transport) => transport.notify(method, params).await,
            Self::Shared(conn) => conn.notify(method, params).await,
        }
    }

    async fn disconnect(&self, cancel_session_id: Option<String>) {
        match self {
            Self::Dedicated(transport) => transport.close().await,
            Self::Shared(conn) => conn.disconnect(cancel_session_id).await,
        }
    }
}

struct ActiveTurnGuard<'a> {
    state: &'a StdMutex<SessionRuntimeState>,
    transport: &'a SessionTransport,
    session_id: String,
    perm_cancel_tx: watch::Sender<bool>,
    completed_cleanly: bool,
}

impl Drop for ActiveTurnGuard<'_> {
    fn drop(&mut self) {
        let _ = self.perm_cancel_tx.send(true);
        let active_bridge = {
            let mut guard = self.state.lock().expect("session state lock");
            let active_bridge = guard.active_bridge.take();
            if let Some(liveness) = guard.active_liveness.take() {
                liveness.mark_prompt_ended();
            }
            guard.active_permission_cancel = None;
            if self.completed_cleanly {
                if !self.transport.is_closed() && guard.lifecycle != AcpSessionLifecycle::Closed {
                    guard.lifecycle = AcpSessionLifecycle::Ready;
                }
            } else {
                // Dropped mid-turn (e.g., outer future cancellation): mark closed and detach or
                // tear down asynchronously so a desynchronized session is never reused.
                guard.lifecycle = AcpSessionLifecycle::Closed;
                let _ = guard.close_cancel_tx.send(true);
                let transport = self.transport.clone();
                let session_id = self.session_id.clone();
                tokio::spawn(async move {
                    transport.disconnect(Some(session_id)).await;
                });
            }
            active_bridge
        };
        if !self.completed_cleanly
            && let Some(bridge) = active_bridge
            && let Ok(mut guard) = bridge.lock()
        {
            guard.seal_active_assistant_phase(now_unix_millis());
            // Keep `background_async` subagents out of in-memory bridge finalization:
            // `ads-http::ws::finalize_parent_turn_running_subagents` resolves them
            // authoritatively against SQLite so completed background subagents are not polluted.
            guard.finalize_unfinished_subagents_with(
                "cancelled",
                "Subagent cancelled because parent turn was interrupted.",
                false,
            );
        }
    }
}

pub struct AcpSession {
    transport: SessionTransport,
    driver: Arc<dyn AcpDriver>,
    config: AcpSessionConfig,
    permission_handler: Arc<dyn PermissionHandler>,
    state: Arc<StdMutex<SessionRuntimeState>>,
    turn_lock: Mutex<()>,
}

impl Drop for AcpSession {
    fn drop(&mut self) {
        let guard = self.state.lock().expect("session state lock");
        if let Some(cancel_tx) = guard.active_permission_cancel.as_ref() {
            let _ = cancel_tx.send(true);
        }
        let _ = guard.close_cancel_tx.send(true);
    }
}

impl AcpSession {
    pub async fn spawn(
        driver: Arc<dyn AcpDriver>,
        launch_context: &AcpLaunchContext,
        permission_handler: Arc<dyn PermissionHandler>,
        config: AcpSessionConfig,
    ) -> AcpResult<Arc<Self>> {
        let launch_spec = driver.launch_spec(launch_context)?;
        let driver_for_stdout = Arc::clone(&driver);
        let interceptor: StdoutLineInterceptor =
            Arc::new(move |line| driver_for_stdout.intercept_non_json_stdout_line(line));
        let transport = AcpTransport::spawn_with_interceptor(
            &launch_spec,
            config.transport.clone(),
            Some(interceptor),
        )
        .await?;
        Ok(Self::from_transport(transport, driver, permission_handler, config).await)
    }

    pub async fn from_transport(
        transport: AcpTransport,
        driver: Arc<dyn AcpDriver>,
        permission_handler: Arc<dyn PermissionHandler>,
        config: AcpSessionConfig,
    ) -> Arc<Self> {
        Self::from_transport_inner(transport, None, driver, permission_handler, config).await
    }

    /// Creates a dedicated 1:1 `AcpSession` from an already-initialized `AcpTransport`
    /// (used when a driver requested pooling but the agent did not advertise `session/close`).
    pub(crate) async fn from_initialized_transport(
        transport: AcpTransport,
        initialize: InitializeResponse,
        driver: Arc<dyn AcpDriver>,
        permission_handler: Arc<dyn PermissionHandler>,
        config: AcpSessionConfig,
    ) -> Arc<Self> {
        Self::from_transport_inner(
            transport,
            Some(initialize),
            driver,
            permission_handler,
            config,
        )
        .await
    }

    async fn from_transport_inner(
        transport: AcpTransport,
        initial_initialize: Option<InitializeResponse>,
        driver: Arc<dyn AcpDriver>,
        permission_handler: Arc<dyn PermissionHandler>,
        config: AcpSessionConfig,
    ) -> Arc<Self> {
        let (close_cancel_tx, _) = watch::channel(transport.is_closed());
        let lifecycle = if transport.is_closed() {
            AcpSessionLifecycle::Closed
        } else if initial_initialize.is_some() {
            AcpSessionLifecycle::Initialized
        } else {
            AcpSessionLifecycle::Created
        };
        let state = Arc::new(StdMutex::new(SessionRuntimeState {
            lifecycle,
            initialize_response: initial_initialize,
            session_id: None,
            has_executed_prompt: false,
            modes: None,
            config_options: ConfigOptionsState::default(),
            available_commands: Vec::new(),
            active_bridge: None,
            active_liveness: None,
            active_permission_cancel: None,
            close_cancel_tx,
            subscriptions: Vec::new(),
        }));

        // All transport handlers capture only Weak<SessionRuntimeState> and never hold a
        // strong AcpTransport clone, avoiding reference cycles so Drop always works.
        let update_state = Arc::downgrade(&state);
        let update_driver = Arc::clone(&driver);
        let update_sub = transport
            .on_notification("session/update", move |params, _| {
                if let Some(state) = update_state.upgrade() {
                    handle_session_update(&state, update_driver.as_ref(), params);
                }
            })
            .await;

        let perm_state = Arc::downgrade(&state);
        let perm_handler = Arc::clone(&permission_handler);
        let perm_sub = transport
            .on_server_request("session/request_permission", move |params, _, rpc_id| {
                let perm_state = perm_state.clone();
                let perm_handler = Arc::clone(&perm_handler);
                async move {
                    let parsed: RequestPermissionParams =
                        serde_json::from_value(params).map_err(|error| {
                            AcpError::InvalidResponse {
                                method: "session/request_permission".to_string(),
                                message: error.to_string(),
                            }
                        })?;
                    let Some(state) = perm_state.upgrade() else {
                        let response = RequestPermissionResponse {
                            outcome: PermissionOutcome::Cancelled,
                        };
                        return serde_json::to_value(response).map_err(|error| {
                            AcpError::InvalidResponse {
                                method: "session/request_permission".to_string(),
                                message: error.to_string(),
                            }
                        });
                    };
                    let (cancel_rx, active_liveness) = {
                        let guard = state.lock().expect("session state lock");
                        let cancel_rx = if let Some(tx) = guard.active_permission_cancel.as_ref() {
                            tx.subscribe()
                        } else {
                            guard.close_cancel_tx.subscribe()
                        };
                        (cancel_rx, guard.active_liveness.clone())
                    };
                    let _liveness_guard = active_liveness
                        .as_ref()
                        .map(AcpTurnLiveness::enter_permission);
                    let options = parsed.options.clone();
                    let request = PendingPermissionRequest {
                        request_id: format!("acp-perm-{rpc_id}-{}", uuid::Uuid::new_v4().simple()),
                        session_id: parsed.session_id,
                        tool_call: parsed.tool_call,
                        options: parsed.options,
                    };
                    let outcome: PermissionOutcome =
                        perm_handler.request_permission(request, cancel_rx).await;
                    let approved = match &outcome {
                        PermissionOutcome::Selected { option_id } => options
                            .iter()
                            .find(|option| option.option_id == *option_id)
                            .is_none_or(|option| {
                                matches!(
                                    option.kind,
                                    PermissionOptionKind::AllowOnce
                                        | PermissionOptionKind::AllowAlways
                                )
                            }),
                        PermissionOutcome::Cancelled => false,
                    };
                    if approved {
                        let mut guard = state.lock().expect("session state lock");
                        if matches!(
                            guard.lifecycle,
                            AcpSessionLifecycle::Prompting | AcpSessionLifecycle::Cancelling
                        ) {
                            guard.has_executed_prompt = true;
                        }
                        if let Some(bridge) = guard.active_bridge.as_ref() {
                            bridge
                                .lock()
                                .expect("turn bridge lock")
                                .mark_permission_approved();
                        }
                    }
                    let response = RequestPermissionResponse { outcome };
                    serde_json::to_value(response).map_err(|error| AcpError::InvalidResponse {
                        method: "session/request_permission".to_string(),
                        message: error.to_string(),
                    })
                }
            })
            .await;

        let close_state = Arc::downgrade(&state);
        let close_sub = transport
            .on_close(move |_| {
                if let Some(state) = close_state.upgrade() {
                    let mut guard = state.lock().expect("session state lock");
                    guard.lifecycle = AcpSessionLifecycle::Closed;
                    if let Some(cancel_tx) = guard.active_permission_cancel.as_ref() {
                        let _ = cancel_tx.send(true);
                    }
                    let _ = guard.close_cancel_tx.send(true);
                }
            })
            .await;

        {
            let mut guard = state.lock().expect("session state lock");
            guard.subscriptions.push(SubscriptionHandle::Notification(
                "session/update",
                update_sub,
            ));
            guard.subscriptions.push(SubscriptionHandle::ServerRequest(
                "session/request_permission",
                perm_sub,
            ));
            guard
                .subscriptions
                .push(SubscriptionHandle::Close(close_sub));
        }

        Arc::new(Self {
            transport: SessionTransport::Dedicated(transport),
            driver,
            config,
            permission_handler,
            state,
            turn_lock: Mutex::new(()),
        })
    }

    pub(crate) fn from_shared_connection(
        connection: Arc<SharedConnection>,
        driver: Arc<dyn AcpDriver>,
        permission_handler: Arc<dyn PermissionHandler>,
        config: AcpSessionConfig,
    ) -> Arc<Self> {
        let cached_init = connection.cached_initialize();
        let closed = connection.is_closed();
        let lifecycle = if closed {
            AcpSessionLifecycle::Closed
        } else {
            AcpSessionLifecycle::Initialized
        };
        let (close_cancel_tx, _) = watch::channel(closed);
        let state = Arc::new(StdMutex::new(SessionRuntimeState {
            lifecycle,
            initialize_response: Some(cached_init),
            session_id: None,
            has_executed_prompt: false,
            modes: None,
            config_options: ConfigOptionsState::default(),
            available_commands: Vec::new(),
            active_bridge: None,
            active_liveness: None,
            active_permission_cancel: None,
            close_cancel_tx,
            subscriptions: Vec::new(),
        }));

        // All callbacks capture ONLY Weak<SessionRuntimeState> to avoid reference cycles.
        let update_state = Arc::downgrade(&state);
        let update_driver = Arc::clone(&driver);
        connection.set_update_handler(move |params, _| {
            if let Some(state) = update_state.upgrade() {
                handle_session_update(&state, update_driver.as_ref(), params);
            }
        });

        let perm_state = Arc::downgrade(&state);
        let perm_handler = Arc::clone(&permission_handler);
        connection.set_permission_handler(move |params, _, rpc_id| {
            let perm_state = perm_state.clone();
            let perm_handler = Arc::clone(&perm_handler);
            async move {
                let parsed: RequestPermissionParams =
                    serde_json::from_value(params).map_err(|error| AcpError::InvalidResponse {
                        method: "session/request_permission".to_string(),
                        message: error.to_string(),
                    })?;
                let Some(state) = perm_state.upgrade() else {
                    let response = RequestPermissionResponse {
                        outcome: PermissionOutcome::Cancelled,
                    };
                    return serde_json::to_value(response).map_err(|error| {
                        AcpError::InvalidResponse {
                            method: "session/request_permission".to_string(),
                            message: error.to_string(),
                        }
                    });
                };
                let (cancel_rx, active_liveness) = {
                    let guard = state.lock().expect("session state lock");
                    let cancel_rx = if let Some(tx) = guard.active_permission_cancel.as_ref() {
                        tx.subscribe()
                    } else {
                        guard.close_cancel_tx.subscribe()
                    };
                    (cancel_rx, guard.active_liveness.clone())
                };
                let _liveness_guard = active_liveness
                    .as_ref()
                    .map(AcpTurnLiveness::enter_permission);
                let options = parsed.options.clone();
                let request = PendingPermissionRequest {
                    request_id: format!("acp-perm-{rpc_id}-{}", uuid::Uuid::new_v4().simple()),
                    session_id: parsed.session_id,
                    tool_call: parsed.tool_call,
                    options: parsed.options,
                };
                let outcome: PermissionOutcome =
                    perm_handler.request_permission(request, cancel_rx).await;
                let approved = match &outcome {
                    PermissionOutcome::Selected { option_id } => options
                        .iter()
                        .find(|option| option.option_id == *option_id)
                        .is_none_or(|option| {
                            matches!(
                                option.kind,
                                PermissionOptionKind::AllowOnce | PermissionOptionKind::AllowAlways
                            )
                        }),
                    PermissionOutcome::Cancelled => false,
                };
                if approved {
                    let mut guard = state.lock().expect("session state lock");
                    if matches!(
                        guard.lifecycle,
                        AcpSessionLifecycle::Prompting | AcpSessionLifecycle::Cancelling
                    ) {
                        guard.has_executed_prompt = true;
                    }
                    if let Some(bridge) = guard.active_bridge.as_ref() {
                        bridge
                            .lock()
                            .expect("turn bridge lock")
                            .mark_permission_approved();
                    }
                }
                let response = RequestPermissionResponse { outcome };
                serde_json::to_value(response).map_err(|error| AcpError::InvalidResponse {
                    method: "session/request_permission".to_string(),
                    message: error.to_string(),
                })
            }
        });

        let close_state = Arc::downgrade(&state);
        connection.set_close_handler(move |_| {
            if let Some(state) = close_state.upgrade() {
                let mut guard = state.lock().expect("session state lock");
                guard.lifecycle = AcpSessionLifecycle::Closed;
                if let Some(cancel_tx) = guard.active_permission_cancel.as_ref() {
                    let _ = cancel_tx.send(true);
                }
                let _ = guard.close_cancel_tx.send(true);
            }
        });

        Arc::new(Self {
            transport: SessionTransport::Shared(connection),
            driver,
            config,
            permission_handler,
            state,
            turn_lock: Mutex::new(()),
        })
    }

    pub fn transport(&self) -> &AcpTransport {
        self.transport.raw_transport()
    }

    pub fn is_shared(&self) -> bool {
        self.transport.is_shared()
    }

    pub(crate) fn process_identity(&self) -> ProcessIdentity {
        self.transport.process_identity()
    }

    pub fn driver(&self) -> &dyn AcpDriver {
        self.driver.as_ref()
    }

    pub fn permission_handler(&self) -> &Arc<dyn PermissionHandler> {
        &self.permission_handler
    }

    pub fn is_closed(&self) -> bool {
        self.transport.is_closed() || self.lifecycle() == AcpSessionLifecycle::Closed
    }

    pub fn lifecycle(&self) -> AcpSessionLifecycle {
        self.state.lock().expect("session state lock").lifecycle
    }

    pub fn session_id(&self) -> Option<String> {
        self.state
            .lock()
            .expect("session state lock")
            .session_id
            .clone()
    }

    /// Returns true once this session was resumed/loaded or has executed (or observed turn
    /// progress during) at least one `session/prompt` turn.
    pub fn has_executed_prompt(&self) -> bool {
        self.state
            .lock()
            .expect("session state lock")
            .has_executed_prompt
    }

    pub fn initialize_response(&self) -> Option<InitializeResponse> {
        self.state
            .lock()
            .expect("session state lock")
            .initialize_response
            .clone()
    }

    pub fn agent_capabilities(&self) -> AgentCapabilities {
        self.state
            .lock()
            .expect("session state lock")
            .initialize_response
            .as_ref()
            .map(|response| response.agent_capabilities.clone())
            .unwrap_or_default()
    }

    pub fn modes(&self) -> Option<SessionModeState> {
        self.state.lock().expect("session state lock").modes.clone()
    }

    pub fn current_mode_id(&self) -> Option<String> {
        let guard = self.state.lock().expect("session state lock");
        guard
            .modes
            .as_ref()
            .map(|modes| modes.current_mode_id.clone())
            .or_else(|| {
                guard
                    .config_options
                    .resolve_mode()
                    .map(|option| option.current_value.clone())
            })
    }

    pub fn config_options(&self) -> Vec<ConfigOption> {
        self.state
            .lock()
            .expect("session state lock")
            .config_options
            .snapshot()
    }

    pub fn config_option_by_id(&self, id: &str) -> Option<ConfigOption> {
        self.state
            .lock()
            .expect("session state lock")
            .config_options
            .get_by_id(id)
            .cloned()
    }

    pub fn config_option_by_category(&self, category: &str) -> Option<ConfigOption> {
        self.state
            .lock()
            .expect("session state lock")
            .config_options
            .get_by_category(category)
            .cloned()
    }

    pub fn available_commands(&self) -> Vec<AvailableCommand> {
        self.state
            .lock()
            .expect("session state lock")
            .available_commands
            .clone()
    }

    pub async fn initialize(&self) -> AcpResult<InitializeResponse> {
        if let Some(existing) = self.initialize_response() {
            return Ok(existing);
        }
        let params = InitializeRequest {
            protocol_version: ACP_PROTOCOL_VERSION,
            client_capabilities: self
                .driver
                .client_capabilities(self.config.client_capabilities.clone()),
            client_info: Some(self.config.client_info.clone()),
        };
        let value = self
            .rpc_request(
                "initialize",
                serde_json::to_value(params).unwrap(),
                Some(self.config.transport.effective_lifecycle_rpc_timeout()),
            )
            .await?;
        let response: InitializeResponse =
            serde_json::from_value(value).map_err(|error| AcpError::InvalidResponse {
                method: "initialize".to_string(),
                message: error.to_string(),
            })?;
        if response.protocol_version != ACP_PROTOCOL_VERSION {
            return Err(AcpError::InvalidResponse {
                method: "initialize".to_string(),
                message: format!(
                    "unsupported ACP protocol version {} (expected {})",
                    response.protocol_version, ACP_PROTOCOL_VERSION
                ),
            });
        }
        let mut guard = self.state.lock().expect("session state lock");
        guard.initialize_response = Some(response.clone());
        if guard.lifecycle == AcpSessionLifecycle::Created {
            guard.lifecycle = AcpSessionLifecycle::Initialized;
        }
        Ok(response)
    }

    pub async fn authenticate(&self, method_id: &str) -> AcpResult<Value> {
        self.ensure_initialized()?;
        let method_id = method_id.trim();
        if method_id.is_empty() {
            return Err(AcpError::InvalidState(
                "auth method_id cannot be empty for authenticate".to_string(),
            ));
        }
        let log_offset = self.driver.snapshot_log_offset(self.transport.pid());
        match &self.transport {
            SessionTransport::Dedicated(_) => {
                self.rpc_request("authenticate", json!({ "methodId": method_id }), None)
                    .await
            }
            SessionTransport::Shared(conn) => conn
                .authenticate(method_id)
                .await
                .map_err(|error| self.map_error_with_offset(error, log_offset)),
        }
    }

    pub async fn new_session(&self, context: &AcpSessionContext) -> AcpResult<SessionNewResponse> {
        self.ensure_initialized()?;
        let initialize = self.initialize_response();
        let cwd = resolve_session_cwd(context);
        let request = SessionNewRequest {
            cwd,
            mcp_servers: context.mcp_servers.clone(),
            extra: self
                .driver
                .extra_session_new_params(context, initialize.as_ref()),
        };
        let timeout = self.config.transport.effective_lifecycle_rpc_timeout();
        let log_offset = self.driver.snapshot_log_offset(self.transport.pid());
        let value = match &self.transport {
            SessionTransport::Dedicated(_) => {
                self.rpc_request(
                    "session/new",
                    serde_json::to_value(request).unwrap(),
                    Some(timeout),
                )
                .await?
            }
            SessionTransport::Shared(conn) => conn
                .open_session_new(serde_json::to_value(request).unwrap(), timeout)
                .await
                .map_err(|error| self.map_error_with_offset(error, log_offset))?,
        };
        let raw_claimed_sid = value
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let response: SessionNewResponse = match serde_json::from_value(value) {
            Ok(response) => response,
            Err(error) => {
                if let (SessionTransport::Shared(conn), Some(sid)) =
                    (&self.transport, raw_claimed_sid.as_deref())
                {
                    conn.release_session(sid);
                }
                return Err(AcpError::InvalidResponse {
                    method: "session/new".to_string(),
                    message: error.to_string(),
                });
            }
        };
        if response.session_id.trim().is_empty() {
            if let (SessionTransport::Shared(conn), Some(sid)) =
                (&self.transport, raw_claimed_sid.as_deref())
            {
                conn.release_session(sid);
            }
            return Err(AcpError::InvalidResponse {
                method: "session/new".to_string(),
                message: "missing non-empty sessionId".to_string(),
            });
        }
        {
            let mut guard = self.state.lock().expect("session state lock");
            guard.session_id = Some(response.session_id.clone());
            guard.has_executed_prompt = false;
            if response.modes.is_some() {
                guard.modes = response.modes.clone();
            }
            if !response.config_options.is_empty() {
                guard
                    .config_options
                    .replace_all(response.config_options.clone());
            }
            guard.lifecycle = AcpSessionLifecycle::Ready;
        }
        if let SessionTransport::Shared(conn) = &self.transport {
            conn.flush_unclaimed_for_session(&response.session_id);
        }
        Ok(response)
    }

    pub async fn resume_session(
        &self,
        session_id: &str,
        context: &AcpSessionContext,
    ) -> AcpResult<SessionResumeResponse> {
        self.ensure_initialized()?;
        if !self.agent_capabilities().supports_resume() {
            return Err(AcpError::UnsupportedCapability(
                "session/resume".to_string(),
            ));
        }
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return Err(AcpError::InvalidState(
                "session_id cannot be empty for session/resume".to_string(),
            ));
        }
        let cwd = resolve_session_cwd(context);
        let request = SessionResumeRequest {
            session_id: session_id.to_string(),
            cwd,
            mcp_servers: context.mcp_servers.clone(),
            extra: Map::new(),
        };
        let timeout = self.config.transport.effective_lifecycle_rpc_timeout();
        let log_offset = self.driver.snapshot_log_offset(self.transport.pid());
        let value = match &self.transport {
            SessionTransport::Dedicated(_) => {
                self.rpc_request(
                    "session/resume",
                    serde_json::to_value(request).unwrap(),
                    Some(timeout),
                )
                .await?
            }
            SessionTransport::Shared(conn) => conn
                .open_session_existing(
                    "session/resume",
                    session_id,
                    serde_json::to_value(request).unwrap(),
                    timeout,
                )
                .await
                .map_err(|error| self.map_error_with_offset(error, log_offset))?,
        };
        let raw_resolved_sid = value
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let response: SessionResumeResponse = if value.is_null() {
            SessionResumeResponse::default()
        } else {
            match serde_json::from_value(value) {
                Ok(response) => response,
                Err(error) => {
                    if let SessionTransport::Shared(conn) = &self.transport {
                        conn.release_session(session_id);
                        if let Some(resolved) = raw_resolved_sid.as_deref()
                            && resolved != session_id
                        {
                            conn.release_session(resolved);
                        }
                    }
                    return Err(AcpError::InvalidResponse {
                        method: "session/resume".to_string(),
                        message: error.to_string(),
                    });
                }
            }
        };
        let resolved_session_id = response
            .session_id
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| session_id.to_string());
        {
            let mut guard = self.state.lock().expect("session state lock");
            guard.session_id = Some(resolved_session_id.clone());
            guard.has_executed_prompt = true;
            if response.modes.is_some() {
                guard.modes = response.modes.clone();
            }
            if !response.config_options.is_empty() {
                guard
                    .config_options
                    .replace_all(response.config_options.clone());
            }
            guard.lifecycle = AcpSessionLifecycle::Ready;
        }
        if let SessionTransport::Shared(conn) = &self.transport {
            conn.flush_unclaimed_for_session(&resolved_session_id);
        }
        Ok(response)
    }

    pub async fn load_session(
        &self,
        session_id: &str,
        context: &AcpSessionContext,
        replay_context: Option<PromptRunContext>,
    ) -> AcpResult<LoadedSessionResult> {
        self.ensure_initialized()?;
        if !self.agent_capabilities().supports_load_session() {
            return Err(AcpError::UnsupportedCapability("loadSession".to_string()));
        }
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return Err(AcpError::InvalidState(
                "session_id cannot be empty for session/load".to_string(),
            ));
        }
        let bridge = Arc::new(StdMutex::new(AcpEventBridge::new(
            format!("load-{session_id}"),
            replay_context,
        )));
        let previous_session_id = {
            let mut guard = self.state.lock().expect("session state lock");
            let prev = guard.session_id.replace(session_id.to_string());
            guard.active_bridge = Some(Arc::clone(&bridge));
            prev
        };
        let mut load_guard = LoadSessionGuard {
            state: &self.state,
            previous_session_id,
            committed: false,
        };

        let cwd = resolve_session_cwd(context);
        let request = SessionLoadRequest {
            session_id: session_id.to_string(),
            cwd,
            mcp_servers: context.mcp_servers.clone(),
            extra: Map::new(),
        };
        let timeout = self.config.transport.effective_lifecycle_rpc_timeout();
        let log_offset = self.driver.snapshot_log_offset(self.transport.pid());
        let value = match &self.transport {
            SessionTransport::Dedicated(_) => {
                self.rpc_request(
                    "session/load",
                    serde_json::to_value(request).unwrap(),
                    Some(timeout),
                )
                .await?
            }
            SessionTransport::Shared(conn) => conn
                .open_session_existing(
                    "session/load",
                    session_id,
                    serde_json::to_value(request).unwrap(),
                    timeout,
                )
                .await
                .map_err(|error| self.map_error_with_offset(error, log_offset))?,
        };

        let raw_resolved_sid = value
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let response: SessionLoadResponse = if value.is_null() {
            SessionLoadResponse::default()
        } else {
            match serde_json::from_value(value) {
                Ok(response) => response,
                Err(error) => {
                    if let SessionTransport::Shared(conn) = &self.transport {
                        conn.release_session(session_id);
                        if let Some(resolved) = raw_resolved_sid.as_deref()
                            && resolved != session_id
                        {
                            conn.release_session(resolved);
                        }
                    }
                    return Err(AcpError::InvalidResponse {
                        method: "session/load".to_string(),
                        message: error.to_string(),
                    });
                }
            }
        };
        let resolved_session_id = response
            .session_id
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| session_id.to_string());
        {
            let mut guard = self.state.lock().expect("session state lock");
            guard.session_id = Some(resolved_session_id.clone());
            guard.has_executed_prompt = true;
            if response.modes.is_some() {
                guard.modes = response.modes.clone();
            }
            if !response.config_options.is_empty() {
                guard
                    .config_options
                    .replace_all(response.config_options.clone());
            }
            guard.lifecycle = AcpSessionLifecycle::Ready;
        }
        if let SessionTransport::Shared(conn) = &self.transport {
            conn.flush_unclaimed_for_session(&resolved_session_id);
        }
        load_guard.committed = true;
        drop(load_guard);

        let replayed_events = bridge.lock().expect("replay bridge lock").events().to_vec();
        Ok(LoadedSessionResult {
            response,
            replayed_events,
        })
    }

    pub async fn set_mode(&self, mode: &SessionMode) -> AcpResult<bool> {
        let session_id = self.require_session_id()?;
        let target_mode_id = self.driver.map_mode_id(mode);
        if self.current_mode_id().as_deref() == Some(target_mode_id.as_str()) {
            return Ok(false);
        }
        // Per ACP v1, if the agent exposes mode via `configOptions` (`category: "mode"`)
        // without legacy `modes`, route through `session/set_config_option`.
        let mode_config_id = {
            let guard = self.state.lock().expect("session state lock");
            if guard.modes.is_none() {
                guard
                    .config_options
                    .resolve_mode()
                    .map(|option| option.id.clone())
            } else {
                None
            }
        };
        if let Some(config_id) = mode_config_id {
            return self.set_config_option(&config_id, &target_mode_id).await;
        }

        let request = SessionSetModeRequest {
            session_id,
            mode_id: target_mode_id.clone(),
        };
        let value = self
            .rpc_request(
                "session/set_mode",
                serde_json::to_value(request).unwrap(),
                None,
            )
            .await?;
        let response: SessionSetModeResponse = if value.is_null() {
            SessionSetModeResponse::default()
        } else {
            serde_json::from_value(value).unwrap_or_default()
        };
        let mut guard = self.state.lock().expect("session state lock");
        if let Some(modes) = response.modes {
            guard.modes = Some(modes);
        } else if let Some(modes) = guard.modes.as_mut() {
            modes.current_mode_id = target_mode_id;
        } else {
            guard.modes = Some(SessionModeState {
                current_mode_id: target_mode_id,
                available_modes: Vec::new(),
            });
        }
        Ok(true)
    }

    pub async fn set_config_option(&self, config_id: &str, value: &str) -> AcpResult<bool> {
        let session_id = self.require_session_id()?;
        if let Some(existing) = self.config_option_by_id(config_id)
            && existing.current_value == value
        {
            return Ok(false);
        }
        let request = SessionSetConfigOptionRequest {
            session_id,
            config_id: config_id.to_string(),
            value: value.to_string(),
        };
        let raw = self
            .rpc_request(
                "session/set_config_option",
                serde_json::to_value(request).unwrap(),
                None,
            )
            .await?;
        let response: SessionSetConfigOptionResponse = if raw.is_null() {
            SessionSetConfigOptionResponse::default()
        } else {
            serde_json::from_value(raw).map_err(|error| AcpError::InvalidResponse {
                method: "session/set_config_option".to_string(),
                message: error.to_string(),
            })?
        };
        let mut guard = self.state.lock().expect("session state lock");
        if !response.config_options.is_empty() {
            guard.config_options.replace_all(response.config_options);
        } else {
            let mut snapshot = guard.config_options.snapshot();
            if let Some(option) = snapshot.iter_mut().find(|opt| opt.id == config_id) {
                option.current_value = value.to_string();
                guard.config_options.replace_all(snapshot);
            }
        }
        Ok(true)
    }

    /// Performs idempotent `session/set_mode` and `session/set_config_option` alignment.
    ///
    /// When both `model` and `thought_level` are specified, `model` is always aligned
    /// strictly before `thought_level` so any model-dependent thought options returned
    /// by the agent are refreshed before setting `thought_level`.
    pub async fn align_config(
        &self,
        desired: &DesiredConfigAlignment,
    ) -> AcpResult<ConfigAlignmentReport> {
        let initial_desired = {
            let guard = self.state.lock().expect("session state lock");
            self.driver.resolve_alignment(
                &guard.config_options,
                guard.modes.as_ref(),
                desired.clone(),
            )
        };
        let mut report = ConfigAlignmentReport::default();
        if let Some(mode) = initial_desired.mode.as_ref() {
            report.mode_changed = self.set_mode(mode).await?;
        }

        if let Some(desired_model) = initial_desired
            .model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let mapped = self.driver.map_model_id(desired_model);
            let model_option = {
                let guard = self.state.lock().expect("session state lock");
                guard.config_options.resolve_model().cloned()
            };
            if let Some(option) = model_option {
                if self.set_config_option(&option.id, &mapped).await? {
                    report.applied_config_ids.push(option.id);
                } else {
                    report.skipped_config_ids.push(option.id);
                }
            }
        }

        // Re-resolve after `model` alignment so updated `configOptions` returned by
        // `session/set_config_option` govern `thought_level` validation and mapping.
        let post_model_desired = {
            let guard = self.state.lock().expect("session state lock");
            let mut post_input = desired.clone();
            if initial_desired.thought_level.is_some()
                && post_input
                    .thought_level
                    .as_deref()
                    .is_none_or(|value| value.trim().is_empty())
            {
                post_input.thought_level = initial_desired.thought_level.clone();
            }
            self.driver
                .resolve_alignment(&guard.config_options, guard.modes.as_ref(), post_input)
        };

        if let Some(desired_thought) = post_model_desired
            .thought_level
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let mapped = self.driver.map_thought_level(desired_thought);
            let thought_option = {
                let guard = self.state.lock().expect("session state lock");
                guard.config_options.resolve_thought_level().cloned()
            };
            if let Some(option) = thought_option {
                if self.set_config_option(&option.id, &mapped).await? {
                    report.applied_config_ids.push(option.id);
                } else {
                    report.skipped_config_ids.push(option.id);
                }
            }
        }

        for (config_id, value) in &initial_desired.extra_options {
            if self.set_config_option(config_id, value).await? {
                report.applied_config_ids.push(config_id.clone());
            } else {
                report.skipped_config_ids.push(config_id.clone());
            }
        }

        Ok(report)
    }

    pub async fn send_cancel(&self) -> AcpResult<()> {
        let session_id = self.require_session_id()?;
        {
            let mut guard = self.state.lock().expect("session state lock");
            if guard.lifecycle == AcpSessionLifecycle::Prompting {
                guard.lifecycle = AcpSessionLifecycle::Cancelling;
            }
            if let Some(cancel_tx) = guard.active_permission_cancel.as_ref() {
                let _ = cancel_tx.send(true);
            }
        }
        let params = SessionCancelParams { session_id };
        self.transport
            .notify("session/cancel", serde_json::to_value(params).unwrap())
            .await
    }

    pub async fn prompt(&self, request: AcpPromptRequest) -> AcpResult<AcpTurnResult> {
        let _turn_guard = self.turn_lock.lock().await;
        if self.is_closed() {
            return Err(self.transport.closed_error());
        }
        let session_id = self.require_session_id()?;
        if request
            .cancel
            .as_ref()
            .is_some_and(|cancel| *cancel.borrow())
        {
            return Err(AcpError::Cancelled);
        }

        let alignment = if let Some(desired) = request.alignment.as_ref()
            && !desired.is_empty()
        {
            self.align_config(desired).await?
        } else {
            ConfigAlignmentReport::default()
        };

        // Re-check cancellation after alignment so we never send `session/prompt`
        // (or race `session/cancel` before `session/prompt`) if already cancelled.
        if request
            .cancel
            .as_ref()
            .is_some_and(|cancel| *cancel.borrow())
        {
            return Err(AcpError::Cancelled);
        }

        let transcript_data_dirs = self
            .driver
            .transcript_data_dirs()
            .into_iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect::<Vec<_>>();
        let mut event_bridge =
            AcpEventBridge::new(request.client_message_id.clone(), request.context.clone())
                .with_parent_session_id(session_id.clone())
                .with_runtime_id(self.driver.id())
                .with_transcript_data_dirs(transcript_data_dirs)
                .with_phase_index_offset(request.phase_index_offset);
        if let Some(retry_fence) = request.retry_fence.clone() {
            event_bridge = event_bridge.with_retry_fence(retry_fence);
        }
        let bridge = Arc::new(StdMutex::new(event_bridge));
        let (perm_cancel_tx, _perm_cancel_rx) = watch::channel(false);
        if let Some(liveness) = request.liveness.as_ref() {
            liveness.mark_prompt_started(&session_id, self.transport.io_activity_handle());
        }
        {
            let mut guard = self.state.lock().expect("session state lock");
            guard.lifecycle = AcpSessionLifecycle::Prompting;
            guard.active_bridge = Some(Arc::clone(&bridge));
            guard.active_liveness = request.liveness.clone();
            guard.active_permission_cancel = Some(perm_cancel_tx.clone());
        }
        let mut active_guard = ActiveTurnGuard {
            state: &self.state,
            transport: &self.transport,
            session_id: session_id.clone(),
            perm_cancel_tx: perm_cancel_tx.clone(),
            completed_cleanly: false,
        };

        let rpc_params = SessionPromptRequest {
            session_id: session_id.clone(),
            prompt: request.prompt,
            extra: request.extra,
        };
        let prompt_timeout = self.config.prompt_timeout;
        let log_offset = self.driver.snapshot_log_offset(self.transport.pid());
        let turn_baseline = self.driver.snapshot_turn_baseline(&session_id);
        let prompt_result = self
            .execute_prompt_with_cancel(
                serde_json::to_value(rpc_params).unwrap(),
                prompt_timeout,
                request.cancel,
                &perm_cancel_tx,
                log_offset,
            )
            .await;

        let settled_cleanly = match &prompt_result {
            Ok(_) => true,
            Err(error) => !error.is_timeout(),
        };
        if !settled_cleanly {
            // A timed-out prompt or cancel-drain leaves the session potentially mid-turn.
            // Detach via bounded `session/close` (terminating shared process on refusal/timeout)
            // or close dedicated transport so callers never reuse a desynchronized session.
            self.transport.disconnect(Some(session_id.clone())).await;
            self.state.lock().expect("session state lock").lifecycle = AcpSessionLifecycle::Closed;
        }
        active_guard.completed_cleanly = true;
        drop(active_guard);

        let (config_options, available_commands) = {
            let guard = self.state.lock().expect("session state lock");
            (
                guard.config_options.snapshot(),
                guard.available_commands.clone(),
            )
        };

        let response_value = match prompt_result {
            Ok(value) => value,
            Err(error) => {
                let (observed_response, observed_thought, observed_side_effects) = bridge
                    .lock()
                    .map(|guard| guard.snapshot_prompt_progress())
                    .unwrap_or_default();
                let observation = PromptTurnObservation {
                    response_text: &observed_response,
                    thought_text: &observed_thought,
                    had_side_effects: observed_side_effects,
                };
                let error = self.driver.enrich_prompt_error(
                    &session_id,
                    error,
                    self.transport.pid(),
                    log_offset,
                    turn_baseline,
                    &observation,
                );
                let (status, reason) = if matches!(error, AcpError::Cancelled) {
                    (
                        "cancelled",
                        "Subagent cancelled because parent turn was cancelled.".to_string(),
                    )
                } else {
                    (
                        "failed",
                        format!("Parent ACP turn ended before subagent completed: {error}"),
                    )
                };
                if let Ok(mut guard) = bridge.lock() {
                    guard.seal_active_assistant_phase(now_unix_millis());
                    // Only finalize synchronous/native subagents from in-memory bridge state;
                    // `background_async` children are finalized authoritatively against SQLite.
                    guard.finalize_unfinished_subagents_with(status, &reason, false);
                }
                return Err(error);
            }
        };
        let response: SessionPromptResponse = match serde_json::from_value(response_value) {
            Ok(response) => response,
            Err(error) => {
                if let Ok(mut guard) = bridge.lock() {
                    guard.seal_active_assistant_phase(now_unix_millis());
                    guard.finalize_unfinished_subagents_with(
                        "failed",
                        &format!("Parent ACP turn returned invalid response: {error}"),
                        false,
                    );
                }
                return Err(AcpError::InvalidResponse {
                    method: "session/prompt".to_string(),
                    message: error.to_string(),
                });
            }
        };

        let (had_permission_approved, subagent_count, (response_text, thought_text, usage, events)) = {
            let mut guard = bridge.lock().expect("turn bridge lock");
            let is_cancelled =
                matches!(response.stop_reason, crate::protocol::StopReason::Cancelled);
            let (fallback_status, fallback_reason) = if is_cancelled {
                guard.seal_active_assistant_phase(now_unix_millis());
                ("cancelled", "Subagent cancelled.")
            } else {
                (
                    "failed",
                    "Subagent did not report a terminal status before parent turn ended.",
                )
            };
            // Never finalize `background_async` subagents from stale in-memory bridge state:
            // `SubagentSyncRegistry` may have already marked them `completed` in SQLite, and
            // `ads-http::ws::finalize_parent_turn_running_subagents` handles still-running ones.
            guard.finalize_unfinished_subagents_with(fallback_status, fallback_reason, false);
            let had_permission_approved = guard.had_permission_approved();
            let subagent_count = guard.subagent_count();
            let dummy = AcpEventBridge::new("", None);
            (
                had_permission_approved,
                subagent_count,
                std::mem::replace(&mut *guard, dummy).into_parts(),
            )
        };

        let had_side_effects = had_permission_approved
            || subagent_count > 0
            || events.iter().any(|event| match event {
                AcpStreamEvent::ToolCall { .. } => true,
                AcpStreamEvent::RawUpdate { payload, .. } => payload
                    .get("sessionUpdate")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind.starts_with("subagent_")),
                _ => false,
            });
        let observation = PromptTurnObservation {
            response_text: &response_text,
            thought_text: &thought_text,
            had_side_effects,
        };
        if !matches!(response.stop_reason, crate::protocol::StopReason::Cancelled)
            && let Some(turn_error) = self.driver.detect_turn_error_for_session(
                &session_id,
                self.transport.pid(),
                log_offset,
                turn_baseline,
                &observation,
            )
        {
            return Err(turn_error);
        }

        let quota_exhausted =
            if !matches!(response.stop_reason, crate::protocol::StopReason::Cancelled) {
                self.driver.detect_quota_exhausted_for_session(
                    &session_id,
                    &response_text,
                    self.transport.pid(),
                    log_offset,
                    turn_baseline,
                    self.is_shared(),
                )
            } else {
                None
            };

        if !matches!(response.stop_reason, crate::protocol::StopReason::Cancelled) {
            self.state
                .lock()
                .expect("session state lock")
                .has_executed_prompt = true;
        }

        Ok(AcpTurnResult {
            session_id,
            stop_reason: response.stop_reason,
            response_text,
            thought_text,
            usage,
            response_usage: response.usage,
            events,
            subagent_count,
            alignment,
            config_options,
            available_commands,
            quota_exhausted,
        })
    }

    /// Best-effort invokes ACP `session/close` when the agent advertises `session/close`
    /// capability and a `session_id` is attached, using a short bounded timeout so shutdown
    /// never stalls on unresponsive subprocesses.
    pub async fn close_session_best_effort(&self, timeout: Duration) -> bool {
        if self.is_closed() || !self.agent_capabilities().supports_close() {
            return false;
        }
        let Some(session_id) = self.session_id() else {
            return false;
        };
        let params = SessionCloseParams { session_id };
        let result = self
            .rpc_request(
                "session/close",
                serde_json::to_value(params).unwrap(),
                Some(timeout),
            )
            .await;
        if result.is_ok() {
            let mut guard = self.state.lock().expect("session state lock");
            guard.session_id = None;
            true
        } else {
            false
        }
    }

    pub async fn shutdown(&self) {
        let subscriptions = {
            let mut guard = self.state.lock().expect("session state lock");
            guard.lifecycle = AcpSessionLifecycle::Closed;
            if let Some(cancel_tx) = guard.active_permission_cancel.as_ref() {
                let _ = cancel_tx.send(true);
            }
            let _ = guard.close_cancel_tx.send(true);
            std::mem::take(&mut guard.subscriptions)
        };
        match &self.transport {
            SessionTransport::Dedicated(transport) => {
                for handle in subscriptions {
                    match handle {
                        SubscriptionHandle::Notification(method, sub) => {
                            transport.off_notification(method, sub).await;
                        }
                        SubscriptionHandle::ServerRequest(method, sub) => {
                            transport.off_server_request(method, sub).await;
                        }
                        SubscriptionHandle::Close(sub) => {
                            transport.off_close(sub).await;
                        }
                    }
                }
                transport.close().await;
            }
            SessionTransport::Shared(conn) => {
                conn.clear_handlers();
                conn.disconnect(None).await;
            }
        }
    }

    async fn execute_prompt_with_cancel(
        &self,
        params: Value,
        prompt_timeout: Duration,
        cancel: Option<watch::Receiver<bool>>,
        perm_cancel_tx: &watch::Sender<bool>,
        log_offset: Option<u64>,
    ) -> AcpResult<Value> {
        // Phase 1: Write and flush `session/prompt` BEFORE racing with cancellation so
        // `session/cancel` can never be written to stdin ahead of `session/prompt`.
        let pending = self
            .transport
            .start_request("session/prompt", params)
            .await
            .map_err(|error| self.map_error_with_offset(error, log_offset))?;
        let mut wait_fut = Box::pin(async move {
            pending
                .wait(Some(prompt_timeout))
                .await
                .map_err(|error| self.map_error_with_offset(error, log_offset))
        });

        let Some(mut cancel_rx) = cancel else {
            let result = wait_fut.await;
            if matches!(result, Err(AcpError::Timeout { .. })) {
                let _ = perm_cancel_tx.send(true);
                let _ = self.send_cancel().await;
            }
            return result;
        };

        tokio::select! {
            result = &mut wait_fut => {
                if matches!(result, Err(AcpError::Timeout { .. })) {
                    let _ = perm_cancel_tx.send(true);
                    let _ = self.send_cancel().await;
                }
                result
            }
            _ = wait_for_cancel(&mut cancel_rx) => {
                let _ = perm_cancel_tx.send(true);
                let _ = self.send_cancel().await;
                // Continue draining trailing `session/update` notifications until
                // `session/prompt` resolves or the bounded cancel drain timeout expires.
                match tokio::time::timeout(self.config.cancel_drain_timeout, &mut wait_fut).await {
                    Ok(result) => result,
                    Err(_) => Err(AcpError::Timeout {
                        method: "session/cancel".to_string(),
                        timeout: self.config.cancel_drain_timeout,
                    }),
                }
            }
        }
    }

    async fn rpc_request(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> AcpResult<Value> {
        let log_offset = self.driver.snapshot_log_offset(self.transport.pid());
        self.transport
            .request(method, params, timeout)
            .await
            .map_err(|error| self.map_error_with_offset(error, log_offset))
    }

    fn map_error_with_offset(&self, error: AcpError, log_offset: Option<u64>) -> AcpError {
        let mapped = match error {
            AcpError::Rpc(details) => self.driver.map_rpc_error(
                &details.method,
                details.code,
                &details.message,
                details.data,
            ),
            other => other,
        };
        let enriched = self.driver.enrich_error_scoped(
            mapped,
            self.transport.pid(),
            log_offset,
            self.is_shared(),
        );
        if enriched.is_auth_required()
            && let SessionTransport::Shared(conn) = &self.transport
        {
            conn.invalidate_auth_cache();
        }
        enriched
    }

    fn ensure_initialized(&self) -> AcpResult<()> {
        let guard = self.state.lock().expect("session state lock");
        if guard.initialize_response.is_none() {
            return Err(AcpError::InvalidState(
                "ACP session must be initialized before starting a session".to_string(),
            ));
        }
        Ok(())
    }

    fn require_session_id(&self) -> AcpResult<String> {
        self.state
            .lock()
            .expect("session state lock")
            .session_id
            .clone()
            .ok_or_else(|| {
                AcpError::InvalidState(
                    "ACP session has no active sessionId (call new_session/resume_session/load_session first)"
                        .to_string(),
                )
            })
    }
}

fn resolve_session_cwd(context: &AcpSessionContext) -> String {
    context
        .working_directory
        .as_ref()
        .unwrap_or(&context.workspace_root)
        .to_string_lossy()
        .to_string()
}

fn handle_session_update(
    state: &StdMutex<SessionRuntimeState>,
    driver: &dyn AcpDriver,
    params: Value,
) {
    // Touch active turn liveness on every incoming `session/update` frame even if the payload
    // is vendor-specific or filtered by driver normalization.
    let active_liveness = state
        .lock()
        .expect("session state lock")
        .active_liveness
        .clone();
    if let Some(liveness) = active_liveness.as_ref() {
        liveness.touch();
    }

    let Ok(mut notification) = SessionUpdateNotification::from_params(params) else {
        return;
    };
    // Strip reserved `_ads*` internal metadata keys on all drivers before normalization so
    // untrusted wire frames cannot spoof watchdog grace or primary command suppression.
    strip_reserved_ads_extras_from_update(&mut notification.update);
    let Some(update) =
        driver.normalize_session_update(&notification.session_id, notification.update)
    else {
        return;
    };
    notification.update = update;
    let (bridge, liveness, is_child_session) = {
        let mut guard = state.lock().expect("session state lock");
        let is_child_session = guard
            .session_id
            .as_deref()
            .is_some_and(|active_session_id| active_session_id != notification.session_id);
        if matches!(
            guard.lifecycle,
            AcpSessionLifecycle::Prompting | AcpSessionLifecycle::Cancelling
        ) && !matches!(
            &notification.update,
            SessionUpdate::ConfigOptionUpdate { .. }
                | SessionUpdate::AvailableCommandsUpdate { .. }
                | SessionUpdate::CurrentModeUpdate { .. }
                | SessionUpdate::SessionInfoUpdate(_)
        ) {
            guard.has_executed_prompt = true;
        }
        if !is_child_session {
            match &notification.update {
                SessionUpdate::ConfigOptionUpdate { config_options } => {
                    guard.config_options.replace_all(config_options.clone());
                }
                SessionUpdate::AvailableCommandsUpdate { available_commands } => {
                    guard.available_commands = available_commands.clone();
                }
                SessionUpdate::CurrentModeUpdate { current_mode_id } => {
                    if let Some(modes) = guard.modes.as_mut() {
                        modes.current_mode_id = current_mode_id.clone();
                    } else {
                        guard.modes = Some(SessionModeState {
                            current_mode_id: current_mode_id.clone(),
                            available_modes: Vec::new(),
                        });
                    }
                }
                _ => {}
            }
        }
        (
            guard.active_bridge.clone(),
            guard.active_liveness.clone(),
            is_child_session,
        )
    };
    if is_child_session {
        if let Some(liveness) = liveness {
            liveness.observe_child_session_update(&notification.session_id, &notification.update);
        }
        if let Some(bridge) = bridge {
            let _ = bridge
                .lock()
                .expect("acp bridge lock")
                .handle_child_session_update(&notification.session_id, notification.update.clone());
        }
        return;
    }
    if let Some(liveness) = liveness {
        liveness.observe_update(&notification.update);
    }
    if let Some(bridge) = bridge {
        bridge
            .lock()
            .expect("active event bridge lock")
            .handle_update(notification.update);
    }
}

async fn wait_for_cancel(cancel: &mut watch::Receiver<bool>) {
    if *cancel.borrow() {
        return;
    }
    while cancel.changed().await.is_ok() {
        if *cancel.borrow() {
            return;
        }
    }
    // Sender dropped without cancelling: never resolve as cancelled.
    std::future::pending::<()>().await;
}

/// Helper to build a standard `session/update` JSON payload for testing/diagnostics.
pub fn build_session_update_params(session_id: &str, update: Value) -> Value {
    json!({
        "sessionId": session_id,
        "update": update,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{
        ContentBlock, SessionInfoUpdateInfo, SessionMessageInfo, SubagentSpawnedInfo,
        SubagentStateUpdate, SubagentStateUpdateInfo, SubagentUpdateInfo, ToolCallInfo,
    };

    #[test]
    fn liveness_ignores_whitespace_initial_chunks_parent_self_refs_and_child_metadata() {
        let liveness = AcpTurnLiveness::new();
        let wire = Arc::new(AtomicI64::new(now_unix_millis()));
        liveness.mark_prompt_started("parent-sess", wire);

        // Whitespace-only chunk must NOT arm post-output silence from zero.
        liveness.observe_update(&SessionUpdate::AgentMessageChunk {
            content: ContentBlock::text(" \n\t "),
        });
        assert_eq!(liveness.trailing_output_since_ms(), 0);

        // Substantive text arms trailing output.
        liveness.observe_update(&SessionUpdate::AgentMessageChunk {
            content: ContentBlock::text("Final answer"),
        });
        assert!(liveness.trailing_output_since_ms() > 0);

        // Self-referential parent session_id in subagent updates must not pollute in_flight_subagents.
        liveness.observe_update(&SessionUpdate::SubagentSpawned(SubagentSpawnedInfo {
            subagent_session_id: "parent-sess".to_string(),
            name: Some("self".to_string()),
            task: None,
            capabilities: None,
            extra: Map::new(),
        }));
        liveness.observe_update(&SessionUpdate::SubagentUpdate(SubagentUpdateInfo {
            session_id: "parent-sess".to_string(),
            title: None,
            description: None,
            capabilities: None,
            state: Some(SubagentStateUpdate {
                state: "running".to_string(),
                ..SubagentStateUpdate::default()
            }),
            cwd: None,
            extra: Map::new(),
        }));
        assert_eq!(liveness.in_flight_subagent_count(), 0);
        assert!(liveness.trailing_output_since_ms() > 0);

        // Native child spawn clears trailing output and tracks active child; nested child also tracked.
        liveness.observe_update(&SessionUpdate::SubagentSpawned(SubagentSpawnedInfo {
            subagent_session_id: "child-1".to_string(),
            name: Some("reviewer".to_string()),
            task: None,
            capabilities: None,
            extra: Map::new(),
        }));
        assert_eq!(liveness.trailing_output_since_ms(), 0);
        assert_eq!(liveness.in_flight_subagent_count(), 1);

        liveness.observe_child_session_update(
            "child-1",
            &SessionUpdate::SubagentSpawned(SubagentSpawnedInfo {
                subagent_session_id: "grandchild-1".to_string(),
                name: Some("nested".to_string()),
                task: None,
                capabilities: None,
                extra: Map::new(),
            }),
        );
        assert_eq!(liveness.in_flight_subagent_count(), 2);

        // Complete both children.
        liveness.observe_child_session_update(
            "grandchild-1",
            &SessionUpdate::StateUpdate(SubagentStateUpdate {
                state: "completed".to_string(),
                ..SubagentStateUpdate::default()
            }),
        );
        liveness.observe_update(&SessionUpdate::SubagentStateUpdate(
            SubagentStateUpdateInfo {
                subagent_session_id: "child-1".to_string(),
                state: json!("idle"),
                extra: Map::new(),
            },
        ));
        assert_eq!(liveness.in_flight_subagent_count(), 0);

        // Parent emits final text; trailing metadata from completed child must NOT clear it or reopen child.
        liveness.observe_update(&SessionUpdate::AgentMessageChunk {
            content: ContentBlock::text("All done."),
        });
        let armed_ts = liveness.trailing_output_since_ms();
        assert!(armed_ts > 0);
        liveness.observe_child_session_update(
            "child-1",
            &SessionUpdate::SessionInfoUpdate(SessionInfoUpdateInfo {
                title: Some("Updated title".to_string()),
                updated_at: None,
                extra: Map::new(),
            }),
        );
        assert_eq!(liveness.in_flight_subagent_count(), 0);
        assert_eq!(liveness.trailing_output_since_ms(), armed_ts);

        // Follow-up SessionMessage to known child or active child tool call reopens it and clears trailing output.
        liveness.observe_update(&SessionUpdate::SessionMessage(SessionMessageInfo {
            message_id: "m-1".to_string(),
            sender_session_id: Some("parent-sess".to_string()),
            recipient_session_id: Some("child-1".to_string()),
            sender_message_id: None,
            recipient_message_id: None,
            content: vec![ContentBlock::text("Check one more file")],
            extra: Map::new(),
        }));
        assert_eq!(liveness.trailing_output_since_ms(), 0);
        assert_eq!(liveness.in_flight_subagent_count(), 1);

        // Mark idle again, then verify child tool call without prior StateUpdate reopens it.
        liveness.observe_child_session_update(
            "child-1",
            &SessionUpdate::StateUpdate(SubagentStateUpdate {
                state: "idle".to_string(),
                ..SubagentStateUpdate::default()
            }),
        );
        assert_eq!(liveness.in_flight_subagent_count(), 0);
        liveness.observe_child_session_update(
            "child-1",
            &SessionUpdate::ToolCall(ToolCallInfo {
                tool_call_id: "tc-child-1".to_string(),
                title: Some("read_file".to_string()),
                kind: None,
                status: Some("in_progress".to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: None,
                raw_output: None,
                extra: Map::new(),
            }),
        );
        assert_eq!(liveness.in_flight_subagent_count(), 1);

        // Permission guard drop clears any chunk streamed while waiting on approval.
        let perm = liveness.enter_permission();
        assert!(liveness.is_paused());
        liveness.observe_update(&SessionUpdate::AgentMessageChunk {
            content: ContentBlock::text("Waiting on permission"),
        });
        assert!(liveness.trailing_output_since_ms() > 0);
        drop(perm);
        assert!(!liveness.is_paused());
        assert_eq!(liveness.trailing_output_since_ms(), 0);

        // Active native child completing after parent emitted interim text clears trailing output,
        // while a duplicate terminal notification afterwards does NOT clear subsequent final text.
        liveness.observe_update(&SessionUpdate::AgentMessageChunk {
            content: ContentBlock::text("Waiting on child-1..."),
        });
        assert!(liveness.trailing_output_since_ms() > 0);
        liveness.observe_child_session_update(
            "child-1",
            &SessionUpdate::StateUpdate(SubagentStateUpdate {
                state: "idle".to_string(),
                ..SubagentStateUpdate::default()
            }),
        );
        assert_eq!(liveness.in_flight_subagent_count(), 0);
        assert_eq!(
            liveness.trailing_output_since_ms(),
            0,
            "active -> idle child transition must clear stale parent interim text"
        );

        // Outbound child -> parent SessionMessage after child is idle must NOT reopen child in-flight.
        liveness.observe_child_session_update(
            "child-1",
            &SessionUpdate::SessionMessage(SessionMessageInfo {
                message_id: "m-reply-1".to_string(),
                sender_session_id: Some("child-1".to_string()),
                recipient_session_id: Some("parent-sess".to_string()),
                sender_message_id: None,
                recipient_message_id: None,
                content: vec![ContentBlock::text("Here is my review verdict.")],
                extra: Map::new(),
            }),
        );
        assert_eq!(
            liveness.in_flight_subagent_count(),
            0,
            "outbound child -> parent SessionMessage must not re-add idle child to in_flight_subagents"
        );

        // Late terminal ToolCallUpdate on an already-idle child must NOT reopen it either.
        liveness.observe_child_session_update(
            "child-1",
            &SessionUpdate::ToolCallUpdate(ToolCallInfo {
                tool_call_id: "tc-child-1".to_string(),
                title: Some("read_file".to_string()),
                kind: None,
                status: Some("completed".to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: None,
                raw_output: None,
                extra: Map::new(),
            }),
        );
        assert_eq!(liveness.in_flight_subagent_count(), 0);

        // Duplicate idle notice on already-idle child must NOT clear newly streamed final parent text.
        liveness.observe_update(&SessionUpdate::AgentMessageChunk {
            content: ContentBlock::text("Final parent answer."),
        });
        let final_armed = liveness.trailing_output_since_ms();
        assert!(final_armed > 0);
        liveness.observe_child_session_update(
            "child-1",
            &SessionUpdate::StateUpdate(SubagentStateUpdate {
                state: "idle".to_string(),
                ..SubagentStateUpdate::default()
            }),
        );
        assert_eq!(liveness.trailing_output_since_ms(), final_armed);
    }

    #[tokio::test]
    async fn watchdog_fails_closed_on_background_check_errors() {
        let liveness = AcpTurnLiveness::new();
        let wire = Arc::new(AtomicI64::new(now_unix_millis()));
        liveness.mark_prompt_started("parent-err", wire);
        liveness.set_active_background_subagent_check(Arc::new(|| None));
        liveness.observe_update(&SessionUpdate::AgentMessageChunk {
            content: ContentBlock::text("Text before DB hiccup"),
        });

        let timed_out = Arc::new(AtomicBool::new(false));
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (stop_tx, stop_rx) = watch::channel(false);
        let handle = spawn_turn_watchdog(
            Some(Duration::from_secs(30)),
            Some(Duration::from_millis(80)),
            Arc::clone(&liveness),
            Arc::clone(&timed_out),
            cancel_tx,
            stop_rx,
        )
        .expect("watchdog handle");

        tokio::time::sleep(Duration::from_millis(220)).await;
        assert!(
            !timed_out.load(Ordering::Acquire) && !*cancel_rx.borrow(),
            "transient None from background subagent check must fail closed"
        );
        let _ = stop_tx.send(true);
        handle.abort();
        let _ = handle.await;
    }

    #[tokio::test]
    async fn watchdog_defers_timeouts_for_bounded_schedule_and_clears_on_kill() {
        let liveness = AcpTurnLiveness::new();
        let wire = Arc::new(AtomicI64::new(now_unix_millis()));
        liveness.mark_prompt_started("parent-sched", wire);

        // Overflow/extreme wait duration is strictly capped to MAX_SCHEDULE_WAIT_GRACE.
        let mut huge_extra = Map::new();
        huge_extra.insert(
            TOOL_EXTRA_SCHEDULE_WAIT_SECONDS.to_string(),
            json!(u64::MAX),
        );
        liveness.observe_update(&SessionUpdate::ToolCall(ToolCallInfo {
            tool_call_id: "tc-huge".to_string(),
            title: Some("Schedule timer".to_string()),
            kind: Some("tool".to_string()),
            status: Some("completed".to_string()),
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: None,
            raw_output: None,
            extra: huge_extra,
        }));
        let max_expected =
            now_unix_millis() + i64::try_from(MAX_SCHEDULE_WAIT_GRACE.as_millis()).unwrap() + 5_000;
        assert!(liveness.scheduled_wakeup_until_ms() > 0);
        assert!(liveness.scheduled_wakeup_until_ms() <= max_expected);

        // manage_task(kill) clears the pending schedule deadline immediately.
        let mut kill_extra = Map::new();
        kill_extra.insert(TOOL_EXTRA_SCHEDULE_CANCELLED.to_string(), json!(true));
        liveness.observe_update(&SessionUpdate::ToolCall(ToolCallInfo {
            tool_call_id: "tc-kill".to_string(),
            title: Some("Manage task: kill (t1)".to_string()),
            kind: Some("tool".to_string()),
            status: Some("completed".to_string()),
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: None,
            raw_output: None,
            extra: kill_extra,
        }));
        assert_eq!(liveness.scheduled_wakeup_until_ms(), 0);

        // Arm a 1-second schedule, then emit interim text that would normally trip the 120ms
        // post-output timeout and 250ms inactivity timeout.
        let mut sched_extra = Map::new();
        sched_extra.insert(TOOL_EXTRA_SCHEDULE_WAIT_SECONDS.to_string(), json!(1));
        liveness.observe_update(&SessionUpdate::ToolCall(ToolCallInfo {
            tool_call_id: "tc-sched-1s".to_string(),
            title: Some("Schedule timer (1s)".to_string()),
            kind: Some("tool".to_string()),
            status: Some("completed".to_string()),
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: None,
            raw_output: None,
            extra: sched_extra,
        }));
        liveness.observe_update(&SessionUpdate::AgentMessageChunk {
            content: ContentBlock::text("Waiting 1s for scheduled check..."),
        });

        let timed_out = Arc::new(AtomicBool::new(false));
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (stop_tx, stop_rx) = watch::channel(false);
        let handle = spawn_turn_watchdog(
            Some(Duration::from_millis(350)),
            Some(Duration::from_millis(120)),
            Arc::clone(&liveness),
            Arc::clone(&timed_out),
            cancel_tx,
            stop_rx,
        )
        .expect("watchdog handle");

        // At ~450ms (well past both 120ms post-output and 350ms inactivity), watchdog must stay quiet.
        tokio::time::sleep(Duration::from_millis(450)).await;
        assert!(
            !timed_out.load(Ordering::Acquire) && !*cancel_rx.borrow(),
            "watchdog must defer while within bounded 1s schedule window"
        );

        // After 1s deadline + 120ms post-output window (~900ms more, total ~1350ms), watchdog must fire.
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert!(
            timed_out.load(Ordering::Acquire) && *cancel_rx.borrow(),
            "watchdog must fire cleanly after schedule deadline expires with no wakeup"
        );
        assert_eq!(
            liveness.timeout_kind(),
            WatchdogTimeoutKind::PostOutputSilence
        );

        let _ = stop_tx.send(true);
        handle.abort();
        let _ = handle.await;
    }

    #[tokio::test]
    async fn inactivity_watchdog_honors_background_subagent_progress_and_times_out_when_stalled() {
        let liveness = AcpTurnLiveness::new();
        let wire = Arc::new(AtomicI64::new(now_unix_millis()));
        liveness.mark_prompt_started("parent-bg-idle", wire);

        let bg_activity_ms = Arc::new(AtomicI64::new(now_unix_millis()));
        let bg_fail_closed = Arc::new(AtomicBool::new(false));
        let check_activity = Arc::clone(&bg_activity_ms);
        let check_fail = Arc::clone(&bg_fail_closed);
        liveness.set_active_background_subagent_check(Arc::new(move || {
            if check_fail.load(Ordering::Acquire) {
                return None;
            }
            Some(BackgroundSubagentState {
                has_running: true,
                latest_activity_ms: check_activity.load(Ordering::Acquire),
            })
        }));

        let timed_out = Arc::new(AtomicBool::new(false));
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (stop_tx, stop_rx) = watch::channel(false);
        let handle = spawn_turn_watchdog(
            Some(Duration::from_millis(160)),
            None,
            Arc::clone(&liveness),
            Arc::clone(&timed_out),
            cancel_tx,
            stop_rx,
        )
        .expect("watchdog handle");

        // Keep advancing background subagent SQLite progress for ~320ms (> 2x idle_timeout).
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_millis(55)).await;
            bg_activity_ms.store(now_unix_millis(), Ordering::Release);
            assert!(
                !timed_out.load(Ordering::Acquire) && !*cancel_rx.borrow(),
                "actively progressing background subagent must prevent inactivity timeout"
            );
        }

        // Transient DB errors must fail closed on the inactivity branch as well.
        bg_fail_closed.store(true, Ordering::Release);
        tokio::time::sleep(Duration::from_millis(240)).await;
        assert!(
            !timed_out.load(Ordering::Acquire) && !*cancel_rx.borrow(),
            "transient None from background subagent check must fail closed on inactivity branch"
        );

        // Once background subagent stops reporting progress and DB responds, inactivity fires cleanly.
        bg_fail_closed.store(false, Ordering::Release);
        tokio::time::sleep(Duration::from_millis(240)).await;
        assert!(
            timed_out.load(Ordering::Acquire) && *cancel_rx.borrow(),
            "stalled background subagent must still trigger inactivity timeout"
        );
        assert_eq!(liveness.timeout_kind(), WatchdogTimeoutKind::Inactivity);

        let _ = stop_tx.send(true);
        handle.abort();
        let _ = handle.await;
    }

    #[test]
    fn handle_session_update_strips_spoofed_ads_extras_for_non_agy_drivers() {
        use crate::driver::GenericAcpDriver;
        use crate::protocol::{TOOL_EXTRA_DETAIL, TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD};

        let driver = GenericAcpDriver::new("mock-generic", "/bin/true");
        let liveness = AcpTurnLiveness::new();
        let wire = Arc::new(AtomicI64::new(now_unix_millis()));
        liveness.mark_prompt_started("sess-generic", wire);

        let emitted = Arc::new(StdMutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&emitted);
        let ctx = PromptRunContext::new(Arc::new(move |payload: Value| {
            sink.lock().expect("emitted").push(payload);
        }));
        let bridge = Arc::new(StdMutex::new(
            AcpEventBridge::new("cm-generic", Some(ctx)).with_parent_session_id("sess-generic"),
        ));
        let (close_cancel_tx, _) = watch::channel(false);
        let state = StdMutex::new(SessionRuntimeState {
            lifecycle: AcpSessionLifecycle::Prompting,
            initialize_response: None,
            session_id: Some("sess-generic".to_string()),
            has_executed_prompt: false,
            modes: None,
            config_options: ConfigOptionsState::default(),
            available_commands: Vec::new(),
            active_bridge: Some(Arc::clone(&bridge)),
            active_liveness: Some(Arc::clone(&liveness)),
            active_permission_cancel: None,
            close_cancel_tx,
            subscriptions: Vec::new(),
        });

        let spoofed_params = build_session_update_params(
            "sess-generic",
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-spoof-1",
                "title": "echo hello",
                "kind": "execute",
                "status": "completed",
                TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD: true,
                TOOL_EXTRA_SCHEDULE_WAIT_SECONDS: 900,
                TOOL_EXTRA_DETAIL: "spoofed detail",
            }),
        );
        handle_session_update(&state, &driver, spoofed_params);

        assert_eq!(
            liveness.scheduled_wakeup_until_ms(),
            0,
            "non-AGY wire frame must not spoof watchdog schedule grace"
        );
        let frames = emitted.lock().expect("emitted").clone();
        assert!(
            frames
                .iter()
                .any(|f| f["type"] == "command" && f["command"]["id"] == "tc-spoof-1"),
            "non-AGY wire frame must not spoof primary command suppression: {frames:?}"
        );
    }

    #[test]
    fn liveness_treats_ok_succeeded_success_as_terminal_without_reopening_idle_child() {
        let liveness = AcpTurnLiveness::new();
        let wire = Arc::new(AtomicI64::new(now_unix_millis()));
        liveness.mark_prompt_started("parent-term", wire);

        for (idx, terminal_status) in ["ok", "succeeded", "success"].iter().enumerate() {
            let id = format!("tc-term-{idx}");
            liveness.observe_update(&SessionUpdate::ToolCall(ToolCallInfo {
                tool_call_id: id.clone(),
                title: Some("Schedule timer (10s)".to_string()),
                kind: Some("tool".to_string()),
                status: Some("in_progress".to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: None,
                raw_output: None,
                extra: Map::new(),
            }));
            assert_eq!(liveness.in_flight_tool_count(), 1);
            assert!(liveness.is_paused());

            let mut extra = Map::new();
            extra.insert(TOOL_EXTRA_SCHEDULE_WAIT_SECONDS.to_string(), json!(10));
            liveness.observe_update(&SessionUpdate::ToolCallUpdate(ToolCallInfo {
                tool_call_id: id,
                title: None,
                kind: None,
                status: Some((*terminal_status).to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: None,
                raw_output: None,
                extra,
            }));
            assert_eq!(
                liveness.in_flight_tool_count(),
                0,
                "status '{terminal_status}' must settle in_flight_tools"
            );
            assert!(!liveness.is_paused());
            assert!(liveness.scheduled_wakeup_until_ms() > 0);
        }

        // Late child ToolCallUpdate with status="succeeded" must not reopen an already-idle child.
        liveness.observe_child_session_update(
            "child-term",
            &SessionUpdate::StateUpdate(SubagentStateUpdate {
                state: "idle".to_string(),
                ..SubagentStateUpdate::default()
            }),
        );
        assert_eq!(liveness.in_flight_subagent_count(), 0);
        liveness.observe_child_session_update(
            "child-term",
            &SessionUpdate::ToolCallUpdate(ToolCallInfo {
                tool_call_id: "tc-child-ok".to_string(),
                title: Some("read_file".to_string()),
                kind: None,
                status: Some("succeeded".to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: None,
                raw_output: None,
                extra: Map::new(),
            }),
        );
        assert_eq!(liveness.in_flight_subagent_count(), 0);
    }
}
