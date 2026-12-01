use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const MAX_ACP_SUBAGENT_OUTPUT_CHARS: usize = 64_000;

use ads_contract::time::now_unix_millis;
use ads_runtime::{PromptEventEmitter, PromptRunContext};
use ads_state::{
    PromptExecutionMetadata, SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
    SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT, build_client_message_history_kind,
    subagent_chat_session_id,
};
use async_trait::async_trait;
use serde_json::{Map, Value, json};
use tokio::sync::{oneshot, watch};

use crate::protocol::{
    AvailableCommand, CompactionUpdateInfo, ConfigOption, PermissionOption, PermissionOptionKind,
    PermissionOutcome, PlanEntry, SessionUpdate, ToolCallInfo, UsageUpdateInfo,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionDecision {
    AllowOnce,
    AllowAlways,
    DenyOnce,
    DenyAlways,
    SelectOption(String),
    Cancel,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingPermissionRequest {
    pub request_id: String,
    pub session_id: String,
    pub tool_call: ToolCallInfo,
    pub options: Vec<PermissionOption>,
}

/// Resolves an ADS approval decision onto the protocol-declared `PermissionOption`s.
pub fn resolve_permission_outcome(
    options: &[PermissionOption],
    decision: PermissionDecision,
) -> PermissionOutcome {
    match decision {
        PermissionDecision::Cancel => PermissionOutcome::Cancelled,
        PermissionDecision::SelectOption(option_id) => PermissionOutcome::Selected { option_id },
        PermissionDecision::AllowOnce => pick_option(
            options,
            &[
                PermissionOptionKind::AllowOnce,
                PermissionOptionKind::AllowAlways,
            ],
        )
        .map(|option_id| PermissionOutcome::Selected { option_id })
        .unwrap_or(PermissionOutcome::Cancelled),
        PermissionDecision::AllowAlways => pick_option(
            options,
            &[
                PermissionOptionKind::AllowAlways,
                PermissionOptionKind::AllowOnce,
            ],
        )
        .map(|option_id| PermissionOutcome::Selected { option_id })
        .unwrap_or(PermissionOutcome::Cancelled),
        PermissionDecision::DenyOnce => pick_option(
            options,
            &[
                PermissionOptionKind::RejectOnce,
                PermissionOptionKind::RejectAlways,
            ],
        )
        .map(|option_id| PermissionOutcome::Selected { option_id })
        .unwrap_or(PermissionOutcome::Cancelled),
        PermissionDecision::DenyAlways => pick_option(
            options,
            &[
                PermissionOptionKind::RejectAlways,
                PermissionOptionKind::RejectOnce,
            ],
        )
        .map(|option_id| PermissionOutcome::Selected { option_id })
        .unwrap_or(PermissionOutcome::Cancelled),
    }
}

fn pick_option(
    options: &[PermissionOption],
    preferred_kinds: &[PermissionOptionKind],
) -> Option<String> {
    for kind in preferred_kinds {
        if let Some(option) = options.iter().find(|option| &option.kind == kind) {
            return Some(option.option_id.clone());
        }
    }
    None
}

#[async_trait]
pub trait PermissionHandler: Send + Sync {
    async fn request_permission(
        &self,
        request: PendingPermissionRequest,
        cancel: watch::Receiver<bool>,
    ) -> PermissionOutcome;
}

/// Non-interactive handler that always approves (`allow_once` -> `allow_always`).
#[derive(Debug, Default)]
pub struct AutoApprovePermissionHandler;

#[async_trait]
impl PermissionHandler for AutoApprovePermissionHandler {
    async fn request_permission(
        &self,
        request: PendingPermissionRequest,
        cancel: watch::Receiver<bool>,
    ) -> PermissionOutcome {
        if *cancel.borrow() {
            return PermissionOutcome::Cancelled;
        }
        resolve_permission_outcome(&request.options, PermissionDecision::AllowOnce)
    }
}

/// Non-interactive handler that always denies (`reject_once` -> `reject_always` -> `cancelled`).
#[derive(Debug, Default)]
pub struct AutoDenyPermissionHandler;

#[async_trait]
impl PermissionHandler for AutoDenyPermissionHandler {
    async fn request_permission(
        &self,
        request: PendingPermissionRequest,
        cancel: watch::Receiver<bool>,
    ) -> PermissionOutcome {
        if *cancel.borrow() {
            return PermissionOutcome::Cancelled;
        }
        resolve_permission_outcome(&request.options, PermissionDecision::DenyOnce)
    }
}

struct PendingEntry {
    request: PendingPermissionRequest,
    responder: oneshot::Sender<PermissionDecision>,
}

/// Interactive approval broker bridging ACP `session/request_permission` requests
/// into ADS's streaming/approval flow with deterministic cancellation cleanup.
pub struct InteractivePermissionBroker {
    pending: Mutex<HashMap<String, PendingEntry>>,
    emitter: Mutex<Option<PromptEventEmitter>>,
}

impl Default for InteractivePermissionBroker {
    fn default() -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            emitter: Mutex::new(None),
        }
    }
}

impl InteractivePermissionBroker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn with_emitter(emitter: PromptEventEmitter) -> Arc<Self> {
        Arc::new(Self {
            pending: Mutex::new(HashMap::new()),
            emitter: Mutex::new(Some(emitter)),
        })
    }

    pub fn set_emitter(&self, emitter: Option<PromptEventEmitter>) {
        *self.emitter.lock().expect("permission emitter lock") = emitter;
    }

    pub fn pending_requests(&self) -> Vec<PendingPermissionRequest> {
        self.pending
            .lock()
            .expect("pending permissions lock")
            .values()
            .map(|entry| entry.request.clone())
            .collect()
    }

    pub fn pending_count(&self) -> usize {
        self.pending.lock().expect("pending permissions lock").len()
    }

    pub fn respond(&self, request_id: &str, decision: PermissionDecision) -> bool {
        let entry = self
            .pending
            .lock()
            .expect("pending permissions lock")
            .remove(request_id);
        let Some(entry) = entry else {
            return false;
        };
        entry.responder.send(decision).is_ok()
    }

    pub fn cancel_session(&self, session_id: &str) -> usize {
        let removed = {
            let mut pending = self.pending.lock().expect("pending permissions lock");
            let keys: Vec<String> = pending
                .iter()
                .filter(|(_, entry)| entry.request.session_id == session_id)
                .map(|(key, _)| key.clone())
                .collect();
            let mut removed = Vec::with_capacity(keys.len());
            for key in keys {
                if let Some(entry) = pending.remove(&key) {
                    removed.push(entry);
                }
            }
            removed
        };
        let count = removed.len();
        for entry in removed {
            let _ = entry.responder.send(PermissionDecision::Cancel);
        }
        count
    }

    pub fn cancel_all(&self) -> usize {
        let removed: Vec<PendingEntry> = {
            let mut pending = self.pending.lock().expect("pending permissions lock");
            pending.drain().map(|(_, entry)| entry).collect()
        };
        let count = removed.len();
        for entry in removed {
            let _ = entry.responder.send(PermissionDecision::Cancel);
        }
        count
    }

    fn emit(&self, payload: Value) {
        let emitter = self
            .emitter
            .lock()
            .expect("permission emitter lock")
            .clone();
        if let Some(emitter) = emitter {
            emitter(payload);
        }
    }
}

#[async_trait]
impl PermissionHandler for InteractivePermissionBroker {
    async fn request_permission(
        &self,
        request: PendingPermissionRequest,
        mut cancel: watch::Receiver<bool>,
    ) -> PermissionOutcome {
        if *cancel.borrow() {
            return PermissionOutcome::Cancelled;
        }
        let (tx, rx) = oneshot::channel();
        let request_id = request.request_id.clone();
        let session_id = request.session_id.clone();
        let options = request.options.clone();
        {
            let mut pending = self.pending.lock().expect("pending permissions lock");
            pending.insert(
                request_id.clone(),
                PendingEntry {
                    request: request.clone(),
                    responder: tx,
                },
            );
        }

        self.emit(json!({
            "type": "permission_request",
            "requestId": request.request_id,
            "sessionId": request.session_id,
            "toolCall": request.tool_call,
            "options": request.options,
            "ts": now_unix_millis(),
        }));

        let decision = tokio::select! {
            biased;
            _ = wait_until_cancelled(&mut cancel) => {
                self.pending
                    .lock()
                    .expect("pending permissions lock")
                    .remove(&request_id);
                PermissionDecision::Cancel
            }
            result = rx => {
                self.pending
                    .lock()
                    .expect("pending permissions lock")
                    .remove(&request_id);
                result.unwrap_or(PermissionDecision::Cancel)
            }
        };

        let outcome = resolve_permission_outcome(&options, decision);
        let status = match &outcome {
            PermissionOutcome::Cancelled => "cancelled",
            PermissionOutcome::Selected { .. } => "resolved",
        };
        self.emit(json!({
            "type": "permission_resolved",
            "requestId": request_id,
            "sessionId": session_id,
            "status": status,
            "outcome": outcome,
            "ts": now_unix_millis(),
        }));
        outcome
    }
}

async fn wait_until_cancelled(cancel: &mut watch::Receiver<bool>) {
    if *cancel.borrow() {
        return;
    }
    while cancel.changed().await.is_ok() {
        if *cancel.borrow() {
            return;
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum AcpStreamEvent {
    MessageDelta {
        text: String,
        assistant_item_id: String,
        ts: i64,
    },
    ThoughtDelta {
        text: String,
        ts: i64,
    },
    ToolCall {
        tool_call: ToolCallInfo,
        is_update: bool,
        ts: i64,
    },
    Plan {
        entries: Vec<PlanEntry>,
        ts: i64,
    },
    AvailableCommands {
        commands: Vec<AvailableCommand>,
        ts: i64,
    },
    ModeChanged {
        mode_id: String,
        ts: i64,
    },
    ConfigOptionsUpdated {
        options: Vec<ConfigOption>,
        ts: i64,
    },
    UsageUpdated {
        usage: UsageUpdateInfo,
        ts: i64,
    },
    CompactionUpdated {
        compaction: CompactionUpdateInfo,
        ts: i64,
    },
    RawUpdate {
        payload: Value,
        ts: i64,
    },
}

struct SubagentTrackState {
    subagent_id: String,
    child_session_id: String,
    role: String,
    title: String,
    prompt: Option<String>,
    read_only: bool,
    model: Option<String>,
    steps: Vec<Value>,
    started_at: i64,
    revision: i64,
    transcript_mode: &'static str,
    prompt_emitted: bool,
    prompt_is_fallback: bool,
    terminal_emitted: bool,
    ambiguous_concurrent: bool,
    emitted_step_states: HashMap<String, u64>,
    upstream_child_session_id: Option<String>,
    bridged_phase_index: usize,
    bridged_in_assistant: bool,
    bridged_assistant_text: String,
    bridged_thought_text: String,
    bridged_tool_calls: HashMap<String, ToolCallInfo>,
}

/// Stateful per-turn bridge translating ACP `session/update` notifications into
/// ordered `AcpStreamEvent`s and ADS `PromptRunContext` frames.
pub struct AcpEventBridge {
    client_message_id: String,
    parent_session_id: Option<String>,
    context: Option<PromptRunContext>,
    retry_fence: Option<Arc<AtomicBool>>,
    phase_index: usize,
    in_assistant_phase: bool,
    current_phase_text: String,
    response_text: String,
    thought_text: String,
    tool_calls: HashMap<String, ToolCallInfo>,
    subagents: HashMap<String, SubagentTrackState>,
    upstream_child_sessions: HashMap<String, String>,
    usage: Option<UsageUpdateInfo>,
    events: Vec<AcpStreamEvent>,
}

impl AcpEventBridge {
    pub fn new(client_message_id: impl Into<String>, context: Option<PromptRunContext>) -> Self {
        Self {
            client_message_id: client_message_id.into(),
            parent_session_id: None,
            context,
            retry_fence: None,
            phase_index: 0,
            in_assistant_phase: false,
            current_phase_text: String::new(),
            response_text: String::new(),
            thought_text: String::new(),
            tool_calls: HashMap::new(),
            subagents: HashMap::new(),
            upstream_child_sessions: HashMap::new(),
            usage: None,
            events: Vec::new(),
        }
    }

    pub fn with_parent_session_id(mut self, session_id: impl Into<String>) -> Self {
        let trimmed = session_id.into().trim().to_string();
        self.parent_session_id = (!trimmed.is_empty()).then_some(trimmed);
        self
    }

    pub fn with_retry_fence(mut self, fence: Arc<AtomicBool>) -> Self {
        self.retry_fence = Some(fence);
        self
    }

    pub fn with_phase_index_offset(mut self, offset: usize) -> Self {
        self.phase_index = offset;
        self
    }

    pub fn mark_retry_unsafe(&self) {
        if let Some(fence) = self.retry_fence.as_ref() {
            fence.store(true, Ordering::Release);
        }
    }

    /// Seals any currently open parent assistant streaming phase by emitting an
    /// intermediate `assistant_item` (`persistHistory: true`, `terminal: false`)
    /// followed by `phase_complete`. Called before parent tool/subagent transitions
    /// and on abnormal turn termination so emitted prose is preserved chronologically.
    pub fn seal_active_assistant_phase(&mut self, ts: i64) {
        if !self.in_assistant_phase {
            return;
        }
        self.in_assistant_phase = false;
        let phase_text = std::mem::take(&mut self.current_phase_text);
        let trimmed = phase_text.trim();
        if trimmed.is_empty() {
            return;
        }
        let assistant_item_id = format!("{}-assistant-{}", self.client_message_id, self.phase_index);
        self.emit_ads(json!({
            "type": "assistant_item",
            "clientMessageId": self.client_message_id,
            "assistantItemId": assistant_item_id,
            "assistantItemText": trimmed,
            "persistHistory": true,
            "terminal": false,
            "ts": ts,
        }));
        self.emit_ads(json!({
            "type": "phase_complete",
            "phase": "assistant",
            "ts": ts,
        }));
    }

    pub fn handle_update(&mut self, update: SessionUpdate) {
        let ts = now_unix_millis();
        match update {
            SessionUpdate::AgentMessageChunk { content } => {
                let Some(text) = content.as_text() else {
                    return;
                };
                if text.is_empty() {
                    return;
                }
                self.mark_retry_unsafe();
                if !self.in_assistant_phase {
                    self.phase_index += 1;
                    self.in_assistant_phase = true;
                    self.current_phase_text.clear();
                }
                let assistant_item_id =
                    format!("{}-assistant-{}", self.client_message_id, self.phase_index);
                self.current_phase_text.push_str(text);
                self.response_text.push_str(text);
                self.events.push(AcpStreamEvent::MessageDelta {
                    text: text.to_string(),
                    assistant_item_id: assistant_item_id.clone(),
                    ts,
                });
                self.emit_ads(json!({
                    "type": "delta",
                    "clientMessageId": self.client_message_id,
                    "delta": text,
                    "assistantItemId": assistant_item_id,
                    "ts": ts,
                }));
            }
            SessionUpdate::AgentThoughtChunk { content } => {
                let Some(text) = content.as_text() else {
                    return;
                };
                if text.is_empty() {
                    return;
                }
                self.mark_retry_unsafe();
                self.thought_text.push_str(text);
                self.events.push(AcpStreamEvent::ThoughtDelta {
                    text: text.to_string(),
                    ts,
                });
                self.emit_ads(json!({
                    "type": "thought",
                    "clientMessageId": self.client_message_id,
                    "delta": text,
                    "ts": ts,
                }));
            }
            SessionUpdate::ToolCall(info) => {
                self.mark_retry_unsafe();
                self.seal_active_assistant_phase(ts);
                let merged = self.merge_tool_call(info);
                self.events.push(AcpStreamEvent::ToolCall {
                    tool_call: merged.clone(),
                    is_update: false,
                    ts,
                });
                self.emit_tool_call_frame(&merged, ts);
            }
            SessionUpdate::ToolCallUpdate(info) => {
                self.mark_retry_unsafe();
                self.seal_active_assistant_phase(ts);
                let merged = self.merge_tool_call(info);
                self.events.push(AcpStreamEvent::ToolCall {
                    tool_call: merged.clone(),
                    is_update: true,
                    ts,
                });
                self.emit_tool_call_frame(&merged, ts);
            }
            SessionUpdate::Plan { entries } => {
                self.events.push(AcpStreamEvent::Plan {
                    entries: entries.clone(),
                    ts,
                });
                self.emit_ads(json!({
                    "type": "plan",
                    "clientMessageId": self.client_message_id,
                    "entries": entries,
                    "ts": ts,
                }));
            }
            SessionUpdate::AvailableCommandsUpdate { available_commands } => {
                self.events.push(AcpStreamEvent::AvailableCommands {
                    commands: available_commands.clone(),
                    ts,
                });
                self.emit_ads(json!({
                    "type": "available_commands",
                    "commands": available_commands,
                    "ts": ts,
                }));
            }
            SessionUpdate::CurrentModeUpdate { current_mode_id } => {
                self.events.push(AcpStreamEvent::ModeChanged {
                    mode_id: current_mode_id.clone(),
                    ts,
                });
                self.emit_ads(json!({
                    "type": "mode",
                    "modeId": current_mode_id,
                    "ts": ts,
                }));
            }
            SessionUpdate::ConfigOptionUpdate { config_options } => {
                self.events.push(AcpStreamEvent::ConfigOptionsUpdated {
                    options: config_options.clone(),
                    ts,
                });
                self.emit_ads(json!({
                    "type": "config_options",
                    "configOptions": config_options,
                    "ts": ts,
                }));
            }
            SessionUpdate::UsageUpdate(usage) => {
                self.usage = Some(usage.clone());
                self.events.push(AcpStreamEvent::UsageUpdated {
                    usage: usage.clone(),
                    ts,
                });
                self.emit_ads(json!({
                    "type": "usage",
                    "clientMessageId": self.client_message_id,
                    "size": usage.size,
                    "used": usage.used,
                    "cost": usage.cost,
                    "usage": usage.usage,
                    "ts": ts,
                }));
            }
            SessionUpdate::CompactionUpdate(compaction) => {
                let text = compaction
                    .summary
                    .clone()
                    .unwrap_or_else(|| "Context compacted".to_string());
                self.events.push(AcpStreamEvent::CompactionUpdated {
                    compaction: compaction.clone(),
                    ts,
                });
                self.emit_ads(json!({
                    "type": "context",
                    "id": format!("{}-compaction", self.client_message_id),
                    "text": text,
                    "compaction": compaction,
                    "ts": ts,
                }));
            }
            SessionUpdate::UserMessageChunk { .. } => {
                // Replayed user prompt chunks during `session/load`; no assistant delta emitted.
            }
            SessionUpdate::Unknown(payload) => {
                self.events.push(AcpStreamEvent::RawUpdate { payload, ts });
            }
        }
    }

    pub fn response_text(&self) -> &str {
        &self.response_text
    }

    pub fn thought_text(&self) -> &str {
        &self.thought_text
    }

    pub fn usage(&self) -> Option<&UsageUpdateInfo> {
        self.usage.as_ref()
    }

    pub fn events(&self) -> &[AcpStreamEvent] {
        &self.events
    }

    pub fn into_parts(self) -> (String, String, Option<UsageUpdateInfo>, Vec<AcpStreamEvent>) {
        (
            self.response_text,
            self.thought_text,
            self.usage,
            self.events,
        )
    }

    pub fn finalize_unfinished_subagents(&mut self, terminal_status: &str, message: &str) {
        let status = match terminal_status.trim() {
            "cancelled" | "canceled" => "cancelled",
            "completed" => "completed",
            _ => "failed",
        };
        let is_cancelled = status == "cancelled";
        let fallback_message = if message.trim().is_empty() {
            if is_cancelled {
                "Subagent cancelled."
            } else {
                "Subagent interrupted before completion."
            }
        } else {
            message.trim()
        };
        let keys: Vec<String> = self
            .subagents
            .iter()
            .filter(|(_, state)| !state.terminal_emitted)
            .map(|(key, _)| key.clone())
            .collect();
        if keys.is_empty() {
            return;
        }
        let ts = now_unix_millis();
        for key in keys {
            let (child_envelopes, parent_frame) = {
                let Some(state) = self.subagents.get_mut(&key) else {
                    continue;
                };
                if state.terminal_emitted {
                    continue;
                }
                let completed_at = ts.max(state.started_at);
                let elapsed_ms = completed_at.saturating_sub(state.started_at);
                let child_cmid = format!("subagent:{}", state.subagent_id);
                let mut envelopes: Vec<(String, String, Value, Option<Value>)> = Vec::new();
                flush_bridged_thought(state, &child_cmid, completed_at, &mut envelopes);
                let bridged_text = state.bridged_assistant_text.trim().to_string();
                let flushed_item_id =
                    flush_bridged_assistant(state, &child_cmid, completed_at, &mut envelopes);

                if status == "completed" {
                    let assistant_items = if let Some(item_id) = flushed_item_id.as_ref() {
                        json!([{ "id": item_id, "text": bridged_text }])
                    } else {
                        json!([])
                    };
                    envelopes.push((
                        state.subagent_id.clone(),
                        state.child_session_id.clone(),
                        json!({
                            "type": "result",
                            "ok": true,
                            "clientMessageId": child_cmid,
                            "output": bridged_text,
                            "assistantItems": assistant_items,
                            "threadId": state.child_session_id,
                            "effectiveModel": state.model,
                            "contextMode": "fresh",
                            "outcome": "completed",
                            "startedAt": state.started_at,
                            "completedAt": completed_at,
                            "elapsedMs": elapsed_ms,
                            "ts": completed_at,
                        }),
                        None,
                    ));
                } else {
                    envelopes.push((
                        state.subagent_id.clone(),
                        state.child_session_id.clone(),
                        json!({
                            "type": "error",
                            "clientMessageId": child_cmid,
                            "message": fallback_message,
                            "aborted": is_cancelled,
                            "outcome": if is_cancelled { "stopped" } else { "failed" },
                            "startedAt": state.started_at,
                            "completedAt": completed_at,
                            "elapsedMs": elapsed_ms,
                            "ts": completed_at,
                            "errorInfo": {
                                "code": if is_cancelled { "turn_cancelled" } else { "acp_subagent_error" },
                                "retryable": false,
                                "needsReset": false,
                            }
                        }),
                        Some(json!({
                            "role": "status",
                            "text": fallback_message,
                            "ts": completed_at,
                            "kind": "error",
                        })),
                    ));
                }

                state.terminal_emitted = true;
                state.revision += 1;
                state.bridged_tool_calls.clear();
                state.emitted_step_states.clear();

                let mut subagent = Map::new();
                subagent.insert("id".to_string(), json!(state.subagent_id));
                subagent.insert("childSessionId".to_string(), json!(state.child_session_id));
                subagent.insert("role".to_string(), json!(state.role));
                subagent.insert("title".to_string(), json!(state.title));
                subagent.insert("status".to_string(), json!(status));
                subagent.insert("readOnly".to_string(), json!(state.read_only));
                subagent.insert("transcriptMode".to_string(), json!(state.transcript_mode));
                if let Some(prompt) = state.prompt.as_ref() {
                    subagent.insert("prompt".to_string(), json!(prompt));
                }
                subagent.insert("startedAt".to_string(), json!(state.started_at));
                subagent.insert("completedAt".to_string(), json!(completed_at));
                subagent.insert("elapsedMs".to_string(), json!(elapsed_ms));
                if let Some(model) = state.model.as_ref() {
                    subagent.insert("modelId".to_string(), json!(model));
                }
                let final_summary = if status == "completed" && !bridged_text.is_empty() {
                    truncate_bridge_chars(
                        bridged_text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or(&bridged_text),
                        200,
                    )
                } else {
                    fallback_message.to_string()
                };
                subagent.insert("summary".to_string(), json!(final_summary));
                if status == "completed" {
                    if !bridged_text.is_empty() {
                        subagent.insert("output".to_string(), json!(bridged_text));
                    }
                } else {
                    subagent.insert("output".to_string(), json!(fallback_message));
                }
                subagent.insert("steps".to_string(), json!(state.steps));

                let parent_frame = json!({
                    "type": "subagent",
                    "clientMessageId": self.client_message_id,
                    "eventId": format!("subagent:{}", state.subagent_id),
                    "revision": state.revision,
                    "ts": completed_at,
                    "subagent": Value::Object(subagent),
                });
                (envelopes, parent_frame)
            };

            self.upstream_child_sessions
                .retain(|_, mapped| mapped != &key);
            for (sid, csid, event, persist_history) in child_envelopes {
                self.emit_subagent_child(&sid, &csid, event, persist_history);
            }
            self.emit_ads(parent_frame);
        }
    }

    pub fn handle_child_session_update(
        &mut self,
        upstream_session_id: &str,
        update: SessionUpdate,
    ) -> bool {
        let upstream_id = upstream_session_id.trim();
        if upstream_id.is_empty()
            || self
                .parent_session_id
                .as_deref()
                .is_some_and(|parent| parent == upstream_id)
        {
            return false;
        }
        let subagent_key = if let Some(mapped) = self.upstream_child_sessions.get(upstream_id) {
            let mapped = mapped.clone();
            if self
                .subagents
                .get(&mapped)
                .is_none_or(|state| state.terminal_emitted)
            {
                return false;
            }
            Some(mapped)
        } else {
            let running_candidates: Vec<String> = self
                .subagents
                .iter()
                .filter(|(_, state)| {
                    !state.terminal_emitted
                        && !state.ambiguous_concurrent
                        && state
                            .upstream_child_session_id
                            .as_deref()
                            .is_none_or(|id| id == upstream_id)
                })
                .map(|(key, _)| key.clone())
                .collect();
            if running_candidates.len() == 1 {
                Some(running_candidates[0].clone())
            } else {
                None
            }
        };
        let Some(subagent_key) = subagent_key else {
            return false;
        };

        let ts = now_unix_millis();
        let mut envelopes: Vec<(String, String, Value, Option<Value>)> = Vec::new();
        let mut promoted_parent_frame: Option<Value> = None;
        {
            let Some(state) = self.subagents.get_mut(&subagent_key) else {
                return false;
            };
            if state.terminal_emitted {
                return false;
            }
            let child_cmid = format!("subagent:{}", state.subagent_id);
            let sid = state.subagent_id.clone();
            let csid = state.child_session_id.clone();

            match update {
                SessionUpdate::AgentMessageChunk { content } => {
                    if let Some(text) = content.as_text().filter(|value| !value.is_empty()) {
                        flush_bridged_thought(state, &child_cmid, ts, &mut envelopes);
                        if !state.bridged_in_assistant {
                            state.bridged_phase_index += 1;
                            state.bridged_in_assistant = true;
                        }
                        let item_id = format!("{child_cmid}-assistant-{}", state.bridged_phase_index);
                        state.bridged_assistant_text.push_str(text);
                        envelopes.push((
                            sid,
                            csid,
                            json!({
                                "type": "delta",
                                "clientMessageId": child_cmid,
                                "delta": text,
                                "assistantItemId": item_id,
                                "ts": ts,
                            }),
                            None,
                        ));
                    }
                }
                SessionUpdate::AgentThoughtChunk { content } => {
                    if let Some(text) = content.as_text().filter(|value| !value.is_empty()) {
                        flush_bridged_assistant(state, &child_cmid, ts, &mut envelopes);
                        state.bridged_thought_text.push_str(text);
                        envelopes.push((
                            sid,
                            csid,
                            json!({
                                "type": "thought",
                                "clientMessageId": child_cmid,
                                "delta": text,
                                "ts": ts,
                            }),
                            None,
                        ));
                    }
                }
                SessionUpdate::ToolCall(info) | SessionUpdate::ToolCallUpdate(info) => {
                    flush_bridged_thought(state, &child_cmid, ts, &mut envelopes);
                    flush_bridged_assistant(state, &child_cmid, ts, &mut envelopes);
                    let merged = merge_tool_call_into(&mut state.bridged_tool_calls, info);
                    let status = merged.status.as_deref().unwrap_or("in_progress");
                    let normalized_status = match status.trim().to_ascii_lowercase().as_str() {
                        "completed" | "done" | "ok" | "succeeded" | "success" => "completed",
                        "failed" | "error" => "failed",
                        "cancelled" | "canceled" => "cancelled",
                        _ => "in_progress",
                    };
                    let title = merged
                        .title
                        .as_deref()
                        .filter(|v| !v.trim().is_empty())
                        .or(merged.kind.as_deref())
                        .unwrap_or("tool");
                    let output = extract_subagent_output(&merged);
                    let exit_code = extract_tool_exit_code(&merged);
                    let mut command = Map::new();
                    command.insert("id".to_string(), json!(merged.tool_call_id));
                    command.insert("identity".to_string(), json!(merged.tool_call_id));
                    command.insert("command".to_string(), json!(title));
                    command.insert("title".to_string(), json!(title));
                    command.insert(
                        "kind".to_string(),
                        json!(merged.kind.as_deref().unwrap_or("tool")),
                    );
                    command.insert("status".to_string(), json!(normalized_status));
                    if let Some(code) = exit_code {
                        command.insert("exit_code".to_string(), json!(code));
                    }
                    if let Some(output) = output.as_deref() {
                        command.insert("output".to_string(), json!(output));
                    }
                    let command_value = Value::Object(command);
                    let is_done = normalized_status != "in_progress";
                    let sig = hash_step_signature(normalized_status, output.as_deref().unwrap_or(""));
                    let should_persist = is_done
                        && state
                            .emitted_step_states
                            .get(&merged.tool_call_id)
                            .is_none_or(|prev| *prev != sig);
                    if should_persist {
                        state
                            .emitted_step_states
                            .insert(merged.tool_call_id.clone(), sig);
                    }
                    let persist_history = should_persist.then(|| {
                        json!({
                            "role": "status",
                            "text": command_value.to_string(),
                            "ts": ts,
                            "kind": "command",
                        })
                    });
                    envelopes.push((
                        sid,
                        csid,
                        json!({
                            "type": "command",
                            "clientMessageId": child_cmid,
                            "eventId": format!("command:{}:{}:{}", state.subagent_id, merged.tool_call_id, normalized_status),
                            "ts": ts,
                            "command": command_value,
                        }),
                        persist_history,
                    ));
                }
                _ => {}
            }

            if envelopes.is_empty() {
                return false;
            }

            if state.upstream_child_session_id.is_none() {
                state.upstream_child_session_id = Some(upstream_id.to_string());
            }
            if state.transcript_mode != SUBAGENT_TRANSCRIPT_ACP_BRIDGED {
                state.transcript_mode = SUBAGENT_TRANSCRIPT_ACP_BRIDGED;
                state.revision += 1;
                let mut subagent = Map::new();
                subagent.insert("id".to_string(), json!(state.subagent_id));
                subagent.insert("childSessionId".to_string(), json!(state.child_session_id));
                subagent.insert("role".to_string(), json!(state.role));
                subagent.insert("title".to_string(), json!(state.title));
                subagent.insert("status".to_string(), json!("running"));
                subagent.insert("readOnly".to_string(), json!(state.read_only));
                subagent.insert("transcriptMode".to_string(), json!(state.transcript_mode));
                if let Some(prompt) = state.prompt.as_ref() {
                    subagent.insert("prompt".to_string(), json!(prompt));
                }
                subagent.insert("startedAt".to_string(), json!(state.started_at));
                if let Some(model) = state.model.as_ref() {
                    subagent.insert("modelId".to_string(), json!(model));
                }
                subagent.insert("steps".to_string(), json!(state.steps));
                promoted_parent_frame = Some(json!({
                    "type": "subagent",
                    "clientMessageId": self.client_message_id,
                    "eventId": format!("subagent:{}", state.subagent_id),
                    "revision": state.revision,
                    "metadataOnly": true,
                    "ts": ts,
                    "subagent": Value::Object(subagent),
                }));
            }
        }

        self.upstream_child_sessions
            .entry(upstream_id.to_string())
            .or_insert_with(|| subagent_key.clone());

        if let Some(parent_frame) = promoted_parent_frame {
            self.emit_ads(parent_frame);
        }
        for (sid, csid, event, persist_history) in envelopes {
            self.emit_subagent_child(&sid, &csid, event, persist_history);
        }
        true
    }

    fn merge_tool_call(&mut self, incoming: ToolCallInfo) -> ToolCallInfo {
        merge_tool_call_into(&mut self.tool_calls, incoming)
    }

    fn emit_tool_call_frame(&mut self, tool_call: &ToolCallInfo, ts: i64) {
        if self.subagents.contains_key(&tool_call.tool_call_id)
            || is_subagent_tool_call(tool_call)
        {
            self.emit_subagent_frame(tool_call, ts);
            return;
        }
        let command_label = tool_call
            .title
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .or(tool_call.kind.as_deref())
            .unwrap_or("tool");
        let status = tool_call.status.as_deref().unwrap_or("in_progress");
        let mut command = Map::new();
        command.insert("id".to_string(), json!(tool_call.tool_call_id));
        command.insert("command".to_string(), json!(command_label));
        command.insert("status".to_string(), json!(status));
        if let Some(kind) = tool_call.kind.as_ref() {
            command.insert("kind".to_string(), json!(kind));
        }
        if !tool_call.locations.is_empty() {
            command.insert("locations".to_string(), json!(tool_call.locations));
        }
        if let Some(raw_input) = tool_call.raw_input.as_ref() {
            command.insert("rawInput".to_string(), raw_input.clone());
        }
        if let Some(raw_output) = tool_call.raw_output.as_ref() {
            command.insert("rawOutput".to_string(), raw_output.clone());
        }
        if let Some(exit_code) = tool_call
            .extra
            .get("exit_code")
            .and_then(Value::as_i64)
            .or_else(|| {
                tool_call.raw_output.as_ref().and_then(|output| {
                    output
                        .get("exit_code")
                        .or_else(|| output.get("exitCode"))
                        .and_then(Value::as_i64)
                })
            })
        {
            command.insert("exit_code".to_string(), json!(exit_code));
        }
        if !tool_call.content.is_empty() {
            command.insert("content".to_string(), json!(tool_call.content));
        }
        self.emit_ads(json!({
            "type": "command",
            "clientMessageId": self.client_message_id,
            "command": Value::Object(command),
            "ts": ts,
        }));
    }

    fn emit_subagent_frame(&mut self, tool_call: &ToolCallInfo, ts: i64) {
        let child_session_id =
            subagent_chat_session_id(&self.client_message_id, &tool_call.tool_call_id);
        let discovered_upstream_child =
            extract_upstream_child_session_id(tool_call, self.parent_session_id.as_deref());

        let input_obj = tool_call.raw_input.as_ref().and_then(Value::as_object);
        let role = input_obj
            .and_then(|obj| {
                first_non_empty_str(
                    obj,
                    &[
                        "role",
                        "Role",
                        "subagent_type",
                        "typeName",
                        "TypeName",
                        "agent_type",
                    ],
                )
            })
            .unwrap_or("subagent")
            .to_string();
        let prompt = input_obj
            .and_then(|obj| first_non_empty_str(obj, &["prompt", "Prompt", "task", "instruction"]))
            .map(str::to_string);
        let read_only = input_obj
            .and_then(|obj| obj.get("read_only").or_else(|| obj.get("readOnly")))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let title = input_obj
            .and_then(|obj| first_non_empty_str(obj, &["title", "description", "Role"]))
            .map(str::to_string)
            .or_else(|| {
                tool_call
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "Subagent".to_string());
        let model = input_obj
            .and_then(|obj| first_non_empty_str(obj, &["model", "Model"]))
            .map(str::to_string);

        let status = normalize_acp_subagent_status(tool_call.status.as_deref());
        let is_terminal = status != "running";

        let output = extract_subagent_output(tool_call);
        let summary = tool_call
            .raw_output
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|obj| first_non_empty_str(obj, &["summary"]))
            .map(str::to_string)
            .or_else(|| {
                output
                    .as_deref()
                    .and_then(|text| text.lines().map(str::trim).find(|l| !l.is_empty()))
                    .map(|line| truncate_bridge_chars(line, 200))
            });
        let steps = extract_subagent_steps(tool_call);

        let is_new_entry = !self.subagents.contains_key(&tool_call.tool_call_id);
        let mut mark_ambiguous = false;
        if is_new_entry && discovered_upstream_child.is_none() && !is_terminal {
            let has_other_unbound_running = self.subagents.values().any(|other| {
                !other.terminal_emitted && other.upstream_child_session_id.is_none()
            });
            if has_other_unbound_running {
                mark_ambiguous = true;
                for other in self.subagents.values_mut() {
                    if !other.terminal_emitted && other.upstream_child_session_id.is_none() {
                        other.ambiguous_concurrent = true;
                    }
                }
            }
        }

        let (started_at, revision, transcript_mode, should_bind_upstream, became_terminal, child_envelopes) = {
            let state = self
                .subagents
                .entry(tool_call.tool_call_id.clone())
                .or_insert_with(|| SubagentTrackState {
                    subagent_id: tool_call.tool_call_id.clone(),
                    child_session_id: child_session_id.clone(),
                    role: role.clone(),
                    title: title.clone(),
                    prompt: prompt.clone(),
                    read_only,
                    model: model.clone(),
                    steps: steps.clone(),
                    started_at: ts,
                    revision: 0,
                    transcript_mode: SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT,
                    prompt_emitted: false,
                    prompt_is_fallback: false,
                    terminal_emitted: false,
                    ambiguous_concurrent: mark_ambiguous,
                    emitted_step_states: HashMap::new(),
                    upstream_child_session_id: discovered_upstream_child.clone(),
                    bridged_phase_index: 0,
                    bridged_in_assistant: false,
                    bridged_assistant_text: String::new(),
                    bridged_thought_text: String::new(),
                    bridged_tool_calls: HashMap::new(),
                });
            if role != "subagent" || state.role.trim().is_empty() {
                state.role = role.clone();
            }
            if !title.trim().is_empty() && (title != "Subagent" || state.title.trim().is_empty()) {
                state.title = title.clone();
            }
            if let Some(p) = prompt.as_ref().filter(|v| !v.trim().is_empty()) {
                state.prompt = Some(p.clone());
            }
            state.read_only = state.read_only || read_only;
            if model.is_some() {
                state.model = model.clone();
            }
            if !steps.is_empty() {
                state.steps = steps.clone();
            }
            let should_bind_upstream = if !state.terminal_emitted
                && state.upstream_child_session_id.is_none()
                && discovered_upstream_child.is_some()
            {
                state.upstream_child_session_id = discovered_upstream_child.clone();
                true
            } else {
                !state.terminal_emitted && discovered_upstream_child.is_some()
            };
            state.revision += 1;
            let started_at = state.started_at;
            let revision = state.revision;
            let transcript_mode = state.transcript_mode;
            let child_cmid = format!("subagent:{}", state.subagent_id);
            let mut envelopes: Vec<(String, String, Value, Option<Value>)> = Vec::new();

            let real_prompt = prompt
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            if !state.prompt_emitted {
                let prompt_text = real_prompt.unwrap_or(&title);
                let history_kind = build_client_message_history_kind(
                    &child_cmid,
                    Some(&PromptExecutionMetadata {
                        model: model.clone(),
                        origin: Some("subagent".to_string()),
                        turn_started_at: Some(started_at),
                        ..PromptExecutionMetadata::default()
                    }),
                );
                envelopes.push((
                    state.subagent_id.clone(),
                    state.child_session_id.clone(),
                    json!({
                        "type": "user",
                        "clientMessageId": child_cmid,
                        "text": prompt_text,
                        "ts": started_at,
                        "eventId": format!("user:{child_cmid}"),
                        "kind": history_kind,
                    }),
                    Some(json!({
                        "role": "user",
                        "text": prompt_text,
                        "ts": started_at,
                        "kind": history_kind,
                    })),
                ));
                if !is_terminal {
                    envelopes.push((
                        state.subagent_id.clone(),
                        state.child_session_id.clone(),
                        json!({
                            "type": "in_flight",
                            "inFlight": true,
                            "clientMessageId": child_cmid,
                            "startedAt": started_at,
                            "ts": started_at,
                        }),
                        None,
                    ));
                }
                state.prompt_emitted = true;
                state.prompt_is_fallback = real_prompt.is_none();
            } else if state.prompt_is_fallback
                && let Some(actual_prompt) = real_prompt
                && actual_prompt != state.title
            {
                let history_kind = build_client_message_history_kind(
                    &child_cmid,
                    Some(&PromptExecutionMetadata {
                        model: model.clone(),
                        origin: Some("subagent".to_string()),
                        turn_started_at: Some(started_at),
                        ..PromptExecutionMetadata::default()
                    }),
                );
                envelopes.push((
                    state.subagent_id.clone(),
                    state.child_session_id.clone(),
                    json!({
                        "type": "user",
                        "clientMessageId": child_cmid,
                        "text": actual_prompt,
                        "ts": ts,
                        "eventId": format!("user:{child_cmid}:prompt"),
                        "kind": history_kind,
                    }),
                    Some(json!({
                        "role": "user",
                        "text": actual_prompt,
                        "ts": ts,
                        "kind": history_kind,
                    })),
                ));
                state.prompt_is_fallback = false;
            }

            // Mirror any real captured steps exposed by upstream ACP into child command entries.
            for (idx, step) in steps.iter().enumerate() {
                let Some(obj) = step.as_object() else {
                    continue;
                };
                let step_id = obj
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("step-{idx}"));
                let step_status = obj
                    .get("status")
                    .and_then(Value::as_str)
                    .map(normalize_acp_step_status)
                    .unwrap_or("completed");
                let step_title = obj
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .unwrap_or("step");
                let step_kind = obj
                    .get("kind")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .unwrap_or("tool");
                let step_output = obj
                    .get("output")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty());
                let step_detail = obj
                    .get("detail")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty());
                let step_exit = obj
                    .get("exitCode")
                    .or_else(|| obj.get("exit_code"))
                    .and_then(Value::as_i64);
                let signature = hash_step_signature(step_status, step_output.unwrap_or(""));
                if state
                    .emitted_step_states
                    .get(&step_id)
                    .is_some_and(|prev| *prev == signature)
                {
                    continue;
                }
                state
                    .emitted_step_states
                    .insert(step_id.clone(), signature);
                let mut command = Map::new();
                command.insert("id".to_string(), json!(step_id));
                command.insert("identity".to_string(), json!(step_id));
                command.insert("kind".to_string(), json!(step_kind));
                command.insert("title".to_string(), json!(step_title));
                command.insert("command".to_string(), json!(step_title));
                command.insert("status".to_string(), json!(step_status));
                if let Some(detail) = step_detail {
                    command.insert("detail".to_string(), json!(detail));
                }
                if let Some(code) = step_exit {
                    command.insert("exit_code".to_string(), json!(code));
                }
                if let Some(out) = step_output {
                    command.insert(
                        "output".to_string(),
                        json!(truncate_bridge_chars(out, MAX_ACP_SUBAGENT_OUTPUT_CHARS)),
                    );
                }
                let command_value = Value::Object(command);
                let persist_history = (step_status != "in_progress").then(|| {
                    json!({
                        "role": "status",
                        "text": command_value.to_string(),
                        "ts": ts,
                        "kind": "command",
                    })
                });
                envelopes.push((
                    state.subagent_id.clone(),
                    state.child_session_id.clone(),
                    json!({
                        "type": "command",
                        "clientMessageId": child_cmid,
                        "eventId": format!("command:{}:{step_id}:{step_status}", state.subagent_id),
                        "ts": ts,
                        "command": command_value,
                    }),
                    persist_history,
                ));
            }

            let mut became_terminal = false;
            if is_terminal && !state.terminal_emitted {
                let completed_at = ts.max(started_at);
                let elapsed_ms = completed_at.saturating_sub(started_at);
                flush_bridged_thought(state, &child_cmid, completed_at, &mut envelopes);
                let bridged_text = state.bridged_assistant_text.trim().to_string();
                let flushed_item_id =
                    flush_bridged_assistant(state, &child_cmid, completed_at, &mut envelopes);
                let already_flushed_assistant = flushed_item_id.is_some();

                if status == "completed" {
                    let final_text = output
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| bridged_text.clone());
                    let final_item_id = if already_flushed_assistant && final_text == bridged_text {
                        flushed_item_id.unwrap_or_else(|| format!("{child_cmid}-final"))
                    } else {
                        let item_id = format!("{child_cmid}-final");
                        if !final_text.is_empty() {
                            envelopes.push((
                                state.subagent_id.clone(),
                                state.child_session_id.clone(),
                                json!({
                                    "type": "assistant_item",
                                    "clientMessageId": child_cmid,
                                    "assistantItemId": item_id,
                                    "assistantItemText": final_text,
                                    "ts": completed_at,
                                }),
                                Some(json!({
                                    "role": "ai",
                                    "text": final_text,
                                    "ts": completed_at,
                                })),
                            ));
                            envelopes.push((
                                state.subagent_id.clone(),
                                state.child_session_id.clone(),
                                json!({
                                    "type": "phase_complete",
                                    "phase": "assistant",
                                    "ts": completed_at,
                                }),
                                None,
                            ));
                        }
                        item_id
                    };
                    let assistant_items = if final_text.is_empty() {
                        json!([])
                    } else {
                        json!([{ "id": final_item_id, "text": final_text }])
                    };
                    envelopes.push((
                        state.subagent_id.clone(),
                        state.child_session_id.clone(),
                        json!({
                            "type": "result",
                            "ok": true,
                            "clientMessageId": child_cmid,
                            "output": final_text,
                            "assistantItems": assistant_items,
                            "threadId": state.child_session_id,
                            "effectiveModel": model,
                            "contextMode": "fresh",
                            "outcome": "completed",
                            "startedAt": started_at,
                            "completedAt": completed_at,
                            "elapsedMs": elapsed_ms,
                            "ts": completed_at,
                        }),
                        None,
                    ));
                } else {
                    let is_cancelled = status == "cancelled";
                    let err_msg = output
                        .clone()
                        .or_else(|| summary.clone())
                        .unwrap_or_else(|| {
                            if is_cancelled {
                                "Subagent cancelled.".to_string()
                            } else {
                                "Subagent failed.".to_string()
                            }
                        });
                    envelopes.push((
                        state.subagent_id.clone(),
                        state.child_session_id.clone(),
                        json!({
                            "type": "error",
                            "clientMessageId": child_cmid,
                            "message": err_msg,
                            "aborted": is_cancelled,
                            "outcome": if is_cancelled { "stopped" } else { "failed" },
                            "startedAt": started_at,
                            "completedAt": completed_at,
                            "elapsedMs": elapsed_ms,
                            "ts": completed_at,
                            "errorInfo": {
                                "code": if is_cancelled { "turn_cancelled" } else { "acp_subagent_error" },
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
                    ));
                }
                state.terminal_emitted = true;
                state.bridged_tool_calls.clear();
                state.emitted_step_states.clear();
                became_terminal = true;
            }

            (started_at, revision, transcript_mode, should_bind_upstream, became_terminal, envelopes)
        };

        if should_bind_upstream
            && let Some(upstream_id) = discovered_upstream_child.as_ref()
        {
            self.upstream_child_sessions
                .insert(upstream_id.clone(), tool_call.tool_call_id.clone());
        }
        if became_terminal {
            self.upstream_child_sessions
                .retain(|_, mapped| mapped != &tool_call.tool_call_id);
        }

        let mut subagent = Map::new();
        subagent.insert("id".to_string(), json!(tool_call.tool_call_id));
        subagent.insert("childSessionId".to_string(), json!(child_session_id));
        subagent.insert("role".to_string(), json!(role));
        subagent.insert("title".to_string(), json!(title));
        subagent.insert("status".to_string(), json!(status));
        subagent.insert("readOnly".to_string(), json!(read_only));
        subagent.insert("transcriptMode".to_string(), json!(transcript_mode));
        if let Some(prompt) = prompt {
            subagent.insert("prompt".to_string(), json!(prompt));
        }
        subagent.insert("startedAt".to_string(), json!(started_at));
        if is_terminal {
            let completed_at = ts.max(started_at);
            subagent.insert("completedAt".to_string(), json!(completed_at));
            subagent.insert(
                "elapsedMs".to_string(),
                json!(completed_at.saturating_sub(started_at)),
            );
        }
        if let Some(model) = model {
            subagent.insert("modelId".to_string(), json!(model));
        }
        if let Some(summary) = summary {
            subagent.insert("summary".to_string(), json!(summary));
        }
        if let Some(output) = output {
            subagent.insert("output".to_string(), json!(output));
        }
        subagent.insert("steps".to_string(), json!(steps));

        let parent_frame = json!({
            "type": "subagent",
            "clientMessageId": self.client_message_id,
            "eventId": format!("subagent:{}", tool_call.tool_call_id),
            "revision": revision,
            "ts": ts,
            "subagent": Value::Object(subagent),
        });

        if is_terminal {
            // Persist/emit child terminal envelopes BEFORE notifying parent of terminal completion
            // so clients reacting to parent terminal status always read complete child history.
            for (sid, csid, event, persist_history) in child_envelopes {
                self.emit_subagent_child(&sid, &csid, event, persist_history);
            }
            self.emit_ads(parent_frame);
        } else {
            self.emit_ads(parent_frame);
            for (sid, csid, event, persist_history) in child_envelopes {
                self.emit_subagent_child(&sid, &csid, event, persist_history);
            }
        }
    }

    fn emit_subagent_child(
        &self,
        subagent_id: &str,
        child_session_id: &str,
        event: Value,
        persist_history: Option<Value>,
    ) {
        let mut envelope = Map::new();
        envelope.insert("type".to_string(), json!("subagent_child_event"));
        envelope.insert("subagentId".to_string(), json!(subagent_id));
        envelope.insert("childSessionId".to_string(), json!(child_session_id));
        envelope.insert("event".to_string(), event);
        if let Some(history) = persist_history {
            envelope.insert("persistHistory".to_string(), history);
        }
        self.emit_ads(Value::Object(envelope));
    }

    fn emit_ads(&self, payload: Value) {
        if let Some(context) = self.context.as_ref() {
            context.emit(payload);
        }
    }
}

fn merge_tool_call_into(
    map: &mut HashMap<String, ToolCallInfo>,
    incoming: ToolCallInfo,
) -> ToolCallInfo {
    let entry = map
        .entry(incoming.tool_call_id.clone())
        .or_insert_with(|| ToolCallInfo {
            tool_call_id: incoming.tool_call_id.clone(),
            title: None,
            kind: None,
            status: None,
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: None,
            raw_output: None,
            extra: Map::new(),
        });
    if incoming.title.is_some() {
        entry.title = incoming.title;
    }
    if incoming.kind.is_some() {
        entry.kind = incoming.kind;
    }
    if incoming.status.is_some() {
        entry.status = incoming.status;
    }
    if !incoming.content.is_empty() {
        entry.content = incoming.content;
    }
    if !incoming.locations.is_empty() {
        entry.locations = incoming.locations;
    }
    if incoming.raw_input.is_some() {
        entry.raw_input = incoming.raw_input;
    }
    if incoming.raw_output.is_some() {
        entry.raw_output = incoming.raw_output;
    }
    for (key, value) in incoming.extra {
        entry.extra.insert(key, value);
    }
    entry.clone()
}

fn flush_bridged_thought(
    state: &mut SubagentTrackState,
    child_cmid: &str,
    ts: i64,
    envelopes: &mut Vec<(String, String, Value, Option<Value>)>,
) {
    let text = state.bridged_thought_text.trim().to_string();
    state.bridged_thought_text.clear();
    if text.is_empty() {
        return;
    }
    envelopes.push((
        state.subagent_id.clone(),
        state.child_session_id.clone(),
        json!({
            "type": "thought",
            "clientMessageId": child_cmid,
            "delta": "",
            "text": text,
            "done": true,
            "ts": ts,
        }),
        Some(json!({
            "role": "status",
            "text": text,
            "ts": ts,
            "kind": "thought",
        })),
    ));
}

fn flush_bridged_assistant(
    state: &mut SubagentTrackState,
    child_cmid: &str,
    ts: i64,
    envelopes: &mut Vec<(String, String, Value, Option<Value>)>,
) -> Option<String> {
    let text = state.bridged_assistant_text.trim().to_string();
    state.bridged_assistant_text.clear();
    state.bridged_in_assistant = false;
    if text.is_empty() {
        return None;
    }
    let item_id = format!("{child_cmid}-assistant-{}", state.bridged_phase_index.max(1));
    envelopes.push((
        state.subagent_id.clone(),
        state.child_session_id.clone(),
        json!({
            "type": "assistant_item",
            "clientMessageId": child_cmid,
            "assistantItemId": item_id,
            "assistantItemText": text,
            "ts": ts,
        }),
        Some(json!({
            "role": "ai",
            "text": text,
            "ts": ts,
        })),
    ));
    envelopes.push((
        state.subagent_id.clone(),
        state.child_session_id.clone(),
        json!({
            "type": "phase_complete",
            "phase": "assistant",
            "ts": ts,
        }),
        None,
    ));
    Some(item_id)
}

fn hash_step_signature(status: &str, output: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    status.hash(&mut hasher);
    output.hash(&mut hasher);
    hasher.finish()
}

fn extract_upstream_child_session_id(
    tool_call: &ToolCallInfo,
    parent_session_id: Option<&str>,
) -> Option<String> {
    const EXPLICIT_CHILD_KEYS: [&str; 5] = [
        "conversationId",
        "conversation_id",
        "childSessionId",
        "child_session_id",
        "subagentSessionId",
    ];
    const GENERIC_SESSION_KEYS: [&str; 4] = ["sessionId", "session_id", "threadId", "thread_id"];

    let accept = |candidate: Option<&str>| -> Option<String> {
        candidate
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .filter(|v| parent_session_id.is_none_or(|parent| parent != *v))
            .map(str::to_string)
    };

    let sources: [Option<&Map<String, Value>>; 4] = [
        tool_call.raw_output.as_ref().and_then(Value::as_object),
        Some(&tool_call.extra),
        tool_call.extra.get("_meta").and_then(Value::as_object),
        tool_call.raw_input.as_ref().and_then(Value::as_object),
    ];

    for keys in [&EXPLICIT_CHILD_KEYS[..], &GENERIC_SESSION_KEYS[..]] {
        for source in sources.iter().flatten() {
            if let Some(found) = accept(first_non_empty_str(source, keys)) {
                return Some(found);
            }
        }
    }
    None
}

fn extract_tool_exit_code(tool_call: &ToolCallInfo) -> Option<i64> {
    tool_call
        .extra
        .get("exit_code")
        .or_else(|| tool_call.extra.get("exitCode"))
        .and_then(Value::as_i64)
        .or_else(|| {
            tool_call.raw_output.as_ref().and_then(|output| {
                output
                    .get("exit_code")
                    .or_else(|| output.get("exitCode"))
                    .and_then(Value::as_i64)
            })
        })
}

fn normalize_acp_step_status(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "completed" | "done" | "ok" | "succeeded" | "success" => "completed",
        "failed" | "error" => "failed",
        "cancelled" | "canceled" => "cancelled",
        _ => "in_progress",
    }
}

fn is_subagent_tool_call(tool_call: &ToolCallInfo) -> bool {
    let matches_name = |raw: &str| {
        let lower = raw.trim().to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "subagent"
                | "agent"
                | "delegate"
                | "delegate_task"
                | "invoke_subagent"
                | "spawn_agent"
                | "run_subagent"
        ) || lower.starts_with("subagent:")
            || lower.starts_with("subagent ")
            || lower.starts_with("invoke_subagent")
            || lower.starts_with("spawn_agent")
            || lower.starts_with("delegate_task")
    };
    if tool_call.kind.as_deref().is_some_and(matches_name) {
        return true;
    }
    if tool_call.title.as_deref().is_some_and(matches_name) {
        return true;
    }
    if let Some(name) = tool_call
        .extra
        .get("toolName")
        .or_else(|| tool_call.extra.get("name"))
        .or_else(|| tool_call.extra.get("tool"))
        .and_then(Value::as_str)
        && matches_name(name)
    {
        return true;
    }
    if let Some(input) = tool_call.raw_input.as_ref().and_then(Value::as_object) {
        let has_prompt =
            first_non_empty_str(input, &["prompt", "Prompt", "task", "instruction"]).is_some();
        let has_agent_role = first_non_empty_str(
            input,
            &["role", "Role", "subagent_type", "typeName", "TypeName", "agent_type"],
        )
        .is_some();
        if has_prompt && has_agent_role {
            return true;
        }
    }
    false
}

fn normalize_acp_subagent_status(raw: Option<&str>) -> &'static str {
    match raw.map(str::trim).unwrap_or("in_progress").to_ascii_lowercase().as_str() {
        "completed" | "done" | "ok" | "succeeded" | "success" => "completed",
        "failed" | "error" => "failed",
        "cancelled" | "canceled" => "cancelled",
        _ => "running",
    }
}

fn first_non_empty_str<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .filter_map(|key| obj.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .find(|value| !value.is_empty())
}

fn extract_subagent_output(tool_call: &ToolCallInfo) -> Option<String> {
    let mut parts = Vec::new();
    for block in &tool_call.content {
        let text = match block {
            Value::String(s) => Some(s.as_str()),
            Value::Object(obj) => obj
                .get("text")
                .and_then(Value::as_str)
                .or_else(|| {
                    obj.get("content")
                        .and_then(Value::as_object)
                        .and_then(|inner| inner.get("text"))
                        .and_then(Value::as_str)
                })
                .or_else(|| obj.get("content").and_then(Value::as_str)),
            _ => None,
        };
        if let Some(trimmed) = text.map(str::trim).filter(|v| !v.is_empty()) {
            parts.push(trimmed.to_string());
        }
    }
    if !parts.is_empty() {
        return Some(truncate_bridge_chars(
            &parts.join("\n\n"),
            MAX_ACP_SUBAGENT_OUTPUT_CHARS,
        ));
    }
    match tool_call.raw_output.as_ref()? {
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty())
                .then(|| truncate_bridge_chars(trimmed, MAX_ACP_SUBAGENT_OUTPUT_CHARS))
        }
        Value::Object(obj) => first_non_empty_str(
            obj,
            &["output", "result", "text", "content", "summary", "error", "message"],
        )
        .map(|text| truncate_bridge_chars(text, MAX_ACP_SUBAGENT_OUTPUT_CHARS)),
        _ => None,
    }
}

fn extract_subagent_steps(tool_call: &ToolCallInfo) -> Vec<Value> {
    let steps = tool_call
        .raw_output
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|obj| obj.get("steps"))
        .or_else(|| tool_call.extra.get("steps"))
        .and_then(Value::as_array);
    steps.cloned().unwrap_or_default()
}

fn truncate_bridge_chars(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridges_acp_subagent_tool_calls_to_coalesced_subagent_events() {
        let emitted = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&emitted);
        let ctx = PromptRunContext::new(Arc::new(move |payload| {
            sink.lock().expect("emitted").push(payload);
        }));
        let mut bridge = AcpEventBridge::new("msg-1", Some(ctx));

        bridge.handle_update(SessionUpdate::ToolCall(ToolCallInfo {
            tool_call_id: "sub-1".to_string(),
            title: Some("invoke_subagent".to_string()),
            kind: Some("subagent".to_string()),
            status: Some("in_progress".to_string()),
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: Some(json!({
                "role": "research",
                "title": "Inspect auth middleware",
                "prompt": "Find all cookie auth entry points"
            })),
            raw_output: None,
            extra: Map::new(),
        }));

        bridge.handle_update(SessionUpdate::ToolCallUpdate(ToolCallInfo {
            tool_call_id: "sub-1".to_string(),
            title: None,
            kind: None,
            status: Some("completed".to_string()),
            content: vec![json!({
                "type": "content",
                "content": {
                    "type": "text",
                    "text": "Checked all 4 routes; cookies are verified."
                }
            })],
            locations: Vec::new(),
            raw_input: None,
            raw_output: None,
            extra: Map::new(),
        }));

        // Regular non-subagent tool call still emits type="command"
        bridge.handle_update(SessionUpdate::ToolCall(ToolCallInfo {
            tool_call_id: "cmd-1".to_string(),
            title: Some("cargo test".to_string()),
            kind: Some("execute".to_string()),
            status: Some("completed".to_string()),
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: None,
            raw_output: None,
            extra: Map::new(),
        }));

        let frames = emitted.lock().expect("emitted").clone();
        let subagent_frames: Vec<&Value> = frames
            .iter()
            .filter(|f| f["type"] == "subagent")
            .collect();
        let child_frames: Vec<&Value> = frames
            .iter()
            .filter(|f| f["type"] == "subagent_child_event")
            .collect();
        let command_frames: Vec<&Value> = frames
            .iter()
            .filter(|f| f["type"] == "command")
            .collect();

        assert_eq!(subagent_frames.len(), 2);
        assert_eq!(command_frames.len(), 1);
        let expected_child_session_id = subagent_chat_session_id("msg-1", "sub-1");
        assert_eq!(subagent_frames[0]["eventId"], "subagent:sub-1");
        assert_eq!(subagent_frames[0]["revision"], 1);
        assert_eq!(subagent_frames[0]["subagent"]["status"], "running");
        assert_eq!(subagent_frames[0]["subagent"]["role"], "research");
        assert_eq!(subagent_frames[0]["subagent"]["title"], "Inspect auth middleware");
        assert_eq!(
            subagent_frames[0]["subagent"]["prompt"],
            "Find all cookie auth entry points"
        );
        assert_eq!(
            subagent_frames[0]["subagent"]["childSessionId"],
            expected_child_session_id
        );
        assert_eq!(
            subagent_frames[0]["subagent"]["transcriptMode"],
            SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT
        );

        assert_eq!(subagent_frames[1]["eventId"], "subagent:sub-1");
        assert_eq!(subagent_frames[1]["revision"], 2);
        assert_eq!(subagent_frames[1]["subagent"]["status"], "completed");
        assert_eq!(
            subagent_frames[1]["subagent"]["output"],
            "Checked all 4 routes; cookies are verified."
        );
        assert!(subagent_frames[1]["subagent"]["completedAt"].is_i64());

        // Child frames contain captured prompt, in_flight, final assistant_item, phase_complete, and result
        // (and never fabricate synthetic thought events for opaque tool calls).
        let child_types: Vec<&str> = child_frames
            .iter()
            .filter_map(|f| f["event"]["type"].as_str())
            .collect();
        assert!(child_types.contains(&"user"));
        assert!(child_types.contains(&"in_flight"));
        assert!(child_types.contains(&"assistant_item"));
        assert!(child_types.contains(&"result"));
        assert!(!child_types.contains(&"thought"));
        assert!(child_frames
            .iter()
            .all(|f| f["childSessionId"] == expected_child_session_id));
    }

    #[test]
    fn bridges_real_acp_child_session_updates_into_acp_bridged_child_thread() {
        let emitted = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&emitted);
        let ctx = PromptRunContext::new(Arc::new(move |payload| {
            sink.lock().expect("emitted").push(payload);
        }));
        let mut bridge = AcpEventBridge::new("msg-2", Some(ctx));

        bridge.handle_update(SessionUpdate::ToolCall(ToolCallInfo {
            tool_call_id: "sub-2".to_string(),
            title: Some("invoke_subagent".to_string()),
            kind: Some("subagent".to_string()),
            status: Some("in_progress".to_string()),
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: Some(json!({
                "role": "review",
                "title": "Review PR diff",
                "prompt": "Check SQLite transactions",
                "read_only": true
            })),
            raw_output: Some(json!({ "conversationId": "upstream-child-99" })),
            extra: Map::new(),
        }));

        // Real nested session/update notifications from upstream child session
        assert!(bridge.handle_child_session_update(
            "upstream-child-99",
            SessionUpdate::AgentThoughtChunk {
                content: crate::protocol::ContentBlock::Text {
                    text: "Checking transaction boundaries...".to_string(),
                    annotations: None,
                },
            },
        ));
        assert!(bridge.handle_child_session_update(
            "upstream-child-99",
            SessionUpdate::ToolCall(ToolCallInfo {
                tool_call_id: "child-tool-1".to_string(),
                title: Some("read_file lib.rs".to_string()),
                kind: Some("read".to_string()),
                status: Some("completed".to_string()),
                content: vec![json!({ "text": "fn write_transaction() {}" })],
                locations: Vec::new(),
                raw_input: None,
                raw_output: None,
                extra: Map::new(),
            }),
        ));
        assert!(bridge.handle_child_session_update(
            "upstream-child-99",
            SessionUpdate::AgentMessageChunk {
                content: crate::protocol::ContentBlock::Text {
                    text: "All write transactions use IMMEDIATE.".to_string(),
                    annotations: None,
                },
            },
        ));

        bridge.handle_update(SessionUpdate::ToolCallUpdate(ToolCallInfo {
            tool_call_id: "sub-2".to_string(),
            title: None,
            kind: None,
            status: Some("completed".to_string()),
            content: vec![json!({ "text": "All write transactions use IMMEDIATE." })],
            locations: Vec::new(),
            raw_input: None,
            raw_output: None,
            extra: Map::new(),
        }));

        let frames = emitted.lock().expect("emitted").clone();
        let terminal_subagent = frames
            .iter()
            .rfind(|f| f["type"] == "subagent")
            .expect("terminal subagent frame");
        assert_eq!(
            terminal_subagent["subagent"]["transcriptMode"],
            SUBAGENT_TRANSCRIPT_ACP_BRIDGED
        );
        assert_eq!(terminal_subagent["subagent"]["readOnly"], true);

        let child_types: Vec<&str> = frames
            .iter()
            .filter(|f| f["type"] == "subagent_child_event")
            .filter_map(|f| f["event"]["type"].as_str())
            .collect();
        assert!(child_types.contains(&"thought"));
        assert!(child_types.contains(&"command"));
        assert!(child_types.contains(&"delta"));
        assert!(child_types.contains(&"assistant_item"));
        assert!(child_types.contains(&"result"));

        // Verify live promotion to acp_bridged emitted an updated parent frame BEFORE completion
        // and terminal child result preceded terminal parent subagent frame.
        let running_bridged_idx = frames.iter().position(|f| {
            f["type"] == "subagent"
                && f["subagent"]["status"] == "running"
                && f["subagent"]["transcriptMode"] == SUBAGENT_TRANSCRIPT_ACP_BRIDGED
        });
        assert!(running_bridged_idx.is_some());
        let child_result_idx = frames
            .iter()
            .rposition(|f| f["type"] == "subagent_child_event" && f["event"]["type"] == "result")
            .expect("child result");
        let parent_done_idx = frames
            .iter()
            .rposition(|f| f["type"] == "subagent" && f["subagent"]["status"] == "completed")
            .expect("parent completed");
        assert!(child_result_idx < parent_done_idx);

        // Post-terminal updates are ignored.
        assert!(!bridge.handle_child_session_update(
            "upstream-child-99",
            SessionUpdate::AgentMessageChunk {
                content: crate::protocol::ContentBlock::Text {
                    text: "Late stray text".to_string(),
                    annotations: None,
                },
            },
        ));
    }

    #[test]
    fn guards_acp_child_routing_against_non_transcript_parent_id_concurrency_and_abort() {
        let emitted = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&emitted);
        let ctx = PromptRunContext::new(Arc::new(move |payload| {
            sink.lock().expect("emitted").push(payload);
        }));
        let mut bridge =
            AcpEventBridge::new("msg-3", Some(ctx)).with_parent_session_id("parent-sess-1");

        // Subagent A echoes parent session ID in _meta; must NOT bind to parent-sess-1.
        let mut meta_extra = Map::new();
        meta_extra.insert("_meta".to_string(), json!({ "sessionId": "parent-sess-1" }));
        bridge.handle_update(SessionUpdate::ToolCall(ToolCallInfo {
            tool_call_id: "sub-a".to_string(),
            title: Some("invoke_subagent".to_string()),
            kind: Some("subagent".to_string()),
            status: Some("in_progress".to_string()),
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: Some(json!({ "role": "research", "prompt": "Task A" })),
            raw_output: None,
            extra: meta_extra,
        }));

        // Non-transcript update on a child session must NOT falsely promote to acp_bridged.
        assert!(!bridge.handle_child_session_update(
            "child-sess-unknown",
            SessionUpdate::ConfigOptionUpdate {
                config_options: Vec::new(),
            },
        ));
        assert_eq!(
            bridge.subagents["sub-a"].transcript_mode,
            SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT
        );

        // Starting concurrent unbound Subagent B marks both ambiguous so trailing updates cannot misroute.
        bridge.handle_update(SessionUpdate::ToolCall(ToolCallInfo {
            tool_call_id: "sub-b".to_string(),
            title: Some("invoke_subagent".to_string()),
            kind: Some("subagent".to_string()),
            status: Some("in_progress".to_string()),
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: Some(json!({ "role": "research", "prompt": "Task B" })),
            raw_output: None,
            extra: Map::new(),
        }));
        bridge.handle_update(SessionUpdate::ToolCallUpdate(ToolCallInfo {
            tool_call_id: "sub-b".to_string(),
            title: None,
            kind: None,
            status: Some("completed".to_string()),
            content: vec![json!({ "text": "B done" })],
            locations: Vec::new(),
            raw_input: None,
            raw_output: None,
            extra: Map::new(),
        }));
        // Trailing unbound update from B must NOT hijack A.
        assert!(!bridge.handle_child_session_update(
            "child-sess-b",
            SessionUpdate::AgentMessageChunk {
                content: crate::protocol::ContentBlock::Text {
                    text: "Stray B chunk".to_string(),
                    annotations: None,
                },
            },
        ));

        // Finalize unfinished Subagent A on parent abort.
        bridge.finalize_unfinished_subagents("cancelled", "Parent turn cancelled.");
        let frames = emitted.lock().expect("emitted").clone();
        let a_cancelled = frames.iter().rfind(|f| {
            f["type"] == "subagent"
                && f["subagent"]["id"] == "sub-a"
                && f["subagent"]["status"] == "cancelled"
        });
        assert!(a_cancelled.is_some());
        let a_child_error = frames.iter().rfind(|f| {
            f["type"] == "subagent_child_event"
                && f["subagentId"] == "sub-a"
                && f["event"]["type"] == "error"
                && f["event"]["aborted"] == true
        });
        assert!(a_child_error.is_some());
    }

    #[test]
    fn seals_intermediate_assistant_phase_before_subagent_and_marks_acp_bridged_promotion_metadata_only()
    {
        let emitted = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&emitted);
        let ctx = PromptRunContext::new(Arc::new(move |payload: Value| {
            sink.lock().expect("emitted").push(payload);
        }));
        let mut bridge =
            AcpEventBridge::new("msg-803", Some(ctx)).with_parent_session_id("parent-803");

        // 1. Parent streams phase 1 prose before launching a subagent.
        bridge.handle_update(SessionUpdate::AgentMessageChunk {
            content: crate::protocol::ContentBlock::Text {
                text: "Starting parallel review.".to_string(),
                annotations: None,
            },
        });

        // 2. Parent invokes subagent -> must seal phase 1 BEFORE subagent card.
        bridge.handle_update(SessionUpdate::ToolCall(ToolCallInfo {
            tool_call_id: "sub-803".to_string(),
            title: Some("invoke_subagent".to_string()),
            kind: Some("subagent".to_string()),
            status: Some("in_progress".to_string()),
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: Some(json!({ "role": "reviewer", "prompt": "Audit diff" })),
            raw_output: None,
            extra: Map::new(),
        }));

        // 3. Parent begins streaming phase 2 concurrently while subagent promotes to acp_bridged.
        bridge.handle_update(SessionUpdate::AgentMessageChunk {
            content: crate::protocol::ContentBlock::Text {
                text: "While review runs, ".to_string(),
                annotations: None,
            },
        });
        assert!(bridge.handle_child_session_update(
            "child-803",
            SessionUpdate::AgentMessageChunk {
                content: crate::protocol::ContentBlock::Text {
                    text: "Inspecting files".to_string(),
                    annotations: None,
                },
            },
        ));
        bridge.handle_update(SessionUpdate::AgentMessageChunk {
            content: crate::protocol::ContentBlock::Text {
                text: "checking tests.".to_string(),
                annotations: None,
            },
        });

        // 4. Simulate mid-turn interruption sealing partial phase 2.
        bridge.seal_active_assistant_phase(now_unix_millis());

        let frames = emitted.lock().expect("emitted").clone();
        let phase1_item_idx = frames
            .iter()
            .position(|f| {
                f["type"] == "assistant_item"
                    && f["assistantItemId"] == "msg-803-assistant-1"
                    && f["persistHistory"] == true
                    && f["terminal"] == false
            })
            .expect("phase 1 assistant_item sealed before subagent");
        let first_subagent_idx = frames
            .iter()
            .position(|f| f["type"] == "subagent" && f["subagent"]["id"] == "sub-803")
            .expect("initial subagent frame");
        assert!(
            phase1_item_idx < first_subagent_idx,
            "phase 1 assistant_item ({phase1_item_idx}) must precede subagent card ({first_subagent_idx})"
        );

        let promoted_frame = frames
            .iter()
            .find(|f| {
                f["type"] == "subagent"
                    && f["subagent"]["id"] == "sub-803"
                    && f["subagent"]["transcriptMode"] == SUBAGENT_TRANSCRIPT_ACP_BRIDGED
            })
            .expect("acp_bridged promotion frame");
        assert_eq!(promoted_frame["metadataOnly"], json!(true));

        let phase2_deltas: Vec<&Value> = frames
            .iter()
            .filter(|f| f["type"] == "delta" && f["assistantItemId"] == "msg-803-assistant-2")
            .collect();
        assert_eq!(phase2_deltas.len(), 2);

        let phase2_sealed = frames.iter().find(|f| {
            f["type"] == "assistant_item"
                && f["assistantItemId"] == "msg-803-assistant-2"
                && f["assistantItemText"] == "While review runs, checking tests."
                && f["persistHistory"] == true
                && f["terminal"] == false
        });
        assert!(
            phase2_sealed.is_some(),
            "partial phase 2 must seal with persistHistory=true on interruption"
        );
    }
}
