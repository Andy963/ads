use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ads_contract::native_transcript::NativeTranscriptTurnStatus;
use ads_contract::ws::HistoryEntry;
use ads_runtime::scheduler::{
    ScheduleExecuteFuture, ScheduleExecutor, SchedulerExecutionInput, normalize_workspace_root,
};
use ads_runtime::{
    LaneTurn, LaneTurnKey, LaneTurnKind, PromptQueueFuture, PromptQueueRunOutcome,
    PromptQueueRunner, PromptRunContext,
};
use ads_state::{
    AppendNativeTurn, BeginNativeTurn, DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
    DEFAULT_HISTORY_MAX_TEXT_LENGTH, HistoryAddOutcome, HistoryStore, NativeBackgroundCompaction,
    NativeTranscriptStore, PromptExecutionMetadata, StateDb, StateResult, UpdateNativeTurn,
    build_client_message_history_kind, history_client_message_id,
    is_intermediate_assistant_history_kind,
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Map, Value, json};

use crate::tools::{
    CommandArtifact, NativeToolExecutionResult, NativeToolExecutor, ReadHistory, SubagentContext,
    ToolLoopDecision, ToolLoopGuard, native_tool_definitions, paused_error,
};
use crate::{
    BackgroundCompactionConfig, Cancellation, ContextBudget, MiddlewareChannel, MiddlewarePipeline,
    ModelResolver, NativeCapability, NativeChatMessage, NativeCompletionRequest, NativeContentPart,
    NativeContinuationContext, NativeError, NativeImageUrl, NativeIndexedContinuationTurn,
    NativeMessageContent, NativeModelConfig, NativeProviderCapabilities,
    NativeProviderCapabilityStatus, NativeRequestOptions, NativeResult, NativeTextDelta,
    NativeToolDefinition, NativeUsage, ResolveOptions, TokenCalibration, TurnContext,
    complete_native_model,
    context::{format_context_diagnostic, project_messages_with_options},
    plan_background_compaction, project_native_continuation_with_compaction,
    validate_background_compaction_summary,
};

const DEFAULT_MAX_IMAGE_BYTES: usize = 25 * 1024 * 1024;
const DEFAULT_MAX_REQUEST_IMAGE_BYTES: usize = 50 * 1024 * 1024;
const DEFAULT_TURN_TIMEOUT_MS: u64 = 0;
const DEFAULT_REASONING_EFFORT: &str = "high";
const SQLITE_BUSY_RETRY_DELAYS_MS: [u64; 3] = [25, 75, 200];

pub type NativePromptRunOutcome = PromptQueueRunOutcome;

#[derive(Clone)]
pub struct NativePromptRunnerOptions {
    pub db: StateDb,
    pub resolver: ModelResolver,
    pub agent_id: String,
    pub role: String,
    pub history_max_entries_per_session: usize,
    pub history_max_text_length: usize,
    pub turn_timeout: Option<Duration>,
    pub upstream_retry_count: usize,
    pub retry_backoff_ms: Option<Vec<u64>>,
    pub middleware: Option<MiddlewarePipeline>,
    pub middleware_channel: MiddlewareChannel,
    pub workspace_state_dir: Option<std::path::PathBuf>,
    pub workspaces_db_path: Option<std::path::PathBuf>,
    pub background_compaction: BackgroundCompactionConfig,
}

impl NativePromptRunnerOptions {
    pub fn new(db: StateDb, resolver: ModelResolver) -> Self {
        let timeout_ms = std::env::var("ADS_NATIVE_RUNTIME_TURN_TIMEOUT_MS")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_TURN_TIMEOUT_MS);
        Self {
            db,
            resolver,
            agent_id: "codex".to_string(),
            role: "acopilot".to_string(),
            history_max_entries_per_session: DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
            history_max_text_length: DEFAULT_HISTORY_MAX_TEXT_LENGTH,
            turn_timeout: (timeout_ms > 0).then(|| Duration::from_millis(timeout_ms)),
            upstream_retry_count: crate::resolve_transient_model_retry_count(),
            retry_backoff_ms: None,
            middleware: Some(MiddlewarePipeline::core()),
            middleware_channel: MiddlewareChannel::Web,
            workspace_state_dir: None,
            workspaces_db_path: None,
            background_compaction: BackgroundCompactionConfig::from_env(),
        }
    }
}

struct BackgroundCompactionTask {
    run_id: u64,
    cancellation: Cancellation,
    done_rx: tokio::sync::watch::Receiver<bool>,
}

struct BackgroundCompactionCleanupGuard {
    registry: Arc<Mutex<HashMap<String, BackgroundCompactionTask>>>,
    transcript_id: String,
    run_id: u64,
    done_tx: tokio::sync::watch::Sender<bool>,
}

impl Drop for BackgroundCompactionCleanupGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.registry.lock()
            && guard
                .get(&self.transcript_id)
                .is_some_and(|task| task.run_id == self.run_id)
        {
            guard.remove(&self.transcript_id);
        }
        let _ = self.done_tx.send(true);
    }
}

struct BackgroundCompactionJobInput {
    db: StateDb,
    transcript_id: String,
    expected_writer_id: String,
    model: NativeModelConfig,
    capabilities: NativeProviderCapabilities,
    request_options: NativeRequestOptions,
    budget: ContextBudget,
    system_messages: Vec<NativeChatMessage>,
    tools: Vec<NativeToolDefinition>,
    actual_context_used: Option<u64>,
    config: BackgroundCompactionConfig,
}

pub struct NativePromptRunner {
    options: NativePromptRunnerOptions,
    active: Mutex<HashMap<LaneTurnKey, Cancellation>>,
    bg_compactions: Arc<Mutex<HashMap<String, BackgroundCompactionTask>>>,
    bg_compaction_seq: AtomicU64,
}

impl Drop for NativePromptRunner {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.bg_compactions.lock() {
            for (_, task) in guard.drain() {
                task.cancellation.cancel();
            }
        }
    }
}

impl NativePromptRunner {
    pub fn new(options: NativePromptRunnerOptions) -> Self {
        Self {
            options,
            active: Mutex::new(HashMap::new()),
            bg_compactions: Arc::new(Mutex::new(HashMap::new())),
            bg_compaction_seq: AtomicU64::new(1),
        }
    }

    pub fn cancel_background_compaction(&self, transcript_id: &str) {
        if let Ok(mut guard) = self.bg_compactions.lock()
            && let Some(task) = guard.remove(transcript_id)
        {
            task.cancellation.cancel();
        }
    }

    pub async fn wait_for_background_compaction(&self, transcript_id: &str) {
        let rx = self
            .bg_compactions
            .lock()
            .ok()
            .and_then(|guard| guard.get(transcript_id).map(|task| task.done_rx.clone()));
        if let Some(mut rx) = rx {
            let _ = rx.wait_for(|done| *done).await;
        }
    }

    fn history(&self, namespace: &str) -> HistoryStore {
        HistoryStore::new(
            namespace,
            self.options.history_max_entries_per_session,
            self.options.history_max_text_length,
        )
    }

    async fn run_inner(
        &self,
        entry: LaneTurn,
        context: PromptRunContext,
        cancellation: Cancellation,
    ) -> NativeResult<PromptQueueRunOutcome> {
        let payload = entry.payload.clone();
        let text = prompt_text(&payload);
        let workspace_state_dir = self.options.workspace_state_dir.clone().unwrap_or_else(|| {
            self.options
                .db
                .path()
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf()
        });
        let workspace_state_dir_for_images = workspace_state_dir.clone();
        let workspaces_db_path = self
            .options
            .workspaces_db_path
            .clone()
            .unwrap_or_else(|| workspace_state_dir.join("workspaces.db"));
        let workspace_root_for_images = std::path::PathBuf::from(&entry.workspace_root);
        let payload_for_images = payload.clone();
        let images = tokio::task::spawn_blocking(move || {
            decode_images(
                &payload_for_images,
                &workspace_root_for_images,
                &workspace_state_dir_for_images,
                &workspaces_db_path,
            )
        })
        .await
        .map_err(|error| NativeError::Image(format!("Image decode worker failed: {error}")))??;
        if text.is_none()
            && images.is_empty()
            && payload.get("retry_original") != Some(&Value::Bool(true))
        {
            return Err(NativeError::Configuration("payload 不能为空".to_string()));
        }
        let mut user_text = text.unwrap_or_default();
        let mut middleware_context = self.options.middleware.as_ref().map(|_| {
            let turn_id = if entry.client_message_id.is_empty() {
                format!("turn-{}", uuid::Uuid::new_v4())
            } else {
                entry.client_message_id.clone()
            };
            TurnContext {
                turn_id,
                session_id: entry.history_key.clone(),
                workspace_root: entry.workspace_root.clone().into(),
                channel: self.options.middleware_channel,
                prompt: user_text.clone(),
                original_prompt: Some(user_text.clone()),
                metadata: Some(json!({ "authUserId": entry.auth_user_id.clone() })),
            }
        });
        if let Some(pipeline) = self.options.middleware.as_ref() {
            if let Some(context) = middleware_context.as_mut() {
                user_text = pipeline.execute_before_input(context).await;
                pipeline.execute_turn_start(context).await;
            }
        }
        let history_text = entry
            .history_display_text
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| build_history_text(&user_text, images.len()));
        let saved_model = payload
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("auto"));
        let saved_effort = payload
            .get("modelReasoningEffort")
            .or_else(|| payload.get("model_reasoning_effort"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let turn_started_at = entry
            .started_at
            .filter(|value| *value > 0)
            .unwrap_or_else(now_ms);
        let history_kind = build_client_message_history_kind(
            &entry.client_message_id,
            Some(&PromptExecutionMetadata {
                agent_id: payload
                    .get("agentId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| Some(self.options.agent_id.clone())),
                model: saved_model.map(str::to_string),
                model_reasoning_effort: saved_effort.map(str::to_string),
                origin: payload
                    .get("origin")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                turn_started_at: Some(turn_started_at),
                ..PromptExecutionMetadata::default()
            }),
        );
        let history = self.history(&entry.lane_namespace);
        let (persisted_user_ts, prior_indexed) =
            retry_sqlite_busy_cancellable(&cancellation, None, || {
                let connection = self.options.db.connect()?;
                let existing_indexed = history.get_indexed(&connection, &entry.history_key)?;
                let existing_entries: Vec<HistoryEntry> = existing_indexed
                    .iter()
                    .map(|item| item.entry.clone())
                    .collect();
                if !has_persisted_prompt(&existing_entries, &entry.client_message_id) {
                    let entry_ts = entry.created_at.max(1);
                    let outcome = history.add(
                        &connection,
                        &entry.history_key,
                        HistoryEntry {
                            role: "user".to_string(),
                            text: history_text.clone(),
                            ts: entry_ts,
                            kind: Some(history_kind.clone()),
                        },
                    )?;
                    if outcome == HistoryAddOutcome::Invalid {
                        return Err(NativeError::Configuration(
                            "Queued prompt history could not be persisted".to_string(),
                        ));
                    }
                    Ok((Some(entry_ts), existing_indexed))
                } else {
                    history.update_prompt_execution_metadata(
                        &connection,
                        &entry.history_key,
                        &entry.client_message_id,
                        &PromptExecutionMetadata {
                            agent_id: payload
                                .get("agentId")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                .or_else(|| Some(self.options.agent_id.clone())),
                            model: saved_model.map(str::to_string),
                            model_reasoning_effort: saved_effort.map(str::to_string),
                            turn_started_at: Some(turn_started_at),
                            ..PromptExecutionMetadata::default()
                        },
                    )?;
                    Ok((None, existing_indexed))
                }
            })
            .await?;
        if let Some(entry_ts) = persisted_user_ts {
            context.emit(json!({
                "type": "user",
                "clientMessageId": entry.client_message_id,
                "text": history_text,
                "ts": entry_ts,
                "eventId": format!("user:{}", entry.client_message_id),
                "kind": history_kind,
            }));
        }

        context.emit(json!({
            "type": "in_flight",
            "inFlight": true,
            "clientMessageId": entry.client_message_id,
            "startedAt": turn_started_at,
        }));

        let resolve_options = ResolveOptions {
            owner: entry.auth_user_id.clone(),
            model: saved_model.map(str::to_string),
            require_owner_credentials: false,
        };
        let model = match retry_sqlite_busy_cancellable(&cancellation, None, || {
            self.options.resolver.resolve(&resolve_options)
        })
        .await
        {
            Ok(model) => model,
            Err(error) => {
                let is_cancelled = matches!(error, NativeError::Cancelled);
                let message = if is_cancelled {
                    "已中断，输出可能不完整".to_string()
                } else {
                    error.to_string()
                };
                if let (Some(pipeline), Some(context)) = (
                    self.options.middleware.as_ref(),
                    middleware_context.as_ref(),
                ) {
                    pipeline.execute_turn_error(context, &message).await;
                }
                let outcome = if is_cancelled { "stopped" } else { "failed" };
                let (completed_at, elapsed_ms) = self
                    .record_terminal_timing(&entry, turn_started_at, outcome)
                    .await?;
                self.add_error_history(&entry, &message).await?;
                let code = if is_cancelled {
                    "turn_cancelled"
                } else if matches!(error, NativeError::Storage(_)) {
                    "native_runtime_error"
                } else {
                    "native_runtime_configuration_error"
                };
                context.emit(json!({
                    "type": "error",
                    "clientMessageId": entry.client_message_id,
                    "message": message,
                    "aborted": is_cancelled,
                    "outcome": outcome,
                    "startedAt": turn_started_at,
                    "completedAt": completed_at,
                    "elapsedMs": elapsed_ms,
                    "ts": completed_at,
                    "errorInfo": {
                        "code": code,
                        "retryable": error.is_transient(),
                        "needsReset": false,
                    }
                }));
                return Ok(PromptQueueRunOutcome::failure(message));
            }
        };
        let capabilities = model.capabilities;
        if let Err(error) = capabilities.require_supported(NativeCapability::Streaming, None) {
            return self
                .fail_preflight(
                    &entry,
                    &context,
                    middleware_context.as_ref(),
                    turn_started_at,
                    error.to_string(),
                )
                .await;
        }
        if let Err(error) = capabilities.require_supported(NativeCapability::ToolCalls, None) {
            return self
                .fail_preflight(
                    &entry,
                    &context,
                    middleware_context.as_ref(),
                    turn_started_at,
                    error.to_string(),
                )
                .await;
        }
        let mut request_options = model.options.clone();
        if let Some(effort) = saved_effort {
            request_options.reasoning_effort = Some(effort.to_string());
        }
        if request_options.reasoning_effort.is_none() {
            request_options.reasoning_effort = Some(DEFAULT_REASONING_EFFORT.to_string());
        }
        let budget = ContextBudget::new(model.context_window, request_options.max_tokens);
        request_options.max_tokens = Some(budget.reserved_tokens);

        let transcript_id = self.resolve_transcript_id(&entry, &cancellation).await?;
        self.cancel_background_compaction(&transcript_id);
        let writer_id = format!("native-rust-{}", uuid::Uuid::new_v4());
        let turn_id = format!("turn-{}", uuid::Uuid::new_v4());
        self.claim_transcript(&transcript_id, &writer_id, &cancellation)
            .await?;
        let continuation = self
            .load_continuation(&transcript_id, &writer_id, &cancellation)
            .await?;
        let prior_turn_count = continuation.total_turns;
        let applied_compaction = continuation.applied_compaction.clone();
        let required_recent_turns = continuation.pending_turns.saturating_add(1);
        let system_prompt = self.system_prompt(&entry)?;
        let native_wm_key =
            ads_state::build_native_handoff_watermark_key(&entry.history_key, &transcript_id);
        let saved_watermark = retry_sqlite_busy_cancellable(&cancellation, None, || {
            let connection = self.options.db.connect()?;
            Ok(ads_state::load_context_handoff_watermark(
                &connection,
                &native_wm_key,
            )?)
        })
        .await?;
        let is_fresh_native = continuation.messages.is_empty();
        let handoff_decision = ads_runtime::decide_handoff_mode(
            is_fresh_native,
            Some(&transcript_id),
            saved_watermark.as_ref(),
            &prior_indexed,
            &entry.client_message_id,
            &self.options.agent_id,
        );
        let (handoff_plan, handoff_snapshot_path) =
            ads_runtime::build_context_handoff_with_snapshot(
                &ads_runtime::ContextHandoffBuildInput {
                    decision: handoff_decision,
                    entries: &prior_indexed,
                    current_client_message_id: &entry.client_message_id,
                    current_user_text: &user_text,
                    current_image_count: images.len(),
                    target_runtime_id: &self.options.agent_id,
                    token_cap: ads_runtime::resolve_handoff_token_cap(),
                    target_context_window: Some(budget.input_budget()),
                    omitted_snapshot_path: None,
                },
                Some(workspace_state_dir.as_path()),
                &entry.history_key,
            );
        let llm_user_text =
            ads_runtime::compose_prompt_with_handoff(&user_text, handoff_plan.as_ref());
        let build_user_msg = |text: &str, imgs: &[NativeContentPart]| {
            NativeChatMessage::user(if imgs.is_empty() {
                NativeMessageContent::Text(text.to_string())
            } else {
                let mut parts = Vec::new();
                if !text.is_empty() {
                    parts.push(NativeContentPart::Text {
                        text: text.to_string(),
                    });
                }
                parts.extend(imgs.iter().cloned());
                NativeMessageContent::Parts(parts)
            })
        };
        let clean_user_message = build_user_msg(&user_text, &images);
        let user_message = build_user_msg(&llm_user_text, &images);
        let mut current_messages = Vec::new();
        let mut system_messages = Vec::new();
        if let Some(system_prompt) = system_prompt {
            let system_message = NativeChatMessage::system(system_prompt);
            system_messages.push(system_message.clone());
            current_messages.push(system_message);
        }
        current_messages.extend(continuation.messages);
        current_messages.push(user_message.clone());
        if current_messages.iter().any(NativeChatMessage::has_image) {
            if let Err(error) = capabilities.require_supported(
                NativeCapability::ImageInput,
                Some("select an image-capable model or remove the images"),
            ) {
                return self
                    .fail_preflight(
                        &entry,
                        &context,
                        middleware_context.as_ref(),
                        turn_started_at,
                        error.to_string(),
                    )
                    .await;
            }
        }
        let mut turn_messages = vec![user_message.clone()];
        let mut turn_entries = vec![json!({ "kind": "message", "message": clean_user_message })];
        self.begin_turn(
            &transcript_id,
            &turn_id,
            &writer_id,
            &turn_messages,
            &Value::Array(turn_entries.clone()),
            &model.provider,
            &model.model,
            request_options.reasoning_effort.as_deref(),
            &cancellation,
        )
        .await?;
        self.record_native_session_index(
            &entry,
            &transcript_id,
            &history_text,
            &history_text,
            turn_started_at,
        )
        .await;
        if let Some(applied) = applied_compaction.as_ref() {
            context.emit(json!({
                "type": "context",
                "id": format!("{turn_id}-bg-compaction"),
                "text": format!(
                    "Applied background context summary covering {} earlier turn(s) (est. {} -> {} tokens).",
                    applied.covered_turn_count,
                    applied.source_estimated_tokens,
                    applied.summary_estimated_tokens,
                ),
                "ts": now_ms(),
            }));
        }

        let history_db = self.options.db.clone();
        let history_transcript_id = transcript_id.clone();
        let read_history: Option<ReadHistory> = Some(Arc::new(move |after, offset| {
            let connection = history_db.connect().map_err(|error| error.to_string())?;
            NativeTranscriptStore::new(&connection, &[])
                .read_history(&history_transcript_id, after, offset)
                .map_err(|error| error.to_string())
        }));
        let turn_deadline = self
            .options
            .turn_timeout
            .filter(|timeout| !timeout.is_zero())
            .map(|timeout| tokio::time::Instant::now() + timeout);
        let subagent_context = SubagentContext {
            workspace_root: entry.workspace_root.clone().into(),
            model: model.clone(),
            request_options: request_options.clone(),
            agent_id: self.options.agent_id.clone(),
            client_message_id: entry.client_message_id.clone(),
            prompt_context: context.clone(),
            cancellation: cancellation.clone(),
            turn_deadline,
            upstream_retry_count: self.options.upstream_retry_count,
            retry_backoff_ms: self.options.retry_backoff_ms.clone(),
            middleware: self
                .options
                .middleware
                .clone()
                .zip(middleware_context.clone()),
        };
        let tool_executor = match NativeToolExecutor::new(
            entry.workspace_root.clone().into(),
            vec![model.api_key.clone()],
            cancellation.clone(),
            read_history,
        ) {
            Ok(executor) => {
                let mut executor = executor.with_subagent(subagent_context);
                if let Some(snapshot_path) = handoff_snapshot_path.as_ref() {
                    executor = executor.with_allowed_readonly_file(snapshot_path.clone());
                }
                let executor = match (self.options.middleware.clone(), middleware_context.clone()) {
                    (Some(pipeline), Some(context)) => executor.with_middleware(pipeline, context),
                    _ => executor,
                };
                Arc::new(executor)
            }
            Err(error) => {
                let message = redact_secret(&error.to_string(), &model.api_key);
                self.fail_turn(
                    &transcript_id,
                    &turn_id,
                    &writer_id,
                    &turn_messages,
                    &Value::Array(turn_entries.clone()),
                    NativeTranscriptTurnStatus::Failed,
                    &message,
                )
                .await;
                let (completed_at, elapsed_ms) = self
                    .record_terminal_timing(&entry, turn_started_at, "failed")
                    .await?;
                self.add_error_history(&entry, &message).await?;
                context.emit(json!({
                    "type": "error",
                    "clientMessageId": entry.client_message_id,
                    "message": message,
                    "aborted": false,
                    "outcome": "failed",
                    "startedAt": turn_started_at,
                    "completedAt": completed_at,
                    "elapsedMs": elapsed_ms,
                    "ts": completed_at,
                    "errorInfo": {
                        "code": "native_runtime_configuration_error",
                        "retryable": false,
                        "needsReset": false,
                    }
                }));
                return Ok(PromptQueueRunOutcome::failure(message));
            }
        };
        let tools = native_tool_definitions();
        let mut response_text = String::new();
        let mut usage: Option<NativeUsage> = None;
        let mut last_context_used: Option<u64> = None;
        let mut loop_guard = ToolLoopGuard::new();
        let mut item_id = format!("{turn_id}-message-0");
        let mut assistant_phases: Vec<(String, String)> = Vec::new();
        let mut emitted_assistant_items: HashMap<String, String> = HashMap::new();
        let active_stream_text = Arc::new(Mutex::new(String::new()));
        let mut token_calibration: Option<TokenCalibration> = None;
        let mut command_frames = HashMap::new();
        let loop_result: NativeResult<()> = async {
            for round in 0usize.. {
                cancellation.check()?;
                let projection = project_messages_with_options(
                    &current_messages,
                    &tools,
                    &budget,
                    token_calibration,
                    required_recent_turns,
                )?;
                if projection.compacted {
                    context.emit(json!({
                        "type": "context",
                        "id": format!("{turn_id}-context-projection"),
                        "text": format_context_diagnostic(&projection.diagnostic),
                        "ts": now_ms(),
                    }));
                }
                item_id = format!("{turn_id}-message-{round}");
                active_stream_text.lock().expect("active stream text").clear();
                let streamed_final = Arc::new(AtomicBool::new(false));
                let make_delta = {
                    let delta_context = context.clone();
                    let delta_client_message_id = entry.client_message_id.clone();
                    let delta_item_id = item_id.clone();
                    let delta_executor = Arc::clone(&tool_executor);
                    let streamed_final = Arc::clone(&streamed_final);
                    let active_stream_text = Arc::clone(&active_stream_text);
                    move |emitted: Arc<AtomicBool>| -> NativeTextDelta {
                        let delta_context = delta_context.clone();
                        let delta_client_message_id = delta_client_message_id.clone();
                        let delta_item_id = delta_item_id.clone();
                        let delta_executor = Arc::clone(&delta_executor);
                        let streamed_final = Arc::clone(&streamed_final);
                        let active_stream_text = Arc::clone(&active_stream_text);
                        let previous = Arc::new(Mutex::new(String::new()));
                        Arc::new(move |snapshot: &str| {
                            if !delta_executor.pending_command_ids().is_empty() {
                                return;
                            }
                            let mut previous = previous.lock().expect("delta lock");
                            if !snapshot.starts_with(previous.as_str()) {
                                return;
                            }
                            let delta = snapshot[previous.len()..].to_string();
                            *previous = snapshot.to_string();
                            if !delta.is_empty() {
                                emitted.store(true, Ordering::SeqCst);
                                streamed_final.store(true, Ordering::SeqCst);
                                active_stream_text
                                    .lock()
                                    .expect("active stream text")
                                    .push_str(&delta);
                                delta_context.emit(json!({
                                    "type": "delta",
                                    "clientMessageId": delta_client_message_id,
                                    "delta": delta,
                                    "assistantItemId": delta_item_id,
                                    "ts": now_ms(),
                                }));
                            }
                        })
                    }
                };
                let request = NativeCompletionRequest {
                    wire_api: model.wire_api,
                    base_url: model.base_url.clone(),
                    api_key: model.api_key.clone(),
                    model: model.model.clone(),
                    messages: projection.messages,
                    tools: tools.clone(),
                    streaming: true,
                    output_schema: None,
                    options: request_options.clone(),
                };
                let mut completion = self
                    .complete_with_retry(
                        &request,
                        &cancellation,
                        &context,
                        turn_deadline,
                        true,
                        |emitted| Some(make_delta(emitted)),
                    )
                    .await?;
                cancellation.check()?;
                if capabilities.parallel_tool_calls
                    != NativeProviderCapabilityStatus::Supported
                    && completion.tool_calls.len() > 1
                {
                    return Err(NativeError::Capability(format!(
                        "provider returned {} parallel tool calls while parallel tool calls are unsupported",
                        completion.tool_calls.len()
                    )));
                }
                if let Some(round_usage) = completion.usage.as_ref() {
                    if let Some(actual_input_tokens) = round_usage.input_tokens
                        && projection.estimated_tokens > 0
                    {
                        token_calibration = Some(TokenCalibration {
                            estimated_input_tokens: projection.estimated_tokens,
                            actual_input_tokens,
                        });
                    }
                    let round_context_used = round_usage.latest_round_context_tokens();
                    if let Some(used) = round_context_used {
                        last_context_used = Some(used);
                        context.emit(json!({
                            "type": "usage",
                            "clientMessageId": entry.client_message_id,
                            "agentId": self.options.agent_id,
                            "used": used,
                            "size": budget.context_window,
                            "model": model.model,
                            "ts": now_ms(),
                        }));
                    }
                    let mut recorded_usage = round_usage.clone();
                    recorded_usage.context_used = round_context_used;
                    recorded_usage.context_size =
                        round_context_used.map(|_| budget.context_window);
                    if let Some(total) = usage.as_mut() {
                        total.merge(&recorded_usage);
                    } else {
                        usage = Some(recorded_usage);
                    }
                }
                if completion.tool_calls.is_empty()
                    && let Some(pending) = tool_executor.pending_command_ids().first()
                {
                    completion.text.clear();
                    completion.native_responses = None;
                    completion.tool_calls = vec![crate::NativeToolCall::new(
                        format!("wait-{}", uuid::Uuid::new_v4()),
                        "wait_command",
                        json!({ "session_id": pending }).to_string(),
                    )];
                }
                let visible_tool_round_text = streamed_final.load(Ordering::SeqCst);
                let mut assistant_message = NativeChatMessage::assistant(
                    if completion.tool_calls.is_empty() || visible_tool_round_text {
                        completion.text.clone()
                    } else {
                        String::new()
                    },
                    completion.tool_calls.clone(),
                );
                assistant_message.native_responses = completion.native_responses.clone();
                if completion.tool_calls.is_empty() {
                    active_stream_text.lock().expect("active stream text").clear();
                    response_text = completion.text.clone();
                    if !completion.text.is_empty() && !visible_tool_round_text {
                        context.emit(json!({
                            "type": "delta",
                            "clientMessageId": entry.client_message_id,
                            "delta": completion.text,
                            "assistantItemId": item_id,
                            "ts": now_ms(),
                        }));
                    }
                    assistant_message.content =
                        Some(crate::NativeMessageContent::Text(completion.text));
                    current_messages.push(assistant_message.clone());
                    turn_messages.push(assistant_message.clone());
                    turn_entries.push(json!({ "kind": "message", "message": assistant_message }));
                    break;
                }
                // Preserve intermediate prose only when it was actually streamed as visible
                // assistant text (e.g. Responses API visible messages before a tool/subagent
                // call). Chat API tool-call rounds intentionally withhold unstreamed content
                // so internal chain-of-thought reasoning is never leaked into chat history.
                let intermediate_text = if visible_tool_round_text {
                    completion.text.trim().to_string()
                } else {
                    String::new()
                };
                active_stream_text.lock().expect("active stream text").clear();
                if !intermediate_text.is_empty() {
                    let phase_ts = now_ms();
                    retry_sqlite_busy(|| {
                        let connection = self.options.db.connect()?;
                        history.upsert_assistant_phase(
                            &connection,
                            &entry.history_key,
                            &entry.client_message_id,
                            &item_id,
                            &intermediate_text,
                            phase_ts,
                            false,
                        )?;
                        Ok(())
                    })
                    .await?;
                    emitted_assistant_items.insert(item_id.clone(), intermediate_text.clone());
                    context.emit(json!({
                        "type": "assistant_item",
                        "clientMessageId": entry.client_message_id,
                        "assistantItemId": item_id,
                        "assistantItemText": intermediate_text,
                        "terminal": false,
                        "ts": phase_ts,
                    }));
                    context.emit(json!({
                        "type": "phase_complete",
                        "phase": "assistant",
                        "ts": phase_ts,
                    }));
                    assistant_phases.push((item_id.clone(), intermediate_text));
                }
                current_messages.push(assistant_message.clone());
                turn_messages.push(assistant_message.clone());
                let assistant_entry = json!({ "kind": "message", "message": assistant_message });
                turn_entries.push(assistant_entry.clone());
                self.checkpoint_turn(
                    &transcript_id,
                    &turn_id,
                    &writer_id,
                    &[assistant_message],
                    &[assistant_entry],
                    usage.as_ref(),
                    &cancellation,
                    turn_deadline,
                )
                .await?;

                let mut loop_pause: Option<String> = None;
                let mut loop_warnings = Vec::new();
                for call in completion.tool_calls {
                    cancellation.check()?;
                    let command_cwd = command_cwd_for_call(&call, Path::new(&entry.workspace_root));
                    let started_command = command_start(&call, &command_cwd);
                    if let Some(command) = started_command.as_ref() {
                        command_frames.insert(command.id.clone(), command.frame_allowed);
                        emit_command_event(&context, command);
                    }
                    let mut result = if loop_pause.is_some() {
                        NativeToolExecutionResult {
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
                        }
                    } else {
                        match tool_executor.execute(&call).await {
                            Ok(result) => result,
                            Err(NativeError::Cancelled) => return Err(NativeError::Cancelled),
                            Err(error) => tool_failure_result(
                                &call,
                                &redact_secret(&error.to_string(), &model.api_key),
                                started_command.as_ref(),
                            ),
                        }
                    };
                    if let Some(command) = result.command.as_mut() {
                        command.frame_allowed = started_command
                            .as_ref()
                            .is_some_and(|started| started.frame_allowed)
                            || command_frames
                                .get(&command.id)
                                .copied()
                                .unwrap_or(false);
                        if command.frame_allowed {
                            command_frames.insert(command.id.clone(), true);
                        }
                    }
                    cancellation.check()?;
                    if loop_pause.is_none() {
                        let loop_result = result.loop_result.as_deref().unwrap_or(&result.output);
                        match loop_guard.observe(
                            &call.function.name,
                            &call.function.arguments,
                            loop_result,
                            result.failed,
                            result.state_version.as_deref(),
                            result.poll,
                        ) {
                            ToolLoopDecision::Warn(reason) => loop_warnings.push(reason),
                            ToolLoopDecision::Pause(reason) if loop_warnings.is_empty() => {
                                loop_pause = Some(reason);
                            }
                            ToolLoopDecision::Pause(_) | ToolLoopDecision::Allow => {}
                        }
                    }
                    let tool_message = NativeChatMessage::tool(call.id.clone(), result.output.clone());
                    current_messages.push(tool_message.clone());
                    turn_messages.push(tool_message.clone());
                    let mut new_entries = Vec::new();
                    if let Some(command) = result
                        .command
                        .as_ref()
                        .filter(|command| command.status != "in_progress")
                        .filter(|command| command.frame_allowed)
                    {
                        new_entries.push(command_entry(call.id.as_str(), command));
                    }
                    if !result.changed_files.is_empty() {
                        new_entries.push(json!({
                            "kind": "file_change",
                            "toolCallId": call.id,
                            "changes": result.changed_files,
                        }));
                    }
                    let tool_entry = json!({ "kind": "message", "message": tool_message });
                    new_entries.push(tool_entry);
                    turn_entries.extend(new_entries.iter().cloned());
                    self.checkpoint_turn(
                        &transcript_id,
                        &turn_id,
                        &writer_id,
                        &[tool_message],
                        &new_entries,
                        usage.as_ref(),
                        &cancellation,
                        turn_deadline,
                    )
                    .await?;
                    if let Some(command) = result.command.as_ref() {
                        emit_command_event(&context, command);
                    }
                }
                if let Some(reason) = loop_pause {
                    return Err(NativeError::ToolLoopPaused(paused_error(&reason)));
                }
                if !loop_warnings.is_empty() {
                    let warning = NativeChatMessage::assistant(
                        format!("[Runtime warning] {}", loop_warnings.join(" ")),
                        Vec::new(),
                    );
                    current_messages.push(warning.clone());
                    turn_messages.push(warning.clone());
                    let warning_entry = json!({ "kind": "message", "message": warning });
                    turn_entries.push(warning_entry.clone());
                    self.checkpoint_turn(
                        &transcript_id,
                        &turn_id,
                        &writer_id,
                        &[warning],
                        &[warning_entry],
                        usage.as_ref(),
                        &cancellation,
                        turn_deadline,
                    )
                    .await?;
                    context.emit(json!({
                        "type": "context",
                        "id": format!("{turn_id}-loop-{round}"),
                        "text": loop_warnings.join(" "),
                        "ts": now_ms(),
                    }));
                }

                let history_hint = "Earlier evidence is available through read_execution_history from after=0, offset=0. Never replay tools to recover history.";
                let summary_usage = Arc::new(Mutex::new(None::<NativeUsage>));
                let summary_usage_handle = Arc::clone(&summary_usage);
                let compacted = crate::compact_execution(
                    &turn_messages,
                    &tools,
                    &budget,
                    history_hint,
                    |messages| {
                        let mut summary_options = request_options.clone();
                        summary_options.max_tokens =
                            Some(4_096_u64.min(budget.reserved_tokens));
                        let summary_cancellation = cancellation.clone();
                        let request = NativeCompletionRequest {
                            wire_api: model.wire_api,
                            base_url: model.base_url.clone(),
                            api_key: model.api_key.clone(),
                            model: model.model.clone(),
                            messages,
                            tools: Vec::new(),
                            streaming: capabilities.non_streaming
                                != NativeProviderCapabilityStatus::Supported,
                            output_schema: None,
                            options: summary_options,
                        };
                        let context_ref = &context;
                        async move {
                            let summary = self
                                .complete_with_retry(
                                    &request,
                                    &summary_cancellation,
                                    context_ref,
                                    turn_deadline,
                                    true,
                                    |_| None,
                                )
                                .await?;
                            summary_cancellation.check()?;
                            if let Some(round_usage) = summary.usage.as_ref() {
                                let mut captured =
                                    summary_usage_handle.lock().expect("summary usage");
                                if let Some(total) = captured.as_mut() {
                                    total.merge(round_usage);
                                } else {
                                    *captured = Some(round_usage.clone());
                                }
                            }
                            Ok(summary)
                        }
                    },
                )
                .await?;
                if let Some(mut summary_usage) =
                    summary_usage.lock().expect("summary usage").take()
                {
                    // Compaction summarization is a side call on a prefix and must not overwrite
                    // the main conversation's latest-round context occupancy snapshot.
                    summary_usage.context_used = None;
                    summary_usage.context_size = None;
                    if let Some(total) = usage.as_mut() {
                        total.merge(&summary_usage);
                    } else {
                        usage = Some(summary_usage);
                    }
                }
                if let Some(compacted) = compacted {
                    let projected = serde_json::to_value(&compacted)
                        .map_err(|error| NativeError::malformed(error.to_string()))?;
                    self.save_projection(
                        &transcript_id,
                        &turn_id,
                        &writer_id,
                        &projected,
                        &cancellation,
                        turn_deadline,
                    )
                    .await?;
                    let preceding_len = current_messages
                        .len()
                        .saturating_sub(turn_messages.len())
                        .min(current_messages.len());
                    current_messages.truncate(preceding_len);
                    current_messages.extend(compacted.iter().cloned());
                    turn_messages.clear();
                    turn_messages.extend(compacted);
                    turn_entries.clear();
                    self.checkpoint_turn(
                        &transcript_id,
                        &turn_id,
                        &writer_id,
                        &[],
                        &[],
                        usage.as_ref(),
                        &cancellation,
                        turn_deadline,
                    )
                    .await?;
                    context.emit(json!({
                        "type": "context",
                        "id": format!("{turn_id}-compact-{round}"),
                        "text": "Execution context summarized; completed tool evidence was preserved without replay.",
                        "ts": now_ms(),
                    }));
                }
            }
            Ok(())
        }
        .await;
        tool_executor.dispose().await;
        if let Err(error) = loop_result {
            let status = match error {
                NativeError::Cancelled => NativeTranscriptTurnStatus::Cancelled,
                NativeError::TimedOut | NativeError::ToolLoopPaused(_) => {
                    NativeTranscriptTurnStatus::Interrupted
                }
                _ => NativeTranscriptTurnStatus::Failed,
            };
            self.fail_turn(
                &transcript_id,
                &turn_id,
                &writer_id,
                &turn_messages,
                &Value::Array(turn_entries),
                status,
                &error.to_string(),
            )
            .await;
            let message = if status == NativeTranscriptTurnStatus::Cancelled {
                "已中断，输出可能不完整".to_string()
            } else {
                redact_secret(&error.to_string(), &model.api_key)
            };
            if let (Some(pipeline), Some(middleware_context)) = (
                self.options.middleware.as_ref(),
                middleware_context.as_ref(),
            ) {
                pipeline
                    .execute_turn_error(middleware_context, &message)
                    .await;
            }
            let is_cancelled = status == NativeTranscriptTurnStatus::Cancelled;
            let outcome = if is_cancelled { "stopped" } else { "failed" };
            let (completed_at, elapsed_ms) = self
                .record_terminal_timing(&entry, turn_started_at, outcome)
                .await?;
            let partial_stream = active_stream_text
                .lock()
                .expect("active stream text")
                .trim()
                .to_string();
            if !partial_stream.is_empty() && !assistant_phases.iter().any(|(id, _)| id == &item_id)
            {
                let _ = retry_sqlite_busy(|| {
                    let connection = self.options.db.connect()?;
                    history.upsert_assistant_phase(
                        &connection,
                        &entry.history_key,
                        &entry.client_message_id,
                        &item_id,
                        &partial_stream,
                        completed_at,
                        false,
                    )?;
                    Ok(())
                })
                .await;
                context.emit(json!({
                    "type": "assistant_item",
                    "clientMessageId": entry.client_message_id,
                    "assistantItemId": item_id,
                    "assistantItemText": partial_stream,
                    "terminal": false,
                    "ts": completed_at,
                }));
                context.emit(json!({
                    "type": "phase_complete",
                    "phase": "assistant",
                    "ts": completed_at,
                }));
            }
            self.add_error_history(&entry, &message).await?;
            context.emit(json!({
                "type": "error",
                "clientMessageId": entry.client_message_id,
                "message": message,
                "aborted": is_cancelled,
                "outcome": outcome,
                "startedAt": turn_started_at,
                "completedAt": completed_at,
                "elapsedMs": elapsed_ms,
                "ts": completed_at,
                "errorInfo": {
                    "code": if is_cancelled {
                        "turn_cancelled"
                    } else {
                        "native_runtime_error"
                    },
                    "retryable": error.is_transient(),
                    "needsReset": false,
                }
            }));
            return Ok(PromptQueueRunOutcome::failure(message));
        }
        let raw_output = response_text.trim().to_string();
        let state_dir = self
            .options
            .db
            .path()
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        let mut all_directive_results: Vec<String> = Vec::new();
        let mut cleaned_phases: Vec<(String, String)> = Vec::new();
        for (phase_id, phase_text) in assistant_phases {
            all_directive_results.extend(crate::directives::execute_tool_directives_in(
                state_dir,
                &entry.workspace_root,
                &phase_text,
            ));
            let cleaned = crate::strip_tool_directives(&phase_text);
            if !cleaned.is_empty() {
                cleaned_phases.push((phase_id, cleaned));
            }
        }
        if !raw_output.is_empty() {
            all_directive_results.extend(crate::directives::execute_tool_directives_in(
                state_dir,
                &entry.workspace_root,
                &raw_output,
            ));
            let cleaned_final = crate::strip_tool_directives(&raw_output);
            if !cleaned_final.is_empty() {
                cleaned_phases.push((item_id.clone(), cleaned_final));
            }
        }
        let combined_prose = cleaned_phases
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        if let (Some(pipeline), Some(middleware_context)) = (
            self.options.middleware.as_ref(),
            middleware_context.as_ref(),
        ) {
            pipeline
                .execute_after_output(middleware_context, &combined_prose)
                .await;
        }
        if !all_directive_results.is_empty() {
            let summary = all_directive_results.join("\n");
            if let Some((_, last_text)) = cleaned_phases.last_mut() {
                if last_text.trim().is_empty() {
                    *last_text = summary;
                } else {
                    *last_text = format!("{last_text}\n\n{summary}").trim().to_string();
                }
            } else {
                cleaned_phases.push((item_id.clone(), summary));
            }
        }
        let output = if all_directive_results.is_empty() {
            combined_prose
        } else if combined_prose.is_empty() {
            all_directive_results.join("\n")
        } else {
            [
                combined_prose.as_str(),
                "",
                &all_directive_results.join("\n"),
            ]
            .join("\n")
            .trim()
            .to_string()
        };
        let emitted_phases = if cleaned_phases.is_empty() {
            vec![(item_id.clone(), output.clone())]
        } else {
            cleaned_phases
        };
        let usage = usage
            .as_ref()
            .and_then(|usage| serde_json::to_value(usage).ok());
        self.finish_turn(
            &transcript_id,
            &turn_id,
            &writer_id,
            NativeTranscriptTurnStatus::Completed,
            &turn_messages,
            &Value::Array(turn_entries),
            usage.as_ref(),
            None,
        )
        .await?;
        let effective_effort = request_effort(&model, saved_effort);
        let turn_completed_at = now_ms().max(turn_started_at);
        let elapsed_ms = turn_completed_at.saturating_sub(turn_started_at);
        self.record_native_session_index(
            &entry,
            &transcript_id,
            &history_text,
            &history_text,
            turn_completed_at,
        )
        .await;
        retry_sqlite_busy(|| {
            let connection = self.options.db.connect()?;
            history.update_prompt_execution_metadata(
                &connection,
                &entry.history_key,
                &entry.client_message_id,
                &PromptExecutionMetadata {
                    effective_agent_id: Some(self.options.agent_id.clone()),
                    effective_model: Some(model.model.clone()),
                    effective_model_reasoning_effort: effective_effort.map(str::to_string),
                    turn_started_at: Some(turn_started_at),
                    turn_completed_at: Some(turn_completed_at),
                    turn_outcome: Some("completed".to_string()),
                    ..PromptExecutionMetadata::default()
                },
            )?;
            let non_empty: Vec<&(String, String)> = emitted_phases
                .iter()
                .filter(|(_, text)| !text.trim().is_empty())
                .collect();
            if !non_empty.is_empty() {
                let last_idx = non_empty.len() - 1;
                for (idx, (phase_id, phase_text)) in non_empty.iter().enumerate() {
                    history.upsert_assistant_phase(
                        &connection,
                        &entry.history_key,
                        &entry.client_message_id,
                        phase_id,
                        phase_text,
                        turn_completed_at,
                        idx == last_idx,
                    )?;
                }
            } else if !output.is_empty() {
                history.add(
                    &connection,
                    &entry.history_key,
                    HistoryEntry {
                        role: "ai".to_string(),
                        text: output.clone(),
                        ts: turn_completed_at,
                        kind: None,
                    },
                )?;
            }
            let latest_history_id = history
                .latest_entry_id(&connection, &entry.history_key)?
                .unwrap_or(0);
            ads_state::save_context_handoff_watermark(
                &connection,
                &native_wm_key,
                &ads_state::ContextHandoffWatermark {
                    session_id: transcript_id.clone(),
                    last_seen_history_id: latest_history_id,
                    last_context_used,
                    last_context_size: Some(budget.context_window),
                    last_model: Some(model.model.clone()),
                    updated_at: turn_completed_at,
                },
            )?;
            if last_context_used.is_some() {
                let _ = ads_state::save_session_context_usage(
                    &connection,
                    "native",
                    &transcript_id,
                    &ads_state::SessionContextUsageSnapshot {
                        used: last_context_used,
                        size: Some(budget.context_window),
                        model: Some(model.model.clone()),
                        updated_at: turn_completed_at,
                    },
                );
            }
            Ok(())
        })
        .await?;
        let last_emitted_idx = emitted_phases.len().saturating_sub(1);
        for (idx, (phase_id, phase_text)) in emitted_phases.iter().enumerate() {
            if emitted_assistant_items
                .get(phase_id)
                .is_some_and(|emitted| emitted == phase_text)
            {
                continue;
            }
            context.emit(json!({
                "type": "assistant_item",
                "clientMessageId": entry.client_message_id,
                "assistantItemId": phase_id,
                "assistantItemText": phase_text,
                "terminal": idx == last_emitted_idx,
                "ts": turn_completed_at,
            }));
        }
        context.emit(json!({
            "type": "phase_complete",
            "phase": "assistant",
            "ts": turn_completed_at,
        }));
        context.emit(result_event(
            &entry.client_message_id,
            &output,
            &emitted_phases,
            &self.options.agent_id,
            &model.model,
            effective_effort,
            turn_started_at,
            turn_completed_at,
            elapsed_ms,
        ));
        let prior_covered = applied_compaction
            .as_ref()
            .map(|compaction| compaction.covered_turn_count)
            .unwrap_or(0);
        self.maybe_schedule_background_compaction(
            &entry,
            &transcript_id,
            &writer_id,
            &model,
            capabilities,
            &request_options,
            &budget,
            &system_messages,
            &current_messages,
            &tools,
            last_context_used,
            prior_turn_count,
            prior_covered,
        );
        Ok(PromptQueueRunOutcome::success())
    }

    #[allow(clippy::too_many_arguments)]
    fn maybe_schedule_background_compaction(
        &self,
        entry: &LaneTurn,
        transcript_id: &str,
        expected_writer_id: &str,
        model: &NativeModelConfig,
        capabilities: NativeProviderCapabilities,
        request_options: &NativeRequestOptions,
        budget: &ContextBudget,
        system_messages: &[NativeChatMessage],
        current_messages: &[NativeChatMessage],
        tools: &[NativeToolDefinition],
        last_context_used: Option<u64>,
        prior_turn_count: usize,
        prior_covered: usize,
    ) {
        let config = self.options.background_compaction.clone();
        if !config.enabled || entry.kind == LaneTurnKind::Scheduler {
            return;
        }
        let total_turns_after = prior_turn_count.saturating_add(1);
        let keep_recent = config.keep_recent_turns.max(1);
        if total_turns_after.saturating_sub(keep_recent) <= prior_covered {
            return;
        }
        let estimated_effective = crate::estimate_request_tokens(current_messages, tools);
        let pressure = estimated_effective.max(last_context_used.unwrap_or(0));
        if pressure < config.trigger_target_tokens(budget) {
            return;
        }

        let run_id = self.bg_compaction_seq.fetch_add(1, Ordering::Relaxed);
        let bg_cancel = Cancellation::new();
        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
        if let Ok(mut guard) = self.bg_compactions.lock() {
            if let Some(previous) = guard.insert(
                transcript_id.to_string(),
                BackgroundCompactionTask {
                    run_id,
                    cancellation: bg_cancel.clone(),
                    done_rx,
                },
            ) {
                previous.cancellation.cancel();
            }
        }
        let registry = Arc::clone(&self.bg_compactions);
        let job = BackgroundCompactionJobInput {
            db: self.options.db.clone(),
            transcript_id: transcript_id.to_string(),
            expected_writer_id: expected_writer_id.to_string(),
            model: model.clone(),
            capabilities,
            request_options: request_options.clone(),
            budget: budget.clone(),
            system_messages: system_messages.to_vec(),
            tools: tools.to_vec(),
            actual_context_used: last_context_used,
            config,
        };
        tokio::spawn(async move {
            let _cleanup = BackgroundCompactionCleanupGuard {
                registry,
                transcript_id: job.transcript_id.clone(),
                run_id,
                done_tx,
            };
            run_background_compaction_task(job, bg_cancel).await;
        });
    }

    async fn record_terminal_timing(
        &self,
        entry: &LaneTurn,
        turn_started_at: i64,
        outcome: &str,
    ) -> NativeResult<(i64, i64)> {
        let completed_at = now_ms().max(turn_started_at);
        let elapsed_ms = completed_at.saturating_sub(turn_started_at);
        let history = self.history(&entry.lane_namespace);
        retry_sqlite_busy(|| {
            let connection = self.options.db.connect()?;
            history.update_prompt_execution_metadata(
                &connection,
                &entry.history_key,
                &entry.client_message_id,
                &PromptExecutionMetadata {
                    turn_started_at: Some(turn_started_at),
                    turn_completed_at: Some(completed_at),
                    turn_outcome: Some(outcome.to_string()),
                    ..PromptExecutionMetadata::default()
                },
            )?;
            Ok(())
        })
        .await?;
        Ok((completed_at, elapsed_ms))
    }

    async fn fail_preflight(
        &self,
        entry: &LaneTurn,
        context: &PromptRunContext,
        middleware_context: Option<&TurnContext>,
        turn_started_at: i64,
        message: String,
    ) -> NativeResult<PromptQueueRunOutcome> {
        if let (Some(pipeline), Some(middleware_context)) =
            (self.options.middleware.as_ref(), middleware_context)
        {
            pipeline
                .execute_turn_error(middleware_context, &message)
                .await;
        }
        let (completed_at, elapsed_ms) = self
            .record_terminal_timing(entry, turn_started_at, "failed")
            .await?;
        self.add_error_history(entry, &message).await?;
        context.emit(json!({
            "type": "error",
            "clientMessageId": entry.client_message_id,
            "message": message,
            "aborted": false,
            "outcome": "failed",
            "startedAt": turn_started_at,
            "completedAt": completed_at,
            "elapsedMs": elapsed_ms,
            "ts": completed_at,
            "errorInfo": {
                "code": "native_runtime_capability_error",
                "retryable": false,
                "needsReset": false,
            }
        }));
        Ok(PromptQueueRunOutcome::failure(message))
    }

    async fn complete_with_timeout(
        &self,
        request: &NativeCompletionRequest,
        cancellation: &Cancellation,
        turn_deadline: Option<tokio::time::Instant>,
        on_delta: Option<NativeTextDelta>,
    ) -> NativeResult<crate::NativeCompletion> {
        complete_with_timeout_request(request, cancellation, turn_deadline, on_delta).await
    }

    async fn complete_with_retry<F>(
        &self,
        request: &NativeCompletionRequest,
        cancellation: &Cancellation,
        context: &PromptRunContext,
        turn_deadline: Option<tokio::time::Instant>,
        allow_retry: bool,
        mut make_delta: F,
    ) -> NativeResult<crate::NativeCompletion>
    where
        F: FnMut(Arc<AtomicBool>) -> Option<NativeTextDelta>,
    {
        let attempts = if allow_retry {
            crate::max_attempts(self.options.upstream_retry_count)
        } else {
            1
        };
        let mut last_error = None;
        for attempt in 1..=attempts {
            cancellation.check()?;
            if turn_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                cancellation.cancel();
                return Err(NativeError::TimedOut);
            }
            let emitted = Arc::new(AtomicBool::new(false));
            let on_delta = make_delta(Arc::clone(&emitted));
            match self
                .complete_with_timeout(request, cancellation, turn_deadline, on_delta)
                .await
            {
                Ok(completion) => return Ok(completion),
                Err(error) => {
                    let retryable = allow_retry
                        && attempt < attempts
                        && !emitted.load(Ordering::SeqCst)
                        && crate::is_retryable_model_error(&error);
                    if !retryable {
                        return Err(error);
                    }
                    let message = error.to_string();
                    let delay = crate::resolve_transient_retry_delay_ms(
                        &message,
                        attempt,
                        self.options.retry_backoff_ms.as_deref(),
                        now_ms(),
                    );
                    context.emit(json!({
                        "type": "retry",
                        "message": message,
                        "retryCount": attempt,
                        "nextAttempt": attempt + 1,
                        "maxAttempts": attempts,
                        "delayMs": delay,
                        "ts": now_ms(),
                    }));
                    last_error = Some(error);
                    if let Some(deadline) = turn_deadline {
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
                            _ = tokio::time::sleep_until(deadline) => {
                                cancellation.cancel();
                                return Err(NativeError::TimedOut);
                            }
                            _ = cancellation.cancelled() => return Err(NativeError::Cancelled),
                        }
                    } else {
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
                            _ = cancellation.cancelled() => return Err(NativeError::Cancelled),
                        }
                    }
                }
            }
        }
        Err(last_error
            .unwrap_or_else(|| NativeError::Io("Transient model retry loop exhausted".to_string())))
    }

    fn system_prompt(&self, _entry: &LaneTurn) -> NativeResult<Option<String>> {
        Ok(None)
    }

    async fn resolve_transcript_id(
        &self,
        entry: &LaneTurn,
        cancellation: &Cancellation,
    ) -> Result<String, NativeError> {
        let override_id = retry_sqlite_busy_cancellable(cancellation, None, || {
            let connection = self.options.db.connect()?;
            ads_state::load_native_transcript_override(&connection, &entry.history_key)
                .map_err(NativeError::Storage)
        })
        .await?;
        Ok(override_id.unwrap_or_else(|| build_transcript_id(entry)))
    }

    async fn record_native_session_index(
        &self,
        entry: &LaneTurn,
        transcript_id: &str,
        title: &str,
        preview: &str,
        now: i64,
    ) {
        let db = self.options.db.clone();
        let transcript_id = transcript_id.to_string();
        let auth_user_id = entry.auth_user_id.clone();
        let project_id = entry.session_id.clone();
        let chat_session_id = entry.chat_session_id.clone();
        let cwd = entry.workspace_root.clone();
        let title = title.to_string();
        let preview = preview.to_string();
        let _ = retry_sqlite_busy(|| {
            let connection = db.connect()?;
            let turn_count: i64 = connection
                .query_row(
                    "SELECT COUNT(*) FROM native_transcript_turns WHERE transcript_id = ?1",
                    rusqlite::params![&transcript_id],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            ads_state::upsert_native_session(
                &connection,
                &ads_state::UpsertNativeSessionInput {
                    transcript_id: transcript_id.clone(),
                    auth_user_id: auth_user_id.clone(),
                    project_id: project_id.clone(),
                    chat_session_id: chat_session_id.clone(),
                    cwd: cwd.clone(),
                    title: title.clone(),
                    preview: preview.clone(),
                    turn_count: turn_count.max(1),
                    created_at: now,
                    updated_at: now,
                    archived_at: None,
                },
            )?;
            Ok::<_, NativeError>(())
        })
        .await;
    }

    async fn claim_transcript(
        &self,
        transcript_id: &str,
        writer_id: &str,
        cancellation: &Cancellation,
    ) -> NativeResult<()> {
        retry_sqlite_busy_cancellable(cancellation, None, || {
            let connection = self.options.db.connect()?;
            let store = NativeTranscriptStore::new(&connection, &[]);
            store.claim_transcript(transcript_id, writer_id)?;
            Ok(())
        })
        .await
    }

    async fn load_continuation(
        &self,
        transcript_id: &str,
        writer_id: &str,
        cancellation: &Cancellation,
    ) -> NativeResult<NativeContinuationContext> {
        let (turns, compaction) =
            retry_sqlite_busy_cancellable(cancellation, None, || {
                let connection = self.options.db.connect()?;
                let store = NativeTranscriptStore::new(&connection, &[]);
                Ok(store.list_turns_with_background_compaction(
                    transcript_id,
                    Some(writer_id),
                    true,
                )?)
            })
            .await?;
        let turns = turns
            .into_iter()
            .map(|turn| {
                let messages = serde_json::from_value::<Vec<NativeChatMessage>>(turn.messages)
                    .map_err(|error| NativeError::malformed(error.to_string()))?;
                Ok(NativeIndexedContinuationTurn {
                    turn_id: turn.turn_id,
                    status: turn.status,
                    messages,
                })
            })
            .collect::<NativeResult<Vec<_>>>()?;
        Ok(project_native_continuation_with_compaction(
            &turns,
            compaction.as_ref(),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn begin_turn(
        &self,
        transcript_id: &str,
        turn_id: &str,
        writer_id: &str,
        messages: &[NativeChatMessage],
        entries: &Value,
        provider: &str,
        model: &str,
        reasoning_effort: Option<&str>,
        cancellation: &Cancellation,
    ) -> NativeResult<()> {
        let serialized_messages = serde_json::to_value(messages)
            .map_err(|error| NativeError::malformed(error.to_string()))?;
        let provider_value = json!({
            "provider": provider,
            "model": model,
            "reasoningEffort": reasoning_effort,
        });
        retry_sqlite_busy_cancellable(cancellation, None, || {
            let connection = self.options.db.connect()?;
            let store = NativeTranscriptStore::new(&connection, &[]);
            store.begin_turn(BeginNativeTurn {
                transcript_id: transcript_id.to_string(),
                turn_id: turn_id.to_string(),
                messages: serialized_messages.clone(),
                entries: entries.clone(),
                provider: provider_value.clone(),
                writer_id: Some(writer_id.to_string()),
                incremental: true,
            })?;
            Ok(())
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn checkpoint_turn(
        &self,
        transcript_id: &str,
        turn_id: &str,
        writer_id: &str,
        messages: &[NativeChatMessage],
        entries: &[Value],
        usage: Option<&NativeUsage>,
        cancellation: &Cancellation,
        turn_deadline: Option<tokio::time::Instant>,
    ) -> NativeResult<()> {
        let serialized_messages = serde_json::to_value(messages)
            .map_err(|error| NativeError::malformed(error.to_string()))?;
        let serialized_entries = Value::Array(entries.to_vec());
        let serialized_usage = usage
            .map(serde_json::to_value)
            .transpose()
            .map_err(|error| NativeError::malformed(error.to_string()))?;
        retry_sqlite_busy_cancellable(cancellation, turn_deadline, || {
            let connection = self.options.db.connect()?;
            let store = NativeTranscriptStore::new(&connection, &[]);
            store.append_turn(AppendNativeTurn {
                transcript_id: transcript_id.to_string(),
                turn_id: turn_id.to_string(),
                writer_id: writer_id.to_string(),
                status: NativeTranscriptTurnStatus::Running,
                messages: serialized_messages.clone(),
                entries: serialized_entries.clone(),
                usage: serialized_usage.clone(),
                error_message: None,
                loop_guard: None,
            })?;
            Ok(())
        })
        .await
    }

    async fn save_projection(
        &self,
        transcript_id: &str,
        turn_id: &str,
        writer_id: &str,
        projected: &Value,
        cancellation: &Cancellation,
        turn_deadline: Option<tokio::time::Instant>,
    ) -> NativeResult<()> {
        retry_sqlite_busy_cancellable(cancellation, turn_deadline, || {
            let connection = self.options.db.connect()?;
            NativeTranscriptStore::new(&connection, &[]).save_projection(
                transcript_id,
                turn_id,
                writer_id,
                projected,
            )?;
            Ok(())
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_turn(
        &self,
        transcript_id: &str,
        turn_id: &str,
        writer_id: &str,
        status: NativeTranscriptTurnStatus,
        messages: &[NativeChatMessage],
        entries: &Value,
        usage: Option<&Value>,
        error_message: Option<&str>,
    ) -> NativeResult<()> {
        let serialized_messages = serde_json::to_value(messages)
            .map_err(|error| NativeError::malformed(error.to_string()))?;
        retry_sqlite_busy(|| {
            let connection = self.options.db.connect()?;
            let store = NativeTranscriptStore::new(&connection, &[]);
            store.update_turn(UpdateNativeTurn {
                transcript_id: transcript_id.to_string(),
                turn_id: turn_id.to_string(),
                status,
                messages: serialized_messages.clone(),
                entries: entries.clone(),
                usage: usage.cloned(),
                error_message: error_message.map(str::to_string),
                writer_id: Some(writer_id.to_string()),
            })?;
            Ok(())
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn fail_turn(
        &self,
        transcript_id: &str,
        turn_id: &str,
        writer_id: &str,
        messages: &[NativeChatMessage],
        entries: &Value,
        status: NativeTranscriptTurnStatus,
        error: &str,
    ) {
        if let Err(error) = self
            .finish_turn(
                transcript_id,
                turn_id,
                writer_id,
                status,
                messages,
                entries,
                None,
                Some(error),
            )
            .await
        {
            eprintln!("[ads-native] failed to persist terminal transcript: {error}");
        }
    }

    async fn add_error_history(&self, entry: &LaneTurn, message: &str) -> NativeResult<()> {
        let history = self.history(&entry.lane_namespace);
        let kind = if entry.kind == LaneTurnKind::AgentHandoff
            || entry.payload.get("origin").and_then(Value::as_str) == Some("agent")
        {
            format!("agent_message_error:{}", entry.client_message_id)
        } else {
            "error".to_string()
        };
        let ts = now_ms();
        retry_sqlite_busy(|| {
            let connection = self.options.db.connect()?;
            history.add(
                &connection,
                &entry.history_key,
                HistoryEntry {
                    role: "status".to_string(),
                    text: message.to_string(),
                    ts,
                    kind: Some(kind.clone()),
                },
            )?;
            Ok(())
        })
        .await
    }

    pub async fn run_schedule_prompt(
        &self,
        workspace_root: &str,
        owner: &str,
        history_key: &str,
        prompt: &str,
    ) -> NativeResult<String> {
        let workspace_root = normalize_workspace_root(workspace_root);
        let owner = {
            let trimmed = owner.trim();
            if trimmed.is_empty() {
                "scheduler"
            } else {
                trimmed
            }
        };
        let history_key = {
            let trimmed = history_key.trim();
            if trimmed.is_empty() {
                format!("schedule-{}", uuid::Uuid::new_v4())
            } else {
                trimmed.to_string()
            }
        };
        let now = now_ms();
        let mut payload = Map::new();
        payload.insert("text".to_string(), Value::String(prompt.to_string()));
        payload.insert("images".to_string(), Value::Array(Vec::new()));
        if let Ok(model) = std::env::var("ADS_SCHEDULER_MODEL") {
            let model = model.trim();
            if !model.is_empty() {
                payload.insert("model".to_string(), Value::String(model.to_string()));
            }
        }
        let client_message_id = format!("scheduler:{}", uuid::Uuid::new_v4());
        let entry = LaneTurn {
            key: LaneTurnKey::Scheduler(client_message_id.clone()),
            kind: LaneTurnKind::Scheduler,
            client_message_id,
            auth_user_id: owner.to_string(),
            user_id: hash_task_id(&history_key),
            session_id: history_key.clone(),
            chat_session_id: history_key.clone(),
            history_key: history_key.clone(),
            logical_history_key: history_key.clone(),
            lane_namespace: "scheduler".to_string(),
            lane_generation: 1,
            workspace_root,
            payload,
            history_display_text: None,
            created_at: now,
            started_at: Some(now),
        };

        let output = Arc::new(Mutex::new(String::new()));
        let error_message = Arc::new(Mutex::new(None::<String>));
        let output_handle = Arc::clone(&output);
        let error_handle = Arc::clone(&error_message);
        let emit: crate::PromptEventEmitter =
            Arc::new(
                move |event: Value| match event.get("type").and_then(Value::as_str) {
                    Some("result") => {
                        if let Some(text) = event.get("output").and_then(Value::as_str) {
                            *output_handle.lock().expect("schedule output") = text.to_string();
                        }
                    }
                    Some("error") => {
                        if let Some(message) = event.get("message").and_then(Value::as_str) {
                            *error_handle.lock().expect("schedule error") =
                                Some(message.to_string());
                        }
                    }
                    _ => {}
                },
            );
        let outcome = self
            .run_inner(entry, PromptRunContext::new(emit), Cancellation::new())
            .await?;
        if outcome.ok {
            return Ok(output.lock().expect("schedule output").clone());
        }
        let message = error_message
            .lock()
            .expect("schedule error")
            .clone()
            .or(outcome.error)
            .unwrap_or_else(|| "Scheduled prompt failed".to_string());
        Err(NativeError::Configuration(message))
    }
}

impl ScheduleExecutor for NativePromptRunner {
    fn execute<'a>(&'a self, input: SchedulerExecutionInput) -> ScheduleExecuteFuture<'a> {
        Box::pin(async move {
            self.run_schedule_prompt(
                &input.workspace_root,
                &input.owner,
                &input.payload.external_id,
                &input.prompt,
            )
            .await
            .map_err(|error| error.to_string())
        })
    }
}

impl PromptQueueRunner for NativePromptRunner {
    fn reconcile_lane_turn<'a>(
        &'a self,
        entry: &'a LaneTurn,
    ) -> PromptQueueFuture<'a, StateResult<Option<NativePromptRunOutcome>>> {
        Box::pin(async move {
            let history = self.history(&entry.lane_namespace);
            let entries = retry_sqlite_busy(|| {
                let connection = self.options.db.connect()?;
                Ok(history.get(&connection, &entry.history_key)?)
            })
            .await
            .map_err(|error| match error {
                NativeError::Storage(state_error) => state_error,
                other => ads_state::StateError::InvalidInput(other.to_string()),
            })?;
            let outcome = prompt_history_outcome(&entries, &entry.client_message_id);
            Ok(match outcome {
                PromptHistoryOutcome::Completed => Some(NativePromptRunOutcome::success()),
                PromptHistoryOutcome::Failed
                    if entry.payload.get("replay_incomplete") != Some(&Value::Bool(true)) =>
                {
                    Some(NativePromptRunOutcome::failure(
                        "Prompt execution failed before queue completion",
                    ))
                }
                _ => None,
            })
        })
    }

    fn run_lane_turn<'a>(
        &'a self,
        entry: LaneTurn,
        context: PromptRunContext,
    ) -> PromptQueueFuture<'a, StateResult<NativePromptRunOutcome>> {
        Box::pin(async move {
            let cancellation = Cancellation::new();
            let key = entry.key.clone();
            self.active
                .lock()
                .expect("active native prompts")
                .insert(key.clone(), cancellation.clone());
            let result = self
                .run_inner(entry.clone(), context, cancellation)
                .await
                .map_err(|error| {
                    eprintln!("[ads-native] turn {:?} failed: {error}", key);
                    ads_state::StateError::InvalidInput(error.to_string())
                });
            self.active
                .lock()
                .expect("active native prompts")
                .remove(&key);
            result
        })
    }

    fn abort_lane_turn(&self, entry: &LaneTurn) {
        if let Some(cancellation) = self
            .active
            .lock()
            .expect("active native prompts")
            .get(&entry.key)
        {
            cancellation.cancel();
        }
    }

    fn cancel_background_work(&self, session_id: &str) {
        self.cancel_background_compaction(session_id);
    }
}

async fn complete_with_timeout_request(
    request: &NativeCompletionRequest,
    cancellation: &Cancellation,
    turn_deadline: Option<tokio::time::Instant>,
    on_delta: Option<NativeTextDelta>,
) -> NativeResult<crate::NativeCompletion> {
    if let Some(deadline) = turn_deadline {
        if tokio::time::Instant::now() >= deadline {
            cancellation.cancel();
            return Err(NativeError::TimedOut);
        }
        tokio::select! {
            result = complete_native_model(request, cancellation, on_delta) => result,
            _ = tokio::time::sleep_until(deadline) => {
                cancellation.cancel();
                Err(NativeError::TimedOut)
            }
        }
    } else {
        complete_native_model(request, cancellation, on_delta).await
    }
}

async fn run_background_compaction_task(
    job: BackgroundCompactionJobInput,
    cancellation: Cancellation,
) {
    if cancellation.is_cancelled() {
        return;
    }
    let deadline =
        (!job.config.timeout.is_zero()).then(|| tokio::time::Instant::now() + job.config.timeout);
    let loaded = match retry_sqlite_busy_cancellable(&cancellation, deadline, || {
        let connection = job.db.connect()?;
        let store = NativeTranscriptStore::new(&connection, &[]);
        Ok(store
            .load_turns_for_background_compaction(&job.transcript_id, &job.expected_writer_id)?)
    })
    .await
    {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) | Err(NativeError::Cancelled) => return,
        Err(error) => {
            eprintln!(
                "[ads-native] background compaction load failed transcript={}: {}",
                job.transcript_id,
                redact_secret(&error.to_string(), &job.model.api_key)
            );
            return;
        }
    };
    let (raw_turns, existing_compaction) = loaded;
    let mut turns = Vec::with_capacity(raw_turns.len());
    for turn in raw_turns {
        let Ok(messages) = serde_json::from_value::<Vec<NativeChatMessage>>(turn.messages) else {
            return;
        };
        turns.push(NativeIndexedContinuationTurn {
            turn_id: turn.turn_id,
            status: turn.status,
            messages,
        });
    }
    let plan = match plan_background_compaction(
        &turns,
        existing_compaction.as_ref(),
        &job.system_messages,
        &job.tools,
        &job.budget,
        job.actual_context_used,
        &job.config,
    ) {
        Ok(Some(plan)) => plan,
        Ok(None) => return,
        Err(error) => {
            eprintln!(
                "[ads-native] background compaction plan skipped transcript={}: {}",
                job.transcript_id,
                redact_secret(&error.to_string(), &job.model.api_key)
            );
            return;
        }
    };
    if cancellation.is_cancelled() {
        return;
    }

    let mut summary_options = job.request_options.clone();
    summary_options.max_tokens = (plan.summary_max_tokens > 0).then_some(plan.summary_max_tokens);
    let request = NativeCompletionRequest {
        wire_api: job.model.wire_api,
        base_url: job.model.base_url.clone(),
        api_key: job.model.api_key.clone(),
        model: job.model.model.clone(),
        messages: plan.summary_request_messages.clone(),
        tools: Vec::new(),
        streaming: job.capabilities.non_streaming != NativeProviderCapabilityStatus::Supported,
        output_schema: None,
        options: summary_options,
    };
    let completion =
        match complete_with_timeout_request(&request, &cancellation, deadline, None).await {
            Ok(completion) => completion,
            Err(NativeError::Cancelled) => return,
            Err(error) => {
                eprintln!(
                    "[ads-native] background compaction upstream call failed transcript={}: {}",
                    job.transcript_id,
                    redact_secret(&error.to_string(), &job.model.api_key)
                );
                return;
            }
        };
    if cancellation.is_cancelled() {
        return;
    }
    let (summary, summary_estimated_tokens) =
        match validate_background_compaction_summary(&completion, &plan) {
            Ok(validated) => validated,
            Err(error) => {
                eprintln!(
                    "[ads-native] background compaction summary rejected transcript={}: {}",
                    job.transcript_id,
                    redact_secret(&error.to_string(), &job.model.api_key)
                );
                return;
            }
        };
    let record = NativeBackgroundCompaction {
        transcript_id: job.transcript_id.clone(),
        covered_through_turn_id: plan.covered_through_turn_id.clone(),
        covered_turn_count: plan.covered_turn_count,
        summary,
        source_estimated_tokens: plan.source_estimated_tokens,
        summary_estimated_tokens,
        model: Some(job.model.model.clone()),
        created_at: now_ms(),
    };
    match retry_sqlite_busy_cancellable(&cancellation, deadline, || {
        let connection = job.db.connect()?;
        let store =
            NativeTranscriptStore::new(&connection, std::slice::from_ref(&job.model.api_key));
        Ok(store.save_background_compaction_if_current(&job.expected_writer_id, &record)?)
    })
    .await
    {
        Ok(true) => {
            eprintln!(
                "[ads-native] background compaction saved transcript={} covered_turns={} est_tokens={}->{}",
                job.transcript_id,
                record.covered_turn_count,
                record.source_estimated_tokens,
                record.summary_estimated_tokens
            );
        }
        Ok(false) | Err(NativeError::Cancelled) => {}
        Err(error) => {
            eprintln!(
                "[ads-native] background compaction save failed transcript={}: {}",
                job.transcript_id,
                redact_secret(&error.to_string(), &job.model.api_key)
            );
        }
    }
}

fn command_start(call: &crate::NativeToolCall, cwd: &std::path::Path) -> Option<CommandArtifact> {
    if call.function.name != "exec_command" {
        return None;
    }
    let arguments: Value = serde_json::from_str(&call.function.arguments).ok()?;
    let arguments = arguments.as_object()?;
    let command = command_frame_text(arguments.get("cmd")?.as_str()?, cwd)?;
    let args = arguments
        .get("args")
        .and_then(Value::as_array)
        .map(|values| values.iter().map(argument_text).collect::<Vec<_>>())
        .unwrap_or_default();
    Some(CommandArtifact {
        id: call.id.clone(),
        command: std::iter::once(command)
            .chain(args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ")
            .trim()
            .to_string(),
        frame_allowed: true,
        status: "in_progress".to_string(),
        exit_code: None,
        aggregated_output: None,
    })
}

fn command_cwd_for_call(
    call: &crate::NativeToolCall,
    workspace_root: &std::path::Path,
) -> std::path::PathBuf {
    let arguments = serde_json::from_str::<Value>(&call.function.arguments).unwrap_or(Value::Null);
    crate::tools::command_cwd_for_args(workspace_root, &arguments)
        .unwrap_or_else(|| workspace_root.to_path_buf())
}

fn command_frame_text<'a>(raw: &'a str, cwd: &std::path::Path) -> Option<&'a str> {
    let command = raw.trim();
    if command.is_empty() || command.starts_with("```") {
        return None;
    }
    if !crate::tools::command_has_executable(command, cwd) {
        return None;
    }
    Some(command)
}

fn emit_command_event(context: &PromptRunContext, command: &CommandArtifact) {
    if !command.frame_allowed {
        return;
    }
    let mut projected = Map::new();
    projected.insert("id".to_string(), Value::String(command.id.clone()));
    projected.insert(
        "command".to_string(),
        Value::String(command.command.clone()),
    );
    projected.insert("status".to_string(), Value::String(command.status.clone()));
    if let Some(exit_code) = command.exit_code {
        projected.insert("exit_code".to_string(), json!(exit_code));
    }
    if command.status != "in_progress" {
        if let Some(output) = command.aggregated_output.as_deref() {
            projected.insert("outputStartOffset".to_string(), json!(0));
            projected.insert(
                "outputEndOffset".to_string(),
                json!(output.chars().count() as i64),
            );
        }
    }
    context.emit(json!({
        "type": "command",
        "ts": now_ms(),
        "command": Value::Object(projected),
    }));
}

fn tool_failure_result(
    call: &crate::NativeToolCall,
    message: &str,
    started_command: Option<&CommandArtifact>,
) -> NativeToolExecutionResult {
    NativeToolExecutionResult {
        output: json!({ "error": message }).to_string(),
        failed: true,
        state_version: (call.function.name == "read_file").then(|| "read-unavailable".to_string()),
        poll: false,
        loop_result: None,
        changed_files: Vec::new(),
        command: started_command.map(|command| CommandArtifact {
            status: "failed".to_string(),
            exit_code: command.exit_code,
            aggregated_output: Some(message.to_string()),
            ..command.clone()
        }),
    }
}

fn command_entry(tool_call_id: &str, command: &CommandArtifact) -> Value {
    let mut entry = Map::new();
    entry.insert("kind".to_string(), json!("command"));
    entry.insert("toolCallId".to_string(), json!(tool_call_id));
    entry.insert("command".to_string(), json!(command.command));
    entry.insert(
        "status".to_string(),
        json!(if command.status == "failed" {
            "failed"
        } else {
            "completed"
        }),
    );
    if let Some(exit_code) = command.exit_code {
        entry.insert("exitCode".to_string(), json!(exit_code));
    }
    if let Some(output) = command
        .aggregated_output
        .as_ref()
        .filter(|output| !output.is_empty())
    {
        entry.insert("output".to_string(), json!(output));
    }
    Value::Object(entry)
}

fn argument_text(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Null => "null".to_string(),
        other => other.to_string(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptHistoryOutcome {
    Running,
    Completed,
    Failed,
}

fn prompt_history_outcome(
    entries: &[HistoryEntry],
    client_message_id: &str,
) -> PromptHistoryOutcome {
    let mut in_turn = false;
    let mut terminal = None;
    for entry in entries {
        if entry.role == "user" {
            in_turn = history_client_message_id(entry.kind.as_deref()) == client_message_id;
            if in_turn {
                terminal = None;
            }
            continue;
        }
        if !in_turn {
            continue;
        }
        if entry.role == "ai" && !is_intermediate_assistant_history_kind(entry.kind.as_deref()) {
            terminal = Some(PromptHistoryOutcome::Completed);
        } else if entry.role == "status" && entry.kind.as_deref() == Some("error") {
            terminal = Some(PromptHistoryOutcome::Failed);
        }
    }
    terminal.unwrap_or(PromptHistoryOutcome::Running)
}

fn has_persisted_prompt(entries: &[HistoryEntry], client_message_id: &str) -> bool {
    entries.iter().any(|entry| {
        entry.role == "user"
            && history_client_message_id(entry.kind.as_deref()) == client_message_id
    })
}

fn prompt_text(payload: &serde_json::Map<String, Value>) -> Option<String> {
    payload
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn build_history_text(text: &str, image_count: usize) -> String {
    let mut lines = Vec::new();
    if !text.is_empty() {
        lines.push(text.to_string());
    }
    if image_count > 0 && (text.is_empty() || !text.contains("/api/attachments/")) {
        lines.push(format!("Images: {image_count}"));
    }
    lines.join("\n")
}

fn decode_images(
    payload: &serde_json::Map<String, Value>,
    workspace_root: &Path,
    workspace_state_dir: &Path,
    workspaces_db_path: &Path,
) -> NativeResult<Vec<NativeContentPart>> {
    let explicit_images = match payload.get("images") {
        None | Some(Value::Null) => None,
        Some(Value::Array(images)) if images.is_empty() => None,
        Some(Value::Array(images)) => Some(images),
        Some(_) => return Err(NativeError::Image("images must be an array".to_string())),
    };
    let Some(images) = explicit_images else {
        let text = payload
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let attachments = ads_state::resolve_workspace_image_attachments_from_text_in(
            workspace_state_dir,
            workspaces_db_path,
            workspace_root,
            text,
            DEFAULT_MAX_IMAGE_BYTES,
            DEFAULT_MAX_REQUEST_IMAGE_BYTES,
        )
        .map_err(NativeError::Image)?;
        let mut result = Vec::with_capacity(attachments.len());
        for attachment in attachments {
            let media_type = detect_media_type(&attachment.bytes).ok_or_else(|| {
                NativeError::Image(
                    "unsupported or invalid image; use PNG, JPEG, WebP, or GIF.".to_string(),
                )
            })?;
            result.push(NativeContentPart::ImageUrl {
                image_url: NativeImageUrl {
                    url: format!(
                        "data:{media_type};base64,{}",
                        STANDARD.encode(attachment.bytes)
                    ),
                },
            });
        }
        return Ok(result);
    };
    let mut total = 0usize;
    let mut result = Vec::with_capacity(images.len());
    for image in images {
        let record = image
            .as_object()
            .ok_or_else(|| NativeError::Image("invalid image payload".to_string()))?;
        let data = record
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| NativeError::Image("图片缺少数据".to_string()))?;
        let encoded = data
            .split_once(',')
            .map(|(_, value)| value)
            .unwrap_or(data)
            .trim();
        let bytes = STANDARD
            .decode(encoded)
            .map_err(|_| NativeError::Image("图片数据无效".to_string()))?;
        if bytes.is_empty() {
            return Err(NativeError::Image("图片内容为空".to_string()));
        }
        if bytes.len() > DEFAULT_MAX_IMAGE_BYTES {
            return Err(NativeError::Image(format!(
                "图片超过 25MB 限制 ({}KB)",
                bytes.len().div_ceil(1024)
            )));
        }
        total = total.saturating_add(bytes.len());
        if total > DEFAULT_MAX_REQUEST_IMAGE_BYTES {
            return Err(NativeError::Image(
                "the combined images exceed 50 MiB; send fewer or smaller images.".to_string(),
            ));
        }
        let media_type = detect_media_type(&bytes).ok_or_else(|| {
            NativeError::Image(
                "unsupported or invalid image; use PNG, JPEG, WebP, or GIF.".to_string(),
            )
        })?;
        result.push(NativeContentPart::ImageUrl {
            image_url: NativeImageUrl {
                url: format!("data:{media_type};base64,{}", STANDARD.encode(bytes)),
            },
        });
    }
    Ok(result)
}

fn detect_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    None
}

fn build_transcript_id(entry: &LaneTurn) -> String {
    ads_state::derive_native_transcript_id(
        &entry.auth_user_id,
        entry.user_id,
        &entry.workspace_root,
        &entry.lane_namespace,
    )
}

#[allow(clippy::too_many_arguments)]
fn result_event(
    client_message_id: &str,
    output: &str,
    assistant_phases: &[(String, String)],
    active_agent_id: &str,
    effective_model: &str,
    effort: Option<&str>,
    started_at: i64,
    completed_at: i64,
    elapsed_ms: i64,
) -> Value {
    let assistant_items: Vec<Value> = assistant_phases
        .iter()
        .map(|(id, text)| json!({ "id": id, "text": text }))
        .collect();
    json!({
        "type": "result",
        "ok": true,
        "clientMessageId": client_message_id,
        "output": output,
        "assistantItems": assistant_items,
        "threadId": null,
        "effectiveModel": effective_model,
        "effectiveModelReasoningEffort": effort,
        "activeAgentId": active_agent_id,
        "contextMode": "fresh",
        "outcome": "completed",
        "startedAt": started_at,
        "completedAt": completed_at,
        "elapsedMs": elapsed_ms,
        "ts": completed_at,
    })
}

fn request_effort<'a>(
    model: &'a crate::NativeModelConfig,
    saved: Option<&'a str>,
) -> Option<&'a str> {
    saved.or(model.options.reasoning_effort.as_deref())
}

fn redact_secret(message: &str, secret: &str) -> String {
    let message = if secret.is_empty() {
        message.to_string()
    } else {
        message.replace(secret, "[redacted]")
    };
    truncate_utf16(&message, 4_000)
}

fn truncate_utf16(text: &str, max_units: usize) -> String {
    if text.encode_utf16().count() <= max_units {
        return text.to_string();
    }
    let target = max_units.saturating_sub(1);
    let mut result = String::new();
    let mut units = 0;
    for character in text.chars() {
        let width = character.len_utf16();
        if units + width > target {
            break;
        }
        result.push(character);
        units += width;
    }
    result.push('…');
    result
}

async fn retry_sqlite_busy<T, F>(mut op: F) -> NativeResult<T>
where
    F: FnMut() -> NativeResult<T>,
{
    retry_sqlite_busy_inner(None, None, &mut op).await
}

async fn retry_sqlite_busy_cancellable<T, F>(
    cancellation: &Cancellation,
    turn_deadline: Option<tokio::time::Instant>,
    mut op: F,
) -> NativeResult<T>
where
    F: FnMut() -> NativeResult<T>,
{
    retry_sqlite_busy_inner(Some(cancellation), turn_deadline, &mut op).await
}

async fn retry_sqlite_busy_inner<T, F>(
    cancellation: Option<&Cancellation>,
    turn_deadline: Option<tokio::time::Instant>,
    op: &mut F,
) -> NativeResult<T>
where
    F: FnMut() -> NativeResult<T>,
{
    let mut attempt = 0usize;
    loop {
        match op() {
            Ok(value) => return Ok(value),
            Err(NativeError::Storage(error))
                if error.is_busy() && attempt < SQLITE_BUSY_RETRY_DELAYS_MS.len() =>
            {
                if let Some(cancel) = cancellation {
                    cancel.check()?;
                }
                if turn_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                    if let Some(cancel) = cancellation {
                        cancel.cancel();
                    }
                    return Err(NativeError::TimedOut);
                }
                let delay = Duration::from_millis(SQLITE_BUSY_RETRY_DELAYS_MS[attempt]);
                match (cancellation, turn_deadline) {
                    (Some(cancel), Some(deadline)) => {
                        tokio::select! {
                            _ = tokio::time::sleep(delay) => {}
                            _ = tokio::time::sleep_until(deadline) => {
                                cancel.cancel();
                                return Err(NativeError::TimedOut);
                            }
                            _ = cancel.cancelled() => return Err(NativeError::Cancelled),
                        }
                    }
                    (Some(cancel), None) => {
                        tokio::select! {
                            _ = tokio::time::sleep(delay) => {}
                            _ = cancel.cancelled() => return Err(NativeError::Cancelled),
                        }
                    }
                    (None, Some(deadline)) => {
                        tokio::select! {
                            _ = tokio::time::sleep(delay) => {}
                            _ = tokio::time::sleep_until(deadline) => {
                                return Err(NativeError::TimedOut);
                            }
                        }
                    }
                    (None, None) => {
                        tokio::time::sleep(delay).await;
                    }
                }
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn hash_task_id(task_id: &str) -> i64 {
    let normalized = task_id.trim();
    if normalized.is_empty() {
        return 0;
    }
    let compact = normalized.replace('-', "");
    let hex = compact.chars().take(8).collect::<String>();
    if let Ok(parsed) = u32::from_str_radix(&hex, 16) {
        return i64::from(parsed);
    }
    let mut hash: u32 = 2_166_136_261;
    for byte in normalized.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(16_777_619);
    }
    i64::from(hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sqlite_busy_error() -> NativeError {
        NativeError::Storage(ads_state::StateError::Sqlite(
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY_SNAPSHOT),
                Some("database is locked".to_string()),
            ),
        ))
    }

    #[tokio::test]
    async fn retry_sqlite_busy_recovers_from_transient_lock_errors() {
        let mut attempts = 0usize;
        let value = retry_sqlite_busy(|| {
            attempts += 1;
            if attempts < 3 {
                Err(sqlite_busy_error())
            } else {
                Ok("persisted")
            }
        })
        .await
        .expect("should recover after transient SQLITE_BUSY");
        assert_eq!(value, "persisted");
        assert_eq!(attempts, 3);
    }

    #[tokio::test]
    async fn retry_sqlite_busy_does_not_retry_non_busy_storage_errors() {
        let mut attempts = 0usize;
        let error = retry_sqlite_busy::<(), _>(|| {
            attempts += 1;
            Err(NativeError::Storage(
                ads_state::StateError::NativeTranscriptWriterSuperseded,
            ))
        })
        .await
        .expect_err("non-busy error should fail immediately");
        assert_eq!(attempts, 1);
        assert!(!error.is_transient());
        assert!(sqlite_busy_error().is_transient());
    }

    #[tokio::test]
    async fn retry_sqlite_busy_exhausts_bounded_attempts_and_returns_busy_error() {
        let mut attempts = 0usize;
        let error = retry_sqlite_busy::<(), _>(|| {
            attempts += 1;
            Err(sqlite_busy_error())
        })
        .await
        .expect_err("persistent SQLITE_BUSY should fail after bounded retries");
        assert_eq!(attempts, SQLITE_BUSY_RETRY_DELAYS_MS.len() + 1);
        assert!(error.is_transient());
    }

    #[tokio::test]
    async fn retry_sqlite_busy_cancellable_stops_immediately_on_cancellation() {
        let cancellation = Cancellation::new();
        let mut attempts = 0usize;
        let error = retry_sqlite_busy_cancellable(&cancellation, None, || {
            attempts += 1;
            cancellation.cancel();
            Err::<(), _>(sqlite_busy_error())
        })
        .await
        .expect_err("cancelled retry must abort immediately");
        assert!(matches!(error, NativeError::Cancelled));
        assert_eq!(attempts, 1);
    }

    #[test]
    fn decode_images_resolves_workspace_attachment_urls_when_images_omitted() {
        use ads_state::{
            AttachmentStore, CreateImageAttachment, WorkspaceDb, derive_workspace_state_id,
            workspace_state_path_in,
        };

        const PNG: &[u8] = &[
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H',
            b'D', b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, b'I', b'D', b'A', b'T', 0x78,
            0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00,
            0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
        ];

        let dir = tempfile::tempdir().expect("tempdir");
        let state_dir = dir.path().join("state");
        let workspaces_db_path = dir.path().join("db").join("custom-workspaces.db");
        let ws_a = dir.path().join("ws-a");
        let ws_b = dir.path().join("ws-b");
        std::fs::create_dir_all(&ws_a).expect("ws_a");
        std::fs::create_dir_all(&ws_b).expect("ws_b");

        let db = WorkspaceDb::open(&workspaces_db_path).expect("workspaces db");
        let sha256 = "b".repeat(64);
        let storage_key = format!("attachments/{}/{sha256}.png", &sha256[..2]);
        let path_a = workspace_state_path_in(&state_dir, &ws_a, &storage_key);
        std::fs::create_dir_all(path_a.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path_a, PNG).expect("write png");
        let att_a = AttachmentStore::new(
            &db.connect().expect("conn"),
            &derive_workspace_state_id(&ws_a),
        )
        .create_or_get_image_attachment(CreateImageAttachment {
            task_id: None,
            filename: Some("a.png".to_string()),
            content_type: "image/png".to_string(),
            size_bytes: PNG.len() as i64,
            width: 1,
            height: 1,
            sha256,
            storage_key,
            now: Some(1_700_000_000_000),
        })
        .expect("create attachment");

        let mut payload = Map::new();
        payload.insert(
            "text".to_string(),
            json!(format!(
                "Inspect\n\n![attachment 1](/api/attachments/{}/raw)",
                att_a.id
            )),
        );
        let parts = decode_images(&payload, &ws_a, &state_dir, &workspaces_db_path)
            .expect("resolve image part");
        assert_eq!(parts.len(), 1);
        match &parts[0] {
            NativeContentPart::ImageUrl { image_url } => {
                assert_eq!(
                    image_url.url,
                    format!("data:image/png;base64,{}", STANDARD.encode(PNG))
                );
            }
            other => panic!("expected image_url part, got {other:?}"),
        }

        // Cross-workspace lookup must fail cleanly.
        let cross_err = decode_images(&payload, &ws_b, &state_dir, &workspaces_db_path)
            .expect_err("cross-workspace attachment must fail");
        assert!(matches!(cross_err, NativeError::Image(_)));

        // Missing attachment ID must fail cleanly.
        let mut missing = Map::new();
        missing.insert(
            "text".to_string(),
            json!("![attachment 1](/api/attachments/missing-id/raw)"),
        );
        let missing_err = decode_images(&missing, &ws_a, &state_dir, &workspaces_db_path)
            .expect_err("missing attachment must fail");
        assert!(matches!(missing_err, NativeError::Image(_)));
    }
}
