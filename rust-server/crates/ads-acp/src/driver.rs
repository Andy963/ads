use std::collections::HashMap;
use std::path::PathBuf;

use serde_json::{Map, Value};

use crate::error::{AcpError, AcpResult, QuotaExhaustedDetails};
use crate::protocol::{
    ClientCapabilities, ConfigOptionsState, InitializeResponse, SessionMode, SessionModeState,
    SessionUpdate,
};
use crate::session::DesiredConfigAlignment;

#[derive(Debug, Clone, Default)]
pub struct AcpLaunchContext {
    pub session_key: String,
    pub workspace_root: PathBuf,
    pub working_directory: Option<PathBuf>,
    pub env: HashMap<String, String>,
}

#[derive(Debug, Clone, Default)]
pub struct AcpSessionContext {
    pub session_key: String,
    pub workspace_root: PathBuf,
    pub working_directory: Option<PathBuf>,
    pub mcp_servers: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpLaunchSpec {
    pub binary: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: HashMap<String, String>,
    pub clear_env: bool,
}

impl AcpLaunchSpec {
    pub fn new(binary: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
            args: Vec::new(),
            cwd: None,
            env: HashMap::new(),
            clear_env: false,
        }
    }

    pub fn with_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct PromptTurnObservation<'a> {
    pub response_text: &'a str,
    pub thought_text: &'a str,
    pub had_side_effects: bool,
}

impl PromptTurnObservation<'_> {
    pub fn has_non_message_activity(&self) -> bool {
        self.had_side_effects || !self.thought_text.trim().is_empty()
    }
}

/// Lightweight driver hook trait for concrete external ACP agents (Phase 2+).
///
/// The ACP kernel owns protocol framing, session lifecycle, capability discovery,
/// config alignment, streaming bridges, and process supervision. Concrete drivers
/// only customize launch arguments, extra `session/new` fields, optional alias
/// mapping, and agent-specific JSON-RPC error classification.
pub trait AcpDriver: Send + Sync {
    fn id(&self) -> &str;

    fn launch_spec(&self, context: &AcpLaunchContext) -> AcpResult<AcpLaunchSpec>;

    /// Returns whether compatible sessions for this driver may share a pooled ACP subprocess
    /// managed by [`crate::AcpSessionSupervisor`]. Defaults to `false` (1:1 process isolation).
    fn supports_shared_process(
        &self,
        _launch_context: &AcpLaunchContext,
        _session_context: &AcpSessionContext,
    ) -> bool {
        false
    }

    /// Builds the launch specification for a pooled shared subprocess. Defaults to
    /// [`Self::launch_spec`] with `cwd` cleared so the shared process does not pin a single
    /// workspace directory open across unrelated sessions.
    fn shared_launch_spec(&self, context: &AcpLaunchContext) -> AcpResult<AcpLaunchSpec> {
        let mut spec = self.launch_spec(context)?;
        spec.cwd = None;
        Ok(spec)
    }

    fn client_capabilities(&self, default: ClientCapabilities) -> ClientCapabilities {
        default
    }

    /// Optional local directories containing upstream agent transcripts and
    /// conversation metadata (for example Antigravity ACP `antigravity-acp` dirs).
    fn transcript_data_dirs(&self) -> Vec<PathBuf> {
        Vec::new()
    }

    fn extra_session_new_params(
        &self,
        _context: &AcpSessionContext,
        _initialize: Option<&InitializeResponse>,
    ) -> Map<String, Value> {
        Map::new()
    }

    fn intercept_non_json_stdout_line(&self, _line: &str) -> Option<AcpError> {
        None
    }

    fn normalize_session_update(
        &self,
        _session_id: &str,
        update: SessionUpdate,
    ) -> Option<SessionUpdate> {
        Some(update)
    }

    fn resolve_alignment(
        &self,
        _config_options: &ConfigOptionsState,
        _modes: Option<&SessionModeState>,
        desired: DesiredConfigAlignment,
    ) -> DesiredConfigAlignment {
        desired
    }

    fn map_model_id(&self, model: &str) -> String {
        model.to_string()
    }

    fn map_thought_level(&self, thought_level: &str) -> String {
        thought_level.to_string()
    }

    fn map_mode_id(&self, mode: &SessionMode) -> String {
        mode.as_wire_str().to_string()
    }

    fn map_rpc_error(
        &self,
        method: &str,
        code: i64,
        message: &str,
        data: Option<Value>,
    ) -> AcpError {
        if code == -32000 && looks_like_auth_error(message, data.as_ref()) {
            return AcpError::authentication_required(method, code, message, data);
        }
        AcpError::rpc(method, code, message, data)
    }

    /// Captures an optional per-process log byte offset before executing an RPC or turn so
    /// [`Self::enrich_error`] and [`Self::detect_turn_error`] only inspect bytes written
    /// during the current operation.
    fn snapshot_log_offset(&self, _pid: Option<u32>) -> Option<u64> {
        None
    }

    /// Captures an optional driver-specific conversation step cursor before sending
    /// `session/prompt` (for example Antigravity's read-only `steps` max `idx`) so post-turn
    /// error inspection only examines steps written during the current turn.
    fn snapshot_turn_baseline(&self, _session_id: &str) -> Option<i64> {
        None
    }

    /// Allows concrete drivers to enrich or reclassify an RPC/transport error using structured
    /// data or bytes appended to the subprocess's own log since `log_offset`.
    fn enrich_error(
        &self,
        error: AcpError,
        _pid: Option<u32>,
        _log_offset: Option<u64>,
    ) -> AcpError {
        error
    }

    /// Shared-process-aware variant of [`Self::enrich_error`]. When `shared_process` is true,
    /// drivers must avoid attributing sibling-session PID-log entries (such as another model
    /// family's 429 quota log) to an unrelated RPC error on this session.
    fn enrich_error_scoped(
        &self,
        error: AcpError,
        pid: Option<u32>,
        log_offset: Option<u64>,
        _shared_process: bool,
    ) -> AcpError {
        self.enrich_error(error, pid, log_offset)
    }

    /// Allows concrete drivers to enrich a `session/prompt` failure using subprocess logs,
    /// the session's pre-turn baseline cursor, and any streamed output/side effects observed
    /// before the failure. Defaults to returning `error` unchanged.
    fn enrich_prompt_error(
        &self,
        _session_id: &str,
        error: AcpError,
        _pid: Option<u32>,
        _log_offset: Option<u64>,
        _turn_baseline: Option<i64>,
        _observation: &PromptTurnObservation<'_>,
    ) -> AcpError {
        error
    }

    /// Inspects a non-cancelled completed turn for driver-specific terminal error banners
    /// (for example account verification blocks surfaced as short warning prose alongside
    /// a `VALIDATION_REQUIRED` log entry written after `log_offset`).
    fn detect_turn_error(
        &self,
        _response_text: &str,
        _pid: Option<u32>,
        _log_offset: Option<u64>,
    ) -> Option<AcpError> {
        None
    }

    /// Session-aware extension of [`Self::detect_turn_error`] that also receives the active
    /// `session_id`, pre-turn baseline cursor, and streamed output/side-effect observation.
    /// Defaults to delegating to [`Self::detect_turn_error`].
    fn detect_turn_error_for_session(
        &self,
        _session_id: &str,
        pid: Option<u32>,
        log_offset: Option<u64>,
        _turn_baseline: Option<i64>,
        observation: &PromptTurnObservation<'_>,
    ) -> Option<AcpError> {
        self.detect_turn_error(observation.response_text, pid, log_offset)
    }

    /// Inspects a non-cancelled completed turn for driver-specific quota exhaustion banners
    /// or per-process log entries written after `log_offset`, returning structured reset
    /// metadata while allowing the caller to preserve streamed output and the ACP session ID.
    fn detect_quota_exhausted(
        &self,
        _response_text: &str,
        _pid: Option<u32>,
        _log_offset: Option<u64>,
    ) -> Option<QuotaExhaustedDetails> {
        None
    }

    /// Session-aware extension of [`Self::detect_quota_exhausted`]. When `shared_process` is
    /// true, drivers must not attribute process-wide PID-log 429 entries from sibling sessions
    /// to a healthy turn on this session.
    fn detect_quota_exhausted_for_session(
        &self,
        _session_id: &str,
        response_text: &str,
        pid: Option<u32>,
        log_offset: Option<u64>,
        _turn_baseline: Option<i64>,
        shared_process: bool,
    ) -> Option<QuotaExhaustedDetails> {
        let effective_pid = (!shared_process).then_some(pid).flatten();
        self.detect_quota_exhausted(response_text, effective_pid, log_offset)
    }
}

fn looks_like_auth_error(message: &str, data: Option<&Value>) -> bool {
    let lower = message.to_ascii_lowercase();
    if lower.contains("auth")
        || lower.contains("login")
        || lower.contains("unauthenticated")
        || lower.contains("unauthorized")
    {
        return true;
    }
    data.and_then(|value| value.get("authMethods")).is_some()
}

/// Agent-agnostic driver backed by explicit binary, arguments, and optional overrides.
#[derive(Debug, Clone)]
pub struct GenericAcpDriver {
    id: String,
    binary: String,
    args: Vec<String>,
    env: HashMap<String, String>,
    clear_env: bool,
    extra_session_new_params: Map<String, Value>,
    model_aliases: HashMap<String, String>,
    thought_level_aliases: HashMap<String, String>,
    shared_process: bool,
}

impl GenericAcpDriver {
    pub fn new(id: impl Into<String>, binary: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            binary: binary.into(),
            args: Vec::new(),
            env: HashMap::new(),
            clear_env: false,
            extra_session_new_params: Map::new(),
            model_aliases: HashMap::new(),
            thought_level_aliases: HashMap::new(),
            shared_process: false,
        }
    }

    pub fn with_shared_process(mut self, enabled: bool) -> Self {
        self.shared_process = enabled;
        self
    }

    pub fn with_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    pub fn with_extra_session_new_param(mut self, key: impl Into<String>, value: Value) -> Self {
        self.extra_session_new_params.insert(key.into(), value);
        self
    }

    pub fn with_model_alias(
        mut self,
        alias: impl Into<String>,
        canonical: impl Into<String>,
    ) -> Self {
        self.model_aliases.insert(alias.into(), canonical.into());
        self
    }

    pub fn with_thought_level_alias(
        mut self,
        alias: impl Into<String>,
        canonical: impl Into<String>,
    ) -> Self {
        self.thought_level_aliases
            .insert(alias.into(), canonical.into());
        self
    }
}

impl AcpDriver for GenericAcpDriver {
    fn id(&self) -> &str {
        &self.id
    }

    fn launch_spec(&self, context: &AcpLaunchContext) -> AcpResult<AcpLaunchSpec> {
        let mut env = self.env.clone();
        env.extend(context.env.clone());
        let cwd = context.working_directory.clone().or_else(|| {
            (!context.workspace_root.as_os_str().is_empty()).then(|| context.workspace_root.clone())
        });
        Ok(AcpLaunchSpec {
            binary: self.binary.clone(),
            args: self.args.clone(),
            cwd,
            env,
            clear_env: self.clear_env,
        })
    }

    fn supports_shared_process(
        &self,
        _launch_context: &AcpLaunchContext,
        session_context: &AcpSessionContext,
    ) -> bool {
        self.shared_process
            && !session_context
                .mcp_servers
                .iter()
                .any(crate::shared_process::is_command_mcp_server)
    }

    fn extra_session_new_params(
        &self,
        _context: &AcpSessionContext,
        _initialize: Option<&InitializeResponse>,
    ) -> Map<String, Value> {
        self.extra_session_new_params.clone()
    }

    fn map_model_id(&self, model: &str) -> String {
        self.model_aliases
            .get(model)
            .cloned()
            .unwrap_or_else(|| model.to_string())
    }

    fn map_thought_level(&self, thought_level: &str) -> String {
        self.thought_level_aliases
            .get(thought_level)
            .cloned()
            .unwrap_or_else(|| thought_level.to_string())
    }
}
