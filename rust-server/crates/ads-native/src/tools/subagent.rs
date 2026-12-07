use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ads_runtime::PromptRunContext;
use ads_state::{
    PromptExecutionMetadata, SUBAGENT_TRANSCRIPT_FULL_STREAM, build_client_message_history_kind,
    subagent_chat_session_id,
};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::tools::{
    NativeToolExecutor, ToolLoopDecision, ToolLoopGuard, boolean_argument, paused_error,
    string_argument, subagent_child_tool_definitions,
};
use crate::{
    Cancellation, ContextBudget, MiddlewarePipeline, NativeChatMessage, NativeCompletionRequest,
    NativeError, NativeMessageContent, NativeModelConfig, NativeRequestOptions, NativeResult,
    NativeTextDelta, NativeToolCall, NativeToolDefinition, NativeToolFunctionDefinition,
    TurnContext, complete_native_model_with_thought, context::project_messages,
};

const MAX_SUBAGENT_ROUNDS: usize = 16;
const MAX_SUBAGENT_CARD_STEPS: usize = 64;
const MAX_SUBAGENT_STEP_OUTPUT_CHARS: usize = 8_192;
const MAX_SUBAGENT_SUMMARY_CHARS: usize = 200;
const MAX_SUBAGENT_PATCH_DIFF_CHARS: usize = 24_000;

#[derive(Clone)]
pub(crate) struct SubagentContext {
    pub workspace_root: PathBuf,
    pub model: NativeModelConfig,
    pub request_options: NativeRequestOptions,
    pub agent_id: String,
    pub client_message_id: String,
    pub prompt_context: PromptRunContext,
    pub cancellation: Cancellation,
    pub turn_deadline: Option<tokio::time::Instant>,
    pub upstream_retry_count: usize,
    pub retry_backoff_ms: Option<Vec<u64>>,
    pub middleware: Option<(MiddlewarePipeline, TurnContext)>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SubagentStepRecord {
    id: String,
    kind: String,
    title: String,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    started_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    completed_at: Option<i64>,
}

struct SubagentProgressEmitter<'a> {
    ctx: &'a SubagentContext,
    id: String,
    child_session_id: String,
    child_client_message_id: String,
    role: String,
    title: String,
    prompt: String,
    read_only: bool,
    started_at: i64,
    revision: i64,
    steps: Vec<SubagentStepRecord>,
}

impl<'a> SubagentProgressEmitter<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        ctx: &'a SubagentContext,
        id: String,
        role: String,
        title: String,
        prompt: String,
        read_only: bool,
        started_at: i64,
    ) -> Self {
        let child_session_id = subagent_chat_session_id(&ctx.client_message_id, &id);
        let child_client_message_id = format!("subagent:{id}");
        Self {
            ctx,
            id,
            child_session_id,
            child_client_message_id,
            role,
            title,
            prompt,
            read_only,
            started_at,
            revision: 0,
            steps: Vec::new(),
        }
    }

    fn emit(
        &mut self,
        status: &str,
        summary: Option<&str>,
        output: Option<&str>,
        completed_at: Option<i64>,
    ) {
        self.revision += 1;
        let now = completed_at.unwrap_or_else(now_ms);
        let elapsed_ms = completed_at.map(|done| done.saturating_sub(self.started_at));
        let mut subagent = Map::new();
        subagent.insert("id".to_string(), json!(self.id));
        subagent.insert("childSessionId".to_string(), json!(self.child_session_id));
        subagent.insert("role".to_string(), json!(self.role));
        subagent.insert("title".to_string(), json!(self.title));
        subagent.insert("status".to_string(), json!(status));
        subagent.insert("prompt".to_string(), json!(self.prompt));
        subagent.insert("readOnly".to_string(), json!(self.read_only));
        subagent.insert(
            "transcriptMode".to_string(),
            json!(SUBAGENT_TRANSCRIPT_FULL_STREAM),
        );
        subagent.insert("startedAt".to_string(), json!(self.started_at));
        if let Some(done) = completed_at {
            subagent.insert("completedAt".to_string(), json!(done));
        }
        if let Some(elapsed) = elapsed_ms {
            subagent.insert("elapsedMs".to_string(), json!(elapsed));
        }
        if !self.ctx.agent_id.trim().is_empty() {
            subagent.insert("runtimeId".to_string(), json!(self.ctx.agent_id));
        }
        if !self.ctx.model.model.trim().is_empty() {
            subagent.insert("modelId".to_string(), json!(self.ctx.model.model));
        }
        if let Some(summary) = summary.map(str::trim).filter(|v| !v.is_empty()) {
            subagent.insert("summary".to_string(), json!(summary));
        }
        if let Some(output) = output.map(str::trim).filter(|v| !v.is_empty()) {
            subagent.insert("output".to_string(), json!(output));
        }
        let (step_count, bounded_steps) = bounded_subagent_card_steps(&self.steps);
        subagent.insert("stepCount".to_string(), json!(step_count));
        subagent.insert("steps".to_string(), json!(bounded_steps));

        self.ctx.prompt_context.emit(json!({
            "type": "subagent",
            "clientMessageId": self.ctx.client_message_id,
            "eventId": format!("subagent:{}", self.id),
            "revision": self.revision,
            "ts": now,
            "subagent": Value::Object(subagent),
        }));
    }

    fn emit_child_event(&self, event: Value, persist_history: Option<Value>) {
        emit_child_envelope(
            &self.ctx.prompt_context,
            &self.id,
            &self.child_session_id,
            event,
            persist_history,
        );
    }

    fn emit_child_start(&self) {
        let history_kind = build_client_message_history_kind(
            &self.child_client_message_id,
            Some(&PromptExecutionMetadata {
                agent_id: (!self.ctx.agent_id.trim().is_empty())
                    .then(|| self.ctx.agent_id.clone()),
                model: (!self.ctx.model.model.trim().is_empty())
                    .then(|| self.ctx.model.model.clone()),
                model_reasoning_effort: self.ctx.request_options.reasoning_effort.clone(),
                origin: Some("subagent".to_string()),
                turn_started_at: Some(self.started_at),
                ..PromptExecutionMetadata::default()
            }),
        );
        self.emit_child_event(
            json!({
                "type": "user",
                "clientMessageId": self.child_client_message_id,
                "text": self.prompt,
                "ts": self.started_at,
                "eventId": format!("user:{}", self.child_client_message_id),
                "kind": history_kind,
            }),
            Some(json!({
                "role": "user",
                "text": self.prompt,
                "ts": self.started_at,
                "kind": history_kind,
            })),
        );
        self.emit_child_event(
            json!({
                "type": "in_flight",
                "inFlight": true,
                "clientMessageId": self.child_client_message_id,
                "startedAt": self.started_at,
                "ts": self.started_at,
            }),
            None,
        );
    }

    fn emit_child_command(&self, event: ChildCommandEvent<'_>) {
        let mut command = Map::new();
        command.insert("id".to_string(), json!(event.step_id));
        command.insert("identity".to_string(), json!(event.step_id));
        command.insert("kind".to_string(), json!(event.kind));
        command.insert("title".to_string(), json!(event.title));
        command.insert("command".to_string(), json!(event.title));
        command.insert("status".to_string(), json!(event.status));
        if let Some(detail) = event.detail.map(str::trim).filter(|v| !v.is_empty()) {
            command.insert("detail".to_string(), json!(detail));
        }
        if let Some(exit_code) = event.exit_code {
            command.insert("exit_code".to_string(), json!(exit_code));
        }
        if let Some(output) = event.output.map(str::trim).filter(|v| !v.is_empty()) {
            command.insert("output".to_string(), json!(output));
            command.insert("outputStartOffset".to_string(), json!(0));
            command.insert(
                "outputEndOffset".to_string(),
                json!(output.chars().count() as i64),
            );
        }
        let command_value = Value::Object(command);
        let persist_history = event.persist.then(|| {
            json!({
                "role": "status",
                "text": command_value.to_string(),
                "ts": event.ts,
                "kind": "command",
            })
        });
        self.emit_child_event(
            json!({
                "type": "command",
                "clientMessageId": self.child_client_message_id,
                "eventId": format!("command:{}:{}:{}", self.id, event.step_id, event.status),
                "ts": event.ts,
                "command": command_value,
            }),
            persist_history,
        );
    }

    fn emit_child_patch(
        &self,
        step_id: &str,
        changed_files: &[crate::tools::ChangedFile],
        diff: &str,
        ts: i64,
    ) {
        if changed_files.is_empty() {
            return;
        }
        let files = changed_files
            .iter()
            .map(|file| {
                json!({
                    "path": file.path,
                    "kind": file.kind,
                })
            })
            .collect::<Vec<_>>();
        let truncated = diff.chars().count() > MAX_SUBAGENT_PATCH_DIFF_CHARS;
        let bounded_diff = truncate_chars(diff, MAX_SUBAGENT_PATCH_DIFF_CHARS);
        let patch = json!({
            "files": files,
            "diff": bounded_diff,
            "truncated": truncated,
        });
        self.emit_child_event(
            json!({
                "type": "patch",
                "clientMessageId": self.child_client_message_id,
                "eventId": format!("patch:{}:{step_id}", self.id),
                "ts": ts,
                "patch": patch,
            }),
            Some(json!({
                "role": "status",
                "text": patch.to_string(),
                "ts": ts,
                "kind": "file_change",
            })),
        );
    }
}

struct ChildCommandEvent<'a> {
    step_id: &'a str,
    kind: &'a str,
    title: &'a str,
    detail: Option<&'a str>,
    status: &'a str,
    exit_code: Option<i32>,
    output: Option<&'a str>,
    ts: i64,
    persist: bool,
}

fn emit_child_envelope(
    prompt_context: &PromptRunContext,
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
    prompt_context.emit(Value::Object(envelope));
}

pub(crate) fn subagent_tool_definition() -> NativeToolDefinition {
    NativeToolDefinition {
        tool_type: "function".to_string(),
        function: NativeToolFunctionDefinition {
            name: "invoke_subagent".to_string(),
            description: "Run an isolated child subagent in this workspace using the active chat model. Useful for delegating focused investigation, verification, code review, or self-contained subtasks while keeping the main conversation concise.".to_string(),
            parameters: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "prompt": {
                        "type": "string",
                        "description": "Clear, self-contained task instructions for the subagent."
                    },
                    "role": {
                        "type": "string",
                        "description": "Optional short role label (for example: research, verify, analyze)."
                    },
                    "title": {
                        "type": "string",
                        "description": "Optional short title displayed in the UI subagent card."
                    },
                    "read_only": {
                        "type": "boolean",
                        "description": "When true, restricts the subagent to read-only file and search tools."
                    }
                },
                "required": ["prompt"]
            }),
        },
    }
}

pub(crate) async fn run_subagent(
    ctx: &SubagentContext,
    call_id: &str,
    args: Map<String, Value>,
) -> NativeResult<String> {
    ctx.cancellation.check()?;
    let prompt = string_argument(&args, "prompt", true)?;
    let role_raw = string_argument(&args, "role", false)?;
    let role = if role_raw.is_empty() {
        "subagent".to_string()
    } else {
        truncate_chars(&role_raw, 32)
    };
    let title_raw = string_argument(&args, "title", false)?;
    let title = if title_raw.is_empty() {
        derive_title_from_prompt(&prompt)
    } else {
        truncate_chars(&title_raw, 80)
    };
    let read_only = boolean_argument(&args, "read_only", false)?;

    let subagent_id = if call_id.trim().is_empty() {
        format!("subagent-{}", uuid::Uuid::new_v4().simple())
    } else {
        call_id.trim().to_string()
    };
    let started_at = now_ms();
    let mut emitter = SubagentProgressEmitter::new(
        ctx,
        subagent_id,
        role.clone(),
        title.clone(),
        prompt.clone(),
        read_only,
        started_at,
    );
    emitter.emit("running", Some("Running subagent task..."), None, None);
    emitter.emit_child_start();

    let outcome = execute_subagent_loop(ctx, &role, &prompt, read_only, &mut emitter).await;
    let completed_at = now_ms().max(started_at);
    let elapsed_ms = completed_at.saturating_sub(started_at);

    match outcome {
        Ok((output, final_item_id)) => {
            let trimmed = redact_secret(output.trim(), &ctx.model.api_key);
            let summary = first_line_summary(&trimmed);
            let assistant_items = if trimmed.is_empty() {
                json!([])
            } else {
                emitter.emit_child_event(
                    json!({
                        "type": "assistant_item",
                        "clientMessageId": emitter.child_client_message_id,
                        "assistantItemId": final_item_id,
                        "assistantItemText": trimmed,
                        "ts": completed_at,
                    }),
                    Some(json!({
                        "role": "ai",
                        "text": trimmed,
                        "ts": completed_at,
                    })),
                );
                json!([{ "id": final_item_id, "text": trimmed }])
            };
            emitter.emit_child_event(
                json!({
                    "type": "phase_complete",
                    "phase": "assistant",
                    "ts": completed_at,
                }),
                None,
            );
            emitter.emit_child_event(
                json!({
                    "type": "result",
                    "ok": true,
                    "clientMessageId": emitter.child_client_message_id,
                    "output": trimmed,
                    "assistantItems": assistant_items,
                    "threadId": emitter.child_session_id,
                    "effectiveModel": ctx.model.model,
                    "effectiveModelReasoningEffort": ctx.request_options.reasoning_effort,
                    "activeAgentId": ctx.agent_id,
                    "contextMode": "fresh",
                    "outcome": "completed",
                    "startedAt": started_at,
                    "completedAt": completed_at,
                    "elapsedMs": elapsed_ms,
                    "ts": completed_at,
                }),
                None,
            );
            emitter.emit(
                "completed",
                summary.as_deref().or(Some("Subagent completed.")),
                Some(&trimmed),
                Some(completed_at),
            );
            Ok(if trimmed.is_empty() {
                "Subagent completed with no text output.".to_string()
            } else {
                trimmed
            })
        }
        Err(NativeError::Cancelled) => {
            let cancel_message = "已中断，输出可能不完整";
            emitter.emit_child_event(
                json!({
                    "type": "error",
                    "clientMessageId": emitter.child_client_message_id,
                    "message": cancel_message,
                    "aborted": true,
                    "outcome": "stopped",
                    "startedAt": started_at,
                    "completedAt": completed_at,
                    "elapsedMs": elapsed_ms,
                    "ts": completed_at,
                    "errorInfo": {
                        "code": "turn_cancelled",
                        "retryable": false,
                        "needsReset": false,
                    }
                }),
                Some(json!({
                    "role": "status",
                    "text": cancel_message,
                    "ts": completed_at,
                    "kind": "error",
                })),
            );
            emitter.emit(
                "cancelled",
                Some("Subagent cancelled."),
                None,
                Some(completed_at),
            );
            Err(NativeError::Cancelled)
        }
        Err(error) => {
            let message = redact_secret(&error.to_string(), &ctx.model.api_key);
            let summary = first_line_summary(&message);
            emitter.emit_child_event(
                json!({
                    "type": "error",
                    "clientMessageId": emitter.child_client_message_id,
                    "message": message,
                    "aborted": false,
                    "outcome": "failed",
                    "startedAt": started_at,
                    "completedAt": completed_at,
                    "elapsedMs": elapsed_ms,
                    "ts": completed_at,
                    "errorInfo": {
                        "code": "native_runtime_error",
                        "retryable": false,
                        "needsReset": false,
                    }
                }),
                Some(json!({
                    "role": "status",
                    "text": message,
                    "ts": completed_at,
                    "kind": "error",
                })),
            );
            emitter.emit(
                "failed",
                summary.as_deref().or(Some("Subagent failed.")),
                Some(&message),
                Some(completed_at),
            );
            Err(NativeError::Tool(format!("Subagent failed: {message}")))
        }
    }
}

async fn execute_subagent_loop(
    ctx: &SubagentContext,
    role: &str,
    prompt: &str,
    read_only: bool,
    emitter: &mut SubagentProgressEmitter<'_>,
) -> NativeResult<(String, String)> {
    let mut executor = NativeToolExecutor::new(
        ctx.workspace_root.clone(),
        vec![ctx.model.api_key.clone()],
        ctx.cancellation.clone(),
        None,
    )?
    .with_read_only(read_only);
    if let Some((pipeline, turn_context)) = ctx.middleware.clone() {
        executor = executor.with_middleware(pipeline, turn_context);
    }
    let executor = Arc::new(executor);

    let tools = subagent_child_tool_definitions(read_only);
    let budget = ContextBudget::new(ctx.model.context_window, ctx.request_options.max_tokens);
    let mut request_options = ctx.request_options.clone();
    request_options.max_tokens = Some(budget.reserved_tokens);

    let system_prompt = if read_only {
        format!(
            "You are an isolated read-only subagent (role: {role}) working inside the user's workspace. \
             Inspect files and search the codebase as needed, then return a concise, factual answer to the delegated task."
        )
    } else {
        format!(
            "You are an isolated subagent (role: {role}) working inside the user's workspace. \
             Complete the delegated task thoroughly using the available workspace tools and return a clear, concise final response."
        )
    };

    let mut messages = vec![
        NativeChatMessage::system(system_prompt),
        NativeChatMessage::user(NativeMessageContent::Text(prompt.to_string())),
    ];
    let mut loop_guard = ToolLoopGuard::new();

    let result: NativeResult<(String, String)> = async {
        for round in 0..MAX_SUBAGENT_ROUNDS {
            ctx.cancellation.check()?;
            let projection = project_messages(&messages, &tools, &budget)?;
            let item_id = format!("{}-message-{round}", emitter.child_client_message_id);
            let request = NativeCompletionRequest {
                wire_api: ctx.model.wire_api,
                base_url: ctx.model.base_url.clone(),
                api_key: ctx.model.api_key.clone(),
                model: ctx.model.model.clone(),
                messages: projection.messages,
                tools: tools.clone(),
                streaming: true,
                output_schema: None,
                options: request_options.clone(),
            };

            let streamed_text = Arc::new(AtomicBool::new(false));
            let streamed_thought = Arc::new(AtomicBool::new(false));
            let make_delta = {
                let prompt_context = ctx.prompt_context.clone();
                let subagent_id = emitter.id.clone();
                let child_session_id = emitter.child_session_id.clone();
                let child_client_message_id = emitter.child_client_message_id.clone();
                let item_id = item_id.clone();
                let api_key = ctx.model.api_key.clone();
                let delta_executor = Arc::clone(&executor);
                let streamed_text = Arc::clone(&streamed_text);
                move |emitted: Arc<AtomicBool>| -> NativeTextDelta {
                    let prompt_context = prompt_context.clone();
                    let subagent_id = subagent_id.clone();
                    let child_session_id = child_session_id.clone();
                    let child_client_message_id = child_client_message_id.clone();
                    let item_id = item_id.clone();
                    let api_key = api_key.clone();
                    let delta_executor = Arc::clone(&delta_executor);
                    let streamed_text = Arc::clone(&streamed_text);
                    let previous = Arc::new(Mutex::new(String::new()));
                    Arc::new(move |snapshot: &str| {
                        if !delta_executor.pending_command_ids().is_empty() {
                            return;
                        }
                        let safe_snapshot = redact_streaming_snapshot(snapshot, &api_key);
                        let mut previous = previous.lock().expect("subagent delta lock");
                        if !safe_snapshot.starts_with(previous.as_str()) {
                            return;
                        }
                        let delta = safe_snapshot[previous.len()..].to_string();
                        *previous = safe_snapshot;
                        if !delta.is_empty() {
                            emitted.store(true, Ordering::SeqCst);
                            streamed_text.store(true, Ordering::SeqCst);
                            emit_child_envelope(
                                &prompt_context,
                                &subagent_id,
                                &child_session_id,
                                json!({
                                    "type": "delta",
                                    "clientMessageId": child_client_message_id,
                                    "delta": delta,
                                    "assistantItemId": item_id,
                                    "ts": now_ms(),
                                }),
                                None,
                            );
                        }
                    })
                }
            };
            let make_thought = {
                let prompt_context = ctx.prompt_context.clone();
                let subagent_id = emitter.id.clone();
                let child_session_id = emitter.child_session_id.clone();
                let child_client_message_id = emitter.child_client_message_id.clone();
                let api_key = ctx.model.api_key.clone();
                let streamed_thought = Arc::clone(&streamed_thought);
                move |emitted: Arc<AtomicBool>| -> NativeTextDelta {
                    let prompt_context = prompt_context.clone();
                    let subagent_id = subagent_id.clone();
                    let child_session_id = child_session_id.clone();
                    let child_client_message_id = child_client_message_id.clone();
                    let api_key = api_key.clone();
                    let streamed_thought = Arc::clone(&streamed_thought);
                    let previous = Arc::new(Mutex::new(String::new()));
                    Arc::new(move |snapshot: &str| {
                        let safe_snapshot = redact_streaming_snapshot(snapshot, &api_key);
                        let mut previous = previous.lock().expect("subagent thought lock");
                        if !safe_snapshot.starts_with(previous.as_str()) {
                            return;
                        }
                        let delta = safe_snapshot[previous.len()..].to_string();
                        *previous = safe_snapshot;
                        if !delta.is_empty() {
                            emitted.store(true, Ordering::SeqCst);
                            streamed_thought.store(true, Ordering::SeqCst);
                            emit_child_envelope(
                                &prompt_context,
                                &subagent_id,
                                &child_session_id,
                                json!({
                                    "type": "thought",
                                    "clientMessageId": child_client_message_id,
                                    "delta": delta,
                                    "ts": now_ms(),
                                }),
                                None,
                            );
                        }
                    })
                }
            };

            let mut completion =
                complete_subagent_with_retry(ctx, &request, make_delta, make_thought).await?;
            ctx.cancellation.check()?;

            if let Some(reasoning) = completion
                .reasoning
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                let redacted = redact_secret(reasoning, &ctx.model.api_key);
                let thought_ts = now_ms();
                if !streamed_thought.load(Ordering::SeqCst) {
                    emitter.emit_child_event(
                        json!({
                            "type": "thought",
                            "clientMessageId": emitter.child_client_message_id,
                            "delta": redacted,
                            "ts": thought_ts,
                        }),
                        Some(json!({
                            "role": "status",
                            "text": redacted,
                            "ts": thought_ts,
                            "kind": "thought",
                        })),
                    );
                } else {
                    emitter.emit_child_event(
                        json!({
                            "type": "thought",
                            "clientMessageId": emitter.child_client_message_id,
                            "delta": "",
                            "text": redacted,
                            "done": true,
                            "ts": thought_ts,
                        }),
                        Some(json!({
                            "role": "status",
                            "text": redacted,
                            "ts": thought_ts,
                            "kind": "thought",
                        })),
                    );
                }
            }

            if completion.tool_calls.is_empty()
                && let Some(pending) = executor.pending_command_ids().first()
            {
                completion.text.clear();
                completion.native_responses = None;
                completion.tool_calls = vec![NativeToolCall::new(
                    format!("wait-{}", uuid::Uuid::new_v4()),
                    "wait_command",
                    json!({ "session_id": pending }).to_string(),
                )];
            }

            let mut assistant_message =
                NativeChatMessage::assistant(String::new(), completion.tool_calls.clone());
            assistant_message.native_responses = completion.native_responses.clone();
            if completion.tool_calls.is_empty() {
                let redacted_text = redact_secret(&completion.text, &ctx.model.api_key);
                if !redacted_text.is_empty() && !streamed_text.load(Ordering::SeqCst) {
                    emitter.emit_child_event(
                        json!({
                            "type": "delta",
                            "clientMessageId": emitter.child_client_message_id,
                            "delta": redacted_text,
                            "assistantItemId": item_id,
                            "ts": now_ms(),
                        }),
                        None,
                    );
                }
                return Ok((redacted_text, item_id));
            }

            let intermediate_text = redact_secret(completion.text.trim(), &ctx.model.api_key);
            if !intermediate_text.is_empty() {
                let ts = now_ms();
                emitter.emit_child_event(
                    json!({
                        "type": "assistant_item",
                        "clientMessageId": emitter.child_client_message_id,
                        "assistantItemId": item_id,
                        "assistantItemText": intermediate_text,
                        "ts": ts,
                    }),
                    Some(json!({
                        "role": "ai",
                        "text": intermediate_text,
                        "ts": ts,
                    })),
                );
                emitter.emit_child_event(
                    json!({
                        "type": "phase_complete",
                        "phase": "assistant",
                        "ts": ts,
                    }),
                    None,
                );
            }
            messages.push(assistant_message);

            let mut loop_pause: Option<String> = None;
            for (index, call) in completion.tool_calls.into_iter().enumerate() {
                ctx.cancellation.check()?;
                let step_id = format!("step-{round}-{index}");
                let (step_kind, raw_step_title, raw_step_detail) = describe_tool_call(&call);
                let step_title = redact_secret(&raw_step_title, &ctx.model.api_key);
                let step_detail =
                    raw_step_detail.map(|detail| redact_secret(&detail, &ctx.model.api_key));
                let step_started_at = now_ms();
                emitter.steps.push(SubagentStepRecord {
                    id: step_id.clone(),
                    kind: step_kind.to_string(),
                    title: step_title.clone(),
                    status: "running".to_string(),
                    detail: step_detail.clone(),
                    output: None,
                    exit_code: None,
                    started_at: step_started_at,
                    completed_at: None,
                });
                emitter.emit("running", Some(&step_title), None, None);
                emitter.emit_child_command(ChildCommandEvent {
                    step_id: &step_id,
                    kind: step_kind,
                    title: &step_title,
                    detail: step_detail.as_deref(),
                    status: "in_progress",
                    exit_code: None,
                    output: None,
                    ts: step_started_at,
                    persist: false,
                });

                let exec_result = if loop_pause.is_some() {
                    Ok(crate::tools::NativeToolExecutionResult {
                        output: json!({
                            "status": "not_executed",
                            "reason": "Execution paused by loop detection before this call started.",
                        })
                        .to_string(),
                        failed: true,
                        state_version: None,
                        poll: false,
                        loop_result: None,
                        changed_files: Vec::new(),
                        command: None,
                    })
                } else {
                    executor.execute(&call).await
                };

                let step_completed_at = now_ms().max(step_started_at);
                let tool_output = match exec_result {
                    Ok(res) => {
                        let exit_code = res.command.as_ref().and_then(|cmd| cmd.exit_code);
                        let step_output = res
                            .command
                            .as_ref()
                            .and_then(|cmd| cmd.aggregated_output.as_deref())
                            .unwrap_or(&res.output);
                        let status = if res.failed { "failed" } else { "completed" };
                        let formatted_output = {
                            let trimmed = step_output.trim();
                            (!trimmed.is_empty()).then(|| {
                                truncate_chars(
                                    &redact_secret(trimmed, &ctx.model.api_key),
                                    MAX_SUBAGENT_STEP_OUTPUT_CHARS,
                                )
                            })
                        };
                        if let Some(step) = emitter.steps.iter_mut().find(|s| s.id == step_id) {
                            step.status = status.to_string();
                            step.exit_code = exit_code;
                            step.completed_at = Some(step_completed_at);
                            step.output = formatted_output.clone();
                        }
                        emitter.emit("running", Some(&step_title), None, None);
                        emitter.emit_child_command(ChildCommandEvent {
                            step_id: &step_id,
                            kind: step_kind,
                            title: &step_title,
                            detail: step_detail.as_deref(),
                            status,
                            exit_code,
                            output: formatted_output.as_deref(),
                            ts: step_completed_at,
                            persist: true,
                        });
                        if !res.changed_files.is_empty() {
                            let patch_diff = extract_patch_diff(&call, &ctx.model.api_key);
                            emitter.emit_child_patch(
                                &step_id,
                                &res.changed_files,
                                &patch_diff,
                                step_completed_at,
                            );
                        }

                        if loop_pause.is_none() {
                            let loop_result = res.loop_result.as_deref().unwrap_or(&res.output);
                            if let ToolLoopDecision::Pause(reason) = loop_guard.observe(
                                &call.function.name,
                                &call.function.arguments,
                                loop_result,
                                res.failed,
                                res.state_version.as_deref(),
                                res.poll,
                            ) {
                                loop_pause = Some(reason);
                            }
                        }
                        res.output
                    }
                    Err(NativeError::Cancelled) => {
                        if let Some(step) = emitter.steps.iter_mut().find(|s| s.id == step_id) {
                            step.status = "failed".to_string();
                            step.completed_at = Some(step_completed_at);
                        }
                        emitter.emit_child_command(ChildCommandEvent {
                            step_id: &step_id,
                            kind: step_kind,
                            title: &step_title,
                            detail: step_detail.as_deref(),
                            status: "failed",
                            exit_code: None,
                            output: Some("Cancelled"),
                            ts: step_completed_at,
                            persist: true,
                        });
                        return Err(NativeError::Cancelled);
                    }
                    Err(error) => {
                        let msg = redact_secret(&error.to_string(), &ctx.model.api_key);
                        let bounded = truncate_chars(&msg, MAX_SUBAGENT_STEP_OUTPUT_CHARS);
                        if let Some(step) = emitter.steps.iter_mut().find(|s| s.id == step_id) {
                            step.status = "failed".to_string();
                            step.completed_at = Some(step_completed_at);
                            step.output = Some(bounded.clone());
                        }
                        emitter.emit("running", Some(&step_title), None, None);
                        emitter.emit_child_command(ChildCommandEvent {
                            step_id: &step_id,
                            kind: step_kind,
                            title: &step_title,
                            detail: step_detail.as_deref(),
                            status: "failed",
                            exit_code: None,
                            output: Some(&bounded),
                            ts: step_completed_at,
                            persist: true,
                        });
                        json!({ "error": msg }).to_string()
                    }
                };
                messages.push(NativeChatMessage::tool(call.id, tool_output));
            }

            if let Some(reason) = loop_pause {
                return Err(NativeError::ToolLoopPaused(paused_error(&reason)));
            }
        }

        Err(NativeError::Tool(format!(
            "Subagent reached the maximum of {MAX_SUBAGENT_ROUNDS} tool rounds without a final response."
        )))
    }
    .await;

    executor.dispose().await;
    result
}

async fn complete_subagent_with_retry<FD, FT>(
    ctx: &SubagentContext,
    request: &NativeCompletionRequest,
    mut make_delta: FD,
    mut make_thought: FT,
) -> NativeResult<crate::NativeCompletion>
where
    FD: FnMut(Arc<AtomicBool>) -> NativeTextDelta,
    FT: FnMut(Arc<AtomicBool>) -> NativeTextDelta,
{
    let attempts = crate::max_attempts(ctx.upstream_retry_count);
    let mut last_error = None;
    for attempt in 1..=attempts {
        ctx.cancellation.check()?;
        if ctx
            .turn_deadline
            .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
        {
            ctx.cancellation.cancel();
            return Err(NativeError::TimedOut);
        }
        let emitted = Arc::new(AtomicBool::new(false));
        let on_delta = Some(make_delta(Arc::clone(&emitted)));
        let on_thought = Some(make_thought(Arc::clone(&emitted)));
        let outcome = if let Some(deadline) = ctx.turn_deadline {
            tokio::select! {
                res = complete_native_model_with_thought(request, &ctx.cancellation, on_delta, on_thought) => res,
                _ = tokio::time::sleep_until(deadline) => {
                    ctx.cancellation.cancel();
                    Err(NativeError::TimedOut)
                }
            }
        } else {
            complete_native_model_with_thought(request, &ctx.cancellation, on_delta, on_thought)
                .await
        };
        match outcome {
            Ok(completion) => return Ok(completion),
            Err(error) => {
                if attempt >= attempts
                    || emitted.load(Ordering::SeqCst)
                    || !crate::is_retryable_model_error(&error)
                {
                    return Err(error);
                }
                let delay = crate::resolve_transient_retry_delay_ms(
                    &error.to_string(),
                    attempt,
                    ctx.retry_backoff_ms.as_deref(),
                    now_ms(),
                );
                last_error = Some(error);
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
                    _ = ctx.cancellation.cancelled() => return Err(NativeError::Cancelled),
                }
            }
        }
    }
    Err(last_error
        .unwrap_or_else(|| NativeError::Io("Subagent model retry loop exhausted".to_string())))
}

fn extract_patch_diff(call: &NativeToolCall, secret: &str) -> String {
    if call.function.name == "apply_patch" {
        if let Ok(parsed) = serde_json::from_str::<Map<String, Value>>(&call.function.arguments) {
            if let Some(patch) = parsed
                .get("patch")
                .or_else(|| parsed.get("input"))
                .and_then(Value::as_str)
            {
                return redact_secret(patch, secret);
            }
        }
    }
    String::new()
}

fn describe_tool_call(call: &NativeToolCall) -> (&'static str, String, Option<String>) {
    let parsed = serde_json::from_str::<Map<String, Value>>(&call.function.arguments).ok();
    match call.function.name.as_str() {
        "read_file" => {
            let file = parsed
                .as_ref()
                .and_then(|m| m.get("file"))
                .and_then(Value::as_str)
                .unwrap_or("file");
            ("read", format!("read_file {file}"), None)
        }
        "search" => {
            let pattern = parsed
                .as_ref()
                .and_then(|m| m.get("pattern"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let path = parsed
                .as_ref()
                .and_then(|m| m.get("path"))
                .and_then(Value::as_str)
                .filter(|v| !v.trim().is_empty());
            let title = if pattern.is_empty() {
                "search".to_string()
            } else {
                format!("search \"{pattern}\"")
            };
            ("search", title, path.map(|p| format!("in {p}")))
        }
        "apply_patch" => ("edit", "apply_patch".to_string(), None),
        "exec_command" => {
            let cmd = parsed
                .as_ref()
                .and_then(|m| m.get("cmd"))
                .and_then(Value::as_str)
                .unwrap_or("exec_command");
            ("command", truncate_chars(cmd, 120), None)
        }
        "wait_command" | "cancel_command" => {
            let sid = parsed
                .as_ref()
                .and_then(|m| m.get("session_id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            (
                "command",
                format!("{} {sid}", call.function.name).trim().to_string(),
                None,
            )
        }
        other => ("tool", other.to_string(), None),
    }
}

fn derive_title_from_prompt(prompt: &str) -> String {
    let first = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("Subagent");
    truncate_chars(first, 80)
}

fn first_line_summary(text: &str) -> Option<String> {
    let first = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    Some(truncate_chars(first, MAX_SUBAGENT_SUMMARY_CHARS))
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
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

fn redact_secret(text: &str, secret: &str) -> String {
    if secret.trim().is_empty() {
        text.to_string()
    } else {
        text.replace(secret, "[REDACTED]")
    }
}

fn redact_streaming_snapshot(snapshot: &str, secret: &str) -> String {
    let redacted = redact_secret(snapshot, secret);
    if secret.trim().is_empty() || redacted.is_empty() {
        return redacted;
    }
    let max_prefix = secret.len().saturating_sub(1).min(redacted.len());
    for len in (1..=max_prefix).rev() {
        if secret.is_char_boundary(len) && redacted.ends_with(&secret[..len]) {
            return redacted[..redacted.len() - len].to_string();
        }
    }
    redacted
}

fn bounded_subagent_card_steps(steps: &[SubagentStepRecord]) -> (usize, &[SubagentStepRecord]) {
    let total = steps.len();
    let start = total.saturating_sub(MAX_SUBAGENT_CARD_STEPS);
    (total, &steps[start..])
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_streaming_snapshot_holds_partial_secret_prefix_across_chunks() {
        let secret = "sk-secret-999";
        let chunk1 = redact_streaming_snapshot("token=sk-sec", secret);
        assert_eq!(chunk1, "token=");
        let chunk2 = redact_streaming_snapshot("token=sk-secret-999 ok", secret);
        assert_eq!(chunk2, "token=[REDACTED] ok");
        assert!(chunk2.starts_with(&chunk1));
        assert_eq!(&chunk2[chunk1.len()..], "[REDACTED] ok");
    }

    #[test]
    fn bounded_subagent_card_steps_keeps_latest_64_and_preserves_true_count() {
        let steps: Vec<SubagentStepRecord> = (0..80usize)
            .map(|idx| SubagentStepRecord {
                id: format!("step-{idx}"),
                kind: "read".to_string(),
                title: format!("Read {idx}"),
                status: "completed".to_string(),
                detail: None,
                output: None,
                exit_code: None,
                started_at: 1_000 + idx as i64,
                completed_at: Some(1_100 + idx as i64),
            })
            .collect();

        let (count, bounded) = bounded_subagent_card_steps(&steps);
        assert_eq!(count, 80);
        assert_eq!(bounded.len(), MAX_SUBAGENT_CARD_STEPS);
        assert_eq!(bounded.first().map(|s| s.id.as_str()), Some("step-16"));
        assert_eq!(bounded.last().map(|s| s.id.as_str()), Some("step-79"));
    }
}
