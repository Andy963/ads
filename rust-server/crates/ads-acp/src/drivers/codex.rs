use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use ads_contract::time::now_unix_millis;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::bridge::AutoDenyPermissionHandler;
use crate::driver::{AcpDriver, AcpLaunchContext, AcpLaunchSpec, AcpSessionContext};
use crate::drivers::agy::resolve_acp_probe_timeout;
use crate::drivers::probe_cache::{ProbeCache, ProbeCacheValue};
use crate::error::{AcpError, AcpResult};
use crate::protocol::{
    AuthMethod, ClientCapabilities, ConfigOption, ConfigOptionValue, ConfigOptionsState,
    FileSystemCapabilities, PlanEntry, SessionMode, SessionModeState, SessionUpdate, ToolCallInfo,
};
use crate::session::{AcpSession, AcpSessionConfig, DesiredConfigAlignment};

pub const CODEX_DRIVER_ID: &str = "codex";
pub const CODEX_ACP_BINARY_ENV: &str = "ADS_CODEX_ACP_BIN";
pub const DEFAULT_CODEX_ACP_BINARY: &str = "codex-acp";
pub const DEFAULT_CODEX_PROBE_TTL: Duration = Duration::from_secs(300);
pub const DEFAULT_CODEX_PROBE_STALE_TTL: Duration = Duration::from_secs(300);
pub const DEFAULT_CODEX_PROBE_ERROR_BACKOFF: Duration = Duration::from_secs(30);

const MAX_AUTH_META_FILE_BYTES: u64 = 256 * 1024;
const MAX_UPDATE_PLAN_TRACKED: usize = 256;
const TOOL_TEXT_LIMIT: usize = 8_000;
const TOOL_TEXT_TRUNCATED: &str = "[Earlier output truncated]\n\n";
const TOOL_INPUT_TRUNCATED: &str = "\n\n[Truncated]";
const COMMAND_LINE_TRUNCATED: &str = "\n\n[Command truncated]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexDriverConfig {
    pub id: String,
    pub binary: String,
    pub codex_home: Option<PathBuf>,
    pub client_file_reads: bool,
    pub extra_args: Vec<String>,
    pub extra_env: HashMap<String, String>,
    pub probe_timeout: Duration,
}

impl Default for CodexDriverConfig {
    fn default() -> Self {
        let binary = env::var(CODEX_ACP_BINARY_ENV)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_CODEX_ACP_BINARY.to_string());
        Self {
            id: CODEX_DRIVER_ID.to_string(),
            binary,
            codex_home: None,
            client_file_reads: false,
            extra_args: Vec::new(),
            extra_env: HashMap::new(),
            probe_timeout: resolve_acp_probe_timeout(),
        }
    }
}

impl CodexDriverConfig {
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = id.into();
        self
    }

    pub fn with_binary(mut self, binary: impl Into<String>) -> Self {
        self.binary = binary.into();
        self
    }

    pub fn with_codex_home(mut self, codex_home: impl Into<PathBuf>) -> Self {
        self.codex_home = Some(codex_home.into());
        self
    }

    pub fn with_extra_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.extra_args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_env.insert(key.into(), value.into());
        self
    }

    pub fn with_probe_timeout(mut self, timeout: Duration) -> Self {
        self.probe_timeout = timeout;
        self
    }
}

/// Resolves the effective `CODEX_HOME` directory for a `CodexDriverConfig`, preferring
/// explicit config, then `extra_env`, then process `CODEX_HOME`, then `$HOME/.codex`.
pub fn resolve_codex_home_dir(config: &CodexDriverConfig) -> Option<PathBuf> {
    if let Some(explicit) = config
        .codex_home
        .as_deref()
        .filter(|path| !path.as_os_str().is_empty())
    {
        return Some(explicit.to_path_buf());
    }
    if let Some(env_home) = config
        .extra_env
        .get("CODEX_HOME")
        .map(String::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(PathBuf::from(env_home));
    }
    if let Ok(env_home) = env::var("CODEX_HOME") {
        let trimmed = env_home.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    config
        .extra_env
        .get("HOME")
        .or_else(|| config.extra_env.get("USERPROFILE"))
        .map(String::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(PathBuf::from))
        .or_else(|| env::var_os("USERPROFILE").map(PathBuf::from))
        .map(|home| home.join(".codex"))
}

/// Builds the ACP stdio launch specification for `codex-acp`, reusing persistent `CODEX_HOME`
/// credentials without forcing repeated logins.
pub fn build_codex_launch_spec(
    config: &CodexDriverConfig,
    context: &AcpLaunchContext,
) -> AcpResult<AcpLaunchSpec> {
    let mut base_env: HashMap<String, String> = env::vars().collect();
    base_env.extend(config.extra_env.clone());
    base_env.extend(context.env.clone());

    let mut launch_env = HashMap::new();
    for (key, value) in &base_env {
        let upper = key.to_ascii_uppercase();
        if matches!(
            upper.as_str(),
            "CHROME_CRASHPAD_PIPE_NAME" | "ELECTRON_RUN_AS_NODE" | "BROWSER"
        ) {
            continue;
        }
        launch_env.insert(key.clone(), value.clone());
    }

    if let Some(explicit_home) = config
        .codex_home
        .as_deref()
        .filter(|path| !path.as_os_str().is_empty())
    {
        let abs_home = absolutize_path(explicit_home)?;
        ensure_private_dir(&abs_home)?;
        launch_env.insert(
            "CODEX_HOME".to_string(),
            abs_home.to_string_lossy().to_string(),
        );
    }

    let cwd = context.working_directory.clone().or_else(|| {
        (!context.workspace_root.as_os_str().is_empty()).then(|| context.workspace_root.clone())
    });

    Ok(AcpLaunchSpec {
        binary: config.binary.clone(),
        args: config.extra_args.clone(),
        cwd,
        env: launch_env,
        clear_env: true,
    })
}

fn absolutize_path(path: &Path) -> AcpResult<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|error| {
                AcpError::Transport(format!("failed to resolve codex home path: {error}"))
            })
    }
}

fn ensure_private_dir(path: &Path) -> AcpResult<()> {
    let existed = path.exists();
    if !existed {
        fs::create_dir_all(path).map_err(|error| {
            AcpError::Transport(format!(
                "failed to create codex home directory {}: {error}",
                path.display()
            ))
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = fs::Permissions::from_mode(0o700);
            fs::set_permissions(path, perms).map_err(|error| {
                AcpError::Transport(format!(
                    "failed to chmod codex home directory {}: {error}",
                    path.display()
                ))
            })?;
        }
    }
    Ok(())
}

#[derive(Default)]
struct UpdatePlanTracker {
    order: VecDeque<String>,
    active: HashSet<String>,
}

impl UpdatePlanTracker {
    fn track(&mut self, key: &str, status: Option<&str>, is_update_plan: bool) -> bool {
        if is_update_plan && self.active.insert(key.to_string()) {
            self.order.push_back(key.to_string());
            while self.order.len() > MAX_UPDATE_PLAN_TRACKED {
                if let Some(oldest) = self.order.pop_front() {
                    self.active.remove(&oldest);
                } else {
                    break;
                }
            }
        }
        if !self.active.contains(key) {
            return false;
        }
        if matches!(
            status,
            Some("completed" | "failed" | "cancelled" | "declined")
        ) {
            self.active.remove(key);
            self.order.retain(|entry| entry != key);
        }
        true
    }
}

pub struct CodexDriver {
    config: CodexDriverConfig,
    update_plan_calls: StdMutex<UpdatePlanTracker>,
}

impl CodexDriver {
    pub fn new(config: CodexDriverConfig) -> Self {
        Self {
            config,
            update_plan_calls: StdMutex::new(UpdatePlanTracker::default()),
        }
    }

    pub fn from_env() -> Self {
        Self::new(CodexDriverConfig::default())
    }

    pub fn config(&self) -> &CodexDriverConfig {
        &self.config
    }

    fn track_update_plan(&self, key: &str, status: Option<&str>, is_update_plan: bool) -> bool {
        self.update_plan_calls
            .lock()
            .expect("update_plan lock")
            .track(key, status, is_update_plan)
    }
}

const CODEX_KNOWN_THOUGHT_LEVELS: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

fn match_codex_model_candidate(
    candidate: &str,
    config_options: &ConfigOptionsState,
) -> Option<(String, Option<String>)> {
    let model_option = config_options.resolve_model()?;
    let option_values = model_option.flattened_values();
    if option_values.is_empty() {
        return None;
    }

    let stripped_candidates = [
        candidate,
        candidate.strip_prefix("openai/").unwrap_or(candidate),
    ];
    for probe in stripped_candidates {
        let probe = probe.trim();
        if probe.is_empty() {
            continue;
        }
        if let Some(entry) = option_values.iter().find(|entry| entry.value == probe) {
            return Some((entry.value.clone(), None));
        }
        if let Some(entry) = option_values.iter().find(|entry| {
            entry.value.eq_ignore_ascii_case(probe) || entry.name.eq_ignore_ascii_case(probe)
        }) {
            return Some((entry.value.clone(), None));
        }

        let mut family_matches: Vec<(&str, &str)> = Vec::new();
        for entry in &option_values {
            for sep in ['-', '/'] {
                let prefix = format!("{}{}", entry.value, sep);
                if probe.len() > prefix.len() && probe[..prefix.len()].eq_ignore_ascii_case(&prefix)
                {
                    family_matches.push((entry.value.as_str(), &probe[prefix.len()..]));
                }
            }
        }
        family_matches.sort_by_key(|(family, _)| std::cmp::Reverse(family.len()));
        for (family, suffix) in family_matches {
            let suffix_lower = suffix.trim().to_ascii_lowercase();
            let suffix_supported = CODEX_KNOWN_THOUGHT_LEVELS.contains(&suffix_lower.as_str())
                || config_options.resolve_thought_level().is_some_and(|opt| {
                    opt.flattened_values()
                        .iter()
                        .any(|v| v.value.eq_ignore_ascii_case(&suffix_lower))
                });
            if suffix_supported {
                return Some((family.to_string(), Some(suffix_lower)));
            }
        }
    }

    None
}

fn match_codex_thought_level(
    candidate: &str,
    config_options: &ConfigOptionsState,
) -> Option<String> {
    let Some(thought_option) = config_options.resolve_thought_level() else {
        return Some(candidate.to_string());
    };
    let values = thought_option.flattened_values();
    if values.is_empty() {
        return Some(candidate.to_string());
    }
    let find_supported = |target: &str| -> Option<String> {
        values
            .iter()
            .find(|entry| {
                entry.value.eq_ignore_ascii_case(target) || entry.name.eq_ignore_ascii_case(target)
            })
            .map(|entry| entry.value.clone())
    };
    if let Some(exact) = find_supported(candidate) {
        return Some(exact);
    }
    let fallbacks: &[&str] = match candidate {
        "minimal" => &["minimal", "low", "medium"],
        "low" => &["low", "minimal", "medium"],
        "medium" => &["medium", "low", "high"],
        "high" => &["high", "xhigh", "medium", "max"],
        "xhigh" | "max" | "ultra" => &["xhigh", "max", "high", "medium"],
        _ => &[],
    };
    fallbacks.iter().find_map(|level| find_supported(level))
}

impl AcpDriver for CodexDriver {
    fn id(&self) -> &str {
        &self.config.id
    }

    fn launch_spec(&self, context: &AcpLaunchContext) -> AcpResult<AcpLaunchSpec> {
        build_codex_launch_spec(&self.config, context)
    }

    fn client_capabilities(&self, mut default: ClientCapabilities) -> ClientCapabilities {
        default.fs = Some(FileSystemCapabilities {
            read_text_file: self.config.client_file_reads,
            write_text_file: false,
        });
        default.terminal = false;
        default.subagents = Some(json!({}));
        default
    }

    fn map_model_id(&self, model: &str) -> String {
        let trimmed = model.trim();
        trimmed
            .strip_prefix("codex:")
            .map(str::trim)
            .unwrap_or(trimmed)
            .to_string()
    }

    fn map_thought_level(&self, thought_level: &str) -> String {
        thought_level.trim().to_ascii_lowercase()
    }

    fn map_rpc_error(
        &self,
        method: &str,
        code: i64,
        message: &str,
        data: Option<Value>,
    ) -> AcpError {
        if is_codex_auth_error(code, message, data.as_ref()) {
            return AcpError::authentication_required(method, code, message, data);
        }
        AcpError::rpc(method, code, message, data)
    }

    fn resolve_alignment(
        &self,
        config_options: &ConfigOptionsState,
        modes: Option<&SessionModeState>,
        mut desired: DesiredConfigAlignment,
    ) -> DesiredConfigAlignment {
        if let Some(raw_model) = desired.model.take() {
            let mapped = self.map_model_id(&raw_model);
            if !mapped.is_empty() {
                let has_model_catalog = config_options
                    .resolve_model()
                    .is_some_and(|option| !option.flattened_values().is_empty());
                if has_model_catalog {
                    if let Some((canonical_model, extracted_thought)) =
                        match_codex_model_candidate(&mapped, config_options)
                    {
                        desired.model = Some(canonical_model);
                        if let Some(thought) = extracted_thought
                            && desired
                                .thought_level
                                .as_deref()
                                .is_none_or(|value| value.trim().is_empty())
                        {
                            desired.thought_level = Some(thought);
                        }
                    }
                } else {
                    desired.model = Some(mapped);
                }
            }
        }

        if let Some(raw_thought) = desired.thought_level.take() {
            let mapped = self.map_thought_level(&raw_thought);
            if !mapped.is_empty() {
                desired.thought_level = match_codex_thought_level(&mapped, config_options);
            }
        }

        if let Some(mode) = desired.mode.take() {
            desired.mode = coerce_codex_mode(mode, config_options, modes);
        }

        desired
    }

    fn normalize_session_update(
        &self,
        session_id: &str,
        update: SessionUpdate,
    ) -> Option<SessionUpdate> {
        match update {
            SessionUpdate::ToolCall(mut info) => {
                let is_plan = info.title.as_deref().is_some_and(is_update_plan_title)
                    || info
                        .raw_input
                        .as_ref()
                        .and_then(|v| v.get("plan"))
                        .is_some_and(Value::is_array);
                let key = format!("{session_id}\0{}", info.tool_call_id);
                if self.track_update_plan(&key, info.status.as_deref(), is_plan) {
                    return extract_codex_plan_entries(info.raw_input.as_ref())
                        .map(|entries| SessionUpdate::Plan { entries });
                }
                normalize_codex_tool_call(&mut info);
                Some(SessionUpdate::ToolCall(info))
            }
            SessionUpdate::ToolCallUpdate(mut info) => {
                let is_plan = info.title.as_deref().is_some_and(is_update_plan_title)
                    || info
                        .raw_input
                        .as_ref()
                        .and_then(|v| v.get("plan"))
                        .is_some_and(Value::is_array);
                let key = format!("{session_id}\0{}", info.tool_call_id);
                if self.track_update_plan(&key, info.status.as_deref(), is_plan) {
                    return extract_codex_plan_entries(info.raw_input.as_ref())
                        .map(|entries| SessionUpdate::Plan { entries });
                }
                normalize_codex_tool_call(&mut info);
                Some(SessionUpdate::ToolCallUpdate(info))
            }
            other => Some(other),
        }
    }
}

fn is_codex_auth_error(code: i64, message: &str, data: Option<&Value>) -> bool {
    if data.and_then(|value| value.get("authMethods")).is_some() {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    if lower.contains("unauthenticated")
        || lower.contains("unauthorized")
        || lower.contains("authentication required")
        || lower.contains("not logged in")
        || lower.contains("codex login")
        || lower.contains("sign in")
        || lower.contains("token expired")
        || lower.contains("invalid api key")
        || lower.contains("missing api key")
    {
        return true;
    }
    if code == -32000 {
        if crate::error::is_context_overflow_rpc_payload(code, message, data)
            || crate::error::is_stream_reading_eof_rpc_payload(code, message, data)
        {
            return false;
        }
        let is_transient_upstream = data
            .and_then(ads_native::is_transient_upstream_payload)
            .unwrap_or(false)
            || ads_native::is_transient_upstream_model_error(message);
        return !is_transient_upstream;
    }
    false
}

fn mode_is_supported(
    candidate: &str,
    config_options: &ConfigOptionsState,
    modes: Option<&SessionModeState>,
) -> bool {
    if let Some(modes) = modes
        && !modes.available_modes.is_empty()
    {
        return modes
            .available_modes
            .iter()
            .any(|entry| entry.id == candidate);
    }
    if let Some(mode_option) = config_options.resolve_mode() {
        return mode_option.supports_value(candidate);
    }
    false
}

fn coerce_codex_mode(
    mode: SessionMode,
    config_options: &ConfigOptionsState,
    modes: Option<&SessionModeState>,
) -> Option<SessionMode> {
    let has_catalog = modes.is_some_and(|m| !m.available_modes.is_empty())
        || config_options.resolve_mode().is_some();
    let fallback_default = || {
        (!has_catalog || mode_is_supported("default", config_options, modes))
            .then_some(SessionMode::Default)
    };
    match mode {
        SessionMode::Default => fallback_default(),
        SessionMode::Plan => {
            if !has_catalog || mode_is_supported("plan", config_options, modes) {
                Some(SessionMode::Plan)
            } else if mode_is_supported("read-only", config_options, modes) {
                Some(SessionMode::Custom("read-only".to_string()))
            } else if mode_is_supported("readonly", config_options, modes) {
                Some(SessionMode::Custom("readonly".to_string()))
            } else {
                fallback_default()
            }
        }
        SessionMode::AcceptEdits => {
            if !has_catalog || mode_is_supported("accept-edits", config_options, modes) {
                Some(SessionMode::AcceptEdits)
            } else if mode_is_supported("auto", config_options, modes) {
                Some(SessionMode::Custom("auto".to_string()))
            } else if mode_is_supported("workspace-write", config_options, modes) {
                Some(SessionMode::Custom("workspace-write".to_string()))
            } else if mode_is_supported("full-access", config_options, modes) {
                Some(SessionMode::Custom("full-access".to_string()))
            } else {
                fallback_default()
            }
        }
        SessionMode::Custom(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed == "default" {
                fallback_default()
            } else if trimmed == "plan" {
                coerce_codex_mode(SessionMode::Plan, config_options, modes)
            } else if trimmed == "accept-edits" {
                coerce_codex_mode(SessionMode::AcceptEdits, config_options, modes)
            } else if !has_catalog || mode_is_supported(trimmed, config_options, modes) {
                Some(SessionMode::Custom(trimmed.to_string()))
            } else {
                fallback_default()
            }
        }
    }
}

fn is_update_plan_title(title: &str) -> bool {
    let lower = title.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "update_plan" | "run update_plan" | "running update_plan" | "update plan"
    )
}

fn is_generic_command_title(title: &str) -> bool {
    matches!(
        title.trim().to_ascii_lowercase().as_str(),
        "running command"
            | "run command"
            | "executing command"
            | "execute command"
            | "shell"
            | "bash"
            | "command"
            | "exec_command"
    )
}

fn extract_codex_plan_entries(raw_input: Option<&Value>) -> Option<Vec<PlanEntry>> {
    let items = raw_input?
        .get("plan")
        .or_else(|| raw_input?.get("steps"))?
        .as_array()?;
    let mut entries = Vec::with_capacity(items.len());
    for item in items {
        let Some(content) = item
            .get("step")
            .or_else(|| item.get("title"))
            .or_else(|| item.get("content"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let status = match item.get("status").and_then(Value::as_str) {
            Some("done" | "completed") => "completed".to_string(),
            Some("in_progress" | "running") => "in_progress".to_string(),
            Some(other) => other.to_string(),
            None => "pending".to_string(),
        };
        entries.push(PlanEntry {
            content: content.to_string(),
            priority: Some("medium".to_string()),
            status: Some(status),
            extra: Map::new(),
        });
    }
    Some(entries)
}

fn normalize_codex_tool_call(info: &mut ToolCallInfo) {
    if let Some(title) = info.title.as_mut() {
        *title = bound_tail_text(title, TOOL_TEXT_LIMIT, TOOL_TEXT_TRUNCATED);
    }

    let input_obj = info.raw_input.as_ref().and_then(Value::as_object);
    let output_obj = info.raw_output.as_ref().and_then(Value::as_object);

    let command = extract_command_string(input_obj)
        .or_else(|| extract_command_string(output_obj))
        .map(|value| bound_command_text(&value, TOOL_TEXT_LIMIT));

    let cwd = first_non_empty_str(
        input_obj,
        &["cwd", "workdir", "working_dir", "workingDirectory", "Cwd"],
    )
    .or_else(|| first_non_empty_str(output_obj, &["cwd", "workdir", "working_dir"]))
    .map(|value| bound_tail_text(value, TOOL_TEXT_LIMIT, TOOL_TEXT_TRUNCATED));

    let aggregated_output = first_str(
        output_obj,
        &[
            "aggregatedOutput",
            "aggregated_output",
            "combinedOutput",
            "combined_output",
            "output",
            "stdout",
        ],
    )
    .map(|value| bound_tail_text(value, TOOL_TEXT_LIMIT, TOOL_TEXT_TRUNCATED));

    let exit_code = output_obj.and_then(|obj| {
        obj.get("exitCode")
            .or_else(|| obj.get("exit_code"))
            .and_then(Value::as_i64)
    });

    if info.kind.is_none() && command.is_some() {
        info.kind = Some("execute".to_string());
    }
    if let Some(raw_input) = info.raw_input.as_mut() {
        *raw_input = sanitize_json_value(raw_input.clone(), TOOL_TEXT_LIMIT, 0, true);
    }
    if let Some(raw_output) = info.raw_output.as_mut() {
        *raw_output = sanitize_json_value(raw_output.clone(), TOOL_TEXT_LIMIT, 0, false);
    }
    for item in &mut info.content {
        *item =
            ads_contract::text_sanitize::strip_inline_image_data_urls_in_json(std::mem::take(item));
    }

    let mut normalized_exec = Map::new();
    if let Some(command) = command {
        if info
            .title
            .as_deref()
            .is_none_or(|title| title.trim().is_empty() || is_generic_command_title(title))
        {
            info.title = Some(command.clone());
        }
        normalized_exec.insert("command".to_string(), Value::String(command));
    }
    if let Some(cwd) = cwd {
        normalized_exec.insert("cwd".to_string(), Value::String(cwd));
    }
    if let Some(aggregated_output) = aggregated_output {
        normalized_exec.insert(
            "aggregatedOutput".to_string(),
            Value::String(aggregated_output),
        );
    }
    if let Some(exit_code) = exit_code {
        normalized_exec.insert("exitCode".to_string(), json!(exit_code));
        info.extra.insert("exit_code".to_string(), json!(exit_code));
    }
    if !normalized_exec.is_empty() {
        info.extra
            .insert("normalized".to_string(), Value::Object(normalized_exec));
    }
}

fn extract_command_string(obj: Option<&Map<String, Value>>) -> Option<String> {
    let obj = obj?;
    for key in [
        "command",
        "commandLine",
        "command_line",
        "cmd",
        "CommandLine",
    ] {
        let Some(value) = obj.get(key) else {
            continue;
        };
        if let Some(text) = value.as_str().map(str::trim).filter(|v| !v.is_empty()) {
            return Some(text.to_string());
        }
        if let Some(items) = value.as_array() {
            let parts: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
            if !parts.is_empty() {
                return Some(parts.join(" "));
            }
        }
    }
    None
}

fn first_non_empty_str<'a>(obj: Option<&'a Map<String, Value>>, keys: &[&str]) -> Option<&'a str> {
    let obj = obj?;
    for key in keys {
        if let Some(text) = obj
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Some(text);
        }
    }
    None
}

fn first_str<'a>(obj: Option<&'a Map<String, Value>>, keys: &[&str]) -> Option<&'a str> {
    let obj = obj?;
    for key in keys {
        if let Some(text) = obj.get(*key).and_then(Value::as_str) {
            return Some(text);
        }
    }
    None
}

fn bound_tail_text(text: &str, limit: usize, prefix: &str) -> String {
    let stripped = ads_contract::text_sanitize::strip_inline_image_data_urls(text);
    let text = stripped.as_ref();
    if text.len() <= limit {
        return text.to_string();
    }
    let keep = limit.saturating_sub(prefix.len());
    let mut start = text.len().saturating_sub(keep);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    format!("{prefix}{}", &text[start..])
}

fn bound_head_text(text: &str, limit: usize, suffix: &str) -> String {
    let stripped = ads_contract::text_sanitize::strip_inline_image_data_urls(text);
    let text = stripped.as_ref();
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit.saturating_sub(suffix.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &text[..end])
}

fn bound_command_text(text: &str, limit: usize) -> String {
    bound_head_text(text, limit, COMMAND_LINE_TRUNCATED)
}

fn sanitize_json_value(
    value: Value,
    text_limit: usize,
    depth: usize,
    preserve_head: bool,
) -> Value {
    const MAX_DEPTH: usize = 8;
    const MAX_ITEMS: usize = 128;
    if depth >= MAX_DEPTH {
        return Value::String("[truncated nested value]".to_string());
    }
    match value {
        Value::String(text) => Value::String(if preserve_head {
            bound_head_text(&text, text_limit, TOOL_INPUT_TRUNCATED)
        } else {
            bound_tail_text(&text, text_limit, TOOL_TEXT_TRUNCATED)
        }),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .take(MAX_ITEMS)
                .map(|item| sanitize_json_value(item, text_limit, depth + 1, preserve_head))
                .collect(),
        ),
        Value::Object(mut map) => {
            ads_contract::text_sanitize::sanitize_structured_image_block(&mut map);
            let mut next = Map::new();
            for (k, v) in map.into_iter().take(MAX_ITEMS) {
                next.insert(
                    k,
                    sanitize_json_value(v, text_limit, depth + 1, preserve_head),
                );
            }
            Value::Object(next)
        }
        other => other,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexProbeStatus {
    Ready,
    BinaryNotFound,
    AuthenticationRequired,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexProbeResult {
    pub status: CodexProbeStatus,
    pub binary_path: Option<String>,
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_email: Option<String>,
    pub auth_methods: Vec<AuthMethod>,
    pub models: Vec<ConfigOptionValue>,
    pub thought_levels: Vec<ConfigOptionValue>,
    pub modes: Option<SessionModeState>,
    pub config_options: Vec<ConfigOption>,
    pub message: Option<String>,
    pub probed_at_ms: i64,
}

#[derive(Deserialize)]
struct CodexAuthFileMeta {
    #[serde(default)]
    auth_mode: Option<Value>,
    #[serde(default)]
    tokens: Option<Value>,
    #[serde(default, rename = "OPENAI_API_KEY")]
    openai_api_key: Option<Value>,
    #[serde(default)]
    email: Option<Value>,
    #[serde(default)]
    account_email: Option<Value>,
}

fn normalize_email(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 254
        || trimmed
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return None;
    }
    let mut parts = trimmed.split('@');
    let local = parts.next()?;
    let domain = parts.next()?;
    if parts.next().is_some()
        || local.is_empty()
        || domain.is_empty()
        || !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
    {
        return None;
    }
    Some(trimmed.to_string())
}

/// Detects non-secret Codex auth metadata (`auth_method` and optional email) from `$CODEX_HOME/auth.json`
/// or environment variables, without ever returning or logging credential tokens or API keys.
pub fn read_codex_auth_metadata(config: &CodexDriverConfig) -> (Option<String>, Option<String>) {
    if let Some(codex_home) = resolve_codex_home_dir(config) {
        let auth_path = codex_home.join("auth.json");
        if let Ok(meta) = fs::symlink_metadata(&auth_path)
            && meta.file_type().is_file()
            && meta.len() > 0
            && meta.len() <= MAX_AUTH_META_FILE_BYTES
            && let Ok(file) = File::open(&auth_path)
        {
            let mut bytes = Vec::new();
            if file
                .take(MAX_AUTH_META_FILE_BYTES + 1)
                .read_to_end(&mut bytes)
                .is_ok()
                && !bytes.is_empty()
                && (bytes.len() as u64) <= MAX_AUTH_META_FILE_BYTES
                && let Ok(parsed) = serde_json::from_slice::<CodexAuthFileMeta>(&bytes)
            {
                let email = [parsed.account_email, parsed.email]
                    .into_iter()
                    .flatten()
                    .find_map(|value| value.as_str().and_then(normalize_email));
                let mode = parsed
                    .auth_mode
                    .as_ref()
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .or_else(|| {
                        if parsed.tokens.as_ref().is_some_and(Value::is_object) {
                            Some("chatgpt".to_string())
                        } else if parsed
                            .openai_api_key
                            .as_ref()
                            .and_then(Value::as_str)
                            .is_some_and(|v| !v.trim().is_empty())
                        {
                            Some("api_key".to_string())
                        } else {
                            None
                        }
                    });
                if mode.is_some() || email.is_some() {
                    return (mode, email);
                }
            }
        }
    }

    let lookup_env = |key: &str| -> Option<String> {
        if let Some(value) = config.extra_env.get(key) {
            Some(value.clone())
        } else {
            env::var(key).ok()
        }
    };
    let has_env_key = ["CODEX_API_KEY", "OPENAI_API_KEY"]
        .iter()
        .any(|key| lookup_env(key).is_some_and(|value| !value.trim().is_empty()));
    if has_env_key {
        return (Some("api_key".to_string()), None);
    }
    (None, None)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Resolves a `codex-acp` executable path from `configured`, `ADS_CODEX_ACP_BIN`, or `PATH`.
pub fn resolve_codex_acp_binary(configured: Option<&str>) -> Option<PathBuf> {
    let raw = configured
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            env::var(CODEX_ACP_BINARY_ENV)
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_CODEX_ACP_BINARY.to_string());

    let candidate = Path::new(&raw);
    if candidate.is_absolute() || raw.contains(std::path::MAIN_SEPARATOR) || raw.contains('/') {
        return is_executable_file(candidate).then(|| candidate.to_path_buf());
    }

    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let full = dir.join(&raw);
        if is_executable_file(&full) {
            return Some(full);
        }
        #[cfg(windows)]
        {
            for ext in ["exe", "cmd", "bat"] {
                let with_ext = dir.join(format!("{raw}.{ext}"));
                if is_executable_file(&with_ext) {
                    return Some(with_ext);
                }
            }
        }
    }
    None
}

/// Probes `codex-acp` binary readiness, version, auth status, and available models/reasoning levels.
pub async fn probe_codex_runtime(
    config: &CodexDriverConfig,
    workspace_root: &Path,
) -> CodexProbeResult {
    let probed_at_ms = now_unix_millis();
    let Some(binary_path) = resolve_codex_acp_binary(Some(&config.binary)) else {
        return CodexProbeResult {
            status: CodexProbeStatus::BinaryNotFound,
            binary_path: None,
            version: None,
            auth_method: None,
            account_email: None,
            auth_methods: Vec::new(),
            models: Vec::new(),
            thought_levels: Vec::new(),
            modes: None,
            config_options: Vec::new(),
            message: Some(format!(
                "Codex ACP binary '{}' not found (install @agentclientprotocol/codex-acp or set {CODEX_ACP_BINARY_ENV}).",
                config.binary
            )),
            probed_at_ms,
        };
    };
    let binary_str = binary_path.to_string_lossy().to_string();

    let mut effective_config = config.clone();
    effective_config.binary = binary_str.clone();
    let timeout = if effective_config.probe_timeout.is_zero() {
        resolve_acp_probe_timeout()
    } else {
        effective_config.probe_timeout
    };

    let driver: Arc<dyn AcpDriver> = Arc::new(CodexDriver::new(effective_config.clone()));
    let launch_ctx = AcpLaunchContext {
        session_key: "codex-probe".to_string(),
        workspace_root: workspace_root.to_path_buf(),
        working_directory: None,
        env: HashMap::new(),
    };
    let session_ctx = AcpSessionContext {
        session_key: "codex-probe".to_string(),
        workspace_root: workspace_root.to_path_buf(),
        working_directory: None,
        mcp_servers: Vec::new(),
    };
    let session_config = AcpSessionConfig {
        transport: crate::transport::AcpTransportConfig::default().with_rpc_timeout(timeout),
        ..Default::default()
    };

    let session = match AcpSession::spawn(
        driver,
        &launch_ctx,
        Arc::new(AutoDenyPermissionHandler),
        session_config,
    )
    .await
    {
        Ok(session) => session,
        Err(error) => {
            return probe_error_result(Some(binary_str), None, Vec::new(), error, probed_at_ms);
        }
    };

    let init = match session.initialize().await {
        Ok(init) => init,
        Err(error) => {
            session.shutdown().await;
            return probe_error_result(Some(binary_str), None, Vec::new(), error, probed_at_ms);
        }
    };
    let version = init.agent_info.as_ref().map(|info| info.version.clone());
    let auth_methods = init.auth_methods.clone();

    let new_session_res = session.new_session(&session_ctx).await;
    if new_session_res.is_ok() {
        let close_timeout = timeout.min(crate::session::DEFAULT_SESSION_CLOSE_TIMEOUT);
        let _ = session.close_session_best_effort(close_timeout).await;
    }
    session.shutdown().await;

    match new_session_res {
        Ok(created) => {
            let cfg_state = ConfigOptionsState::from_vec(created.config_options.clone());
            let models = cfg_state
                .resolve_model()
                .map(|opt| {
                    opt.flattened_values()
                        .into_iter()
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let thought_levels = cfg_state
                .resolve_thought_level()
                .map(|opt| {
                    opt.flattened_values()
                        .into_iter()
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let (auth_method, account_email) = read_codex_auth_metadata(&effective_config);
            CodexProbeResult {
                status: CodexProbeStatus::Ready,
                binary_path: Some(binary_str),
                version,
                auth_method,
                account_email,
                auth_methods,
                models,
                thought_levels,
                modes: created.modes,
                config_options: created.config_options,
                message: None,
                probed_at_ms,
            }
        }
        Err(error) => {
            probe_error_result(Some(binary_str), version, auth_methods, error, probed_at_ms)
        }
    }
}

fn probe_error_result(
    binary_path: Option<String>,
    version: Option<String>,
    auth_methods: Vec<AuthMethod>,
    error: AcpError,
    probed_at_ms: i64,
) -> CodexProbeResult {
    let status = if error.is_auth_required() {
        CodexProbeStatus::AuthenticationRequired
    } else {
        CodexProbeStatus::Error
    };
    CodexProbeResult {
        status,
        binary_path,
        version,
        auth_method: None,
        account_email: None,
        auth_methods,
        models: Vec::new(),
        thought_levels: Vec::new(),
        modes: None,
        config_options: Vec::new(),
        message: Some(error.to_string()),
        probed_at_ms,
    }
}

impl ProbeCacheValue for CodexProbeResult {
    fn is_ready(&self) -> bool {
        self.status == CodexProbeStatus::Ready
    }

    fn is_transient_error(&self) -> bool {
        self.status == CodexProbeStatus::Error
    }

    fn account_email(&self) -> Option<&str> {
        self.account_email.as_deref()
    }
}

/// Thread-safe cached prober for `codex-acp`.
pub struct CodexProbeCache {
    inner: ProbeCache<CodexProbeResult>,
}

impl Default for CodexProbeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl CodexProbeCache {
    pub fn new() -> Self {
        Self {
            inner: ProbeCache::new(
                DEFAULT_CODEX_PROBE_STALE_TTL,
                DEFAULT_CODEX_PROBE_ERROR_BACKOFF,
            ),
        }
    }

    pub fn with_policy(stale_ttl: Duration, error_backoff: Duration) -> Self {
        Self {
            inner: ProbeCache::with_policy(stale_ttl, error_backoff),
        }
    }

    pub async fn cached(&self, cache_key: &str) -> Option<CodexProbeResult> {
        self.inner.cached_at(cache_key, Instant::now()).await
    }

    pub async fn invalidate(&self, cache_key: &str) {
        self.inner.invalidate(cache_key).await;
    }

    pub async fn get_or_probe(
        &self,
        cache_key: &str,
        ttl: Duration,
        config: &CodexDriverConfig,
        workspace_root: &Path,
    ) -> CodexProbeResult {
        let disk_email_before = self.read_disk_email_if_cached(cache_key, config).await;
        let captured_epoch = match self
            .inner
            .lookup_cached_or_epoch(cache_key, ttl, Instant::now(), disk_email_before.as_deref())
            .await
        {
            Ok(hit) => return hit,
            Err(epoch) => epoch,
        };
        let fresh = probe_codex_runtime(config, workspace_root).await;
        let disk_email_after = if fresh.status == CodexProbeStatus::Error {
            self.read_disk_email_if_cached(cache_key, config).await
        } else {
            None
        };
        self.inner
            .commit_probe_result(
                cache_key,
                ttl,
                Instant::now(),
                captured_epoch,
                fresh,
                disk_email_after.as_deref(),
            )
            .await
    }

    async fn read_disk_email_if_cached(
        &self,
        cache_key: &str,
        config: &CodexDriverConfig,
    ) -> Option<String> {
        if !self.inner.has_ready_account_email(cache_key).await {
            return None;
        }
        let cfg = config.clone();
        tokio::task::spawn_blocking(move || read_codex_auth_metadata(&cfg).1)
            .await
            .ok()
            .flatten()
    }

    #[cfg(test)]
    async fn cached_at(&self, cache_key: &str, now: Instant) -> Option<CodexProbeResult> {
        self.inner.cached_at(cache_key, now).await
    }

    #[cfg(test)]
    async fn get_or_probe_at<F>(
        &self,
        cache_key: &str,
        ttl: Duration,
        now: Instant,
        disk_account_email: Option<&str>,
        probe_fn: F,
    ) -> CodexProbeResult
    where
        F: FnOnce() -> CodexProbeResult,
    {
        let captured_epoch = match self
            .inner
            .lookup_cached_or_epoch(cache_key, ttl, now, disk_account_email)
            .await
        {
            Ok(hit) => return hit,
            Err(epoch) => epoch,
        };
        let fresh = probe_fn();
        self.inner
            .commit_probe_result(
                cache_key,
                ttl,
                now,
                captured_epoch,
                fresh,
                disk_account_email,
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_tool_call_info_strips_inline_image_base64_before_truncation() {
        let oversized_b64 = "D".repeat(TOOL_TEXT_LIMIT + 2_000);
        let mut info = ToolCallInfo {
            tool_call_id: "call-codex-img".to_string(),
            title: Some("run screenshot".to_string()),
            kind: Some("execute".to_string()),
            status: Some("completed".to_string()),
            content: vec![json!({
                "type": "image",
                "mimeType": "image/png",
                "data": oversized_b64
            })],
            locations: Vec::new(),
            raw_input: Some(json!({"command": "screenshot"})),
            raw_output: Some(json!({
                "stdout": format!("ok data:image/png;base64,{oversized_b64} done")
            })),
            extra: Map::new(),
        };

        normalize_codex_tool_call(&mut info);

        let expected_bytes = (TOOL_TEXT_LIMIT + 2_000) * 3 / 4;
        assert_eq!(
            info.raw_output.as_ref().unwrap()["stdout"],
            json!(format!(
                "ok [omitted data:image/png base64, ~{expected_bytes} bytes] done"
            ))
        );
        assert_eq!(
            info.extra["normalized"]["aggregatedOutput"],
            json!(format!(
                "ok [omitted data:image/png base64, ~{expected_bytes} bytes] done"
            ))
        );
        assert_eq!(
            info.content[0]["data"],
            json!(format!(
                "[omitted data:image/png base64, ~{expected_bytes} bytes]"
            ))
        );
    }

    fn sample_codex_ready(model_id: &str, email: Option<&str>) -> CodexProbeResult {
        CodexProbeResult {
            status: CodexProbeStatus::Ready,
            binary_path: Some("/usr/bin/codex-acp".to_string()),
            version: Some("0.9.1".to_string()),
            auth_method: Some("chatgpt".to_string()),
            account_email: email.map(str::to_string),
            auth_methods: Vec::new(),
            models: vec![ConfigOptionValue {
                value: model_id.to_string(),
                name: format!("Model {model_id}"),
                description: None,
            }],
            thought_levels: vec![ConfigOptionValue {
                value: "high".to_string(),
                name: "High".to_string(),
                description: None,
            }],
            modes: None,
            config_options: Vec::new(),
            message: None,
            probed_at_ms: 1_000,
        }
    }

    fn sample_codex_status(status: CodexProbeStatus, message: &str) -> CodexProbeResult {
        CodexProbeResult {
            status,
            binary_path: (status != CodexProbeStatus::BinaryNotFound)
                .then(|| "/usr/bin/codex-acp".to_string()),
            version: Some("0.9.1".to_string()),
            auth_method: None,
            account_email: None,
            auth_methods: Vec::new(),
            models: Vec::new(),
            thought_levels: Vec::new(),
            modes: None,
            config_options: Vec::new(),
            message: Some(message.to_string()),
            probed_at_ms: 2_000,
        }
    }

    #[tokio::test]
    async fn codex_probe_cache_retains_ready_across_transient_error_expires_and_invalidates() {
        let cache = CodexProbeCache::with_policy(Duration::from_secs(300), Duration::from_secs(30));
        let ttl = Duration::from_secs(300);
        let t0 = Instant::now();

        // 1. Cold-start transient Error is backed off briefly and NOT pinned for the full positive TTL.
        let mut probe_calls = 0usize;
        let first = cache
            .get_or_probe_at("default", ttl, t0, None, || {
                probe_calls += 1;
                sample_codex_status(CodexProbeStatus::Error, "temporary spawn failure")
            })
            .await;
        assert_eq!(first.status, CodexProbeStatus::Error);
        assert_eq!(probe_calls, 1);

        // Within 30s backoff -> served from backoff without re-probing.
        let during_backoff = cache
            .get_or_probe_at("default", ttl, t0 + Duration::from_secs(10), None, || {
                probe_calls += 1;
                sample_codex_ready("gpt-5.3-codex", Some("alice@example.com"))
            })
            .await;
        assert_eq!(during_backoff.status, CodexProbeStatus::Error);
        assert_eq!(probe_calls, 1);

        // Past 30s backoff (well before 300s positive TTL) -> retries and transitions to Ready.
        let recovered = cache
            .get_or_probe_at("default", ttl, t0 + Duration::from_secs(31), None, || {
                probe_calls += 1;
                sample_codex_ready("gpt-5.3-codex", Some("alice@example.com"))
            })
            .await;
        assert_eq!(recovered.status, CodexProbeStatus::Ready);
        assert_eq!(recovered.models[0].value, "gpt-5.3-codex");
        assert_eq!(probe_calls, 2);

        // 2. Positive TTL expires; transient Error enters bounded fallback and retains Ready catalog.
        let t_fail1 = t0 + Duration::from_secs(332);
        let retained = cache
            .get_or_probe_at("default", ttl, t_fail1, Some("alice@example.com"), || {
                probe_calls += 1;
                sample_codex_status(CodexProbeStatus::Error, "rpc timeout #1")
            })
            .await;
        assert_eq!(retained.status, CodexProbeStatus::Ready);
        assert_eq!(retained.models[0].value, "gpt-5.3-codex");
        assert_eq!(probe_calls, 3);

        // Inside retry backoff -> serves retained Ready without spawning another probe.
        let retained_cached = cache
            .get_or_probe_at(
                "default",
                ttl,
                t_fail1 + Duration::from_secs(10),
                Some("alice@example.com"),
                || {
                    probe_calls += 1;
                    sample_codex_status(CodexProbeStatus::Error, "should not run")
                },
            )
            .await;
        assert_eq!(retained_cached.status, CodexProbeStatus::Ready);
        assert_eq!(probe_calls, 3);

        // After retry backoff -> re-probes, fails transiently again, retains Ready without extending window.
        let t_fail2 = t_fail1 + Duration::from_secs(35);
        let retained_again = cache
            .get_or_probe_at("default", ttl, t_fail2, Some("alice@example.com"), || {
                probe_calls += 1;
                sample_codex_status(CodexProbeStatus::Error, "rpc timeout #2")
            })
            .await;
        assert_eq!(retained_again.status, CodexProbeStatus::Ready);
        assert_eq!(probe_calls, 4);

        // 3. Past bounded stale_ttl from t_fail1 -> cached_at returns None and probe error clears catalog.
        let t_expired = t_fail1 + Duration::from_secs(301);
        assert!(cache.cached_at("default", t_expired).await.is_none());
        let expired = cache
            .get_or_probe_at("default", ttl, t_expired, Some("alice@example.com"), || {
                probe_calls += 1;
                sample_codex_status(CodexProbeStatus::Error, "still failing")
            })
            .await;
        assert_eq!(expired.status, CodexProbeStatus::Error);
        assert!(expired.models.is_empty());
        assert_eq!(probe_calls, 5);

        // 4. Deterministic failures (AuthenticationRequired, BinaryNotFound) and account switch
        //    immediately invalidate retained Ready entries.
        let t_ready2 = t_expired + Duration::from_secs(40);
        let ready2 = cache
            .get_or_probe_at("default", ttl, t_ready2, Some("alice@example.com"), || {
                sample_codex_ready("gpt-5.4", Some("alice@example.com"))
            })
            .await;
        assert_eq!(ready2.status, CodexProbeStatus::Ready);

        // Disk account switched to bob@example.com + transient Error -> immediately invalidated.
        let switched_err = cache
            .get_or_probe_at(
                "default",
                ttl,
                t_ready2 + Duration::from_secs(1),
                Some("bob@example.com"),
                || sample_codex_status(CodexProbeStatus::Error, "transient after switch"),
            )
            .await;
        assert_eq!(switched_err.status, CodexProbeStatus::Error);
        assert!(switched_err.models.is_empty());

        // Restore Ready, then fail with AuthenticationRequired -> immediately invalidated.
        let t_ready3 = t_ready2 + Duration::from_secs(40);
        let ready3 = cache
            .get_or_probe_at("default", ttl, t_ready3, Some("bob@example.com"), || {
                sample_codex_ready("gpt-5.4", Some("bob@example.com"))
            })
            .await;
        assert_eq!(ready3.status, CodexProbeStatus::Ready);

        let auth_err = cache
            .get_or_probe_at(
                "default",
                ttl,
                t_ready3 + Duration::from_secs(301),
                Some("bob@example.com"),
                || sample_codex_status(CodexProbeStatus::AuthenticationRequired, "sign in"),
            )
            .await;
        assert_eq!(auth_err.status, CodexProbeStatus::AuthenticationRequired);
        assert!(auth_err.models.is_empty());

        // Restore Ready, then fail with BinaryNotFound -> immediately invalidated.
        let t_ready4 = t_ready3 + Duration::from_secs(605);
        let ready4 = cache
            .get_or_probe_at("default", ttl, t_ready4, Some("bob@example.com"), || {
                sample_codex_ready("gpt-5.4", Some("bob@example.com"))
            })
            .await;
        assert_eq!(ready4.status, CodexProbeStatus::Ready);

        let missing = cache
            .get_or_probe_at(
                "default",
                ttl,
                t_ready4 + Duration::from_secs(301),
                Some("bob@example.com"),
                || sample_codex_status(CodexProbeStatus::BinaryNotFound, "not found"),
            )
            .await;
        assert_eq!(missing.status, CodexProbeStatus::BinaryNotFound);
        assert!(missing.models.is_empty());

        // 5. Concurrent invalidation is isolated per key: invalidating "other" while "default"
        //    is mid-probe must not disrupt "default"'s fallback retention or caching, while
        //    invalidating "default" mid-probe must prevent resurrecting stale state.
        let t_iso = t_ready4 + Duration::from_secs(605);
        let _ = cache
            .get_or_probe_at("default", ttl, t_iso, Some("bob@example.com"), || {
                sample_codex_ready("gpt-5.4", Some("bob@example.com"))
            })
            .await;
        let _ = cache
            .get_or_probe_at("other", ttl, t_iso, Some("other@example.com"), || {
                sample_codex_ready("gpt-5.3-codex", Some("other@example.com"))
            })
            .await;
        let t_iso_probe = t_iso + Duration::from_secs(301);
        let captured_default_epoch = cache
            .inner
            .lookup_cached_or_epoch("default", ttl, t_iso_probe, Some("bob@example.com"))
            .await
            .expect_err("positive ttl expired");
        cache.invalidate("other").await;
        let retained_after_other_inv = cache
            .inner
            .commit_probe_result(
                "default",
                ttl,
                t_iso_probe,
                captured_default_epoch,
                sample_codex_status(CodexProbeStatus::Error, "transient while other invalidated"),
                Some("bob@example.com"),
            )
            .await;
        assert_eq!(retained_after_other_inv.status, CodexProbeStatus::Ready);
        assert_eq!(retained_after_other_inv.models[0].value, "gpt-5.4");
        assert!(cache.cached_at("other", t_iso_probe).await.is_none());

        // Invalidating the same key mid-probe must prevent caching or resurrecting fallback.
        let t_same_inv = t_iso_probe + Duration::from_secs(35);
        let captured_same_epoch = cache
            .inner
            .lookup_cached_or_epoch("default", ttl, t_same_inv, Some("bob@example.com"))
            .await
            .expect_err("backoff elapsed");
        cache.invalidate("default").await;
        let raw_err = cache
            .inner
            .commit_probe_result(
                "default",
                ttl,
                t_same_inv,
                captured_same_epoch,
                sample_codex_status(
                    CodexProbeStatus::Error,
                    "transient while default invalidated",
                ),
                Some("bob@example.com"),
            )
            .await;
        assert_eq!(raw_err.status, CodexProbeStatus::Error);
        assert!(cache.cached_at("default", t_same_inv).await.is_none());

        // 6. Smaller caller TTL caps an earlier error backoff and extreme durations never panic.
        let large_cache = CodexProbeCache::with_policy(Duration::MAX, Duration::MAX);
        let err_stored = large_cache
            .get_or_probe_at("k", Duration::from_secs(300), t0, None, || {
                sample_codex_status(CodexProbeStatus::Error, "initial error")
            })
            .await;
        assert_eq!(err_stored.status, CodexProbeStatus::Error);
        let retried_with_small_ttl = large_cache
            .get_or_probe_at(
                "k",
                Duration::from_secs(10),
                t0 + Duration::from_secs(12),
                None,
                || sample_codex_ready("gpt-5.4", None),
            )
            .await;
        assert_eq!(retried_with_small_ttl.status, CodexProbeStatus::Ready);
    }

    #[test]
    fn codex_map_rpc_error_keeps_context_overflow_separate_from_auth_and_nested_401() {
        let driver = CodexDriver::new(CodexDriverConfig::default());

        let overflow = driver.map_rpc_error(
            "session/prompt",
            -32000,
            "turn failed",
            Some(json!({ "codexErrorInfo": { "ContextWindowExceeded": {} } })),
        );
        assert!(overflow.is_context_overflow());
        assert!(!overflow.is_auth_required());

        let nested_401 = driver.map_rpc_error(
            "session/prompt",
            -32000,
            "context window exceeded",
            Some(json!({
                "error": {
                    "codexErrorInfo": {
                        "unauthorized": { "httpStatusCode": 401 }
                    }
                }
            })),
        );
        assert!(nested_401.is_auth_required());
        assert!(!nested_401.is_context_overflow());

        let nested_eof = driver.map_rpc_error(
            "session/prompt",
            -32000,
            "upstream stream dropped",
            Some(json!({ "error": { "message": "stream reading error: unexpected EOF" } })),
        );
        assert!(!nested_eof.is_auth_required());
        assert!(nested_eof.is_stream_reading_eof());
        assert!(nested_eof.is_retryable());
    }
}
