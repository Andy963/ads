use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const MAX_ACP_SUBAGENT_OUTPUT_CHARS: usize = 64_000;
const MAX_ACP_SUBAGENT_PATCH_DIFF_CHARS: usize = 128_000;
const MAX_ACP_SUBAGENT_CARD_STEPS: usize = 64;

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
    AvailableCommand, CompactionUpdateInfo, ConfigOption, ConfigOptionsState, ContentBlock,
    PermissionOption, PermissionOptionKind, PermissionOutcome, PlanEntry, SessionInfoUpdateInfo,
    SessionMessageChunkInfo, SessionMessageInfo, SessionUpdate, SubagentSpawnedInfo,
    SubagentStateUpdate, SubagentStateUpdateInfo, SubagentUpdateInfo, TOOL_EXTRA_DETAIL,
    TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD, ToolCallInfo, UsageUpdateInfo,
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
    reasoning_effort: Option<String>,
    steps: Vec<Value>,
    step_count: usize,
    seen_step_ids: HashSet<String>,
    started_at: i64,
    revision: i64,
    transcript_mode: &'static str,
    prompt_emitted: bool,
    prompt_is_fallback: bool,
    terminal_emitted: bool,
    ambiguous_concurrent: bool,
    background_async: bool,
    native_acp_protocol: bool,
    emitted_step_states: HashMap<String, u64>,
    /// Tracks `(diff_hash, persisted_to_history)` per tool call so streaming `in_progress`
    /// diffs still persist their `file_change` history row once the tool call completes.
    emitted_patch_hashes: HashMap<String, (u64, bool)>,
    seen_user_message_ids: HashSet<String>,
    user_turn_seq: usize,
    last_user_message: Option<String>,
    pending_session_message_chunks: HashMap<String, String>,
    terminal_status: Option<&'static str>,
    terminal_completed_at: Option<i64>,
    terminal_elapsed_ms: Option<i64>,
    terminal_summary: Option<String>,
    terminal_output: Option<String>,
    upstream_child_session_id: Option<String>,
    transcript_path: Option<String>,
    bridged_phase_index: usize,
    bridged_in_assistant: bool,
    bridged_assistant_text: String,
    bridged_last_completed_assistant_text: String,
    bridged_thought_text: String,
    bridged_tool_calls: HashMap<String, ToolCallInfo>,
}

/// Stateful per-turn bridge translating ACP `session/update` notifications into
/// ordered `AcpStreamEvent`s and ADS `PromptRunContext` frames.
pub struct AcpEventBridge {
    client_message_id: String,
    parent_session_id: Option<String>,
    runtime_id: Option<String>,
    transcript_data_dirs: Vec<String>,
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
    had_permission_approved: bool,
}

impl AcpEventBridge {
    pub fn new(client_message_id: impl Into<String>, context: Option<PromptRunContext>) -> Self {
        Self {
            client_message_id: client_message_id.into(),
            parent_session_id: None,
            runtime_id: None,
            transcript_data_dirs: Vec::new(),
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
            had_permission_approved: false,
        }
    }

    pub fn with_parent_session_id(mut self, session_id: impl Into<String>) -> Self {
        let trimmed = session_id.into().trim().to_string();
        self.parent_session_id = (!trimmed.is_empty()).then_some(trimmed);
        self
    }

    pub fn with_runtime_id(mut self, runtime_id: impl Into<String>) -> Self {
        let trimmed = runtime_id.into().trim().to_string();
        self.runtime_id = (!trimmed.is_empty()).then_some(trimmed);
        self
    }

    pub fn with_transcript_data_dirs(mut self, dirs: Vec<String>) -> Self {
        self.transcript_data_dirs = dirs
            .into_iter()
            .map(|dir| dir.trim().to_string())
            .filter(|dir| !dir.is_empty())
            .collect();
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

    pub fn mark_permission_approved(&mut self) {
        self.had_permission_approved = true;
        self.mark_retry_unsafe();
    }

    pub fn had_permission_approved(&self) -> bool {
        self.had_permission_approved
    }

    /// Captures `(response_text, thought_text, had_side_effects)` observed so far in the current
    /// turn so driver error enrichment never misclassifies mid-turn progress as pre-answer.
    pub fn snapshot_prompt_progress(&self) -> (String, String, bool) {
        let had_side_effects = self.had_permission_approved
            || !self.tool_calls.is_empty()
            || !self.subagents.is_empty()
            || self.events.iter().any(|event| match event {
                AcpStreamEvent::ToolCall { .. } => true,
                AcpStreamEvent::RawUpdate { payload, .. } => payload
                    .get("sessionUpdate")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind.starts_with("subagent_")),
                _ => false,
            });
        (
            self.response_text.clone(),
            self.thought_text.clone(),
            had_side_effects,
        )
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
        let assistant_item_id =
            format!("{}-assistant-{}", self.client_message_id, self.phase_index);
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
            SessionUpdate::SubagentUpdate(info) => {
                self.mark_retry_unsafe();
                self.handle_native_subagent_update(info, ts);
            }
            SessionUpdate::SubagentSpawned(info) => {
                self.mark_retry_unsafe();
                self.handle_v1_subagent_spawned(info, ts);
            }
            SessionUpdate::SubagentStateUpdate(info) => {
                self.mark_retry_unsafe();
                self.handle_v1_subagent_state_update(info, ts);
            }
            SessionUpdate::SessionMessage(info) => {
                self.mark_retry_unsafe();
                self.handle_parent_session_message(info, ts);
            }
            SessionUpdate::SessionMessageChunk(_)
            | SessionUpdate::SessionInfoUpdate(_)
            | SessionUpdate::StateUpdate(_) => {}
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

    pub fn subagent_count(&self) -> usize {
        self.subagents.len()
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
        self.finalize_unfinished_subagents_with(terminal_status, message, true);
    }

    pub fn finalize_unfinished_subagents_with(
        &mut self,
        terminal_status: &str,
        message: &str,
        include_background_async: bool,
    ) {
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
            .filter(|(_, state)| {
                !state.terminal_emitted && (include_background_async || !state.background_async)
            })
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
                let flushed_item_id =
                    flush_bridged_assistant(state, &child_cmid, completed_at, &mut envelopes);
                let bridged_text = state
                    .bridged_last_completed_assistant_text
                    .trim()
                    .to_string();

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

                let final_summary = if status == "completed" && !bridged_text.is_empty() {
                    build_subagent_card_summary(&bridged_text)
                } else {
                    Some(fallback_message.to_string())
                };
                let final_output = if status == "completed" {
                    (!bridged_text.is_empty()).then_some(bridged_text.as_str())
                } else {
                    Some(fallback_message)
                };
                state.terminal_emitted = true;
                state.terminal_status = Some(status);
                state.terminal_completed_at = Some(completed_at);
                state.terminal_elapsed_ms = Some(elapsed_ms);
                state.terminal_summary = final_summary.clone();
                state.terminal_output = final_output.map(str::to_string);
                state.revision += 1;
                state.bridged_tool_calls.clear();
                state.emitted_step_states.clear();

                let subagent = build_parent_subagent_payload(
                    self.runtime_id.as_deref(),
                    self.parent_session_id.as_deref(),
                    &self.transcript_data_dirs,
                    state,
                    status,
                    Some(completed_at),
                    Some(elapsed_ms),
                    final_summary.as_deref(),
                    final_output,
                );

                let parent_frame = json!({
                    "type": "subagent",
                    "clientMessageId": self.client_message_id,
                    "eventId": format!("subagent:{}", state.subagent_id),
                    "revision": state.revision,
                    "metadataOnly": true,
                    "ts": completed_at,
                    "subagent": subagent,
                });
                (envelopes, parent_frame)
            };

            if !self
                .subagents
                .get(&key)
                .is_some_and(|state| state.native_acp_protocol)
            {
                self.upstream_child_sessions
                    .retain(|_, mapped| mapped != &key);
            }
            for (sid, csid, event, persist_history) in child_envelopes {
                self.emit_subagent_child(&sid, &csid, event, persist_history);
            }
            self.emit_ads(parent_frame);
        }
    }

    fn ensure_native_subagent(
        &mut self,
        upstream_session_id: &str,
        title: Option<&str>,
        role: Option<&str>,
        prompt: Option<&str>,
        ts: i64,
    ) -> (String, bool) {
        if let Some(existing_key) = self
            .upstream_child_sessions
            .get(upstream_session_id)
            .cloned()
        {
            if let Some(state) = self.subagents.get_mut(&existing_key) {
                if let Some(t) = title.map(str::trim).filter(|v| !v.is_empty()) {
                    state.title = t.to_string();
                }
                if let Some(r) = role.map(str::trim).filter(|v| !v.is_empty()) {
                    state.role = r.to_string();
                    if r.eq_ignore_ascii_case("research") || r.eq_ignore_ascii_case("explorer") {
                        state.read_only = true;
                    }
                }
                if let Some(p) = prompt.map(str::trim).filter(|v| !v.is_empty())
                    && state.prompt.as_deref().is_none_or(|v| v.trim().is_empty())
                {
                    state.prompt = Some(p.to_string());
                }
                return (existing_key, false);
            }
        }

        let subagent_id = upstream_session_id.to_string();
        let child_session_id = subagent_chat_session_id(&self.client_message_id, &subagent_id);
        let clean_role = role
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or("subagent")
            .to_string();
        let clean_title = title
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .or_else(|| role.map(str::trim).filter(|v| !v.is_empty()))
            .unwrap_or("Subagent")
            .to_string();
        let clean_prompt = prompt
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        let read_only = clean_role.eq_ignore_ascii_case("research")
            || clean_role.eq_ignore_ascii_case("explorer");

        self.subagents.insert(
            subagent_id.clone(),
            SubagentTrackState {
                subagent_id: subagent_id.clone(),
                child_session_id,
                role: clean_role,
                title: clean_title,
                prompt: clean_prompt,
                read_only,
                model: None,
                reasoning_effort: None,
                steps: Vec::new(),
                step_count: 0,
                seen_step_ids: HashSet::new(),
                started_at: ts,
                revision: 0,
                transcript_mode: SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                prompt_emitted: false,
                prompt_is_fallback: false,
                terminal_emitted: false,
                ambiguous_concurrent: false,
                background_async: false,
                native_acp_protocol: true,
                emitted_step_states: HashMap::new(),
                emitted_patch_hashes: HashMap::new(),
                seen_user_message_ids: HashSet::new(),
                user_turn_seq: 0,
                last_user_message: None,
                pending_session_message_chunks: HashMap::new(),
                terminal_status: None,
                terminal_completed_at: None,
                terminal_elapsed_ms: None,
                terminal_summary: None,
                terminal_output: None,
                upstream_child_session_id: Some(upstream_session_id.to_string()),
                transcript_path: None,
                bridged_phase_index: 0,
                bridged_in_assistant: false,
                bridged_assistant_text: String::new(),
                bridged_last_completed_assistant_text: String::new(),
                bridged_thought_text: String::new(),
                bridged_tool_calls: HashMap::new(),
            },
        );
        self.upstream_child_sessions
            .insert(upstream_session_id.to_string(), subagent_id.clone());
        (subagent_id, true)
    }

    fn apply_native_subagent_state(
        &mut self,
        subagent_key: &str,
        state_update: &SubagentStateUpdate,
        ts: i64,
    ) {
        let normalized_state = state_update.state.trim().to_ascii_lowercase();
        let stop_reason = state_update
            .stop_reason
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase);
        let error_message = extract_state_error_message(state_update.error.as_ref());

        let (child_envelopes, parent_frame, is_terminal) = {
            let Some(state) = self.subagents.get_mut(subagent_key) else {
                return;
            };
            let child_cmid = format!("subagent:{}", state.subagent_id);
            let mut envelopes: Vec<(String, String, Value, Option<Value>)> = Vec::new();
            match normalized_state.as_str() {
                "running" | "requires_action" | "in_progress" => {
                    if !state.terminal_emitted {
                        return;
                    }
                    state.terminal_emitted = false;
                    state.terminal_status = None;
                    state.terminal_completed_at = None;
                    state.terminal_elapsed_ms = None;
                    state.terminal_summary = None;
                    state.terminal_output = None;
                    state.bridged_last_completed_assistant_text.clear();
                    state.revision += 1;
                    envelopes.push((
                        state.subagent_id.clone(),
                        state.child_session_id.clone(),
                        json!({
                            "type": "in_flight",
                            "inFlight": true,
                            "clientMessageId": child_cmid,
                            "startedAt": state.started_at,
                            "ts": ts,
                        }),
                        None,
                    ));
                    let subagent = build_parent_subagent_payload(
                        self.runtime_id.as_deref(),
                        self.parent_session_id.as_deref(),
                        &self.transcript_data_dirs,
                        state,
                        "running",
                        None,
                        None,
                        None,
                        None,
                    );
                    let frame = json!({
                        "type": "subagent",
                        "clientMessageId": self.client_message_id,
                        "eventId": format!("subagent:{}", state.subagent_id),
                        "revision": state.revision,
                        "metadataOnly": true,
                        "ts": ts,
                        "subagent": subagent,
                    });
                    (envelopes, Some(frame), false)
                }
                "idle" | "completed" | "failed" | "cancelled" | "canceled" | "unknown" => {
                    if state.terminal_emitted {
                        return;
                    }
                    let final_status = if normalized_state == "cancelled"
                        || normalized_state == "canceled"
                        || matches!(stop_reason.as_deref(), Some("cancelled" | "canceled"))
                    {
                        "cancelled"
                    } else if normalized_state == "failed"
                        || matches!(stop_reason.as_deref(), Some("error" | "refusal"))
                        || error_message.is_some()
                        || (normalized_state == "unknown"
                            && state.bridged_assistant_text.trim().is_empty()
                            && state
                                .bridged_last_completed_assistant_text
                                .trim()
                                .is_empty())
                    {
                        "failed"
                    } else {
                        "completed"
                    };

                    let completed_at = ts.max(state.started_at);
                    let elapsed_ms = completed_at.saturating_sub(state.started_at);
                    flush_bridged_thought(state, &child_cmid, completed_at, &mut envelopes);
                    let flushed_item_id =
                        flush_bridged_assistant(state, &child_cmid, completed_at, &mut envelopes);
                    let final_text = state
                        .bridged_last_completed_assistant_text
                        .trim()
                        .to_string();

                    if final_status == "completed" {
                        let assistant_items = if let Some(item_id) = flushed_item_id.as_ref() {
                            json!([{ "id": item_id, "text": final_text }])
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
                                "output": final_text,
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
                        let is_cancelled = final_status == "cancelled";
                        let err_msg = error_message.unwrap_or_else(|| {
                            if is_cancelled {
                                "Subagent cancelled.".to_string()
                            } else if normalized_state == "unknown" {
                                "Subagent session closed.".to_string()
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
                                "text": err_msg,
                                "ts": completed_at,
                                "kind": "error",
                            })),
                        ));
                    }

                    let summary = if final_status == "completed" && !final_text.is_empty() {
                        build_subagent_card_summary(&final_text)
                    } else if final_status != "completed" {
                        envelopes
                            .last()
                            .and_then(|(_, _, ev, _)| ev.get("message").and_then(Value::as_str))
                            .map(str::to_string)
                    } else {
                        None
                    };
                    let output_ref = if final_status == "completed" {
                        (!final_text.is_empty()).then_some(final_text.as_str())
                    } else {
                        summary.as_deref()
                    };
                    state.terminal_emitted = true;
                    state.terminal_status = Some(final_status);
                    state.terminal_completed_at = Some(completed_at);
                    state.terminal_elapsed_ms = Some(elapsed_ms);
                    state.terminal_summary = summary.clone();
                    state.terminal_output = output_ref.map(str::to_string);
                    state.revision += 1;
                    let subagent = build_parent_subagent_payload(
                        self.runtime_id.as_deref(),
                        self.parent_session_id.as_deref(),
                        &self.transcript_data_dirs,
                        state,
                        final_status,
                        Some(completed_at),
                        Some(elapsed_ms),
                        summary.as_deref(),
                        output_ref,
                    );
                    let frame = json!({
                        "type": "subagent",
                        "clientMessageId": self.client_message_id,
                        "eventId": format!("subagent:{}", state.subagent_id),
                        "revision": state.revision,
                        "metadataOnly": true,
                        "ts": completed_at,
                        "subagent": subagent,
                    });
                    (envelopes, Some(frame), true)
                }
                _ => return,
            }
        };

        if is_terminal {
            for (sid, csid, event, persist_history) in child_envelopes {
                self.emit_subagent_child(&sid, &csid, event, persist_history);
            }
            if let Some(frame) = parent_frame {
                self.emit_ads(frame);
            }
        } else {
            if let Some(frame) = parent_frame {
                self.emit_ads(frame);
            }
            for (sid, csid, event, persist_history) in child_envelopes {
                self.emit_subagent_child(&sid, &csid, event, persist_history);
            }
        }
    }

    fn handle_native_subagent_update(&mut self, info: SubagentUpdateInfo, ts: i64) {
        let upstream_id = info.session_id.trim().to_string();
        if upstream_id.is_empty()
            || self
                .parent_session_id
                .as_deref()
                .is_some_and(|parent| parent == upstream_id)
        {
            return;
        }
        let is_new = !self.upstream_child_sessions.contains_key(&upstream_id);
        if is_new {
            self.seal_active_assistant_phase(ts);
        }
        let (key, created) = self.ensure_native_subagent(
            &upstream_id,
            info.title.as_deref(),
            info.description.as_deref(),
            None,
            ts,
        );
        let metadata_changed = !created
            && (info.title.as_deref().is_some_and(|v| !v.trim().is_empty())
                || info
                    .description
                    .as_deref()
                    .is_some_and(|v| !v.trim().is_empty()));

        if created {
            let (parent_frame, in_flight_env) = {
                let Some(state) = self.subagents.get_mut(&key) else {
                    return;
                };
                state.revision += 1;
                let subagent = build_parent_subagent_payload(
                    self.runtime_id.as_deref(),
                    self.parent_session_id.as_deref(),
                    &self.transcript_data_dirs,
                    state,
                    "running",
                    None,
                    None,
                    None,
                    None,
                );
                let frame = json!({
                    "type": "subagent",
                    "clientMessageId": self.client_message_id,
                    "eventId": format!("subagent:{}", state.subagent_id),
                    "revision": state.revision,
                    "ts": ts,
                    "subagent": subagent,
                });
                let child_cmid = format!("subagent:{}", state.subagent_id);
                let in_flight = (
                    state.subagent_id.clone(),
                    state.child_session_id.clone(),
                    json!({
                        "type": "in_flight",
                        "inFlight": true,
                        "clientMessageId": child_cmid,
                        "startedAt": state.started_at,
                        "ts": ts,
                    }),
                    None,
                );
                (frame, in_flight)
            };
            self.emit_ads(parent_frame);
            self.emit_subagent_child(
                &in_flight_env.0,
                &in_flight_env.1,
                in_flight_env.2,
                in_flight_env.3,
            );
        } else if metadata_changed && info.state.is_none() {
            self.emit_parent_metadata_frame(&key, ts);
        }

        if let Some(state_update) = info.state.as_ref() {
            self.apply_native_subagent_state(&key, state_update, ts);
        }
    }

    fn handle_v1_subagent_spawned(&mut self, info: SubagentSpawnedInfo, ts: i64) {
        let upstream_id = info.subagent_session_id.trim().to_string();
        if upstream_id.is_empty()
            || self
                .parent_session_id
                .as_deref()
                .is_some_and(|parent| parent == upstream_id)
        {
            return;
        }
        let is_new = !self.upstream_child_sessions.contains_key(&upstream_id);
        if is_new {
            self.seal_active_assistant_phase(ts);
        }
        let (key, created) = self.ensure_native_subagent(
            &upstream_id,
            info.name.as_deref(),
            None,
            info.task.as_deref(),
            ts,
        );
        let (parent_frame, child_envelopes) = {
            let Some(state) = self.subagents.get_mut(&key) else {
                return;
            };
            state.revision += 1;
            let mut envelopes = Vec::new();
            let child_cmid = format!("subagent:{}", state.subagent_id);
            if let Some(task_text) = info
                .task
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                && !state.prompt_emitted
            {
                let history_kind = build_client_message_history_kind(
                    &child_cmid,
                    Some(&PromptExecutionMetadata {
                        model: state.model.clone(),
                        origin: Some("subagent".to_string()),
                        turn_started_at: Some(state.started_at),
                        ..PromptExecutionMetadata::default()
                    }),
                );
                envelopes.push((
                    state.subagent_id.clone(),
                    state.child_session_id.clone(),
                    json!({
                        "type": "user",
                        "clientMessageId": child_cmid,
                        "text": task_text,
                        "ts": state.started_at,
                        "eventId": format!("user:{child_cmid}"),
                        "kind": history_kind,
                    }),
                    Some(json!({
                        "role": "user",
                        "text": task_text,
                        "ts": state.started_at,
                        "kind": history_kind,
                    })),
                ));
                state.prompt_emitted = true;
                state.last_user_message = Some(task_text.to_string());
            }
            if created {
                envelopes.push((
                    state.subagent_id.clone(),
                    state.child_session_id.clone(),
                    json!({
                        "type": "in_flight",
                        "inFlight": true,
                        "clientMessageId": child_cmid,
                        "startedAt": state.started_at,
                        "ts": ts,
                    }),
                    None,
                ));
            }
            let subagent = build_parent_subagent_payload(
                self.runtime_id.as_deref(),
                self.parent_session_id.as_deref(),
                &self.transcript_data_dirs,
                state,
                if state.terminal_emitted {
                    state.terminal_status.unwrap_or("completed")
                } else {
                    "running"
                },
                state.terminal_completed_at,
                state.terminal_elapsed_ms,
                state.terminal_summary.as_deref(),
                state.terminal_output.as_deref(),
            );
            let frame = json!({
                "type": "subagent",
                "clientMessageId": self.client_message_id,
                "eventId": format!("subagent:{}", state.subagent_id),
                "revision": state.revision,
                "metadataOnly": !created,
                "ts": ts,
                "subagent": subagent,
            });
            (frame, envelopes)
        };
        self.emit_ads(parent_frame);
        for (sid, csid, event, persist_history) in child_envelopes {
            self.emit_subagent_child(&sid, &csid, event, persist_history);
        }
    }

    fn handle_v1_subagent_state_update(&mut self, info: SubagentStateUpdateInfo, ts: i64) {
        let upstream_id = info.subagent_session_id.trim();
        let Some(key) = self.upstream_child_sessions.get(upstream_id).cloned() else {
            return;
        };
        let state_update = match info.state {
            Value::String(raw) => SubagentStateUpdate {
                state: raw,
                ..SubagentStateUpdate::default()
            },
            Value::Object(_) => {
                serde_json::from_value::<SubagentStateUpdate>(info.state).unwrap_or_default()
            }
            _ => return,
        };
        if !state_update.state.trim().is_empty() {
            self.apply_native_subagent_state(&key, &state_update, ts);
        }
    }

    fn handle_parent_session_message(&mut self, info: SessionMessageInfo, ts: i64) {
        let Some(recipient_id) = info
            .recipient_session_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        else {
            return;
        };
        let Some(key) = self.upstream_child_sessions.get(recipient_id).cloned() else {
            return;
        };
        self.ingest_child_session_message(&key, info, ts);
    }

    fn ingest_child_session_message(
        &mut self,
        subagent_key: &str,
        info: SessionMessageInfo,
        ts: i64,
    ) -> bool {
        let mut text = content_blocks_to_text(&info.content);
        let msg_id = info.message_id.trim().to_string();
        let sender_msg_id = info
            .sender_message_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        let recipient_msg_id = info
            .recipient_message_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string);

        let (child_envelopes, update_parent_meta) = {
            let Some(state) = self.subagents.get_mut(subagent_key) else {
                return false;
            };
            // Combine any previously buffered `SessionMessageChunk` fragments for this message_id.
            if !msg_id.is_empty()
                && let Some(buffered) = state.pending_session_message_chunks.remove(&msg_id)
            {
                let buffered_trimmed = buffered.trim();
                if text.is_empty() {
                    text = buffered_trimmed.to_string();
                } else if !buffered_trimmed.is_empty() && !text.contains(buffered_trimmed) {
                    text = format!("{buffered_trimmed}{text}");
                }
            }
            let already_seen = (!msg_id.is_empty()
                && state.seen_user_message_ids.contains(&msg_id))
                || sender_msg_id
                    .as_ref()
                    .is_some_and(|id| state.seen_user_message_ids.contains(id))
                || recipient_msg_id
                    .as_ref()
                    .is_some_and(|id| state.seen_user_message_ids.contains(id));
            // Do not mark `msg_id` as seen when text is empty so subsequent `SessionMessageChunk`
            // frames for that message_id can still flush cleanly.
            if text.is_empty() {
                return true;
            }
            if !msg_id.is_empty() {
                state.seen_user_message_ids.insert(msg_id.clone());
            }
            if let Some(id) = sender_msg_id {
                state.seen_user_message_ids.insert(id);
            }
            if let Some(id) = recipient_msg_id {
                state.seen_user_message_ids.insert(id);
            }
            if already_seen {
                return true;
            }
            // Deduplicate identical initial prompt if parent/child views arrive without linked IDs.
            if state.last_user_message.as_deref() == Some(text.as_str())
                && !state.bridged_in_assistant
                && state.bridged_phase_index == 0
                && state.bridged_tool_calls.is_empty()
            {
                return true;
            }

            let mut envelopes = Vec::new();
            let child_cmid = format!("subagent:{}", state.subagent_id);
            let mut prompt_updated = false;
            if state.prompt.as_deref().is_none_or(|p| p.trim().is_empty()) {
                state.prompt = Some(text.clone());
                prompt_updated = true;
            }
            let reopened = state.terminal_emitted;
            if reopened {
                state.terminal_emitted = false;
                state.terminal_status = None;
                state.terminal_completed_at = None;
                state.terminal_elapsed_ms = None;
                state.terminal_summary = None;
                state.terminal_output = None;
                state.bridged_last_completed_assistant_text.clear();
            }
            state.user_turn_seq += 1;
            let turn_index = state.user_turn_seq;
            // Assign a unique client_message_id per follow-up turn so multi-turn user messages
            // never collide on `idx_history_entries_client_message_id`.
            let user_cmid = if turn_index == 1 && !state.prompt_emitted {
                child_cmid.clone()
            } else {
                format!("{child_cmid}:turn:{turn_index}")
            };
            let history_kind = build_client_message_history_kind(
                &user_cmid,
                Some(&PromptExecutionMetadata {
                    model: state.model.clone(),
                    origin: Some("subagent".to_string()),
                    turn_started_at: Some(ts),
                    ..PromptExecutionMetadata::default()
                }),
            );
            let event_id = if !msg_id.is_empty() {
                format!("user:{child_cmid}:{msg_id}")
            } else {
                format!("user:{child_cmid}:{turn_index}")
            };
            envelopes.push((
                state.subagent_id.clone(),
                state.child_session_id.clone(),
                json!({
                    "type": "user",
                    "clientMessageId": user_cmid,
                    "text": text,
                    "ts": ts,
                    "eventId": event_id,
                    "kind": history_kind,
                }),
                Some(json!({
                    "role": "user",
                    "text": text,
                    "ts": ts,
                    "kind": history_kind,
                })),
            ));
            if reopened {
                envelopes.push((
                    state.subagent_id.clone(),
                    state.child_session_id.clone(),
                    json!({
                        "type": "in_flight",
                        "inFlight": true,
                        "clientMessageId": child_cmid,
                        "startedAt": state.started_at,
                        "ts": ts,
                    }),
                    None,
                ));
            }
            state.prompt_emitted = true;
            state.prompt_is_fallback = false;
            state.last_user_message = Some(text);
            (envelopes, prompt_updated || reopened)
        };

        for (sid, csid, event, persist_history) in child_envelopes {
            self.emit_subagent_child(&sid, &csid, event, persist_history);
        }
        if update_parent_meta {
            self.emit_parent_metadata_frame(subagent_key, ts);
        }
        true
    }

    fn flush_pending_session_message_chunks(&mut self, subagent_key: &str, ts: i64) {
        let drained: Vec<(String, String)> = {
            let Some(state) = self.subagents.get_mut(subagent_key) else {
                return;
            };
            if state.pending_session_message_chunks.is_empty() {
                return;
            }
            let mut items: Vec<(String, String)> = state
                .pending_session_message_chunks
                .drain()
                .filter(|(_, body)| !body.trim().is_empty())
                .collect();
            items.sort_by(|a, b| a.0.cmp(&b.0));
            items
        };
        for (message_id, body) in drained {
            let synth = SessionMessageInfo {
                message_id,
                sender_session_id: None,
                recipient_session_id: None,
                sender_message_id: None,
                recipient_message_id: None,
                content: vec![ContentBlock::Text {
                    text: body,
                    annotations: None,
                }],
                extra: Map::new(),
            };
            let _ = self.ingest_child_session_message(subagent_key, synth, ts);
        }
    }

    fn emit_parent_metadata_frame(&mut self, subagent_key: &str, ts: i64) {
        let frame = {
            let Some(state) = self.subagents.get_mut(subagent_key) else {
                return;
            };
            state.revision += 1;
            let (status, completed_at, elapsed_ms, summary, output) = if state.terminal_emitted {
                (
                    state.terminal_status.unwrap_or("completed"),
                    state.terminal_completed_at,
                    state.terminal_elapsed_ms,
                    state.terminal_summary.as_deref(),
                    state.terminal_output.as_deref(),
                )
            } else {
                ("running", None, None, None, None)
            };
            let subagent = build_parent_subagent_payload(
                self.runtime_id.as_deref(),
                self.parent_session_id.as_deref(),
                &self.transcript_data_dirs,
                state,
                status,
                completed_at,
                elapsed_ms,
                summary,
                output,
            );
            json!({
                "type": "subagent",
                "clientMessageId": self.client_message_id,
                "eventId": format!("subagent:{}", state.subagent_id),
                "revision": state.revision,
                "metadataOnly": true,
                "ts": ts,
                "subagent": subagent,
            })
        };
        self.emit_ads(frame);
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
        let ts = now_unix_millis();

        // Nested subagent announcements emitted on a child session are routed directly.
        match update {
            SessionUpdate::SubagentUpdate(info) => {
                self.handle_native_subagent_update(info, ts);
                return true;
            }
            SessionUpdate::SubagentSpawned(info) => {
                self.handle_v1_subagent_spawned(info, ts);
                return true;
            }
            SessionUpdate::SubagentStateUpdate(info) => {
                self.handle_v1_subagent_state_update(info, ts);
                return true;
            }
            _ => {}
        }

        let subagent_key = if let Some(mapped) = self.upstream_child_sessions.get(upstream_id) {
            let mapped = mapped.clone();
            let Some(state) = self.subagents.get(&mapped) else {
                return false;
            };
            let allows_reopen = state.native_acp_protocol
                && (!state.pending_session_message_chunks.is_empty()
                    || matches!(
                        update,
                        SessionUpdate::SessionMessage(_)
                            | SessionUpdate::SessionMessageChunk(_)
                            | SessionUpdate::StateUpdate(_)
                            | SessionUpdate::SessionInfoUpdate(_)
                            | SessionUpdate::ConfigOptionUpdate { .. }
                    ));
            if state.terminal_emitted && !allows_reopen {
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

        // Handle session-level metadata & state updates that may arrive on child sessions.
        match update {
            SessionUpdate::SessionMessage(info) => {
                // Guard outbound direction: if this message was sent FROM this child or addressed
                // TO another session (e.g. parent), only route it if addressed to a nested child;
                // never ingest the child's own outgoing reply as an inbound `user` prompt.
                let recipient = info
                    .recipient_session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty());
                let sender = info
                    .sender_session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty());
                if let Some(rcpt) = recipient
                    && rcpt != upstream_id
                {
                    if let Some(target_key) = self.upstream_child_sessions.get(rcpt).cloned() {
                        return self.ingest_child_session_message(&target_key, info, ts);
                    }
                    return true;
                }
                if sender == Some(upstream_id) && recipient != Some(upstream_id) {
                    return true;
                }
                self.ingest_child_session_message(&subagent_key, info, ts)
            }
            SessionUpdate::SessionMessageChunk(SessionMessageChunkInfo {
                message_id,
                content,
                ..
            }) => {
                if let Some(text) = content.as_text().filter(|v| !v.is_empty())
                    && let Some(state) = self.subagents.get_mut(&subagent_key)
                {
                    state
                        .pending_session_message_chunks
                        .entry(message_id)
                        .or_default()
                        .push_str(text);
                    return true;
                }
                false
            }
            SessionUpdate::SessionInfoUpdate(SessionInfoUpdateInfo { title, .. }) => {
                let changed = if let Some(new_title) =
                    title.as_deref().map(str::trim).filter(|v| !v.is_empty())
                    && let Some(state) = self.subagents.get_mut(&subagent_key)
                    && state.title != new_title
                {
                    state.title = new_title.to_string();
                    true
                } else {
                    false
                };
                if changed {
                    self.emit_parent_metadata_frame(&subagent_key, ts);
                }
                changed
            }
            SessionUpdate::StateUpdate(state_update) => {
                self.flush_pending_session_message_chunks(&subagent_key, ts);
                self.apply_native_subagent_state(&subagent_key, &state_update, ts);
                true
            }
            SessionUpdate::ConfigOptionUpdate { config_options } => {
                if config_options.is_empty() {
                    return false;
                }
                let cfg = ConfigOptionsState::from_vec(config_options);
                let next_model = cfg
                    .resolve_model()
                    .map(|opt| opt.current_value.trim().to_string())
                    .filter(|v| !v.is_empty());
                let next_effort = cfg
                    .resolve_thought_level()
                    .map(|opt| opt.current_value.trim().to_string())
                    .filter(|v| !v.is_empty());
                let changed = if let Some(state) = self.subagents.get_mut(&subagent_key) {
                    let mut dirty = false;
                    if let Some(m) = next_model
                        && state.model.as_deref() != Some(m.as_str())
                    {
                        state.model = Some(m);
                        dirty = true;
                    }
                    if let Some(e) = next_effort
                        && state.reasoning_effort.as_deref() != Some(e.as_str())
                    {
                        state.reasoning_effort = Some(e);
                        dirty = true;
                    }
                    dirty
                } else {
                    false
                };
                if changed {
                    self.emit_parent_metadata_frame(&subagent_key, ts);
                }
                changed
            }
            other => {
                self.flush_pending_session_message_chunks(&subagent_key, ts);
                let mut envelopes: Vec<(String, String, Value, Option<Value>)> = Vec::new();
                let mut promoted_parent_frame: Option<Value> = None;
                let mut steps_updated = false;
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

                    match other {
                        SessionUpdate::AgentMessageChunk { content } => {
                            if let Some(text) = content.as_text().filter(|value| !value.is_empty())
                            {
                                flush_bridged_thought(state, &child_cmid, ts, &mut envelopes);
                                if !state.bridged_in_assistant {
                                    state.bridged_phase_index += 1;
                                    state.bridged_in_assistant = true;
                                }
                                let item_id =
                                    format!("{child_cmid}-assistant-{}", state.bridged_phase_index);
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
                            if let Some(text) = content.as_text().filter(|value| !value.is_empty())
                            {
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
                            let normalized_status = normalize_acp_step_status(status);
                            let title = merged
                                .title
                                .as_deref()
                                .filter(|v| !v.trim().is_empty())
                                .or(merged.kind.as_deref())
                                .unwrap_or("tool");
                            let kind = merged.kind.as_deref().unwrap_or("tool");
                            let output = extract_subagent_output(&merged);
                            let exit_code = extract_tool_exit_code(&merged);
                            let detail = merged
                                .extra
                                .get(TOOL_EXTRA_DETAIL)
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|v| !v.is_empty());
                            let mut command = Map::new();
                            command.insert("id".to_string(), json!(merged.tool_call_id));
                            command.insert("identity".to_string(), json!(merged.tool_call_id));
                            command.insert("command".to_string(), json!(title));
                            command.insert("title".to_string(), json!(title));
                            command.insert("kind".to_string(), json!(kind));
                            command.insert("status".to_string(), json!(normalized_status));
                            if let Some(detail) = detail {
                                command.insert("detail".to_string(), json!(detail));
                            }
                            if let Some(code) = exit_code {
                                command.insert("exit_code".to_string(), json!(code));
                            }
                            if let Some(output) = output.as_deref() {
                                command.insert("output".to_string(), json!(output));
                            }
                            let command_value =
                                crate::agy_transcript::bound_command_json_for_history(
                                    Value::Object(command),
                                );
                            let is_done = normalized_status != "in_progress";
                            let sig = hash_step_signature(
                                normalized_status,
                                output.as_deref().unwrap_or(""),
                            );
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
                                sid.clone(),
                                csid.clone(),
                                json!({
                                    "type": "command",
                                    "clientMessageId": child_cmid,
                                    "eventId": format!(
                                        "command:{}:{}:{}",
                                        state.subagent_id, merged.tool_call_id, normalized_status
                                    ),
                                    "ts": ts,
                                    "command": command_value,
                                }),
                                persist_history,
                            ));

                            // Mirror compact step summary onto parent card for live step preview.
                            let step_card_status = if normalized_status == "in_progress" {
                                "running"
                            } else {
                                normalized_status
                            };
                            upsert_card_step(
                                state,
                                &merged.tool_call_id,
                                kind,
                                title,
                                step_card_status,
                                exit_code,
                            );
                            steps_updated = true;

                            // Extract diff content blocks into standalone child `patch` cards.
                            if let Some(raw_patch) = extract_diff_patch_from_tool_call(&merged) {
                                let patch_value =
                                    crate::agy_transcript::bound_patch_json_for_history(raw_patch);
                                let diff_str = patch_value
                                    .get("diff")
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                let patch_hash =
                                    hash_step_signature(&merged.tool_call_id, diff_str);
                                let prev = state
                                    .emitted_patch_hashes
                                    .get(&merged.tool_call_id)
                                    .copied();
                                let hash_changed = prev.is_none_or(|(h, _)| h != patch_hash);
                                let needs_persist =
                                    is_done && prev.is_none_or(|(_, persisted)| !persisted);
                                if hash_changed || needs_persist {
                                    let now_persisted =
                                        is_done || prev.is_some_and(|(_, p)| p && !hash_changed);
                                    state.emitted_patch_hashes.insert(
                                        merged.tool_call_id.clone(),
                                        (patch_hash, now_persisted),
                                    );
                                    let persist_patch = needs_persist.then(|| {
                                        json!({
                                            "role": "status",
                                            "text": patch_value.to_string(),
                                            "ts": ts,
                                            "kind": "file_change",
                                        })
                                    });
                                    envelopes.push((
                                        sid,
                                        csid,
                                        json!({
                                            "type": "patch",
                                            "clientMessageId": child_cmid,
                                            "eventId": format!(
                                                "patch:{}:{}",
                                                state.subagent_id, merged.tool_call_id
                                            ),
                                            "ts": ts,
                                            "patch": patch_value,
                                        }),
                                        persist_patch,
                                    ));
                                }
                            }
                        }
                        SessionUpdate::Plan { entries } if !entries.is_empty() => {
                            envelopes.push((
                                sid,
                                csid,
                                json!({
                                    "type": "plan",
                                    "clientMessageId": child_cmid,
                                    "entries": entries,
                                    "ts": ts,
                                }),
                                None,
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
                    let promoted = state.transcript_mode == SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT;
                    if promoted {
                        state.transcript_mode = SUBAGENT_TRANSCRIPT_ACP_BRIDGED;
                    }
                    if promoted || steps_updated {
                        state.revision += 1;
                        let subagent = build_parent_subagent_payload(
                            self.runtime_id.as_deref(),
                            self.parent_session_id.as_deref(),
                            &self.transcript_data_dirs,
                            state,
                            "running",
                            None,
                            None,
                            None,
                            None,
                        );
                        promoted_parent_frame = Some(json!({
                            "type": "subagent",
                            "clientMessageId": self.client_message_id,
                            "eventId": format!("subagent:{}", state.subagent_id),
                            "revision": state.revision,
                            "metadataOnly": true,
                            "ts": ts,
                            "subagent": subagent,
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
        }
    }

    fn merge_tool_call(&mut self, incoming: ToolCallInfo) -> ToolCallInfo {
        merge_tool_call_into(&mut self.tool_calls, incoming)
    }

    fn emit_tool_call_frame(&mut self, tool_call: &ToolCallInfo, ts: i64) {
        if self.subagents.contains_key(&tool_call.tool_call_id) || is_subagent_tool_call(tool_call)
        {
            self.emit_subagent_frame(tool_call, ts);
            return;
        }
        if is_suppressed_primary_tool_call(tool_call) {
            return;
        }
        let command_label = tool_call
            .title
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .or(tool_call.kind.as_deref())
            .unwrap_or("tool");
        let status = tool_call.status.as_deref().unwrap_or("in_progress");
        let sanitized_label =
            ads_contract::text_sanitize::strip_inline_image_data_urls(command_label);
        let mut command = Map::new();
        command.insert("id".to_string(), json!(tool_call.tool_call_id));
        command.insert("command".to_string(), json!(sanitized_label.as_ref()));
        command.insert("status".to_string(), json!(status));
        if let Some(kind) = tool_call.kind.as_ref() {
            command.insert("kind".to_string(), json!(kind));
        }
        if !tool_call.locations.is_empty() {
            command.insert("locations".to_string(), json!(tool_call.locations));
        }
        if let Some(raw_input) = tool_call.raw_input.as_ref() {
            command.insert(
                "rawInput".to_string(),
                ads_contract::text_sanitize::strip_inline_image_data_urls_in_json(
                    raw_input.clone(),
                ),
            );
        }
        if let Some(raw_output) = tool_call.raw_output.as_ref() {
            command.insert(
                "rawOutput".to_string(),
                ads_contract::text_sanitize::strip_inline_image_data_urls_in_json(
                    raw_output.clone(),
                ),
            );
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
            let sanitized_content: Vec<Value> = tool_call
                .content
                .iter()
                .cloned()
                .map(ads_contract::text_sanitize::strip_inline_image_data_urls_in_json)
                .collect();
            command.insert("content".to_string(), Value::Array(sanitized_content));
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
        let (discovered_upstream_child, discovered_transcript_path) =
            extract_agy_spawn_metadata(tool_call, self.parent_session_id.as_deref());

        let input_obj = tool_call.raw_input.as_ref().and_then(Value::as_object);
        let explicit_type = input_obj.and_then(|obj| {
            first_non_empty_str(
                obj,
                &["subagent_type", "typeName", "TypeName", "agent_type"],
            )
        });
        let explicit_role = input_obj.and_then(|obj| first_non_empty_str(obj, &["role", "Role"]));
        let explicit_title =
            input_obj.and_then(|obj| first_non_empty_str(obj, &["title", "description"]));

        let (role, title) = match (explicit_type, explicit_role, explicit_title) {
            (Some(kind), Some(role_title), None) => (kind.to_string(), role_title.to_string()),
            (kind, role_val, Some(t)) => (
                role_val.or(kind).unwrap_or("subagent").to_string(),
                t.to_string(),
            ),
            (kind, Some(role_val), None) => {
                if role_val.contains(char::is_whitespace) {
                    (kind.unwrap_or("subagent").to_string(), role_val.to_string())
                } else {
                    let fallback_title = tool_call
                        .title
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .unwrap_or(role_val);
                    (role_val.to_string(), fallback_title.to_string())
                }
            }
            (kind, None, None) => {
                let fallback_title = tool_call
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .unwrap_or("Subagent");
                (
                    kind.unwrap_or("subagent").to_string(),
                    fallback_title.to_string(),
                )
            }
        };

        let prompt = input_obj
            .and_then(|obj| first_non_empty_str(obj, &["prompt", "Prompt", "task", "instruction"]))
            .map(str::to_string);
        let read_only = input_obj
            .and_then(|obj| obj.get("read_only").or_else(|| obj.get("readOnly")))
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || role.eq_ignore_ascii_case("research")
            || role.eq_ignore_ascii_case("explorer");
        let model = input_obj
            .and_then(|obj| first_non_empty_str(obj, &["model", "Model"]))
            .filter(|m| !m.eq_ignore_ascii_case("inherit"))
            .map(str::to_string);

        let raw_output_text = extract_subagent_output(tool_call);
        let existing_background_async = self
            .subagents
            .get(&tool_call.tool_call_id)
            .is_some_and(|s| s.background_async);
        let background_async = existing_background_async
            || is_agy_async_invoke_subagent(
                self.runtime_id.as_deref(),
                tool_call,
                raw_output_text.as_deref(),
                discovered_transcript_path.as_deref(),
            );

        let raw_status = normalize_acp_subagent_status(tool_call.status.as_deref());
        // AGY `invoke_subagent` returns ToolCallUpdate(status="completed") in ~2-3s as soon as
        // the background child conversation is spawned; keep the subagent `running` so the live
        // transcript synchronizer streams its full execution and settles its real status/duration.
        let status = if background_async && raw_status == "completed" {
            "running"
        } else {
            raw_status
        };
        let is_terminal = status != "running";

        let raw_contains_agy_spawn_path = raw_output_text.as_deref().is_some_and(|t| {
            t.contains("logAbsoluteUri") || t.contains("Created the following subagent:")
        });
        let output =
            if background_async && (raw_status == "completed" || raw_contains_agy_spawn_path) {
                None
            } else {
                raw_output_text
            };
        let summary =
            if background_async && (raw_status == "completed" || raw_contains_agy_spawn_path) {
                None
            } else {
                tool_call
                    .raw_output
                    .as_ref()
                    .and_then(Value::as_object)
                    .and_then(|obj| first_non_empty_str(obj, &["summary"]))
                    .map(str::to_string)
                    .or_else(|| output.as_deref().and_then(build_subagent_card_summary))
            };
        let steps = extract_subagent_steps(tool_call);
        let explicit_step_count = extract_subagent_step_count(tool_call);

        let is_new_entry = !self.subagents.contains_key(&tool_call.tool_call_id);
        let mut mark_ambiguous = false;
        if is_new_entry && discovered_upstream_child.is_none() && !is_terminal {
            let has_other_unbound_running = self
                .subagents
                .values()
                .any(|other| !other.terminal_emitted && other.upstream_child_session_id.is_none());
            if has_other_unbound_running {
                mark_ambiguous = true;
                for other in self.subagents.values_mut() {
                    if !other.terminal_emitted && other.upstream_child_session_id.is_none() {
                        other.ambiguous_concurrent = true;
                    }
                }
            }
        }

        let (
            started_at,
            revision,
            should_bind_upstream,
            became_terminal,
            child_envelopes,
            subagent_payload,
        ) = {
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
                    reasoning_effort: None,
                    steps: Vec::new(),
                    step_count: 0,
                    seen_step_ids: HashSet::new(),
                    started_at: ts,
                    revision: 0,
                    transcript_mode: if background_async && discovered_transcript_path.is_some() {
                        SUBAGENT_TRANSCRIPT_ACP_BRIDGED
                    } else {
                        SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT
                    },
                    prompt_emitted: false,
                    prompt_is_fallback: false,
                    terminal_emitted: false,
                    ambiguous_concurrent: mark_ambiguous,
                    background_async,
                    native_acp_protocol: false,
                    emitted_step_states: HashMap::new(),
                    emitted_patch_hashes: HashMap::new(),
                    seen_user_message_ids: HashSet::new(),
                    user_turn_seq: 0,
                    last_user_message: None,
                    pending_session_message_chunks: HashMap::new(),
                    terminal_status: None,
                    terminal_completed_at: None,
                    terminal_elapsed_ms: None,
                    terminal_summary: None,
                    terminal_output: None,
                    upstream_child_session_id: discovered_upstream_child.clone(),
                    transcript_path: discovered_transcript_path.clone(),
                    bridged_phase_index: 0,
                    bridged_in_assistant: false,
                    bridged_assistant_text: String::new(),
                    bridged_last_completed_assistant_text: String::new(),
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
            state.background_async = state.background_async || background_async;
            if model.is_some() {
                state.model = model.clone();
            }
            if !steps.is_empty() || explicit_step_count > 0 {
                merge_snapshot_card_steps(state, &steps, explicit_step_count);
            }
            if state.transcript_path.is_none() && discovered_transcript_path.is_some() {
                state.transcript_path = discovered_transcript_path.clone();
                if state.transcript_mode == SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT {
                    state.transcript_mode = SUBAGENT_TRANSCRIPT_ACP_BRIDGED;
                }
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
                        model: state.model.clone(),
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
                state.last_user_message = Some(prompt_text.to_string());
            } else if state.prompt_is_fallback
                && let Some(actual_prompt) = real_prompt
                && actual_prompt != state.title
            {
                let history_kind = build_client_message_history_kind(
                    &child_cmid,
                    Some(&PromptExecutionMetadata {
                        model: state.model.clone(),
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
                        "replaceUserPrompt": true,
                        "clientMessageId": child_cmid,
                    })),
                ));
                state.prompt_is_fallback = false;
                state.last_user_message = Some(actual_prompt.to_string());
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
                state.emitted_step_states.insert(step_id.clone(), signature);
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
                let command_value =
                    crate::agy_transcript::bound_command_json_for_history(Value::Object(command));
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
            let mut completed_at_opt = None;
            let mut elapsed_ms_opt = None;
            if is_terminal && !state.terminal_emitted {
                let completed_at = ts.max(started_at);
                let elapsed_ms = completed_at.saturating_sub(started_at);
                completed_at_opt = Some(completed_at);
                elapsed_ms_opt = Some(elapsed_ms);
                flush_bridged_thought(state, &child_cmid, completed_at, &mut envelopes);
                let flushed_item_id =
                    flush_bridged_assistant(state, &child_cmid, completed_at, &mut envelopes);
                let bridged_text = state
                    .bridged_last_completed_assistant_text
                    .trim()
                    .to_string();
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
                            "effectiveModel": state.model,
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
                state.terminal_status = Some(status);
                state.terminal_completed_at = completed_at_opt;
                state.terminal_elapsed_ms = elapsed_ms_opt;
                state.terminal_summary = summary.clone();
                state.terminal_output = output.clone();
                state.bridged_tool_calls.clear();
                state.emitted_step_states.clear();
                became_terminal = true;
            }

            let subagent_payload = build_parent_subagent_payload(
                self.runtime_id.as_deref(),
                self.parent_session_id.as_deref(),
                &self.transcript_data_dirs,
                state,
                status,
                completed_at_opt,
                elapsed_ms_opt,
                summary.as_deref(),
                output.as_deref(),
            );

            (
                started_at,
                revision,
                should_bind_upstream,
                became_terminal,
                envelopes,
                subagent_payload,
            )
        };

        let _ = started_at;
        if should_bind_upstream && let Some(upstream_id) = discovered_upstream_child.as_ref() {
            self.upstream_child_sessions
                .insert(upstream_id.clone(), tool_call.tool_call_id.clone());
        }
        if became_terminal {
            self.upstream_child_sessions
                .retain(|_, mapped| mapped != &tool_call.tool_call_id);
        }

        let is_metadata_only = !is_new_entry && background_async && !is_terminal;
        let mut parent_frame = json!({
            "type": "subagent",
            "clientMessageId": self.client_message_id,
            "eventId": format!("subagent:{}", tool_call.tool_call_id),
            "revision": revision,
            "ts": ts,
            "subagent": subagent_payload,
        });
        if is_metadata_only && let Some(obj) = parent_frame.as_object_mut() {
            obj.insert("metadataOnly".to_string(), json!(true));
        }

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
    state.bridged_last_completed_assistant_text = text.clone();
    let item_id = format!(
        "{child_cmid}-assistant-{}",
        state.bridged_phase_index.max(1)
    );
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

#[allow(clippy::too_many_arguments)]
fn build_parent_subagent_payload(
    runtime_id: Option<&str>,
    parent_session_id: Option<&str>,
    transcript_data_dirs: &[String],
    state: &SubagentTrackState,
    status: &str,
    completed_at: Option<i64>,
    elapsed_ms: Option<i64>,
    summary: Option<&str>,
    output: Option<&str>,
) -> Value {
    let mut subagent = Map::new();
    subagent.insert("id".to_string(), json!(state.subagent_id));
    subagent.insert("childSessionId".to_string(), json!(state.child_session_id));
    subagent.insert("role".to_string(), json!(state.role));
    subagent.insert("title".to_string(), json!(state.title));
    subagent.insert("status".to_string(), json!(status));
    subagent.insert("readOnly".to_string(), json!(state.read_only));
    subagent.insert("transcriptMode".to_string(), json!(state.transcript_mode));
    if let Some(rt) = runtime_id.map(str::trim).filter(|v| !v.is_empty()) {
        subagent.insert("runtimeId".to_string(), json!(rt));
    }
    if let Some(prompt) = state.prompt.as_ref().filter(|v| !v.trim().is_empty()) {
        subagent.insert("prompt".to_string(), json!(prompt));
    }
    subagent.insert("startedAt".to_string(), json!(state.started_at));
    if let Some(done_at) = completed_at {
        subagent.insert("completedAt".to_string(), json!(done_at));
    }
    if let Some(elapsed) = elapsed_ms {
        subagent.insert("elapsedMs".to_string(), json!(elapsed));
    }
    if let Some(model) = state.model.as_ref().filter(|v| !v.trim().is_empty()) {
        subagent.insert("modelId".to_string(), json!(model));
    }
    if let Some(effort) = state
        .reasoning_effort
        .as_ref()
        .filter(|v| !v.trim().is_empty())
    {
        subagent.insert("reasoningEffort".to_string(), json!(effort));
    }
    if let Some(s) = summary.map(str::trim).filter(|v| !v.is_empty()) {
        subagent.insert("summary".to_string(), json!(s));
    }
    if let Some(o) = output.map(str::trim).filter(|v| !v.is_empty()) {
        // Parent cards only render a concise preview while the full output lives in child
        // history; bounding card `output` keeps parent card JSON well below HistoryStore's 64 KiB cap.
        let bounded_output: String = o.chars().take(4_000).collect();
        subagent.insert("output".to_string(), json!(bounded_output));
    }
    let effective_step_count = state.step_count.max(state.steps.len());
    subagent.insert("stepCount".to_string(), json!(effective_step_count));
    subagent.insert("steps".to_string(), json!(state.steps));

    // Internal linkage metadata consumed by `ads-http` persistence & background transcript sync
    // (local paths / internal dirs are stripped by `ads-http` before WS broadcast).
    if let Some(upstream_id) = state
        .upstream_child_session_id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        subagent.insert("upstreamSessionId".to_string(), json!(upstream_id));
    }
    if let Some(path) = state
        .transcript_path
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        subagent.insert("transcriptPath".to_string(), json!(path));
    }
    if state.background_async {
        subagent.insert("backgroundAsync".to_string(), json!(true));
    }
    if let Some(parent_id) = parent_session_id.map(str::trim).filter(|v| !v.is_empty()) {
        subagent.insert("parentUpstreamSessionId".to_string(), json!(parent_id));
    }
    if !transcript_data_dirs.is_empty() {
        subagent.insert("agyDataDirs".to_string(), json!(transcript_data_dirs));
    }
    Value::Object(subagent)
}

/// Extracts a concise 2-3 line plain-text conclusion/verdict preview suitable for
/// rendering on parent `SubagentCard` previews without markdown clutter.
pub fn build_subagent_card_summary(text: &str) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty()
            || trimmed
                .chars()
                .all(|ch| matches!(ch, '-' | '=' | '*' | '_' | '`'))
            || trimmed.starts_with("```")
        {
            continue;
        }
        let cleaned = trimmed
            .trim_start_matches('#')
            .trim_start_matches(['-', '*', '•'])
            .trim()
            .replace("**", "")
            .replace("__", "");
        let cleaned = cleaned.trim();
        if cleaned.is_empty() {
            continue;
        }
        lines.push(truncate_bridge_chars(cleaned, 140));
        if lines.len() >= 3 {
            break;
        }
    }
    if lines.is_empty() {
        return None;
    }
    Some(truncate_bridge_chars(&lines.join("\n"), 320))
}

fn content_blocks_to_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(ContentBlock::as_text)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn extract_state_error_message(error: Option<&Value>) -> Option<String> {
    let value = error?;
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Object(obj) => {
            first_non_empty_str(obj, &["message", "error", "detail", "reason"]).map(str::to_string)
        }
        _ => None,
    }
}

fn merge_snapshot_card_steps(
    state: &mut SubagentTrackState,
    steps: &[Value],
    explicit_step_count: usize,
) {
    for step in steps {
        if let Some(step_id) = step
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            if state.seen_step_ids.insert(step_id.to_string()) {
                state.step_count += 1;
            }
        }
    }
    state.step_count = state
        .step_count
        .max(state.seen_step_ids.len())
        .max(steps.len())
        .max(explicit_step_count);
    if !steps.is_empty() {
        let skip = steps.len().saturating_sub(MAX_ACP_SUBAGENT_CARD_STEPS);
        state.steps = steps[skip..].to_vec();
    }
}

fn upsert_card_step(
    state: &mut SubagentTrackState,
    step_id: &str,
    kind: &str,
    title: &str,
    status: &str,
    exit_code: Option<i64>,
) {
    if !step_id.is_empty() && state.seen_step_ids.insert(step_id.to_string()) {
        state.step_count += 1;
    }
    let mut entry = Map::new();
    entry.insert("id".to_string(), json!(step_id));
    entry.insert("kind".to_string(), json!(kind));
    entry.insert(
        "title".to_string(),
        json!(truncate_bridge_chars(title, 160)),
    );
    entry.insert("status".to_string(), json!(status));
    if let Some(code) = exit_code {
        entry.insert("exitCode".to_string(), json!(code));
    }
    let val = Value::Object(entry);
    if let Some(existing) = state
        .steps
        .iter_mut()
        .find(|item| item.get("id").and_then(Value::as_str) == Some(step_id))
    {
        *existing = val;
        state.step_count = state.step_count.max(state.steps.len());
        return;
    }
    state.steps.push(val);
    if state.steps.len() > MAX_ACP_SUBAGENT_CARD_STEPS {
        let excess = state.steps.len() - MAX_ACP_SUBAGENT_CARD_STEPS;
        state.steps.drain(0..excess);
    }
    state.step_count = state.step_count.max(state.steps.len());
}

fn extract_diff_patch_from_tool_call(tool_call: &ToolCallInfo) -> Option<Value> {
    let mut files: Vec<Value> = Vec::new();
    let mut diffs: Vec<String> = Vec::new();
    for block in &tool_call.content {
        let Some(obj) = block.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("diff") {
            continue;
        }
        let path = obj
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or("file");
        let kind = obj
            .get("_meta")
            .and_then(|m| m.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("update");
        let explicit_git_patch = obj
            .get("patch")
            .and_then(|p| p.get("text").or(Some(p)))
            .and_then(Value::as_str)
            .or_else(|| {
                obj.get("_meta")
                    .and_then(|m| m.get("diff_git_patch"))
                    .and_then(|p| p.get("text").or(Some(p)))
                    .and_then(Value::as_str)
            })
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string);

        let section = if let Some(patch_text) = explicit_git_patch {
            patch_text
        } else {
            let old_text = obj.get("oldText").and_then(Value::as_str).unwrap_or("");
            let new_text = obj.get("newText").and_then(Value::as_str).unwrap_or("");
            build_unified_diff_section(path, old_text, new_text)
        };
        if !section.trim().is_empty() {
            diffs.push(section);
        }
        if !files
            .iter()
            .any(|f| f.get("path").and_then(Value::as_str) == Some(path))
        {
            files.push(json!({ "path": path, "kind": kind }));
        }
    }
    if files.is_empty() && diffs.is_empty() {
        return None;
    }
    let full_diff = diffs.join("\n");
    let truncated = full_diff.chars().count() > MAX_ACP_SUBAGENT_PATCH_DIFF_CHARS;
    let bounded_diff = truncate_bridge_chars(&full_diff, MAX_ACP_SUBAGENT_PATCH_DIFF_CHARS);
    Some(json!({
        "files": files,
        "diff": bounded_diff,
        "truncated": truncated,
    }))
}

pub fn build_unified_diff_section(path: &str, old_text: &str, new_text: &str) -> String {
    if old_text == new_text {
        return String::new();
    }
    let old_lines: Vec<&str> = if old_text.is_empty() {
        Vec::new()
    } else {
        old_text.lines().collect()
    };
    let new_lines: Vec<&str> = if new_text.is_empty() {
        Vec::new()
    } else {
        new_text.lines().collect()
    };
    let mut out = format!(
        "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1,{} +1,{} @@\n",
        old_lines.len(),
        new_lines.len()
    );
    for line in old_lines {
        out.push('-');
        out.push_str(line);
        out.push('\n');
    }
    for line in new_lines {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn is_agy_async_invoke_subagent(
    runtime_id: Option<&str>,
    tool_call: &ToolCallInfo,
    raw_output_text: Option<&str>,
    discovered_transcript_path: Option<&str>,
) -> bool {
    if let Some(text) = raw_output_text
        && (text.contains("Created the following subagent:")
            || text.contains("The subagent will send you a message when it has completed"))
    {
        return true;
    }
    if discovered_transcript_path.is_some_and(|p| p.contains(".system_generated/logs/transcript")) {
        return true;
    }
    if !crate::agy_transcript::is_agy_runtime_id(runtime_id) {
        return false;
    }
    tool_call
        .title
        .as_deref()
        .is_some_and(|t| t.to_ascii_lowercase().contains("invoke_subagent"))
        || tool_call
            .kind
            .as_deref()
            .is_some_and(|k| k.eq_ignore_ascii_case("invoke_subagent"))
        || tool_call
            .extra
            .get("toolName")
            .or_else(|| tool_call.extra.get("name"))
            .and_then(Value::as_str)
            .is_some_and(|n| n.eq_ignore_ascii_case("invoke_subagent"))
        || tool_call
            .raw_input
            .as_ref()
            .and_then(Value::as_object)
            .is_some_and(|obj| {
                first_non_empty_str(obj, &["TypeName", "typeName"]).is_some()
                    && first_non_empty_str(obj, &["Prompt", "prompt"]).is_some()
            })
}

pub fn file_uri_to_path_string(uri_or_path: &str) -> Option<String> {
    let trimmed = uri_or_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("file://") {
        url::Url::parse(trimmed)
            .ok()
            .and_then(|u| u.to_file_path().ok())
            .map(|p| p.to_string_lossy().to_string())
    } else {
        Some(trimmed.to_string())
    }
}

pub fn parse_agy_spawn_json_from_text(text: &str) -> (Option<String>, Option<String>) {
    let Some(start) = text.find('{') else {
        return (None, None);
    };
    let Some(end) = text.rfind('}') else {
        return (None, None);
    };
    if end <= start {
        return (None, None);
    }
    let slice = &text[start..=end];
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(slice) else {
        return (None, None);
    };
    let conv_id =
        first_non_empty_str(&obj, &["conversationId", "conversation_id"]).map(str::to_string);
    let transcript_path = first_non_empty_str(
        &obj,
        &["logAbsoluteUri", "transcriptPath", "transcript_path"],
    )
    .and_then(file_uri_to_path_string);
    (conv_id, transcript_path)
}

fn extract_agy_spawn_metadata(
    tool_call: &ToolCallInfo,
    parent_session_id: Option<&str>,
) -> (Option<String>, Option<String>) {
    let mut upstream_id = extract_upstream_child_session_id(tool_call, parent_session_id);
    let mut transcript_path = tool_call
        .raw_output
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|obj| {
            first_non_empty_str(
                obj,
                &["logAbsoluteUri", "transcriptPath", "transcript_path"],
            )
        })
        .or_else(|| {
            first_non_empty_str(
                &tool_call.extra,
                &["logAbsoluteUri", "transcriptPath", "transcript_path"],
            )
        })
        .and_then(file_uri_to_path_string);

    if upstream_id.is_none() || transcript_path.is_none() {
        if let Some(text) = extract_subagent_output(tool_call) {
            let (parsed_id, parsed_path) = parse_agy_spawn_json_from_text(&text);
            if upstream_id.is_none() {
                upstream_id = parsed_id
                    .filter(|id| parent_session_id.is_none_or(|parent| parent != id.as_str()));
            }
            if transcript_path.is_none() {
                transcript_path = parsed_path;
            }
        }
    }
    (upstream_id, transcript_path)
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

fn is_suppressed_primary_tool_call(tool_call: &ToolCallInfo) -> bool {
    !is_subagent_tool_call(tool_call)
        && tool_call
            .extra
            .get(TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD)
            .and_then(Value::as_bool)
            == Some(true)
}

pub(crate) fn is_subagent_tool_call(tool_call: &ToolCallInfo) -> bool {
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
            &[
                "role",
                "Role",
                "subagent_type",
                "typeName",
                "TypeName",
                "agent_type",
            ],
        )
        .is_some();
        if has_prompt && has_agent_role {
            return true;
        }
    }
    false
}

fn normalize_acp_subagent_status(raw: Option<&str>) -> &'static str {
    match raw
        .map(str::trim)
        .unwrap_or("in_progress")
        .to_ascii_lowercase()
        .as_str()
    {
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
        let joined = parts.join("\n\n");
        let stripped = ads_contract::text_sanitize::strip_inline_image_data_urls(&joined);
        return Some(truncate_bridge_chars(
            stripped.as_ref(),
            MAX_ACP_SUBAGENT_OUTPUT_CHARS,
        ));
    }
    match tool_call.raw_output.as_ref()? {
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| {
                let stripped = ads_contract::text_sanitize::strip_inline_image_data_urls(trimmed);
                truncate_bridge_chars(stripped.as_ref(), MAX_ACP_SUBAGENT_OUTPUT_CHARS)
            })
        }
        Value::Object(obj) => first_non_empty_str(
            obj,
            &[
                "output", "result", "text", "content", "summary", "error", "message",
            ],
        )
        .map(|text| {
            let stripped = ads_contract::text_sanitize::strip_inline_image_data_urls(text);
            truncate_bridge_chars(stripped.as_ref(), MAX_ACP_SUBAGENT_OUTPUT_CHARS)
        }),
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

fn extract_subagent_step_count(tool_call: &ToolCallInfo) -> usize {
    tool_call
        .raw_output
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|obj| obj.get("stepCount").or_else(|| obj.get("step_count")))
        .or_else(|| {
            tool_call
                .extra
                .get("stepCount")
                .or_else(|| tool_call.extra.get("step_count"))
        })
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(0)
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
        let subagent_frames: Vec<&Value> =
            frames.iter().filter(|f| f["type"] == "subagent").collect();
        let child_frames: Vec<&Value> = frames
            .iter()
            .filter(|f| f["type"] == "subagent_child_event")
            .collect();
        let command_frames: Vec<&Value> =
            frames.iter().filter(|f| f["type"] == "command").collect();

        assert_eq!(subagent_frames.len(), 2);
        assert_eq!(command_frames.len(), 1);
        let expected_child_session_id = subagent_chat_session_id("msg-1", "sub-1");
        assert_eq!(subagent_frames[0]["eventId"], "subagent:sub-1");
        assert_eq!(subagent_frames[0]["revision"], 1);
        assert_eq!(subagent_frames[0]["subagent"]["status"], "running");
        assert_eq!(subagent_frames[0]["subagent"]["role"], "research");
        assert_eq!(
            subagent_frames[0]["subagent"]["title"],
            "Inspect auth middleware"
        );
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
        assert!(
            child_frames
                .iter()
                .all(|f| f["childSessionId"] == expected_child_session_id)
        );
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

    #[test]
    fn bridges_codex_native_subagent_updates_messages_config_diffs_and_completion() {
        let emitted = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&emitted);
        let ctx = PromptRunContext::new(Arc::new(move |payload: Value| {
            sink.lock().expect("emitted").push(payload);
        }));
        let mut bridge = AcpEventBridge::new("msg-codex", Some(ctx))
            .with_parent_session_id("root-sess")
            .with_runtime_id("codex");

        let child_upstream = "root-sess:subagent:thread-1";
        bridge.handle_update(SessionUpdate::SubagentUpdate(SubagentUpdateInfo {
            session_id: child_upstream.to_string(),
            title: Some("Auth Reviewer".to_string()),
            description: Some("explorer".to_string()),
            capabilities: Some(json!({})),
            state: None,
            cwd: Some("/tmp/repo".to_string()),
            extra: Map::new(),
        }));

        // Both parent outgoing and child incoming views of the same prompt must deduplicate.
        bridge.handle_update(SessionUpdate::SessionMessage(SessionMessageInfo {
            message_id: "call-1:to:thread-1".to_string(),
            sender_session_id: Some("root-sess".to_string()),
            recipient_session_id: Some(child_upstream.to_string()),
            sender_message_id: None,
            recipient_message_id: None,
            content: vec![ContentBlock::text("Audit auth boundary")],
            extra: Map::new(),
        }));
        assert!(bridge.handle_child_session_update(
            child_upstream,
            SessionUpdate::SessionMessage(SessionMessageInfo {
                message_id: "user-item-1".to_string(),
                sender_session_id: Some("root-sess".to_string()),
                recipient_session_id: Some(child_upstream.to_string()),
                sender_message_id: Some("call-1:to:thread-1".to_string()),
                recipient_message_id: None,
                content: vec![ContentBlock::text("Audit auth boundary")],
                extra: Map::new(),
            }),
        ));

        // Child model & reasoning effort config update.
        assert!(bridge.handle_child_session_update(
            child_upstream,
            SessionUpdate::ConfigOptionUpdate {
                config_options: vec![
                    ConfigOption {
                        id: "model".to_string(),
                        name: "Model".to_string(),
                        description: None,
                        category: Some("model".to_string()),
                        option_type: "select".to_string(),
                        current_value: "gpt-5.4".to_string(),
                        options: Vec::new(),
                        extra: Map::new(),
                    },
                    ConfigOption {
                        id: "reasoning_effort".to_string(),
                        name: "Reasoning".to_string(),
                        description: None,
                        category: Some("thought_level".to_string()),
                        option_type: "select".to_string(),
                        current_value: "high".to_string(),
                        options: Vec::new(),
                        extra: Map::new(),
                    },
                ],
            },
        ));

        // Child thought, tool call with diff patch, and assistant reply.
        assert!(bridge.handle_child_session_update(
            child_upstream,
            SessionUpdate::AgentThoughtChunk {
                content: ContentBlock::text("Inspecting cookies.rs"),
            },
        ));
        assert!(bridge.handle_child_session_update(
            child_upstream,
            SessionUpdate::ToolCallUpdate(ToolCallInfo {
                tool_call_id: "tc-patch".to_string(),
                title: Some("apply_patch".to_string()),
                kind: Some("edit".to_string()),
                status: Some("completed".to_string()),
                content: vec![json!({
                    "type": "diff",
                    "path": "src/auth.rs",
                    "oldText": "let ok = true;",
                    "newText": "let ok = verify();",
                    "_meta": { "kind": "update" }
                })],
                locations: Vec::new(),
                raw_input: None,
                raw_output: None,
                extra: Map::new(),
            }),
        ));
        assert!(bridge.handle_child_session_update(
            child_upstream,
            SessionUpdate::AgentMessageChunk {
                content: ContentBlock::text("## Verdict: PASS\nAll checks verified."),
            },
        ));

        // Completion via `subagent_update` idle(end_turn).
        bridge.handle_update(SessionUpdate::SubagentUpdate(SubagentUpdateInfo {
            session_id: child_upstream.to_string(),
            title: None,
            description: None,
            capabilities: None,
            state: Some(SubagentStateUpdate {
                state: "idle".to_string(),
                stop_reason: Some("end_turn".to_string()),
                error: None,
                usage: None,
                extra: Map::new(),
            }),
            cwd: None,
            extra: Map::new(),
        }));

        let frames = emitted.lock().expect("emitted").clone();
        let user_child_frames: Vec<&Value> = frames
            .iter()
            .filter(|f| f["type"] == "subagent_child_event" && f["event"]["type"] == "user")
            .collect();
        assert_eq!(
            user_child_frames.len(),
            1,
            "mirrored prompt must deduplicate"
        );
        assert_eq!(user_child_frames[0]["event"]["text"], "Audit auth boundary");

        let patch_frames: Vec<&Value> = frames
            .iter()
            .filter(|f| f["type"] == "subagent_child_event" && f["event"]["type"] == "patch")
            .collect();
        assert_eq!(patch_frames.len(), 1);
        assert_eq!(
            patch_frames[0]["event"]["patch"]["files"][0]["path"],
            "src/auth.rs"
        );

        let terminal_parent = frames
            .iter()
            .rfind(|f| f["type"] == "subagent")
            .expect("terminal subagent frame");
        assert_eq!(terminal_parent["subagent"]["status"], "completed");
        assert_eq!(terminal_parent["subagent"]["runtimeId"], "codex");
        assert_eq!(terminal_parent["subagent"]["modelId"], "gpt-5.4");
        assert_eq!(terminal_parent["subagent"]["reasoningEffort"], "high");
        assert_eq!(
            terminal_parent["subagent"]["transcriptMode"],
            SUBAGENT_TRANSCRIPT_ACP_BRIDGED
        );
        assert_eq!(terminal_parent["subagent"]["readOnly"], true);
        assert!(
            terminal_parent["subagent"]["summary"]
                .as_str()
                .is_some_and(|s| s.contains("Verdict: PASS"))
        );

        // 7. Outbound child->parent session_message must NOT be ingested as a user message
        //    or reopen the completed child!
        let before_outbound = emitted.lock().expect("emitted").len();
        assert!(bridge.handle_child_session_update(
            child_upstream,
            SessionUpdate::SessionMessage(SessionMessageInfo {
                message_id: "outbound-reply-1".to_string(),
                sender_session_id: Some(child_upstream.to_string()),
                recipient_session_id: Some("root-sess".to_string()),
                sender_message_id: None,
                recipient_message_id: None,
                content: vec![ContentBlock::Text {
                    text: "Child reply sent back to parent".to_string(),
                    annotations: None,
                }],
                extra: Map::new(),
            }),
        ));
        assert_eq!(
            emitted.lock().expect("emitted").len(),
            before_outbound,
            "outbound child->parent session_message must not be ingested as user prompt"
        );

        // 8. Chunked follow-up message + streaming in_progress diff -> completed diff persistence
        //    + failed state preserved across trailing ConfigOptionUpdate.
        assert!(bridge.handle_child_session_update(
            child_upstream,
            SessionUpdate::SessionMessageChunk(SessionMessageChunkInfo {
                message_id: "followup-2".to_string(),
                content: ContentBlock::Text {
                    text: "Please also check ".to_string(),
                    annotations: None,
                },
                extra: Map::new(),
            }),
        ));
        assert!(bridge.handle_child_session_update(
            child_upstream,
            SessionUpdate::SessionMessageChunk(SessionMessageChunkInfo {
                message_id: "followup-2".to_string(),
                content: ContentBlock::Text {
                    text: "diff persistence.".to_string(),
                    annotations: None,
                },
                extra: Map::new(),
            }),
        ));
        assert!(bridge.handle_child_session_update(
            child_upstream,
            SessionUpdate::ToolCall(ToolCallInfo {
                tool_call_id: "child-diff-stream".to_string(),
                title: Some("Patch auth".to_string()),
                kind: Some("edit".to_string()),
                status: Some("in_progress".to_string()),
                content: vec![json!({
                    "type": "diff",
                    "path": "src/ws.rs",
                    "oldText": "let x = 1;",
                    "newText": "let x = 2;"
                })],
                locations: Vec::new(),
                raw_input: None,
                raw_output: None,
                extra: Map::new(),
            }),
        ));
        assert!(bridge.handle_child_session_update(
            child_upstream,
            SessionUpdate::ToolCallUpdate(ToolCallInfo {
                tool_call_id: "child-diff-stream".to_string(),
                title: None,
                kind: None,
                status: Some("completed".to_string()),
                content: vec![json!({
                    "type": "diff",
                    "path": "src/ws.rs",
                    "oldText": "let x = 1;",
                    "newText": "let x = 2;"
                })],
                locations: Vec::new(),
                raw_input: None,
                raw_output: None,
                extra: Map::new(),
            }),
        ));
        assert!(bridge.handle_child_session_update(
            child_upstream,
            SessionUpdate::StateUpdate(SubagentStateUpdate {
                state: "failed".to_string(),
                stop_reason: Some("error".to_string()),
                error: Some(json!({ "message": "Tool loop error" })),
                usage: None,
                extra: Map::new(),
            }),
        ));
        assert!(bridge.handle_child_session_update(
            child_upstream,
            SessionUpdate::ConfigOptionUpdate {
                config_options: vec![ConfigOption {
                    id: "model".to_string(),
                    name: "Model".to_string(),
                    description: None,
                    category: Some("model".to_string()),
                    option_type: "select".to_string(),
                    current_value: "gpt-5.4-mini".to_string(),
                    options: Vec::new(),
                    extra: Map::new(),
                }],
            },
        ));

        let all_frames = emitted.lock().expect("emitted").clone();
        // Verify chunked follow-up was flushed with a distinct clientMessageId.
        let followup_users: Vec<&Value> = all_frames
            .iter()
            .filter(|f| {
                f["type"] == "subagent_child_event"
                    && f["event"]["type"] == "user"
                    && f["event"]["text"] == "Please also check diff persistence."
            })
            .collect();
        assert_eq!(followup_users.len(), 1);
        assert_ne!(
            followup_users[0]["event"]["clientMessageId"],
            user_child_frames[0]["event"]["clientMessageId"],
            "follow-up turn user message must carry a distinct clientMessageId"
        );
        // Verify streaming in_progress diff persisted once completed.
        assert!(
            all_frames.iter().any(|f| {
                f["type"] == "subagent_child_event"
                    && f["event"]["type"] == "patch"
                    && f["event"]["eventId"]
                        .as_str()
                        .is_some_and(|id| id.contains("child-diff-stream"))
                    && f["persistHistory"]["kind"] == "file_change"
            }),
            "in_progress diff must persist file_change history upon completion"
        );
        // Verify ConfigOptionUpdate after failed state did NOT overwrite status to completed.
        let latest_parent = all_frames
            .iter()
            .rfind(|f| f["type"] == "subagent")
            .expect("latest subagent frame");
        assert_eq!(latest_parent["subagent"]["status"], "failed");
        assert_eq!(latest_parent["subagent"]["modelId"], "gpt-5.4-mini");
    }

    #[test]
    fn keeps_agy_async_invoke_subagent_running_past_spawn_and_parent_turn_end() {
        let emitted = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&emitted);
        let ctx = PromptRunContext::new(Arc::new(move |payload: Value| {
            sink.lock().expect("emitted").push(payload);
        }));
        // Use isolated multi-account runtime ID `agy:work` to verify prefix matching!
        let mut bridge = AcpEventBridge::new("msg-agy", Some(ctx))
            .with_parent_session_id("parent-conv-1")
            .with_runtime_id("agy:work")
            .with_transcript_data_dirs(vec!["/tmp/agy-acp".to_string()]);

        bridge.handle_update(SessionUpdate::ToolCall(ToolCallInfo {
            tool_call_id: "call-agy-1".to_string(),
            title: Some("Run invoke_subagent".to_string()),
            kind: Some("other".to_string()),
            status: Some("in_progress".to_string()),
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: Some(json!({
                "TypeName": "research",
                "Role": "WS Disconnect PR Reviewer",
                "Model": "inherit",
                "Prompt": "Review PR #808 thoroughly."
            })),
            raw_output: None,
            extra: Map::new(),
        }));

        // ~2.9s later, AGY finishes the invoke_subagent launcher tool call.
        bridge.handle_update(SessionUpdate::ToolCallUpdate(ToolCallInfo {
            tool_call_id: "call-agy-1".to_string(),
            title: None,
            kind: None,
            status: Some("completed".to_string()),
            content: vec![json!({
                "type": "text",
                "text": "Created the following subagent:\n{\n  \"conversationId\": \"child-conv-808\",\n  \"logAbsoluteUri\": \"file:///tmp/agy-acp/brain/child-conv-808/.system_generated/logs/transcript.jsonl\"\n}\nThe subagent will send you a message when it has completed its task."
            })],
            locations: Vec::new(),
            raw_input: None,
            raw_output: None,
            extra: Map::new(),
        }));

        // Clean parent turn end MUST NOT prematurely fail the async AGY subagent.
        bridge.finalize_unfinished_subagents_with("failed", "Parent turn ended", false);

        let frames = emitted.lock().expect("emitted").clone();
        let subagent_frames: Vec<&Value> =
            frames.iter().filter(|f| f["type"] == "subagent").collect();
        assert_eq!(subagent_frames.len(), 2);

        // Role and Title must be separated (no duplicate "WS Disconnect PR Reviewer" in both).
        assert_eq!(subagent_frames[0]["subagent"]["role"], "research");
        assert_eq!(
            subagent_frames[0]["subagent"]["title"],
            "WS Disconnect PR Reviewer"
        );
        assert_eq!(subagent_frames[0]["subagent"]["readOnly"], true);
        assert!(subagent_frames[0]["subagent"].get("modelId").is_none());

        // After spawn tool completion, status stays "running" with extracted upstream metadata.
        let after_spawn = subagent_frames[1];
        assert_eq!(after_spawn["subagent"]["status"], "running");
        assert_eq!(after_spawn["subagent"]["backgroundAsync"], true);
        assert_eq!(
            after_spawn["subagent"]["upstreamSessionId"],
            "child-conv-808"
        );
        assert_eq!(
            after_spawn["subagent"]["transcriptPath"],
            "/tmp/agy-acp/brain/child-conv-808/.system_generated/logs/transcript.jsonl"
        );
        assert!(after_spawn["subagent"].get("output").is_none());
        assert!(after_spawn["subagent"].get("completedAt").is_none());
    }

    #[test]
    fn suppresses_primary_command_cards_for_internal_scheduler_tools_while_preserving_child_cards()
    {
        let emitted = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&emitted);
        let ctx = PromptRunContext::new(Arc::new(move |payload: Value| {
            sink.lock().expect("emitted").push(payload);
        }));
        let mut bridge = AcpEventBridge::new("msg-sched-ui", Some(ctx))
            .with_parent_session_id("parent-sess-1")
            .with_runtime_id("agy");

        // 1. Real shell command emits a primary command frame.
        bridge.handle_update(SessionUpdate::ToolCall(ToolCallInfo {
            tool_call_id: "call-real-cmd".to_string(),
            title: Some("cargo test -p ads-acp".to_string()),
            kind: Some("execute".to_string()),
            status: Some("completed".to_string()),
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: Some(json!({ "CommandLine": "cargo test -p ads-acp" })),
            raw_output: None,
            extra: Map::new(),
        }));

        // 2. Pre-schedule prose followed by suppressed schedule & manage_task calls.
        bridge.handle_update(SessionUpdate::AgentMessageChunk {
            content: ContentBlock::text("Waiting on timer."),
        });

        let mut sched_extra = Map::new();
        sched_extra.insert(
            TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD.to_string(),
            json!(true),
        );
        sched_extra.insert(
            TOOL_EXTRA_DETAIL.to_string(),
            json!("Prompt: Check background build"),
        );
        bridge.handle_update(SessionUpdate::ToolCall(ToolCallInfo {
            tool_call_id: "call-sched".to_string(),
            title: Some("Schedule timer (1m)".to_string()),
            kind: Some("tool".to_string()),
            status: Some("in_progress".to_string()),
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: None,
            raw_output: None,
            extra: sched_extra,
        }));
        bridge.handle_update(SessionUpdate::ToolCallUpdate(ToolCallInfo {
            tool_call_id: "call-sched".to_string(),
            title: None,
            kind: None,
            status: Some("completed".to_string()),
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: None,
            raw_output: None,
            extra: Map::new(),
        }));

        let mut mt_extra = Map::new();
        mt_extra.insert(
            TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD.to_string(),
            json!(true),
        );
        bridge.handle_update(SessionUpdate::ToolCall(ToolCallInfo {
            tool_call_id: "call-mt".to_string(),
            title: Some("Manage task: status (task-1)".to_string()),
            kind: Some("tool".to_string()),
            status: Some("completed".to_string()),
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: None,
            raw_output: None,
            extra: mt_extra,
        }));

        // Post-wakeup prose starts a fresh assistant phase instead of gluing onto prior text.
        bridge.handle_update(SessionUpdate::AgentMessageChunk {
            content: ContentBlock::text("Build passed."),
        });

        // 3. Native child subagent session still renders formatted schedule tool card with detail.
        bridge.handle_update(SessionUpdate::SubagentSpawned(SubagentSpawnedInfo {
            subagent_session_id: "child-sess-1".to_string(),
            name: Some("worker".to_string()),
            task: Some("Run suite".to_string()),
            capabilities: None,
            extra: Map::new(),
        }));
        let mut child_sched_extra = Map::new();
        child_sched_extra.insert(
            TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD.to_string(),
            json!(true),
        );
        child_sched_extra.insert(TOOL_EXTRA_DETAIL.to_string(), json!("Prompt: Check child"));
        assert!(bridge.handle_child_session_update(
            "child-sess-1",
            SessionUpdate::ToolCall(ToolCallInfo {
                tool_call_id: "child-sched-1".to_string(),
                title: Some("Schedule timer (30s)".to_string()),
                kind: Some("tool".to_string()),
                status: Some("completed".to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: None,
                raw_output: None,
                extra: child_sched_extra,
            }),
        ));

        let frames = emitted.lock().expect("emitted").clone();
        let primary_commands: Vec<&Value> =
            frames.iter().filter(|f| f["type"] == "command").collect();
        assert_eq!(
            primary_commands.len(),
            1,
            "only the real shell command must emit a primary command card: {primary_commands:?}"
        );
        assert_eq!(
            primary_commands[0]["command"]["command"],
            "cargo test -p ads-acp"
        );

        // Pre-schedule text was sealed into phase 1; post-wakeup delta uses phase 2.
        assert!(frames.iter().any(|f| {
            f["type"] == "assistant_item"
                && f["assistantItemId"] == "msg-sched-ui-assistant-1"
                && f["assistantItemText"] == "Waiting on timer."
        }));
        assert!(frames.iter().any(|f| {
            f["type"] == "delta"
                && f["assistantItemId"] == "msg-sched-ui-assistant-2"
                && f["delta"] == "Build passed."
        }));

        // Audit stream events still record all parent tool calls.
        let recorded_tool_ids: Vec<&str> = bridge
            .events()
            .iter()
            .filter_map(|ev| match ev {
                AcpStreamEvent::ToolCall { tool_call, .. } => Some(tool_call.tool_call_id.as_str()),
                _ => None,
            })
            .collect();
        assert!(recorded_tool_ids.contains(&"call-sched"));
        assert!(recorded_tool_ids.contains(&"call-mt"));

        // Child subagent thread receives formatted tool card including detail.
        let child_cmd = frames
            .iter()
            .find(|f| {
                f["type"] == "subagent_child_event"
                    && f["event"]["type"] == "command"
                    && f["event"]["command"]["id"] == "child-sched-1"
            })
            .expect("child schedule tool card");
        assert_eq!(child_cmd["event"]["command"]["kind"], "tool");
        assert_eq!(
            child_cmd["event"]["command"]["title"],
            "Schedule timer (30s)"
        );
        assert_eq!(
            child_cmd["event"]["command"]["detail"],
            "Prompt: Check child"
        );
    }

    #[test]
    fn subagent_card_tracks_true_step_count_past_64_without_double_counting_updates() {
        let emitted = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&emitted);
        let ctx = PromptRunContext::new(Arc::new(move |payload| {
            sink.lock().expect("emitted").push(payload);
        }));
        let mut bridge = AcpEventBridge::new("msg-step-count", Some(ctx));

        bridge.handle_update(SessionUpdate::SubagentSpawned(SubagentSpawnedInfo {
            subagent_session_id: "upstream-child-80".to_string(),
            name: Some("Deep repository audit".to_string()),
            task: Some("Audit all crates".to_string()),
            capabilities: None,
            extra: Map::new(),
        }));

        // Emit 80 distinct tool calls (in_progress -> completed) plus a late completion
        // update for step 0 after it has already been drained from the 64-entry card window.
        for idx in 0..80usize {
            let call_id = format!("step-{idx}");
            assert!(bridge.handle_child_session_update(
                "upstream-child-80",
                SessionUpdate::ToolCall(ToolCallInfo {
                    tool_call_id: call_id.clone(),
                    title: Some(format!("Read file {idx}")),
                    kind: Some("read".to_string()),
                    status: Some("in_progress".to_string()),
                    content: Vec::new(),
                    locations: Vec::new(),
                    raw_input: None,
                    raw_output: None,
                    extra: Map::new(),
                }),
            ));
            assert!(bridge.handle_child_session_update(
                "upstream-child-80",
                SessionUpdate::ToolCallUpdate(ToolCallInfo {
                    tool_call_id: call_id,
                    title: None,
                    kind: None,
                    status: Some("completed".to_string()),
                    content: Vec::new(),
                    locations: Vec::new(),
                    raw_input: None,
                    raw_output: None,
                    extra: Map::new(),
                }),
            ));
        }

        // Late update on an already-drained step ID must not increment stepCount past 80.
        assert!(bridge.handle_child_session_update(
            "upstream-child-80",
            SessionUpdate::ToolCallUpdate(ToolCallInfo {
                tool_call_id: "step-0".to_string(),
                title: Some("Read file 0 (late update)".to_string()),
                kind: Some("read".to_string()),
                status: Some("completed".to_string()),
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: None,
                raw_output: None,
                extra: Map::new(),
            }),
        ));

        let frames = emitted.lock().expect("emitted");
        let last_card = frames
            .iter()
            .rev()
            .find(|f| f["type"] == "subagent")
            .expect("parent subagent card");
        let card_steps = last_card["subagent"]["steps"]
            .as_array()
            .expect("card steps array");
        assert_eq!(card_steps.len(), MAX_ACP_SUBAGENT_CARD_STEPS);
        assert_eq!(last_card["subagent"]["stepCount"], json!(80));
    }

    #[test]
    fn subagent_count_tracks_parsed_tool_call_and_native_subagent_updates() {
        let mut bridge = AcpEventBridge::new("msg-subagent-count", None)
            .with_parent_session_id("root-sess")
            .with_runtime_id("agy");

        // Regular non-subagent tool call must keep subagent_count at 0.
        let bash_call = SessionUpdate::from_value(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "tool-bash-1",
            "title": "Run tests",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "cargo test" }
        }))
        .expect("parse bash tool_call");
        bridge.handle_update(bash_call);
        assert_eq!(bridge.subagent_count(), 0);

        // Antigravity invoke_subagent tool calls + updates deduplicate by toolCallId.
        let invoke_call = SessionUpdate::from_value(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-invoke-1",
            "title": "invoke_subagent",
            "kind": "invoke_subagent",
            "status": "in_progress",
            "rawInput": {
                "Role": "PR Reviewer",
                "TypeName": "research",
                "Prompt": "Inspect diff"
            }
        }))
        .expect("parse invoke_subagent tool_call");
        bridge.handle_update(invoke_call);
        let invoke_update = SessionUpdate::from_value(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-invoke-1",
            "status": "completed",
            "rawOutput": { "summary": "Done" }
        }))
        .expect("parse invoke_subagent tool_call_update");
        bridge.handle_update(invoke_update);
        assert_eq!(bridge.subagent_count(), 1);

        // Native/v1 parsed subagent_spawned + subagent_state_update increment once per child session.
        let spawned = SessionUpdate::from_value(json!({
            "sessionUpdate": "subagent_spawned",
            "subagentSessionId": "child-v1-1",
            "name": "Auth Auditor",
            "task": "Check auth"
        }))
        .expect("parse subagent_spawned");
        bridge.handle_update(spawned);
        let state_update = SessionUpdate::from_value(json!({
            "sessionUpdate": "subagent_state_update",
            "subagentSessionId": "child-v1-1",
            "state": "completed"
        }))
        .expect("parse subagent_state_update");
        bridge.handle_update(state_update);
        assert_eq!(bridge.subagent_count(), 2);

        // Parsed subagent_update for another child increments to 3 and deduplicates repeats.
        let native_update_1 = SessionUpdate::from_value(json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child-native-2",
            "title": "Planner",
            "description": "research"
        }))
        .expect("parse subagent_update 1");
        let native_update_2 = SessionUpdate::from_value(json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child-native-2",
            "title": "Planner",
            "description": "research"
        }))
        .expect("parse subagent_update 2");
        bridge.handle_update(native_update_1);
        bridge.handle_update(native_update_2);
        assert_eq!(bridge.subagent_count(), 3);
    }

    #[test]
    fn emit_command_frame_strips_inline_image_base64_in_raw_fields_and_content() {
        let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let sink = std::sync::Arc::clone(&emitted);
        let ctx = ads_runtime::PromptRunContext::new(std::sync::Arc::new(move |ev| {
            sink.lock().expect("emitted").push(ev);
        }));
        let mut bridge = AcpEventBridge::new("cm-img-strip", Some(ctx));
        let payload = "E".repeat(400);
        let update = SessionUpdate::from_value(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-bridge-img",
            "title": "take_screenshot",
            "status": "completed",
            "rawInput": {
                "preview": format!("data:image/png;base64,{payload}")
            },
            "rawOutput": {
                "stdout": format!("Captured data:image/jpeg;base64,{payload} ok")
            },
            "content": [
                {"type": "image", "mimeType": "image/png", "data": payload},
                {"type": "text", "text": "/api/attachments/ok.png"}
            ]
        }))
        .expect("parse tool_call");
        bridge.handle_update(update);

        let frames = emitted.lock().expect("frames");
        let cmd_frame = frames
            .iter()
            .find(|ev| ev["type"] == "command")
            .expect("command frame");
        assert_eq!(
            cmd_frame["command"]["rawInput"]["preview"],
            json!("[omitted data:image/png base64, ~300 bytes]")
        );
        assert_eq!(
            cmd_frame["command"]["rawOutput"]["stdout"],
            json!("Captured [omitted data:image/jpeg base64, ~300 bytes] ok")
        );
        assert_eq!(
            cmd_frame["command"]["content"][0]["data"],
            json!("[omitted data:image/png base64, ~300 bytes]")
        );
        assert_eq!(
            cmd_frame["command"]["content"][1]["text"],
            json!("/api/attachments/ok.png")
        );
    }
}
