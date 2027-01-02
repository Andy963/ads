use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use std::time::{Duration, Instant};

use ads_acp::{
    AGY_ADS_HOST_SYSTEM_PROMPT_APPEND, AGY_OAUTH_AUTH_METHOD, AcpDriver, AcpPromptRunner,
    AcpPromptRunnerConfig, AgyDriver, AgyDriverConfig, AgyLoginHandle, AgyProbeResult,
    AgyProbeStatus, AgyUsageQuotaError, AgyUsageQuotaSnapshot, AgyVerificationChallenge,
    CODEX_ACP_BINARY_ENV, CodexDriver, CodexDriverConfig, CodexProbeResult, CodexProbeStatus,
    DEFAULT_CODEX_ACP_BINARY, QuotaUsageChecker, TurnSuccessMetrics,
    clear_host_agy_oauth_credentials, earliest_agy_five_hour_reset_ms, probe_agy_runtime,
    probe_codex_runtime, query_agy_usage_quota, read_agy_profile_email, read_codex_auth_metadata,
    resolve_acp_probe_timeout, resolve_agy_binary, resolve_agy_data_dirs,
    resolve_agy_host_gemini_dir, resolve_codex_acp_binary, start_agy_login,
    validate_agy_login_response,
};
use ads_contract::models::ModelConfig;
use ads_contract::time::now_unix_millis;
use ads_runtime::scheduler::{ScheduleExecuteFuture, ScheduleExecutor, SchedulerExecutionInput};
use ads_runtime::{
    LaneTurn, LaneTurnKey, PromptQueueFuture, PromptQueueRunOutcome, PromptQueueRunner,
    PromptRunContext,
};
use ads_state::{
    AgyQuotaSyncUpdate, CONVERSATION_SERVICE, DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
    DEFAULT_HISTORY_MAX_TEXT_LENGTH, HistoryStore, PromptExecutionMetadata, StateDb, StateError,
    StateResult, list_service_models, resolve_conversation_model,
    sync_matched_agy_account_reset_records,
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::ws::WebSocketHub;

pub const NATIVE_AGENT_ID: &str = "native";
pub const CODEX_AGENT_ID: &str = "codex";
pub const AGY_DEFAULT_AGENT_ID: &str = "agy";
pub const AGY_DEFAULT_ACCOUNT_ID: &str = "default";
pub const AGY_USAGE_QUOTA_NAMESPACE: &str = "web_agy_usage_quota";
pub const LANE_AGENT_NAMESPACE: &str = "web_lane_agent";
pub const AGY_USAGE_AUTO_REFRESH_ENABLED_ENV: &str = "ADS_AGY_USAGE_AUTO_REFRESH_ENABLED";
pub const AGY_USAGE_AUTO_REFRESH_MIN_TURN_MS_ENV: &str = "ADS_AGY_USAGE_AUTO_REFRESH_MIN_TURN_MS";
pub const AGY_USAGE_AUTO_REFRESH_MIN_TOOL_CALLS_ENV: &str =
    "ADS_AGY_USAGE_AUTO_REFRESH_MIN_TOOL_CALLS";
pub const AGY_USAGE_AUTO_REFRESH_COOLDOWN_MS_ENV: &str = "ADS_AGY_USAGE_AUTO_REFRESH_COOLDOWN_MS";
pub const AGY_USAGE_AUTO_REFRESH_FAILURE_COOLDOWN_MS_ENV: &str =
    "ADS_AGY_USAGE_AUTO_REFRESH_FAILURE_COOLDOWN_MS";
pub const RUNTIME_PROBE_STALE_TTL_MS_ENV: &str = "ADS_RUNTIME_PROBE_STALE_TTL_MS";

pub const DEFAULT_AGY_USAGE_AUTO_REFRESH_ENABLED: bool = true;
pub const DEFAULT_AGY_USAGE_AUTO_REFRESH_MIN_TURN_MS: i64 = 90_000;
pub const DEFAULT_AGY_USAGE_AUTO_REFRESH_MIN_TOOL_CALLS: usize = 6;
pub const DEFAULT_AGY_USAGE_AUTO_REFRESH_COOLDOWN_MS: i64 = 15 * 60 * 1_000;
pub const DEFAULT_AGY_USAGE_AUTO_REFRESH_FAILURE_COOLDOWN_MS: i64 = 30 * 60 * 1_000;
pub const DEFAULT_RUNTIME_PROBE_STALE_TTL: Duration = Duration::from_secs(5 * 60);

const LEGACY_AGY_ACCOUNTS_NAMESPACE: &str = "web_agy_accounts";
const LEGACY_AGY_DEFAULT_ACCOUNT_NAMESPACE: &str = "web_agy_default_account";
const LEGACY_UPSTREAM_CREDENTIALS_NAMESPACE: &str = "web_upstream_credentials";
const LEGACY_AGY_CREDENTIAL_OWNER: &str = "runtime:agy";
const LEGACY_AGY_CREDENTIAL_PREFIX: &str = "runtime:agy\0";
const ACTIVE_LOGIN_TTL: Duration = Duration::from_secs(10 * 60);
const EFFORT_ORDER: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeAgentDescriptor {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<AgyVerificationChallenge>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_quota: Option<AgyUsageQuotaSnapshot>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgyAccountView {
    pub id: String,
    pub agent_id: String,
    pub label: String,
    pub auth_method: String,
    pub ready: bool,
    pub status: AgyProbeStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub model_count: usize,
    pub login_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<AgyVerificationChallenge>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_quota: Option<AgyUsageQuotaSnapshot>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgyLoginStartView {
    pub account_id: String,
    pub agent_id: String,
    pub flow_id: String,
    pub authorization_url: String,
    pub redirect_uri: String,
    pub state: String,
}

#[derive(Debug)]
pub enum RuntimeApiError {
    BadRequest(String),
    NotFound(String),
    Conflict(String),
    Unavailable(String),
    Internal(String),
}

impl std::fmt::Display for RuntimeApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadRequest(msg)
            | Self::NotFound(msg)
            | Self::Conflict(msg)
            | Self::Unavailable(msg)
            | Self::Internal(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for RuntimeApiError {}

impl From<StateError> for RuntimeApiError {
    fn from(error: StateError) -> Self {
        match error {
            StateError::InvalidInput(message) => Self::BadRequest(message),
            other => Self::Internal(other.to_string()),
        }
    }
}

trait ProbeSnapshot: Clone {
    fn is_ready(&self) -> bool;
    fn is_transient_error(&self) -> bool;
    fn error_message(&self) -> Option<String>;
}

impl ProbeSnapshot for CodexProbeResult {
    fn is_ready(&self) -> bool {
        self.status == CodexProbeStatus::Ready
    }

    fn is_transient_error(&self) -> bool {
        self.status == CodexProbeStatus::Error
    }

    fn error_message(&self) -> Option<String> {
        describe_codex_probe_error(self)
    }
}

impl ProbeSnapshot for AgyProbeResult {
    fn is_ready(&self) -> bool {
        self.status == AgyProbeStatus::Ready
    }

    fn is_transient_error(&self) -> bool {
        self.status == AgyProbeStatus::Error
    }

    fn error_message(&self) -> Option<String> {
        describe_agy_probe_error(self)
    }
}

#[derive(Debug, Clone)]
struct ProbeFallbackState<T> {
    started_at: Instant,
    latest_error: T,
}

struct EffectiveProbe<'a, T> {
    probe: &'a T,
    stale: bool,
    refresh_error: Option<String>,
}

enum ProbeTransition {
    Updated,
    RetainedFallback {
        elapsed: Duration,
        stale_ttl: Duration,
        error: Option<String>,
    },
    FallbackExpired {
        error: Option<String>,
    },
}

#[derive(Debug, Clone)]
struct ManagedProbe<T> {
    probe: T,
    fallback: Option<ProbeFallbackState<T>>,
}

impl<T: ProbeSnapshot> ManagedProbe<T> {
    fn new(probe: T) -> Self {
        Self {
            probe,
            fallback: None,
        }
    }

    fn effective_at(&self, now: Instant, stale_ttl: Duration) -> EffectiveProbe<'_, T> {
        let Some(fb) = self.fallback.as_ref() else {
            return EffectiveProbe {
                probe: &self.probe,
                stale: false,
                refresh_error: None,
            };
        };
        let within_ttl =
            !stale_ttl.is_zero() && now.saturating_duration_since(fb.started_at) < stale_ttl;
        if within_ttl && self.probe.is_ready() {
            EffectiveProbe {
                probe: &self.probe,
                stale: true,
                refresh_error: fb.latest_error.error_message(),
            }
        } else {
            EffectiveProbe {
                probe: &fb.latest_error,
                stale: false,
                refresh_error: None,
            }
        }
    }

    fn apply_probe_at(
        &mut self,
        incoming: T,
        now: Instant,
        stale_ttl: Duration,
        force_invalidate: bool,
    ) -> ProbeTransition {
        if incoming.is_ready() {
            self.probe = incoming;
            self.fallback = None;
            return ProbeTransition::Updated;
        }
        if incoming.is_transient_error()
            && !force_invalidate
            && self.probe.is_ready()
            && !stale_ttl.is_zero()
        {
            if let Some(existing_fb) = self.fallback.as_mut() {
                let elapsed = now.saturating_duration_since(existing_fb.started_at);
                if elapsed < stale_ttl {
                    existing_fb.latest_error = incoming;
                    let error = existing_fb.latest_error.error_message();
                    return ProbeTransition::RetainedFallback {
                        elapsed,
                        stale_ttl,
                        error,
                    };
                }
                let error = incoming.error_message();
                self.probe = incoming;
                self.fallback = None;
                return ProbeTransition::FallbackExpired { error };
            }
            let error = incoming.error_message();
            self.fallback = Some(ProbeFallbackState {
                started_at: now,
                latest_error: incoming,
            });
            return ProbeTransition::RetainedFallback {
                elapsed: Duration::ZERO,
                stale_ttl,
                error,
            };
        }
        self.probe = incoming;
        self.fallback = None;
        ProbeTransition::Updated
    }

    fn replace_and_invalidate(&mut self, replacement: T) {
        self.probe = replacement;
        self.fallback = None;
    }

    fn invalidate_fallback(&mut self) -> bool {
        if let Some(fb) = self.fallback.take() {
            self.probe = fb.latest_error;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct AgyAutoUsageRefreshState {
    in_flight: bool,
    last_attempt_at_ms: Option<i64>,
    cooldown_until_ms: Option<i64>,
}

struct AgyRuntimeState {
    generation: u64,
    probe: ManagedProbe<AgyProbeResult>,
    verification: Option<AgyVerificationChallenge>,
    usage_quota: Option<AgyUsageQuotaSnapshot>,
    auto_usage_refresh: AgyAutoUsageRefreshState,
}

struct ActiveAgyLogin {
    authorization_url: String,
    created_at: Instant,
    handle: AgyLoginHandle,
}

#[derive(Clone)]
pub struct RuntimeRegistryConfig {
    pub db: StateDb,
    pub state_dir: PathBuf,
    pub workspaces_db_path: PathBuf,
    pub default_workspace_root: PathBuf,
    pub preferred_default_agent_id: String,
    pub native_runner: Option<Arc<dyn PromptQueueRunner>>,
    pub native_scheduler: Option<Arc<dyn ScheduleExecutor>>,
    pub codex_acp_binary: String,
    pub codex_home: Option<PathBuf>,
    pub codex_probe_timeout: Duration,
    pub agy_binary: String,
    pub agy_probe_timeout: Duration,
    pub probe_stale_ttl: Duration,
    pub agy_host_gemini_dir: Option<PathBuf>,
    pub agy_usage_auto_refresh_enabled: bool,
    pub agy_usage_auto_refresh_min_turn_ms: i64,
    pub agy_usage_auto_refresh_min_tool_calls: usize,
    pub agy_usage_auto_refresh_cooldown_ms: i64,
    pub agy_usage_auto_refresh_failure_cooldown_ms: i64,
}

fn parse_bool_env(name: &str, default: bool) -> bool {
    match std::env::var(name)
        .ok()
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("0" | "false" | "off" | "no") => false,
        Some("1" | "true" | "on" | "yes") => true,
        _ => default,
    }
}

fn parse_i64_env(name: &str, default: i64, min: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .map(|value| value.max(min))
        .unwrap_or(default)
}

fn parse_usize_env(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(default)
}

impl RuntimeRegistryConfig {
    pub fn new(db: StateDb, state_dir: PathBuf, default_workspace_root: PathBuf) -> Self {
        let preferred_default_agent_id = NATIVE_AGENT_ID.to_string();
        let codex_acp_binary = std::env::var(CODEX_ACP_BINARY_ENV)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_CODEX_ACP_BINARY.to_string());
        let codex_home = std::env::var("CODEX_HOME")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let agy_binary = std::env::var(ads_acp::AGY_BINARY_ENV)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| ads_acp::DEFAULT_AGY_BINARY.to_string());
        let probe_timeout = resolve_acp_probe_timeout();
        let probe_stale_ttl_ms = parse_i64_env(
            RUNTIME_PROBE_STALE_TTL_MS_ENV,
            DEFAULT_RUNTIME_PROBE_STALE_TTL.as_millis() as i64,
            0,
        );
        let probe_stale_ttl = Duration::from_millis(probe_stale_ttl_ms as u64);
        let workspaces_db_path = state_dir.join("workspaces.db");
        Self {
            db,
            state_dir,
            workspaces_db_path,
            default_workspace_root,
            preferred_default_agent_id,
            native_runner: None,
            native_scheduler: None,
            codex_acp_binary,
            codex_home,
            codex_probe_timeout: probe_timeout,
            agy_binary,
            agy_probe_timeout: probe_timeout,
            probe_stale_ttl,
            agy_host_gemini_dir: None,
            agy_usage_auto_refresh_enabled: parse_bool_env(
                AGY_USAGE_AUTO_REFRESH_ENABLED_ENV,
                DEFAULT_AGY_USAGE_AUTO_REFRESH_ENABLED,
            ),
            agy_usage_auto_refresh_min_turn_ms: parse_i64_env(
                AGY_USAGE_AUTO_REFRESH_MIN_TURN_MS_ENV,
                DEFAULT_AGY_USAGE_AUTO_REFRESH_MIN_TURN_MS,
                0,
            ),
            agy_usage_auto_refresh_min_tool_calls: parse_usize_env(
                AGY_USAGE_AUTO_REFRESH_MIN_TOOL_CALLS_ENV,
                DEFAULT_AGY_USAGE_AUTO_REFRESH_MIN_TOOL_CALLS,
            ),
            agy_usage_auto_refresh_cooldown_ms: parse_i64_env(
                AGY_USAGE_AUTO_REFRESH_COOLDOWN_MS_ENV,
                DEFAULT_AGY_USAGE_AUTO_REFRESH_COOLDOWN_MS,
                0,
            ),
            agy_usage_auto_refresh_failure_cooldown_ms: parse_i64_env(
                AGY_USAGE_AUTO_REFRESH_FAILURE_COOLDOWN_MS_ENV,
                DEFAULT_AGY_USAGE_AUTO_REFRESH_FAILURE_COOLDOWN_MS,
                0,
            ),
        }
    }
}

pub struct RuntimeRegistry {
    db: StateDb,
    host_gemini_dir: Option<PathBuf>,
    default_workspace_root: PathBuf,
    preferred_default_agent_id: String,
    native_runner: Option<Arc<dyn PromptQueueRunner>>,
    native_scheduler: Option<Arc<dyn ScheduleExecutor>>,
    codex_driver_config: CodexDriverConfig,
    codex_runner: Arc<AcpPromptRunner>,
    codex_probe: RwLock<ManagedProbe<CodexProbeResult>>,
    agy_driver_config: AgyDriverConfig,
    agy_runner: Arc<AcpPromptRunner>,
    agy_state: RwLock<AgyRuntimeState>,
    probe_stale_ttl: Duration,
    agy_usage_auto_refresh_enabled: bool,
    agy_usage_auto_refresh_min_turn_ms: i64,
    agy_usage_auto_refresh_min_tool_calls: usize,
    agy_usage_auto_refresh_cooldown_ms: i64,
    agy_usage_auto_refresh_failure_cooldown_ms: i64,
    next_generation: AtomicU64,
    initial_probe_done: AtomicBool,
    active_agy_login: Mutex<Option<ActiveAgyLogin>>,
    mutation_lock: Mutex<()>,
    probe_lock: Mutex<()>,
    usage_query_lock: Mutex<()>,
    ws_hub: RwLock<Option<Arc<WebSocketHub>>>,
}

impl RuntimeRegistry {
    pub fn new(config: RuntimeRegistryConfig) -> Arc<Self> {
        cleanup_legacy_multi_account_agy_state(&config.db, &config.state_dir);

        let host_gemini_dir = config
            .agy_host_gemini_dir
            .clone()
            .or_else(|| resolve_agy_host_gemini_dir(None));

        let mut codex_cfg = CodexDriverConfig::default()
            .with_id(CODEX_AGENT_ID)
            .with_binary(&config.codex_acp_binary)
            .with_probe_timeout(config.codex_probe_timeout);
        if let Some(codex_home) = config.codex_home.as_ref() {
            codex_cfg = codex_cfg.with_codex_home(codex_home);
        }
        let codex_initial = initial_codex_probe_state(&codex_cfg);
        let codex_runner = build_codex_runner(
            config.db.clone(),
            codex_cfg.clone(),
            config.state_dir.clone(),
            config.workspaces_db_path.clone(),
        );

        let agy_cfg = build_host_agy_driver_config(
            &config.agy_binary,
            config.agy_probe_timeout,
            config.agy_host_gemini_dir.as_deref(),
        );
        let agy_initial = initial_agy_probe_state(&agy_cfg);
        let cached_quota = load_default_agy_usage_quota(&config.db).unwrap_or(None);

        Arc::new_cyclic(|weak: &std::sync::Weak<Self>| {
            let weak_for_gen = weak.clone();
            let weak_for_verify = weak.clone();
            let weak_for_success = weak.clone();
            let weak_for_quota = weak.clone();
            let fallback_quota_cfg = agy_cfg.clone();
            let agy_runner = build_agy_runner_with_hooks(
                config.db.clone(),
                agy_cfg.clone(),
                config.state_dir.clone(),
                config.workspaces_db_path.clone(),
                Some(Arc::new(move || {
                    weak_for_gen
                        .upgrade()
                        .map(|registry| registry.agy_generation())
                        .unwrap_or(0)
                })),
                Some(Arc::new(move |details, turn_generation| {
                    if let Some(registry) = weak_for_verify.upgrade() {
                        registry.record_agy_verification_for_generation(
                            AgyVerificationChallenge::from_error_details(&details),
                            turn_generation,
                        );
                    }
                })),
                Some(Arc::new(move |metrics| {
                    if let Some(registry) = weak_for_success.upgrade() {
                        registry.handle_agy_turn_succeeded(metrics);
                    }
                })),
                Some(Arc::new(move |workspace_root| {
                    if let Some(registry) = weak_for_quota.upgrade() {
                        Box::pin(async move {
                            registry
                                .query_agy_usage_for_quota_check(workspace_root)
                                .await
                        })
                    } else {
                        let cfg = fallback_quota_cfg.clone();
                        Box::pin(async move { query_agy_usage_quota(&cfg, &workspace_root).await })
                    }
                })),
            );
            Self {
                db: config.db,
                host_gemini_dir,
                default_workspace_root: config.default_workspace_root,
                preferred_default_agent_id: config.preferred_default_agent_id,
                native_runner: config.native_runner,
                native_scheduler: config.native_scheduler,
                codex_driver_config: codex_cfg,
                codex_runner,
                codex_probe: RwLock::new(ManagedProbe::new(codex_initial)),
                agy_driver_config: agy_cfg,
                agy_runner,
                agy_state: RwLock::new(AgyRuntimeState {
                    generation: 1,
                    probe: ManagedProbe::new(agy_initial),
                    verification: None,
                    usage_quota: cached_quota,
                    auto_usage_refresh: AgyAutoUsageRefreshState::default(),
                }),
                probe_stale_ttl: config.probe_stale_ttl,
                agy_usage_auto_refresh_enabled: config.agy_usage_auto_refresh_enabled,
                agy_usage_auto_refresh_min_turn_ms: config.agy_usage_auto_refresh_min_turn_ms,
                agy_usage_auto_refresh_min_tool_calls: config.agy_usage_auto_refresh_min_tool_calls,
                agy_usage_auto_refresh_cooldown_ms: config
                    .agy_usage_auto_refresh_cooldown_ms
                    .max(0),
                agy_usage_auto_refresh_failure_cooldown_ms: config
                    .agy_usage_auto_refresh_failure_cooldown_ms
                    .max(0),
                next_generation: AtomicU64::new(2),
                initial_probe_done: AtomicBool::new(false),
                active_agy_login: Mutex::new(None),
                mutation_lock: Mutex::new(()),
                probe_lock: Mutex::new(()),
                usage_query_lock: Mutex::new(()),
                ws_hub: RwLock::new(None),
            }
        })
    }

    fn alloc_generation(&self) -> u64 {
        self.next_generation.fetch_add(1, Ordering::Relaxed)
    }

    pub fn agy_generation(&self) -> u64 {
        self.agy_state
            .read()
            .expect("agy state read lock")
            .generation
    }

    pub fn agy_data_dirs(&self) -> Vec<PathBuf> {
        resolve_agy_data_dirs(&self.agy_driver_config)
    }

    pub fn codex_home_dir(&self) -> Option<PathBuf> {
        ads_acp::resolve_codex_home_dir(&self.codex_driver_config)
    }

    pub fn acp_runner_for_agent(&self, agent_id: &str) -> Option<Arc<AcpPromptRunner>> {
        let target = agent_id.trim();
        if target == CODEX_AGENT_ID {
            return Some(Arc::clone(&self.codex_runner));
        }
        if is_agy_agent_id(target) {
            return Some(Arc::clone(&self.agy_runner));
        }
        None
    }

    pub fn record_agy_verification(&self, challenge: AgyVerificationChallenge) {
        self.record_agy_verification_for_generation(challenge, None);
    }

    pub fn record_agy_verification_for_generation(
        &self,
        challenge: AgyVerificationChallenge,
        expected_generation: Option<u64>,
    ) {
        let recorded = {
            let now = Instant::now();
            let mut state = self.agy_state.write().expect("agy state write lock");
            let effective_status = state
                .probe
                .effective_at(now, self.probe_stale_ttl)
                .probe
                .status;
            if expected_generation.is_some_and(|generation| state.generation != generation)
                || matches!(
                    effective_status,
                    AgyProbeStatus::AuthenticationRequired | AgyProbeStatus::BinaryNotFound
                )
            {
                false
            } else {
                state.verification = Some(challenge);
                true
            }
        };
        if recorded {
            self.broadcast_agents_snapshot();
        }
    }

    pub fn clear_agy_verification_if_present(&self) {
        self.clear_agy_verification_if_present_for_generation(None);
    }

    pub fn clear_agy_verification_if_present_for_generation(
        &self,
        expected_generation: Option<u64>,
    ) {
        let cleared = {
            let mut state = self.agy_state.write().expect("agy state write lock");
            if expected_generation.is_some_and(|generation| state.generation != generation) {
                false
            } else {
                state.verification.take().is_some()
            }
        };
        if cleared {
            self.broadcast_agents_snapshot();
        }
    }

    pub fn agy_needs_verification_reprobe(&self) -> bool {
        let state = self.agy_state.read().expect("agy state read lock");
        state
            .probe
            .effective_at(Instant::now(), self.probe_stale_ttl)
            .probe
            .status
            == AgyProbeStatus::VerificationRequired
    }

    fn current_agy_blocking_verification(&self) -> Option<AgyVerificationChallenge> {
        let state = self.agy_state.read().expect("agy state read lock");
        let effective = state
            .probe
            .effective_at(Instant::now(), self.probe_stale_ttl);
        if effective.probe.status == AgyProbeStatus::VerificationRequired {
            state
                .verification
                .clone()
                .or_else(|| effective.probe.verification.clone())
        } else {
            None
        }
    }

    async fn sweep_expired_logins(&self) {
        let expired = {
            let mut guard = self.active_agy_login.lock().await;
            let is_expired = guard.as_ref().is_some_and(|login| {
                Instant::now().duration_since(login.created_at) >= ACTIVE_LOGIN_TTL
            });
            if is_expired { guard.take() } else { None }
        };
        if let Some(login) = expired {
            login.handle.cancel().await;
        }
    }

    pub fn attach_ws_hub(&self, hub: Arc<WebSocketHub>) {
        *self.ws_hub.write().expect("runtime ws hub lock") = Some(hub);
    }

    /// Launches a non-blocking startup probe of `codex` and `agy` sequentially
    /// (avoiding PyInstaller unpack storms) and broadcasts updated availability to WebSockets.
    pub fn spawn_startup_probe(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let registry = Arc::clone(self);
        tokio::spawn(async move {
            registry.probe_all().await;
        })
    }

    pub async fn probe_all(&self) {
        let _guard = self.probe_lock.lock().await;
        self.run_probe_pass().await;
    }

    /// Ensures initial runtime probing has completed before reading cached ACP model catalogs.
    pub async fn ensure_probed(&self) {
        if self.initial_probe_done.load(Ordering::Acquire) {
            return;
        }
        let _guard = self.probe_lock.lock().await;
        if self.initial_probe_done.load(Ordering::Acquire) {
            return;
        }
        self.run_probe_pass().await;
    }

    async fn run_probe_pass(&self) {
        let codex_probe =
            probe_codex_runtime(&self.codex_driver_config, &self.default_workspace_root).await;
        self.apply_codex_probe_result(codex_probe).await;

        let captured_generation = self
            .agy_state
            .read()
            .expect("agy state read lock")
            .generation;
        let agy_probe =
            probe_agy_runtime(&self.agy_driver_config, &self.default_workspace_root).await;
        self.apply_agy_probe_result(captured_generation, agy_probe)
            .await;

        self.initial_probe_done.store(true, Ordering::Release);
        self.broadcast_agents_snapshot();
    }

    async fn apply_codex_probe_result(&self, probe: CodexProbeResult) {
        let disk_email = if probe.status == CodexProbeStatus::Error {
            let prev_has_email = {
                let managed = self.codex_probe.read().expect("codex probe lock");
                managed.probe.account_email.is_some()
            };
            if prev_has_email {
                let cfg = self.codex_driver_config.clone();
                tokio::task::spawn_blocking(move || read_codex_auth_metadata(&cfg).1)
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            }
        } else {
            None
        };

        let mut managed = self.codex_probe.write().expect("codex probe lock");
        let now = Instant::now();
        let prev_email = managed.probe.account_email.clone();
        let probe_email = probe.account_email.as_deref().or(disk_email.as_deref());
        let account_switched = emails_differ(prev_email.as_deref(), probe_email);
        match managed.apply_probe_at(probe, now, self.probe_stale_ttl, account_switched) {
            ProbeTransition::RetainedFallback {
                elapsed,
                stale_ttl,
                error,
            } => {
                eprintln!(
                    "[ads-http] codex runtime probe failed transiently ({}); retaining last usable catalog ({}ms/{}ms stale window)",
                    error.as_deref().unwrap_or("unknown error"),
                    elapsed.as_millis(),
                    stale_ttl.as_millis()
                );
            }
            ProbeTransition::FallbackExpired { error } => {
                eprintln!(
                    "[ads-http] codex runtime fallback catalog expired after transient probe failure ({}); clearing discovered models",
                    error.as_deref().unwrap_or("unknown error")
                );
            }
            ProbeTransition::Updated => {}
        }
    }

    async fn apply_agy_probe_result(&self, captured_generation: u64, probe: AgyProbeResult) {
        let disk_email = if probe.status == AgyProbeStatus::Error {
            let cfg = self.agy_driver_config.clone();
            tokio::task::spawn_blocking(move || read_agy_profile_email(&cfg))
                .await
                .ok()
                .flatten()
        } else {
            None
        };

        let _mutation = self.mutation_lock.lock().await;
        let (still_valid, prev_email, prev_status) = {
            let state = self.agy_state.read().expect("agy state read lock");
            // Use the underlying last-known probe identity so an external account switch or
            // sign-out arriving after passive fallback expiry still triggers runner recycling
            // and cached usage-quota cleanup.
            (
                state.generation == captured_generation,
                state.probe.probe.account_email.clone(),
                state.probe.probe.status,
            )
        };
        if !still_valid {
            return;
        }
        let probe_email = probe.account_email.as_deref().or(disk_email.as_deref());
        let account_switched = emails_differ(prev_email.as_deref(), probe_email);
        let signed_out = prev_status == AgyProbeStatus::Ready
            && probe.status == AgyProbeStatus::AuthenticationRequired;
        let entered_verification = probe.status == AgyProbeStatus::VerificationRequired;
        if account_switched || signed_out || entered_verification {
            self.agy_runner.recycle().await;
        }
        if account_switched || signed_out {
            let db = self.db.clone();
            let _ = tokio::task::spawn_blocking(move || delete_default_agy_usage_quota(&db)).await;
        }
        let mut state = self.agy_state.write().expect("agy state write lock");
        if state.generation != captured_generation {
            return;
        }
        let now = Instant::now();
        let incoming_status = probe.status;
        let incoming_verification = probe.verification.clone();
        match state
            .probe
            .apply_probe_at(probe, now, self.probe_stale_ttl, account_switched)
        {
            ProbeTransition::RetainedFallback {
                elapsed,
                stale_ttl,
                error,
            } => {
                eprintln!(
                    "[ads-http] agy runtime probe failed transiently ({}); retaining last usable catalog ({}ms/{}ms stale window)",
                    error.as_deref().unwrap_or("unknown error"),
                    elapsed.as_millis(),
                    stale_ttl.as_millis()
                );
            }
            ProbeTransition::FallbackExpired { error } => {
                eprintln!(
                    "[ads-http] agy runtime fallback catalog expired after transient probe failure ({}); clearing discovered models",
                    error.as_deref().unwrap_or("unknown error")
                );
                state.verification = incoming_verification;
            }
            ProbeTransition::Updated => {
                if account_switched || signed_out {
                    state.usage_quota = None;
                    state.auto_usage_refresh = AgyAutoUsageRefreshState::default();
                } else if incoming_status == AgyProbeStatus::Ready {
                    state.auto_usage_refresh.cooldown_until_ms = None;
                }
                state.verification = incoming_verification;
            }
        }
    }

    /// Resolves a runtime agent ID: normalizes `"agy"` and any legacy `"agy:*"` identifier to
    /// the single host-default `"agy"` runtime.
    pub fn resolve_runtime_agent_id(&self, agent_id: &str) -> Option<String> {
        let trimmed = agent_id.trim();
        if trimmed.is_empty() {
            return None;
        }
        if is_agy_agent_id(trimmed) {
            return Some(AGY_DEFAULT_AGENT_ID.to_string());
        }
        Some(trimmed.to_string())
    }

    pub fn list_agents(&self) -> Vec<RuntimeAgentDescriptor> {
        let now = Instant::now();
        let mut agents = Vec::new();
        if self.native_runner.is_some() {
            agents.push(RuntimeAgentDescriptor {
                id: NATIVE_AGENT_ID.to_string(),
                name: "Native".to_string(),
                kind: "native".to_string(),
                ready: true,
                error: None,
                account_id: None,
                auth_method: None,
                version: None,
                account_email: None,
                tier: None,
                verification: None,
                usage_quota: None,
                stale: false,
                refresh_error: None,
            });
        }
        {
            let codex_managed = self.codex_probe.read().expect("codex probe lock");
            let effective = codex_managed.effective_at(now, self.probe_stale_ttl);
            let codex_probe = effective.probe;
            let ready = codex_probe.status == CodexProbeStatus::Ready;
            agents.push(RuntimeAgentDescriptor {
                id: CODEX_AGENT_ID.to_string(),
                name: "Codex".to_string(),
                kind: "codex".to_string(),
                ready,
                error: describe_codex_probe_error(codex_probe),
                account_id: None,
                auth_method: ready.then(|| codex_probe.auth_method.clone()).flatten(),
                version: codex_probe.version.clone(),
                account_email: ready.then(|| codex_probe.account_email.clone()).flatten(),
                tier: None,
                verification: None,
                usage_quota: None,
                stale: effective.stale,
                refresh_error: effective.refresh_error,
            });
        }
        {
            let agy = self.agy_state.read().expect("agy state read lock");
            agents.push(agy_state_to_descriptor(&agy, now, self.probe_stale_ttl));
        }
        agents
    }

    pub fn default_active_agent_id(&self) -> String {
        let agents = self.list_agents();
        let preferred = self
            .resolve_runtime_agent_id(&self.preferred_default_agent_id)
            .unwrap_or_else(|| self.preferred_default_agent_id.clone());
        if agents
            .iter()
            .any(|agent| agent.id == preferred && agent.ready)
        {
            return preferred;
        }
        if let Some(first_ready) = agents.iter().find(|agent| agent.ready) {
            return first_ready.id.clone();
        }
        preferred
    }

    fn is_registered_agent(&self, agent_id: &str) -> bool {
        let target = agent_id.trim();
        if target.is_empty() {
            return false;
        }
        if target == NATIVE_AGENT_ID {
            return self.native_runner.is_some();
        }
        target == CODEX_AGENT_ID || target == AGY_DEFAULT_AGENT_ID
    }

    pub fn resolve_active_agent_for_lane(&self, logical_history_key: &str) -> String {
        if let Ok(Some(saved)) = load_lane_agent(&self.db, logical_history_key)
            && let Some(resolved) = self.resolve_runtime_agent_id(&saved)
            && self.is_registered_agent(&resolved)
        {
            return resolved;
        }
        self.default_active_agent_id()
    }

    pub fn resolve_active_agent_for_namespace(
        &self,
        _lane_namespace: &str,
        logical_history_key: &str,
    ) -> String {
        self.resolve_active_agent_for_lane(logical_history_key)
    }

    pub fn resolve_default_model_for_lane(
        &self,
        connection: &rusqlite::Connection,
        logical_history_key: &str,
    ) -> (Option<String>, Option<String>) {
        let agent = self.resolve_active_agent_for_lane(logical_history_key);
        let model = self
            .default_catalog_model_for_agent(connection, &agent)
            .ok()
            .flatten()
            .map(|(id, _)| id);
        let effort = model.as_ref().map(|_| "high".to_string());
        (model, effort)
    }

    pub fn save_lane_agent(&self, logical_history_key: &str, agent_id: &str) -> StateResult<()> {
        let canonical = self
            .resolve_runtime_agent_id(agent_id)
            .unwrap_or_else(|| agent_id.trim().to_string());
        save_lane_agent(&self.db, logical_history_key, &canonical)
    }

    /// Resolves a model candidate strictly for `agent_id`, returning `(catalog_id, display_name)`
    /// matching the identifiers exposed by `GET /api/models`.
    pub fn resolve_catalog_model_for_agent(
        &self,
        connection: &rusqlite::Connection,
        agent_id: &str,
        candidate: &str,
    ) -> StateResult<Option<(String, String)>> {
        let target = agent_id.trim();
        let trimmed = candidate.trim();
        if target.is_empty() || trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
            return Ok(None);
        }

        if target == NATIVE_AGENT_ID {
            let Ok(model) = resolve_conversation_model(connection, trimmed) else {
                return Ok(None);
            };
            if !Self::is_native_compatible_model(&model) {
                return Ok(None);
            }
            return Ok(Some((model.id.clone(), display_name_for_model(&model))));
        }

        let existing = list_service_models(connection, CONVERSATION_SERVICE)?;
        let mut combined_existing = collect_model_collision_ids(&existing);

        if target == CODEX_AGENT_ID {
            if let Some(resolved_model_id) =
                self.resolve_acp_model_for_agent(CODEX_AGENT_ID, trimmed)
            {
                let discovered = self.discovered_codex_models(&combined_existing);
                if let Some(entry) = discovered
                    .into_iter()
                    .find(|model| model.model_id.eq_ignore_ascii_case(&resolved_model_id))
                {
                    let label = display_name_for_model(&entry);
                    return Ok(Some((entry.id, label)));
                }
            }
            if let Ok(model) = resolve_conversation_model(connection, trimmed)
                && is_codex_db_model(&model)
            {
                let label = display_name_for_model(&model);
                return Ok(Some((model.id, label)));
            }
            return Ok(None);
        }

        if is_agy_agent_id(target) {
            let codex_models = self.discovered_codex_models(&combined_existing);
            for model in &codex_models {
                combined_existing.insert(model.id.clone());
                combined_existing.insert(model.model_id.clone());
            }
            if let Some(resolved_model_id) =
                self.resolve_acp_model_for_agent(AGY_DEFAULT_AGENT_ID, trimmed)
            {
                let discovered = self.discovered_agy_models(&combined_existing);
                if let Some(entry) = discovered
                    .into_iter()
                    .find(|model| model.model_id.eq_ignore_ascii_case(&resolved_model_id))
                {
                    let label = display_name_for_model(&entry);
                    return Ok(Some((entry.id, label)));
                }
            }
            return Ok(None);
        }

        Ok(None)
    }

    /// Selects the default compatible `(catalog_id, display_name)` for `agent_id`.
    pub fn default_catalog_model_for_agent(
        &self,
        connection: &rusqlite::Connection,
        agent_id: &str,
    ) -> StateResult<Option<(String, String)>> {
        let target = agent_id.trim();
        if target == NATIVE_AGENT_ID {
            let models = list_service_models(connection, CONVERSATION_SERVICE)?;
            let compatible: Vec<&ModelConfig> = models
                .iter()
                .filter(|model| model.is_enabled && Self::is_native_compatible_model(model))
                .collect();
            let picked = compatible
                .iter()
                .copied()
                .find(|model| model.is_default)
                .or_else(|| compatible.first().copied());
            return Ok(picked.map(|model| (model.id.clone(), display_name_for_model(model))));
        }

        if target == CODEX_AGENT_ID {
            let existing = list_service_models(connection, CONVERSATION_SERVICE)?;
            let existing_ids = collect_model_collision_ids(&existing);
            let first = self
                .discovered_codex_models(&existing_ids)
                .into_iter()
                .next();
            return Ok(first.map(|model| {
                let label = display_name_for_model(&model);
                (model.id, label)
            }));
        }

        if is_agy_agent_id(target) {
            let first_value = {
                let agy = self.agy_state.read().expect("agy state read lock");
                let effective = agy.probe.effective_at(Instant::now(), self.probe_stale_ttl);
                (effective.probe.status == AgyProbeStatus::Ready)
                    .then(|| {
                        effective
                            .probe
                            .models
                            .iter()
                            .map(|opt| opt.value.trim())
                            .find(|value| !value.is_empty())
                            .map(str::to_string)
                    })
                    .flatten()
            };
            if let Some(value) = first_value {
                return self.resolve_catalog_model_for_agent(
                    connection,
                    AGY_DEFAULT_AGENT_ID,
                    &value,
                );
            }
        }

        Ok(None)
    }

    pub fn is_agent_ready(&self, agent_id: &str) -> Result<(), String> {
        let target = agent_id.trim();
        if target.is_empty() {
            return Err("Agent ID is required.".to_string());
        }
        let resolved_target = self
            .resolve_runtime_agent_id(target)
            .unwrap_or_else(|| target.to_string());
        let agents = self.list_agents();
        let Some(agent) = agents.into_iter().find(|entry| entry.id == resolved_target) else {
            return Err(format!("Unknown runtime agent '{target}'."));
        };
        if agent.ready {
            Ok(())
        } else {
            Err(agent
                .error
                .unwrap_or_else(|| format!("Runtime '{target}' is not ready.")))
        }
    }

    /// Returns `Ok(())` when `agent_id` is ready to run immediately, or when it resolves to
    /// `agy` while in blocking `VerificationRequired` status so `RoutingPromptRunner` can perform
    /// its async re-probe and either resume after browser verification or emit a structured
    /// `agy_verification_required` error event.
    pub fn is_agent_dispatchable(&self, agent_id: &str) -> Result<(), String> {
        match self.is_agent_ready(agent_id) {
            Ok(()) => Ok(()),
            Err(message) => {
                let resolved_target = self
                    .resolve_runtime_agent_id(agent_id)
                    .unwrap_or_else(|| agent_id.trim().to_string());
                if is_agy_agent_id(&resolved_target) && self.agy_needs_verification_reprobe() {
                    Ok(())
                } else {
                    Err(message)
                }
            }
        }
    }

    pub fn is_acp_agent_id(agent_id: &str) -> bool {
        let trimmed = agent_id.trim();
        trimmed == CODEX_AGENT_ID || is_agy_agent_id(trimmed)
    }

    /// Returns `true` if a persisted SQLite `ModelConfig` row is compatible with the Native
    /// runtime (excluding ACP-only rows tagged via `config_json.runtime`, `config_json.allowedAgents`,
    /// or ACP-only `provider` names). Provider-backed rows (`provider_id` present) are always Native.
    pub(crate) fn is_native_compatible_model(model: &ModelConfig) -> bool {
        if model
            .provider_id
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        {
            return true;
        }
        if let Some(cfg) = model.config_json.as_ref().and_then(Value::as_object) {
            if let Some(runtime) = cfg.get("runtime").and_then(Value::as_str) {
                let rt = runtime.trim().to_ascii_lowercase();
                if rt == CODEX_AGENT_ID || is_agy_agent_id(&rt) {
                    return false;
                }
            }
            if let Some(allowed) = cfg.get("allowedAgents").and_then(Value::as_array) {
                let agents: Vec<String> = allowed
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|value| value.trim().to_ascii_lowercase())
                    .filter(|value| !value.is_empty())
                    .collect();
                if !agents.is_empty() && !agents.iter().any(|agent| agent == NATIVE_AGENT_ID) {
                    return false;
                }
            }
        }
        !matches!(
            model.provider.trim().to_ascii_lowercase().as_str(),
            CODEX_AGENT_ID | "antigravity" | AGY_DEFAULT_AGENT_ID
        )
    }

    /// Resolves a model reference (e.g. `gemini-4-hydrogen`, `agy:gemini-4-hydrogen`,
    /// `codex:gpt-5.3-codex`, or display name) strictly against the specified ACP agent's
    /// live-probed model catalog. Returns `None` for Native DB UUIDs or unknown models.
    pub fn resolve_acp_model_for_agent(&self, agent_id: &str, candidate: &str) -> Option<String> {
        let target = agent_id.trim();
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            return None;
        }
        if target == CODEX_AGENT_ID {
            let stripped = trimmed.strip_prefix("codex:").unwrap_or(trimmed).trim();
            if stripped.is_empty() {
                return None;
            }
            let managed = self.codex_probe.read().expect("codex probe lock");
            let probe = managed
                .effective_at(Instant::now(), self.probe_stale_ttl)
                .probe;
            if probe.status != CodexProbeStatus::Ready {
                return None;
            }
            if let Some(option) = probe
                .models
                .iter()
                .find(|option| codex_option_matches(&option.value, &option.name, stripped))
            {
                return Some(option.value.trim().to_string());
            }
            let normalized = stripped.strip_prefix("openai/").unwrap_or(stripped).trim();
            let mut families: Vec<&str> = probe
                .models
                .iter()
                .map(|option| option.value.trim())
                .filter(|value| !value.is_empty())
                .filter(|family| {
                    normalized.len() > family.len() + 1
                        && normalized
                            .get(..family.len())
                            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(family))
                        && normalized.as_bytes().get(family.len()) == Some(&b'-')
                })
                .collect();
            families.sort_by_key(|family| std::cmp::Reverse(family.len()));
            if let Some(family) = families.into_iter().next() {
                let suffix = normalized[family.len() + 1..].to_ascii_lowercase();
                if EFFORT_ORDER.contains(&suffix.as_str())
                    || matches!(suffix.as_str(), "none" | "off" | "ultra")
                {
                    return Some(family.to_string());
                }
            }
            return None;
        }
        if is_agy_agent_id(target) {
            let stripped = trimmed.strip_prefix("agy:").unwrap_or(trimmed).trim();
            if stripped.is_empty() {
                return None;
            }
            let agy = self.agy_state.read().expect("agy state read lock");
            let agy_probe = agy
                .probe
                .effective_at(Instant::now(), self.probe_stale_ttl)
                .probe;
            if agy_probe.status != AgyProbeStatus::Ready {
                return None;
            }
            if let Some(option) = agy_probe.models.iter().find(|option| {
                option.value.trim().eq_ignore_ascii_case(stripped)
                    || option.name.trim().eq_ignore_ascii_case(stripped)
            }) {
                return Some(option.value.trim().to_string());
            }
            let mut families: Vec<&str> = agy_probe
                .models
                .iter()
                .map(|option| option.value.trim())
                .filter(|value| !value.is_empty())
                .filter(|family| {
                    stripped.len() > family.len() + 1
                        && stripped
                            .get(..family.len())
                            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(family))
                        && stripped.as_bytes().get(family.len()) == Some(&b'-')
                })
                .collect();
            families.sort_by_key(|family| std::cmp::Reverse(family.len()));
            if let Some(family) = families.into_iter().next() {
                let suffix = stripped[family.len() + 1..].to_ascii_lowercase();
                if EFFORT_ORDER.contains(&suffix.as_str())
                    || matches!(suffix.as_str(), "none" | "off" | "ultra")
                    || agy_probe
                        .thought_levels
                        .iter()
                        .any(|opt| opt.value.trim().eq_ignore_ascii_case(&suffix))
                {
                    return Some(family.to_string());
                }
            }
            return None;
        }
        None
    }

    pub fn is_codex_ready(&self) -> bool {
        self.codex_probe
            .read()
            .expect("codex probe lock")
            .effective_at(Instant::now(), self.probe_stale_ttl)
            .probe
            .status
            == CodexProbeStatus::Ready
    }

    pub fn cancel_native_background_compaction(&self, transcript_id: &str) {
        if let Some(runner) = self.native_runner.as_ref() {
            runner.cancel_background_work(transcript_id);
        }
    }

    pub fn runner_for(&self, agent_id: &str) -> Result<Arc<dyn PromptQueueRunner>, String> {
        let target = agent_id.trim();
        if target == NATIVE_AGENT_ID {
            return self
                .native_runner
                .clone()
                .ok_or_else(|| "Native runtime is not enabled.".to_string());
        }
        if target == CODEX_AGENT_ID {
            self.is_agent_ready(CODEX_AGENT_ID)?;
            return Ok(Arc::clone(&self.codex_runner) as Arc<dyn PromptQueueRunner>);
        }
        if is_agy_agent_id(target) {
            let agy = self.agy_state.read().expect("agy state read lock");
            let effective = agy.probe.effective_at(Instant::now(), self.probe_stale_ttl);
            if effective.probe.status != AgyProbeStatus::Ready {
                return Err(describe_agy_probe_error(effective.probe)
                    .unwrap_or_else(|| "Antigravity runtime is not ready.".to_string()));
            }
            return Ok(Arc::clone(&self.agy_runner) as Arc<dyn PromptQueueRunner>);
        }
        Err(format!("Unknown runtime agent '{target}'."))
    }

    pub fn any_runner_for_reconcile(&self, agent_id: &str) -> Option<Arc<dyn PromptQueueRunner>> {
        let target = agent_id.trim();
        if target == NATIVE_AGENT_ID {
            return self.native_runner.clone();
        }
        if target == CODEX_AGENT_ID {
            return Some(Arc::clone(&self.codex_runner) as Arc<dyn PromptQueueRunner>);
        }
        if is_agy_agent_id(target) {
            return Some(Arc::clone(&self.agy_runner) as Arc<dyn PromptQueueRunner>);
        }
        self.native_runner
            .clone()
            .or_else(|| Some(Arc::clone(&self.codex_runner) as Arc<dyn PromptQueueRunner>))
    }

    pub fn schedule_executor_for(
        &self,
        preferred_agent: Option<&str>,
    ) -> Option<Arc<dyn ScheduleExecutor>> {
        let target = preferred_agent
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.default_active_agent_id());
        if target == NATIVE_AGENT_ID {
            return self.native_scheduler.clone();
        }
        if target == CODEX_AGENT_ID && self.is_codex_ready() {
            return Some(Arc::clone(&self.codex_runner) as Arc<dyn ScheduleExecutor>);
        }
        if is_agy_agent_id(&target)
            && self
                .agy_state
                .read()
                .expect("agy state read lock")
                .probe
                .effective_at(Instant::now(), self.probe_stale_ttl)
                .probe
                .status
                == AgyProbeStatus::Ready
        {
            return Some(Arc::clone(&self.agy_runner) as Arc<dyn ScheduleExecutor>);
        }
        self.native_scheduler.clone().or_else(|| {
            self.is_codex_ready()
                .then(|| Arc::clone(&self.codex_runner) as Arc<dyn ScheduleExecutor>)
        })
    }

    /// Synthesizes live `ModelConfig` entries for all discovered models on ready ACP runtimes
    /// (`codex` and `agy`).
    pub fn discovered_acp_models(&self, existing_ids: &HashSet<String>) -> Vec<ModelConfig> {
        let mut combined_existing = existing_ids.clone();
        let mut models = self.discovered_codex_models(&combined_existing);
        for model in &models {
            combined_existing.insert(model.id.clone());
            combined_existing.insert(model.model_id.clone());
        }
        models.extend(self.discovered_agy_models(&combined_existing));
        models
    }

    /// Synthesizes live `ModelConfig` entries for all discovered models on a ready `codex` ACP runtime.
    pub fn discovered_codex_models(&self, existing_ids: &HashSet<String>) -> Vec<ModelConfig> {
        let managed = self.codex_probe.read().expect("codex probe lock");
        let probe = managed
            .effective_at(Instant::now(), self.probe_stale_ttl)
            .probe;
        if probe.status != CodexProbeStatus::Ready {
            return Vec::new();
        }
        let mut efforts: Vec<String> = probe
            .thought_levels
            .iter()
            .map(|opt| opt.value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty())
            .collect();
        efforts.sort_by_key(|effort| {
            EFFORT_ORDER
                .iter()
                .position(|candidate| candidate == effort)
                .unwrap_or(EFFORT_ORDER.len())
        });
        efforts.dedup();

        let mut seen = HashSet::new();
        let mut results = Vec::new();
        for model in &probe.models {
            let value = model.value.trim();
            if value.is_empty() || !seen.insert(value.to_string()) {
                continue;
            }
            let display_name = if model.name.trim().is_empty() {
                value.to_string()
            } else {
                model.name.trim().to_string()
            };
            let id = if existing_ids.contains(value) {
                format!("codex:{value}")
            } else {
                value.to_string()
            };
            let mut cfg = serde_json::Map::new();
            cfg.insert("allowedAgents".to_string(), json!([CODEX_AGENT_ID]));
            if !efforts.is_empty() {
                cfg.insert("reasoningEfforts".to_string(), json!(efforts));
            }
            cfg.insert("runtime".to_string(), json!(CODEX_AGENT_ID));
            results.push(ModelConfig {
                id,
                model_id: value.to_string(),
                display_name,
                provider: CODEX_AGENT_ID.to_string(),
                provider_id: None,
                is_enabled: true,
                is_default: results.is_empty(),
                config_json: Some(Value::Object(cfg)),
                updated_at: Some(now_unix_millis()),
            });
        }
        results
    }

    /// Synthesizes live `ModelConfig` entries for all discovered models on a ready `agy` ACP runtime.
    pub fn discovered_agy_models(&self, existing_ids: &HashSet<String>) -> Vec<ModelConfig> {
        let agy = self.agy_state.read().expect("agy state read lock");
        let agy_probe = agy
            .probe
            .effective_at(Instant::now(), self.probe_stale_ttl)
            .probe;
        if agy_probe.status != AgyProbeStatus::Ready {
            return Vec::new();
        }
        let mut efforts: Vec<String> = agy_probe
            .thought_levels
            .iter()
            .map(|opt| opt.value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty())
            .collect();
        efforts.sort_by_key(|effort| {
            EFFORT_ORDER
                .iter()
                .position(|candidate| candidate == effort)
                .unwrap_or(EFFORT_ORDER.len())
        });
        efforts.dedup();

        let mut seen = HashSet::new();
        let mut results = Vec::new();
        for model in &agy_probe.models {
            let value = model.value.trim();
            if value.is_empty() || !seen.insert(value.to_string()) {
                continue;
            }
            let display_name = if model.name.trim().is_empty() {
                value.to_string()
            } else {
                model.name.trim().to_string()
            };
            let id = if existing_ids.contains(value) {
                format!("agy:{value}")
            } else {
                value.to_string()
            };
            let mut cfg = serde_json::Map::new();
            cfg.insert("allowedAgents".to_string(), json!([AGY_DEFAULT_AGENT_ID]));
            if !efforts.is_empty() {
                cfg.insert("reasoningEfforts".to_string(), json!(efforts));
            }
            cfg.insert("runtime".to_string(), json!(AGY_DEFAULT_AGENT_ID));
            results.push(ModelConfig {
                id,
                model_id: value.to_string(),
                display_name,
                provider: "antigravity".to_string(),
                provider_id: None,
                is_enabled: true,
                is_default: results.is_empty(),
                config_json: Some(Value::Object(cfg)),
                updated_at: Some(now_unix_millis()),
            });
        }
        results
    }

    pub async fn list_agy_accounts(&self) -> Vec<AgyAccountView> {
        vec![self.default_account_view().await]
    }

    /// Returns the verified active host Antigravity email and derived reset-board sync update
    /// when a cached `/usage` snapshot is present for the currently active account and no
    /// cross-account disk mismatch or concurrent account transition occurred.
    pub async fn current_verified_agy_quota_sync(
        &self,
        now_ms: i64,
    ) -> Option<(String, AgyQuotaSyncUpdate)> {
        let (probe_email, probe_ready, cached_quota, captured_generation) = {
            let state = self.agy_state.read().expect("agy state read lock");
            let effective = state
                .probe
                .effective_at(Instant::now(), self.probe_stale_ttl);
            (
                effective.probe.account_email.clone(),
                effective.probe.status == AgyProbeStatus::Ready,
                state.usage_quota.clone(),
                state.generation,
            )
        };
        let snapshot = cached_quota?;
        if !probe_ready {
            return None;
        }
        let config = self.agy_driver_config.clone();
        let disk_email = tokio::task::spawn_blocking(move || read_agy_profile_email(&config))
            .await
            .ok()?;

        let (still_current, current_probe_email, current_probe_ready) = {
            let state = self.agy_state.read().expect("agy state read lock");
            let effective = state
                .probe
                .effective_at(Instant::now(), self.probe_stale_ttl);
            (
                state.generation == captured_generation && state.usage_quota.is_some(),
                effective.probe.account_email.clone(),
                effective.probe.status == AgyProbeStatus::Ready,
            )
        };
        if !still_current || !current_probe_ready {
            return None;
        }

        let before = probe_email
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())?;
        let after = current_probe_email
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())?;
        if !before.eq_ignore_ascii_case(after) {
            return None;
        }
        let confirmed_email = match disk_email
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            Some(disk) if disk.eq_ignore_ascii_case(after) => disk.to_string(),
            Some(_) => return None,
            None => after.to_string(),
        };
        let update = build_agy_quota_sync_update(&snapshot, now_ms).ok()?;
        Some((confirmed_email, update))
    }

    pub async fn start_agy_account_login(
        &self,
        account_id: &str,
    ) -> Result<AgyLoginStartView, RuntimeApiError> {
        self.sweep_expired_logins().await;
        validate_single_account_id(account_id)?;

        // Cancel any previous login flow before spawning a fresh one.
        if let Some(previous) = self.active_agy_login.lock().await.take() {
            previous.handle.cancel().await;
        }

        let captured_generation = self
            .agy_state
            .read()
            .expect("agy state read lock")
            .generation;
        let handle = start_agy_login(&self.agy_driver_config, &HashMap::new())
            .await
            .map_err(|error| {
                eprintln!("[ads-http] agy login startup failed: {error}");
                RuntimeApiError::Unavailable(
                    "Unable to start Antigravity sign-in flow. Ensure 'agy' CLI is installed and reachable."
                        .to_string(),
                )
            })?;
        let auth = handle.authorization().clone();
        let flow_id = format!("agy-login-{}", uuid::Uuid::new_v4().simple());

        let still_valid = self
            .agy_state
            .read()
            .expect("agy state read lock")
            .generation
            == captured_generation;
        if !still_valid {
            handle.cancel().await;
            return Err(RuntimeApiError::Conflict(
                "Antigravity account state changed while starting sign-in. Please try again."
                    .to_string(),
            ));
        }

        let replaced = self.active_agy_login.lock().await.replace(ActiveAgyLogin {
            authorization_url: auth.authorization_url.clone(),
            created_at: Instant::now(),
            handle,
        });
        if let Some(previous) = replaced {
            previous.handle.cancel().await;
        }

        Ok(AgyLoginStartView {
            account_id: AGY_DEFAULT_ACCOUNT_ID.to_string(),
            agent_id: AGY_DEFAULT_AGENT_ID.to_string(),
            flow_id,
            authorization_url: auth.authorization_url,
            redirect_uri: auth.redirect_uri,
            state: auth.state,
        })
    }

    pub async fn complete_agy_account_login(
        &self,
        account_id: &str,
        code: &str,
    ) -> Result<AgyAccountView, RuntimeApiError> {
        self.sweep_expired_logins().await;
        validate_single_account_id(account_id)?;
        let code = code.trim();
        if code.is_empty() {
            return Err(RuntimeApiError::BadRequest(
                "Authorization code or callback URL is required.".to_string(),
            ));
        }

        let mut active = {
            let mut login_guard = self.active_agy_login.lock().await;
            let Some(existing) = login_guard.as_ref() else {
                return Err(RuntimeApiError::BadRequest(
                    "No active sign-in flow for Antigravity. Start sign-in first.".to_string(),
                ));
            };
            if validate_agy_login_response(existing.handle.authorization(), code).is_none() {
                return Err(RuntimeApiError::BadRequest(
                    "Invalid authorization code or callback URL. Check the value and try again."
                        .to_string(),
                ));
            }
            login_guard.take().expect("validated active login")
        };

        if let Err(error) = active.handle.submit_response(code).await {
            return Err(RuntimeApiError::BadRequest(error.to_string()));
        }

        // Re-authenticating may bind a different Google account: advance generation before
        // recycling live ACP subprocesses so in-flight turns from the previous account cannot
        // re-stamp stale verification state, then drop cached quota before probing.
        let new_generation = {
            let _mutation = self.mutation_lock.lock().await;
            let new_generation = self.alloc_generation();
            {
                let mut state = self.agy_state.write().expect("agy state write lock");
                let prev = state
                    .probe
                    .effective_at(Instant::now(), self.probe_stale_ttl)
                    .probe
                    .clone();
                state.generation = new_generation;
                state
                    .probe
                    .replace_and_invalidate(reauthenticating_agy_probe(&prev));
                state.verification = None;
                state.usage_quota = None;
                state.auto_usage_refresh = AgyAutoUsageRefreshState::default();
            }
            self.agy_runner.recycle().await;
            let db = self.db.clone();
            tokio::task::spawn_blocking(move || delete_default_agy_usage_quota(&db))
                .await
                .map_err(|error| RuntimeApiError::Internal(error.to_string()))??;
            new_generation
        };

        let view = self.refresh_agy_account(AGY_DEFAULT_ACCOUNT_ID).await?;
        if view.ready && self.agy_generation() == new_generation {
            self.best_effort_refresh_agy_usage_after_login(
                new_generation,
                view.account_email.as_deref(),
            )
            .await;
            return Ok(self.default_account_view().await);
        }
        Ok(view)
    }

    async fn best_effort_refresh_agy_usage_after_login(
        &self,
        expected_generation: u64,
        expected_email: Option<&str>,
    ) {
        // Use a non-blocking lock so login completion never stalls or deadlocks behind
        // a stale pre-login `/usage` subprocess that will be rejected on generation mismatch.
        let Ok(_usage_guard) = self.usage_query_lock.try_lock() else {
            return;
        };
        if self.agy_generation() != expected_generation {
            return;
        }
        let driver_cfg_before = self.agy_driver_config.clone();
        let Ok(disk_email_before) =
            tokio::task::spawn_blocking(move || read_agy_profile_email(&driver_cfg_before)).await
        else {
            return;
        };
        if emails_differ(expected_email, disk_email_before.as_deref()) {
            return;
        }
        match query_agy_usage_quota(&self.agy_driver_config, &self.default_workspace_root).await {
            Ok(snapshot) => {
                if self
                    .store_agy_usage_snapshot_if_current(
                        expected_generation,
                        disk_email_before,
                        snapshot,
                    )
                    .await
                {
                    self.broadcast_agents_snapshot();
                }
            }
            Err(AgyUsageQuotaError::VerificationRequired(challenge)) => {
                let mut should_broadcast = false;
                {
                    let _mutation = self.mutation_lock.lock().await;
                    let mut state = self.agy_state.write().expect("agy state write lock");
                    if state.generation == expected_generation {
                        state.verification = Some(challenge);
                        should_broadcast = true;
                    }
                }
                if should_broadcast {
                    self.broadcast_agents_snapshot();
                }
            }
            Err(error) => {
                eprintln!("[ads-http] post-login agy /usage refresh skipped: {error}");
            }
        }
    }

    pub async fn cancel_agy_account_login(
        &self,
        account_id: &str,
    ) -> Result<bool, RuntimeApiError> {
        self.sweep_expired_logins().await;
        validate_single_account_id(account_id)?;
        if let Some(active) = self.active_agy_login.lock().await.take() {
            active.handle.cancel().await;
            return Ok(true);
        }
        Ok(false)
    }

    pub async fn logout_agy_account(
        &self,
        account_id: &str,
    ) -> Result<AgyAccountView, RuntimeApiError> {
        let _mutation = self.mutation_lock.lock().await;
        validate_single_account_id(account_id)?;
        if let Some(active) = self.active_agy_login.lock().await.take() {
            active.handle.cancel().await;
        }

        let new_generation = self.alloc_generation();
        {
            let mut state = self.agy_state.write().expect("agy state write lock");
            state.generation = new_generation;
        }

        self.agy_runner.recycle().await;
        let db = self.db.clone();
        let host_gemini_dir = self.host_gemini_dir.clone();
        tokio::task::spawn_blocking(move || -> Result<(), RuntimeApiError> {
            if let Some(host_dir) = host_gemini_dir.as_deref() {
                clear_host_agy_oauth_credentials(host_dir)
                    .map_err(|error| RuntimeApiError::Internal(error.to_string()))?;
            }
            delete_default_agy_usage_quota(&db)?;
            Ok(())
        })
        .await
        .map_err(|error| RuntimeApiError::Internal(error.to_string()))??;

        {
            let mut state = self.agy_state.write().expect("agy state write lock");
            if state.generation == new_generation {
                let prev = state
                    .probe
                    .effective_at(Instant::now(), self.probe_stale_ttl)
                    .probe
                    .clone();
                state.probe.replace_and_invalidate(signed_out_agy_probe(
                    &prev,
                    "Signed out. Sign in with Google OAuth to use Antigravity.".to_string(),
                ));
                state.verification = None;
                state.usage_quota = None;
                state.auto_usage_refresh = AgyAutoUsageRefreshState::default();
            }
        }
        // Recycle once more after marking AuthenticationRequired so no subprocess that raced
        // in while clearing host credentials remains cached.
        self.agy_runner.recycle().await;

        self.broadcast_agents_snapshot();
        Ok(self.default_account_view().await)
    }

    pub async fn query_active_agy_usage(
        &self,
        _active_agent_id: Option<&str>,
    ) -> Result<AgyAccountView, RuntimeApiError> {
        self.query_agy_account_usage(AGY_DEFAULT_ACCOUNT_ID).await
    }

    pub async fn query_agy_account_usage(
        &self,
        account_id: &str,
    ) -> Result<AgyAccountView, RuntimeApiError> {
        validate_single_account_id(account_id)?;
        let captured_generation = self
            .agy_state
            .read()
            .expect("agy state read lock")
            .generation;

        let _usage_guard = self.usage_query_lock.lock().await;
        if self
            .agy_state
            .read()
            .expect("agy state read lock")
            .generation
            != captured_generation
        {
            return Err(RuntimeApiError::Conflict(
                "Antigravity account state changed while querying usage. Please try again."
                    .to_string(),
            ));
        }

        let driver_cfg_before = self.agy_driver_config.clone();
        let disk_email_before =
            tokio::task::spawn_blocking(move || read_agy_profile_email(&driver_cfg_before))
                .await
                .map_err(|error| RuntimeApiError::Internal(error.to_string()))?;

        let snapshot = match query_agy_usage_quota(
            &self.agy_driver_config,
            &self.default_workspace_root,
        )
        .await
        {
            Ok(snapshot) => snapshot,
            Err(AgyUsageQuotaError::Unsupported(message)) => {
                return Err(RuntimeApiError::BadRequest(message));
            }
            Err(AgyUsageQuotaError::VerificationRequired(challenge)) => {
                let message = challenge
                    .message
                    .clone()
                    .unwrap_or_else(|| "Verify your account to continue.".to_string());
                let mut should_broadcast = false;
                {
                    let _mutation = self.mutation_lock.lock().await;
                    let mut state = self.agy_state.write().expect("agy state write lock");
                    if state.generation == captured_generation {
                        state.verification = Some(challenge);
                        should_broadcast = true;
                    }
                }
                if should_broadcast {
                    self.broadcast_agents_snapshot();
                }
                return Err(RuntimeApiError::Unavailable(message));
            }
            Err(AgyUsageQuotaError::AuthenticationRequired(message)) => {
                let mut should_broadcast = false;
                {
                    let _mutation = self.mutation_lock.lock().await;
                    let should_reset_probe = {
                        let state = self.agy_state.read().expect("agy state read lock");
                        state.generation == captured_generation
                            && state
                                .probe
                                .effective_at(Instant::now(), self.probe_stale_ttl)
                                .probe
                                .status
                                != AgyProbeStatus::AuthenticationRequired
                    };
                    if should_reset_probe {
                        self.agy_runner.recycle().await;
                    }
                    if self
                        .agy_state
                        .read()
                        .expect("agy state read lock")
                        .generation
                        == captured_generation
                    {
                        let db = self.db.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            delete_default_agy_usage_quota(&db)
                        })
                        .await;
                        let mut state = self.agy_state.write().expect("agy state write lock");
                        if state.generation == captured_generation {
                            state.verification = None;
                            if state.usage_quota.take().is_some() {
                                should_broadcast = true;
                            }
                            let prev = state
                                .probe
                                .effective_at(Instant::now(), self.probe_stale_ttl)
                                .probe
                                .clone();
                            if prev.status != AgyProbeStatus::AuthenticationRequired {
                                state.probe.replace_and_invalidate(signed_out_agy_probe(
                                    &prev,
                                    message.clone(),
                                ));
                                should_broadcast = true;
                            }
                        }
                    }
                }
                if should_broadcast {
                    self.broadcast_agents_snapshot();
                }
                return Err(RuntimeApiError::Unavailable(message));
            }
            Err(
                AgyUsageQuotaError::BinaryNotFound(message)
                | AgyUsageQuotaError::Timeout(message)
                | AgyUsageQuotaError::InvalidResponse(message)
                | AgyUsageQuotaError::Failed(message),
            ) => {
                return Err(RuntimeApiError::Unavailable(message));
            }
        };

        let mut should_broadcast = false;
        let mut needs_probe_refresh = false;
        {
            let _mutation = self.mutation_lock.lock().await;
            let (prev_email, prev_status) = {
                let state = self.agy_state.read().expect("agy state read lock");
                if state.generation != captured_generation {
                    return Err(RuntimeApiError::Conflict(
                        "Antigravity account state changed while querying usage. Please try again."
                            .to_string(),
                    ));
                }
                let effective = state
                    .probe
                    .effective_at(Instant::now(), self.probe_stale_ttl);
                // Read prior account identity from the underlying probe so an external account
                // switch after passive fallback expiry still recycles the runner and refreshes.
                (
                    state.probe.probe.account_email.clone(),
                    effective.probe.status,
                )
            };

            let driver_cfg_after = self.agy_driver_config.clone();
            let disk_email_after =
                tokio::task::spawn_blocking(move || read_agy_profile_email(&driver_cfg_after))
                    .await
                    .map_err(|error| RuntimeApiError::Internal(error.to_string()))?;

            let raced_on_disk =
                emails_differ(disk_email_before.as_deref(), disk_email_after.as_deref())
                    || (disk_email_before.is_some() && disk_email_after.is_none());
            let switched_from_cached =
                emails_differ(prev_email.as_deref(), disk_email_after.as_deref());

            if raced_on_disk || switched_from_cached {
                self.agy_runner.recycle().await;
            }

            if raced_on_disk {
                let db = self.db.clone();
                tokio::task::spawn_blocking(move || delete_default_agy_usage_quota(&db))
                    .await
                    .map_err(|error| RuntimeApiError::Internal(error.to_string()))??;
                {
                    let mut state = self.agy_state.write().expect("agy state write lock");
                    if state.generation != captured_generation {
                        return Err(RuntimeApiError::Conflict(
                            "Antigravity account state changed while querying usage. Please try again."
                                .to_string(),
                        ));
                    }
                    if state.usage_quota.take().is_some() {
                        should_broadcast = true;
                    }
                    if state.probe.invalidate_fallback() {
                        should_broadcast = true;
                    } else if let Some(email) = disk_email_after {
                        state.probe.probe.account_email = Some(email);
                        state.probe.probe.tier = None;
                        should_broadcast = true;
                    }
                }
                if should_broadcast {
                    self.broadcast_agents_snapshot();
                }
                return Err(RuntimeApiError::Conflict(
                    "Antigravity account state changed while querying usage. Please try again."
                        .to_string(),
                ));
            }

            let confirmed_email = resolve_confirmed_agy_sync_email(
                disk_email_before.as_deref(),
                disk_email_after.as_deref(),
                prev_email.as_deref(),
                prev_status == AgyProbeStatus::Ready,
            );
            let db = self.db.clone();
            let snapshot_for_db = snapshot.clone();
            tokio::task::spawn_blocking(move || -> StateResult<()> {
                save_default_agy_usage_quota(&db, &snapshot_for_db)?;
                if let Some(email) = confirmed_email.as_deref()
                    && let Err(error) =
                        sync_matched_agy_account_reset_best_effort(&db, email, &snapshot_for_db)
                {
                    eprintln!("[ads-http] failed to sync matched account reset records: {error}");
                }
                Ok(())
            })
            .await
            .map_err(|error| RuntimeApiError::Internal(error.to_string()))??;
            let mut cleared_verification = false;
            {
                let mut state = self.agy_state.write().expect("agy state write lock");
                if state.generation != captured_generation {
                    return Err(RuntimeApiError::Conflict(
                        "Antigravity account state changed while querying usage. Please try again."
                            .to_string(),
                    ));
                }
                state.usage_quota = Some(snapshot);
                state.auto_usage_refresh.cooldown_until_ms = None;
                should_broadcast = true;
                if state.verification.take().is_some() {
                    cleared_verification = true;
                }
                if switched_from_cached && state.probe.invalidate_fallback() {
                    should_broadcast = true;
                    needs_probe_refresh = true;
                } else if let Some(email) = disk_email_after
                    && state
                        .probe
                        .probe
                        .account_email
                        .as_deref()
                        .is_none_or(|prev| !prev.trim().eq_ignore_ascii_case(email.trim()))
                {
                    state.probe.probe.account_email = Some(email);
                    if switched_from_cached {
                        state.probe.probe.tier = None;
                    }
                    should_broadcast = true;
                }
                if matches!(
                    prev_status,
                    AgyProbeStatus::AuthenticationRequired | AgyProbeStatus::VerificationRequired
                ) {
                    needs_probe_refresh = true;
                }
            }
            if cleared_verification && !needs_probe_refresh {
                self.agy_runner.recycle().await;
            }
        }
        if should_broadcast {
            self.broadcast_agents_snapshot();
        }
        if needs_probe_refresh {
            drop(_usage_guard);
            return self.refresh_agy_account(AGY_DEFAULT_ACCOUNT_ID).await;
        }

        Ok(self.default_account_view().await)
    }

    pub async fn refresh_agy_account(
        &self,
        account_id: &str,
    ) -> Result<AgyAccountView, RuntimeApiError> {
        validate_single_account_id(account_id)?;
        let (captured_generation, had_verification) = {
            let state = self.agy_state.read().expect("agy state read lock");
            let effective_status = state
                .probe
                .effective_at(Instant::now(), self.probe_stale_ttl)
                .probe
                .status;
            (
                state.generation,
                state.verification.is_some()
                    || effective_status == AgyProbeStatus::VerificationRequired,
            )
        };
        if had_verification {
            self.agy_runner.recycle().await;
        }

        let probe = {
            let _guard = self.probe_lock.lock().await;
            probe_agy_runtime(&self.agy_driver_config, &self.default_workspace_root).await
        };
        self.apply_agy_probe_result(captured_generation, probe)
            .await;
        self.broadcast_agents_snapshot();
        Ok(self.default_account_view().await)
    }

    pub async fn query_agy_usage_for_quota_check(
        &self,
        workspace_root: PathBuf,
    ) -> Result<AgyUsageQuotaSnapshot, AgyUsageQuotaError> {
        let captured_generation = self
            .agy_state
            .read()
            .expect("agy state read lock")
            .generation;
        let _usage_guard = self.usage_query_lock.lock().await;
        if self.agy_generation() != captured_generation {
            return Err(AgyUsageQuotaError::Failed(
                "Antigravity account state changed while waiting to query usage.".to_string(),
            ));
        }
        let driver_cfg_before = self.agy_driver_config.clone();
        let disk_email_before =
            tokio::task::spawn_blocking(move || read_agy_profile_email(&driver_cfg_before))
                .await
                .ok()
                .flatten();
        let snapshot = query_agy_usage_quota(&self.agy_driver_config, &workspace_root).await?;
        let should_broadcast = self
            .store_agy_usage_snapshot_if_current(
                captured_generation,
                disk_email_before,
                snapshot.clone(),
            )
            .await;
        if should_broadcast {
            self.broadcast_agents_snapshot();
        }
        Ok(snapshot)
    }

    pub fn handle_agy_turn_succeeded(self: &Arc<Self>, metrics: TurnSuccessMetrics) {
        self.clear_agy_verification_if_present_for_generation(metrics.turn_generation);
        if !is_heavy_agy_turn(
            &metrics,
            self.agy_usage_auto_refresh_enabled,
            self.agy_usage_auto_refresh_min_turn_ms,
            self.agy_usage_auto_refresh_min_tool_calls,
        ) {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let captured_generation = {
            let now_ms = now_unix_millis();
            let mut state = self.agy_state.write().expect("agy state write lock");
            if metrics
                .turn_generation
                .is_some_and(|generation| state.generation != generation)
            {
                return;
            }
            if !should_trigger_background_usage_refresh(
                &state,
                now_ms,
                self.agy_usage_auto_refresh_cooldown_ms,
                Instant::now(),
                self.probe_stale_ttl,
            ) {
                return;
            }
            state.auto_usage_refresh.in_flight = true;
            state.auto_usage_refresh.last_attempt_at_ms = Some(now_ms);
            state.generation
        };
        let registry = Arc::clone(self);
        let workspace_root = if metrics.workspace_root.as_os_str().is_empty() {
            self.default_workspace_root.clone()
        } else {
            metrics.workspace_root
        };
        handle.spawn(async move {
            registry
                .run_background_agy_usage_refresh(captured_generation, workspace_root)
                .await;
        });
    }

    async fn run_background_agy_usage_refresh(
        self: Arc<Self>,
        captured_generation: u64,
        workspace_root: PathBuf,
    ) {
        struct InFlightResetGuard {
            registry: Arc<RuntimeRegistry>,
            captured_generation: u64,
        }
        impl Drop for InFlightResetGuard {
            fn drop(&mut self) {
                if let Ok(mut state) = self.registry.agy_state.write()
                    && state.generation == self.captured_generation
                {
                    state.auto_usage_refresh.in_flight = false;
                }
            }
        }
        let _in_flight_guard = InFlightResetGuard {
            registry: Arc::clone(&self),
            captured_generation,
        };

        let Ok(_usage_guard) = self.usage_query_lock.try_lock() else {
            return;
        };
        if self.agy_generation() != captured_generation {
            return;
        }
        let driver_cfg_before = self.agy_driver_config.clone();
        let Ok(disk_email_before) =
            tokio::task::spawn_blocking(move || read_agy_profile_email(&driver_cfg_before)).await
        else {
            return;
        };
        match query_agy_usage_quota(&self.agy_driver_config, &workspace_root).await {
            Ok(snapshot) => {
                if self
                    .store_agy_usage_snapshot_if_current(
                        captured_generation,
                        disk_email_before,
                        snapshot,
                    )
                    .await
                {
                    self.broadcast_agents_snapshot();
                }
            }
            Err(_) => {
                // Background auto-refresh must never retry or surface noisy verification/auth
                // alerts; silently trip the circuit-breaker cooldown for the current generation.
                let mut state = self.agy_state.write().expect("agy state write lock");
                if state.generation == captured_generation {
                    state.auto_usage_refresh.cooldown_until_ms = Some(
                        now_unix_millis()
                            .saturating_add(self.agy_usage_auto_refresh_failure_cooldown_ms),
                    );
                }
            }
        }
    }

    async fn store_agy_usage_snapshot_if_current(
        &self,
        captured_generation: u64,
        disk_email_before: Option<String>,
        snapshot: AgyUsageQuotaSnapshot,
    ) -> bool {
        let _mutation = self.mutation_lock.lock().await;
        let (probe_email, probe_ready) = {
            let state = self.agy_state.read().expect("agy state read lock");
            if state.generation != captured_generation {
                return false;
            }
            let effective = state
                .probe
                .effective_at(Instant::now(), self.probe_stale_ttl);
            (
                state.probe.probe.account_email.clone(),
                effective.probe.status == AgyProbeStatus::Ready,
            )
        };
        let driver_cfg_after = self.agy_driver_config.clone();
        let Ok(disk_email_after) =
            tokio::task::spawn_blocking(move || read_agy_profile_email(&driver_cfg_after)).await
        else {
            return false;
        };
        let raced_on_disk =
            emails_differ(disk_email_before.as_deref(), disk_email_after.as_deref())
                || (disk_email_before.is_some() && disk_email_after.is_none());
        if raced_on_disk {
            return false;
        }
        let confirmed_email = resolve_confirmed_agy_sync_email(
            disk_email_before.as_deref(),
            disk_email_after.as_deref(),
            probe_email.as_deref(),
            probe_ready,
        );
        let db = self.db.clone();
        let snapshot_for_db = snapshot.clone();
        if !matches!(
            tokio::task::spawn_blocking(move || -> StateResult<()> {
                save_default_agy_usage_quota(&db, &snapshot_for_db)?;
                if let Some(email) = confirmed_email.as_deref()
                    && let Err(error) =
                        sync_matched_agy_account_reset_best_effort(&db, email, &snapshot_for_db)
                {
                    eprintln!("[ads-http] failed to sync matched account reset records: {error}");
                }
                Ok(())
            })
            .await,
            Ok(Ok(()))
        ) {
            return false;
        }
        let mut state = self.agy_state.write().expect("agy state write lock");
        if state.generation != captured_generation {
            return false;
        }
        state.usage_quota = Some(snapshot);
        state.auto_usage_refresh.cooldown_until_ms = None;
        true
    }

    pub async fn shutdown_all(&self) {
        if let Some(login) = self.active_agy_login.lock().await.take() {
            login.handle.cancel().await;
        }
        self.codex_runner.shutdown().await;
        self.agy_runner.shutdown().await;
    }

    async fn default_account_view(&self) -> AgyAccountView {
        self.sweep_expired_logins().await;
        let pending_url = self
            .active_agy_login
            .lock()
            .await
            .as_ref()
            .map(|active| active.authorization_url.clone());
        let agy = self.agy_state.read().expect("agy state read lock");
        agy_state_to_account_view(&agy, pending_url, Instant::now(), self.probe_stale_ttl)
    }

    fn broadcast_agents_snapshot(&self) {
        let hub = self.ws_hub.read().expect("runtime ws hub lock").clone();
        if let Some(hub) = hub {
            let agents = self.list_agents();
            let frame = json!({
                "type": "agents",
                "agents": agents,
            });
            hub.broadcast_agents(&frame);
        }
    }
}

fn is_agy_agent_id(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case(AGY_DEFAULT_AGENT_ID) {
        return true;
    }
    trimmed
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("agy:"))
        && trimmed.get(4..).is_some_and(|rest| !rest.trim().is_empty())
}

fn validate_single_account_id(raw: &str) -> Result<(), RuntimeApiError> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case(AGY_DEFAULT_ACCOUNT_ID)
        || trimmed.eq_ignore_ascii_case(AGY_DEFAULT_AGENT_ID)
    {
        Ok(())
    } else {
        Err(RuntimeApiError::NotFound(format!(
            "Unknown Antigravity account '{trimmed}'."
        )))
    }
}

fn emails_differ(prev: Option<&str>, next: Option<&str>) -> bool {
    match (prev, next) {
        (Some(a), Some(b)) => !a.trim().eq_ignore_ascii_case(b.trim()),
        _ => false,
    }
}

fn signed_out_agy_probe(prev: &AgyProbeResult, message: String) -> AgyProbeResult {
    AgyProbeResult {
        status: AgyProbeStatus::AuthenticationRequired,
        binary_path: prev.binary_path.clone(),
        version: prev.version.clone(),
        account_email: None,
        tier: None,
        verification: None,
        auth_methods: prev.auth_methods.clone(),
        models: Vec::new(),
        thought_levels: Vec::new(),
        modes: None,
        config_options: Vec::new(),
        message: Some(message),
        probed_at_ms: now_unix_millis(),
    }
}

fn reauthenticating_agy_probe(prev: &AgyProbeResult) -> AgyProbeResult {
    AgyProbeResult {
        status: AgyProbeStatus::Error,
        binary_path: prev.binary_path.clone(),
        version: prev.version.clone(),
        account_email: None,
        tier: None,
        verification: None,
        auth_methods: prev.auth_methods.clone(),
        models: Vec::new(),
        thought_levels: Vec::new(),
        modes: None,
        config_options: Vec::new(),
        message: Some("Probing Antigravity runtime...".to_string()),
        probed_at_ms: now_unix_millis(),
    }
}

/// Removes legacy multi-account Antigravity database state (`web_agy_accounts`,
/// `web_agy_default_account`, non-default `web_agy_usage_quota`, encrypted `runtime:agy` API keys),
/// normalizes legacy `web_lane_agent` rows (`agy:*` -> `agy`), and deletes `<state_dir>/providers/agy`.
fn cleanup_legacy_multi_account_agy_state(db: &StateDb, state_dir: &Path) {
    if let Err(error) = cleanup_legacy_agy_db_state(db) {
        eprintln!("[ads-http] failed to clean up legacy agy database state: {error}");
    }
    remove_legacy_isolated_agy_dir(state_dir);
}

fn cleanup_legacy_agy_db_state(db: &StateDb) -> StateResult<()> {
    ads_state::retry_on_busy("http.cleanup_legacy_agy_db_state", || {
        let mut connection = db.connect()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM kv_state WHERE namespace IN (?1, ?2)",
            params![
                LEGACY_AGY_ACCOUNTS_NAMESPACE,
                LEGACY_AGY_DEFAULT_ACCOUNT_NAMESPACE
            ],
        )?;
        tx.execute(
            "DELETE FROM kv_state WHERE namespace = ?1 AND key != ?2",
            params![AGY_USAGE_QUOTA_NAMESPACE, AGY_DEFAULT_ACCOUNT_ID],
        )?;
        let legacy_cred_keys: Vec<String> = {
            let mut stmt = tx.prepare("SELECT key FROM kv_state WHERE namespace = ?1")?;
            let rows = stmt.query_map(params![LEGACY_UPSTREAM_CREDENTIALS_NAMESPACE], |row| {
                row.get::<_, String>(0)
            })?;
            rows.filter_map(Result::ok)
                .filter(|key| {
                    key == LEGACY_AGY_CREDENTIAL_OWNER
                        || key.starts_with(LEGACY_AGY_CREDENTIAL_PREFIX)
                })
                .collect()
        };
        for key in legacy_cred_keys {
            tx.execute(
                "DELETE FROM kv_state WHERE namespace = ?1 AND key = ?2",
                params![LEGACY_UPSTREAM_CREDENTIALS_NAMESPACE, key],
            )?;
        }
        tx.execute(
            "UPDATE kv_state
             SET value = ?1, updated_at = ?2
             WHERE namespace = ?3 AND lower(substr(value, 1, 4)) = 'agy:'",
            params![
                AGY_DEFAULT_AGENT_ID,
                now_unix_millis(),
                LANE_AGENT_NAMESPACE
            ],
        )?;
        tx.commit()?;
        Ok(())
    })
}

fn remove_legacy_isolated_agy_dir(state_dir: &Path) {
    let providers_dir = state_dir.join("providers");
    let legacy_agy_dir = providers_dir.join("agy");
    match fs::symlink_metadata(&legacy_agy_dir) {
        Ok(meta) => {
            let result = if meta.file_type().is_symlink() || meta.file_type().is_file() {
                fs::remove_file(&legacy_agy_dir)
            } else if meta.is_dir() {
                fs::remove_dir_all(&legacy_agy_dir)
            } else {
                Ok(())
            };
            if let Err(error) = result {
                eprintln!(
                    "[ads-http] failed to remove legacy isolated agy directory {}: {error}",
                    legacy_agy_dir.display()
                );
            } else {
                // Remove parent `providers/` only if now completely empty.
                let _ = fs::remove_dir(&providers_dir);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            eprintln!(
                "[ads-http] failed to inspect legacy isolated agy directory {}: {error}",
                legacy_agy_dir.display()
            );
        }
    }
}

fn display_name_for_model(model: &ModelConfig) -> String {
    let display = model.display_name.trim();
    if !display.is_empty() {
        display.to_string()
    } else if !model.model_id.trim().is_empty() {
        model.model_id.trim().to_string()
    } else {
        model.id.clone()
    }
}

fn codex_option_matches(value: &str, name: &str, candidate: &str) -> bool {
    let stripped = candidate
        .strip_prefix("openai/")
        .unwrap_or(candidate)
        .trim();
    if stripped.is_empty() {
        return false;
    }
    value.trim().eq_ignore_ascii_case(stripped) || name.trim().eq_ignore_ascii_case(stripped)
}

fn is_codex_db_model(saved: &ModelConfig) -> bool {
    if saved
        .provider_id
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
    {
        return false;
    }
    if let Some(cfg) = saved.config_json.as_ref().and_then(Value::as_object) {
        if let Some(runtime) = cfg.get("runtime").and_then(Value::as_str) {
            return runtime.trim().eq_ignore_ascii_case(CODEX_AGENT_ID);
        }
        if let Some(allowed) = cfg.get("allowedAgents").and_then(Value::as_array) {
            let agents: Vec<String> = allowed
                .iter()
                .filter_map(Value::as_str)
                .map(|value| value.trim().to_ascii_lowercase())
                .filter(|value| !value.is_empty())
                .collect();
            if !agents.is_empty() {
                return !agents.iter().any(|agent| agent == NATIVE_AGENT_ID)
                    && agents.iter().any(|agent| agent == CODEX_AGENT_ID);
            }
        }
    }
    saved.provider.trim().eq_ignore_ascii_case(CODEX_AGENT_ID)
}

struct ActiveTurnRouteGuard<'a> {
    routes: &'a StdMutex<HashMap<LaneTurnKey, Arc<dyn PromptQueueRunner>>>,
    key: LaneTurnKey,
}

impl Drop for ActiveTurnRouteGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.routes.lock() {
            guard.remove(&self.key);
        }
    }
}

/// Multi-runtime `PromptQueueRunner` + `ScheduleExecutor` dispatching each turn dynamically
/// based on `payload["agentId"]` -> persisted lane preference -> default ready runtime.
pub struct RoutingPromptRunner {
    registry: Arc<RuntimeRegistry>,
    active_routes: StdMutex<HashMap<LaneTurnKey, Arc<dyn PromptQueueRunner>>>,
}

impl RoutingPromptRunner {
    pub fn new(registry: Arc<RuntimeRegistry>) -> Self {
        Self {
            registry,
            active_routes: StdMutex::new(HashMap::new()),
        }
    }

    pub fn registry(&self) -> &Arc<RuntimeRegistry> {
        &self.registry
    }

    fn resolve_target_agent(&self, entry: &LaneTurn) -> String {
        if let Some(explicit) = entry
            .payload
            .get("agentId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return self
                .registry
                .resolve_runtime_agent_id(explicit)
                .unwrap_or_else(|| explicit.to_string());
        }
        self.registry
            .resolve_active_agent_for_namespace(&entry.lane_namespace, &entry.logical_history_key)
    }
}

impl PromptQueueRunner for RoutingPromptRunner {
    fn reconcile_lane_turn<'a>(
        &'a self,
        entry: &'a LaneTurn,
    ) -> PromptQueueFuture<'a, StateResult<Option<PromptQueueRunOutcome>>> {
        Box::pin(async move {
            let target = self.resolve_target_agent(entry);
            let Some(runner) = self.registry.any_runner_for_reconcile(&target) else {
                return Ok(None);
            };
            runner.reconcile_lane_turn(entry).await
        })
    }

    fn run_lane_turn<'a>(
        &'a self,
        entry: LaneTurn,
        context: PromptRunContext,
    ) -> PromptQueueFuture<'a, StateResult<PromptQueueRunOutcome>> {
        Box::pin(async move {
            let target = self.resolve_target_agent(&entry);
            if is_agy_agent_id(&target) && self.registry.agy_needs_verification_reprobe() {
                let _ = self
                    .registry
                    .refresh_agy_account(AGY_DEFAULT_ACCOUNT_ID)
                    .await;
            }
            let runner = match self.registry.runner_for(&target) {
                Ok(runner) => runner,
                Err(message) => {
                    let verification = is_agy_agent_id(&target)
                        .then(|| self.registry.current_agy_blocking_verification())
                        .flatten();
                    let is_auth = verification.is_none()
                        && (message.to_ascii_lowercase().contains("sign in")
                            || message.to_ascii_lowercase().contains("auth"));
                    let now = now_unix_millis();
                    let started_at = entry.started_at.filter(|value| *value > 0).unwrap_or(now);
                    let completed_at = now.max(started_at);
                    let elapsed_ms = completed_at.saturating_sub(started_at);
                    if entry.payload.get("skipHistoryPersist") != Some(&Value::Bool(true))
                        && let Ok(connection) = self.registry.db.connect()
                    {
                        let _ = HistoryStore::new(
                            &entry.lane_namespace,
                            DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
                            DEFAULT_HISTORY_MAX_TEXT_LENGTH,
                        )
                        .update_prompt_execution_metadata(
                            &connection,
                            &entry.history_key,
                            &entry.client_message_id,
                            &PromptExecutionMetadata {
                                turn_started_at: Some(started_at),
                                turn_completed_at: Some(completed_at),
                                turn_outcome: Some("failed".to_string()),
                                ..PromptExecutionMetadata::default()
                            },
                        );
                    }
                    let mut error_info = serde_json::Map::new();
                    if let Some(challenge) = verification.as_ref() {
                        error_info.insert(
                            "code".to_string(),
                            Value::String("agy_verification_required".to_string()),
                        );
                        error_info.insert("retryable".to_string(), Value::Bool(true));
                        error_info.insert("needsReset".to_string(), Value::Bool(false));
                        error_info.insert(
                            "verificationUrl".to_string(),
                            Value::String(challenge.url.clone()),
                        );
                        if let Some(link_text) = challenge.link_text.as_deref() {
                            error_info.insert(
                                "verificationLinkText".to_string(),
                                Value::String(link_text.to_string()),
                            );
                        }
                        if let Some(learn_more_url) = challenge.learn_more_url.as_deref() {
                            error_info.insert(
                                "learnMoreUrl".to_string(),
                                Value::String(learn_more_url.to_string()),
                            );
                        }
                    } else {
                        error_info.insert(
                            "code".to_string(),
                            Value::String(if is_auth {
                                "acp_auth_required".to_string()
                            } else {
                                "runtime_unavailable".to_string()
                            }),
                        );
                        error_info.insert("retryable".to_string(), Value::Bool(false));
                        error_info.insert("needsReset".to_string(), Value::Bool(false));
                    }
                    context.emit(json!({
                        "type": "error",
                        "clientMessageId": entry.client_message_id,
                        "message": message,
                        "authRequired": is_auth,
                        "aborted": false,
                        "outcome": "failed",
                        "startedAt": started_at,
                        "completedAt": completed_at,
                        "elapsedMs": elapsed_ms,
                        "errorInfo": Value::Object(error_info),
                        "ts": completed_at,
                    }));
                    return Ok(PromptQueueRunOutcome::failure(message));
                }
            };
            let key = entry.key.clone();
            {
                self.active_routes
                    .lock()
                    .expect("routing active turns lock")
                    .insert(key.clone(), Arc::clone(&runner));
            }
            let _guard = ActiveTurnRouteGuard {
                routes: &self.active_routes,
                key,
            };
            runner.run_lane_turn(entry, context).await
        })
    }

    fn abort_lane_turn(&self, entry: &LaneTurn) {
        let active = self
            .active_routes
            .lock()
            .expect("routing active turns lock")
            .get(&entry.key)
            .cloned();
        if let Some(runner) = active {
            runner.abort_lane_turn(entry);
            return;
        }
        let target = self.resolve_target_agent(entry);
        if let Ok(runner) = self.registry.runner_for(&target) {
            runner.abort_lane_turn(entry);
        }
    }
}

impl ScheduleExecutor for RoutingPromptRunner {
    fn execute<'a>(&'a self, input: SchedulerExecutionInput) -> ScheduleExecuteFuture<'a> {
        Box::pin(async move {
            let preferred = std::env::var("ADS_SCHEDULER_AGENT").ok();
            let Some(executor) = self.registry.schedule_executor_for(preferred.as_deref()) else {
                return Err("No ready runtime available for scheduled prompt.".to_string());
            };
            executor.execute(input).await
        })
    }
}

pub fn collect_model_collision_ids(models: &[ModelConfig]) -> HashSet<String> {
    let mut ids = HashSet::with_capacity(models.len() * 2);
    for model in models {
        let id = model.id.trim();
        if !id.is_empty() {
            ids.insert(id.to_string());
        }
        let model_id = model.model_id.trim();
        if !model_id.is_empty() {
            ids.insert(model_id.to_string());
        }
    }
    ids
}

fn initial_codex_probe_state(config: &CodexDriverConfig) -> CodexProbeResult {
    let now = now_unix_millis();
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
            probed_at_ms: now,
        };
    };
    CodexProbeResult {
        status: CodexProbeStatus::Error,
        binary_path: Some(binary_path.to_string_lossy().to_string()),
        version: None,
        auth_method: None,
        account_email: None,
        auth_methods: Vec::new(),
        models: Vec::new(),
        thought_levels: Vec::new(),
        modes: None,
        config_options: Vec::new(),
        message: Some("Probing Codex ACP runtime...".to_string()),
        probed_at_ms: now,
    }
}

fn build_codex_runner(
    db: StateDb,
    driver_config: CodexDriverConfig,
    workspace_state_dir: PathBuf,
    workspaces_db_path: PathBuf,
) -> Arc<AcpPromptRunner> {
    let driver: Arc<dyn AcpDriver> = Arc::new(CodexDriver::new(driver_config));
    let runner_cfg = AcpPromptRunnerConfig::new(driver)
        .with_agent_id(CODEX_AGENT_ID)
        .with_workspace_state_dir(workspace_state_dir)
        .with_workspaces_db_path(workspaces_db_path);
    Arc::new(AcpPromptRunner::new(db, runner_cfg))
}

fn describe_codex_probe_error(probe: &CodexProbeResult) -> Option<String> {
    match probe.status {
        CodexProbeStatus::Ready => None,
        CodexProbeStatus::BinaryNotFound => Some(
            probe
                .message
                .clone()
                .unwrap_or_else(|| "Codex ACP adapter ('codex-acp') not installed.".to_string()),
        ),
        CodexProbeStatus::AuthenticationRequired => {
            Some(probe.message.clone().unwrap_or_else(|| {
                "Sign in with `codex login` or set OPENAI_API_KEY / CODEX_API_KEY.".to_string()
            }))
        }
        CodexProbeStatus::Error => Some(
            probe
                .message
                .clone()
                .unwrap_or_else(|| "Codex ACP runtime unavailable.".to_string()),
        ),
    }
}

fn initial_agy_probe_state(config: &AgyDriverConfig) -> AgyProbeResult {
    let now = now_unix_millis();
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
            probed_at_ms: now,
        };
    };
    AgyProbeResult {
        status: AgyProbeStatus::Error,
        binary_path: Some(binary_path.to_string_lossy().to_string()),
        version: None,
        account_email: None,
        tier: None,
        verification: None,
        auth_methods: Vec::new(),
        models: Vec::new(),
        thought_levels: Vec::new(),
        modes: None,
        config_options: Vec::new(),
        message: Some("Probing Antigravity runtime...".to_string()),
        probed_at_ms: now,
    }
}

fn build_host_agy_driver_config(
    binary: &str,
    probe_timeout: Duration,
    host_gemini_dir: Option<&Path>,
) -> AgyDriverConfig {
    let mut cfg = AgyDriverConfig::default()
        .with_id(AGY_DEFAULT_AGENT_ID)
        .with_binary(binary)
        .with_system_prompt_append(AGY_ADS_HOST_SYSTEM_PROMPT_APPEND);
    if let Some(dir) = host_gemini_dir {
        cfg = cfg.with_host_gemini_dir(dir);
    }
    cfg.probe_timeout = probe_timeout;
    cfg
}

fn is_heavy_agy_turn(
    metrics: &TurnSuccessMetrics,
    enabled: bool,
    min_turn_ms: i64,
    min_tool_calls: usize,
) -> bool {
    if !enabled {
        return false;
    }
    (min_turn_ms > 0 && metrics.elapsed_ms >= min_turn_ms)
        || (min_tool_calls > 0 && metrics.tool_call_count >= min_tool_calls)
        || metrics.subagent_count > 0
}

fn should_trigger_background_usage_refresh(
    state: &AgyRuntimeState,
    now_ms: i64,
    cooldown_ms: i64,
    now: Instant,
    probe_stale_ttl: Duration,
) -> bool {
    let effective = state.probe.effective_at(now, probe_stale_ttl);
    if effective.probe.status != AgyProbeStatus::Ready || state.verification.is_some() {
        return false;
    }
    if state.auto_usage_refresh.in_flight {
        return false;
    }
    if state
        .auto_usage_refresh
        .cooldown_until_ms
        .is_some_and(|until| now_ms < until)
    {
        return false;
    }
    let attempt_in_cooldown = state
        .auto_usage_refresh
        .last_attempt_at_ms
        .is_some_and(|att| now_ms.saturating_sub(att) < cooldown_ms);
    if let Some(snapshot) = state.usage_quota.as_ref() {
        let next_reset_ms = earliest_agy_five_hour_reset_ms(snapshot);
        let reset_elapsed = next_reset_ms.is_some_and(|reset_ms| {
            now_ms >= reset_ms
                && state
                    .auto_usage_refresh
                    .last_attempt_at_ms
                    .is_none_or(|att| att < reset_ms)
        });
        if reset_elapsed {
            return true;
        }
        if now_ms.saturating_sub(snapshot.queried_at) < cooldown_ms || attempt_in_cooldown {
            return false;
        }
        return true;
    }
    !attempt_in_cooldown
}

#[allow(clippy::too_many_arguments)]
fn build_agy_runner_with_hooks(
    db: StateDb,
    driver_config: AgyDriverConfig,
    workspace_state_dir: PathBuf,
    workspaces_db_path: PathBuf,
    turn_generation_reader: Option<ads_acp::prompt_runner::TurnGenerationReader>,
    on_verification_required: Option<ads_acp::prompt_runner::VerificationRequiredCallback>,
    on_turn_succeeded: Option<ads_acp::prompt_runner::TurnSucceededCallback>,
    quota_usage_checker: Option<QuotaUsageChecker>,
) -> Arc<AcpPromptRunner> {
    let usage_cfg = driver_config.clone();
    let driver: Arc<dyn AcpDriver> = Arc::new(AgyDriver::new(driver_config));
    let checker = quota_usage_checker.unwrap_or_else(|| {
        Arc::new(move |workspace_root| {
            let cfg = usage_cfg.clone();
            Box::pin(async move { query_agy_usage_quota(&cfg, &workspace_root).await })
        })
    });
    let mut runner_cfg = AcpPromptRunnerConfig::new(driver)
        .with_agent_id(AGY_DEFAULT_AGENT_ID)
        .with_account_id(AGY_DEFAULT_ACCOUNT_ID)
        .with_workspace_state_dir(workspace_state_dir)
        .with_workspaces_db_path(workspaces_db_path)
        .with_quota_usage_checker(checker);
    if let Some(reader) = turn_generation_reader {
        runner_cfg = runner_cfg.with_turn_generation_reader(reader);
    }
    if let Some(callback) = on_verification_required {
        runner_cfg = runner_cfg.with_on_verification_required(callback);
    }
    if let Some(callback) = on_turn_succeeded {
        runner_cfg = runner_cfg.with_on_turn_succeeded(callback);
    }
    Arc::new(AcpPromptRunner::new(db, runner_cfg))
}

fn describe_agy_probe_error(probe: &AgyProbeResult) -> Option<String> {
    match probe.status {
        AgyProbeStatus::Ready => None,
        AgyProbeStatus::BinaryNotFound => Some(
            probe
                .message
                .clone()
                .unwrap_or_else(|| "Antigravity CLI ('agy') not installed.".to_string()),
        ),
        AgyProbeStatus::AuthenticationRequired => Some(
            probe
                .message
                .clone()
                .unwrap_or_else(|| "Sign in to Antigravity in Settings.".to_string()),
        ),
        AgyProbeStatus::VerificationRequired => Some(
            probe
                .message
                .clone()
                .unwrap_or_else(|| "Verify your Google account to continue.".to_string()),
        ),
        AgyProbeStatus::Error => Some(
            probe
                .message
                .clone()
                .unwrap_or_else(|| "Antigravity runtime unavailable.".to_string()),
        ),
    }
}

fn resolve_account_display_label(probe: &AgyProbeResult) -> String {
    if matches!(
        probe.status,
        AgyProbeStatus::Ready | AgyProbeStatus::VerificationRequired
    ) && let Some(email) = probe
        .account_email
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        return email.to_string();
    }
    "Google OAuth".to_string()
}

fn agy_state_to_descriptor(
    state: &AgyRuntimeState,
    now: Instant,
    probe_stale_ttl: Duration,
) -> RuntimeAgentDescriptor {
    let effective = state.probe.effective_at(now, probe_stale_ttl);
    let probe = effective.probe;
    let ready = probe.status == AgyProbeStatus::Ready;
    let show_email = matches!(
        probe.status,
        AgyProbeStatus::Ready | AgyProbeStatus::VerificationRequired
    );
    RuntimeAgentDescriptor {
        id: AGY_DEFAULT_AGENT_ID.to_string(),
        name: "Antigravity".to_string(),
        kind: "agy".to_string(),
        ready,
        error: describe_agy_probe_error(probe),
        account_id: Some(AGY_DEFAULT_ACCOUNT_ID.to_string()),
        auth_method: Some(AGY_OAUTH_AUTH_METHOD.to_string()),
        version: probe.version.clone(),
        account_email: show_email.then(|| probe.account_email.clone()).flatten(),
        tier: ready.then(|| probe.tier.clone()).flatten(),
        verification: state.verification.clone(),
        usage_quota: state.usage_quota.clone(),
        stale: effective.stale,
        refresh_error: effective.refresh_error,
    }
}

fn agy_state_to_account_view(
    state: &AgyRuntimeState,
    authorization_url: Option<String>,
    now: Instant,
    probe_stale_ttl: Duration,
) -> AgyAccountView {
    let effective = state.probe.effective_at(now, probe_stale_ttl);
    let probe = effective.probe;
    let ready = probe.status == AgyProbeStatus::Ready;
    let show_email = matches!(
        probe.status,
        AgyProbeStatus::Ready | AgyProbeStatus::VerificationRequired
    );
    AgyAccountView {
        id: AGY_DEFAULT_ACCOUNT_ID.to_string(),
        agent_id: AGY_DEFAULT_AGENT_ID.to_string(),
        label: resolve_account_display_label(probe),
        auth_method: AGY_OAUTH_AUTH_METHOD.to_string(),
        ready,
        status: probe.status,
        version: probe.version.clone(),
        account_email: show_email.then(|| probe.account_email.clone()).flatten(),
        tier: ready.then(|| probe.tier.clone()).flatten(),
        error: describe_agy_probe_error(probe),
        model_count: probe.models.len(),
        login_pending: authorization_url.is_some(),
        authorization_url,
        verification: state.verification.clone(),
        usage_quota: state.usage_quota.clone(),
        stale: effective.stale,
        refresh_error: effective.refresh_error,
    }
}

fn load_default_agy_usage_quota(db: &StateDb) -> StateResult<Option<AgyUsageQuotaSnapshot>> {
    let connection = db.connect()?;
    let raw = connection
        .query_row(
            "SELECT value FROM kv_state WHERE namespace = ?1 AND key = ?2",
            params![AGY_USAGE_QUOTA_NAMESPACE, AGY_DEFAULT_ACCOUNT_ID],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    Ok(raw.and_then(|value| serde_json::from_str::<AgyUsageQuotaSnapshot>(&value).ok()))
}

fn save_default_agy_usage_quota(db: &StateDb, snapshot: &AgyUsageQuotaSnapshot) -> StateResult<()> {
    let connection = db.connect()?;
    let encoded = serde_json::to_string(snapshot)?;
    connection.execute(
        "INSERT INTO kv_state (namespace, key, value, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(namespace, key) DO UPDATE SET
           value = excluded.value,
           updated_at = excluded.updated_at",
        params![
            AGY_USAGE_QUOTA_NAMESPACE,
            AGY_DEFAULT_ACCOUNT_ID,
            encoded,
            now_unix_millis()
        ],
    )?;
    Ok(())
}

fn resolve_confirmed_agy_sync_email(
    disk_email_before: Option<&str>,
    disk_email_after: Option<&str>,
    probe_email: Option<&str>,
    probe_ready: bool,
) -> Option<String> {
    match (
        disk_email_before.map(str::trim).filter(|v| !v.is_empty()),
        disk_email_after.map(str::trim).filter(|v| !v.is_empty()),
    ) {
        (Some(before), Some(after)) if before.eq_ignore_ascii_case(after) => {
            Some(after.to_string())
        }
        (None, None) if probe_ready => probe_email
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToString::to_string),
        _ => None,
    }
}

fn derive_agy_window_summary(
    snapshot: &AgyUsageQuotaSnapshot,
    window: &str,
    now_ms: i64,
) -> (Option<i64>, bool) {
    let mut exhausted_future_resets = Vec::new();
    let mut exhausted_any_resets = Vec::new();
    let mut any_exhausted = false;
    let mut active_future_resets = Vec::new();
    let mut any_resets = Vec::new();

    for group in &snapshot.groups {
        for bucket in &group.buckets {
            if !bucket.window.eq_ignore_ascii_case(window) {
                continue;
            }
            let reset_ms = bucket
                .reset_time
                .as_deref()
                .and_then(ads_acp::parse_agy_timestamp_ms)
                .filter(|&ts| ts > 0);
            if let Some(ts) = reset_ms {
                any_resets.push(ts);
                if ts > now_ms {
                    active_future_resets.push(ts);
                }
            }
            let is_exhausted = bucket.remaining_percent == 0 || bucket.remaining_fraction <= 0.001;
            if is_exhausted {
                any_exhausted = true;
                if let Some(ts) = reset_ms {
                    exhausted_any_resets.push(ts);
                    if ts > now_ms {
                        exhausted_future_resets.push(ts);
                    }
                }
            }
        }
    }

    if any_exhausted {
        let reset_at = exhausted_future_resets
            .into_iter()
            .min()
            .or_else(|| exhausted_any_resets.into_iter().max());
        (reset_at, true)
    } else {
        let reset_at = active_future_resets
            .into_iter()
            .min()
            .or_else(|| any_resets.into_iter().max());
        (reset_at, false)
    }
}

fn build_agy_quota_sync_update(
    snapshot: &AgyUsageQuotaSnapshot,
    now_ms: i64,
) -> StateResult<AgyQuotaSyncUpdate> {
    let (five_hour_reset_at, five_hour_exhausted) =
        derive_agy_window_summary(snapshot, "5h", now_ms);
    let (weekly_reset_at, weekly_exhausted) = derive_agy_window_summary(snapshot, "weekly", now_ms);
    Ok(AgyQuotaSyncUpdate {
        five_hour_reset_at,
        five_hour_exhausted,
        weekly_reset_at,
        weekly_exhausted,
        agy_quota_json: serde_json::to_string(snapshot)?,
    })
}

fn sync_matched_agy_account_reset_best_effort(
    db: &StateDb,
    email: &str,
    snapshot: &AgyUsageQuotaSnapshot,
) -> StateResult<usize> {
    let now_ms = now_unix_millis();
    let update = build_agy_quota_sync_update(snapshot, now_ms)?;
    ads_state::retry_on_busy("http.sync_matched_agy_account_reset", || {
        let connection = db.connect()?;
        sync_matched_agy_account_reset_records(&connection, email, &update, now_ms)
    })
}

fn delete_default_agy_usage_quota(db: &StateDb) -> StateResult<bool> {
    let connection = db.connect()?;
    let deleted = connection.execute(
        "DELETE FROM kv_state WHERE namespace = ?1 AND key = ?2",
        params![AGY_USAGE_QUOTA_NAMESPACE, AGY_DEFAULT_ACCOUNT_ID],
    )?;
    Ok(deleted > 0)
}

fn load_lane_agent(db: &StateDb, logical_history_key: &str) -> StateResult<Option<String>> {
    let key = logical_history_key.trim();
    if key.is_empty() {
        return Ok(None);
    }
    let connection = db.connect()?;
    connection
        .query_row(
            "SELECT value FROM kv_state WHERE namespace = ?1 AND key = ?2",
            params![LANE_AGENT_NAMESPACE, key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(StateError::from)
}

fn save_lane_agent(db: &StateDb, logical_history_key: &str, agent_id: &str) -> StateResult<()> {
    let key = logical_history_key.trim();
    if key.is_empty() {
        return Ok(());
    }
    let connection = db.connect()?;
    connection.execute(
        "INSERT INTO kv_state (namespace, key, value, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(namespace, key) DO UPDATE SET
           value = excluded.value,
           updated_at = excluded.updated_at",
        params![
            LANE_AGENT_NAMESPACE,
            key,
            agent_id.trim(),
            now_unix_millis()
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_host_agy_driver_config_attaches_host_runtime_guidance() {
        let cfg = build_host_agy_driver_config("agy", Duration::from_secs(30), None);
        assert_eq!(cfg.id, AGY_DEFAULT_AGENT_ID);
        assert!(cfg.host_gemini_dir.is_none());
        assert_eq!(
            cfg.system_prompt_append.as_deref(),
            Some(AGY_ADS_HOST_SYSTEM_PROMPT_APPEND)
        );
        assert!(
            AGY_ADS_HOST_SYSTEM_PROMPT_APPEND.contains("file://"),
            "host prompt should instruct agy not to emit file:// links in ADS Web"
        );
        assert!(
            AGY_ADS_HOST_SYSTEM_PROMPT_APPEND.contains("manage_task")
                && AGY_ADS_HOST_SYSTEM_PROMPT_APPEND.contains("target/")
                && AGY_ADS_HOST_SYSTEM_PROMPT_APPEND.contains("node_modules/"),
            "host prompt should instruct agy to cancel unneeded background tasks and scope searches"
        );
    }

    fn make_ready_agy_state(usage_quota: Option<AgyUsageQuotaSnapshot>) -> AgyRuntimeState {
        AgyRuntimeState {
            generation: 1,
            probe: ManagedProbe::new(AgyProbeResult {
                status: AgyProbeStatus::Ready,
                binary_path: Some("agy".to_string()),
                version: Some("1.5.24".to_string()),
                account_email: Some("dev@example.com".to_string()),
                tier: Some("Pro".to_string()),
                verification: None,
                auth_methods: Vec::new(),
                models: Vec::new(),
                thought_levels: Vec::new(),
                modes: None,
                config_options: Vec::new(),
                message: None,
                probed_at_ms: 1_000,
            }),
            verification: None,
            usage_quota,
            auto_usage_refresh: AgyAutoUsageRefreshState::default(),
        }
    }

    fn sample_snapshot(queried_at: i64, reset_time: Option<&str>) -> AgyUsageQuotaSnapshot {
        use ads_acp::{AgyUsageQuotaBucket, AgyUsageQuotaGroup};
        AgyUsageQuotaSnapshot {
            queried_at,
            groups: vec![AgyUsageQuotaGroup {
                name: "Gemini Models".to_string(),
                description: Some("Gemini 4".to_string()),
                buckets: vec![AgyUsageQuotaBucket {
                    id: "gemini-5h".to_string(),
                    name: "Five Hour Limit Remaining".to_string(),
                    window: "5h".to_string(),
                    remaining_fraction: 0.72,
                    remaining_percent: 72,
                    reset_time: reset_time.map(str::to_string),
                }],
            }],
        }
    }

    #[test]
    fn heavy_turn_gating_respects_enabled_flag_duration_tools_and_subagents() {
        let base = TurnSuccessMetrics {
            turn_generation: Some(1),
            elapsed_ms: 12_000,
            tool_call_count: 2,
            subagent_count: 0,
            workspace_root: PathBuf::from("/tmp/ws"),
        };
        assert!(!is_heavy_agy_turn(&base, true, 90_000, 6));
        assert!(!is_heavy_agy_turn(
            &TurnSuccessMetrics {
                elapsed_ms: 180_000,
                tool_call_count: 10,
                subagent_count: 2,
                ..base.clone()
            },
            false,
            90_000,
            6
        ));
        assert!(is_heavy_agy_turn(
            &TurnSuccessMetrics {
                elapsed_ms: 90_000,
                ..base.clone()
            },
            true,
            90_000,
            6
        ));
        assert!(is_heavy_agy_turn(
            &TurnSuccessMetrics {
                tool_call_count: 6,
                ..base.clone()
            },
            true,
            90_000,
            6
        ));
        assert!(is_heavy_agy_turn(
            &TurnSuccessMetrics {
                subagent_count: 1,
                ..base
            },
            true,
            90_000,
            6
        ));
    }

    #[test]
    fn background_usage_refresh_enforces_cooldown_reset_bypass_and_circuit_breaker() {
        let reset_at = ads_acp::parse_agy_timestamp_ms("2026-12-16T05:00:00Z").expect("reset");
        let queried_at = reset_at - 120_000;
        let cooldown_ms = 900_000;
        let now = Instant::now();
        let stale_ttl = DEFAULT_RUNTIME_PROBE_STALE_TTL;

        let mut state = make_ready_agy_state(Some(sample_snapshot(
            queried_at,
            Some("2026-12-16T05:00:00Z"),
        )));

        // Within cooldown and before reset -> suppressed.
        assert!(!should_trigger_background_usage_refresh(
            &state,
            reset_at - 10_000,
            cooldown_ms,
            now,
            stale_ttl,
        ));
        // Crossing future 5h reset_time bypasses cooldown once.
        assert!(should_trigger_background_usage_refresh(
            &state,
            reset_at + 1_000,
            cooldown_ms,
            now,
            stale_ttl,
        ));

        // After an attempt post-reset, cooldown applies again even if reset_time stays unbumped.
        state.auto_usage_refresh.last_attempt_at_ms = Some(reset_at + 1_000);
        assert!(!should_trigger_background_usage_refresh(
            &state,
            reset_at + 20_000,
            cooldown_ms,
            now,
            stale_ttl,
        ));

        // Stale reset_time <= queried_at must never bypass cooldown.
        let stale_state = make_ready_agy_state(Some(sample_snapshot(
            reset_at + 60_000,
            Some("2026-12-16T05:00:00Z"),
        )));
        assert!(!should_trigger_background_usage_refresh(
            &stale_state,
            reset_at + 120_000,
            cooldown_ms,
            now,
            stale_ttl,
        ));

        // Mixed-group snapshot: a past reset_time on one group must not shadow a valid future reset_time on another group.
        let mut mixed_snapshot = sample_snapshot(queried_at, Some("2026-12-16T05:00:00Z"));
        mixed_snapshot.groups.push(ads_acp::AgyUsageQuotaGroup {
            name: "Claude".to_string(),
            description: None,
            buckets: vec![ads_acp::AgyUsageQuotaBucket {
                id: "3p-5h".to_string(),
                name: "Five Hour Limit Remaining".to_string(),
                window: "5h".to_string(),
                remaining_fraction: 1.0,
                remaining_percent: 100,
                reset_time: Some("2026-11-30T00:00:00Z".to_string()),
            }],
        });
        let mixed_state = make_ready_agy_state(Some(mixed_snapshot));
        assert!(should_trigger_background_usage_refresh(
            &mixed_state,
            reset_at + 1_000,
            cooldown_ms,
            now,
            stale_ttl,
        ));

        // Failure circuit breaker holds even across reset_time.
        let mut broken = make_ready_agy_state(Some(sample_snapshot(
            queried_at,
            Some("2026-12-16T05:00:00Z"),
        )));
        broken.auto_usage_refresh.cooldown_until_ms = Some(reset_at + 1_800_000);
        assert!(!should_trigger_background_usage_refresh(
            &broken,
            reset_at + 5_000,
            cooldown_ms,
            now,
            stale_ttl,
        ));
        assert!(should_trigger_background_usage_refresh(
            &broken,
            reset_at + 1_800_000,
            cooldown_ms,
            now,
            stale_ttl,
        ));

        // Pending verification or non-ready status suppresses refresh.
        let mut verifying = make_ready_agy_state(None);
        verifying.verification = Some(AgyVerificationChallenge {
            url: "https://accounts.google.com/v3/signin/continue?plt=1".to_string(),
            link_text: None,
            message: None,
            learn_more_url: None,
            detected_at: None,
        });
        assert!(!should_trigger_background_usage_refresh(
            &verifying,
            reset_at,
            cooldown_ms,
            now,
            stale_ttl,
        ));
    }

    #[test]
    fn runtime_agent_descriptor_serializes_usage_quota_only_when_present() {
        let with_quota = RuntimeAgentDescriptor {
            id: "agy".to_string(),
            name: "Antigravity".to_string(),
            kind: "agy".to_string(),
            ready: true,
            error: None,
            account_id: Some("default".to_string()),
            auth_method: Some("oauth-personal".to_string()),
            version: Some("1.5.24".to_string()),
            account_email: Some("dev@example.com".to_string()),
            tier: Some("Pro".to_string()),
            verification: None,
            usage_quota: Some(sample_snapshot(
                1_700_000_000_000,
                Some("2026-12-16T05:00:00Z"),
            )),
            stale: false,
            refresh_error: None,
        };
        let json_with = serde_json::to_value(&with_quota).expect("serialize");
        assert_eq!(
            json_with["usageQuota"]["groups"][0]["buckets"][0]["remainingPercent"],
            json!(72)
        );
        assert!(json_with.get("stale").is_none());
        assert!(json_with.get("refreshError").is_none());

        let without_quota = RuntimeAgentDescriptor {
            usage_quota: None,
            ..with_quota.clone()
        };
        let json_without = serde_json::to_value(&without_quota).expect("serialize");
        assert!(json_without.get("usageQuota").is_none());

        let degraded = RuntimeAgentDescriptor {
            stale: true,
            refresh_error: Some("transient rpc timeout".to_string()),
            ..with_quota
        };
        let json_degraded = serde_json::to_value(&degraded).expect("serialize");
        assert_eq!(json_degraded["stale"], json!(true));
        assert_eq!(
            json_degraded["refreshError"],
            json!("transient rpc timeout")
        );
    }

    fn sample_codex_probe(status: CodexProbeStatus, message: Option<&str>) -> CodexProbeResult {
        CodexProbeResult {
            status,
            binary_path: (status != CodexProbeStatus::BinaryNotFound)
                .then(|| "/usr/bin/codex-acp".to_string()),
            version: Some("0.9.1".to_string()),
            auth_method: (status == CodexProbeStatus::Ready).then(|| "chatgpt".to_string()),
            account_email: (status == CodexProbeStatus::Ready)
                .then(|| "codex@example.com".to_string()),
            auth_methods: Vec::new(),
            models: if status == CodexProbeStatus::Ready {
                vec![ads_acp::ConfigOptionValue {
                    value: "gpt-5.3-codex".to_string(),
                    name: "GPT-5.3 Codex".to_string(),
                    description: None,
                }]
            } else {
                Vec::new()
            },
            thought_levels: if status == CodexProbeStatus::Ready {
                vec![ads_acp::ConfigOptionValue {
                    value: "high".to_string(),
                    name: "High".to_string(),
                    description: None,
                }]
            } else {
                Vec::new()
            },
            modes: None,
            config_options: Vec::new(),
            message: message.map(str::to_string),
            probed_at_ms: 1_000,
        }
    }

    fn sample_agy_probe(status: AgyProbeStatus, message: Option<&str>) -> AgyProbeResult {
        AgyProbeResult {
            status,
            binary_path: (status != AgyProbeStatus::BinaryNotFound)
                .then(|| "/usr/bin/agy".to_string()),
            version: Some("1.5.24".to_string()),
            account_email: (status == AgyProbeStatus::Ready).then(|| "agy@example.com".to_string()),
            tier: (status == AgyProbeStatus::Ready).then(|| "Pro".to_string()),
            verification: (status == AgyProbeStatus::VerificationRequired).then(|| {
                AgyVerificationChallenge {
                    url: "https://accounts.google.com/v3/signin/continue?plt=abc".to_string(),
                    link_text: Some("Verify".to_string()),
                    message: message.map(str::to_string),
                    learn_more_url: None,
                    detected_at: None,
                }
            }),
            auth_methods: Vec::new(),
            models: if status == AgyProbeStatus::Ready {
                vec![ads_acp::ConfigOptionValue {
                    value: "gemini-3-pro".to_string(),
                    name: "Gemini 3 Pro".to_string(),
                    description: None,
                }]
            } else {
                Vec::new()
            },
            thought_levels: if status == AgyProbeStatus::Ready {
                vec![ads_acp::ConfigOptionValue {
                    value: "high".to_string(),
                    name: "High".to_string(),
                    description: None,
                }]
            } else {
                Vec::new()
            },
            modes: None,
            config_options: Vec::new(),
            message: message.map(str::to_string),
            probed_at_ms: 1_000,
        }
    }

    #[test]
    fn managed_probe_retains_ready_across_transient_errors_and_expires_bounded_window() {
        let stale_ttl = Duration::from_secs(300);
        let t0 = Instant::now();

        // Cold-start transient Error keeps runtime non-ready.
        let mut codex = ManagedProbe::new(sample_codex_probe(
            CodexProbeStatus::Error,
            Some("Probing Codex ACP runtime..."),
        ));
        let tr = codex.apply_probe_at(
            sample_codex_probe(CodexProbeStatus::Error, Some("cold failure")),
            t0,
            stale_ttl,
            false,
        );
        assert!(matches!(tr, ProbeTransition::Updated));
        let eff = codex.effective_at(t0, stale_ttl);
        assert_eq!(eff.probe.status, CodexProbeStatus::Error);
        assert!(!eff.stale);
        assert!(eff.probe.models.is_empty());

        // Transition to Ready.
        let _ = codex.apply_probe_at(
            sample_codex_probe(CodexProbeStatus::Ready, None),
            t0 + Duration::from_secs(1),
            stale_ttl,
            false,
        );

        // Transient Error enters bounded fallback and retains Ready catalog.
        let t_fail1 = t0 + Duration::from_secs(600);
        let tr = codex.apply_probe_at(
            sample_codex_probe(CodexProbeStatus::Error, Some("rpc timeout #1")),
            t_fail1,
            stale_ttl,
            false,
        );
        assert!(matches!(tr, ProbeTransition::RetainedFallback { .. }));
        let eff = codex.effective_at(t_fail1 + Duration::from_secs(10), stale_ttl);
        assert_eq!(eff.probe.status, CodexProbeStatus::Ready);
        assert_eq!(eff.probe.models.len(), 1);
        assert!(eff.stale);
        assert_eq!(eff.refresh_error.as_deref(), Some("rpc timeout #1"));

        // Repeated transient error updates refresh_error without extending fallback start.
        let tr2 = codex.apply_probe_at(
            sample_codex_probe(CodexProbeStatus::Error, Some("rpc timeout #2")),
            t_fail1 + Duration::from_secs(200),
            stale_ttl,
            false,
        );
        assert!(matches!(tr2, ProbeTransition::RetainedFallback { .. }));
        let eff2 = codex.effective_at(t_fail1 + Duration::from_secs(201), stale_ttl);
        assert_eq!(eff2.probe.status, CodexProbeStatus::Ready);
        assert_eq!(eff2.refresh_error.as_deref(), Some("rpc timeout #2"));

        // Past stale_ttl from t_fail1 -> exits fallback readiness immediately on read.
        let eff_expired = codex.effective_at(t_fail1 + Duration::from_secs(300), stale_ttl);
        assert_eq!(eff_expired.probe.status, CodexProbeStatus::Error);
        assert!(eff_expired.probe.models.is_empty());
        assert!(!eff_expired.stale);
        assert!(eff_expired.refresh_error.is_none());
        assert_eq!(eff_expired.probe.message.as_deref(), Some("rpc timeout #2"));

        // Probe arriving past stale_ttl permanently clears fallback.
        let tr_exp = codex.apply_probe_at(
            sample_codex_probe(CodexProbeStatus::Error, Some("still failing")),
            t_fail1 + Duration::from_secs(305),
            stale_ttl,
            false,
        );
        assert!(matches!(tr_exp, ProbeTransition::FallbackExpired { .. }));
        assert_eq!(codex.probe.status, CodexProbeStatus::Error);
        assert!(codex.fallback.is_none());

        // Deterministic invalidations and force_invalidate immediately clear AGY fallback.
        for deterministic in [
            sample_agy_probe(AgyProbeStatus::BinaryNotFound, Some("missing")),
            sample_agy_probe(AgyProbeStatus::AuthenticationRequired, Some("signed out")),
            sample_agy_probe(AgyProbeStatus::VerificationRequired, Some("verify")),
        ] {
            let mut agy = ManagedProbe::new(sample_agy_probe(AgyProbeStatus::Ready, None));
            let _ = agy.apply_probe_at(
                sample_agy_probe(AgyProbeStatus::Error, Some("transient")),
                t0,
                stale_ttl,
                false,
            );
            assert!(agy.effective_at(t0, stale_ttl).stale);
            let expected_status = deterministic.status;
            let _ =
                agy.apply_probe_at(deterministic, t0 + Duration::from_secs(5), stale_ttl, false);
            let eff = agy.effective_at(t0 + Duration::from_secs(5), stale_ttl);
            assert_eq!(eff.probe.status, expected_status);
            assert!(eff.probe.models.is_empty());
            assert!(!eff.stale);
        }

        // force_invalidate (e.g. account switch) clears Ready even on transient Error.
        let mut switched = ManagedProbe::new(sample_agy_probe(AgyProbeStatus::Ready, None));
        let _ = switched.apply_probe_at(
            sample_agy_probe(AgyProbeStatus::Error, Some("transient after switch")),
            t0,
            stale_ttl,
            true,
        );
        let eff = switched.effective_at(t0, stale_ttl);
        assert_eq!(eff.probe.status, AgyProbeStatus::Error);
        assert!(eff.probe.models.is_empty());
        assert!(!eff.stale);

        // Zero stale_ttl disables transient fallback retention.
        let mut no_retention = ManagedProbe::new(sample_codex_probe(CodexProbeStatus::Ready, None));
        let _ = no_retention.apply_probe_at(
            sample_codex_probe(CodexProbeStatus::Error, Some("transient")),
            t0,
            Duration::ZERO,
            false,
        );
        let eff = no_retention.effective_at(t0, Duration::ZERO);
        assert_eq!(eff.probe.status, CodexProbeStatus::Error);
        assert!(eff.probe.models.is_empty());
    }

    #[test]
    fn build_agy_quota_sync_update_summarizes_exhausted_and_healthy_windows() {
        let now_ms = ads_acp::parse_agy_timestamp_ms("2026-12-29T10:00:00Z").expect("now");
        let t_5h_early = ads_acp::parse_agy_timestamp_ms("2026-12-29T12:00:00Z").expect("early");
        let t_5h_late = ads_acp::parse_agy_timestamp_ms("2026-12-29T14:00:00Z").expect("late");
        let t_weekly = ads_acp::parse_agy_timestamp_ms("2027-01-03T10:00:00Z").expect("weekly");

        let mixed = AgyUsageQuotaSnapshot {
            queried_at: now_ms,
            groups: vec![
                ads_acp::AgyUsageQuotaGroup {
                    name: "Gemini Models".to_string(),
                    description: None,
                    buckets: vec![
                        ads_acp::AgyUsageQuotaBucket {
                            id: "g-5h".to_string(),
                            name: "Five Hour".to_string(),
                            window: "5h".to_string(),
                            remaining_fraction: 0.7,
                            remaining_percent: 70,
                            reset_time: Some("2026-12-29T12:00:00Z".to_string()),
                        },
                        ads_acp::AgyUsageQuotaBucket {
                            id: "g-w".to_string(),
                            name: "Weekly".to_string(),
                            window: "weekly".to_string(),
                            remaining_fraction: 0.85,
                            remaining_percent: 85,
                            reset_time: Some("2027-01-03T10:00:00Z".to_string()),
                        },
                    ],
                },
                ads_acp::AgyUsageQuotaGroup {
                    name: "Claude and GPT models".to_string(),
                    description: None,
                    buckets: vec![ads_acp::AgyUsageQuotaBucket {
                        id: "c-5h".to_string(),
                        name: "Five Hour".to_string(),
                        window: "5h".to_string(),
                        remaining_fraction: 0.0,
                        remaining_percent: 0,
                        reset_time: Some("2026-12-29T14:00:00Z".to_string()),
                    }],
                },
            ],
        };

        let update = build_agy_quota_sync_update(&mixed, now_ms).expect("sync update");
        assert!(update.five_hour_exhausted);
        // Must pick the exhausted group's reset time rather than the healthy group's earlier reset.
        assert_eq!(update.five_hour_reset_at, Some(t_5h_late));
        assert!(!update.weekly_exhausted);
        assert_eq!(update.weekly_reset_at, Some(t_weekly));

        // When no group is exhausted, picks earliest active future reset time.
        let healthy = AgyUsageQuotaSnapshot {
            queried_at: now_ms,
            groups: vec![ads_acp::AgyUsageQuotaGroup {
                name: "Gemini Models".to_string(),
                description: None,
                buckets: vec![ads_acp::AgyUsageQuotaBucket {
                    id: "g-5h".to_string(),
                    name: "Five Hour".to_string(),
                    window: "5h".to_string(),
                    remaining_fraction: 0.5,
                    remaining_percent: 50,
                    reset_time: Some("2026-12-29T12:00:00Z".to_string()),
                }],
            }],
        };
        let healthy_update = build_agy_quota_sync_update(&healthy, now_ms).expect("healthy");
        assert!(!healthy_update.five_hour_exhausted);
        assert_eq!(healthy_update.five_hour_reset_at, Some(t_5h_early));
        assert!(!healthy_update.weekly_exhausted);
        assert_eq!(healthy_update.weekly_reset_at, None);

        // Epoch-zero sentinel timestamps ("1970-01-01T00:00:00Z") on unused buckets must be ignored.
        let sentinel_only = AgyUsageQuotaSnapshot {
            queried_at: now_ms,
            groups: vec![ads_acp::AgyUsageQuotaGroup {
                name: "Claude and GPT models".to_string(),
                description: None,
                buckets: vec![
                    ads_acp::AgyUsageQuotaBucket {
                        id: "3p-5h".to_string(),
                        name: "Five Hour".to_string(),
                        window: "5h".to_string(),
                        remaining_fraction: 1.0,
                        remaining_percent: 100,
                        reset_time: Some("1970-01-01T00:00:00Z".to_string()),
                    },
                    ads_acp::AgyUsageQuotaBucket {
                        id: "3p-weekly".to_string(),
                        name: "Weekly".to_string(),
                        window: "weekly".to_string(),
                        remaining_fraction: 1.0,
                        remaining_percent: 100,
                        reset_time: Some("1970-01-01T00:00:00Z".to_string()),
                    },
                ],
            }],
        };
        let sentinel_update =
            build_agy_quota_sync_update(&sentinel_only, now_ms).expect("sentinel");
        assert!(!sentinel_update.five_hour_exhausted);
        assert_eq!(sentinel_update.five_hour_reset_at, None);
        assert!(!sentinel_update.weekly_exhausted);
        assert_eq!(sentinel_update.weekly_reset_at, None);
    }

    #[test]
    fn resolve_confirmed_agy_sync_email_rejects_all_mid_flight_transitions() {
        // Stable matching disk email before and after -> confirmed.
        assert_eq!(
            resolve_confirmed_agy_sync_email(
                Some("Alice@Example.com"),
                Some("alice@example.com"),
                Some("other@example.com"),
                false,
            ),
            Some("alice@example.com".to_string())
        );

        // Mismatched Some(A) -> Some(B) -> rejected.
        assert_eq!(
            resolve_confirmed_agy_sync_email(
                Some("alice@example.com"),
                Some("bob@example.com"),
                Some("alice@example.com"),
                true,
            ),
            None
        );

        // Signed out mid-flight Some(A) -> None -> rejected.
        assert_eq!(
            resolve_confirmed_agy_sync_email(
                Some("alice@example.com"),
                None,
                Some("alice@example.com"),
                true,
            ),
            None
        );

        // Signed in mid-flight (or unreadable before) None -> Some(B) -> rejected.
        assert_eq!(
            resolve_confirmed_agy_sync_email(
                None,
                Some("bob@example.com"),
                Some("alice@example.com"),
                true,
            ),
            None
        );

        // No disk email before or after: falls back to ready probe email only.
        assert_eq!(
            resolve_confirmed_agy_sync_email(None, None, Some("alice@example.com"), true),
            Some("alice@example.com".to_string())
        );
        assert_eq!(
            resolve_confirmed_agy_sync_email(None, None, Some("alice@example.com"), false),
            None
        );
    }
}
