use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use ads_contract::time::now_unix_millis;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use url::Url;

use crate::bridge::AutoDenyPermissionHandler;
use crate::driver::{AcpDriver, AcpLaunchContext, AcpLaunchSpec, AcpSessionContext};
use crate::error::{AcpError, AcpResult};
use crate::protocol::{
    AuthMethod, ClientCapabilities, ConfigOption, ConfigOptionValue, ConfigOptionsState,
    FileSystemCapabilities, InitializeResponse, PlanEntry, SessionMode, SessionModeState,
    SessionUpdate, TOOL_EXTRA_DETAIL, TOOL_EXTRA_SCHEDULE_CANCELLED,
    TOOL_EXTRA_SCHEDULE_WAIT_SECONDS, TOOL_EXTRA_SUPPRESS_PRIMARY_COMMAND_CARD, ToolCallInfo,
    is_success_tool_call_status, is_terminal_tool_call_status, strip_reserved_ads_tool_extras,
};
use crate::session::{AcpSession, AcpSessionConfig, DesiredConfigAlignment};

pub const AGY_DRIVER_ID: &str = "agy";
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
    "When waiting for subagents or async commands within a turn, avoid tight manage_task polling loops."
);
pub const DEFAULT_AGY_PROBE_TTL: Duration = Duration::from_secs(300);
pub const AGENT_PROBE_TIMEOUT_ENV: &str = "ADS_AGENT_PROBE_TIMEOUT_MS";
pub const ACP_PROBE_TIMEOUT_ENV: &str = "ADS_ACP_PROBE_TIMEOUT_MS";
pub const DEFAULT_ACP_PROBE_TIMEOUT: Duration = Duration::from_secs(60);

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
const TOOL_TEXT_LIMIT: usize = 8_000;
const TOOL_TEXT_TRUNCATED: &str = "[Earlier output truncated]\n\n";
const COMMAND_LINE_TRUNCATED: &str = "\n\n[Command truncated]";
const KNOWN_THOUGHT_LEVELS: [&str; 5] = ["minimal", "low", "medium", "high", "xhigh"];

/// Environment variables stripped before launching an isolated `agy` profile so ambient
/// credentials, project configuration, or inherited Electron Crashpad pipes cannot interfere.
/// Note: any `GOOGLE_*` variable is also stripped before selectively injecting `GOOGLE_API_KEY`.
const REMOVED_ISOLATED_ENV_KEYS: &[&str] = &[
    "GEMINI_API_KEY",
    "GCLOUD_PROJECT",
    "CLOUDSDK_CORE_PROJECT",
    "AGY_ACP_CCPA_PROJECT",
    "AGY_ACP_ENABLE_OAUTH",
    "GEMINI_HOME",
    "AGY_ACP_FORCE_FILE_STORAGE",
    "AGY_CLI_DISABLE_AUTO_UPDATE",
    "BROWSER",
    "PYTHONUNBUFFERED",
    "ELECTRON_RUN_AS_NODE",
    "CHROME_CRASHPAD_PIPE_NAME",
];

const USER_SKILL_RELATIVE_DIRS: [&[&str]; 2] =
    [&["config", "skills"], &["antigravity-cli", "skills"]];
const USER_CONFIG_RELATIVE_FILES: [&[&str]; 3] =
    [&["AGENTS.md"], &["GEMINI.md"], &["config", "skills.json"]];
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
const MAX_OAUTH_CREDENTIAL_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum AgyAuthMethod {
    #[default]
    #[serde(rename = "oauth-personal")]
    OAuthPersonal,
    #[serde(rename = "oauth-business")]
    OAuthBusiness,
    #[serde(rename = "gemini-api-key")]
    GeminiApiKey,
    #[serde(rename = "agent-platform")]
    AgentPlatform,
}

impl AgyAuthMethod {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::OAuthPersonal => "oauth-personal",
            Self::OAuthBusiness => "oauth-business",
            Self::GeminiApiKey => "gemini-api-key",
            Self::AgentPlatform => "agent-platform",
        }
    }

    pub fn from_wire_str(raw: &str) -> Option<Self> {
        match raw.trim() {
            "oauth-personal" => Some(Self::OAuthPersonal),
            "oauth-business" => Some(Self::OAuthBusiness),
            "gemini-api-key" => Some(Self::GeminiApiKey),
            "agent-platform" => Some(Self::AgentPlatform),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::OAuthPersonal => "Google account",
            Self::OAuthBusiness => "Gemini Enterprise",
            Self::GeminiApiKey => "Gemini API key",
            Self::AgentPlatform => "Agent Platform",
        }
    }

    pub fn uses_browser(self) -> bool {
        matches!(self, Self::OAuthPersonal | Self::OAuthBusiness)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgyAuthConfig {
    #[serde(default)]
    pub method: AgyAuthMethod,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gcp_project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gcp_location: Option<String>,
}

impl AgyAuthConfig {
    pub fn validate(&self) -> Result<(), String> {
        let has_api_key = self
            .api_key
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty());
        let has_gcp = self
            .gcp_project
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
            && self
                .gcp_location
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty());
        match self.method {
            AgyAuthMethod::OAuthPersonal => Ok(()),
            AgyAuthMethod::OAuthBusiness => {
                if has_gcp {
                    Ok(())
                } else {
                    Err("Gemini Enterprise requires both gcp_project and gcp_location.".to_string())
                }
            }
            AgyAuthMethod::GeminiApiKey => {
                if has_api_key {
                    Ok(())
                } else {
                    Err("Gemini API key auth requires a non-empty api_key.".to_string())
                }
            }
            AgyAuthMethod::AgentPlatform => {
                if has_api_key || has_gcp {
                    Ok(())
                } else {
                    Err(
                        "Agent Platform requires an api_key or both gcp_project and gcp_location."
                            .to_string(),
                    )
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyIsolatedProfile {
    pub profile_dir: PathBuf,
    pub runtime_temp_dir: Option<PathBuf>,
    pub user_home: Option<PathBuf>,
    pub auth: AgyAuthConfig,
    pub link_user_skills: bool,
}

impl AgyIsolatedProfile {
    pub fn new(profile_dir: impl Into<PathBuf>) -> Self {
        Self {
            profile_dir: profile_dir.into(),
            runtime_temp_dir: None,
            user_home: None,
            auth: AgyAuthConfig::default(),
            link_user_skills: true,
        }
    }

    pub fn with_auth(mut self, auth: AgyAuthConfig) -> Self {
        self.auth = auth;
        self
    }

    pub fn with_temp_dir(mut self, temp_dir: impl Into<PathBuf>) -> Self {
        self.runtime_temp_dir = Some(temp_dir.into());
        self
    }

    pub fn with_user_home(mut self, user_home: impl Into<PathBuf>) -> Self {
        self.user_home = Some(user_home.into());
        self
    }

    pub fn with_link_user_skills(mut self, link: bool) -> Self {
        self.link_user_skills = link;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AgyProfileMode {
    /// Inherit the host user's default `~/.gemini` configuration and CLI authentication.
    #[default]
    HostDefault,
    /// Isolate credentials, settings, and temp storage inside a private `GEMINI_HOME` profile.
    Isolated(AgyIsolatedProfile),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyDriverConfig {
    pub id: String,
    pub binary: String,
    pub profile: AgyProfileMode,
    pub system_prompt_append: Option<String>,
    pub disable_telemetry: bool,
    pub process_per_session: bool,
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
            profile: AgyProfileMode::HostDefault,
            system_prompt_append: None,
            disable_telemetry: true,
            process_per_session: false,
            client_file_reads: false,
            extra_args: Vec::new(),
            extra_env: HashMap::new(),
            probe_timeout: resolve_acp_probe_timeout(),
        }
    }
}

impl AgyDriverConfig {
    pub fn isolated(profile: AgyIsolatedProfile) -> Self {
        Self {
            profile: AgyProfileMode::Isolated(profile),
            ..Self::default()
        }
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = id.into();
        self
    }

    pub fn with_binary(mut self, binary: impl Into<String>) -> Self {
        self.binary = binary.into();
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

    pub fn with_disable_telemetry(mut self, enabled: bool) -> Self {
        self.disable_telemetry = enabled;
        self
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_env.insert(key.into(), value.into());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedAgyProfile {
    pub gemini_home: PathBuf,
    pub acp_dir: PathBuf,
    pub token_path: PathBuf,
    pub settings_path: PathBuf,
    pub temp_dir: PathBuf,
    pub ca_bundle_path: Option<PathBuf>,
}

/// Resolves a deterministic, case-safe isolated profile directory under `<state_dir>/providers/agy`.
pub fn resolve_agy_profile_dir(state_dir: &Path, profile_id: &str) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(profile_id.as_bytes());
    let digest = hasher.finalize();
    let hex_digest = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    state_dir.join("providers").join("agy").join(hex_digest)
}

/// Creates and initializes an isolated `GEMINI_HOME` profile directory (`0700`), writes
/// credential-free `settings.json`, discovers Linux CA bundles if unset, and symlinks user skills/rules.
pub fn prepare_agy_isolated_profile(
    profile: &AgyIsolatedProfile,
    base_env: &HashMap<String, String>,
) -> AcpResult<PreparedAgyProfile> {
    profile.auth.validate().map_err(|message| {
        AcpError::InvalidState(format!("invalid agy auth configuration: {message}"))
    })?;

    let gemini_home = absolutize_path(&profile.profile_dir)?;
    let acp_dir = gemini_home.join(AGY_APP_DATA_DIR_NAME);
    let temp_dir = profile
        .runtime_temp_dir
        .clone()
        .unwrap_or_else(|| acp_dir.join("tmp"));
    let settings_path = acp_dir.join("settings.json");
    let token_path = acp_dir.join("acp_token.json");

    for dir in [&gemini_home, &acp_dir, &temp_dir] {
        ensure_private_dir(dir)?;
    }

    let settings_json = render_profile_settings_json(&profile.auth);
    write_private_file_atomically(&settings_path, settings_json.as_bytes())?;

    if profile.link_user_skills
        && let Some(user_home) = resolve_user_home(profile.user_home.as_deref(), base_env)
    {
        link_user_gemini_config(&gemini_home, &user_home);
    }

    let ca_bundle_path = discover_linux_ca_bundle(base_env);
    Ok(PreparedAgyProfile {
        gemini_home,
        acp_dir,
        token_path,
        settings_path,
        temp_dir,
        ca_bundle_path,
    })
}

/// Removes cached credential/token files inside an isolated profile directory without
/// removing global skill symlinks or workspace history.
pub fn logout_agy_profile(profile_dir: &Path) -> AcpResult<()> {
    let acp_dir = profile_dir.join(AGY_APP_DATA_DIR_NAME);
    if !acp_dir.exists() {
        return Ok(());
    }
    for file_name in PROFILE_TOKEN_FILES {
        let candidate = acp_dir.join(file_name);
        if candidate.exists() {
            fs::remove_file(&candidate).map_err(|error| {
                AcpError::Transport(format!(
                    "failed to remove agy credential file {}: {error}",
                    candidate.display()
                ))
            })?;
        }
    }
    Ok(())
}

/// Resolves the host user's `.gemini` root directory (`~/.gemini` unless explicitly overridden).
/// Deliberately ignores `GEMINI_HOME` so isolated ACP subprocesses cannot redirect host CLI sync.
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

fn read_bounded_regular_file(path: &Path, max_bytes: u64) -> AcpResult<Option<Vec<u8>>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(AcpError::Transport(format!(
                "failed to stat agy credential file {}: {error}",
                path.display()
            )));
        }
    };
    if !meta.file_type().is_file() || meta.len() == 0 {
        return Ok(None);
    }
    if meta.len() > max_bytes {
        return Err(AcpError::InvalidState(format!(
            "agy credential file {} exceeds maximum allowed size ({max_bytes} bytes)",
            path.display()
        )));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path).map_err(|error| {
        AcpError::Transport(format!(
            "failed to open agy credential file {}: {error}",
            path.display()
        ))
    })?;
    let opened_meta = file.metadata().map_err(|error| {
        AcpError::Transport(format!(
            "failed to inspect opened agy credential file {}: {error}",
            path.display()
        ))
    })?;
    if !opened_meta.file_type().is_file() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            AcpError::Transport(format!(
                "failed to read agy credential file {}: {error}",
                path.display()
            ))
        })?;
    if bytes.is_empty() {
        return Ok(None);
    }
    if (bytes.len() as u64) > max_bytes {
        return Err(AcpError::InvalidState(format!(
            "agy credential file {} exceeds maximum allowed size ({max_bytes} bytes)",
            path.display()
        )));
    }
    Ok(Some(bytes))
}

fn read_oauth_token_files_from_dir(dir: &Path) -> AcpResult<Vec<(&'static str, Vec<u8>)>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
    for file_name in PROFILE_TOKEN_FILES {
        if let Some(bytes) =
            read_bounded_regular_file(&dir.join(file_name), MAX_OAUTH_CREDENTIAL_FILE_BYTES)?
        {
            found.push((file_name, bytes));
        }
    }
    Ok(found)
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

/// Returns `true` when the host `.gemini` directory contains at least one non-empty OAuth
/// credential file under `antigravity-cli/` (or legacy `antigravity-acp/`).
pub fn has_host_agy_oauth_credentials(host_gemini_dir: &Path) -> bool {
    for sub in [AGY_HOST_CLI_DIR_NAME, AGY_APP_DATA_DIR_NAME] {
        let dir = host_gemini_dir.join(sub);
        if dir.is_dir()
            && PROFILE_TOKEN_FILES.iter().any(|name| {
                matches!(
                    read_bounded_regular_file(&dir.join(name), MAX_OAUTH_CREDENTIAL_FILE_BYTES),
                    Ok(Some(_))
                )
            })
        {
            return true;
        }
    }
    false
}

/// One-time non-destructive import of OAuth token files from host `~/.gemini/antigravity-cli/`
/// (falling back to `~/.gemini/antigravity-acp/`) into an isolated profile directory (`0600`).
/// Leaves all host files, history, and settings completely untouched.
pub fn import_host_agy_oauth_credentials(
    host_gemini_dir: &Path,
    target_profile_dir: &Path,
) -> AcpResult<bool> {
    let mut files = read_oauth_token_files_from_dir(&host_gemini_dir.join(AGY_HOST_CLI_DIR_NAME))?;
    if files.is_empty() {
        files = read_oauth_token_files_from_dir(&host_gemini_dir.join(AGY_APP_DATA_DIR_NAME))?;
    }
    if files.is_empty() {
        return Ok(false);
    }

    let target_acp_dir = target_profile_dir.join(AGY_APP_DATA_DIR_NAME);
    ensure_private_dir(target_profile_dir)?;
    ensure_private_dir(&target_acp_dir)?;
    for (file_name, bytes) in files {
        write_private_file_atomically(&target_acp_dir.join(file_name), &bytes)?;
    }
    Ok(true)
}

/// Atomically syncs OAuth token files from an isolated profile (`<profile_dir>/antigravity-acp/`)
/// into host `<host_gemini_dir>/antigravity-cli/` (`0600` temp file + rename), removing stale
/// host token files while preserving `settings.json`, `brain/`, `conversations/`, `log/`, etc.
pub fn sync_agy_profile_credentials_to_host(
    profile_dir: &Path,
    host_gemini_dir: &Path,
) -> AcpResult<()> {
    let source_acp_dir = profile_dir.join(AGY_APP_DATA_DIR_NAME);
    let source_files = read_oauth_token_files_from_dir(&source_acp_dir)?;
    let host_cli_dir = host_gemini_dir.join(AGY_HOST_CLI_DIR_NAME);

    if source_files.is_empty() {
        return clear_host_agy_oauth_credentials(host_gemini_dir);
    }

    if !host_cli_dir.exists() {
        ensure_private_dir(&host_cli_dir)?;
    }

    let mut present_names = HashSet::with_capacity(source_files.len());
    for (file_name, bytes) in source_files {
        present_names.insert(file_name);
        write_private_file_atomically(&host_cli_dir.join(file_name), &bytes)?;
    }
    for file_name in PROFILE_TOKEN_FILES {
        if !present_names.contains(file_name) {
            remove_file_if_present(&host_cli_dir.join(file_name))?;
        }
    }
    Ok(())
}

/// Removes synced OAuth token files from host `<host_gemini_dir>/antigravity-cli/` while
/// preserving `settings.json`, `brain/`, `conversations/`, `log/`, and all other host state.
pub fn clear_host_agy_oauth_credentials(host_gemini_dir: &Path) -> AcpResult<()> {
    let host_cli_dir = host_gemini_dir.join(AGY_HOST_CLI_DIR_NAME);
    if !host_cli_dir.exists() {
        return Ok(());
    }
    for file_name in PROFILE_TOKEN_FILES {
        remove_file_if_present(&host_cli_dir.join(file_name))?;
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

    let launch_env = match &config.profile {
        AgyProfileMode::HostDefault => build_host_default_env(&base_env),
        AgyProfileMode::Isolated(isolated) => {
            let prepared = prepare_agy_isolated_profile(isolated, &base_env)?;
            args.push("--gemini-dir".to_string());
            args.push(prepared.gemini_home.to_string_lossy().to_string());
            args.push("--app-data-dir".to_string());
            args.push(AGY_APP_DATA_DIR_NAME.to_string());
            build_isolated_env(&base_env, &prepared, &isolated.auth)
        }
    };

    Ok((args, launch_env))
}

fn build_host_default_env(base_env: &HashMap<String, String>) -> HashMap<String, String> {
    let mut env = HashMap::new();
    for (key, value) in base_env {
        let upper = key.to_ascii_uppercase();
        if matches!(
            upper.as_str(),
            "CHROME_CRASHPAD_PIPE_NAME" | "ELECTRON_RUN_AS_NODE" | "BROWSER"
        ) {
            continue;
        }
        env.insert(key.clone(), value.clone());
    }
    env.insert(
        "AGY_CLI_DISABLE_AUTO_UPDATE".to_string(),
        "true".to_string(),
    );
    env.insert("PYTHONUNBUFFERED".to_string(), "1".to_string());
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

fn build_isolated_env(
    base_env: &HashMap<String, String>,
    prepared: &PreparedAgyProfile,
    auth: &AgyAuthConfig,
) -> HashMap<String, String> {
    let mut env = HashMap::new();
    for (key, value) in base_env {
        let upper = key.to_ascii_uppercase();
        if upper.starts_with("GOOGLE_") || REMOVED_ISOLATED_ENV_KEYS.contains(&upper.as_str()) {
            continue;
        }
        env.insert(key.clone(), value.clone());
    }

    if let Some(api_key) = auth
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        match auth.method {
            AgyAuthMethod::GeminiApiKey => {
                env.insert("GEMINI_API_KEY".to_string(), api_key.to_string());
            }
            AgyAuthMethod::AgentPlatform => {
                env.insert("GOOGLE_API_KEY".to_string(), api_key.to_string());
            }
            AgyAuthMethod::OAuthPersonal | AgyAuthMethod::OAuthBusiness => {}
        }
    }

    if !env.contains_key("SSL_CERT_FILE")
        && !env.contains_key("SSL_CERT_DIR")
        && let Some(bundle) = prepared.ca_bundle_path.as_ref()
    {
        env.insert(
            "SSL_CERT_FILE".to_string(),
            bundle.to_string_lossy().to_string(),
        );
    }

    // `agy` 1.5 ignores AGY_ACP_FORCE_FILE_STORAGE for personal OAuth unless it detects SSH.
    if auth.method == AgyAuthMethod::OAuthPersonal {
        let ssh_connection = base_env
            .get("SSH_CONNECTION")
            .map(String::as_str)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("127.0.0.1 0 127.0.0.1 0")
            .to_string();
        env.insert("SSH_CONNECTION".to_string(), ssh_connection);
    }

    env.insert(
        "GEMINI_HOME".to_string(),
        prepared.gemini_home.to_string_lossy().to_string(),
    );
    env.insert("AGY_ACP_FORCE_FILE_STORAGE".to_string(), "1".to_string());
    env.insert(
        "AGY_CLI_DISABLE_AUTO_UPDATE".to_string(),
        "true".to_string(),
    );
    env.insert("PYTHONUNBUFFERED".to_string(), "1".to_string());
    let temp = prepared.temp_dir.to_string_lossy().to_string();
    #[cfg(windows)]
    {
        env.insert("TEMP".to_string(), temp.clone());
        env.insert("TMP".to_string(), temp);
    }
    #[cfg(not(windows))]
    {
        env.insert("TMPDIR".to_string(), temp);
    }

    env
}

fn render_profile_settings_json(auth: &AgyAuthConfig) -> String {
    let mut gcp = Map::new();
    if let Some(project) = auth
        .gcp_project
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        gcp.insert("project".to_string(), Value::String(project.to_string()));
    }
    if let Some(location) = auth
        .gcp_location
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        gcp.insert("location".to_string(), Value::String(location.to_string()));
    }
    let mut root = Map::new();
    root.insert(
        "auth".to_string(),
        json!({ "type": auth.method.as_wire_str() }),
    );
    if !gcp.is_empty() {
        root.insert("gcp".to_string(), Value::Object(gcp));
    }
    let mut encoded = serde_json::to_string_pretty(&Value::Object(root))
        .unwrap_or_else(|_| "{\"auth\":{\"type\":\"oauth-personal\"}}".to_string());
    encoded.push('\n');
    encoded
}

fn resolve_user_home(
    explicit: Option<&Path>,
    base_env: &HashMap<String, String>,
) -> Option<PathBuf> {
    if let Some(path) = explicit
        && !path.as_os_str().is_empty()
    {
        return Some(path.to_path_buf());
    }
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

fn absolutize_path(path: &Path) -> AcpResult<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|error| {
                AcpError::Transport(format!("failed to resolve profile path: {error}"))
            })
    }
}

fn ensure_private_dir(path: &Path) -> AcpResult<()> {
    fs::create_dir_all(path).map_err(|error| {
        AcpError::Transport(format!(
            "failed to create agy directory {}: {error}",
            path.display()
        ))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o700);
        fs::set_permissions(path, perms).map_err(|error| {
            AcpError::Transport(format!(
                "failed to chmod agy directory {}: {error}",
                path.display()
            ))
        })?;
    }
    Ok(())
}

fn write_private_file_atomically(path: &Path, bytes: &[u8]) -> AcpResult<()> {
    let parent = path.parent().ok_or_else(|| {
        AcpError::Transport(format!("missing parent directory for {}", path.display()))
    })?;
    let temp_path = parent.join(format!(".tmp-{}", uuid::Uuid::new_v4().simple()));

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }

    let write_res = (|| -> std::io::Result<()> {
        let mut file = options.open(&temp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        Ok(())
    })();
    if let Err(error) = write_res {
        let _ = fs::remove_file(&temp_path);
        return Err(AcpError::Transport(format!(
            "failed to write temp agy file {}: {error}",
            temp_path.display()
        )));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(error) = fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&temp_path);
            return Err(AcpError::Transport(format!(
                "failed to set permissions on {}: {error}",
                temp_path.display()
            )));
        }
    }

    fs::rename(&temp_path, path).map_err(|error| {
        let _ = fs::remove_file(&temp_path);
        AcpError::Transport(format!(
            "failed to finalize agy file {}: {error}",
            path.display()
        ))
    })
}

fn link_user_gemini_config(profile_dir: &Path, user_home: &Path) {
    let user_gemini = user_home.join(".gemini");
    for segments in USER_SKILL_RELATIVE_DIRS {
        let link = join_segments(profile_dir, segments);
        let target = join_segments(&user_gemini, segments);
        sync_symlink_target(&link, &target, true);
    }
    #[cfg(unix)]
    for segments in USER_CONFIG_RELATIVE_FILES {
        let link = join_segments(profile_dir, segments);
        let target = join_segments(&user_gemini, segments);
        sync_symlink_target(&link, &target, false);
    }
    #[cfg(not(unix))]
    for segments in USER_CONFIG_RELATIVE_FILES {
        let link = join_segments(profile_dir, segments);
        let target = join_segments(&user_gemini, segments);
        if target.exists() {
            if let Some(parent) = link.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::copy(&target, &link);
        }
    }
}

fn join_segments(base: &Path, segments: &[&str]) -> PathBuf {
    let mut path = base.to_path_buf();
    for segment in segments {
        path.push(segment);
    }
    path
}

fn sync_symlink_target(link: &Path, target: &Path, is_dir: bool) {
    if !target.exists() {
        if fs::symlink_metadata(link)
            .map(|meta| meta.file_type().is_symlink())
            .unwrap_or(false)
        {
            let _ = fs::remove_file(link);
        }
        return;
    }

    if let Ok(meta) = fs::symlink_metadata(link) {
        if meta.file_type().is_symlink() {
            if let Ok(existing) = fs::read_link(link) {
                let resolved = if existing.is_absolute() {
                    existing
                } else {
                    link.parent()
                        .unwrap_or_else(|| Path::new("."))
                        .join(existing)
                };
                if resolved == target {
                    return;
                }
            }
            let _ = fs::remove_file(link);
        } else if is_dir && meta.is_dir() {
            // `remove_dir` removes an empty harness placeholder without deleting user files.
            if fs::remove_dir(link).is_err() {
                return;
            }
        } else {
            return;
        }
    }

    if let Some(parent) = link.parent() {
        let _ = fs::create_dir_all(parent);
    }
    #[cfg(unix)]
    {
        let _ = std::os::unix::fs::symlink(target, link);
    }
    #[cfg(windows)]
    {
        if is_dir {
            let _ = std::os::windows::fs::symlink_dir(target, link);
        } else {
            let _ = std::os::windows::fs::symlink_file(target, link);
        }
    }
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
                    formatted: format_agy_internal_tool(
                        kind,
                        raw_input_obj.unwrap_or(&Map::new()),
                    ),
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
    match &config.profile {
        AgyProfileMode::Isolated(profile) => {
            if !profile.profile_dir.as_os_str().is_empty() {
                dirs.push(profile.profile_dir.join(AGY_APP_DATA_DIR_NAME));
            }
        }
        AgyProfileMode::HostDefault => {
            let mut candidates = Vec::new();
            if let Some(gemini_home) = config
                .extra_env
                .get("GEMINI_HOME")
                .cloned()
                .or_else(|| env::var("GEMINI_HOME").ok())
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
            {
                let base = PathBuf::from(gemini_home);
                candidates.push(base.join(AGY_APP_DATA_DIR_NAME));
                candidates.push(base.join("antigravity-cli"));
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
                candidates.push(base.join(AGY_APP_DATA_DIR_NAME));
                candidates.push(base.join("antigravity-cli"));
            }
            for candidate in candidates {
                if !dirs.iter().any(|existing| existing == &candidate) {
                    dirs.push(candidate);
                }
            }
        }
    }
    dirs
}

impl AcpDriver for AgyDriver {
    fn id(&self) -> &str {
        &self.config.id
    }

    fn launch_spec(&self, context: &AcpLaunchContext) -> AcpResult<AcpLaunchSpec> {
        build_agy_launch_spec(&self.config, context)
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
        if is_agy_auth_error(code, message, data.as_ref()) {
            return AcpError::authentication_required(method, code, message, data);
        }
        AcpError::rpc(method, code, message, data)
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
    if code == -32000 {
        let is_transient_upstream = data
            .and_then(ads_native::is_transient_upstream_payload)
            .unwrap_or(false)
            || ads_native::is_transient_upstream_model_error(message);
        return !is_transient_upstream;
    }
    if code == -32603 && message.trim_start().starts_with(AGY_NO_BROWSER_PREFIX) {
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
    data.and_then(|value| value.get("authMethods")).is_some()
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
        matches!(k.trim().to_ascii_lowercase().as_str(), "" | "other" | "tool")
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
        *raw_input = sanitize_json_value(raw_input.clone(), TOOL_TEXT_LIMIT, 0);
    }
    if let Some(raw_output) = info.raw_output.as_mut() {
        *raw_output = sanitize_json_value(raw_output.clone(), TOOL_TEXT_LIMIT, 0);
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

fn bound_command_text(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit.saturating_sub(COMMAND_LINE_TRUNCATED.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{COMMAND_LINE_TRUNCATED}", &text[..end])
}

fn sanitize_json_value(value: Value, text_limit: usize, depth: usize) -> Value {
    const MAX_DEPTH: usize = 8;
    const MAX_ITEMS: usize = 128;
    if depth >= MAX_DEPTH {
        return Value::String("[truncated nested value]".to_string());
    }
    match value {
        Value::String(text) => {
            Value::String(bound_tail_text(&text, text_limit, TOOL_TEXT_TRUNCATED))
        }
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .take(MAX_ITEMS)
                .map(|item| sanitize_json_value(item, text_limit, depth + 1))
                .collect(),
        ),
        Value::Object(map) => {
            let mut next = Map::new();
            for (k, v) in map.into_iter().take(MAX_ITEMS) {
                next.insert(k, sanitize_json_value(v, text_limit, depth + 1));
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

/// Reads the signed-in Google account email for an OAuth Antigravity profile from its local
/// token metadata file (`antigravity-oauth-token`, `google_accounts.json`, or `oauth_creds.json`),
/// without reading, returning, or logging any OAuth token secrets.
pub fn read_agy_profile_email(config: &AgyDriverConfig) -> Option<String> {
    let candidates: Vec<PathBuf> = match &config.profile {
        AgyProfileMode::Isolated(isolated) => {
            if !isolated.auth.method.uses_browser() {
                return None;
            }
            let acp_dir = isolated.profile_dir.join(AGY_APP_DATA_DIR_NAME);
            vec![
                acp_dir.join("antigravity-oauth-token"),
                acp_dir.join("google_accounts.json"),
                acp_dir.join("oauth_creds.json"),
            ]
        }
        AgyProfileMode::HostDefault => {
            let gemini_home = config
                .extra_env
                .get("GEMINI_HOME")
                .map(String::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    env::var("GEMINI_HOME")
                        .ok()
                        .map(|value| value.trim().to_string())
                        .filter(|value| !value.is_empty())
                        .map(PathBuf::from)
                })
                .or_else(|| {
                    resolve_user_home(None, &config.extra_env).map(|home| home.join(".gemini"))
                })?;
            vec![
                gemini_home
                    .join("antigravity-cli")
                    .join("antigravity-oauth-token"),
                gemini_home
                    .join(AGY_APP_DATA_DIR_NAME)
                    .join("antigravity-oauth-token"),
                gemini_home.join("google_accounts.json"),
                gemini_home.join("oauth_creds.json"),
            ]
        }
    };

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

    if let AgyProfileMode::Isolated(isolated) = &config.profile
        && let Err(issue) = isolated.auth.validate()
    {
        return AgyProbeResult {
            status: AgyProbeStatus::Error,
            binary_path: Some(binary_str),
            version: None,
            account_email: None,
            tier: None,
            auth_methods: Vec::new(),
            models: Vec::new(),
            thought_levels: Vec::new(),
            modes: None,
            config_options: Vec::new(),
            message: Some(issue),
            probed_at_ms,
        };
    }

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
            let is_oauth_profile = match &effective_config.profile {
                AgyProfileMode::HostDefault => true,
                AgyProfileMode::Isolated(isolated) => isolated.auth.method.uses_browser(),
            };
            let account_email = if is_oauth_profile {
                read_agy_profile_email(&effective_config)
                    .or_else(|| extract_agy_email_from_session_extra(&created.extra))
            } else {
                None
            };
            AgyProbeResult {
                status: AgyProbeStatus::Ready,
                binary_path: Some(binary_str),
                version,
                account_email,
                tier,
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
) -> AgyProbeResult {
    let status = if error.is_auth_required() {
        AgyProbeStatus::AuthenticationRequired
    } else {
        AgyProbeStatus::Error
    };
    AgyProbeResult {
        status,
        binary_path,
        version,
        account_email: None,
        tier: None,
        auth_methods,
        models: Vec::new(),
        thought_levels: Vec::new(),
        modes: None,
        config_options: Vec::new(),
        message: Some(error.to_string()),
        probed_at_ms,
    }
}

/// Thread-safe cached prober preventing redundant PyInstaller unpack storms on frequent status checks.
#[derive(Default)]
pub struct AgyProbeCache {
    entries: Mutex<HashMap<String, AgyProbeResult>>,
}

impl AgyProbeCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn cached(&self, cache_key: &str) -> Option<AgyProbeResult> {
        self.entries.lock().await.get(cache_key).cloned()
    }

    pub async fn invalidate(&self, cache_key: &str) {
        self.entries.lock().await.remove(cache_key);
    }

    pub async fn get_or_probe(
        &self,
        cache_key: &str,
        ttl: Duration,
        config: &AgyDriverConfig,
        workspace_root: &Path,
    ) -> AgyProbeResult {
        let now = now_unix_millis();
        let ttl_ms = i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX);
        if let Some(existing) = self.entries.lock().await.get(cache_key).cloned()
            && now.saturating_sub(existing.probed_at_ms) <= ttl_ms
        {
            return existing;
        }
        let fresh = probe_agy_runtime(config, workspace_root).await;
        self.entries
            .lock()
            .await
            .insert(cache_key.to_string(), fresh.clone());
        fresh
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
        }
    }
}

impl std::error::Error for AgyUsageQuotaError {}

/// Returns `None` when official `agy -p "/usage" --output-format json` can target `profile`,
/// or `Some(reason)` explaining why querying is unsupported.
pub fn agy_usage_quota_unsupported_reason(profile: &AgyProfileMode) -> Option<&'static str> {
    match profile {
        AgyProfileMode::HostDefault => None,
        AgyProfileMode::Isolated(isolated) => match isolated.auth.method {
            AgyAuthMethod::GeminiApiKey | AgyAuthMethod::AgentPlatform => {
                Some("API-key Antigravity accounts do not have 5-hour or weekly quota limits.")
            }
            AgyAuthMethod::OAuthPersonal | AgyAuthMethod::OAuthBusiness => None,
        },
    }
}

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
        if raw_detail.is_some_and(looks_like_usage_auth_error_text) {
            return Err(AgyUsageQuotaError::AuthenticationRequired(
                "Host-default Antigravity CLI is not signed in. Sign in with `agy` on the host before querying quota."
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

struct EphemeralDirGuard {
    path: PathBuf,
}

impl Drop for EphemeralDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn prepare_isolated_usage_home(
    prepared: &PreparedAgyProfile,
    profile_dir: &Path,
) -> Result<EphemeralDirGuard, AgyUsageQuotaError> {
    let ephemeral_home = prepared
        .temp_dir
        .join(format!("usage-home-{}", uuid::Uuid::new_v4().simple()));
    let ephemeral_gemini = ephemeral_home.join(".gemini");
    let ephemeral_cli = ephemeral_gemini.join(AGY_HOST_CLI_DIR_NAME);
    ensure_private_dir(&ephemeral_home)
        .and_then(|_| ensure_private_dir(&ephemeral_gemini))
        .and_then(|_| ensure_private_dir(&ephemeral_cli))
        .map_err(|error| {
            let _ = fs::remove_dir_all(&ephemeral_home);
            AgyUsageQuotaError::Failed(format!(
                "Failed to prepare isolated usage directory: {error}"
            ))
        })?;
    let guard = EphemeralDirGuard {
        path: ephemeral_home,
    };
    sync_agy_profile_credentials_to_host(profile_dir, &ephemeral_gemini).map_err(|error| {
        AgyUsageQuotaError::Failed(format!(
            "Failed to stage isolated credentials for usage query: {error}"
        ))
    })?;
    if let Ok(Some(settings_bytes)) =
        read_bounded_regular_file(&prepared.settings_path, MAX_OAUTH_CREDENTIAL_FILE_BYTES)
    {
        write_private_file_atomically(&ephemeral_cli.join("settings.json"), &settings_bytes)
            .map_err(|error| {
                AgyUsageQuotaError::Failed(format!(
                    "Failed to stage isolated settings for usage query: {error}"
                ))
            })?;
    }
    Ok(guard)
}

/// Runs the official read-only `agy -p "/usage" --output-format json` command on-demand
/// with a bounded timeout, isolated process-group cleanup, and safe environment construction.
/// For isolated OAuth profiles, stages the profile's OAuth credentials into an ephemeral
/// `0700` home directory so each account's quota can be queried without touching host `~/.gemini`.
pub async fn query_agy_usage_quota(
    config: &AgyDriverConfig,
    workspace_root: &Path,
) -> Result<AgyUsageQuotaSnapshot, AgyUsageQuotaError> {
    if let Some(reason) = agy_usage_quota_unsupported_reason(&config.profile) {
        return Err(AgyUsageQuotaError::Unsupported(reason.to_string()));
    }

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

    let is_isolated = matches!(config.profile, AgyProfileMode::Isolated(_));
    let auth_required_message = if is_isolated {
        "This Antigravity account is not signed in. Sign in to this account before querying quota."
    } else {
        "Host-default Antigravity CLI is not signed in. Sign in with `agy` on the host before querying quota."
    };

    let mut _ephemeral_home_guard: Option<EphemeralDirGuard> = None;
    let mut launch_env = match &config.profile {
        AgyProfileMode::HostDefault => build_host_default_env(&base_env),
        AgyProfileMode::Isolated(isolated) => {
            let prepared = prepare_agy_isolated_profile(isolated, &base_env).map_err(|error| {
                AgyUsageQuotaError::Failed(format!("Failed to prepare isolated profile: {error}"))
            })?;
            let guard = prepare_isolated_usage_home(&prepared, &isolated.profile_dir)?;
            let ephemeral_home_str = guard.path.to_string_lossy().to_string();
            let ephemeral_gemini_str = guard.path.join(".gemini").to_string_lossy().to_string();
            let mut env = build_isolated_env(&base_env, &prepared, &isolated.auth);
            env.insert("HOME".to_string(), ephemeral_home_str.clone());
            #[cfg(windows)]
            {
                env.insert("USERPROFILE".to_string(), ephemeral_home_str);
            }
            env.insert("GEMINI_HOME".to_string(), ephemeral_gemini_str);
            _ephemeral_home_guard = Some(guard);
            env
        }
    };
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
                return parse_agy_usage_quota_json(&stdout_text, now_unix_millis()).map_err(
                    |err| match err {
                        AgyUsageQuotaError::AuthenticationRequired(_) if is_isolated => {
                            AgyUsageQuotaError::AuthenticationRequired(
                                auth_required_message.to_string(),
                            )
                        }
                        other => other,
                    },
                );
            }

            let envelope_detail = decode_usage_envelope(&stdout_text).and_then(|envelope| {
                envelope
                    .error
                    .as_deref()
                    .or(envelope.response.as_deref())
                    .and_then(sanitize_usage_error_detail)
            });
            let combined_for_match = format!("{stderr_text}\n{stdout_text}");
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
