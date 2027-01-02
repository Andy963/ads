mod cancellation;
mod capabilities;
mod cfmem;
mod compact;
mod completion;
mod context;
mod continuation;
mod directives;
mod error;
mod middleware;
mod model;
mod responses;
mod retry;
mod runner;
mod schedule_compiler;
mod tools;
mod types;

pub use ads_runtime::PromptEventEmitter;
pub use cancellation::Cancellation;
pub use capabilities::{
    NativeCapability, NativeProviderCapabilities, NativeProviderCapabilityStatus, capability_error,
    resolve_native_provider_capabilities,
};
pub use cfmem::{
    CfMemClient, CfMemMiddleware, CfMemScope, normalize_cfmem_url, resolve_cfmem_scope,
};
pub use compact::compact_execution;
pub use completion::{
    DEFAULT_NATIVE_STREAM_IDLE_TIMEOUT, NATIVE_STREAM_IDLE_TIMEOUT_ENV, complete_native_model,
    complete_native_model_with_thought, normalize_upstream_base_url,
    resolve_native_stream_idle_timeout,
};
pub use context::{
    ContextBudget, ContextDiagnostic, ContextProjection, DEFAULT_CONTEXT_WINDOW, TokenCalibration,
    estimate_request_tokens, format_context_diagnostic, project_messages,
    project_messages_with_calibration, project_messages_with_options,
};
pub use continuation::{
    NativeContinuationContext, NativeContinuationTurn, estimate_native_continuation_tokens,
    project_native_continuation, project_native_continuation_turn,
};
pub use directives::{
    SessionSearchMatch, ToolDirective, execute_tool_directives, execute_tool_directives_in,
    extract_tool_directives, strip_tool_directives,
};
pub use error::{NativeError, NativeProviderErrorKind, NativeResult};
pub use middleware::{
    AdsMiddleware, ContextArtifactMiddleware, GlobalRulesMiddleware, MiddlewareChannel,
    MiddlewareFuture, MiddlewareItem, MiddlewarePipeline, TurnContext,
};
pub use model::{
    ModelResolver, NativeModelConfig, ResolveOptions, resolve_saved_native_context_window,
};
pub use retry::{
    DEFAULT_RETRY_COUNT, MAX_RETRY_AFTER_MS, TRANSIENT_MODEL_RETRY_COUNT_ENV,
    is_retryable_http_status, is_retryable_model_error, is_transient_upstream_model_error,
    is_transient_upstream_payload, max_attempts, resolve_transient_model_retry_count,
    resolve_transient_retry_delay_ms,
};
pub use runner::{NativePromptRunOutcome, NativePromptRunner, NativePromptRunnerOptions};
pub use schedule_compiler::{NativeScheduleCompiler, NativeScheduleCompilerOptions};
pub use tools::{command_has_executable, find_security_violation};
pub use types::{
    NativeChatMessage, NativeCompletion, NativeCompletionRequest, NativeContentPart,
    NativeImageUrl, NativeMessageContent, NativeRequestOptions, NativeTextDelta, NativeToolCall,
    NativeToolDefinition, NativeToolFunctionDefinition, NativeUsage, WireApi,
};
