pub mod agy_transcript;
pub mod bridge;
pub mod driver;
pub mod drivers;
pub mod error;
pub mod prompt_runner;
pub mod protocol;
pub mod session;
pub mod session_catalog;
pub mod shared_process;
pub mod supervisor;
pub mod transport;

pub use agy_transcript::{
    AgyChildDiscovery, AgyChildEvent, AgyConversationSummary, AgyResumableConversation,
    AgyTranscriptSyncOptions, AgyTranscriptSyncResult, agy_account_id_from_runtime_id,
    agy_transcript_path_for, bound_command_json_for_history, bound_patch_json_for_history,
    derive_acp_dir_and_conv_id, discover_agy_child_transcript, is_agy_runtime_id,
    is_safe_agy_conversation_id, list_agy_resumable_conversations, parse_agy_timestamp_ms,
    parse_agy_workspace_paths, query_agy_conversation_summary, read_agy_backfill_messages,
    read_agy_backfill_with_usage, sync_agy_transcript, sync_agy_transcript_with_options,
};

pub use bridge::{
    AcpEventBridge, AcpStreamEvent, AutoApprovePermissionHandler, AutoDenyPermissionHandler,
    InteractivePermissionBroker, PendingPermissionRequest, PermissionDecision, PermissionHandler,
    build_subagent_card_summary, build_unified_diff_section, file_uri_to_path_string,
    parse_agy_spawn_json_from_text, resolve_permission_outcome,
};
pub use driver::{AcpDriver, AcpLaunchContext, AcpLaunchSpec, AcpSessionContext, GenericAcpDriver};
pub use drivers::{
    ACP_PROBE_TIMEOUT_ENV, AGENT_PROBE_TIMEOUT_ENV, AGY_ADS_HOST_SYSTEM_PROMPT_APPEND,
    AGY_APP_DATA_DIR_NAME, AGY_AUTH_STDOUT_PREFIX, AGY_BINARY_ENV, AGY_CODE_REDIRECT_URI,
    AGY_DRIVER_ID, AGY_HOST_CLI_DIR_NAME, AGY_NO_BROWSER_PREFIX, AGY_OAUTH_AUTH_METHOD,
    AGY_QUOTA_CONTINUATION_PROMPT, AGY_QUOTA_DEFAULT_MAX_AUTO_RESUMES,
    AGY_QUOTA_MAX_AUTO_RESUME_DELAY_MS, AGY_QUOTA_MAX_AUTO_RESUMES_ENV, AGY_QUOTA_RESUME_BUFFER_MS,
    AGY_QUOTA_RESUME_BUFFER_MS_ENV, AGY_SHARED_PROCESS_ENV, AgyAuthUrlKind, AgyAuthorizationUrl,
    AgyDriver, AgyDriverConfig, AgyLoginHandle, AgyProbeCache, AgyProbeResult, AgyProbeStatus,
    AgyUsageQuotaBucket, AgyUsageQuotaError, AgyUsageQuotaGroup, AgyUsageQuotaSnapshot,
    AgyVerificationChallenge, CODEX_ACP_BINARY_ENV, CODEX_DRIVER_ID, CodexDriver,
    CodexDriverConfig, CodexProbeCache, CodexProbeResult, CodexProbeStatus,
    DEFAULT_ACP_PROBE_TIMEOUT, DEFAULT_AGY_BINARY, DEFAULT_AGY_PROBE_ERROR_BACKOFF,
    DEFAULT_AGY_PROBE_STALE_TTL, DEFAULT_AGY_PROBE_TTL, DEFAULT_CODEX_ACP_BINARY,
    DEFAULT_CODEX_PROBE_ERROR_BACKOFF, DEFAULT_CODEX_PROBE_STALE_TTL, DEFAULT_CODEX_PROBE_TTL,
    build_agy_launch_spec, build_codex_launch_spec, check_agy_usage_quota_blocked_until_ms,
    clear_host_agy_oauth_credentials, earliest_agy_five_hour_reset_ms,
    extract_agy_quota_exhausted_from_pid_log, extract_agy_quota_exhausted_from_text,
    extract_agy_tier_from_session_extra, extract_agy_verification_from_pid_log,
    extract_agy_verification_from_text, extract_agy_verification_from_value, normalize_agy_tier,
    parse_agy_authorization_url, parse_agy_quota_reset_duration_ms, parse_agy_usage_quota_json,
    probe_agy_runtime, probe_codex_runtime, query_agy_usage_quota, read_agy_profile_email,
    read_codex_auth_metadata, resolve_acp_probe_timeout, resolve_agy_binary, resolve_agy_data_dirs,
    resolve_agy_host_gemini_dir, resolve_agy_quota_max_auto_resumes,
    resolve_agy_quota_resume_buffer_ms, resolve_agy_shared_process,
    resolve_agy_usage_quota_reset_at_ms, resolve_codex_acp_binary, resolve_codex_home_dir,
    start_agy_login, strip_trailing_agy_quota_banner, validate_agy_appeal_or_help_url,
    validate_agy_login_response, validate_agy_verification_url,
};
pub use error::{
    AcpError, AcpResult, DriverErrorDetails, QuotaExhaustedDetails, RpcErrorDetails,
    VerificationRequiredDetails,
};
pub use prompt_runner::{
    ACP_POST_OUTPUT_IDLE_TIMEOUT_ENV, ACP_THREAD_NAMESPACE, AcpPromptRunner, AcpPromptRunnerConfig,
    DEFAULT_IDLE_TIMEOUT, DEFAULT_POST_OUTPUT_IDLE_TIMEOUT, QuotaUsageChecker,
    QuotaUsageCheckerFuture, TurnSucceededCallback, TurnSuccessMetrics,
    build_acp_session_storage_key, clear_acp_session_state, clear_acp_session_state_and_usage,
    load_acp_session_id, load_acp_session_id_on_conn, save_acp_session_id,
};
pub use protocol::{
    ACP_PROTOCOL_VERSION, AgentCapabilities, AuthMethod, AvailableCommand, ClientCapabilities,
    CompactionUpdateInfo, ConfigOption, ConfigOptionChoice, ConfigOptionGroup, ConfigOptionValue,
    ConfigOptionsState, ContentBlock, EmbeddedResource, FileSystemCapabilities, ImplementationInfo,
    InitializeRequest, InitializeResponse, JsonRpcId, McpCapabilities, PermissionOption,
    PermissionOptionKind, PermissionOutcome, PlanEntry, PromptCapabilities,
    RequestPermissionParams, RequestPermissionResponse, SessionCancelParams, SessionCapabilities,
    SessionCloseParams, SessionInfoUpdateInfo, SessionLoadRequest, SessionLoadResponse,
    SessionMessageChunkInfo, SessionMessageInfo, SessionMode, SessionModeInfo, SessionModeState,
    SessionNewRequest, SessionNewResponse, SessionPromptRequest, SessionPromptResponse,
    SessionResumeRequest, SessionResumeResponse, SessionSetConfigOptionRequest,
    SessionSetConfigOptionResponse, SessionSetModeRequest, SessionSetModeResponse, SessionUpdate,
    SessionUpdateNotification, StopReason, SubagentSpawnedInfo, SubagentStateUpdate,
    SubagentStateUpdateInfo, SubagentUpdateInfo, TOOL_EXTRA_DETAIL, TOOL_EXTRA_SCHEDULE_CANCELLED,
    TOOL_EXTRA_SCHEDULE_WAIT_SECONDS, TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD, ToolCallInfo,
    ToolCallLocation, UsageUpdateInfo,
};
pub use session::{
    AcpPromptRequest, AcpSession, AcpSessionConfig, AcpSessionLifecycle, AcpTurnLiveness,
    AcpTurnResult, ActiveSubagentCheck, BackgroundSubagentState, ConfigAlignmentReport,
    DEFAULT_CANCEL_DRAIN_TIMEOUT, DEFAULT_SESSION_CLOSE_TIMEOUT, DesiredConfigAlignment,
    LoadedSessionResult, MAX_SCHEDULE_WAIT_GRACE, PermissionLivenessGuard, WatchdogTimeoutKind,
    build_session_update_params, spawn_inactivity_watchdog, spawn_turn_watchdog,
};
pub use session_catalog::{
    BackfillChatMessage, CodexResumableSession, SessionContextUsage, compact_snippet,
    find_codex_rollout_path, is_codex_boilerplate_user_text, is_safe_session_id,
    list_codex_resumable_sessions, read_codex_backfill_messages, read_codex_backfill_with_usage,
    strip_ads_bootstrap_history_prefix, truncate_text_chars,
};
pub use shared_process::{
    SHARED_SESSION_CLOSE_TIMEOUT, SHARED_SESSION_RELEASE_TIMEOUT, SharedProcessKey,
    is_command_mcp_server,
};
pub use supervisor::{
    ACP_SESSION_IDLE_TTL_ENV, AcpSessionSupervisor, AcpSupervisorConfig, DEFAULT_IDLE_TTL,
    DEFAULT_REAP_INTERVAL, SessionAttachMode, SupervisedSessionRequest, SupervisedTurnResult,
    resolve_acp_session_idle_ttl,
};
pub use transport::{
    ACP_RPC_TIMEOUT_ENV, AcpTransport, AcpTransportConfig, DEFAULT_GRACEFUL_EXIT_TIMEOUT,
    DEFAULT_LIFECYCLE_RPC_TIMEOUT, DEFAULT_RPC_TIMEOUT, DEFAULT_TERM_EXIT_TIMEOUT, PendingRpc,
    ServerRequestFuture, ServerRequestHandler, Subscription,
};
