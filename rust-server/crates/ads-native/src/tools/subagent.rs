use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ads_runtime::PromptRunContext;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::tools::{
    NativeToolExecutor, ToolLoopDecision, ToolLoopGuard, boolean_argument, paused_error,
    string_argument, subagent_child_tool_definitions,
};
use crate::{
    Cancellation, ContextBudget, MiddlewarePipeline, NativeChatMessage, NativeCompletionRequest,
    NativeError, NativeMessageContent, NativeModelConfig, NativeProviderCapabilityStatus,
    NativeRequestOptions, NativeResult, NativeToolCall, NativeToolDefinition,
    NativeToolFunctionDefinition, TurnContext, complete_native_model, context::project_messages,
};

const MAX_SUBAGENT_ROUNDS: usize = 16;
const MAX_SUBAGENT_STEP_OUTPUT_CHARS: usize = 8_192;
const MAX_SUBAGENT_SUMMARY_CHARS: usize = 200;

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
    role: String,
    title: String,
    prompt: String,
    started_at: i64,
    revision: i64,
    steps: Vec<SubagentStepRecord>,
}

impl<'a> SubagentProgressEmitter<'a> {
    fn new(
        ctx: &'a SubagentContext,
        id: String,
        role: String,
        title: String,
        prompt: String,
        started_at: i64,
    ) -> Self {
        Self {
            ctx,
            id,
            role,
            title,
            prompt,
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
        subagent.insert("role".to_string(), json!(self.role));
        subagent.insert("title".to_string(), json!(self.title));
        subagent.insert("status".to_string(), json!(status));
        subagent.insert("prompt".to_string(), json!(self.prompt));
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
        subagent.insert("steps".to_string(), json!(self.steps));

        self.ctx.prompt_context.emit(json!({
            "type": "subagent",
            "clientMessageId": self.ctx.client_message_id,
            "eventId": format!("subagent:{}", self.id),
            "revision": self.revision,
            "ts": now,
            "subagent": Value::Object(subagent),
        }));
    }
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
        started_at,
    );
    emitter.emit("running", Some("Running subagent task..."), None, None);

    let outcome = execute_subagent_loop(ctx, &role, &prompt, read_only, &mut emitter).await;
    let completed_at = now_ms().max(started_at);

    match outcome {
        Ok(output) => {
            let trimmed = output.trim().to_string();
            let summary = first_line_summary(&trimmed);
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
) -> NativeResult<String> {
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
    let streaming =
        ctx.model.capabilities.non_streaming != NativeProviderCapabilityStatus::Supported;

    let result: NativeResult<String> = async {
        for round in 0..MAX_SUBAGENT_ROUNDS {
            ctx.cancellation.check()?;
            let projection = project_messages(&messages, &tools, &budget)?;
            let request = NativeCompletionRequest {
                wire_api: ctx.model.wire_api,
                base_url: ctx.model.base_url.clone(),
                api_key: ctx.model.api_key.clone(),
                model: ctx.model.model.clone(),
                messages: projection.messages,
                tools: tools.clone(),
                streaming,
                output_schema: None,
                options: request_options.clone(),
            };
            let mut completion = complete_subagent_with_retry(ctx, &request).await?;
            ctx.cancellation.check()?;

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
                return Ok(completion.text);
            }
            messages.push(assistant_message);

            let mut loop_pause: Option<String> = None;
            for (index, call) in completion.tool_calls.into_iter().enumerate() {
                ctx.cancellation.check()?;
                let step_id = format!("step-{round}-{index}");
                let (step_kind, step_title, step_detail) = describe_tool_call(&call);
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
                        if let Some(step) = emitter.steps.iter_mut().find(|s| s.id == step_id) {
                            step.status = if res.failed { "failed" } else { "completed" }.to_string();
                            step.exit_code = exit_code;
                            step.completed_at = Some(step_completed_at);
                            let trimmed = step_output.trim();
                            if !trimmed.is_empty() {
                                step.output = Some(truncate_chars(
                                    &redact_secret(trimmed, &ctx.model.api_key),
                                    MAX_SUBAGENT_STEP_OUTPUT_CHARS,
                                ));
                            }
                        }
                        emitter.emit("running", Some(&step_title), None, None);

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
                        return Err(NativeError::Cancelled);
                    }
                    Err(error) => {
                        let msg = redact_secret(&error.to_string(), &ctx.model.api_key);
                        if let Some(step) = emitter.steps.iter_mut().find(|s| s.id == step_id) {
                            step.status = "failed".to_string();
                            step.completed_at = Some(step_completed_at);
                            step.output = Some(truncate_chars(&msg, MAX_SUBAGENT_STEP_OUTPUT_CHARS));
                        }
                        emitter.emit("running", Some(&step_title), None, None);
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

async fn complete_subagent_with_retry(
    ctx: &SubagentContext,
    request: &NativeCompletionRequest,
) -> NativeResult<crate::NativeCompletion> {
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
        let outcome = if let Some(deadline) = ctx.turn_deadline {
            tokio::select! {
                res = complete_native_model(request, &ctx.cancellation, None) => res,
                _ = tokio::time::sleep_until(deadline) => {
                    ctx.cancellation.cancel();
                    Err(NativeError::TimedOut)
                }
            }
        } else {
            complete_native_model(request, &ctx.cancellation, None).await
        };
        match outcome {
            Ok(completion) => return Ok(completion),
            Err(error) => {
                if attempt >= attempts || !crate::is_retryable_model_error(&error) {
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

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
