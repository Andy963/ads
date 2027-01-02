use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime};

use ads_contract::time::now_unix_millis;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::task::JoinHandle;
use url::Url;

use crate::agy_transcript::parse_agy_timestamp_ms;
use crate::bridge::AutoDenyPermissionHandler;
use crate::driver::{
    AcpDriver, AcpLaunchContext, AcpLaunchSpec, AcpSessionContext, PromptTurnObservation,
};
use crate::drivers::probe_cache::{ProbeCache, ProbeCacheValue};
use crate::error::{
    AcpError, AcpResult, DriverErrorDetails, QuotaExhaustedDetails, STREAM_READING_EOF_DRIVER_KIND,
    VerificationRequiredDetails,
};
use crate::protocol::{
    AuthMethod, ClientCapabilities, ConfigOption, ConfigOptionValue, ConfigOptionsState,
    FileSystemCapabilities, InitializeResponse, PlanEntry, SessionMode, SessionModeState,
    SessionUpdate, TOOL_EXTRA_DETAIL, TOOL_EXTRA_SCHEDULE_CANCELLED,
    TOOL_EXTRA_SCHEDULE_WAIT_SECONDS, TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD, ToolCallInfo,
    is_success_tool_call_status, is_terminal_tool_call_status, strip_reserved_ads_tool_extras,
};
use crate::session::{AcpSession, AcpSessionConfig, DesiredConfigAlignment};

pub const AGY_DRIVER_ID: &str = "agy";
pub const AGY_OAUTH_AUTH_METHOD: &str = "oauth-personal";
pub const AGY_BINARY_ENV: &str = "ADS_AGY_BIN";
pub const DEFAULT_AGY_BINARY: &str = "agy";
pub const AGY_APP_DATA_DIR_NAME: &str = "antigravity-acp";
pub const AGY_HOST_CLI_DIR_NAME: &str = "antigravity-cli";
pub const AGY_AUTH_STDOUT_PREFIX: &str = "Open the following link to authenticate the ACP server: ";
pub const AGY_NO_BROWSER_PREFIX: &str = "No browser is available here";
pub const AGY_CODE_REDIRECT_URI: &str = "https://antigravity.google/oauth-callback";
/// Default host-environment guidance appended to Antigravity ACP sessions managed by ADS.
pub const AGY_ADS_HOST_SYSTEM_PROMPT_APPEND: &str = concat!(
    "Host runtime note (ADS ACP): ",
    "This session runs inside a single-turn ACP host whose idle subprocesses are reclaimed after inactivity. ",
    "Do not create out-of-turn daemon schedules (schedule with IsDaemon=true); ",
    "for recurring or persisted background jobs, ask the user to configure ADS's built-in Scheduler. ",
    "When waiting for subagents or async commands within a turn, avoid tight manage_task polling loops. ",
    "Before ending a turn or reporting back from a subagent, cancel unneeded background tasks via manage_task and scope recursive searches away from build/dependency directories (prefer git grep or exclude target/ and node_modules/) so orphaned tasks do not block turn completion. ",
    "ADS Web does not open file:// links; do not format file references as file:// URLs, and use short filenames (or minimal relative paths only when needed for disambiguation)."
);
pub const DEFAULT_AGY_PROBE_TTL: Duration = Duration::from_secs(300);
pub const DEFAULT_AGY_PROBE_STALE_TTL: Duration = Duration::from_secs(300);
pub const DEFAULT_AGY_PROBE_ERROR_BACKOFF: Duration = Duration::from_secs(30);
pub const AGENT_PROBE_TIMEOUT_ENV: &str = "ADS_AGENT_PROBE_TIMEOUT_MS";
pub const ACP_PROBE_TIMEOUT_ENV: &str = "ADS_ACP_PROBE_TIMEOUT_MS";
pub const DEFAULT_ACP_PROBE_TIMEOUT: Duration = Duration::from_secs(60);
pub const AGY_QUOTA_RESUME_BUFFER_MS: i64 = 30_000;
pub const AGY_QUOTA_MAX_AUTO_RESUME_DELAY_MS: i64 = 24 * 60 * 60 * 1_000;
pub const AGY_QUOTA_DEFAULT_MAX_AUTO_RESUMES: u32 = 2;
pub const AGY_QUOTA_MAX_AUTO_RESUMES_ENV: &str = "ADS_AGY_QUOTA_MAX_AUTO_RESUMES";
pub const AGY_QUOTA_RESUME_BUFFER_MS_ENV: &str = "ADS_AGY_QUOTA_RESUME_BUFFER_MS";
pub const AGY_SHARED_PROCESS_ENV: &str = "ADS_AGY_SHARED_PROCESS";
pub const AGY_QUOTA_CONTINUATION_PROMPT: &str = "The previous turn paused because your Antigravity personal quota was exhausted, and the quota reset window has now elapsed. Resume the interrupted task from the current state: inspect the workspace, git status/diff, PR/review state, and any subagent/background task status before acting so you do not blindly replay already-completed side effects, then finish the remaining work.";

fn is_falsy_toggle(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

pub fn resolve_agy_shared_process() -> bool {
    env::var(AGY_SHARED_PROCESS_ENV)
        .ok()
        .is_none_or(|value| !is_falsy_toggle(&value))
}

pub fn resolve_agy_quota_max_auto_resumes() -> u32 {
    env::var(AGY_QUOTA_MAX_AUTO_RESUMES_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(AGY_QUOTA_DEFAULT_MAX_AUTO_RESUMES)
}

pub fn resolve_agy_quota_resume_buffer_ms() -> i64 {
    env::var(AGY_QUOTA_RESUME_BUFFER_MS_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|value| *value >= 0 && *value <= 30 * 60 * 1_000)
        .unwrap_or(AGY_QUOTA_RESUME_BUFFER_MS)
}

pub fn resolve_acp_probe_timeout() -> Duration {
    [ACP_PROBE_TIMEOUT_ENV, AGENT_PROBE_TIMEOUT_ENV]
        .iter()
        .find_map(|key| {
            env::var(key)
                .ok()
                .and_then(|value| value.trim().parse::<u64>().ok())
                .filter(|ms| *ms > 0)
        })
        .map_or(DEFAULT_ACP_PROBE_TIMEOUT, Duration::from_millis)
}

const DEFAULT_LOGIN_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_AUTHORIZATION_URL_LEN: usize = 16_384;
const MAX_UPDATE_STEPS_TRACKED: usize = 256;
const MAX_LOGIN_STDERR_TAIL: usize = 32;
const MAX_USAGE_OUTPUT_BYTES: usize = 1024 * 1024;
const MAX_USAGE_ERROR_DETAIL_CHARS: usize = 240;
const MAX_VERIFICATION_LOG_READ_BYTES: u64 = 256 * 1024;
const MAX_VERIFICATION_JSON_SCAN_BYTES: usize = 16 * 1024;
const MAX_QUOTA_BANNER_CHARS: usize = 400;
const MAX_PARSABLE_QUOTA_DURATION_MS: i64 = 30 * 24 * 60 * 60 * 1_000;
const MAX_VERIFICATION_BANNER_CHARS: usize = 1024;
const AGY_STEP_USER_INPUT: i64 = 14;
const AGY_STEP_PLANNER_RESPONSE: i64 = 15;
const AGY_STEP_ERROR_MESSAGE: i64 = 17;
const AGY_STEP_CHECKPOINT: i64 = 23;
const AGY_STEP_STATUS_DONE: i64 = 3;
const MAX_AGY_ERROR_PAYLOAD_BYTES: usize = 64 * 1024;
const AGY_CONVERSATION_DB_BUSY_TIMEOUT: Duration = Duration::from_millis(200);
const AGY_NETWORK_ISSUE_BANNER: &str =
    "there was a network issue connecting to the server, please try again.";
const DEFAULT_VERIFICATION_MESSAGE: &str = "Verify your account to continue.";
const DEFAULT_VERIFICATION_LINK_TEXT: &str = "Verify your account";
const TOOL_TEXT_LIMIT: usize = 8_000;
const TOOL_TEXT_TRUNCATED: &str = "[Earlier output truncated]\n\n";
const TOOL_INPUT_TRUNCATED: &str = "\n\n[Truncated]";
const COMMAND_LINE_TRUNCATED: &str = "\n\n[Command truncated]";
const KNOWN_THOUGHT_LEVELS: [&str; 5] = ["minimal", "low", "medium", "high", "xhigh"];

/// Environment variables stripped before launching `agy` so ambient API keys, project overrides,
/// or inherited Electron Crashpad pipes cannot interfere with host Google OAuth.
const REMOVED_HOST_ENV_KEYS: &[&str] = &[
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "AGY_ACP_CCPA_PROJECT",
    "AGY_ACP_ENABLE_OAUTH",
    "BROWSER",
    "ELECTRON_RUN_AS_NODE",
    "CHROME_CRASHPAD_PIPE_NAME",
];

const PROFILE_TOKEN_FILES: [&str; 7] = [
    "antigravity-oauth-token",
    "acp_token.json",
    "oauth_creds.json",
    "google_accounts.json",
    "mcp-oauth-tokens-v2.json",
    "credentials.json",
    "token.json",
];
const MAX_OAUTH_META_FILE_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyDriverConfig {
    pub id: String,
    pub binary: String,
    /// Optional override for the host `.gemini` directory (used by tests to avoid touching
    /// the real `~/.gemini` state). Production leaves this `None` so `agy` uses `~/.gemini/antigravity-cli`.
    pub host_gemini_dir: Option<PathBuf>,
    pub system_prompt_append: Option<String>,
    pub disable_telemetry: bool,
    pub process_per_session: bool,
    /// When `true` (default unless `ADS_AGY_SHARED_PROCESS` is falsy or `process_per_session` is
    /// enabled), compatible Antigravity sessions share a pooled `agy acp` subprocess.
    pub shared_process: bool,
    pub client_file_reads: bool,
    pub extra_args: Vec<String>,
    pub extra_env: HashMap<String, String>,
    pub probe_timeout: Duration,
}

impl Default for AgyDriverConfig {
    fn default() -> Self {
        let binary = env::var(AGY_BINARY_ENV)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_AGY_BINARY.to_string());
        Self {
            id: AGY_DRIVER_ID.to_string(),
            binary,
            host_gemini_dir: None,
            system_prompt_append: None,
            disable_telemetry: true,
            process_per_session: false,
            shared_process: resolve_agy_shared_process(),
            client_file_reads: false,
            extra_args: Vec::new(),
            extra_env: HashMap::new(),
            probe_timeout: resolve_acp_probe_timeout(),
        }
    }
}

impl AgyDriverConfig {
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = id.into();
        self
    }

    pub fn with_binary(mut self, binary: impl Into<String>) -> Self {
        self.binary = binary.into();
        self
    }

    pub fn with_host_gemini_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        if !dir.as_os_str().is_empty() {
            self.host_gemini_dir = Some(dir);
        }
        self
    }

    pub fn with_system_prompt_append(mut self, prompt: impl Into<String>) -> Self {
        let prompt = prompt.into();
        if !prompt.trim().is_empty() {
            self.system_prompt_append = Some(prompt);
        }
        self
    }

    pub fn with_process_per_session(mut self, enabled: bool) -> Self {
        self.process_per_session = enabled;
        self
    }

    pub fn with_shared_process(mut self, enabled: bool) -> Self {
        self.shared_process = enabled;
        self
    }

    pub fn with_disable_telemetry(mut self, enabled: bool) -> Self {
        self.disable_telemetry = enabled;
        self
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_env.insert(key.into(), value.into());
        self
    }
}

/// Resolves the host user's `.gemini` root directory (`~/.gemini` unless explicitly overridden).
pub fn resolve_agy_host_gemini_dir(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit
        && !path.as_os_str().is_empty()
    {
        return Some(path.to_path_buf());
    }
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(|home| PathBuf::from(home).join(".gemini"))
}

fn remove_file_if_present(path: &Path) -> AcpResult<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_file() || meta.file_type().is_symlink() {
                fs::remove_file(path).map_err(|error| {
                    AcpError::Transport(format!(
                        "failed to remove stale agy credential file {}: {error}",
                        path.display()
                    ))
                })?;
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(AcpError::Transport(format!(
            "failed to inspect agy credential file {}: {error}",
            path.display()
        ))),
    }
}

/// Removes OAuth token files from host `<host_gemini_dir>/antigravity-cli/` (and legacy
/// `<host_gemini_dir>/antigravity-acp/`) while preserving `settings.json`, `brain/`,
/// `conversations/`, `log/`, and all other host state.
pub fn clear_host_agy_oauth_credentials(host_gemini_dir: &Path) -> AcpResult<()> {
    for sub in [AGY_HOST_CLI_DIR_NAME, AGY_APP_DATA_DIR_NAME] {
        let dir = host_gemini_dir.join(sub);
        if !dir.exists() {
            continue;
        }
        for file_name in PROFILE_TOKEN_FILES {
            remove_file_if_present(&dir.join(file_name))?;
        }
    }
    Ok(())
}

/// Builds the full launch specification for spawning `agy acp`.
pub fn build_agy_launch_spec(
    config: &AgyDriverConfig,
    context: &AcpLaunchContext,
) -> AcpResult<AcpLaunchSpec> {
    let (mut args, launch_env) = prepare_agy_command_parts(config, &context.env, true)?;
    args.extend(config.extra_args.clone());

    let cwd = context.working_directory.clone().or_else(|| {
        (!context.workspace_root.as_os_str().is_empty()).then(|| context.workspace_root.clone())
    });

    Ok(AcpLaunchSpec {
        binary: config.binary.clone(),
        args,
        cwd,
        env: launch_env,
        clear_env: true,
    })
}

fn prepare_agy_command_parts(
    config: &AgyDriverConfig,
    extra_env: &HashMap<String, String>,
    include_stdio_flags: bool,
) -> AcpResult<(Vec<String>, HashMap<String, String>)> {
    let mut base_env: HashMap<String, String> = env::vars().collect();
    base_env.extend(config.extra_env.clone());
    base_env.extend(extra_env.clone());

    let mut args = vec!["acp".to_string()];
    if include_stdio_flags {
        args.push("--stdio".to_string());
        if config.disable_telemetry {
            args.push("--disable-telemetry".to_string());
        }
        if config.process_per_session {
            args.push("--process-per-session".to_string());
        }
    }

    if let Some(host_dir) = config.host_gemini_dir.as_deref() {
        args.push("--gemini-dir".to_string());
        args.push(host_dir.to_string_lossy().to_string());
        args.push("--app-data-dir".to_string());
        args.push(AGY_HOST_CLI_DIR_NAME.to_string());
    }

    let launch_env = build_host_default_env(&base_env, config.host_gemini_dir.as_deref());
    Ok((args, launch_env))
}

fn build_host_default_env(
    base_env: &HashMap<String, String>,
    host_gemini_dir: Option<&Path>,
) -> HashMap<String, String> {
    let mut env = HashMap::new();
    for (key, value) in base_env {
        let upper = key.to_ascii_uppercase();
        if REMOVED_HOST_ENV_KEYS.contains(&upper.as_str()) {
            continue;
        }
        env.insert(key.clone(), value.clone());
    }

    // `agy` 1.5 ignores AGY_ACP_FORCE_FILE_STORAGE for personal OAuth unless it detects SSH.
    let ssh_connection = base_env
        .get("SSH_CONNECTION")
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("127.0.0.1 0 127.0.0.1 0")
        .to_string();
    env.insert("SSH_CONNECTION".to_string(), ssh_connection);
    env.insert("AGY_ACP_FORCE_FILE_STORAGE".to_string(), "1".to_string());
    env.insert(
        "AGY_CLI_DISABLE_AUTO_UPDATE".to_string(),
        "true".to_string(),
    );
    env.insert("PYTHONUNBUFFERED".to_string(), "1".to_string());

    if let Some(dir) = host_gemini_dir
        && !dir.as_os_str().is_empty()
    {
        env.insert("GEMINI_HOME".to_string(), dir.to_string_lossy().to_string());
        if dir.file_name() == Some(OsStr::new(".gemini"))
            && let Some(parent) = dir.parent()
            && !parent.as_os_str().is_empty()
        {
            let home_str = parent.to_string_lossy().to_string();
            env.insert("HOME".to_string(), home_str.clone());
            #[cfg(windows)]
            {
                env.insert("USERPROFILE".to_string(), home_str);
            }
        }
    }

    if !env.contains_key("SSL_CERT_FILE")
        && !env.contains_key("SSL_CERT_DIR")
        && let Some(bundle) = discover_linux_ca_bundle(base_env)
    {
        env.insert(
            "SSL_CERT_FILE".to_string(),
            bundle.to_string_lossy().to_string(),
        );
    }
    env
}

fn resolve_user_home(base_env: &HashMap<String, String>) -> Option<PathBuf> {
    base_env
        .get("HOME")
        .or_else(|| base_env.get("USERPROFILE"))
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(PathBuf::from))
}

fn discover_linux_ca_bundle(base_env: &HashMap<String, String>) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let nix_cert = base_env
            .get("NIX_SSL_CERT_FILE")
            .or_else(|| base_env.get("nix_ssl_cert_file"))
            .map(String::as_str);
        let candidates = [
            nix_cert,
            Some("/etc/ssl/certs/ca-bundle.crt"),
            Some("/etc/ssl/certs/ca-certificates.crt"),
            Some("/etc/pki/tls/certs/ca-bundle.crt"),
            Some("/etc/ssl/cert.pem"),
        ];
        for candidate in candidates.into_iter().flatten() {
            let path = Path::new(candidate);
            if path.is_absolute() && path.exists() {
                return Some(path.to_path_buf());
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = base_env;
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgyVerificationChallenge {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learn_more_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_at: Option<i64>,
}

impl AgyVerificationChallenge {
    pub fn from_error_details(details: &VerificationRequiredDetails) -> Self {
        Self {
            url: details.url.clone(),
            link_text: details.link_text.clone(),
            message: Some(details.message.clone()),
            learn_more_url: details.learn_more_url.clone(),
            detected_at: details.detected_at,
        }
    }

    pub fn into_error_details(
        self,
        method: impl Into<String>,
        code: Option<i64>,
    ) -> VerificationRequiredDetails {
        let message = self
            .message
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_VERIFICATION_MESSAGE)
            .to_string();
        VerificationRequiredDetails {
            method: method.into(),
            code,
            message,
            url: self.url,
            link_text: self.link_text,
            learn_more_url: self.learn_more_url,
            detected_at: self.detected_at.or_else(|| Some(now_unix_millis())),
        }
    }
}

fn trim_extracted_url_token(raw: &str) -> &str {
    raw.trim().trim_matches(|ch: char| {
        matches!(
            ch,
            '"' | '\'' | '`' | '<' | '>' | '(' | ')' | '[' | ']' | ',' | ';' | '.'
        )
    })
}

fn parse_validated_google_url(
    raw: &str,
    allowed_hosts: &[&str],
    reject_oauth_path: bool,
) -> Option<String> {
    let cleaned = trim_extracted_url_token(raw);
    if cleaned.is_empty()
        || cleaned.len() > MAX_AUTHORIZATION_URL_LEN
        || cleaned
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return None;
    }
    let parsed = Url::parse(cleaned).ok()?;
    if parsed.scheme() != "https"
        || parsed.port().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    let host = parsed.host_str()?;
    if !allowed_hosts
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
    {
        return None;
    }
    if reject_oauth_path && host.eq_ignore_ascii_case("accounts.google.com") {
        let path = parsed.path();
        if path == "/o/oauth2"
            || path.starts_with("/o/oauth2/")
            || path == "/.well-known"
            || path.starts_with("/.well-known/")
            || (path == "/" && parsed.query().is_none())
        {
            return None;
        }
    }
    Some(cleaned.to_string())
}

/// Validates an official Google account verification URL (HTTPS `accounts.google.com`,
/// excluding `/o/oauth2/*` OAuth login endpoints).
pub fn validate_agy_verification_url(raw: &str) -> Option<String> {
    parse_validated_google_url(raw, &["accounts.google.com"], true)
}

/// Validates an official Google appeal or help URL returned inside `VALIDATION_REQUIRED` metadata.
pub fn validate_agy_appeal_or_help_url(raw: &str) -> Option<String> {
    parse_validated_google_url(
        raw,
        &[
            "accounts.google.com",
            "support.google.com",
            "myaccount.google.com",
            "developers.google.com",
            "policies.google.com",
        ],
        true,
    )
}

fn strip_glog_prefix(line: &str) -> &str {
    // Strip Go glog prefixes such as `E1210 18:20:49.159800 1 printmode.go:298] `.
    let bytes = line.as_bytes();
    if bytes.len() > 20
        && matches!(bytes[0], b'I' | b'W' | b'E' | b'F')
        && bytes[1..5].iter().all(u8::is_ascii_digit)
        && bytes[5] == b' '
        && let Some(bracket_idx) = line.find("] ")
        && bracket_idx < 120
    {
        return line[bracket_idx + 2..].trim();
    }
    line
}

fn sanitize_verification_message(raw: &str) -> Option<String> {
    let mut first_candidate: Option<String> = None;
    let mut cue_candidate: Option<String> = None;
    for raw_line in raw.lines() {
        let line = strip_glog_prefix(raw_line.trim());
        if line.is_empty()
            || line.starts_with('{')
            || line.starts_with('}')
            || line.starts_with('"')
            || line.starts_with("http://")
            || line.starts_with("https://")
            || line.contains("https://accounts.google.com/")
            || line
                .to_ascii_lowercase()
                .starts_with("please verify your account in your browser")
            || line
                .to_ascii_lowercase()
                .starts_with("alternatively, try signing in")
        {
            continue;
        }
        let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            continue;
        }
        if looks_like_agy_verification_cue(&collapsed) {
            cue_candidate = Some(collapsed);
            break;
        }
        if first_candidate.is_none() && raw_line.trim() == line {
            first_candidate = Some(collapsed);
        }
    }
    let picked = cue_candidate.or(first_candidate)?;
    if picked.chars().count() <= MAX_USAGE_ERROR_DETAIL_CHARS {
        Some(picked)
    } else {
        let truncated: String = picked.chars().take(MAX_USAGE_ERROR_DETAIL_CHARS).collect();
        Some(format!("{truncated}…"))
    }
}

fn extract_agy_verification_from_value_inner(
    value: &Value,
    depth: usize,
) -> Option<AgyVerificationChallenge> {
    const MAX_DEPTH: usize = 8;
    if depth >= MAX_DEPTH {
        return None;
    }
    match value {
        Value::Object(map) => {
            let mut primary_url: Option<String> = None;
            let mut link_text: Option<String> = None;
            let mut message: Option<String> = None;
            let mut learn_more_url: Option<String> = None;

            for key in [
                "validation_url",
                "validationUrl",
                "verificationUrl",
                "verification_url",
            ] {
                if let Some(raw) = map.get(key).and_then(Value::as_str)
                    && let Some(valid) = validate_agy_verification_url(raw)
                {
                    primary_url = Some(valid);
                    break;
                }
            }
            if primary_url.is_none() {
                for key in ["appeal_url", "appealUrl"] {
                    if let Some(raw) = map.get(key).and_then(Value::as_str)
                        && let Some(valid) = validate_agy_appeal_or_help_url(raw)
                    {
                        primary_url = Some(valid);
                        break;
                    }
                }
            }

            if let Some(url) = primary_url {
                for key in [
                    "validation_url_link_text",
                    "validationUrlLinkText",
                    "verificationLinkText",
                    "appeal_url_link_text",
                    "appealUrlLinkText",
                ] {
                    if let Some(text) = map
                        .get(key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                    {
                        link_text = Some(text.to_string());
                        break;
                    }
                }
                for key in [
                    "validation_error_message",
                    "validationErrorMessage",
                    "uiMessage",
                    "message",
                ] {
                    if let Some(raw) = map.get(key).and_then(Value::as_str)
                        && let Some(clean) = sanitize_verification_message(raw)
                    {
                        message = Some(clean);
                        break;
                    }
                }
                for key in [
                    "validation_learn_more_url",
                    "validationLearnMoreUrl",
                    "learnMoreUrl",
                    "learn_more_url",
                ] {
                    if let Some(raw) = map.get(key).and_then(Value::as_str)
                        && let Some(valid) = validate_agy_appeal_or_help_url(raw)
                    {
                        learn_more_url = Some(valid);
                        break;
                    }
                }
                return Some(AgyVerificationChallenge {
                    url,
                    link_text: link_text
                        .or_else(|| Some(DEFAULT_VERIFICATION_LINK_TEXT.to_string())),
                    message,
                    learn_more_url,
                    detected_at: None,
                });
            }

            if let Some(error_obj) = map.get("error")
                && let Some(mut challenge) =
                    extract_agy_verification_from_value_inner(error_obj, depth + 1)
            {
                if challenge.message.is_none()
                    && let Some(msg) = map
                        .get("message")
                        .and_then(Value::as_str)
                        .and_then(sanitize_verification_message)
                {
                    challenge.message = Some(msg);
                }
                return Some(challenge);
            }

            if let Some(details) = map.get("details").and_then(Value::as_array) {
                let mut from_details = None;
                let mut help_link: Option<(String, Option<String>)> = None;
                let mut help_learn_more: Option<String> = None;
                for detail in details {
                    if from_details.is_none()
                        && let Some(found) =
                            extract_agy_verification_from_value_inner(detail, depth + 1)
                    {
                        from_details = Some(found);
                        continue;
                    }
                    if let Some(links) = detail.get("links").and_then(Value::as_array) {
                        for link in links {
                            let desc = link
                                .get("description")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|v| !v.is_empty())
                                .map(str::to_string);
                            let Some(raw_url) = link.get("url").and_then(Value::as_str) else {
                                continue;
                            };
                            if help_link.is_none()
                                && let Some(valid) = validate_agy_verification_url(raw_url)
                            {
                                help_link = Some((valid, desc));
                            } else if help_learn_more.is_none()
                                && let Some(valid) = validate_agy_appeal_or_help_url(raw_url)
                                && !valid.starts_with("https://accounts.google.com/")
                            {
                                help_learn_more = Some(valid);
                            }
                        }
                    }
                }
                let fallback_msg = map
                    .get("message")
                    .and_then(Value::as_str)
                    .and_then(sanitize_verification_message);
                if let Some(mut found) = from_details {
                    if found.message.is_none() {
                        found.message = fallback_msg;
                    }
                    if found.learn_more_url.is_none() {
                        found.learn_more_url = help_learn_more;
                    }
                    return Some(found);
                }
                if let Some((url, desc)) = help_link {
                    return Some(AgyVerificationChallenge {
                        url,
                        link_text: desc
                            .or_else(|| Some(DEFAULT_VERIFICATION_LINK_TEXT.to_string())),
                        message: fallback_msg,
                        learn_more_url: help_learn_more,
                        detected_at: None,
                    });
                }
            }

            for child in map.values() {
                if let Some(found) = extract_agy_verification_from_value_inner(child, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items
            .iter()
            .rev()
            .find_map(|item| extract_agy_verification_from_value_inner(item, depth + 1)),
        Value::String(text) => extract_agy_verification_from_text(text),
        _ => None,
    }
}

/// Extracts a validated Google account verification challenge from structured JSON error data.
pub fn extract_agy_verification_from_value(value: &Value) -> Option<AgyVerificationChallenge> {
    extract_agy_verification_from_value_inner(value, 0)
}

fn looks_like_agy_verification_cue(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("validation_required")
        || lower.contains("validation_url")
        || lower.contains("verify your account")
        || lower.contains("please verify your account")
        || lower.contains("not eligible for antigravity")
        || lower.contains("appeal_url")
}

fn looks_like_agy_verification_error(message: &str, data: Option<&Value>) -> bool {
    if looks_like_agy_verification_cue(message) {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    if lower.contains("permission_denied") && lower.contains("403") {
        return true;
    }
    data.is_some_and(|value| {
        let serialized = value.to_string();
        looks_like_agy_verification_cue(&serialized)
            || (serialized.contains("PERMISSION_DENIED") && serialized.contains("403"))
    })
}

fn find_balanced_json_object_end(text: &str, start: usize, max_len: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b'{') {
        return None;
    }
    let limit = (start.saturating_add(max_len)).min(bytes.len());
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, &byte) in bytes.iter().enumerate().take(limit).skip(start) {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(idx + 1);
                }
            }
            _ => {}
        }
    }
    None
}

const PLAIN_VERIFICATION_CUE_WINDOW_BYTES: usize = 512;
const LOG_MTIME_SKEW_TOLERANCE: Duration = Duration::from_secs(2);

fn floor_char_boundary_idx(text: &str, mut idx: usize) -> usize {
    idx = idx.min(text.len());
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Extracts the most recent validated Google verification challenge from raw CLI/log text,
/// handling both Google RPC `VALIDATION_REQUIRED` JSON payloads and plain-text `agy` CLI prompts.
pub fn extract_agy_verification_from_text(text: &str) -> Option<AgyVerificationChallenge> {
    let mut latest_json: Option<(usize, AgyVerificationChallenge)> = None;
    let mut json_spans: Vec<(usize, usize)> = Vec::new();
    if text.contains("validation_url")
        || text.contains("validationUrl")
        || text.contains("appeal_url")
        || text.contains("appealUrl")
        || text.contains("verificationUrl")
        || text.contains("verification_url")
        || text.contains("VALIDATION_REQUIRED")
    {
        let bytes = text.as_bytes();
        let mut cursor = 0usize;
        while cursor < bytes.len() {
            let Some(rel) = text[cursor..].find('{') else {
                break;
            };
            let start = cursor + rel;
            let starts_block = start == 0
                || matches!(bytes[start - 1], b'\n' | b'\r' | b' ' | b'\t' | b':' | b'=');
            if starts_block
                && let Some(end) =
                    find_balanced_json_object_end(text, start, MAX_VERIFICATION_JSON_SCAN_BYTES)
            {
                let slice = &text[start..end];
                if (slice.contains("validation_url")
                    || slice.contains("validationUrl")
                    || slice.contains("appeal_url")
                    || slice.contains("appealUrl")
                    || slice.contains("verificationUrl")
                    || slice.contains("verification_url")
                    || slice.contains("VALIDATION_REQUIRED"))
                    && let Ok(parsed) = serde_json::from_str::<Value>(slice)
                    && let Some(challenge) = extract_agy_verification_from_value(&parsed)
                {
                    json_spans.push((start, end));
                    latest_json = Some((end, challenge));
                    cursor = end;
                    continue;
                }
            }
            cursor = start + 1;
        }
    }

    let mut latest_plain: Option<(usize, AgyVerificationChallenge)> = None;
    if looks_like_agy_verification_cue(text) {
        let mut search_from = 0usize;
        while let Some(rel) = text[search_from..].find("https://accounts.google.com/") {
            let start = search_from + rel;
            let rest = &text[start..];
            let token_len = rest
                .find(|ch: char| ch.is_whitespace() || matches!(ch, '"' | '\'' | '<' | '>' | '`'))
                .unwrap_or(rest.len());
            let end = start + token_len;
            let inside_json = json_spans
                .iter()
                .any(|(j_start, j_end)| start >= *j_start && end <= *j_end);
            if !inside_json {
                let context_start = floor_char_boundary_idx(
                    text,
                    start.saturating_sub(PLAIN_VERIFICATION_CUE_WINDOW_BYTES),
                );
                let local_prefix = &text[context_start..start];
                if looks_like_agy_verification_cue(local_prefix)
                    && let Some(valid_url) = validate_agy_verification_url(&rest[..token_len])
                {
                    let message = sanitize_verification_message(local_prefix)
                        .or_else(|| sanitize_verification_message(text));
                    latest_plain = Some((
                        end,
                        AgyVerificationChallenge {
                            url: valid_url,
                            link_text: Some(DEFAULT_VERIFICATION_LINK_TEXT.to_string()),
                            message,
                            learn_more_url: None,
                            detected_at: None,
                        },
                    ));
                }
            }
            search_from = start + token_len.max(1);
        }
    }

    match (latest_json, latest_plain) {
        (Some((json_pos, json_val)), Some((plain_pos, mut plain_val))) => {
            if json_pos >= plain_pos {
                Some(json_val)
            } else {
                if plain_val.learn_more_url.is_none() {
                    plain_val.learn_more_url = json_val.learn_more_url;
                }
                Some(plain_val)
            }
        }
        (Some((_, json_val)), None) => Some(json_val),
        (None, Some((_, plain_val))) => Some(plain_val),
        (None, None) => None,
    }
}

fn find_agy_pid_log_file_since(
    config: &AgyDriverConfig,
    pid: u32,
    min_modified: Option<SystemTime>,
) -> Option<PathBuf> {
    let suffix = format!("-{pid}.log");
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for data_dir in resolve_agy_data_dirs(config) {
        let log_dir = data_dir.join("log");
        let Ok(entries) = fs::read_dir(&log_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.starts_with("acp-server-") || !name_str.ends_with(&suffix) {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            if let Some(min_ts) = min_modified
                && modified
                    .checked_add(LOG_MTIME_SKEW_TOLERANCE)
                    .unwrap_or(modified)
                    < min_ts
            {
                continue;
            }
            if best.as_ref().is_none_or(|(prev, _)| modified >= *prev) {
                best = Some((modified, path));
            }
        }
    }
    best.map(|(_, path)| path)
}

fn snapshot_agy_pid_log_offset(config: &AgyDriverConfig, pid: Option<u32>) -> Option<u64> {
    let pid = pid?;
    match find_agy_pid_log_file_since(config, pid, None)
        .and_then(|path| fs::metadata(path).ok())
        .map(|meta| meta.len())
    {
        Some(len) => Some(len),
        None => Some(0),
    }
}

fn extract_agy_verification_from_pid_log_since(
    config: &AgyDriverConfig,
    pid: Option<u32>,
    start_offset: u64,
    min_modified: Option<SystemTime>,
) -> Option<AgyVerificationChallenge> {
    let pid = pid?;
    let path = find_agy_pid_log_file_since(config, pid, min_modified)?;
    let mut file = File::open(&path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let effective_start = if file_len < start_offset {
        0
    } else {
        start_offset
    };
    let seek_pos = effective_start.max(file_len.saturating_sub(MAX_VERIFICATION_LOG_READ_BYTES));
    if seek_pos >= file_len {
        return None;
    }
    file.seek(SeekFrom::Start(seek_pos)).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_VERIFICATION_LOG_READ_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut challenge = extract_agy_verification_from_text(&text)?;
    challenge.detected_at = Some(now_unix_millis());
    Some(challenge)
}

/// Reads bytes appended to the given `agy acp` subprocess's own `acp-server-*-<pid>.log`
/// since `start_offset` (bounded to 256 KiB) and extracts the latest Google verification challenge.
pub fn extract_agy_verification_from_pid_log(
    config: &AgyDriverConfig,
    pid: Option<u32>,
    start_offset: u64,
) -> Option<AgyVerificationChallenge> {
    extract_agy_verification_from_pid_log_since(config, pid, start_offset, None)
}

fn extract_agy_verification_from_rpc(
    method: &str,
    code: i64,
    message: &str,
    data: Option<&Value>,
) -> Option<AcpError> {
    let mut challenge = data
        .and_then(extract_agy_verification_from_value)
        .or_else(|| extract_agy_verification_from_text(message))?;
    if challenge.detected_at.is_none() {
        challenge.detected_at = Some(now_unix_millis());
    }
    Some(AcpError::verification_required(
        challenge.into_error_details(method, Some(code)),
    ))
}

fn looks_like_verification_turn_banner(response_text: &str) -> bool {
    let trimmed = response_text.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.chars().count() > MAX_VERIFICATION_BANNER_CHARS {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let has_banner_prefix = trimmed.starts_with('⚠')
        || lower.starts_with("error:")
        || lower.starts_with("eligibility check failed")
        || lower.starts_with("permission_denied")
        || lower.starts_with("verify your account")
        || lower.starts_with("your current account is not eligible");
    has_banner_prefix && looks_like_agy_verification_cue(trimmed)
}

fn looks_like_agy_quota_exhausted_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("individual quota reached")
        || (lower.contains("quota reached")
            && (lower.contains("resets in")
                || lower.contains("upgrade your subscription")
                || lower.contains("increase your limits")
                || lower.contains("resource_exhausted")))
}

/// Parses relative quota reset durations such as `Resets in 2h42m8s.`, `Resets in 45m`,
/// `Resets in 30s`, or `Resets in 1d2h30m` into milliseconds.
pub fn parse_agy_quota_reset_duration_ms(text: &str) -> Option<i64> {
    let lower = text.to_ascii_lowercase();
    let needle = "resets in";
    let mut search_end = lower.len();
    while let Some(idx) = lower[..search_end].rfind(needle) {
        let after = &lower[idx + needle.len()..];
        let trimmed_ws = after.trim_start_matches([' ', '\t']);
        if trimmed_ws.len() < after.len()
            && let Some(duration_ms) = parse_duration_sequence_ms(trimmed_ws)
        {
            return Some(duration_ms);
        }
        search_end = idx;
    }
    None
}

fn parse_duration_sequence_ms(input: &str) -> Option<i64> {
    let bytes = input.as_bytes();
    let mut pos = 0usize;
    let mut total_ms = 0i64;
    let mut parsed_any = false;
    let mut seen_units: u8 = 0;

    while pos < bytes.len() && bytes[pos].is_ascii_digit() {
        let num_start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            pos += 1;
        }
        let value = input[num_start..pos].parse::<i64>().ok()?;
        while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
            pos += 1;
        }
        let unit_start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_alphabetic() {
            pos += 1;
        }
        if unit_start == pos {
            return None;
        }
        let (unit_bit, multiplier): (u8, i64) = match &input[unit_start..pos] {
            "d" | "day" | "days" => (1 << 0, 86_400_000),
            "h" | "hr" | "hrs" | "hour" | "hours" => (1 << 1, 3_600_000),
            "m" | "min" | "mins" | "minute" | "minutes" => (1 << 2, 60_000),
            "s" | "sec" | "secs" | "second" | "seconds" => (1 << 3, 1_000),
            "ms" | "msec" | "millisecond" | "milliseconds" => (1 << 4, 1),
            _ => return None,
        };
        if (seen_units & unit_bit) != 0 {
            return None;
        }
        seen_units |= unit_bit;
        let part_ms = value.checked_mul(multiplier)?;
        total_ms = total_ms.checked_add(part_ms)?;
        parsed_any = true;

        while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
            pos += 1;
        }
    }

    if !parsed_any || total_ms <= 0 || total_ms > MAX_PARSABLE_QUOTA_DURATION_MS {
        return None;
    }
    Some(total_ms)
}

fn extract_agy_quota_banner_span(response_text: &str) -> Option<(usize, &str)> {
    let trimmed_end = response_text.trim_end();
    if trimmed_end.is_empty() {
        return None;
    }
    let line_start = trimmed_end.rfind('\n').map_or(0, |idx| idx + 1);
    let last_line = &trimmed_end[line_start..];
    let last_line_trimmed_start = last_line.trim_start();
    if last_line_trimmed_start.starts_with(['>', '-', '*', '`', '"', '\'']) {
        return None;
    }
    if let Some(rel_warn) = last_line.rfind('⚠') {
        if rel_warn > 0 {
            let prev_char = last_line[..rel_warn].chars().next_back();
            if matches!(prev_char, Some('`' | '"' | '\'' | '(' | '[')) {
                return None;
            }
        }
        let candidate = &last_line[rel_warn..];
        if candidate.chars().count() <= MAX_QUOTA_BANNER_CHARS
            && !candidate.contains('`')
            && !candidate.contains('"')
            && looks_like_agy_quota_exhausted_text(candidate)
        {
            return Some((line_start + rel_warn, candidate));
        }
        return None;
    }

    if !trimmed_end.contains('\n') && trimmed_end.chars().count() <= MAX_QUOTA_BANNER_CHARS {
        let trimmed = trimmed_end.trim_start();
        let lower = trimmed.to_ascii_lowercase();
        let has_official_cue = lower.contains("resets in")
            || lower.contains("upgrade your subscription")
            || lower.contains("increase your limits");
        if lower.starts_with("individual quota reached")
            && has_official_cue
            && !trimmed.contains('`')
            && !trimmed.contains('"')
        {
            let start = trimmed_end.len() - trimmed.len();
            return Some((start, trimmed));
        }
    }

    None
}

/// Removes a trailing `agy` quota exhaustion banner from `response_text` so callers can
/// determine whether genuine assistant prose was emitted before quota ran out.
pub fn strip_trailing_agy_quota_banner(response_text: &str) -> String {
    if let Some((banner_start, _)) = extract_agy_quota_banner_span(response_text) {
        response_text[..banner_start].trim().to_string()
    } else {
        response_text.trim().to_string()
    }
}

/// Extracts structured quota exhaustion metadata from an in-band `agy` turn banner while
/// ignoring quoted or prose mentions of quota strings.
pub fn extract_agy_quota_exhausted_from_text(
    response_text: &str,
    now_ms: i64,
) -> Option<QuotaExhaustedDetails> {
    let (_, banner) = extract_agy_quota_banner_span(response_text)?;
    let reset_after_ms = parse_agy_quota_reset_duration_ms(banner);
    let reset_at_ms = reset_after_ms.and_then(|delta| now_ms.checked_add(delta));
    Some(QuotaExhaustedDetails {
        method: "session/prompt".to_string(),
        code: Some(429),
        message: banner.trim().to_string(),
        reset_after_ms,
        reset_at_ms,
        detected_at: Some(now_ms),
    })
}

fn extract_agy_quota_exhausted_from_log_text(
    log_text: &str,
    now_ms: i64,
) -> Option<QuotaExhaustedDetails> {
    for line in log_text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        let has_429_cue = lower.contains("resource_exhausted")
            || lower.contains("resourceexhausted")
            || lower.contains("http 429")
            || lower.contains("code 429");
        if !has_429_cue || !looks_like_agy_quota_exhausted_text(trimmed) {
            continue;
        }
        let reset_after_ms = parse_agy_quota_reset_duration_ms(trimmed);
        let reset_at_ms = reset_after_ms.and_then(|delta| now_ms.checked_add(delta));
        let clean_message = lower
            .find("individual quota reached")
            .or_else(|| lower.find("quota reached"))
            .map(|start| {
                let tail = &trimmed[start..];
                let end = tail
                    .find(".: RESOURCE_EXHAUSTED")
                    .map(|idx| idx + 1)
                    .or_else(|| tail.find(": RESOURCE_EXHAUSTED"))
                    .unwrap_or(tail.len());
                tail[..end].trim().to_string()
            })
            .filter(|msg| !msg.is_empty())
            .unwrap_or_else(|| "Individual quota reached.".to_string());
        return Some(QuotaExhaustedDetails {
            method: "session/prompt".to_string(),
            code: Some(429),
            message: clean_message,
            reset_after_ms,
            reset_at_ms,
            detected_at: Some(now_ms),
        });
    }
    None
}

/// Reads bytes appended to the given `agy acp` subprocess's own `acp-server-*-<pid>.log`
/// since `start_offset` (bounded to 256 KiB) and extracts the latest quota exhaustion entry.
pub fn extract_agy_quota_exhausted_from_pid_log(
    config: &AgyDriverConfig,
    pid: Option<u32>,
    start_offset: u64,
) -> Option<QuotaExhaustedDetails> {
    let pid = pid?;
    let path = find_agy_pid_log_file_since(config, pid, None)?;
    let mut file = File::open(&path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let effective_start = if file_len < start_offset {
        0
    } else {
        start_offset
    };
    let seek_pos = effective_start.max(file_len.saturating_sub(MAX_VERIFICATION_LOG_READ_BYTES));
    if seek_pos >= file_len {
        return None;
    }
    file.seek(SeekFrom::Start(seek_pos)).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_VERIFICATION_LOG_READ_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    let text = String::from_utf8_lossy(&bytes);
    extract_agy_quota_exhausted_from_log_text(&text, now_unix_millis())
}

fn extract_agy_quota_exhausted_from_rpc(
    method: &str,
    code: i64,
    message: &str,
    data: Option<&Value>,
    now_ms: i64,
) -> Option<AcpError> {
    let data_text = data.map(|value| value.to_string()).unwrap_or_default();
    let matched_source = if looks_like_agy_quota_exhausted_text(message) {
        Some(message)
    } else if looks_like_agy_quota_exhausted_text(&data_text) {
        Some(data_text.as_str())
    } else {
        None
    }?;
    let reset_after_ms = parse_agy_quota_reset_duration_ms(matched_source)
        .or_else(|| parse_agy_quota_reset_duration_ms(message))
        .or_else(|| parse_agy_quota_reset_duration_ms(&data_text));
    let reset_at_ms = reset_after_ms.and_then(|delta| now_ms.checked_add(delta));
    let clean_message = if looks_like_agy_quota_exhausted_text(message) {
        message.trim().to_string()
    } else {
        "Individual quota reached.".to_string()
    };
    Some(AcpError::quota_exhausted(QuotaExhaustedDetails {
        method: method.to_string(),
        code: Some(code),
        message: clean_message,
        reset_after_ms,
        reset_at_ms,
        detected_at: Some(now_ms),
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgyAuthUrlKind {
    Code,
    Loopback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgyAuthorizationUrl {
    pub authorization_url: String,
    pub redirect_uri: String,
    pub state: String,
}

pub fn parse_agy_authorization_url(
    raw: &str,
    kind: AgyAuthUrlKind,
) -> AcpResult<AgyAuthorizationUrl> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_AUTHORIZATION_URL_LEN
        || trimmed.chars().any(char::is_whitespace)
    {
        return Err(AcpError::InvalidResponse {
            method: "authenticate".to_string(),
            message: "Antigravity returned an invalid Google sign-in URL.".to_string(),
        });
    }
    let parsed = Url::parse(trimmed).map_err(|_| AcpError::InvalidResponse {
        method: "authenticate".to_string(),
        message: "Antigravity returned an unparseable Google sign-in URL.".to_string(),
    })?;

    let expected_path = match kind {
        AgyAuthUrlKind::Code => "/o/oauth2/auth",
        AgyAuthUrlKind::Loopback => "/o/oauth2/v2/auth",
    };

    if parsed.scheme() != "https"
        || parsed.host_str() != Some("accounts.google.com")
        || parsed.port().is_some()
        || parsed.path() != expected_path
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        return Err(AcpError::InvalidResponse {
            method: "authenticate".to_string(),
            message: "Antigravity Google sign-in URL failed host/path validation.".to_string(),
        });
    }

    let states: Vec<String> = parsed
        .query_pairs()
        .filter(|(k, _)| k == "state")
        .map(|(_, v)| v.into_owned())
        .collect();
    let redirects: Vec<String> = parsed
        .query_pairs()
        .filter(|(k, _)| k == "redirect_uri")
        .map(|(_, v)| v.into_owned())
        .collect();
    let response_types: Vec<String> = parsed
        .query_pairs()
        .filter(|(k, _)| k == "response_type")
        .map(|(_, v)| v.into_owned())
        .collect();

    if states.len() != 1
        || redirects.len() != 1
        || response_types.len() != 1
        || response_types[0] != "code"
    {
        return Err(AcpError::InvalidResponse {
            method: "authenticate".to_string(),
            message: "Antigravity Google sign-in URL missing required OAuth parameters."
                .to_string(),
        });
    }

    let state = states.into_iter().next().unwrap_or_default();
    if state.is_empty() || state.len() > 512 || state.chars().any(char::is_whitespace) {
        return Err(AcpError::InvalidResponse {
            method: "authenticate".to_string(),
            message: "Antigravity Google sign-in URL has invalid state parameter.".to_string(),
        });
    }

    let redirect_uri = redirects.into_iter().next().unwrap_or_default();
    match kind {
        AgyAuthUrlKind::Code => {
            if redirect_uri != AGY_CODE_REDIRECT_URI {
                return Err(AcpError::InvalidResponse {
                    method: "authenticate".to_string(),
                    message: "Antigravity code sign-in URL has unexpected redirect_uri."
                        .to_string(),
                });
            }
        }
        AgyAuthUrlKind::Loopback => {
            let Ok(redirect) = Url::parse(&redirect_uri) else {
                return Err(AcpError::InvalidResponse {
                    method: "authenticate".to_string(),
                    message: "Antigravity loopback redirect_uri is invalid.".to_string(),
                });
            };
            let valid_port = redirect.port().is_some_and(|port| port >= 1_024);
            if redirect.scheme() != "http"
                || redirect.host_str() != Some("127.0.0.1")
                || redirect.path() != "/"
                || !redirect.username().is_empty()
                || redirect.password().is_some()
                || redirect.query().is_some()
                || redirect.fragment().is_some()
                || !valid_port
            {
                return Err(AcpError::InvalidResponse {
                    method: "authenticate".to_string(),
                    message: "Antigravity loopback redirect_uri must target 127.0.0.1:port/."
                        .to_string(),
                });
            }
        }
    }

    Ok(AgyAuthorizationUrl {
        authorization_url: trimmed.to_string(),
        redirect_uri,
        state,
    })
}

/// Validates a user-submitted authorization response (`agy acp --login` accepts either the raw
/// pasted authorization code or the full callback URL containing matching `state` and `code`).
pub fn validate_agy_login_response(
    pending: &AgyAuthorizationUrl,
    response: &str,
) -> Option<String> {
    let value = response.trim();
    if value.is_empty() {
        return None;
    }
    if value.len() <= 2048 && value.bytes().all(is_code_token_byte) {
        return Some(value.to_string());
    }
    if value.len() > MAX_AUTHORIZATION_URL_LEN || value.chars().any(char::is_whitespace) {
        return None;
    }
    let parsed = Url::parse(value).ok()?;
    let pending_redirect = Url::parse(&pending.redirect_uri).ok()?;
    if parsed.scheme() != pending_redirect.scheme()
        || parsed.host_str() != pending_redirect.host_str()
        || parsed.port_or_known_default() != pending_redirect.port_or_known_default()
        || parsed.path() != pending_redirect.path()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let states: Vec<_> = parsed
        .query_pairs()
        .filter(|(k, _)| k == "state")
        .map(|(_, v)| v.into_owned())
        .collect();
    let codes: Vec<_> = parsed
        .query_pairs()
        .filter(|(k, _)| k == "code")
        .map(|(_, v)| v.into_owned())
        .collect();
    if states.len() != 1 || states[0] != pending.state || codes.len() != 1 || codes[0].is_empty() {
        return None;
    }
    Some(value.to_string())
}

fn is_code_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'/' | b'~' | b'-')
}

struct ProcessGroupGuard {
    pid: Option<u32>,
}

impl ProcessGroupGuard {
    fn disarm(&mut self) -> Option<u32> {
        self.pid.take()
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.take() {
            terminate_process_group_pid(pid);
        }
    }
}

fn terminate_process_group_pid(pid: u32) {
    #[cfg(unix)]
    if let Ok(raw_pid) = i32::try_from(pid) {
        unsafe {
            libc::kill(-raw_pid, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

/// Live handle for a headless `agy acp --login` authorization session.
pub struct AgyLoginHandle {
    child: Child,
    pid: Option<u32>,
    stdin: Option<ChildStdin>,
    stdout_drainer: Option<JoinHandle<()>>,
    stderr_drainer: Option<JoinHandle<()>>,
    stderr_tail: Arc<StdMutex<VecDeque<String>>>,
    authorization: AgyAuthorizationUrl,
}

impl AgyLoginHandle {
    pub fn authorization(&self) -> &AgyAuthorizationUrl {
        &self.authorization
    }

    pub async fn submit_response(&mut self, response: &str) -> AcpResult<()> {
        let Some(validated) = validate_agy_login_response(&self.authorization, response) else {
            return Err(AcpError::InvalidState(
                "Invalid Antigravity authorization code or callback URL.".to_string(),
            ));
        };
        let mut stdin = self.stdin.take().ok_or_else(|| {
            AcpError::InvalidState(
                "Antigravity login response has already been submitted.".to_string(),
            )
        })?;
        stdin
            .write_all(format!("{validated}\n").as_bytes())
            .await
            .map_err(|error| AcpError::Transport(format!("failed writing login code: {error}")))?;
        stdin
            .flush()
            .await
            .map_err(|error| AcpError::Transport(format!("failed flushing login code: {error}")))?;
        drop(stdin);

        let status = tokio::time::timeout(Duration::from_secs(60), self.child.wait())
            .await
            .map_err(|_| AcpError::Timeout {
                method: "agy_login".to_string(),
                timeout: Duration::from_secs(60),
            })?
            .map_err(|error| {
                AcpError::Transport(format!("failed awaiting agy --login: {error}"))
            })?;
        self.pid = None;
        if let Some(handle) = self.stdout_drainer.take() {
            let _ = handle.await;
        }
        if let Some(handle) = self.stderr_drainer.take() {
            let _ = handle.await;
        }
        if status.success() {
            Ok(())
        } else {
            let stderr_tail = {
                let guard = self.stderr_tail.lock().expect("login stderr lock");
                (!guard.is_empty()).then(|| guard.iter().cloned().collect::<Vec<_>>().join("\n"))
            };
            Err(AcpError::Closed {
                exit_code: status.code(),
                graceful: false,
                stderr_tail,
            })
        }
    }

    pub async fn cancel(mut self) {
        let _ = self.stdin.take();
        if let Some(handle) = self.stdout_drainer.take() {
            handle.abort();
        }
        if let Some(handle) = self.stderr_drainer.take() {
            handle.abort();
        }
        self.terminate_group();
        let _ = self.child.wait().await;
    }

    fn terminate_group(&mut self) {
        if let Some(pid) = self.pid.take() {
            terminate_process_group_pid(pid);
        }
        let _ = self.child.start_kill();
    }
}

impl Drop for AgyLoginHandle {
    fn drop(&mut self) {
        let _ = self.stdin.take();
        if let Some(handle) = self.stdout_drainer.take() {
            handle.abort();
        }
        if let Some(handle) = self.stderr_drainer.take() {
            handle.abort();
        }
        self.terminate_group();
    }
}

/// Starts headless `agy acp --login`, strips display env vars so it prints a code-flow URL
/// instead of opening a local browser, and waits for the Google OAuth URL.
pub async fn start_agy_login(
    config: &AgyDriverConfig,
    extra_env: &HashMap<String, String>,
) -> AcpResult<AgyLoginHandle> {
    let (mut args, mut env_map) = prepare_agy_command_parts(config, extra_env, false)?;
    args.push("--login".to_string());
    env_map.remove("DISPLAY");
    env_map.remove("WAYLAND_DISPLAY");

    let mut command = Command::new(&config.binary);
    command.args(&args);
    command.env_clear();
    command.envs(&env_map);
    command.stdin(Stdio::piped());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command.kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);

    let mut child = command
        .spawn()
        .map_err(|error| AcpError::Spawn(format!("{}: {error}", config.binary)))?;
    let mut group_guard = ProcessGroupGuard { pid: child.id() };
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| AcpError::Spawn("missing agy --login stdin".to_string()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AcpError::Spawn("missing agy --login stdout".to_string()))?;
    let stderr = child.stderr.take();

    let mut stdout_lines = BufReader::new(stdout).lines();
    let mut stderr_lines = stderr.map(|stream| BufReader::new(stream).lines());
    let stderr_tail = Arc::new(StdMutex::new(VecDeque::new()));

    let authorization = tokio::time::timeout(DEFAULT_LOGIN_STARTUP_TIMEOUT, async {
        loop {
            tokio::select! {
                line = stdout_lines.next_line() => {
                    match line {
                        Ok(Some(text)) => {
                            if let Some(auth_url) = extract_authorization_url_from_line(&text) {
                                return Ok(auth_url);
                            }
                        }
                        Ok(None) => {
                            return Err(AcpError::Transport(
                                "agy --login exited before emitting an authorization URL.".to_string(),
                            ));
                        }
                        Err(error) => {
                            return Err(AcpError::Transport(error.to_string()));
                        }
                    }
                }
                line = async {
                    match stderr_lines.as_mut() {
                        Some(lines) => lines.next_line().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match line {
                        Ok(Some(text)) => {
                            push_stderr_line(&stderr_tail, text.clone());
                            if let Some(auth_url) = extract_authorization_url_from_line(&text) {
                                return Ok(auth_url);
                            }
                        }
                        Ok(None) | Err(_) => {
                            stderr_lines = None;
                        }
                    }
                }
            }
        }
    })
    .await
    .map_err(|_| AcpError::Timeout {
        method: "agy_login".to_string(),
        timeout: DEFAULT_LOGIN_STARTUP_TIMEOUT,
    })??;

    // Keep stdout/stderr pipes open and drained for the lifetime of `--login` to avoid SIGPIPE.
    let stdout_drainer =
        tokio::spawn(async move { while matches!(stdout_lines.next_line().await, Ok(Some(_))) {} });
    let stderr_tail_handle = Arc::clone(&stderr_tail);
    let stderr_drainer = stderr_lines.map(|mut lines| {
        tokio::spawn(async move {
            while let Ok(Some(text)) = lines.next_line().await {
                push_stderr_line(&stderr_tail_handle, text);
            }
        })
    });

    let pid = group_guard.disarm();
    Ok(AgyLoginHandle {
        child,
        pid,
        stdin: Some(stdin),
        stdout_drainer: Some(stdout_drainer),
        stderr_drainer,
        stderr_tail,
        authorization,
    })
}

fn push_stderr_line(tail: &StdMutex<VecDeque<String>>, line: String) {
    let trimmed = line.trim().to_string();
    if trimmed.is_empty() {
        return;
    }
    let mut guard = tail.lock().expect("login stderr lock");
    while guard.len() >= MAX_LOGIN_STDERR_TAIL {
        guard.pop_front();
    }
    guard.push_back(trimmed);
}

fn extract_authorization_url_from_line(line: &str) -> Option<AgyAuthorizationUrl> {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix(AGY_AUTH_STDOUT_PREFIX) {
        return parse_agy_authorization_url(rest, AgyAuthUrlKind::Code)
            .or_else(|_| parse_agy_authorization_url(rest, AgyAuthUrlKind::Loopback))
            .ok();
    }
    if let Some(idx) = trimmed.find("https://accounts.google.com/") {
        let candidate = trimmed[idx..].split_whitespace().next()?;
        return parse_agy_authorization_url(candidate, AgyAuthUrlKind::Code)
            .or_else(|_| parse_agy_authorization_url(candidate, AgyAuthUrlKind::Loopback))
            .ok();
    }
    None
}

#[derive(Default)]
struct UpdateStepsTracker {
    order: VecDeque<String>,
    active: HashSet<String>,
}

impl UpdateStepsTracker {
    fn track(&mut self, key: &str, status: Option<&str>, is_update_steps_title: bool) -> bool {
        if is_update_steps_title && self.active.insert(key.to_string()) {
            self.order.push_back(key.to_string());
            while self.active.len() > MAX_UPDATE_STEPS_TRACKED {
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
        }
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgyInternalToolKind {
    Schedule,
    ManageTask,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FormattedAgySchedulerTool {
    pub title: String,
    pub detail: Option<String>,
    pub wait_seconds: Option<u64>,
    pub cancels_schedule: bool,
}

#[derive(Debug, Clone)]
struct TrackedInternalTool {
    kind: AgyInternalToolKind,
    formatted: FormattedAgySchedulerTool,
}

#[derive(Default)]
struct InternalSchedulerToolTracker {
    order: VecDeque<String>,
    active: HashMap<String, TrackedInternalTool>,
}

impl InternalSchedulerToolTracker {
    fn remove(&mut self, key: &str) -> bool {
        let removed = self.active.remove(key).is_some();
        if removed {
            self.order.retain(|existing| existing != key);
        }
        removed
    }

    fn track(
        &mut self,
        key: &str,
        detected_kind: Option<AgyInternalToolKind>,
        raw_input: Option<&Map<String, Value>>,
        status: Option<&str>,
    ) -> Option<TrackedInternalTool> {
        let resolved_kind =
            detected_kind.or_else(|| self.active.get(key).map(|entry| entry.kind))?;

        let non_empty_input = raw_input.filter(|args| !args.is_empty());
        let formatted = match (non_empty_input, self.active.get(key)) {
            (Some(args), _) => format_agy_internal_tool(resolved_kind, args),
            (None, Some(existing)) => existing.formatted.clone(),
            (None, None) => format_agy_internal_tool(resolved_kind, &Map::new()),
        };

        let tracked = TrackedInternalTool {
            kind: resolved_kind,
            formatted,
        };

        if is_terminal_tool_call_status(status) {
            self.remove(key);
        } else {
            let is_new = !self.active.contains_key(key);
            self.active.insert(key.to_string(), tracked.clone());
            if is_new {
                self.order.push_back(key.to_string());
                while self.active.len() > MAX_UPDATE_STEPS_TRACKED {
                    if let Some(oldest) = self.order.pop_front() {
                        self.active.remove(&oldest);
                    } else {
                        break;
                    }
                }
            }
        }

        Some(tracked)
    }
}

pub struct AgyDriver {
    config: AgyDriverConfig,
    update_steps_calls: StdMutex<UpdateStepsTracker>,
    internal_scheduler_tools: StdMutex<InternalSchedulerToolTracker>,
}

impl AgyDriver {
    pub fn new(config: AgyDriverConfig) -> Self {
        Self {
            config,
            update_steps_calls: StdMutex::new(UpdateStepsTracker::default()),
            internal_scheduler_tools: StdMutex::new(InternalSchedulerToolTracker::default()),
        }
    }

    pub fn from_env() -> Self {
        Self::new(AgyDriverConfig::default())
    }

    pub fn config(&self) -> &AgyDriverConfig {
        &self.config
    }

    fn track_update_steps(
        &self,
        key: &str,
        status: Option<&str>,
        is_update_steps_title: bool,
    ) -> bool {
        self.update_steps_calls
            .lock()
            .expect("update_steps lock")
            .track(key, status, is_update_steps_title)
    }

    fn track_internal_scheduler_tool(
        &self,
        key: &str,
        detected_kind: Option<AgyInternalToolKind>,
        raw_input: Option<&Map<String, Value>>,
        status: Option<&str>,
    ) -> Option<TrackedInternalTool> {
        self.internal_scheduler_tools
            .lock()
            .expect("internal scheduler tool lock")
            .track(key, detected_kind, raw_input, status)
    }

    fn remove_internal_scheduler_tool(&self, key: &str) -> bool {
        self.internal_scheduler_tools
            .lock()
            .expect("internal scheduler tool lock")
            .remove(key)
    }

    fn normalize_tool_call(&self, session_id: &str, mut info: ToolCallInfo) -> ToolCallInfo {
        strip_reserved_ads_tool_extras(&mut info.extra);
        let trimmed_id = info.tool_call_id.trim();
        let raw_input_obj = info.raw_input.as_ref().and_then(Value::as_object);
        let has_command_line = first_non_empty_str(
            raw_input_obj,
            &["CommandLine", "command_line", "commandLine", "command"],
        )
        .is_some();
        let mut clear_prior_suppression = false;
        let tracked = if has_command_line {
            if !trimmed_id.is_empty() {
                let key = format!("{session_id}\0{trimmed_id}");
                clear_prior_suppression = self.remove_internal_scheduler_tool(&key);
            }
            None
        } else {
            let detected_kind = detect_internal_scheduler_tool(&info);
            if trimmed_id.is_empty() {
                // Never store or look up blank IDs in the tracker so malformed frames cannot collide.
                detected_kind.map(|kind| TrackedInternalTool {
                    kind,
                    formatted: format_agy_internal_tool(kind, raw_input_obj.unwrap_or(&Map::new())),
                })
            } else {
                let key = format!("{session_id}\0{trimmed_id}");
                self.track_internal_scheduler_tool(
                    &key,
                    detected_kind,
                    raw_input_obj,
                    info.status.as_deref(),
                )
            }
        };
        normalize_tool_call_info(&mut info);
        if let Some(tracked) = tracked {
            apply_internal_scheduler_tool(&mut info, &tracked);
        } else if clear_prior_suppression {
            // Explicitly clear suppression so `AcpEventBridge::merge_tool_call_into` overwrites
            // any `true` flag recorded on an earlier frame that lacked `CommandLine`.
            info.extra.insert(
                TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD.to_string(),
                json!(false),
            );
        }
        info
    }
}

pub fn resolve_agy_data_dirs(config: &AgyDriverConfig) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut candidates = Vec::new();

    if let Some(host_dir) = config
        .host_gemini_dir
        .as_ref()
        .filter(|path| !path.as_os_str().is_empty())
    {
        candidates.push(host_dir.join(AGY_HOST_CLI_DIR_NAME));
        candidates.push(host_dir.join(AGY_APP_DATA_DIR_NAME));
    } else {
        if let Some(gemini_home) = config
            .extra_env
            .get("GEMINI_HOME")
            .cloned()
            .or_else(|| env::var("GEMINI_HOME").ok())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
        {
            let base = PathBuf::from(gemini_home);
            candidates.push(base.join(AGY_HOST_CLI_DIR_NAME));
            candidates.push(base.join(AGY_APP_DATA_DIR_NAME));
        }
        if let Some(home) = config
            .extra_env
            .get("HOME")
            .or_else(|| config.extra_env.get("USERPROFILE"))
            .cloned()
            .or_else(|| env::var("HOME").ok())
            .or_else(|| env::var("USERPROFILE").ok())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
        {
            let base = PathBuf::from(home).join(".gemini");
            candidates.push(base.join(AGY_HOST_CLI_DIR_NAME));
            candidates.push(base.join(AGY_APP_DATA_DIR_NAME));
        }
    }

    for candidate in candidates {
        if !dirs.iter().any(|existing| existing == &candidate) {
            dirs.push(candidate);
        }
    }
    dirs
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AgyTurnStreamEofOutcome {
    has_prior_done: bool,
    repeated_stream_eof: bool,
    had_checkpoint_since_prev: bool,
    error_message: String,
}

fn find_agy_conversation_db_path(config: &AgyDriverConfig, session_id: &str) -> Option<PathBuf> {
    let trimmed = session_id.trim();
    if !crate::session_catalog::is_safe_session_id(trimmed) {
        return None;
    }
    let filename = format!("{trimmed}.db");
    resolve_agy_data_dirs(config)
        .into_iter()
        .map(|dir| dir.join("conversations").join(&filename))
        .find(|path| path.is_file())
}

fn open_agy_conversation_db_readonly(path: &Path) -> Option<rusqlite::Connection> {
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(AGY_CONVERSATION_DB_BUSY_TIMEOUT);
    Some(conn)
}

fn snapshot_agy_conversation_step_idx(config: &AgyDriverConfig, session_id: &str) -> Option<i64> {
    let db_path = find_agy_conversation_db_path(config, session_id)?;
    let conn = open_agy_conversation_db_readonly(&db_path)?;
    conn.query_row("SELECT COALESCE(MAX(idx), -1) FROM steps", [], |row| {
        row.get::<_, i64>(0)
    })
    .ok()
}

fn decode_agy_step_payload_text(payload: Option<Vec<u8>>) -> Option<String> {
    let bytes = payload?;
    if bytes.is_empty() {
        return None;
    }
    let bounded = if bytes.len() > MAX_AGY_ERROR_PAYLOAD_BYTES {
        &bytes[..MAX_AGY_ERROR_PAYLOAD_BYTES]
    } else {
        bytes.as_slice()
    };
    Some(String::from_utf8_lossy(bounded).into_owned())
}

fn sanitize_agy_stream_eof_error_message(raw_payload: &str) -> String {
    for segment in raw_payload.split(|ch: char| {
        let code = ch as u32;
        ch == '\n' || ch == '\r' || (code < 32 && ch != '\t') || code == 127
    }) {
        let trimmed = segment.trim();
        if trimmed.is_empty() || !crate::error::is_stream_reading_eof_text(trimmed) {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        let anchor_offset = lower
            .find("agent executor error:")
            .or_else(|| lower.find("stream reading error:"))
            .or_else(|| lower.find("generating and executing:"))
            .unwrap_or(0);
        let clean = &trimmed[anchor_offset..];
        let mut message: String = clean.chars().take(240).collect();
        // Trim any trailing protobuf field tag digit directly glued onto `unexpected EOF`.
        let lower_msg = message.to_ascii_lowercase();
        if let Some(eof_idx) = lower_msg.find("unexpected eof") {
            let eof_end = eof_idx + "unexpected eof".len();
            if message[eof_end..]
                .chars()
                .all(|c| c.is_ascii_digit() || c.is_ascii_punctuation())
            {
                message.truncate(eof_end);
            }
        }
        if !message.is_empty() {
            return message;
        }
    }
    "Antigravity upstream stream ended prematurely (stream reading error: unexpected EOF)."
        .to_string()
}

fn looks_like_agy_network_issue_only_response(response_text: &str) -> bool {
    let trimmed = response_text.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.chars().count() > 400 {
        return false;
    }
    let cleaned = trimmed.trim_start_matches(['⚠', ' ', '\t', '\n', '\r']);
    let normalized = cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    if normalized == AGY_NETWORK_ISSUE_BANNER
        || normalized == AGY_NETWORK_ISSUE_BANNER.trim_end_matches('.')
    {
        return true;
    }
    if let Some(rest) = normalized.strip_prefix(AGY_NETWORK_ISSUE_BANNER) {
        let rest = rest.trim();
        return rest.is_empty() || crate::error::is_stream_reading_eof_text(rest);
    }
    (normalized.starts_with("stream reading error:")
        || normalized.starts_with("agent executor error: generating and executing:")
        || normalized.starts_with("generating and executing:"))
        && crate::error::is_stream_reading_eof_text(cleaned)
}

fn inspect_agy_turn_stream_eof(
    config: &AgyDriverConfig,
    session_id: &str,
    baseline_idx: Option<i64>,
) -> Option<AgyTurnStreamEofOutcome> {
    let db_path = find_agy_conversation_db_path(config, session_id)?;
    let mut conn = open_agy_conversation_db_readonly(&db_path)?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
        .ok()?;
    let turn_start_idx = baseline_idx.unwrap_or(-1);

    let (last_idx, last_step_type, last_payload): (i64, i64, Option<Vec<u8>>) = tx
        .query_row(
            "SELECT idx, step_type, SUBSTR(step_payload, 1, ?2)
             FROM steps
             WHERE idx > ?1
             ORDER BY idx DESC
             LIMIT 1",
            rusqlite::params![turn_start_idx, MAX_AGY_ERROR_PAYLOAD_BYTES as i64],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .ok()?;
    if last_step_type != AGY_STEP_ERROR_MESSAGE {
        return None;
    }
    let payload_text = decode_agy_step_payload_text(last_payload)?;
    if !crate::error::is_stream_reading_eof_text(&payload_text) {
        return None;
    }

    // Any completed (`DONE`) planner response in the current turn means the model already answered
    // mid-turn; aborted (`status = 7`) or running (`status = 2`) rows do not count as completed.
    let had_done_planner_in_turn: bool = tx
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM steps
                WHERE idx > ?1 AND idx <= ?2 AND step_type = ?3 AND status = ?4
            )",
            rusqlite::params![
                turn_start_idx,
                last_idx,
                AGY_STEP_PLANNER_RESPONSE,
                AGY_STEP_STATUS_DONE
            ],
            |row| row.get::<_, i64>(0),
        )
        .ok()?
        != 0;
    if had_done_planner_in_turn {
        return None;
    }

    let has_prior_done: bool = tx
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM steps
                WHERE idx <= ?1 AND step_type = ?2 AND status = ?3
            )",
            rusqlite::params![
                turn_start_idx,
                AGY_STEP_PLANNER_RESPONSE,
                AGY_STEP_STATUS_DONE
            ],
            |row| row.get::<_, i64>(0),
        )
        .ok()?
        != 0;

    let current_user_idx: i64 = tx
        .query_row(
            "SELECT MIN(idx) FROM steps
             WHERE idx > ?1 AND idx <= ?2 AND step_type = ?3",
            rusqlite::params![turn_start_idx, last_idx, AGY_STEP_USER_INPUT],
            |row| row.get::<_, Option<i64>>(0),
        )
        .ok()
        .flatten()
        .unwrap_or(turn_start_idx + 1);

    let prev_user_idx: Option<i64> = tx
        .query_row(
            "SELECT MAX(idx) FROM steps
             WHERE idx < ?1 AND step_type = ?2",
            rusqlite::params![current_user_idx, AGY_STEP_USER_INPUT],
            |row| row.get::<_, Option<i64>>(0),
        )
        .ok()
        .flatten();

    let mut had_checkpoint_since_prev = false;
    let mut repeated_stream_eof = false;

    if let Some(prev_uidx) = prev_user_idx {
        let prev_last = tx
            .query_row(
                "SELECT idx, step_type, SUBSTR(step_payload, 1, ?3)
                 FROM steps
                 WHERE idx > ?1 AND idx < ?2
                 ORDER BY idx DESC
                 LIMIT 1",
                rusqlite::params![
                    prev_uidx,
                    current_user_idx,
                    MAX_AGY_ERROR_PAYLOAD_BYTES as i64
                ],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<Vec<u8>>>(2)?,
                    ))
                },
            )
            .ok();

        // Anchor checkpoint scanning strictly AFTER the previous turn's last terminal error or
        // completed planner step so:
        //  1) a CHECKPOINT before Attempt 1's EOF does not mask Attempt 2's repeat drop, and
        //  2) a CHECKPOINT appended after Attempt 1's EOF (before Attempt 2's USER_INPUT) STILL
        //     counts as an intervening compaction and resets the repeat streak.
        let prev_terminal_anchor: Option<i64> = tx
            .query_row(
                "SELECT MAX(idx) FROM steps
                 WHERE idx > ?1 AND idx < ?2
                   AND (step_type = ?3 OR (step_type = ?4 AND status = ?5))",
                rusqlite::params![
                    prev_uidx,
                    current_user_idx,
                    AGY_STEP_ERROR_MESSAGE,
                    AGY_STEP_PLANNER_RESPONSE,
                    AGY_STEP_STATUS_DONE
                ],
                |row| row.get::<_, Option<i64>>(0),
            )
            .ok()
            .flatten();
        let checkpoint_after_idx = prev_terminal_anchor.unwrap_or(prev_uidx);
        had_checkpoint_since_prev = tx
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM steps
                    WHERE idx > ?1 AND idx <= ?2 AND step_type = ?3 AND status = ?4
                )",
                rusqlite::params![
                    checkpoint_after_idx,
                    last_idx,
                    AGY_STEP_CHECKPOINT,
                    AGY_STEP_STATUS_DONE
                ],
                |row| row.get::<_, i64>(0),
            )
            .ok()
            .unwrap_or(0)
            != 0;

        let had_done_planner_since_prev = tx
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM steps
                    WHERE idx > ?1 AND idx <= ?2 AND step_type = ?3 AND status = ?4
                )",
                rusqlite::params![
                    prev_uidx,
                    last_idx,
                    AGY_STEP_PLANNER_RESPONSE,
                    AGY_STEP_STATUS_DONE
                ],
                |row| row.get::<_, i64>(0),
            )
            .ok()
            .unwrap_or(0)
            != 0;

        if has_prior_done
            && !had_checkpoint_since_prev
            && !had_done_planner_since_prev
            && let Some((_, prev_type, prev_payload)) = prev_last
            && prev_type == AGY_STEP_ERROR_MESSAGE
            && decode_agy_step_payload_text(prev_payload)
                .is_some_and(|text| crate::error::is_stream_reading_eof_text(&text))
        {
            repeated_stream_eof = true;
        }
    }

    Some(AgyTurnStreamEofOutcome {
        has_prior_done,
        repeated_stream_eof,
        had_checkpoint_since_prev,
        error_message: sanitize_agy_stream_eof_error_message(&payload_text),
    })
}

fn build_agy_stream_eof_driver_error(
    driver_id: &str,
    code: Option<i64>,
    message: String,
    outcome: &AgyTurnStreamEofOutcome,
) -> AcpError {
    AcpError::driver(DriverErrorDetails {
        driver_id: driver_id.to_string(),
        kind: STREAM_READING_EOF_DRIVER_KIND.to_string(),
        code,
        message,
        retryable: true,
        data: Some(json!({
            "preAnswer": true,
            "hasPriorDone": outcome.has_prior_done,
            "repeatedStreamEof": outcome.repeated_stream_eof,
            "hadCheckpointSincePrev": outcome.had_checkpoint_since_prev,
        })),
    })
}

fn extract_agy_quota_exhausted_from_session_db(
    config: &AgyDriverConfig,
    session_id: &str,
    baseline_idx: Option<i64>,
    now_ms: i64,
) -> Option<QuotaExhaustedDetails> {
    let db_path = find_agy_conversation_db_path(config, session_id)?;
    let conn = open_agy_conversation_db_readonly(&db_path)?;
    let turn_start_idx = baseline_idx.unwrap_or(-1);
    let mut stmt = conn
        .prepare(
            "SELECT SUBSTR(step_payload, 1, ?2)
             FROM steps
             WHERE idx > ?1 AND step_type = ?3
             ORDER BY idx DESC
             LIMIT 4",
        )
        .ok()?;
    let rows = stmt
        .query_map(
            rusqlite::params![
                turn_start_idx,
                MAX_AGY_ERROR_PAYLOAD_BYTES as i64,
                AGY_STEP_ERROR_MESSAGE
            ],
            |row| row.get::<_, Option<Vec<u8>>>(0),
        )
        .ok()?;
    for payload in rows.flatten() {
        let Some(text) = decode_agy_step_payload_text(payload) else {
            continue;
        };
        if let Some(details) = extract_agy_quota_exhausted_from_log_text(&text, now_ms) {
            return Some(details);
        }
        if looks_like_agy_quota_exhausted_text(&text) {
            let reset_after_ms = parse_agy_quota_reset_duration_ms(&text);
            let reset_at_ms = reset_after_ms.and_then(|delta| now_ms.checked_add(delta));
            return Some(QuotaExhaustedDetails {
                method: "session/prompt".to_string(),
                code: Some(429),
                message: "Individual quota reached.".to_string(),
                reset_after_ms,
                reset_at_ms,
                detected_at: Some(now_ms),
            });
        }
    }
    None
}

impl AgyDriver {
    fn enrich_error_inner(
        &self,
        error: AcpError,
        pid: Option<u32>,
        log_offset: Option<u64>,
        allow_pid_quota_log: bool,
    ) -> AcpError {
        match &error {
            AcpError::VerificationRequired(_) | AcpError::QuotaExhausted(_) => error,
            AcpError::Rpc(details) | AcpError::AuthenticationRequired(details) => {
                if let Some(verification) = extract_agy_verification_from_rpc(
                    &details.method,
                    details.code,
                    &details.message,
                    details.data.as_ref(),
                ) {
                    return verification;
                }
                if looks_like_agy_verification_error(&details.message, details.data.as_ref())
                    && let Some(mut challenge) = extract_agy_verification_from_pid_log(
                        &self.config,
                        pid,
                        log_offset.unwrap_or(0),
                    )
                {
                    if challenge.message.is_none() {
                        challenge.message = sanitize_verification_message(&details.message);
                    }
                    return AcpError::verification_required(
                        challenge.into_error_details(&details.method, Some(details.code)),
                    );
                }
                if let Some(quota) = extract_agy_quota_exhausted_from_rpc(
                    &details.method,
                    details.code,
                    &details.message,
                    details.data.as_ref(),
                    now_unix_millis(),
                ) {
                    return quota;
                }
                if allow_pid_quota_log
                    && let Some(mut quota) = extract_agy_quota_exhausted_from_pid_log(
                        &self.config,
                        pid,
                        log_offset.unwrap_or(0),
                    )
                {
                    quota.method = details.method.clone();
                    quota.code = Some(details.code);
                    return AcpError::quota_exhausted(quota);
                }
                error
            }
            AcpError::Closed {
                graceful,
                stderr_tail,
                ..
            } if !*graceful => {
                if let Some(tail) = stderr_tail.as_deref() {
                    if let Some(mut challenge) = extract_agy_verification_from_text(tail) {
                        challenge.detected_at = Some(now_unix_millis());
                        return AcpError::verification_required(
                            challenge.into_error_details("acp_subprocess", None),
                        );
                    }
                    if looks_like_agy_verification_error(tail, None)
                        && let Some(challenge) = extract_agy_verification_from_pid_log(
                            &self.config,
                            pid,
                            log_offset.unwrap_or(0),
                        )
                    {
                        return AcpError::verification_required(
                            challenge.into_error_details("acp_subprocess", None),
                        );
                    }
                    if allow_pid_quota_log
                        && let Some(quota) =
                            extract_agy_quota_exhausted_from_log_text(tail, now_unix_millis())
                    {
                        return AcpError::quota_exhausted(quota);
                    }
                }
                if allow_pid_quota_log
                    && let Some(quota) = extract_agy_quota_exhausted_from_pid_log(
                        &self.config,
                        pid,
                        log_offset.unwrap_or(0),
                    )
                {
                    return AcpError::quota_exhausted(quota);
                }
                error
            }
            _ => error,
        }
    }
}

impl AcpDriver for AgyDriver {
    fn id(&self) -> &str {
        &self.config.id
    }

    fn launch_spec(&self, context: &AcpLaunchContext) -> AcpResult<AcpLaunchSpec> {
        build_agy_launch_spec(&self.config, context)
    }

    fn supports_shared_process(
        &self,
        launch_context: &AcpLaunchContext,
        session_context: &AcpSessionContext,
    ) -> bool {
        if !self.config.shared_process
            || self.config.process_per_session
            || self.config.extra_args.iter().any(|arg| {
                let trimmed = arg.trim();
                trimmed == "--process-per-session" || trimmed.starts_with("--process-per-session=")
            })
        {
            return false;
        }
        if launch_context
            .env
            .get(AGY_SHARED_PROCESS_ENV)
            .or_else(|| self.config.extra_env.get(AGY_SHARED_PROCESS_ENV))
            .is_some_and(|value| is_falsy_toggle(value))
        {
            return false;
        }
        !session_context
            .mcp_servers
            .iter()
            .any(crate::shared_process::is_command_mcp_server)
    }

    fn shared_launch_spec(&self, context: &AcpLaunchContext) -> AcpResult<AcpLaunchSpec> {
        let mut spec = build_agy_launch_spec(&self.config, context)?;
        spec.cwd = resolve_agy_host_gemini_dir(self.config.host_gemini_dir.as_deref())
            .filter(|path| path.is_dir());
        Ok(spec)
    }

    fn transcript_data_dirs(&self) -> Vec<PathBuf> {
        resolve_agy_data_dirs(&self.config)
    }

    fn client_capabilities(&self, mut default: ClientCapabilities) -> ClientCapabilities {
        // Never advertise writeTextFile so agy uses its native diff tools instead of whole-file client_edit_file.
        default.fs = Some(FileSystemCapabilities {
            read_text_file: self.config.client_file_reads,
            write_text_file: false,
        });
        default.terminal = false;
        default
    }

    fn extra_session_new_params(
        &self,
        _context: &AcpSessionContext,
        initialize: Option<&InitializeResponse>,
    ) -> Map<String, Value> {
        let mut extra = Map::new();
        let Some(append) = self
            .config
            .system_prompt_append
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return extra;
        };
        if initialize.is_some_and(agy_supports_system_prompt_append) {
            extra.insert(
                "_meta".to_string(),
                json!({
                    "antigravity": {
                        "systemPrompt": {
                            "append": append
                        }
                    }
                }),
            );
        }
        extra
    }

    fn intercept_non_json_stdout_line(&self, line: &str) -> Option<AcpError> {
        let trimmed = line.trim();
        let url_part = trimmed.strip_prefix(AGY_AUTH_STDOUT_PREFIX)?;
        let parsed = parse_agy_authorization_url(url_part, AgyAuthUrlKind::Loopback)
            .or_else(|_| parse_agy_authorization_url(url_part, AgyAuthUrlKind::Code))
            .ok();
        let data = parsed
            .as_ref()
            .map(|url| json!({ "authorizationUrl": url.authorization_url }))
            .unwrap_or_else(|| json!({ "rawUrl": url_part.trim() }));
        Some(AcpError::authentication_required(
            "authenticate",
            -32000,
            "Antigravity requires Google sign-in.",
            Some(data),
        ))
    }

    fn map_rpc_error(
        &self,
        method: &str,
        code: i64,
        message: &str,
        data: Option<Value>,
    ) -> AcpError {
        if let Some(verification) =
            extract_agy_verification_from_rpc(method, code, message, data.as_ref())
        {
            return verification;
        }
        if let Some(quota) = extract_agy_quota_exhausted_from_rpc(
            method,
            code,
            message,
            data.as_ref(),
            now_unix_millis(),
        ) {
            return quota;
        }
        if is_agy_auth_error(code, message, data.as_ref()) {
            return AcpError::authentication_required(method, code, message, data);
        }
        AcpError::rpc(method, code, message, data)
    }

    fn snapshot_log_offset(&self, pid: Option<u32>) -> Option<u64> {
        snapshot_agy_pid_log_offset(&self.config, pid)
    }

    fn snapshot_turn_baseline(&self, session_id: &str) -> Option<i64> {
        snapshot_agy_conversation_step_idx(&self.config, session_id)
    }

    fn enrich_prompt_error(
        &self,
        session_id: &str,
        error: AcpError,
        _pid: Option<u32>,
        _log_offset: Option<u64>,
        turn_baseline: Option<i64>,
        observation: &PromptTurnObservation<'_>,
    ) -> AcpError {
        if error.is_stream_reading_eof()
            && !observation.has_non_message_activity()
            && looks_like_agy_network_issue_only_response(observation.response_text)
            && let Some(outcome) =
                inspect_agy_turn_stream_eof(&self.config, session_id, turn_baseline)
        {
            let (code, message) = match &error {
                AcpError::Rpc(details) => (Some(details.code), details.message.clone()),
                AcpError::Driver(details) => (details.code, details.message.clone()),
                _ => (None, outcome.error_message.clone()),
            };
            return build_agy_stream_eof_driver_error(self.id(), code, message, &outcome);
        }
        if let AcpError::Rpc(details) | AcpError::AuthenticationRequired(details) = &error
            && let Some(mut quota) = extract_agy_quota_exhausted_from_session_db(
                &self.config,
                session_id,
                turn_baseline,
                now_unix_millis(),
            )
        {
            quota.method = details.method.clone();
            quota.code = Some(details.code);
            return AcpError::quota_exhausted(quota);
        }
        error
    }

    fn enrich_error(&self, error: AcpError, pid: Option<u32>, log_offset: Option<u64>) -> AcpError {
        self.enrich_error_inner(error, pid, log_offset, true)
    }

    fn enrich_error_scoped(
        &self,
        error: AcpError,
        pid: Option<u32>,
        log_offset: Option<u64>,
        shared_process: bool,
    ) -> AcpError {
        self.enrich_error_inner(error, pid, log_offset, !shared_process)
    }

    fn detect_turn_error(
        &self,
        response_text: &str,
        pid: Option<u32>,
        log_offset: Option<u64>,
    ) -> Option<AcpError> {
        if !looks_like_verification_turn_banner(response_text) {
            return None;
        }
        let trimmed = response_text.trim();
        let mut challenge = if !trimmed.is_empty() {
            extract_agy_verification_from_text(trimmed).or_else(|| {
                extract_agy_verification_from_pid_log(&self.config, pid, log_offset.unwrap_or(0))
            })
        } else {
            extract_agy_verification_from_pid_log(&self.config, pid, log_offset.unwrap_or(0))
        }?;
        if challenge.detected_at.is_none() {
            challenge.detected_at = Some(now_unix_millis());
        }
        Some(AcpError::verification_required(
            challenge.into_error_details("session/prompt", None),
        ))
    }

    fn detect_turn_error_for_session(
        &self,
        session_id: &str,
        pid: Option<u32>,
        log_offset: Option<u64>,
        turn_baseline: Option<i64>,
        observation: &PromptTurnObservation<'_>,
    ) -> Option<AcpError> {
        if let Some(err) = self.detect_turn_error(observation.response_text, pid, log_offset) {
            return Some(err);
        }
        if observation.has_non_message_activity()
            || !looks_like_agy_network_issue_only_response(observation.response_text)
        {
            return None;
        }
        let outcome = inspect_agy_turn_stream_eof(&self.config, session_id, turn_baseline)?;
        Some(build_agy_stream_eof_driver_error(
            self.id(),
            None,
            outcome.error_message.clone(),
            &outcome,
        ))
    }

    fn detect_quota_exhausted(
        &self,
        response_text: &str,
        pid: Option<u32>,
        log_offset: Option<u64>,
    ) -> Option<QuotaExhaustedDetails> {
        let now = now_unix_millis();
        let from_text = extract_agy_quota_exhausted_from_text(response_text, now);
        let from_log =
            extract_agy_quota_exhausted_from_pid_log(&self.config, pid, log_offset.unwrap_or(0));
        merge_quota_exhausted_details(from_text, from_log)
    }

    fn detect_quota_exhausted_for_session(
        &self,
        session_id: &str,
        response_text: &str,
        pid: Option<u32>,
        log_offset: Option<u64>,
        turn_baseline: Option<i64>,
        shared_process: bool,
    ) -> Option<QuotaExhaustedDetails> {
        let now = now_unix_millis();
        let from_text = extract_agy_quota_exhausted_from_text(response_text, now);
        let secondary = if shared_process {
            extract_agy_quota_exhausted_from_session_db(
                &self.config,
                session_id,
                turn_baseline,
                now,
            )
        } else {
            extract_agy_quota_exhausted_from_pid_log(&self.config, pid, log_offset.unwrap_or(0))
        };
        merge_quota_exhausted_details(from_text, secondary)
    }

    fn map_model_id(&self, model: &str) -> String {
        let trimmed = model.trim();
        trimmed.strip_prefix("agy:").unwrap_or(trimmed).to_string()
    }

    fn resolve_alignment(
        &self,
        config_options: &ConfigOptionsState,
        modes: Option<&SessionModeState>,
        mut desired: DesiredConfigAlignment,
    ) -> DesiredConfigAlignment {
        let mut extracted_from_model_suffix = false;
        if let Some(raw_model) = desired
            .model
            .take()
            .map(|value| self.map_model_id(&value))
            .filter(|value| !value.is_empty())
        {
            if let Some(model_option) = config_options.resolve_model() {
                let flattened = model_option.flattened_values();
                if let Some(exact) = flattened.iter().find(|entry| {
                    entry.value.trim().eq_ignore_ascii_case(&raw_model)
                        || entry.name.trim().eq_ignore_ascii_case(&raw_model)
                }) {
                    desired.model = Some(exact.value.clone());
                } else if !flattened.is_empty() {
                    let mut candidates: Vec<&str> = flattened
                        .iter()
                        .map(|entry| entry.value.as_str())
                        .filter(|family| {
                            raw_model.len() > family.len() + 1
                                && raw_model
                                    .get(..family.len())
                                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(family))
                                && raw_model.as_bytes().get(family.len()) == Some(&b'-')
                        })
                        .collect();
                    candidates.sort_by_key(|family| std::cmp::Reverse(family.len()));
                    if let Some(family) = candidates.into_iter().next() {
                        let suffix = &raw_model[family.len() + 1..];
                        let suffix_lower = suffix.to_ascii_lowercase();
                        let suffix_supported = KNOWN_THOUGHT_LEVELS
                            .contains(&suffix_lower.as_str())
                            || config_options
                                .resolve_thought_level()
                                .is_some_and(|opt| opt.supports_value(&suffix_lower));
                        if suffix_supported {
                            desired.model = Some(family.to_string());
                            if desired
                                .thought_level
                                .as_deref()
                                .is_none_or(|value| value.trim().is_empty())
                            {
                                desired.thought_level = Some(suffix_lower);
                                extracted_from_model_suffix = true;
                            }
                        }
                    }
                    // If the live model catalog is empty or the requested model does not match any
                    // advertised entry (for example a Native DB UUID or stale/cross-account model),
                    // leave `desired.model` as `None` so `session/set_config_option` keeps the
                    // active session model instead of failing with `-32602 Unknown model ID`.
                }
            } else {
                desired.model = Some(raw_model);
            }
        }

        let switching_model = desired.model.as_deref().is_some_and(|next_model| {
            config_options
                .resolve_model()
                .is_none_or(|opt| !opt.current_value.trim().eq_ignore_ascii_case(next_model))
        });
        if let Some(raw_thought) = desired
            .thought_level
            .take()
            .map(|value| self.map_thought_level(&value))
            .filter(|value| !value.is_empty())
        {
            if let Some(thought_option) = config_options.resolve_thought_level() {
                let flattened = thought_option.flattened_values();
                if let Some(exact) = flattened.iter().find(|entry| {
                    entry.value.trim().eq_ignore_ascii_case(&raw_thought)
                        || entry.name.trim().eq_ignore_ascii_case(&raw_thought)
                }) {
                    desired.thought_level = Some(exact.value.clone());
                } else if switching_model && extracted_from_model_suffix && !flattened.is_empty() {
                    // Preserve a known thought suffix extracted from `<model>-<effort>` across
                    // pass 1 so `AcpSession::align_config` can re-validate it against the target
                    // model's refreshed `thought_level` catalog in pass 2.
                    desired.thought_level = Some(raw_thought);
                }
            }
        }

        if let Some(mode) = desired.mode.take() {
            desired.mode = Some(coerce_agy_mode(mode, config_options, modes));
        }

        desired
    }

    fn normalize_session_update(
        &self,
        session_id: &str,
        update: SessionUpdate,
    ) -> Option<SessionUpdate> {
        match update {
            SessionUpdate::ToolCall(info) => {
                let is_update_steps = info.title.as_deref().is_some_and(is_update_steps_title)
                    && info.kind.as_deref().is_none_or(|k| k == "other");
                let key = format!("{session_id}\0{}", info.tool_call_id);
                if self.track_update_steps(&key, info.status.as_deref(), is_update_steps) {
                    return extract_plan_entries(info.raw_input.as_ref())
                        .map(|entries| SessionUpdate::Plan { entries });
                }
                let info = self.normalize_tool_call(session_id, info);
                Some(SessionUpdate::ToolCall(info))
            }
            SessionUpdate::ToolCallUpdate(info) => {
                let is_update_steps = info.title.as_deref().is_some_and(is_update_steps_title)
                    && info.kind.as_deref().is_none_or(|k| k == "other");
                let key = format!("{session_id}\0{}", info.tool_call_id);
                if self.track_update_steps(&key, info.status.as_deref(), is_update_steps) {
                    return extract_plan_entries(info.raw_input.as_ref())
                        .map(|entries| SessionUpdate::Plan { entries });
                }
                let info = self.normalize_tool_call(session_id, info);
                Some(SessionUpdate::ToolCallUpdate(info))
            }
            other => Some(other),
        }
    }
}

fn merge_quota_exhausted_details(
    from_text: Option<QuotaExhaustedDetails>,
    secondary: Option<QuotaExhaustedDetails>,
) -> Option<QuotaExhaustedDetails> {
    match (from_text, secondary) {
        (Some(mut text_details), Some(other)) => {
            if text_details.reset_after_ms.is_none() {
                text_details.reset_after_ms = other.reset_after_ms;
                text_details.reset_at_ms = other.reset_at_ms;
            }
            Some(text_details)
        }
        (Some(text_details), None) => Some(text_details),
        (None, Some(other)) => Some(other),
        (None, None) => None,
    }
}

pub fn agy_supports_system_prompt_append(initialize: &InitializeResponse) -> bool {
    initialize
        .agent_capabilities
        .extra
        .get("_meta")
        .and_then(|meta| meta.get("antigravity"))
        .and_then(|agy| agy.get("systemPrompt"))
        .and_then(|sp| sp.get("append"))
        .and_then(Value::as_bool)
        == Some(true)
}

fn is_agy_auth_error(code: i64, message: &str, data: Option<&Value>) -> bool {
    if data.and_then(|value| value.get("authMethods")).is_some() {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    if lower.contains("unauthenticated")
        || lower.contains("unauthorized")
        || lower.contains("sign in")
        || lower.contains("log in")
        || message.contains("SUBSCRIPTION_REQUIRED")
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
    code == -32603 && message.trim_start().starts_with(AGY_NO_BROWSER_PREFIX)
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

fn coerce_agy_mode(
    mode: SessionMode,
    config_options: &ConfigOptionsState,
    modes: Option<&SessionModeState>,
) -> SessionMode {
    match mode {
        SessionMode::Default => SessionMode::Default,
        SessionMode::Plan => SessionMode::Plan,
        SessionMode::AcceptEdits => {
            if mode_is_supported("accept-edits", config_options, modes) {
                SessionMode::AcceptEdits
            } else if mode_is_supported("auto_edit", config_options, modes) {
                SessionMode::Custom("auto_edit".to_string())
            } else if modes.is_none() && config_options.resolve_mode().is_none() {
                SessionMode::AcceptEdits
            } else {
                SessionMode::Default
            }
        }
        SessionMode::Custom(ref raw) => match raw.trim() {
            "yolo" => SessionMode::Default,
            "auto_edit" => coerce_agy_mode(SessionMode::AcceptEdits, config_options, modes),
            "auto" => {
                if mode_is_supported("auto", config_options, modes) {
                    SessionMode::Custom("auto".to_string())
                } else {
                    SessionMode::Default
                }
            }
            "default" => SessionMode::Default,
            "accept-edits" => coerce_agy_mode(SessionMode::AcceptEdits, config_options, modes),
            "plan" => SessionMode::Plan,
            other => SessionMode::Custom(other.to_string()),
        },
    }
}

fn is_update_steps_title(title: &str) -> bool {
    matches!(title.trim(), "Run update_steps" | "Running update_steps")
}

fn is_schedule_title(title: &str) -> bool {
    matches!(
        title.trim().to_ascii_lowercase().as_str(),
        "run schedule" | "running schedule" | "schedule"
    )
}

fn is_manage_task_title(title: &str) -> bool {
    matches!(
        title.trim().to_ascii_lowercase().as_str(),
        "run manage_task"
            | "running manage_task"
            | "manage_task"
            | "run manage task"
            | "running manage task"
            | "manage task"
    )
}

fn detect_internal_scheduler_tool(info: &ToolCallInfo) -> Option<AgyInternalToolKind> {
    if !info.kind.as_deref().is_none_or(|k| {
        matches!(
            k.trim().to_ascii_lowercase().as_str(),
            "" | "other" | "tool"
        )
    }) {
        return None;
    }
    let title = info.title.as_deref()?;
    if is_schedule_title(title) {
        Some(AgyInternalToolKind::Schedule)
    } else if is_manage_task_title(title) {
        Some(AgyInternalToolKind::ManageTask)
    } else {
        None
    }
}

fn apply_internal_scheduler_tool(info: &mut ToolCallInfo, tracked: &TrackedInternalTool) {
    info.kind = Some("tool".to_string());
    info.title = Some(tracked.formatted.title.clone());
    info.extra.insert(
        TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD.to_string(),
        json!(true),
    );
    if let Some(detail) = tracked.formatted.detail.as_ref() {
        info.extra
            .insert(TOOL_EXTRA_DETAIL.to_string(), Value::String(detail.clone()));
    }
    if is_success_tool_call_status(info.status.as_deref()) {
        if let Some(wait_seconds) = tracked.formatted.wait_seconds {
            info.extra.insert(
                TOOL_EXTRA_SCHEDULE_WAIT_SECONDS.to_string(),
                json!(wait_seconds),
            );
        }
        if tracked.formatted.cancels_schedule {
            info.extra
                .insert(TOOL_EXTRA_SCHEDULE_CANCELLED.to_string(), json!(true));
        }
    }
}

fn format_agy_internal_tool(
    kind: AgyInternalToolKind,
    args: &Map<String, Value>,
) -> FormattedAgySchedulerTool {
    match kind {
        AgyInternalToolKind::Schedule => format_agy_schedule_tool(args),
        AgyInternalToolKind::ManageTask => format_agy_manage_task_tool(args),
    }
}

pub(crate) fn format_agy_schedule_tool(args: &Map<String, Value>) -> FormattedAgySchedulerTool {
    let duration_secs = parse_agy_tool_arg_u64(
        args,
        &["DurationSeconds", "duration_seconds", "durationSeconds"],
    );
    let cron = first_agy_tool_arg_str(
        args,
        &["CronExpression", "cron_expression", "cronExpression"],
    );
    let prompt = first_agy_tool_arg_str(args, &["Prompt", "prompt"]);
    let timer_cond = first_agy_tool_arg_str(
        args,
        &["TimerCondition", "timer_condition", "timerCondition"],
    );
    let is_daemon =
        parse_agy_tool_arg_bool(args, &["IsDaemon", "is_daemon", "isDaemon"]).unwrap_or(false);
    let max_iter =
        parse_agy_tool_arg_u64(args, &["MaxIterations", "max_iterations", "maxIterations"]);

    let title = if let Some(secs) = duration_secs.filter(|_| cron.is_none()) {
        let dur = format_compact_seconds(secs);
        if is_daemon {
            format!("Schedule daemon timer ({dur})")
        } else {
            format!("Schedule timer ({dur})")
        }
    } else if let Some(expr) = cron.as_deref() {
        let compact_expr = truncate_agy_tool_chars(expr, 64);
        if is_daemon {
            format!("Schedule daemon cron ({compact_expr})")
        } else {
            format!("Schedule cron ({compact_expr})")
        }
    } else if is_daemon {
        "Schedule daemon".to_string()
    } else {
        "Schedule".to_string()
    };

    let mut detail_parts = Vec::new();
    if let Some(cond) = timer_cond {
        detail_parts.push(format!("Condition: {}", truncate_agy_tool_chars(&cond, 80)));
    }
    if let Some(max) = max_iter {
        detail_parts.push(format!("Max iterations: {max}"));
    }
    if let Some(p) = prompt {
        detail_parts.push(format!("Prompt: {}", truncate_agy_tool_chars(&p, 200)));
    }
    let detail = (!detail_parts.is_empty()).then(|| detail_parts.join("\n"));

    let wait_seconds = (!is_daemon && cron.is_none())
        .then_some(duration_secs)
        .flatten();
    FormattedAgySchedulerTool {
        title,
        detail,
        wait_seconds,
        cancels_schedule: false,
    }
}

pub(crate) fn format_agy_manage_task_tool(args: &Map<String, Value>) -> FormattedAgySchedulerTool {
    let action = first_agy_tool_arg_str(args, &["Action", "action"]);
    let task_id = first_agy_tool_arg_str(args, &["TaskId", "task_id", "taskId"]);
    let input = first_agy_tool_arg_str(args, &["Input", "input"]);

    let title = match (action.as_deref(), task_id.as_deref()) {
        (Some(act), Some(tid)) => format!(
            "Manage task: {} ({})",
            truncate_agy_tool_chars(act, 48),
            truncate_agy_tool_chars(tid, 48)
        ),
        (Some(act), None) => format!("Manage task: {}", truncate_agy_tool_chars(act, 48)),
        (None, Some(tid)) => format!("Manage task ({})", truncate_agy_tool_chars(tid, 48)),
        (None, None) => "Manage task".to_string(),
    };
    let detail = input.map(|val| format!("Input: {}", truncate_agy_tool_chars(&val, 200)));
    let cancels_schedule = action
        .as_deref()
        .is_some_and(|act| act.eq_ignore_ascii_case("kill"));

    FormattedAgySchedulerTool {
        title,
        detail,
        wait_seconds: None,
        cancels_schedule,
    }
}

fn unwrap_agy_tool_arg_str(value: &Value) -> Option<String> {
    let raw = match value {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
                serde_json::from_str::<String>(trimmed).unwrap_or_else(|_| s.clone())
            } else {
                s.clone()
            }
        }
        Value::Number(num) => num.to_string(),
        Value::Bool(flag) => flag.to_string(),
        _ => return None,
    };
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn first_agy_tool_arg_str(args: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| args.get(*key).and_then(unwrap_agy_tool_arg_str))
}

fn parse_agy_tool_arg_u64(args: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
    for key in keys {
        let Some(value) = args.get(*key) else {
            continue;
        };
        if let Some(num) = value.as_u64() {
            return (num > 0).then_some(num);
        }
        if let Some(text) = unwrap_agy_tool_arg_str(value)
            && let Ok(parsed) = text.parse::<u64>()
        {
            return (parsed > 0).then_some(parsed);
        }
    }
    None
}

fn parse_agy_tool_arg_bool(args: &Map<String, Value>, keys: &[&str]) -> Option<bool> {
    for key in keys {
        let Some(value) = args.get(*key) else {
            continue;
        };
        if let Some(flag) = value.as_bool() {
            return Some(flag);
        }
        if let Some(text) = unwrap_agy_tool_arg_str(value) {
            if text.eq_ignore_ascii_case("true") {
                return Some(true);
            }
            if text.eq_ignore_ascii_case("false") {
                return Some(false);
            }
        }
    }
    None
}

fn format_compact_seconds(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        let mins = secs / 60;
        let rem = secs % 60;
        if rem == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m{rem}s")
        }
    } else {
        let hours = secs / 3600;
        let mins = (secs % 3600) / 60;
        let rem = secs % 60;
        match (mins, rem) {
            (0, 0) => format!("{hours}h"),
            (m, 0) => format!("{hours}h{m}m"),
            (0, r) => format!("{hours}h{r}s"),
            (m, r) => format!("{hours}h{m}m{r}s"),
        }
    }
}

fn truncate_agy_tool_chars(text: &str, max_chars: usize) -> String {
    let single_line = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let mut chars = single_line.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn is_generic_command_title(title: &str) -> bool {
    matches!(
        title.trim().to_ascii_lowercase().as_str(),
        "running command" | "run command" | "executing command" | "execute command" | "command"
    )
}

fn extract_plan_entries(raw_input: Option<&Value>) -> Option<Vec<PlanEntry>> {
    let steps = raw_input?.get("steps")?.as_array()?;
    let mut entries = Vec::with_capacity(steps.len());
    for step in steps {
        let Some(title) = step.get("title").and_then(Value::as_str) else {
            continue;
        };
        let status = match step.get("status").and_then(Value::as_str) {
            Some("done") => "completed".to_string(),
            Some(other) => other.to_string(),
            None => "pending".to_string(),
        };
        entries.push(PlanEntry {
            content: title.to_string(),
            priority: Some("medium".to_string()),
            status: Some(status),
            extra: Map::new(),
        });
    }
    Some(entries)
}

fn normalize_tool_call_info(info: &mut ToolCallInfo) {
    if let Some(title) = info.title.as_mut() {
        *title = bound_tail_text(title, TOOL_TEXT_LIMIT, TOOL_TEXT_TRUNCATED);
    }

    let input_obj = info.raw_input.as_ref().and_then(Value::as_object);
    let output_obj = info.raw_output.as_ref().and_then(Value::as_object);

    let command = first_non_empty_str(
        input_obj,
        &["CommandLine", "command_line", "commandLine", "command"],
    )
    .or_else(|| first_non_empty_str(output_obj, &["commandLine", "command_line", "command"]))
    .map(|value| bound_command_text(value, TOOL_TEXT_LIMIT));

    let cwd = first_non_empty_str(
        input_obj,
        &[
            "Cwd",
            "WorkingDirectory",
            "working_dir",
            "workingDir",
            "cwd",
        ],
    )
    .or_else(|| first_non_empty_str(output_obj, &["workingDir", "working_dir", "cwd"]))
    .map(|value| bound_tail_text(value, TOOL_TEXT_LIMIT, TOOL_TEXT_TRUNCATED));

    let aggregated_output = first_str(output_obj, &["combinedOutput", "combined_output"])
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
pub enum AgyProbeStatus {
    Ready,
    BinaryNotFound,
    AuthenticationRequired,
    VerificationRequired,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgyProbeResult {
    pub status: AgyProbeStatus,
    pub binary_path: Option<String>,
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<AgyVerificationChallenge>,
    pub auth_methods: Vec<AuthMethod>,
    pub models: Vec<ConfigOptionValue>,
    pub thought_levels: Vec<ConfigOptionValue>,
    pub modes: Option<SessionModeState>,
    pub config_options: Vec<ConfigOption>,
    pub message: Option<String>,
    pub probed_at_ms: i64,
}

#[derive(Deserialize)]
struct OAuthTokenEmailMeta {
    #[serde(default)]
    id_token_email: Option<Value>,
    #[serde(default)]
    active: Option<Value>,
    #[serde(default)]
    email: Option<Value>,
}

fn normalize_account_email(raw: &str) -> Option<String> {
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

fn read_email_from_oauth_file(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() == 0 || meta.len() > MAX_OAUTH_META_FILE_BYTES {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_OAUTH_META_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() || (bytes.len() as u64) > MAX_OAUTH_META_FILE_BYTES {
        return None;
    }
    let parsed: OAuthTokenEmailMeta = serde_json::from_slice(&bytes).ok()?;
    for candidate in [parsed.id_token_email, parsed.active, parsed.email]
        .into_iter()
        .flatten()
    {
        if let Some(raw_email) = candidate.as_str()
            && let Some(email) = normalize_account_email(raw_email)
        {
            return Some(email);
        }
    }
    None
}

/// Reads the signed-in Google account email from the host Antigravity `.gemini` directory
/// (`antigravity-cli/antigravity-oauth-token`, `antigravity-acp/antigravity-oauth-token`,
/// `google_accounts.json`, or `oauth_creds.json`), without reading, returning, or logging
/// any OAuth token secrets.
pub fn read_agy_profile_email(config: &AgyDriverConfig) -> Option<String> {
    let gemini_home = config
        .host_gemini_dir
        .clone()
        .filter(|path| !path.as_os_str().is_empty())
        .or_else(|| {
            config
                .extra_env
                .get("GEMINI_HOME")
                .map(String::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| {
            env::var("GEMINI_HOME")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| resolve_user_home(&config.extra_env).map(|home| home.join(".gemini")))?;

    let candidates = [
        gemini_home
            .join(AGY_HOST_CLI_DIR_NAME)
            .join("antigravity-oauth-token"),
        gemini_home
            .join(AGY_APP_DATA_DIR_NAME)
            .join("antigravity-oauth-token"),
        gemini_home.join("google_accounts.json"),
        gemini_home.join("oauth_creds.json"),
    ];

    for path in candidates {
        if let Some(email) = read_email_from_oauth_file(&path) {
            return Some(email);
        }
    }
    None
}

fn extract_agy_email_from_session_extra(extra: &Map<String, Value>) -> Option<String> {
    let agy_meta = extra.get("_meta")?.get("antigravity")?;
    let candidates = [
        agy_meta.get("accountEmail").and_then(Value::as_str),
        agy_meta.get("account_email").and_then(Value::as_str),
        agy_meta.get("email").and_then(Value::as_str),
        agy_meta
            .get("user")
            .and_then(|u| u.get("email"))
            .and_then(Value::as_str),
    ];
    for candidate in candidates.into_iter().flatten() {
        if let Some(email) = normalize_account_email(candidate) {
            return Some(email);
        }
    }
    None
}

/// Normalizes Antigravity subscription tier identifiers/names (e.g. `g1-pro-tier`, `Google AI Pro`)
/// into concise user-facing badge labels (`Free`, `Plus`, `Pro`, `Ultra`, `Enterprise`, etc.).
pub fn normalize_agy_tier(id: Option<&str>, name: Option<&str>) -> Option<String> {
    let clean_id = id.map(str::trim).filter(|value| !value.is_empty());
    let clean_name = name.map(str::trim).filter(|value| !value.is_empty());
    if clean_id.is_none() && clean_name.is_none() {
        return None;
    }

    let mut tokens: Vec<String> = Vec::new();
    for raw in [clean_id, clean_name].into_iter().flatten() {
        for token in raw
            .split(|ch: char| !ch.is_ascii_alphanumeric())
            .filter(|part| !part.is_empty())
        {
            tokens.push(token.to_ascii_lowercase());
        }
    }

    let has_token = |needle: &str| tokens.iter().any(|token| token == needle);
    if has_token("ultra") {
        return Some("Ultra".to_string());
    }
    if has_token("enterprise") {
        return Some("Enterprise".to_string());
    }
    if has_token("business") {
        return Some("Business".to_string());
    }
    if has_token("pro") {
        return Some("Pro".to_string());
    }
    if has_token("plus") {
        return Some("Plus".to_string());
    }
    if has_token("free") {
        return Some("Free".to_string());
    }
    if has_token("standard") {
        return Some("Standard".to_string());
    }

    let (source, from_id) = match (clean_name, clean_id) {
        (Some(name), _) => (name, false),
        (None, Some(id)) => (id, true),
        (None, None) => return None,
    };

    let mut label = source.trim().to_string();
    loop {
        let lower = label.to_ascii_lowercase();
        let stripped = [
            "google one ai ",
            "google ai ",
            "google one ",
            "gemini code assist ",
            "gemini ",
            "antigravity ",
            "g1-",
            "g1_",
        ]
        .iter()
        .find_map(|prefix| {
            lower
                .starts_with(prefix)
                .then(|| label[prefix.len()..].trim().to_string())
        });
        match stripped {
            Some(next) if !next.is_empty() => label = next,
            _ => break,
        }
    }

    loop {
        let lower = label.to_ascii_lowercase();
        let stripped = [
            " tier",
            "-tier",
            "_tier",
            " plan",
            "-plan",
            "_plan",
            " subscription",
        ]
        .iter()
        .find_map(|suffix| {
            lower
                .ends_with(suffix)
                .then(|| label[..label.len() - suffix.len()].trim().to_string())
        });
        match stripped {
            Some(next) if !next.is_empty() => label = next,
            _ => break,
        }
    }

    if from_id {
        let words: Vec<String> = label
            .split(['-', '_'])
            .filter(|part| !part.is_empty())
            .map(|word| {
                let mut chars = word.chars();
                match chars.next() {
                    Some(first) => {
                        let mut out = first.to_uppercase().to_string();
                        out.push_str(&chars.as_str().to_ascii_lowercase());
                        out
                    }
                    None => String::new(),
                }
            })
            .collect();
        label = words.join(" ");
    }

    let final_label = label.trim();
    if final_label.is_empty() {
        return None;
    }
    Some(final_label.chars().take(40).collect())
}

/// Extracts and normalizes `_meta.antigravity.tier` from ACP `session/new` response metadata.
pub fn extract_agy_tier_from_session_extra(extra: &Map<String, Value>) -> Option<String> {
    let tier = extra.get("_meta")?.get("antigravity")?.get("tier")?;
    match tier {
        Value::String(raw) => normalize_agy_tier(None, Some(raw)),
        Value::Object(obj) => {
            let id = obj.get("id").and_then(Value::as_str);
            let name = obj.get("name").and_then(Value::as_str);
            normalize_agy_tier(id, name)
        }
        _ => None,
    }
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

/// Resolves an `agy` executable path from `configured`, `ADS_AGY_BIN`, or `PATH`.
pub fn resolve_agy_binary(configured: Option<&str>) -> Option<PathBuf> {
    let raw = configured
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            env::var(AGY_BINARY_ENV)
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_AGY_BINARY.to_string());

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

/// Probes `agy acp` binary readiness, version, auth status, and available models/modes.
/// Avoids spawning if the binary does not exist or auth config is statically incomplete.
pub async fn probe_agy_runtime(config: &AgyDriverConfig, workspace_root: &Path) -> AgyProbeResult {
    let probed_at_ms = now_unix_millis();
    let Some(binary_path) = resolve_agy_binary(Some(&config.binary)) else {
        return AgyProbeResult {
            status: AgyProbeStatus::BinaryNotFound,
            binary_path: None,
            version: None,
            account_email: None,
            tier: None,
            verification: None,
            auth_methods: Vec::new(),
            models: Vec::new(),
            thought_levels: Vec::new(),
            modes: None,
            config_options: Vec::new(),
            message: Some(format!("Antigravity binary '{}' not found.", config.binary)),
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

    let driver: Arc<dyn crate::driver::AcpDriver> =
        Arc::new(AgyDriver::new(effective_config.clone()));
    let launch_ctx = AcpLaunchContext {
        session_key: "agy-probe".to_string(),
        workspace_root: workspace_root.to_path_buf(),
        working_directory: None,
        env: HashMap::new(),
    };
    let session_ctx = AcpSessionContext {
        session_key: "agy-probe".to_string(),
        workspace_root: workspace_root.to_path_buf(),
        working_directory: None,
        mcp_servers: Vec::new(),
    };

    let session_config = AcpSessionConfig {
        transport: crate::transport::AcpTransportConfig::default().with_rpc_timeout(timeout),
        ..Default::default()
    };

    let probe_started_at = SystemTime::now();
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
            return probe_error_result(
                &effective_config,
                Some(binary_str),
                None,
                Vec::new(),
                error,
                None,
                probed_at_ms,
            );
        }
    };
    let probe_pid = session.transport().pid();

    let init = match session.initialize().await {
        Ok(init) => init,
        Err(error) => {
            session.shutdown().await;
            let fallback_verification = if error.is_verification_required() {
                None
            } else {
                extract_agy_verification_from_pid_log_since(
                    &effective_config,
                    probe_pid,
                    0,
                    Some(probe_started_at),
                )
            };
            return probe_error_result(
                &effective_config,
                Some(binary_str),
                None,
                Vec::new(),
                error,
                fallback_verification,
                probed_at_ms,
            );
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
            let tier = extract_agy_tier_from_session_extra(&created.extra);
            let account_email = read_agy_profile_email(&effective_config)
                .or_else(|| extract_agy_email_from_session_extra(&created.extra));
            let verification = extract_agy_verification_from_pid_log_since(
                &effective_config,
                probe_pid,
                0,
                Some(probe_started_at),
            );
            AgyProbeResult {
                status: AgyProbeStatus::Ready,
                binary_path: Some(binary_str),
                version,
                account_email,
                tier,
                verification,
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
            let fallback_verification = if error.is_verification_required() {
                None
            } else {
                extract_agy_verification_from_pid_log_since(
                    &effective_config,
                    probe_pid,
                    0,
                    Some(probe_started_at),
                )
            };
            probe_error_result(
                &effective_config,
                Some(binary_str),
                version,
                auth_methods,
                error,
                fallback_verification,
                probed_at_ms,
            )
        }
    }
}

fn probe_error_result(
    config: &AgyDriverConfig,
    binary_path: Option<String>,
    version: Option<String>,
    auth_methods: Vec<AuthMethod>,
    error: AcpError,
    fallback_verification: Option<AgyVerificationChallenge>,
    probed_at_ms: i64,
) -> AgyProbeResult {
    let verification = error
        .verification_details()
        .map(AgyVerificationChallenge::from_error_details)
        .or(fallback_verification);
    let status = if verification.is_some() {
        AgyProbeStatus::VerificationRequired
    } else if error.is_auth_required() {
        AgyProbeStatus::AuthenticationRequired
    } else {
        AgyProbeStatus::Error
    };
    let account_email = verification
        .as_ref()
        .and_then(|_| read_agy_profile_email(config));
    let message = verification
        .as_ref()
        .and_then(|challenge| challenge.message.clone())
        .or_else(|| Some(error.to_string()));
    AgyProbeResult {
        status,
        binary_path,
        version,
        account_email,
        tier: None,
        verification,
        auth_methods,
        models: Vec::new(),
        thought_levels: Vec::new(),
        modes: None,
        config_options: Vec::new(),
        message,
        probed_at_ms,
    }
}

impl ProbeCacheValue for AgyProbeResult {
    fn is_ready(&self) -> bool {
        self.status == AgyProbeStatus::Ready
    }

    fn is_transient_error(&self) -> bool {
        self.status == AgyProbeStatus::Error
    }

    fn account_email(&self) -> Option<&str> {
        self.account_email.as_deref()
    }
}

/// Thread-safe cached prober preventing redundant PyInstaller unpack storms on frequent status checks.
pub struct AgyProbeCache {
    inner: ProbeCache<AgyProbeResult>,
}

impl Default for AgyProbeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl AgyProbeCache {
    pub fn new() -> Self {
        Self {
            inner: ProbeCache::new(DEFAULT_AGY_PROBE_STALE_TTL, DEFAULT_AGY_PROBE_ERROR_BACKOFF),
        }
    }

    pub fn with_policy(stale_ttl: Duration, error_backoff: Duration) -> Self {
        Self {
            inner: ProbeCache::with_policy(stale_ttl, error_backoff),
        }
    }

    pub async fn cached(&self, cache_key: &str) -> Option<AgyProbeResult> {
        self.inner.cached_at(cache_key, Instant::now()).await
    }

    pub async fn invalidate(&self, cache_key: &str) {
        self.inner.invalidate(cache_key).await;
    }

    pub async fn get_or_probe(
        &self,
        cache_key: &str,
        ttl: Duration,
        config: &AgyDriverConfig,
        workspace_root: &Path,
    ) -> AgyProbeResult {
        let disk_email_before = self.read_disk_email_if_cached(cache_key, config).await;
        let captured_epoch = match self
            .inner
            .lookup_cached_or_epoch(cache_key, ttl, Instant::now(), disk_email_before.as_deref())
            .await
        {
            Ok(hit) => return hit,
            Err(epoch) => epoch,
        };
        let fresh = probe_agy_runtime(config, workspace_root).await;
        let disk_email_after = if fresh.status == AgyProbeStatus::Error {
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
        config: &AgyDriverConfig,
    ) -> Option<String> {
        if !self.inner.has_ready_account_email(cache_key).await {
            return None;
        }
        let cfg = config.clone();
        tokio::task::spawn_blocking(move || read_agy_profile_email(&cfg))
            .await
            .ok()
            .flatten()
    }

    #[cfg(test)]
    async fn cached_at(&self, cache_key: &str, now: Instant) -> Option<AgyProbeResult> {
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
    ) -> AgyProbeResult
    where
        F: FnOnce() -> AgyProbeResult,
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

/// Remaining quota percentage for a single official Antigravity `/usage` window (`5h` or `weekly`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgyUsageQuotaBucket {
    pub id: String,
    pub name: String,
    pub window: String,
    pub remaining_fraction: f64,
    pub remaining_percent: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_time: Option<String>,
}

/// Model group returned by official `agy -p "/usage" --output-format json`, containing only
/// `5h` and `weekly` remaining quota buckets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgyUsageQuotaGroup {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub buckets: Vec<AgyUsageQuotaBucket>,
}

/// Cached snapshot of Antigravity 5-hour and weekly remaining quota percentages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgyUsageQuotaSnapshot {
    pub groups: Vec<AgyUsageQuotaGroup>,
    pub queried_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgyUsageQuotaError {
    Unsupported(String),
    BinaryNotFound(String),
    AuthenticationRequired(String),
    VerificationRequired(AgyVerificationChallenge),
    Timeout(String),
    InvalidResponse(String),
    Failed(String),
}

impl std::fmt::Display for AgyUsageQuotaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(msg)
            | Self::BinaryNotFound(msg)
            | Self::AuthenticationRequired(msg)
            | Self::Timeout(msg)
            | Self::InvalidResponse(msg)
            | Self::Failed(msg) => write!(f, "{msg}"),
            Self::VerificationRequired(challenge) => write!(
                f,
                "{}",
                challenge
                    .message
                    .as_deref()
                    .unwrap_or(DEFAULT_VERIFICATION_MESSAGE)
            ),
        }
    }
}

impl std::error::Error for AgyUsageQuotaError {}

#[derive(Debug, Deserialize)]
struct RawUsageEnvelope {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    response: Option<String>,
    #[serde(default)]
    command: Option<RawUsageCommand>,
}

#[derive(Debug, Deserialize)]
struct RawUsageCommand {
    #[serde(default)]
    name: String,
    #[serde(default)]
    data: Option<RawUsageData>,
}

#[derive(Debug, Deserialize)]
struct RawUsageData {
    #[serde(default)]
    groups: Vec<RawUsageGroup>,
}

#[derive(Debug, Deserialize)]
struct RawUsageGroup {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    buckets: Vec<RawUsageBucket>,
}

#[derive(Debug, Deserialize)]
struct RawUsageBucket {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    window: String,
    #[serde(default)]
    remaining_fraction: Option<f64>,
    #[serde(default)]
    reset_time: Option<String>,
}

fn decode_usage_envelope(stdout: &str) -> Option<RawUsageEnvelope> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(envelope) = serde_json::from_str::<RawUsageEnvelope>(trimmed) {
        return Some(envelope);
    }

    // Fallback when the CLI emits leading diagnostic lines before the JSON object.
    let mut candidate_offsets = Vec::new();
    let bytes = trimmed.as_bytes();
    for (idx, &byte) in bytes.iter().enumerate() {
        if byte == b'{' && (idx == 0 || bytes[idx - 1] == b'\n' || bytes[idx - 1] == b'\r') {
            candidate_offsets.push(idx);
        }
    }
    for offset in candidate_offsets.into_iter().rev() {
        let slice = trimmed[offset..].trim();
        if let Ok(envelope) = serde_json::from_str::<RawUsageEnvelope>(slice)
            && (envelope.command.is_some() || envelope.status.is_some())
        {
            return Some(envelope);
        }
        if let Some(first_line) = slice.lines().next()
            && let Ok(envelope) = serde_json::from_str::<RawUsageEnvelope>(first_line.trim())
            && (envelope.command.is_some() || envelope.status.is_some())
        {
            return Some(envelope);
        }
    }
    None
}

/// Parses ONLY the `5h` and `weekly` remaining quota buckets from official
/// `agy -p "/usage" --output-format json` output, discarding all token usage or turn fields.
pub fn parse_agy_usage_quota_json(
    stdout: &str,
    queried_at: i64,
) -> Result<AgyUsageQuotaSnapshot, AgyUsageQuotaError> {
    let envelope = decode_usage_envelope(stdout).ok_or_else(|| {
        AgyUsageQuotaError::InvalidResponse(
            "Antigravity /usage returned unexpected non-JSON output.".to_string(),
        )
    })?;

    if let Some(status) = envelope
        .status
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        && !status.eq_ignore_ascii_case("SUCCESS")
    {
        let raw_detail = envelope.error.as_deref().or(envelope.response.as_deref());
        if let Some(mut challenge) = raw_detail.and_then(extract_agy_verification_from_text) {
            challenge.detected_at = Some(queried_at);
            return Err(AgyUsageQuotaError::VerificationRequired(challenge));
        }
        if raw_detail.is_some_and(looks_like_usage_auth_error_text) {
            return Err(AgyUsageQuotaError::AuthenticationRequired(
                "Antigravity is not signed in. Sign in with Google OAuth before querying quota."
                    .to_string(),
            ));
        }
        let detail = raw_detail.and_then(sanitize_usage_error_detail);
        let message = match detail {
            Some(detail) => format!("Antigravity /usage failed ({status}): {detail}"),
            None => format!("Antigravity /usage returned non-success status '{status}'."),
        };
        return Err(AgyUsageQuotaError::Failed(message));
    }

    let command = envelope.command.ok_or_else(|| {
        AgyUsageQuotaError::InvalidResponse(
            "Antigravity /usage output did not include command quota data.".to_string(),
        )
    })?;
    if !command.name.trim().eq_ignore_ascii_case("usage") {
        return Err(AgyUsageQuotaError::InvalidResponse(format!(
            "Antigravity CLI returned unexpected command '{}' instead of 'usage'.",
            command.name.trim()
        )));
    }
    let raw_groups = command.data.map(|data| data.groups).unwrap_or_default();

    let mut groups = Vec::new();
    for raw_group in raw_groups {
        let group_name = raw_group.name.trim().to_string();
        if group_name.is_empty() {
            continue;
        }
        let description = raw_group
            .description
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string);

        let mut buckets = Vec::new();
        for raw_bucket in raw_group.buckets {
            let window = match raw_bucket.window.trim().to_ascii_lowercase().as_str() {
                "5h" => "5h".to_string(),
                "weekly" => "weekly".to_string(),
                _ => continue,
            };
            let Some(raw_fraction) = raw_bucket
                .remaining_fraction
                .filter(|value| value.is_finite())
            else {
                continue;
            };
            let remaining_fraction = raw_fraction.clamp(0.0, 1.0);
            let remaining_percent = (remaining_fraction * 100.0).round() as u8;
            let id = {
                let trimmed = raw_bucket.id.trim();
                if trimmed.is_empty() {
                    window.clone()
                } else {
                    trimmed.to_string()
                }
            };
            let name = {
                let trimmed = raw_bucket.name.trim();
                if trimmed.is_empty() {
                    if window == "5h" {
                        "Five Hour Limit Remaining".to_string()
                    } else {
                        "Weekly Limit Remaining".to_string()
                    }
                } else {
                    trimmed.to_string()
                }
            };
            let reset_time = raw_bucket
                .reset_time
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string);

            buckets.push(AgyUsageQuotaBucket {
                id,
                name,
                window,
                remaining_fraction,
                remaining_percent,
                reset_time,
            });
        }

        if buckets.is_empty() {
            continue;
        }
        buckets.sort_by_key(|bucket| if bucket.window == "5h" { 0u8 } else { 1u8 });
        groups.push(AgyUsageQuotaGroup {
            name: group_name,
            description,
            buckets,
        });
    }

    if groups.is_empty() {
        return Err(AgyUsageQuotaError::InvalidResponse(
            "Antigravity /usage output did not contain any 5-hour or weekly quota buckets."
                .to_string(),
        ));
    }

    Ok(AgyUsageQuotaSnapshot { groups, queried_at })
}

fn contains_usage_auth_prompt(bytes: &[u8], ignore_json_object: bool) -> bool {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim_start();
    if ignore_json_object && trimmed.starts_with('{') {
        return false;
    }
    looks_like_usage_auth_error_text(trimmed)
}

fn looks_like_usage_auth_error_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("authentication required")
        || lower.contains("please visit the url to log in")
        || lower.contains("waiting for authentication")
        || lower.contains("open the following link to authenticate")
        || lower.contains("not signed in")
        || lower.contains("unauthenticated")
}

fn looks_like_usage_api_key_error_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("gemini_api_key") || lower.contains("api key") || lower.contains("api_key")
}

fn sanitize_usage_error_detail(raw: &str) -> Option<String> {
    let line = raw.lines().map(str::trim).find(|line| {
        !line.is_empty()
            && !line.starts_with("http://")
            && !line.starts_with("https://")
            && !line.contains("accounts.google.com/o/oauth2")
    })?;
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    if collapsed.chars().count() <= MAX_USAGE_ERROR_DETAIL_CHARS {
        return Some(collapsed);
    }
    let truncated: String = collapsed
        .chars()
        .take(MAX_USAGE_ERROR_DETAIL_CHARS)
        .collect();
    Some(format!("{truncated}…"))
}

enum UsageReadOutcome {
    Completed {
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        truncated: bool,
    },
    AuthPromptDetected,
}

/// Runs the official read-only `agy -p "/usage" --output-format json` command on-demand
/// against the host-default Antigravity profile with a bounded timeout, isolated process-group
/// cleanup, and safe environment construction.
pub async fn query_agy_usage_quota(
    config: &AgyDriverConfig,
    workspace_root: &Path,
) -> Result<AgyUsageQuotaSnapshot, AgyUsageQuotaError> {
    let Some(binary_path) = resolve_agy_binary(Some(&config.binary)) else {
        return Err(AgyUsageQuotaError::BinaryNotFound(format!(
            "Antigravity CLI '{}' was not found on PATH.",
            config.binary
        )));
    };

    let mut base_env: HashMap<String, String> = env::vars().collect();
    for (key, value) in &config.extra_env {
        base_env.insert(key.clone(), value.clone());
    }

    let auth_required_message =
        "Antigravity is not signed in. Sign in with Google OAuth before querying quota.";

    let mut launch_env = build_host_default_env(&base_env, config.host_gemini_dir.as_deref());
    launch_env.remove("DISPLAY");
    launch_env.remove("WAYLAND_DISPLAY");

    let mut command = Command::new(&binary_path);
    command.args(["-p", "/usage", "--output-format", "json"]);
    command.env_clear();
    command.envs(&launch_env);
    if workspace_root.is_dir() {
        command.current_dir(workspace_root);
    }
    command.stdin(Stdio::null());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command.kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);

    let mut child = command.spawn().map_err(|error| {
        AgyUsageQuotaError::Failed(format!(
            "Failed to spawn Antigravity CLI '{}': {error}",
            config.binary
        ))
    })?;
    let mut group_guard = ProcessGroupGuard { pid: child.id() };
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let timeout = if config.probe_timeout.is_zero() {
        resolve_acp_probe_timeout()
    } else {
        config.probe_timeout
    };

    let run_result = tokio::time::timeout(timeout, async {
        let mut stdout_buf = Vec::new();
        let mut stderr_buf = Vec::new();
        let mut total_bytes: usize = 0;
        let mut truncated = false;
        let mut out_chunk = [0u8; 8192];
        let mut err_chunk = [0u8; 8192];

        while stdout_pipe.is_some() || stderr_pipe.is_some() {
            tokio::select! {
                res = async {
                    match stdout_pipe.as_mut() {
                        Some(pipe) => pipe.read(&mut out_chunk).await,
                        None => std::future::pending().await,
                    }
                } => {
                    match res {
                        Ok(0) | Err(_) => {
                            stdout_pipe = None;
                        }
                        Ok(n) => {
                            let remaining = MAX_USAGE_OUTPUT_BYTES.saturating_sub(total_bytes);
                            let take = n.min(remaining);
                            if take > 0 {
                                stdout_buf.extend_from_slice(&out_chunk[..take]);
                                total_bytes = total_bytes.saturating_add(take);
                            }
                            if take < n {
                                truncated = true;
                            }
                            if take > 0 && contains_usage_auth_prompt(&stdout_buf, true) {
                                return Ok((UsageReadOutcome::AuthPromptDetected, None));
                            }
                        }
                    }
                }
                res = async {
                    match stderr_pipe.as_mut() {
                        Some(pipe) => pipe.read(&mut err_chunk).await,
                        None => std::future::pending().await,
                    }
                } => {
                    match res {
                        Ok(0) | Err(_) => {
                            stderr_pipe = None;
                        }
                        Ok(n) => {
                            let remaining = MAX_USAGE_OUTPUT_BYTES.saturating_sub(total_bytes);
                            let take = n.min(remaining);
                            if take > 0 {
                                stderr_buf.extend_from_slice(&err_chunk[..take]);
                                total_bytes = total_bytes.saturating_add(take);
                            }
                            if take < n {
                                truncated = true;
                            }
                            if take > 0 && contains_usage_auth_prompt(&stderr_buf, false) {
                                return Ok((UsageReadOutcome::AuthPromptDetected, None));
                            }
                        }
                    }
                }
            }
        }

        let status = child.wait().await?;
        Ok::<_, std::io::Error>((
            UsageReadOutcome::Completed {
                stdout: stdout_buf,
                stderr: stderr_buf,
                truncated,
            },
            Some(status),
        ))
    })
    .await;

    let (outcome, status) = match run_result {
        Ok(Ok(pair)) => pair,
        Ok(Err(error)) => {
            drop(group_guard);
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            return Err(AgyUsageQuotaError::Failed(format!(
                "Failed while waiting for `agy /usage`: {error}"
            )));
        }
        Err(_) => {
            drop(group_guard);
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            return Err(AgyUsageQuotaError::Timeout(format!(
                "Timed out waiting for `agy /usage` after {}s.",
                timeout.as_secs().max(1)
            )));
        }
    };

    match outcome {
        UsageReadOutcome::AuthPromptDetected => {
            drop(group_guard);
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            Err(AgyUsageQuotaError::AuthenticationRequired(
                auth_required_message.to_string(),
            ))
        }
        UsageReadOutcome::Completed {
            stdout,
            stderr,
            truncated,
        } => {
            // Child was reaped by `child.wait()` above; disarm guard to avoid signaling a reused PID.
            group_guard.disarm();
            if truncated {
                return Err(AgyUsageQuotaError::InvalidResponse(
                    "Antigravity /usage output exceeded the maximum allowed size.".to_string(),
                ));
            }
            let stdout_text = String::from_utf8_lossy(&stdout);
            let stderr_text = String::from_utf8_lossy(&stderr);
            let exit_status = status.expect("completed usage query includes exit status");
            if exit_status.success() {
                return parse_agy_usage_quota_json(&stdout_text, now_unix_millis());
            }

            let envelope_raw = decode_usage_envelope(&stdout_text)
                .and_then(|envelope| envelope.error.or(envelope.response));
            let combined_for_match = format!("{stderr_text}\n{stdout_text}");
            if let Some(mut challenge) = envelope_raw
                .as_deref()
                .and_then(extract_agy_verification_from_text)
                .or_else(|| extract_agy_verification_from_text(&combined_for_match))
            {
                challenge.detected_at = Some(now_unix_millis());
                return Err(AgyUsageQuotaError::VerificationRequired(challenge));
            }
            let envelope_detail = envelope_raw
                .as_deref()
                .and_then(sanitize_usage_error_detail);
            if looks_like_usage_auth_error_text(&combined_for_match) {
                return Err(AgyUsageQuotaError::AuthenticationRequired(
                    auth_required_message.to_string(),
                ));
            }
            let detail = envelope_detail
                .or_else(|| sanitize_usage_error_detail(&stderr_text))
                .or_else(|| sanitize_usage_error_detail(&stdout_text));
            if exit_status.code() == Some(2) {
                if looks_like_usage_api_key_error_text(&combined_for_match) {
                    return Err(AgyUsageQuotaError::Unsupported(
                        "Antigravity CLI is using GEMINI_API_KEY authentication, which does not have 5-hour or weekly quota limits."
                            .to_string(),
                    ));
                }
                let message = match detail {
                    Some(detail) => format!(
                        "Antigravity /usage is unavailable for the current CLI authentication mode: {detail}"
                    ),
                    None => "Antigravity /usage is unavailable for the current CLI authentication mode (exit code 2)."
                        .to_string(),
                };
                return Err(AgyUsageQuotaError::Unsupported(message));
            }

            let code_suffix = exit_status
                .code()
                .map(|code| format!(" (exit code {code})"))
                .unwrap_or_default();
            let message = match detail {
                Some(detail) => format!("Antigravity /usage failed{code_suffix}: {detail}"),
                None => format!("Antigravity /usage failed{code_suffix}."),
            };
            Err(AgyUsageQuotaError::Failed(message))
        }
    }
}

fn is_usage_bucket_exhausted(bucket: &AgyUsageQuotaBucket) -> bool {
    bucket.remaining_percent == 0 || bucket.remaining_fraction <= 0.001
}

fn usage_group_matches_model(group: &AgyUsageQuotaGroup, model_lower: &str) -> bool {
    let name_lower = group.name.to_ascii_lowercase();
    let desc_lower = group
        .description
        .as_deref()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let combined = format!("{name_lower} {desc_lower}");
    if model_lower.contains("claude") {
        return combined.contains("claude");
    }
    if model_lower.contains("gemini") {
        return combined.contains("gemini");
    }
    if model_lower.contains("gpt")
        || model_lower.contains("openai")
        || model_lower.contains("codex")
    {
        return combined.contains("gpt") || combined.contains("openai");
    }
    (!name_lower.is_empty() && model_lower.contains(&name_lower))
        || (!model_lower.is_empty() && name_lower.contains(model_lower))
}

fn select_matching_usage_groups<'a>(
    snapshot: &'a AgyUsageQuotaSnapshot,
    requested_model: Option<&str>,
) -> Vec<&'a AgyUsageQuotaGroup> {
    if let Some(model_lower) = requested_model
        .map(str::trim)
        .map(|value| value.strip_prefix("agy:").unwrap_or(value))
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase)
    {
        let matched: Vec<&AgyUsageQuotaGroup> = snapshot
            .groups
            .iter()
            .filter(|group| usage_group_matches_model(group, &model_lower))
            .collect();
        if !matched.is_empty() {
            return matched;
        }
    }
    let exhausted: Vec<&AgyUsageQuotaGroup> = snapshot
        .groups
        .iter()
        .filter(|group| group.buckets.iter().any(is_usage_bucket_exhausted))
        .collect();
    if !exhausted.is_empty() {
        return exhausted;
    }
    snapshot.groups.iter().collect()
}

/// Resolves the best future quota reset timestamp (epoch ms) from an `agy /usage` snapshot
/// when a quota exhaustion banner did not provide an explicit relative duration.
pub fn resolve_agy_usage_quota_reset_at_ms(
    snapshot: &AgyUsageQuotaSnapshot,
    requested_model: Option<&str>,
    now_ms: i64,
) -> Option<i64> {
    let groups = select_matching_usage_groups(snapshot, requested_model);
    let mut exhausted_max: Option<i64> = None;
    for group in &groups {
        for bucket in &group.buckets {
            if !is_usage_bucket_exhausted(bucket) {
                continue;
            }
            if let Some(reset_ms) = bucket
                .reset_time
                .as_deref()
                .and_then(parse_agy_timestamp_ms)
                .filter(|ts| *ts > now_ms)
            {
                exhausted_max = Some(exhausted_max.map_or(reset_ms, |prev| prev.max(reset_ms)));
            }
        }
    }
    if exhausted_max.is_some() {
        return exhausted_max;
    }
    let mut five_hour_min: Option<i64> = None;
    let mut any_min: Option<i64> = None;
    for group in &groups {
        for bucket in &group.buckets {
            if let Some(reset_ms) = bucket
                .reset_time
                .as_deref()
                .and_then(parse_agy_timestamp_ms)
                .filter(|ts| *ts > now_ms)
            {
                if bucket.window == "5h" {
                    five_hour_min = Some(five_hour_min.map_or(reset_ms, |prev| prev.min(reset_ms)));
                }
                any_min = Some(any_min.map_or(reset_ms, |prev| prev.min(reset_ms)));
            }
        }
    }
    five_hour_min.or(any_min)
}

/// Returns the earliest upcoming `5h` bucket `reset_time` timestamp (epoch ms, strictly after
/// `snapshot.queried_at`) across all groups in an `agy /usage` snapshot.
pub fn earliest_agy_five_hour_reset_ms(snapshot: &AgyUsageQuotaSnapshot) -> Option<i64> {
    snapshot
        .groups
        .iter()
        .flat_map(|group| group.buckets.iter())
        .filter(|bucket| bucket.window == "5h")
        .filter_map(|bucket| {
            bucket
                .reset_time
                .as_deref()
                .and_then(parse_agy_timestamp_ms)
        })
        .filter(|reset_ms| *reset_ms > snapshot.queried_at)
        .min()
}

/// Returns `Some(reset_at_ms)` if the matching model group in `/usage` currently reports an
/// exhausted (`0%`) quota bucket whose official `reset_time` is still in the future.
pub fn check_agy_usage_quota_blocked_until_ms(
    snapshot: &AgyUsageQuotaSnapshot,
    requested_model: Option<&str>,
    now_ms: i64,
) -> Option<i64> {
    let groups = select_matching_usage_groups(snapshot, requested_model);
    let mut blocked_until: Option<i64> = None;
    for group in &groups {
        for bucket in &group.buckets {
            if !is_usage_bucket_exhausted(bucket) {
                continue;
            }
            if let Some(reset_ms) = bucket
                .reset_time
                .as_deref()
                .and_then(parse_agy_timestamp_ms)
                .filter(|ts| *ts > now_ms)
            {
                blocked_until = Some(blocked_until.map_or(reset_ms, |prev| prev.max(reset_ms)));
            }
        }
    }
    blocked_until
}

#[cfg(test)]
mod quota_tests {
    use super::*;

    #[test]
    fn parses_relative_quota_reset_durations_and_rejects_malformed() {
        assert_eq!(
            parse_agy_quota_reset_duration_ms(
                "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 2h42m8s."
            ),
            Some(((2 * 3600) + (42 * 60) + 8) * 1_000)
        );
        assert_eq!(
            parse_agy_quota_reset_duration_ms("Resets in 45m"),
            Some(45 * 60 * 1_000)
        );
        assert_eq!(
            parse_agy_quota_reset_duration_ms("Resets in 30s."),
            Some(30_000)
        );
        assert_eq!(
            parse_agy_quota_reset_duration_ms("Resets in 1d2h30m"),
            Some(((26 * 3600) + (30 * 60)) * 1_000)
        );
        assert_eq!(
            parse_agy_quota_reset_duration_ms("Resets in 1 hour 15 minutes."),
            Some((75 * 60) * 1_000)
        );
        assert_eq!(
            parse_agy_quota_reset_duration_ms(
                "Resets in 2h42m8s.: RESOURCE_EXHAUSTED (code 429): Individual quota reached."
            ),
            Some(((2 * 3600) + (42 * 60) + 8) * 1_000)
        );
        assert_eq!(parse_agy_quota_reset_duration_ms("Resets in 0s."), None);
        assert_eq!(parse_agy_quota_reset_duration_ms("Resets in soon."), None);
        assert_eq!(parse_agy_quota_reset_duration_ms("Resets in 5x"), None);
        assert_eq!(parse_agy_quota_reset_duration_ms("Resets in 2h3h"), None);
        assert_eq!(parse_agy_quota_reset_duration_ms("Resets in 45d"), None);
    }

    #[test]
    fn detects_real_quota_banners_and_avoids_prose_false_positives() {
        let now = 1_700_000_000_000i64;
        let standalone = "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 2h42m8s.";
        let details = extract_agy_quota_exhausted_from_text(standalone, now).expect("standalone");
        assert_eq!(details.reset_after_ms, Some(9_728_000));
        assert_eq!(details.reset_at_ms, Some(now + 9_728_000));
        assert_eq!(strip_trailing_agy_quota_banner(standalone), "");

        let mid_turn = "PR #417 opened and waiting for review.\n⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 1h5m.";
        let mid_details = extract_agy_quota_exhausted_from_text(mid_turn, now).expect("mid-turn");
        assert_eq!(mid_details.reset_after_ms, Some(3_900_000));
        assert_eq!(
            strip_trailing_agy_quota_banner(mid_turn),
            "PR #417 opened and waiting for review."
        );

        let inline_concat = "Waiting for review.⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 10m.";
        let inline_details =
            extract_agy_quota_exhausted_from_text(inline_concat, now).expect("inline concat");
        assert_eq!(inline_details.reset_after_ms, Some(600_000));
        assert_eq!(
            strip_trailing_agy_quota_banner(inline_concat),
            "Waiting for review."
        );

        // False-positive guards: quoted, bulleted, and explanatory prose must never trigger.
        for false_positive in [
            "When agy hits quota it emits `⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 2h42m8s.` as text.",
            "Observed message: \"⚠ Individual quota reached. Resets in 2h42m8s.\"",
            "- ⚠ Individual quota reached. Please upgrade your subscription. Resets in 2h42m8s.",
            "> ⚠ Individual quota reached. Please upgrade your subscription. Resets in 2h42m8s.",
            "Individual quota reached is handled by auto-resume in ads-acp.",
        ] {
            assert!(
                extract_agy_quota_exhausted_from_text(false_positive, now).is_none(),
                "unexpected false positive for: {false_positive}"
            );
        }
    }

    #[test]
    fn extracts_quota_exhausted_from_offset_scoped_pid_log() {
        let now = 1_700_000_000_000i64;
        let line = "E20261213 21:54:19.123456 709951 agent.go:42] agent executor error: generating and executing: transport error (ResourceExhausted, HTTP 429): Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 2h42m8s.: RESOURCE_EXHAUSTED (code 429): Individual quota reached.";
        let details = extract_agy_quota_exhausted_from_log_text(line, now).expect("log line");
        assert_eq!(details.reset_after_ms, Some(9_728_000));
        assert_eq!(details.reset_at_ms, Some(now + 9_728_000));
        assert!(details.message.contains("Individual quota reached"));
        assert!(!details.message.contains("RESOURCE_EXHAUSTED"));
    }

    #[test]
    fn resolves_usage_quota_fallback_and_precheck_blocking() {
        let now = parse_agy_timestamp_ms("2026-12-14T00:00:00Z").expect("now");
        let snapshot = AgyUsageQuotaSnapshot {
            queried_at: now,
            groups: vec![
                AgyUsageQuotaGroup {
                    name: "Gemini".to_string(),
                    description: Some("Gemini models".to_string()),
                    buckets: vec![
                        AgyUsageQuotaBucket {
                            id: "5h".to_string(),
                            name: "Five Hour Limit Remaining".to_string(),
                            window: "5h".to_string(),
                            remaining_fraction: 0.0,
                            remaining_percent: 0,
                            reset_time: Some("2026-12-14T02:30:00Z".to_string()),
                        },
                        AgyUsageQuotaBucket {
                            id: "weekly".to_string(),
                            name: "Weekly Limit Remaining".to_string(),
                            window: "weekly".to_string(),
                            remaining_fraction: 0.8,
                            remaining_percent: 80,
                            reset_time: Some("2026-12-20T00:00:00Z".to_string()),
                        },
                    ],
                },
                AgyUsageQuotaGroup {
                    name: "Claude".to_string(),
                    description: Some("Claude models".to_string()),
                    buckets: vec![AgyUsageQuotaBucket {
                        id: "5h".to_string(),
                        name: "Five Hour Limit Remaining".to_string(),
                        window: "5h".to_string(),
                        remaining_fraction: 0.5,
                        remaining_percent: 50,
                        reset_time: Some("2026-12-14T04:00:00Z".to_string()),
                    }],
                },
            ],
        };

        let expected_gemini_reset =
            parse_agy_timestamp_ms("2026-12-14T02:30:00Z").expect("gemini reset");
        assert_eq!(
            resolve_agy_usage_quota_reset_at_ms(&snapshot, Some("gemini-3-pro"), now),
            Some(expected_gemini_reset)
        );
        assert_eq!(
            check_agy_usage_quota_blocked_until_ms(&snapshot, Some("gemini-3-pro"), now),
            Some(expected_gemini_reset)
        );
        // Claude group still has 50% remaining, so pre-check must not block it.
        assert_eq!(
            check_agy_usage_quota_blocked_until_ms(&snapshot, Some("claude-sonnet-4"), now),
            None
        );
        // When both 5h and weekly are exhausted, the later weekly reset governs.
        let mut weekly_exhausted = snapshot.clone();
        weekly_exhausted.groups[0].buckets[1].remaining_fraction = 0.0;
        weekly_exhausted.groups[0].buckets[1].remaining_percent = 0;
        let expected_weekly_reset =
            parse_agy_timestamp_ms("2026-12-20T00:00:00Z").expect("weekly reset");
        assert_eq!(
            resolve_agy_usage_quota_reset_at_ms(&weekly_exhausted, Some("gemini-3-pro"), now),
            Some(expected_weekly_reset)
        );
    }

    #[test]
    fn finds_earliest_five_hour_reset_across_groups() {
        let now = parse_agy_timestamp_ms("2026-12-14T00:00:00Z").expect("now");
        let snapshot = AgyUsageQuotaSnapshot {
            queried_at: now,
            groups: vec![
                AgyUsageQuotaGroup {
                    name: "Gemini".to_string(),
                    description: None,
                    buckets: vec![
                        AgyUsageQuotaBucket {
                            id: "weekly".to_string(),
                            name: "Weekly Limit Remaining".to_string(),
                            window: "weekly".to_string(),
                            remaining_fraction: 0.9,
                            remaining_percent: 90,
                            reset_time: Some("2026-12-14T00:30:00Z".to_string()),
                        },
                        AgyUsageQuotaBucket {
                            id: "5h".to_string(),
                            name: "Five Hour Limit Remaining".to_string(),
                            window: "5h".to_string(),
                            remaining_fraction: 0.8,
                            remaining_percent: 80,
                            reset_time: Some("2026-12-14T04:00:00Z".to_string()),
                        },
                    ],
                },
                AgyUsageQuotaGroup {
                    name: "Claude".to_string(),
                    description: None,
                    buckets: vec![AgyUsageQuotaBucket {
                        id: "3p-5h".to_string(),
                        name: "Five Hour Limit Remaining".to_string(),
                        window: "5h".to_string(),
                        remaining_fraction: 0.7,
                        remaining_percent: 70,
                        reset_time: Some("2026-12-14T02:15:00Z".to_string()),
                    }],
                },
            ],
        };
        assert_eq!(
            earliest_agy_five_hour_reset_ms(&snapshot),
            parse_agy_timestamp_ms("2026-12-14T02:15:00Z")
        );

        let mixed_stale = AgyUsageQuotaSnapshot {
            queried_at: now,
            groups: vec![
                AgyUsageQuotaGroup {
                    name: "StaleGroup".to_string(),
                    description: None,
                    buckets: vec![AgyUsageQuotaBucket {
                        id: "stale-5h".to_string(),
                        name: "Five Hour Limit Remaining".to_string(),
                        window: "5h".to_string(),
                        remaining_fraction: 1.0,
                        remaining_percent: 100,
                        reset_time: Some("2026-12-13T23:55:00Z".to_string()),
                    }],
                },
                AgyUsageQuotaGroup {
                    name: "UpcomingGroup".to_string(),
                    description: None,
                    buckets: vec![AgyUsageQuotaBucket {
                        id: "upcoming-5h".to_string(),
                        name: "Five Hour Limit Remaining".to_string(),
                        window: "5h".to_string(),
                        remaining_fraction: 0.7,
                        remaining_percent: 70,
                        reset_time: Some("2026-12-14T02:15:00Z".to_string()),
                    }],
                },
            ],
        };
        assert_eq!(
            earliest_agy_five_hour_reset_ms(&mixed_stale),
            parse_agy_timestamp_ms("2026-12-14T02:15:00Z")
        );

        let weekly_only = AgyUsageQuotaSnapshot {
            queried_at: now,
            groups: vec![AgyUsageQuotaGroup {
                name: "Gemini".to_string(),
                description: None,
                buckets: vec![AgyUsageQuotaBucket {
                    id: "weekly".to_string(),
                    name: "Weekly".to_string(),
                    window: "weekly".to_string(),
                    remaining_fraction: 0.5,
                    remaining_percent: 50,
                    reset_time: Some("2026-12-20T00:00:00Z".to_string()),
                }],
            }],
        };
        assert_eq!(earliest_agy_five_hour_reset_ms(&weekly_only), None);
    }

    #[test]
    fn normalize_tool_call_info_strips_inline_image_base64_before_truncation() {
        let oversized_b64 = "C".repeat(TOOL_TEXT_LIMIT + 4_000);
        let mut info = ToolCallInfo {
            tool_call_id: "call-img-1".to_string(),
            title: Some(format!("capture data:image/png;base64,{oversized_b64}")),
            kind: Some("tool".to_string()),
            status: Some("completed".to_string()),
            content: vec![
                json!({"type": "image", "mimeType": "image/webp", "data": oversized_b64}),
                json!({"type": "text", "text": "/api/attachments/keep.png"}),
            ],
            locations: Vec::new(),
            raw_input: Some(json!({
                "note": format!("input data:image/jpeg;base64,{oversized_b64}")
            })),
            raw_output: Some(json!({
                "combinedOutput": format!("prefix data:image/png;base64,{oversized_b64} suffix"),
                "nested": [format!("data:image/gif;base64,{oversized_b64}")]
            })),
            extra: Map::new(),
        };

        normalize_tool_call_info(&mut info);

        let expected_bytes = (TOOL_TEXT_LIMIT + 4_000) * 3 / 4;
        assert_eq!(
            info.title.as_deref(),
            Some(
                format!("capture [omitted data:image/png base64, ~{expected_bytes} bytes]")
                    .as_str()
            )
        );
        assert_eq!(
            info.raw_output.as_ref().unwrap()["combinedOutput"],
            json!(format!(
                "prefix [omitted data:image/png base64, ~{expected_bytes} bytes] suffix"
            ))
        );
        assert_eq!(
            info.raw_output.as_ref().unwrap()["nested"][0],
            json!(format!(
                "[omitted data:image/gif base64, ~{expected_bytes} bytes]"
            ))
        );
        assert_eq!(
            info.extra["normalized"]["aggregatedOutput"],
            json!(format!(
                "prefix [omitted data:image/png base64, ~{expected_bytes} bytes] suffix"
            ))
        );
        assert_eq!(
            info.content[0]["data"],
            json!(format!(
                "[omitted data:image/webp base64, ~{expected_bytes} bytes]"
            ))
        );
        assert_eq!(info.content[1]["text"], json!("/api/attachments/keep.png"));
    }

    fn sample_agy_ready(model_id: &str, email: Option<&str>) -> AgyProbeResult {
        AgyProbeResult {
            status: AgyProbeStatus::Ready,
            binary_path: Some("/usr/bin/agy".to_string()),
            version: Some("1.5.24".to_string()),
            account_email: email.map(str::to_string),
            tier: Some("Pro".to_string()),
            verification: None,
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

    fn sample_agy_status(status: AgyProbeStatus, message: &str) -> AgyProbeResult {
        AgyProbeResult {
            status,
            binary_path: (status != AgyProbeStatus::BinaryNotFound)
                .then(|| "/usr/bin/agy".to_string()),
            version: Some("1.5.24".to_string()),
            account_email: None,
            tier: None,
            verification: (status == AgyProbeStatus::VerificationRequired).then(|| {
                AgyVerificationChallenge {
                    url: "https://accounts.google.com/v3/signin/continue?plt=test".to_string(),
                    link_text: Some("Verify your account".to_string()),
                    message: Some(message.to_string()),
                    learn_more_url: None,
                    detected_at: None,
                }
            }),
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
    async fn agy_probe_cache_retains_ready_across_transient_error_expires_and_invalidates() {
        let cache = AgyProbeCache::with_policy(Duration::from_secs(300), Duration::from_secs(30));
        let ttl = Duration::from_secs(300);
        let t0 = Instant::now();

        // 1. Cold-start transient Error is NOT pinned for full positive TTL.
        let mut calls = 0usize;
        let first = cache
            .get_or_probe_at("default", ttl, t0, None, || {
                calls += 1;
                sample_agy_status(AgyProbeStatus::Error, "transient startup timeout")
            })
            .await;
        assert_eq!(first.status, AgyProbeStatus::Error);
        assert_eq!(calls, 1);

        let recovered = cache
            .get_or_probe_at("default", ttl, t0 + Duration::from_secs(31), None, || {
                calls += 1;
                sample_agy_ready("gemini-3-pro", Some("alice@example.com"))
            })
            .await;
        assert_eq!(recovered.status, AgyProbeStatus::Ready);
        assert_eq!(recovered.models[0].value, "gemini-3-pro");
        assert_eq!(calls, 2);

        // 2. Transient Error after TTL expiry retains Ready snapshot within stale_ttl.
        let t_fail1 = t0 + Duration::from_secs(332);
        let retained = cache
            .get_or_probe_at("default", ttl, t_fail1, Some("alice@example.com"), || {
                calls += 1;
                sample_agy_status(AgyProbeStatus::Error, "rpc closed")
            })
            .await;
        assert_eq!(retained.status, AgyProbeStatus::Ready);
        assert_eq!(retained.models[0].value, "gemini-3-pro");
        assert_eq!(calls, 3);

        // Repeated transient error after backoff retains Ready without extending stale window.
        let t_fail2 = t_fail1 + Duration::from_secs(35);
        let retained2 = cache
            .get_or_probe_at("default", ttl, t_fail2, Some("alice@example.com"), || {
                calls += 1;
                sample_agy_status(AgyProbeStatus::Error, "rpc closed again")
            })
            .await;
        assert_eq!(retained2.status, AgyProbeStatus::Ready);
        assert_eq!(calls, 4);

        // 3. Past stale_ttl from t_fail1 -> expired and cleared.
        let t_expired = t_fail1 + Duration::from_secs(301);
        assert!(cache.cached_at("default", t_expired).await.is_none());
        let expired = cache
            .get_or_probe_at("default", ttl, t_expired, Some("alice@example.com"), || {
                calls += 1;
                sample_agy_status(AgyProbeStatus::Error, "still down")
            })
            .await;
        assert_eq!(expired.status, AgyProbeStatus::Error);
        assert!(expired.models.is_empty());

        // 4. VerificationRequired, AuthenticationRequired, BinaryNotFound, and invalidate()
        //    immediately clear a retained Ready snapshot.
        let t_ready2 = t_expired + Duration::from_secs(40);
        let _ = cache
            .get_or_probe_at("default", ttl, t_ready2, Some("alice@example.com"), || {
                sample_agy_ready("gemini-3-pro", Some("alice@example.com"))
            })
            .await;
        let verify = cache
            .get_or_probe_at(
                "default",
                ttl,
                t_ready2 + Duration::from_secs(301),
                Some("alice@example.com"),
                || sample_agy_status(AgyProbeStatus::VerificationRequired, "verify account"),
            )
            .await;
        assert_eq!(verify.status, AgyProbeStatus::VerificationRequired);
        assert!(verify.models.is_empty());

        let t_ready3 = t_ready2 + Duration::from_secs(605);
        let _ = cache
            .get_or_probe_at("default", ttl, t_ready3, Some("alice@example.com"), || {
                sample_agy_ready("gemini-3-pro", Some("alice@example.com"))
            })
            .await;
        cache.invalidate("default").await;
        assert!(cache.cached_at("default", t_ready3).await.is_none());
        let after_inv = cache
            .get_or_probe_at("default", ttl, t_ready3, Some("alice@example.com"), || {
                sample_agy_status(AgyProbeStatus::Error, "transient after invalidate")
            })
            .await;
        assert_eq!(after_inv.status, AgyProbeStatus::Error);
        assert!(after_inv.models.is_empty());
    }

    #[tokio::test]
    async fn probe_agy_runtime_sends_best_effort_session_close_when_supported() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).expect("ws");
        let gemini_dir = dir.path().join("gemini");
        let acp_dir = gemini_dir.join("antigravity-cli");
        std::fs::create_dir_all(&acp_dir).expect("acp dir");
        let log_path = dir.path().join("agy-probe-log.jsonl");

        let script_path = dir.path().join("mock-agy-close-probe.py");
        let script = r#"#!/usr/bin/env python3
import json, os, sqlite3, sys

log_path = os.environ["MOCK_AGY_PROBE_LOG"]
advertise_close = os.environ.get("ADVERTISE_CLOSE", "0") == "1"
summary_db = os.environ.get("MOCK_AGY_SUMMARY_DB", "")

def record(obj):
    with open(log_path, "a") as fh:
        fh.write(json.dumps(obj) + "\n")

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}
    record({"method": method, "params": params})

    if method == "initialize":
        session_caps = {"close": {}} if advertise_close else {}
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "agy", "version": "1.5.24"},
                "agentCapabilities": {
                    "loadSession": False,
                    "sessionCapabilities": session_caps
                },
                "authMethods": []
            }
        })
    elif method == "session/new":
        sid = "agy-probe-throwaway-1"
        if summary_db:
            conn = sqlite3.connect(summary_db)
            conn.execute("""
                CREATE TABLE IF NOT EXISTS conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT NOT NULL DEFAULT '',
                    preview TEXT NOT NULL DEFAULT '',
                    status TEXT NOT NULL DEFAULT '',
                    agent_name TEXT NOT NULL DEFAULT '',
                    parent_conversation_id TEXT NOT NULL DEFAULT '',
                    workspace_uris TEXT NOT NULL DEFAULT '',
                    not_fully_idle INTEGER NOT NULL DEFAULT 0,
                    killed INTEGER NOT NULL DEFAULT 0,
                    step_count INTEGER NOT NULL DEFAULT 0,
                    last_modified_time TEXT NOT NULL DEFAULT ''
                )
            """)
            cwd = params.get("cwd", "")
            conn.execute(
                "INSERT OR REPLACE INTO conversation_summaries VALUES (?, 'New conversation', '', 'CASCADE_RUN_STATUS_IDLE', '', '', ?, 0, 0, 0, '2026-12-25 10:00:00+00:00')",
                (sid, json.dumps([f"file://{cwd}"]))
            )
            conn.commit()
            conn.close()
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "sessionId": sid,
                "configOptions": [{
                    "id": "model",
                    "name": "Model",
                    "category": "model",
                    "type": "select",
                    "currentValue": "gemini-3-pro",
                    "options": [{"value": "gemini-3-pro", "name": "Gemini 3 Pro"}]
                }]
            }
        })
    elif method == "session/close":
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif req_id is not None:
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
"#;
        std::fs::write(&script_path, script).expect("write script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&script_path).expect("meta").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script_path, perms).expect("chmod");
        }

        let summary_db = acp_dir.join("conversation_summaries.db");

        // 1. Agent advertises `sessionCapabilities.close` -> probe invokes `session/close`.
        let cfg_with_close = AgyDriverConfig::default()
            .with_binary(script_path.to_string_lossy().as_ref())
            .with_host_gemini_dir(&gemini_dir)
            .with_env("MOCK_AGY_PROBE_LOG", log_path.to_string_lossy().as_ref())
            .with_env("MOCK_AGY_SUMMARY_DB", summary_db.to_string_lossy().as_ref())
            .with_env("ADVERTISE_CLOSE", "1");
        let res_close = probe_agy_runtime(&cfg_with_close, &workspace).await;
        assert_eq!(res_close.status, AgyProbeStatus::Ready);
        let logged: Vec<Value> = std::fs::read_to_string(&log_path)
            .expect("read log")
            .lines()
            .map(|l| serde_json::from_str(l).expect("json"))
            .collect();
        assert!(
            logged.iter().any(|entry| {
                entry["method"] == "session/close"
                    && entry["params"]["sessionId"] == "agy-probe-throwaway-1"
            }),
            "probe_agy_runtime must invoke session/close when capability is advertised: {logged:?}"
        );
        let listed = crate::agy_transcript::list_agy_resumable_conversations(&acp_dir, 50)
            .expect("list agy resumable");
        assert!(
            listed.is_empty(),
            "0-step throwaway probe row must never appear as resumable: {listed:?}"
        );

        // 2. Agent omits `sessionCapabilities.close` -> probe skips `session/close`.
        let _ = std::fs::remove_file(&log_path);
        let cfg_without_close = AgyDriverConfig::default()
            .with_binary(script_path.to_string_lossy().as_ref())
            .with_host_gemini_dir(&gemini_dir)
            .with_env("MOCK_AGY_PROBE_LOG", log_path.to_string_lossy().as_ref())
            .with_env("MOCK_AGY_SUMMARY_DB", summary_db.to_string_lossy().as_ref())
            .with_env("ADVERTISE_CLOSE", "0");
        let res_no_close = probe_agy_runtime(&cfg_without_close, &workspace).await;
        assert_eq!(res_no_close.status, AgyProbeStatus::Ready);
        let logged_no_close: Vec<Value> = std::fs::read_to_string(&log_path)
            .expect("read log")
            .lines()
            .map(|l| serde_json::from_str(l).expect("json"))
            .collect();
        assert!(
            !logged_no_close
                .iter()
                .any(|entry| entry["method"] == "session/close"),
            "probe_agy_runtime must skip session/close when unsupported: {logged_no_close:?}"
        );
    }

    #[test]
    fn agy_map_rpc_error_keeps_context_overflow_separate_from_auth_required() {
        let driver = AgyDriver::new(AgyDriverConfig::default());

        let overflow = driver.map_rpc_error(
            "session/prompt",
            -32000,
            "This model's maximum context length is 128000 tokens.",
            Some(json!({ "status": 400, "error": { "code": "context_length_exceeded" } })),
        );
        assert!(overflow.is_context_overflow());
        assert!(!overflow.is_auth_required());

        let auth = driver.map_rpc_error(
            "session/prompt",
            -32000,
            "Authentication required",
            Some(json!({ "authMethods": [{ "id": "google" }] })),
        );
        assert!(auth.is_auth_required());
        assert!(!auth.is_context_overflow());

        // -32000 auth errors quoting stream reading EOF (including JSON-encoded 401 payloads)
        // must remain AuthenticationRequired.
        for auth_quoting_eof in [
            "401 Unauthorized: stream reading error: unexpected EOF",
            "unauthorized: stream reading error: unexpected EOF",
            "authentication failed: stream reading error: unexpected EOF",
            r#"{"status":401,"message":"stream reading error: unexpected EOF"}"#,
        ] {
            let err = driver.map_rpc_error("session/prompt", -32000, auth_quoting_eof, None);
            assert!(
                err.is_auth_required(),
                "expected AuthenticationRequired for {auth_quoting_eof:?}, got {err:?}"
            );
            assert!(!err.is_stream_reading_eof());
            assert!(!err.is_retryable());
        }

        // -32000 nested Rpc.data stream reading EOF must NOT be misclassified as AuthenticationRequired.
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

    #[test]
    fn agy_conversation_db_stream_eof_detection_handles_streaks_checkpoints_and_guards() {
        let temp = tempfile::tempdir().expect("temp dir");
        let conv_dir = temp
            .path()
            .join(AGY_HOST_CLI_DIR_NAME)
            .join("conversations");
        fs::create_dir_all(&conv_dir).expect("mkdir conversations");
        let cfg = AgyDriverConfig::default().with_host_gemini_dir(temp.path());
        let driver = AgyDriver::new(cfg.clone());

        let write_steps = |session_id: &str, steps: &[(i64, i64, i64, &[u8])]| {
            let db_path = conv_dir.join(format!("{session_id}.db"));
            let conn = rusqlite::Connection::open(&db_path).expect("open db");
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS steps (
                    idx INTEGER PRIMARY KEY,
                    step_type INTEGER NOT NULL DEFAULT 0,
                    status INTEGER NOT NULL DEFAULT 0,
                    step_payload BLOB
                );",
            )
            .expect("create steps");
            for (idx, step_type, status, payload) in steps {
                conn.execute(
                    "INSERT INTO steps (idx, step_type, status, step_payload) VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![idx, step_type, status, payload],
                )
                .expect("insert step");
            }
        };

        let eof_payload: &[u8] =
            b"There was a network issue connecting to the server, please try again.\x12>agent executor error: generating and executing: unexpected EOF2";
        let stream_eof_payload: &[u8] = b"Astream reading error: http2: unexpected EOF2";
        let http_eof_payload: &[u8] = b"HTTP 502 Bad Gateway: stream reading error: unexpected EOF";

        // 1. First pre-answer drop on an established session -> has_prior_done=true, repeated=false.
        write_steps(
            "sess-first-drop",
            &[
                (0, AGY_STEP_USER_INPUT, AGY_STEP_STATUS_DONE, b"q1"),
                (1, AGY_STEP_PLANNER_RESPONSE, AGY_STEP_STATUS_DONE, b"a1"),
            ],
        );
        let b1 = driver.snapshot_turn_baseline("sess-first-drop");
        assert_eq!(b1, Some(1));
        write_steps(
            "sess-first-drop",
            &[
                (10, AGY_STEP_USER_INPUT, AGY_STEP_STATUS_DONE, b"q2"),
                (11, AGY_STEP_PLANNER_RESPONSE, 7, b"aborted"),
                (
                    12,
                    AGY_STEP_ERROR_MESSAGE,
                    AGY_STEP_STATUS_DONE,
                    eof_payload,
                ),
            ],
        );
        let err1 = driver
            .detect_turn_error_for_session(
                "sess-first-drop",
                None,
                None,
                b1,
                &PromptTurnObservation {
                    response_text: "There was a network issue connecting to the server, please try again.",
                    thought_text: "",
                    had_side_effects: false,
                },
            )
            .expect("first drop detected");
        assert!(err1.is_stream_reading_eof());
        let meta1 = err1.stream_eof_metadata().expect("meta1");
        assert!(meta1.pre_answer);
        assert_eq!(meta1.has_prior_done, Some(true));
        assert!(!meta1.repeated_stream_eof);
        assert!(!meta1.had_checkpoint_since_prev);
        assert!(
            err1.to_string()
                .contains("agent executor error: generating and executing: unexpected EOF"),
            "unexpected sanitized message: {err1}"
        );

        // Substantive response text (even when followed by the network banner), thought deltas,
        // or tool/subagent/permission activity must NOT be swallowed as pre-answer EOF.
        for non_pre_answer in [
            PromptTurnObservation {
                response_text: "Here is the detailed analysis you asked for.",
                thought_text: "",
                had_side_effects: false,
            },
            PromptTurnObservation {
                response_text: "Updated schema.sql.\nThere was a network issue connecting to the server, please try again.",
                thought_text: "",
                had_side_effects: false,
            },
            PromptTurnObservation {
                response_text: "",
                thought_text: "Inspecting schema changes...",
                had_side_effects: false,
            },
            PromptTurnObservation {
                response_text: "",
                thought_text: "",
                had_side_effects: true,
            },
        ] {
            assert!(
                driver
                    .detect_turn_error_for_session(
                        "sess-first-drop",
                        None,
                        None,
                        b1,
                        &non_pre_answer,
                    )
                    .is_none(),
                "must not classify non-pre-answer observation as pre-answer EOF: {non_pre_answer:?}"
            );
        }

        // 2. Second consecutive pre-answer drop on same established session -> repeated=true!
        let b2 = driver.snapshot_turn_baseline("sess-first-drop");
        assert_eq!(b2, Some(12));
        write_steps(
            "sess-first-drop",
            &[
                (20, AGY_STEP_USER_INPUT, AGY_STEP_STATUS_DONE, b"q3"),
                (21, AGY_STEP_PLANNER_RESPONSE, 7, b"aborted"),
                (
                    22,
                    AGY_STEP_ERROR_MESSAGE,
                    AGY_STEP_STATUS_DONE,
                    stream_eof_payload,
                ),
            ],
        );
        let err2 = driver
            .detect_turn_error_for_session(
                "sess-first-drop",
                None,
                None,
                b2,
                &PromptTurnObservation::default(),
            )
            .expect("second drop detected");
        let meta2 = err2.stream_eof_metadata().expect("meta2");
        assert!(meta2.pre_answer);
        assert_eq!(meta2.has_prior_done, Some(true));
        assert!(meta2.repeated_stream_eof);
        assert!(!meta2.had_checkpoint_since_prev);
        assert!(
            err2.to_string()
                .contains("stream reading error: http2: unexpected EOF"),
            "unexpected sanitized message: {err2}"
        );

        // Enriching an RPC EOF error attaches DB metadata ONLY when no substantive output/activity occurred.
        let rpc_eof = AcpError::rpc(
            "session/prompt",
            -32603,
            "stream reading error: http2: unexpected EOF",
            None,
        );
        let enriched = driver.enrich_prompt_error(
            "sess-first-drop",
            rpc_eof.clone(),
            None,
            None,
            b2,
            &PromptTurnObservation::default(),
        );
        assert_eq!(
            enriched
                .stream_eof_metadata()
                .map(|m| (m.pre_answer, m.repeated_stream_eof)),
            Some((true, true))
        );
        let mid_turn_enriched = driver.enrich_prompt_error(
            "sess-first-drop",
            rpc_eof,
            None,
            None,
            b2,
            &PromptTurnObservation {
                response_text: "Partial streamed answer before stream broke",
                thought_text: "",
                had_side_effects: false,
            },
        );
        assert_eq!(
            mid_turn_enriched
                .stream_eof_metadata()
                .map(|m| m.pre_answer),
            Some(false),
            "mid-turn streamed prose must never be tagged preAnswer=true"
        );

        // 3. Intervening CHECKPOINT resets the repeated streak, AND a subsequent drop with no new
        //    checkpoint after the compacted turn's EOF still sets repeated=true!
        write_steps(
            "sess-compacted",
            &[
                (0, AGY_STEP_USER_INPUT, AGY_STEP_STATUS_DONE, b"q1"),
                (1, AGY_STEP_PLANNER_RESPONSE, AGY_STEP_STATUS_DONE, b"a1"),
                (10, AGY_STEP_USER_INPUT, AGY_STEP_STATUS_DONE, b"q2"),
                (11, AGY_STEP_PLANNER_RESPONSE, 7, b"aborted"),
                (
                    12,
                    AGY_STEP_ERROR_MESSAGE,
                    AGY_STEP_STATUS_DONE,
                    eof_payload,
                ),
            ],
        );
        let bc = driver.snapshot_turn_baseline("sess-compacted");
        write_steps(
            "sess-compacted",
            &[
                (20, AGY_STEP_USER_INPUT, AGY_STEP_STATUS_DONE, b"q3"),
                (21, AGY_STEP_CHECKPOINT, AGY_STEP_STATUS_DONE, b"ckpt"),
                (22, AGY_STEP_PLANNER_RESPONSE, 7, b"aborted"),
                (
                    23,
                    AGY_STEP_ERROR_MESSAGE,
                    AGY_STEP_STATUS_DONE,
                    eof_payload,
                ),
            ],
        );
        let err_ckpt = driver
            .detect_turn_error_for_session(
                "sess-compacted",
                None,
                None,
                bc,
                &PromptTurnObservation::default(),
            )
            .expect("compacted drop detected");
        let meta_ckpt = err_ckpt.stream_eof_metadata().expect("meta_ckpt");
        assert!(meta_ckpt.had_checkpoint_since_prev);
        assert!(!meta_ckpt.repeated_stream_eof);

        // Follow-up drop after `[USER, CHECKPOINT(DONE), PLANNER(7), ERROR(EOF)]` with NO new
        // checkpoint must NOT be masked by the earlier pre-error checkpoint!
        let bc2 = driver.snapshot_turn_baseline("sess-compacted");
        assert_eq!(bc2, Some(23));
        write_steps(
            "sess-compacted",
            &[
                (30, AGY_STEP_USER_INPUT, AGY_STEP_STATUS_DONE, b"q4"),
                (31, AGY_STEP_PLANNER_RESPONSE, 7, b"aborted"),
                (
                    32,
                    AGY_STEP_ERROR_MESSAGE,
                    AGY_STEP_STATUS_DONE,
                    eof_payload,
                ),
            ],
        );
        let err_after_ckpt_drop = driver
            .detect_turn_error_for_session(
                "sess-compacted",
                None,
                None,
                bc2,
                &PromptTurnObservation::default(),
            )
            .expect("second post-checkpoint drop detected");
        let meta_after_ckpt = err_after_ckpt_drop
            .stream_eof_metadata()
            .expect("meta_after_ckpt");
        assert!(!meta_after_ckpt.had_checkpoint_since_prev);
        assert!(meta_after_ckpt.repeated_stream_eof);

        // 3b. A CHECKPOINT appended AFTER the previous turn's ERROR(EOF) and BEFORE the next
        //     turn's USER_INPUT must still set `had_checkpoint_since_prev = true` and reset repeat.
        write_steps(
            "sess-post-error-ckpt",
            &[
                (0, AGY_STEP_USER_INPUT, AGY_STEP_STATUS_DONE, b"q1"),
                (1, AGY_STEP_PLANNER_RESPONSE, AGY_STEP_STATUS_DONE, b"a1"),
                (10, AGY_STEP_USER_INPUT, AGY_STEP_STATUS_DONE, b"q2"),
                (11, AGY_STEP_PLANNER_RESPONSE, 7, b"aborted"),
                (
                    12,
                    AGY_STEP_ERROR_MESSAGE,
                    AGY_STEP_STATUS_DONE,
                    eof_payload,
                ),
                (
                    15,
                    AGY_STEP_CHECKPOINT,
                    AGY_STEP_STATUS_DONE,
                    b"post-eof-ckpt",
                ),
            ],
        );
        let bp = driver.snapshot_turn_baseline("sess-post-error-ckpt");
        assert_eq!(bp, Some(15));
        write_steps(
            "sess-post-error-ckpt",
            &[
                (20, AGY_STEP_USER_INPUT, AGY_STEP_STATUS_DONE, b"q3"),
                (21, AGY_STEP_PLANNER_RESPONSE, 7, b"aborted"),
                (
                    22,
                    AGY_STEP_ERROR_MESSAGE,
                    AGY_STEP_STATUS_DONE,
                    eof_payload,
                ),
            ],
        );
        let err_post_err_ckpt = driver
            .detect_turn_error_for_session(
                "sess-post-error-ckpt",
                None,
                None,
                bp,
                &PromptTurnObservation::default(),
            )
            .expect("drop after post-error checkpoint detected");
        let meta_post_err_ckpt = err_post_err_ckpt
            .stream_eof_metadata()
            .expect("meta_post_err_ckpt");
        assert!(meta_post_err_ckpt.had_checkpoint_since_prev);
        assert!(!meta_post_err_ckpt.repeated_stream_eof);

        // 4. Mid-turn drop AFTER a DONE planner response is NOT a pre-answer stream EOF.
        write_steps(
            "sess-mid-turn",
            &[
                (0, AGY_STEP_USER_INPUT, AGY_STEP_STATUS_DONE, b"q1"),
                (1, AGY_STEP_PLANNER_RESPONSE, AGY_STEP_STATUS_DONE, b"a1"),
            ],
        );
        let bm = driver.snapshot_turn_baseline("sess-mid-turn");
        write_steps(
            "sess-mid-turn",
            &[
                (10, AGY_STEP_USER_INPUT, AGY_STEP_STATUS_DONE, b"q2"),
                (
                    11,
                    AGY_STEP_PLANNER_RESPONSE,
                    AGY_STEP_STATUS_DONE,
                    b"step1",
                ),
                (12, AGY_STEP_PLANNER_RESPONSE, 7, b"aborted"),
                (
                    13,
                    AGY_STEP_ERROR_MESSAGE,
                    AGY_STEP_STATUS_DONE,
                    eof_payload,
                ),
            ],
        );
        assert!(
            driver
                .detect_turn_error_for_session(
                    "sess-mid-turn",
                    None,
                    None,
                    bm,
                    &PromptTurnObservation::default(),
                )
                .is_none()
        );

        // 5. Never-answered session dropping twice keeps has_prior_done=false, repeated=false.
        write_steps(
            "sess-never-answered",
            &[
                (0, AGY_STEP_USER_INPUT, AGY_STEP_STATUS_DONE, b"q1"),
                (1, AGY_STEP_PLANNER_RESPONSE, 7, b"aborted"),
                (2, AGY_STEP_ERROR_MESSAGE, AGY_STEP_STATUS_DONE, eof_payload),
            ],
        );
        let bn = driver.snapshot_turn_baseline("sess-never-answered");
        write_steps(
            "sess-never-answered",
            &[
                (10, AGY_STEP_USER_INPUT, AGY_STEP_STATUS_DONE, b"q2"),
                (11, AGY_STEP_PLANNER_RESPONSE, 7, b"aborted"),
                (
                    12,
                    AGY_STEP_ERROR_MESSAGE,
                    AGY_STEP_STATUS_DONE,
                    eof_payload,
                ),
            ],
        );
        let err_never = driver
            .detect_turn_error_for_session(
                "sess-never-answered",
                None,
                None,
                bn,
                &PromptTurnObservation::default(),
            )
            .expect("never-answered drop detected");
        let meta_never = err_never.stream_eof_metadata().expect("meta_never");
        assert_eq!(meta_never.has_prior_done, Some(false));
        assert!(!meta_never.repeated_stream_eof);

        // 6. HTTP 502 error quoting EOF and missing DB / path-traversal session IDs return None.
        write_steps(
            "sess-http-eof",
            &[
                (0, AGY_STEP_USER_INPUT, AGY_STEP_STATUS_DONE, b"q1"),
                (
                    1,
                    AGY_STEP_ERROR_MESSAGE,
                    AGY_STEP_STATUS_DONE,
                    http_eof_payload,
                ),
            ],
        );
        assert!(
            driver
                .detect_turn_error_for_session(
                    "sess-http-eof",
                    None,
                    None,
                    Some(-1),
                    &PromptTurnObservation::default(),
                )
                .is_none()
        );
        assert!(driver.snapshot_turn_baseline("missing-db-id").is_none());
        assert!(driver.snapshot_turn_baseline("../escape").is_none());
    }
}
