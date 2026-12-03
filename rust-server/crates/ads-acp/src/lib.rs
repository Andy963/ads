pub mod agy_transcript;
pub mod bridge;
pub mod driver;
pub mod drivers;
pub mod error;
pub mod prompt_runner;
pub mod protocol;
pub mod session;
pub mod supervisor;
pub mod transport;

pub use agy_transcript::{
    AgyChildDiscovery, AgyChildEvent, AgyConversationSummary, AgyTranscriptSyncResult,
    agy_account_id_from_runtime_id, agy_transcript_path_for, bound_command_json_for_history,
    bound_patch_json_for_history, derive_acp_dir_and_conv_id, discover_agy_child_transcript,
    is_agy_runtime_id, is_safe_agy_conversation_id, parse_agy_timestamp_ms,
    query_agy_conversation_summary, sync_agy_transcript,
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
    AGY_DRIVER_ID, AGY_HOST_CLI_DIR_NAME, AGY_NO_BROWSER_PREFIX, AgyAuthConfig, AgyAuthMethod,
    AgyAuthUrlKind, AgyAuthorizationUrl, AgyDriver, AgyDriverConfig, AgyIsolatedProfile,
    AgyLoginHandle, AgyProbeCache, AgyProbeResult, AgyProbeStatus, AgyProfileMode,
    AgyUsageQuotaBucket, AgyUsageQuotaError, AgyUsageQuotaGroup, AgyUsageQuotaSnapshot,
    CODEX_ACP_BINARY_ENV, CODEX_DRIVER_ID, CodexDriver, CodexDriverConfig, CodexProbeCache,
    CodexProbeResult, CodexProbeStatus, DEFAULT_ACP_PROBE_TIMEOUT, DEFAULT_AGY_BINARY,
    DEFAULT_AGY_PROBE_TTL, DEFAULT_CODEX_ACP_BINARY, DEFAULT_CODEX_PROBE_TTL, PreparedAgyProfile,
    agy_usage_quota_unsupported_reason, build_agy_launch_spec, build_codex_launch_spec,
    clear_host_agy_oauth_credentials, extract_agy_tier_from_session_extra,
    has_host_agy_oauth_credentials, import_host_agy_oauth_credentials, logout_agy_profile,
    normalize_agy_tier, parse_agy_authorization_url, parse_agy_usage_quota_json,
    prepare_agy_isolated_profile, probe_agy_runtime, probe_codex_runtime, query_agy_usage_quota,
    read_agy_profile_email, read_codex_auth_metadata, resolve_acp_probe_timeout,
    resolve_agy_binary, resolve_agy_data_dirs, resolve_agy_host_gemini_dir,
    resolve_agy_profile_dir, resolve_codex_acp_binary, resolve_codex_home_dir, start_agy_login,
    sync_agy_profile_credentials_to_host, validate_agy_login_response,
};
pub use error::{AcpError, AcpResult, DriverErrorDetails, RpcErrorDetails};
pub use prompt_runner::{
    ACP_POST_OUTPUT_IDLE_TIMEOUT_ENV, ACP_THREAD_NAMESPACE, AcpPromptRunner, AcpPromptRunnerConfig,
    DEFAULT_IDLE_TIMEOUT, DEFAULT_POST_OUTPUT_IDLE_TIMEOUT,
};
pub use protocol::{
    ACP_PROTOCOL_VERSION, AgentCapabilities, AuthMethod, AvailableCommand, ClientCapabilities,
    CompactionUpdateInfo, ConfigOption, ConfigOptionChoice, ConfigOptionGroup, ConfigOptionValue,
    ConfigOptionsState, ContentBlock, EmbeddedResource, FileSystemCapabilities, ImplementationInfo,
    InitializeRequest, InitializeResponse, JsonRpcId, McpCapabilities, PermissionOption,
    PermissionOptionKind, PermissionOutcome, PlanEntry, PromptCapabilities,
    RequestPermissionParams, RequestPermissionResponse, SessionCancelParams, SessionCapabilities,
    SessionInfoUpdateInfo, SessionLoadRequest, SessionLoadResponse, SessionMessageChunkInfo,
    SessionMessageInfo, SessionMode, SessionModeInfo, SessionModeState, SessionNewRequest,
    SessionNewResponse, SessionPromptRequest, SessionPromptResponse, SessionResumeRequest,
    SessionResumeResponse, SessionSetConfigOptionRequest, SessionSetConfigOptionResponse,
    SessionSetModeRequest, SessionSetModeResponse, SessionUpdate, SessionUpdateNotification,
    StopReason, SubagentSpawnedInfo, SubagentStateUpdate, SubagentStateUpdateInfo,
    SubagentUpdateInfo, TOOL_EXTRA_DETAIL, TOOL_EXTRA_SCHEDULE_CANCELLED,
    TOOL_EXTRA_SCHEDULE_WAIT_SECONDS, TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD, ToolCallInfo,
    ToolCallLocation, UsageUpdateInfo,
};
pub use session::{
    AcpPromptRequest, AcpSession, AcpSessionConfig, AcpSessionLifecycle, AcpTurnLiveness,
    AcpTurnResult, ActiveSubagentCheck, BackgroundSubagentState, ConfigAlignmentReport,
    DEFAULT_CANCEL_DRAIN_TIMEOUT, DesiredConfigAlignment, LoadedSessionResult,
    MAX_SCHEDULE_WAIT_GRACE, PermissionLivenessGuard, WatchdogTimeoutKind,
    build_session_update_params, spawn_inactivity_watchdog, spawn_turn_watchdog,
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
