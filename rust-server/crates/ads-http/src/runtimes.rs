use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

use ads_acp::{
    AcpDriver, AcpPromptRunner, AcpPromptRunnerConfig, AcpReviewRequest, AgyAuthConfig,
    AgyAuthMethod, AgyDriver, AgyDriverConfig, AgyIsolatedProfile, AgyLoginHandle, AgyProbeResult,
    AgyProbeStatus, AgyProfileMode, AgyUsageQuotaError, AgyUsageQuotaSnapshot,
    CODEX_ACP_BINARY_ENV, CodexDriver, CodexDriverConfig, CodexProbeResult, CodexProbeStatus,
    DEFAULT_CODEX_ACP_BINARY, agy_usage_quota_unsupported_reason, logout_agy_profile,
    probe_agy_runtime, probe_codex_runtime, query_agy_usage_quota, resolve_acp_probe_timeout,
    resolve_agy_binary, resolve_agy_profile_dir, resolve_codex_acp_binary, run_acp_review,
    start_agy_login, validate_agy_login_response,
};
use ads_actions::{
    ReviewError, ReviewerRequest, ReviewerRunner, default_reviewer_runner,
    resolve_reviewer_idle_timeout, resolve_reviewer_max_duration,
};
use ads_contract::models::ModelConfig;
use ads_contract::role_profiles::RoleProfile;
use ads_contract::time::now_unix_millis;
use ads_runtime::scheduler::{ScheduleExecuteFuture, ScheduleExecutor, SchedulerExecutionInput};
use ads_runtime::{
    LaneTurn, LaneTurnKey, LaneTurnKind, PromptQueueFuture, PromptQueueRunOutcome,
    PromptQueueRunner, PromptRunContext,
};
use ads_state::{
    CONVERSATION_SERVICE, DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION, DEFAULT_HISTORY_MAX_TEXT_LENGTH,
    HistoryStore, PromptExecutionMetadata, REASONING_EFFORTS, ROLE_ACOPILOT, ROLE_REVIEWER,
    SaveRoleProfile, StateDb, StateError, StateResult, UpstreamCredentialStore,
    UpstreamCredentials, WEB_ACTIONS_NAMESPACE, get_default_role_profile, get_model_config,
    get_model_config_by_agent_model_id, get_role_profile_by_id, initialize_model_services,
    list_service_models, resolve_conversation_model, save_role_profile_with_agent,
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::ws::WebSocketHub;

pub const NATIVE_AGENT_ID: &str = "native";
pub const CODEX_AGENT_ID: &str = "codex";
pub const AGY_DEFAULT_AGENT_ID: &str = "agy";
pub const AGY_DEFAULT_ACCOUNT_ID: &str = "default";
pub const AGY_ACCOUNTS_NAMESPACE: &str = "web_agy_accounts";
pub const AGY_USAGE_QUOTA_NAMESPACE: &str = "web_agy_usage_quota";
pub const LANE_AGENT_NAMESPACE: &str = "web_lane_agent";

const AGY_CREDENTIAL_OWNER: &str = "runtime:agy";
const AGY_CREDENTIAL_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1";
const AGY_CREDENTIAL_PROVIDER: &str = "antigravity";
const MAX_AGY_ACCOUNTS: usize = 32;
const ACTIVE_LOGIN_TTL: Duration = Duration::from_secs(10 * 60);
const EFFORT_ORDER: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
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
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgyAccountRecord {
    pub id: String,
    #[serde(default)]
    pub label: String,
    pub auth_method: AgyAuthMethod,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gcp_project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gcp_location: Option<String>,
    pub profile_dir: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgyAccountView {
    pub id: String,
    pub agent_id: String,
    pub label: String,
    pub is_default: bool,
    pub auth_method: AgyAuthMethod,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gcp_project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gcp_location: Option<String>,
    pub has_api_key: bool,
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
    pub usage_quota_supported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_quota_unsupported_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_quota: Option<AgyUsageQuotaSnapshot>,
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

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsertAgyAccountInput {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub auth_method: AgyAuthMethod,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub gcp_project: Option<String>,
    #[serde(default)]
    pub gcp_location: Option<String>,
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

struct ManagedAgyRuntime {
    generation: u64,
    account_id: String,
    agent_id: String,
    label: String,
    is_default: bool,
    auth_method: AgyAuthMethod,
    gcp_project: Option<String>,
    gcp_location: Option<String>,
    has_api_key: bool,
    driver_config: AgyDriverConfig,
    runner: Arc<AcpPromptRunner>,
    probe: AgyProbeResult,
    usage_quota: Option<AgyUsageQuotaSnapshot>,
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
    pub default_workspace_root: PathBuf,
    pub preferred_default_agent_id: String,
    pub native_runner: Option<Arc<dyn PromptQueueRunner>>,
    pub native_scheduler: Option<Arc<dyn ScheduleExecutor>>,
    pub action_tools_factory: Option<ads_acp::ActionToolsFactory>,
    pub codex_acp_binary: String,
    pub codex_home: Option<PathBuf>,
    pub codex_probe_timeout: Duration,
    pub agy_binary: String,
    pub agy_probe_timeout: Duration,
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
        Self {
            db,
            state_dir,
            default_workspace_root,
            preferred_default_agent_id,
            native_runner: None,
            native_scheduler: None,
            action_tools_factory: None,
            codex_acp_binary,
            codex_home,
            codex_probe_timeout: probe_timeout,
            agy_binary,
            agy_probe_timeout: probe_timeout,
        }
    }
}

pub struct RuntimeRegistry {
    db: StateDb,
    credentials: UpstreamCredentialStore,
    state_dir: PathBuf,
    default_workspace_root: PathBuf,
    preferred_default_agent_id: String,
    native_runner: Option<Arc<dyn PromptQueueRunner>>,
    native_scheduler: Option<Arc<dyn ScheduleExecutor>>,
    action_tools_factory: Option<ads_acp::ActionToolsFactory>,
    codex_driver_config: CodexDriverConfig,
    codex_runner: Arc<AcpPromptRunner>,
    codex_probe: RwLock<CodexProbeResult>,
    agy_binary: String,
    agy_probe_timeout: Duration,
    next_generation: AtomicU64,
    initial_probe_done: AtomicBool,
    agy_entries: RwLock<BTreeMap<String, ManagedAgyRuntime>>,
    active_logins: Mutex<HashMap<String, ActiveAgyLogin>>,
    mutation_lock: Mutex<()>,
    probe_lock: Mutex<()>,
    usage_query_lock: Mutex<()>,
    ws_hub: RwLock<Option<Arc<WebSocketHub>>>,
}

impl RuntimeRegistry {
    pub fn new(config: RuntimeRegistryConfig) -> Arc<Self> {
        let credentials = UpstreamCredentialStore::for_state_db(config.db.path());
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
            config.action_tools_factory.clone(),
        );
        let mut agy_entries = BTreeMap::new();
        let mut cached_quotas = load_agy_usage_quotas(&config.db).unwrap_or_default();
        let mut generation_seq: u64 = 1;

        // Register host-default `agy` runtime.
        let mut default_cfg = AgyDriverConfig::default()
            .with_id(AGY_DEFAULT_AGENT_ID)
            .with_binary(&config.agy_binary);
        default_cfg.probe_timeout = config.agy_probe_timeout;
        let default_probe = initial_agy_probe_state(&default_cfg, true);
        let default_runner = build_agy_runner(
            config.db.clone(),
            default_cfg.clone(),
            AGY_DEFAULT_AGENT_ID,
            None,
            config.action_tools_factory.clone(),
        );
        let default_gen = generation_seq;
        generation_seq += 1;
        agy_entries.insert(
            AGY_DEFAULT_AGENT_ID.to_string(),
            ManagedAgyRuntime {
                generation: default_gen,
                account_id: AGY_DEFAULT_ACCOUNT_ID.to_string(),
                agent_id: AGY_DEFAULT_AGENT_ID.to_string(),
                label: "Antigravity".to_string(),
                is_default: true,
                auth_method: AgyAuthMethod::OAuthPersonal,
                gcp_project: None,
                gcp_location: None,
                has_api_key: false,
                driver_config: default_cfg,
                runner: default_runner,
                probe: default_probe,
                usage_quota: cached_quotas.remove(AGY_DEFAULT_ACCOUNT_ID),
            },
        );

        // Load persisted isolated `agy` accounts from StateDb.
        if let Ok(records) = load_agy_account_records(&config.db) {
            for record in records {
                let api_key = read_account_api_key(&config.db, &credentials, &record.id);
                let has_api_key = api_key.is_some();
                let driver_cfg = build_isolated_agy_driver_config(
                    &config.agy_binary,
                    config.agy_probe_timeout,
                    &record,
                    api_key,
                );
                let agent_id = agy_agent_id(&record.id);
                let probe = initial_agy_probe_state(&driver_cfg, false);
                let runner = build_agy_runner(
                    config.db.clone(),
                    driver_cfg.clone(),
                    &agent_id,
                    Some(&record.id),
                    config.action_tools_factory.clone(),
                );
                let entry_gen = generation_seq;
                generation_seq += 1;
                let usage_quota = cached_quotas.remove(&record.id);
                agy_entries.insert(
                    agent_id.clone(),
                    ManagedAgyRuntime {
                        generation: entry_gen,
                        account_id: record.id,
                        agent_id,
                        label: record.label,
                        is_default: false,
                        auth_method: record.auth_method,
                        gcp_project: record.gcp_project,
                        gcp_location: record.gcp_location,
                        has_api_key,
                        driver_config: driver_cfg,
                        runner,
                        probe,
                        usage_quota,
                    },
                );
            }
        }

        Arc::new(Self {
            db: config.db,
            credentials,
            state_dir: config.state_dir,
            default_workspace_root: config.default_workspace_root,
            preferred_default_agent_id: config.preferred_default_agent_id,
            native_runner: config.native_runner,
            native_scheduler: config.native_scheduler,
            action_tools_factory: config.action_tools_factory,
            codex_driver_config: codex_cfg,
            codex_runner,
            codex_probe: RwLock::new(codex_initial),
            agy_binary: config.agy_binary,
            agy_probe_timeout: config.agy_probe_timeout,
            next_generation: AtomicU64::new(generation_seq),
            initial_probe_done: AtomicBool::new(false),
            agy_entries: RwLock::new(agy_entries),
            active_logins: Mutex::new(HashMap::new()),
            mutation_lock: Mutex::new(()),
            probe_lock: Mutex::new(()),
            usage_query_lock: Mutex::new(()),
            ws_hub: RwLock::new(None),
        })
    }

    fn alloc_generation(&self) -> u64 {
        self.next_generation.fetch_add(1, Ordering::Relaxed)
    }

    async fn sweep_expired_logins(&self) {
        let expired: Vec<ActiveAgyLogin> = {
            let mut guard = self.active_logins.lock().await;
            let now = Instant::now();
            let expired_keys: Vec<String> = guard
                .iter()
                .filter(|(_, login)| now.duration_since(login.created_at) >= ACTIVE_LOGIN_TTL)
                .map(|(k, _)| k.clone())
                .collect();
            expired_keys
                .into_iter()
                .filter_map(|key| guard.remove(&key))
                .collect()
        };
        for login in expired {
            login.handle.cancel().await;
        }
    }

    pub fn attach_ws_hub(&self, hub: Arc<WebSocketHub>) {
        *self.ws_hub.write().expect("runtime ws hub lock") = Some(hub);
    }

    /// Launches a non-blocking startup probe of `agy` and saved isolated accounts sequentially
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
        *self.codex_probe.write().expect("codex probe lock") = codex_probe;

        let targets: Vec<(String, u64, AgyDriverConfig)> = {
            let entries = self.agy_entries.read().expect("agy entries read lock");
            entries
                .values()
                .map(|entry| {
                    (
                        entry.agent_id.clone(),
                        entry.generation,
                        entry.driver_config.clone(),
                    )
                })
                .collect()
        };

        for (agent_id, captured_generation, driver_config) in targets {
            let probe = probe_agy_runtime(&driver_config, &self.default_workspace_root).await;
            let mut entries = self.agy_entries.write().expect("agy entries write lock");
            if let Some(entry) = entries.get_mut(&agent_id)
                && entry.generation == captured_generation
            {
                entry.probe = probe;
            }
        }

        self.initial_probe_done.store(true, Ordering::Release);
        self.broadcast_agents_snapshot();
    }

    pub fn list_agents(&self) -> Vec<RuntimeAgentDescriptor> {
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
            });
        }
        {
            let codex_probe = self.codex_probe.read().expect("codex probe lock");
            let ready = codex_probe.status == CodexProbeStatus::Ready;
            agents.push(RuntimeAgentDescriptor {
                id: CODEX_AGENT_ID.to_string(),
                name: "Codex".to_string(),
                kind: "codex".to_string(),
                ready,
                error: describe_codex_probe_error(&codex_probe),
                account_id: None,
                auth_method: ready.then(|| codex_probe.auth_method.clone()).flatten(),
                version: codex_probe.version.clone(),
                account_email: ready.then(|| codex_probe.account_email.clone()).flatten(),
                tier: None,
            });
        }

        let agy_entries = self.agy_entries.read().expect("agy entries read lock");
        // Emit host-default `agy` first, followed by isolated `agy:<account_id>` entries.
        if let Some(default_entry) = agy_entries.get(AGY_DEFAULT_AGENT_ID) {
            agents.push(entry_to_descriptor(default_entry));
        }
        for (agent_id, entry) in agy_entries.iter() {
            if agent_id == AGY_DEFAULT_AGENT_ID {
                continue;
            }
            agents.push(entry_to_descriptor(entry));
        }
        agents
    }

    pub fn default_active_agent_id(&self) -> String {
        let agents = self.list_agents();
        if agents
            .iter()
            .any(|agent| agent.id == self.preferred_default_agent_id && agent.ready)
        {
            return self.preferred_default_agent_id.clone();
        }
        if let Some(first_ready) = agents.iter().find(|agent| agent.ready) {
            return first_ready.id.clone();
        }
        self.preferred_default_agent_id.clone()
    }

    pub fn resolve_active_agent_for_lane(&self, logical_history_key: &str) -> String {
        if let Ok(Some(saved)) = load_lane_agent(&self.db, logical_history_key)
            && self.is_agent_ready(&saved).is_ok()
        {
            return saved;
        }
        self.default_active_agent_id()
    }

    fn resolve_role_profile_active_agent(
        &self,
        connection: &rusqlite::Connection,
        profile: &RoleProfile,
    ) -> Option<String> {
        if let Some(saved_agent) = profile
            .agent_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            if self.is_agent_ready(saved_agent).is_ok() {
                return Some(saved_agent.to_string());
            }
            // Explicit role runtime is currently unavailable/probing: never
            // silently substitute a stale per-lane preference or another ACP account.
            return Some(self.default_active_agent_id());
        }
        let model_ref = profile.model_id.trim();
        if !model_ref.is_empty() && !is_legacy_seeded_role_model(model_ref) {
            if let Ok(Some(acp_agent)) = self.resolve_reviewer_acp_agent(model_ref)
                && self.is_agent_ready(&acp_agent).is_ok()
            {
                return Some(acp_agent);
            }
            if let Ok(Some(saved_model)) = find_model_config_for_reference(connection, model_ref)
                && matches!(
                    classify_db_model_for_reviewer(&saved_model),
                    ReviewerModelRoute::Native
                )
                && self.is_agent_ready(NATIVE_AGENT_ID).is_ok()
            {
                return Some(NATIVE_AGENT_ID.to_string());
            }
        }
        None
    }

    pub fn resolve_active_agent_for_namespace(
        &self,
        lane_namespace: &str,
        logical_history_key: &str,
    ) -> String {
        if lane_namespace.trim() == WEB_ACTIONS_NAMESPACE {
            if let Ok(connection) = self.db.connect()
                && let Ok(Some(profile)) = get_default_role_profile(&connection, ROLE_REVIEWER)
            {
                if let Some(agent) = self.resolve_role_profile_active_agent(&connection, &profile) {
                    return agent;
                }
                if let Ok(Some(saved_lane)) = load_lane_agent(&self.db, logical_history_key)
                    && self.is_agent_ready(&saved_lane).is_ok()
                {
                    return saved_lane;
                }
            }
            return self.resolve_active_agent_for_lane(logical_history_key);
        }

        // Acopilot lanes allow per-project/lane runtime overrides: honor an explicit ready
        // `web_lane_agent` first, then fall back to the default `ROLE_ACOPILOT` profile.
        if let Ok(Some(saved_lane)) = load_lane_agent(&self.db, logical_history_key)
            && self.is_agent_ready(&saved_lane).is_ok()
        {
            return saved_lane;
        }
        if let Ok(connection) = self.db.connect()
            && let Ok(Some(profile)) = get_default_role_profile(&connection, ROLE_ACOPILOT)
            && profile.is_enabled != 0
            && let Some(agent) = self.resolve_role_profile_active_agent(&connection, &profile)
        {
            return agent;
        }
        self.default_active_agent_id()
    }

    pub fn save_lane_agent(&self, logical_history_key: &str, agent_id: &str) -> StateResult<()> {
        save_lane_agent(&self.db, logical_history_key, agent_id)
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
                && matches!(
                    classify_db_model_for_reviewer(&model),
                    ReviewerModelRoute::Acp(ref rt) if rt == CODEX_AGENT_ID
                )
            {
                let label = display_name_for_model(&model);
                return Ok(Some((model.id, label)));
            }
            return Ok(None);
        }

        if target == AGY_DEFAULT_AGENT_ID || target.starts_with("agy:") {
            let codex_models = self.discovered_codex_models(&combined_existing);
            for model in &codex_models {
                combined_existing.insert(model.id.clone());
                combined_existing.insert(model.model_id.clone());
            }
            if let Some(resolved_model_id) = self.resolve_acp_model_for_agent(target, trimmed) {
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

        if target == AGY_DEFAULT_AGENT_ID || target.starts_with("agy:") {
            let first_value = {
                let entries = self.agy_entries.read().expect("agy entries read lock");
                entries
                    .get(target)
                    .filter(|entry| entry.probe.status == AgyProbeStatus::Ready)
                    .and_then(|entry| {
                        entry
                            .probe
                            .models
                            .iter()
                            .map(|opt| opt.value.trim())
                            .find(|value| !value.is_empty())
                            .map(str::to_string)
                    })
            };
            if let Some(value) = first_value {
                return self.resolve_catalog_model_for_agent(connection, target, &value);
            }
        }

        Ok(None)
    }

    /// Synchronizes the default Reviewer role profile (`role_profiles` + `role_profile_agent`)
    /// with an Actions lane runtime/model/effort selection.
    pub fn sync_reviewer_profile_selection(
        &self,
        agent_id: &str,
        requested_model: Option<&str>,
        requested_effort: Option<&str>,
        strict_model: bool,
    ) -> Result<(RoleProfile, Option<String>), String> {
        let target_agent = agent_id.trim();
        self.is_agent_ready(target_agent)?;

        let mut connection = self.db.connect().map_err(|error| error.to_string())?;
        initialize_model_services(&connection).map_err(|error| error.to_string())?;
        let existing = get_default_role_profile(&connection, ROLE_REVIEWER)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "Reviewer role profile not found.".to_string())?;

        let requested_model = requested_model
            .map(str::trim)
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("auto"));

        let (next_model_id, display_name) = if let Some(candidate) = requested_model {
            match self
                .resolve_catalog_model_for_agent(&connection, target_agent, candidate)
                .map_err(|error| error.to_string())?
            {
                Some((id, label)) => (id, Some(label)),
                None if strict_model => {
                    return Err(format!(
                        "Model '{candidate}' is not available for runtime '{target_agent}'."
                    ));
                }
                None => self
                    .reconcile_model_for_agent(&connection, target_agent, &existing.model_id)
                    .map_err(|error| error.to_string())?,
            }
        } else {
            self.reconcile_model_for_agent(&connection, target_agent, &existing.model_id)
                .map_err(|error| error.to_string())?
        };

        let next_effort = match requested_effort
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(raw) => {
                let normalized = raw.to_ascii_lowercase();
                if REASONING_EFFORTS.contains(&normalized.as_str()) {
                    normalized
                } else if strict_model {
                    return Err(format!("Unsupported reasoning effort '{raw}'."));
                } else {
                    existing.reasoning_effort.clone()
                }
            }
            None => existing.reasoning_effort.clone(),
        };

        let saved = save_role_profile_with_agent(
            &mut connection,
            SaveRoleProfile {
                id: &existing.id,
                role: &existing.role,
                name: &existing.name,
                model_id: &next_model_id,
                reasoning_effort: &next_effort,
                system_prompt: &existing.system_prompt,
                is_enabled: existing.is_enabled != 0,
                is_default: existing.is_default != 0,
            },
            Some(Some(target_agent)),
            now_unix_millis(),
        )
        .map_err(|error| error.to_string())?;

        Ok((saved, display_name))
    }

    fn reconcile_model_for_agent(
        &self,
        connection: &rusqlite::Connection,
        agent_id: &str,
        existing_model_id: &str,
    ) -> StateResult<(String, Option<String>)> {
        if let Some((id, label)) =
            self.resolve_catalog_model_for_agent(connection, agent_id, existing_model_id)?
        {
            return Ok((id, Some(label)));
        }
        if let Some((id, label)) = self.default_catalog_model_for_agent(connection, agent_id)? {
            return Ok((id, Some(label)));
        }
        Ok((existing_model_id.to_string(), None))
    }

    /// Computes `(active_agent_id, effective_model, effective_reasoning_effort)` for a
    /// default role profile (`ROLE_REVIEWER` or `ROLE_ACOPILOT`).
    pub fn resolve_effective_role_state(
        &self,
        connection: &rusqlite::Connection,
        role: &str,
    ) -> (String, Option<String>, Option<String>) {
        let Ok(Some(profile)) = get_default_role_profile(connection, role) else {
            return (self.default_active_agent_id(), None, None);
        };
        let explicit_agent = profile
            .agent_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let active_agent_id = match explicit_agent {
            Some(agent) => {
                if self.is_agent_ready(agent).is_ok() {
                    agent.to_string()
                } else {
                    // Explicit role runtime is unavailable/probing: do not silently
                    // substitute another ACP account (such as host-default `agy`).
                    return (self.default_active_agent_id(), None, None);
                }
            }
            None => {
                let model_ref = profile.model_id.trim();
                let inferred = if model_ref.is_empty() || is_legacy_seeded_role_model(model_ref) {
                    None
                } else {
                    self.infer_role_agent_for_model(model_ref, None)
                        .ok()
                        .filter(|agent| self.is_agent_ready(agent).is_ok())
                };
                inferred.unwrap_or_else(|| self.default_active_agent_id())
            }
        };

        if profile.is_enabled == 0 || profile.model_id.trim().is_empty() {
            return (active_agent_id, None, None);
        }

        let effective_model = self
            .resolve_catalog_model_for_agent(connection, &active_agent_id, &profile.model_id)
            .ok()
            .flatten()
            .map(|(id, _)| id)
            .or_else(|| {
                if active_agent_id == NATIVE_AGENT_ID {
                    resolve_conversation_model(connection, profile.model_id.trim())
                        .ok()
                        .map(|model| model.id)
                } else {
                    let trimmed = profile.model_id.trim();
                    let is_native_db_model = find_model_config_for_reference(connection, trimmed)
                        .ok()
                        .flatten()
                        .is_some_and(|model| Self::is_native_compatible_model(&model));
                    (!trimmed.is_empty() && !is_native_db_model).then(|| trimmed.to_string())
                }
            });
        let effective_effort = if profile.reasoning_effort.trim().is_empty() {
            Some("high".to_string())
        } else {
            Some(profile.reasoning_effort.trim().to_string())
        };
        (active_agent_id, effective_model, effective_effort)
    }

    /// Computes `(active_agent_id, effective_model, effective_reasoning_effort)` for the
    /// default Reviewer role profile so Actions lane frames and Settings stay consistent.
    pub fn resolve_effective_reviewer_state(
        &self,
        connection: &rusqlite::Connection,
    ) -> (String, Option<String>, Option<String>) {
        self.resolve_effective_role_state(connection, ROLE_REVIEWER)
    }

    /// Resolves `(effective_model, effective_reasoning_effort)` for an Acopilot lane,
    /// honoring an explicit ready per-lane `web_lane_agent` override when present and
    /// falling back to the `ROLE_ACOPILOT` profile otherwise.
    pub fn resolve_effective_acopilot_model_for_lane(
        &self,
        connection: &rusqlite::Connection,
        logical_history_key: &str,
    ) -> (Option<String>, Option<String>) {
        let lane_override = load_lane_agent(&self.db, logical_history_key)
            .ok()
            .flatten()
            .filter(|agent| self.is_agent_ready(agent).is_ok());
        let Some(lane_agent) = lane_override else {
            let (_, model, effort) = self.resolve_effective_role_state(connection, ROLE_ACOPILOT);
            return (model, effort);
        };

        let Ok(Some(profile)) = get_default_role_profile(connection, ROLE_ACOPILOT) else {
            return (None, None);
        };
        if profile.is_enabled == 0 {
            return (None, None);
        }
        let effective_effort = if profile.reasoning_effort.trim().is_empty() {
            Some("high".to_string())
        } else {
            Some(profile.reasoning_effort.trim().to_string())
        };
        let effective_model = if !profile.model_id.trim().is_empty() {
            self.resolve_catalog_model_for_agent(connection, &lane_agent, &profile.model_id)
                .ok()
                .flatten()
                .map(|(id, _)| id)
                .or_else(|| {
                    if lane_agent == NATIVE_AGENT_ID {
                        resolve_conversation_model(connection, profile.model_id.trim())
                            .ok()
                            .filter(Self::is_native_compatible_model)
                            .map(|model| model.id)
                    } else {
                        None
                    }
                })
        } else {
            None
        }
        .or_else(|| {
            self.default_catalog_model_for_agent(connection, &lane_agent)
                .ok()
                .flatten()
                .map(|(id, _)| id)
        });
        (effective_model, effective_effort)
    }

    pub fn is_agent_ready(&self, agent_id: &str) -> Result<(), String> {
        let target = agent_id.trim();
        if target.is_empty() {
            return Err("Agent ID is required.".to_string());
        }
        let agents = self.list_agents();
        let Some(agent) = agents.into_iter().find(|entry| entry.id == target) else {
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

    pub fn is_acp_agent_id(agent_id: &str) -> bool {
        let trimmed = agent_id.trim();
        trimmed == CODEX_AGENT_ID || trimmed == AGY_DEFAULT_AGENT_ID || trimmed.starts_with("agy:")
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
                if rt == CODEX_AGENT_ID || rt == AGY_DEFAULT_AGENT_ID || rt.starts_with("agy:") {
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
            let probe = self.codex_probe.read().expect("codex probe lock");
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
        if target == AGY_DEFAULT_AGENT_ID || target.starts_with("agy:") {
            let stripped = trimmed.strip_prefix("agy:").unwrap_or(trimmed).trim();
            if stripped.is_empty() {
                return None;
            }
            let entries = self.agy_entries.read().expect("agy entries read lock");
            let entry = entries.get(target)?;
            if entry.probe.status != AgyProbeStatus::Ready {
                return None;
            }
            if let Some(option) = entry.probe.models.iter().find(|option| {
                option.value.trim().eq_ignore_ascii_case(stripped)
                    || option.name.trim().eq_ignore_ascii_case(stripped)
            }) {
                return Some(option.value.trim().to_string());
            }
            let mut families: Vec<&str> = entry
                .probe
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
                    || entry
                        .probe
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

    #[cfg(test)]
    pub(crate) fn seed_ready_agy_models_for_test(&self, agent_id: &str, models: &[&str]) {
        let mut entries = self.agy_entries.write().expect("agy entries write lock");
        if let Some(entry) = entries.get_mut(agent_id) {
            entry.probe.status = AgyProbeStatus::Ready;
            entry.probe.models = models
                .iter()
                .map(|value| ads_acp::ConfigOptionValue {
                    value: (*value).to_string(),
                    name: (*value).to_string(),
                    description: None,
                })
                .collect();
            entry.probe.thought_levels = ["low", "medium", "high", "xhigh"]
                .iter()
                .map(|value| ads_acp::ConfigOptionValue {
                    value: (*value).to_string(),
                    name: (*value).to_string(),
                    description: None,
                })
                .collect();
            return;
        }
        if let Some(account_id) = agent_id.strip_prefix("agy:") {
            let record = AgyAccountRecord {
                id: account_id.to_string(),
                label: account_id.to_string(),
                auth_method: AgyAuthMethod::OAuthPersonal,
                gcp_project: None,
                gcp_location: None,
                profile_dir: resolve_agy_profile_dir(&self.state_dir, account_id)
                    .to_string_lossy()
                    .to_string(),
                created_at: now_unix_millis(),
                updated_at: now_unix_millis(),
            };
            let driver_cfg = build_isolated_agy_driver_config(
                &self.agy_binary,
                self.agy_probe_timeout,
                &record,
                None,
            );
            let runner = build_agy_runner(
                self.db.clone(),
                driver_cfg.clone(),
                agent_id,
                Some(account_id),
                self.action_tools_factory.clone(),
            );
            let mut probe = initial_agy_probe_state(&driver_cfg, false);
            probe.status = AgyProbeStatus::Ready;
            probe.models = models
                .iter()
                .map(|value| ads_acp::ConfigOptionValue {
                    value: (*value).to_string(),
                    name: (*value).to_string(),
                    description: None,
                })
                .collect();
            probe.thought_levels = ["low", "medium", "high", "xhigh"]
                .iter()
                .map(|value| ads_acp::ConfigOptionValue {
                    value: (*value).to_string(),
                    name: (*value).to_string(),
                    description: None,
                })
                .collect();
            let generation = self.alloc_generation();
            entries.insert(
                agent_id.to_string(),
                ManagedAgyRuntime {
                    generation,
                    account_id: account_id.to_string(),
                    agent_id: agent_id.to_string(),
                    label: account_id.to_string(),
                    is_default: false,
                    auth_method: AgyAuthMethod::OAuthPersonal,
                    gcp_project: None,
                    gcp_location: None,
                    has_api_key: false,
                    driver_config: driver_cfg,
                    runner,
                    probe,
                    usage_quota: None,
                },
            );
        }
    }

    #[cfg(test)]
    pub(crate) fn seed_ready_codex_models_for_test(&self, models: &[&str]) {
        let mut probe = self.codex_probe.write().expect("codex probe lock");
        probe.status = CodexProbeStatus::Ready;
        probe.models = models
            .iter()
            .map(|value| ads_acp::ConfigOptionValue {
                value: (*value).to_string(),
                name: (*value).to_string(),
                description: None,
            })
            .collect();
        probe.thought_levels = ["low", "medium", "high", "xhigh"]
            .iter()
            .map(|value| ads_acp::ConfigOptionValue {
                value: (*value).to_string(),
                name: (*value).to_string(),
                description: None,
            })
            .collect();
    }

    pub fn is_codex_ready(&self) -> bool {
        self.codex_probe.read().expect("codex probe lock").status == CodexProbeStatus::Ready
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
        let entries = self.agy_entries.read().expect("agy entries read lock");
        let Some(entry) = entries.get(target) else {
            return Err(format!("Unknown runtime agent '{target}'."));
        };
        if entry.probe.status != AgyProbeStatus::Ready {
            return Err(describe_agy_probe_error(&entry.probe)
                .unwrap_or_else(|| format!("Antigravity runtime '{target}' is not ready.")));
        }
        Ok(Arc::clone(&entry.runner) as Arc<dyn PromptQueueRunner>)
    }

    pub fn any_runner_for_reconcile(&self, agent_id: &str) -> Option<Arc<dyn PromptQueueRunner>> {
        if agent_id == NATIVE_AGENT_ID {
            return self.native_runner.clone();
        }
        if agent_id == CODEX_AGENT_ID {
            return Some(Arc::clone(&self.codex_runner) as Arc<dyn PromptQueueRunner>);
        }
        if let Some(entry) = self
            .agy_entries
            .read()
            .expect("agy entries read lock")
            .get(agent_id)
        {
            return Some(Arc::clone(&entry.runner) as Arc<dyn PromptQueueRunner>);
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
        if let Some(entry) = self
            .agy_entries
            .read()
            .expect("agy entries read lock")
            .get(&target)
            && entry.probe.status == AgyProbeStatus::Ready
        {
            return Some(Arc::clone(&entry.runner) as Arc<dyn ScheduleExecutor>);
        }
        self.native_scheduler.clone().or_else(|| {
            self.is_codex_ready()
                .then(|| Arc::clone(&self.codex_runner) as Arc<dyn ScheduleExecutor>)
        })
    }

    /// Synthesizes live `ModelConfig` entries for all discovered models on ready ACP runtimes
    /// (`codex` and `agy*`).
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
        let probe = self.codex_probe.read().expect("codex probe lock");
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

    /// Synthesizes live `ModelConfig` entries for all discovered models on ready `agy*` runtimes.
    pub fn discovered_agy_models(&self, existing_ids: &HashSet<String>) -> Vec<ModelConfig> {
        struct AggregatedModel {
            model_id: String,
            display_name: String,
            allowed_agents: Vec<String>,
            efforts: HashSet<String>,
        }

        let entries = self.agy_entries.read().expect("agy entries read lock");
        let mut ordered_keys: Vec<String> = Vec::new();
        if entries.contains_key(AGY_DEFAULT_AGENT_ID) {
            ordered_keys.push(AGY_DEFAULT_AGENT_ID.to_string());
        }
        for key in entries.keys() {
            if key != AGY_DEFAULT_AGENT_ID {
                ordered_keys.push(key.clone());
            }
        }

        let mut model_order: Vec<String> = Vec::new();
        let mut by_model_id: HashMap<String, AggregatedModel> = HashMap::new();
        for agent_id in ordered_keys {
            let Some(entry) = entries.get(&agent_id) else {
                continue;
            };
            if entry.probe.status != AgyProbeStatus::Ready {
                continue;
            }
            let agent_efforts: Vec<String> = entry
                .probe
                .thought_levels
                .iter()
                .map(|opt| opt.value.trim().to_ascii_lowercase())
                .filter(|value| !value.is_empty())
                .collect();

            for model in &entry.probe.models {
                let value = model.value.trim();
                if value.is_empty() {
                    continue;
                }
                let display_name = if model.name.trim().is_empty() {
                    value.to_string()
                } else {
                    model.name.trim().to_string()
                };
                if let Some(existing) = by_model_id.get_mut(value) {
                    if !existing.allowed_agents.contains(&agent_id) {
                        existing.allowed_agents.push(agent_id.clone());
                    }
                    for effort in &agent_efforts {
                        existing.efforts.insert(effort.clone());
                    }
                } else {
                    model_order.push(value.to_string());
                    let mut efforts = HashSet::new();
                    for effort in &agent_efforts {
                        efforts.insert(effort.clone());
                    }
                    by_model_id.insert(
                        value.to_string(),
                        AggregatedModel {
                            model_id: value.to_string(),
                            display_name,
                            allowed_agents: vec![agent_id.clone()],
                            efforts,
                        },
                    );
                }
            }
        }

        let mut results = Vec::with_capacity(model_order.len());
        for (index, key) in model_order.into_iter().enumerate() {
            let Some(item) = by_model_id.remove(&key) else {
                continue;
            };
            let mut efforts: Vec<String> = item.efforts.into_iter().collect();
            efforts.sort_by_key(|effort| {
                EFFORT_ORDER
                    .iter()
                    .position(|candidate| candidate == effort)
                    .unwrap_or(EFFORT_ORDER.len())
            });
            let id = if existing_ids.contains(&item.model_id) {
                format!("agy:{}", item.model_id)
            } else {
                item.model_id.clone()
            };
            let mut cfg = serde_json::Map::new();
            cfg.insert("allowedAgents".to_string(), json!(item.allowed_agents));
            if !efforts.is_empty() {
                cfg.insert("reasoningEfforts".to_string(), json!(efforts));
            }
            cfg.insert("runtime".to_string(), json!("agy"));
            results.push(ModelConfig {
                id,
                model_id: item.model_id,
                display_name: item.display_name,
                provider: "antigravity".to_string(),
                provider_id: None,
                is_enabled: true,
                is_default: index == 0,
                config_json: Some(Value::Object(cfg)),
                updated_at: Some(now_unix_millis()),
            });
        }
        results
    }

    pub async fn list_agy_accounts(&self) -> Vec<AgyAccountView> {
        self.sweep_expired_logins().await;
        let pending_urls: HashMap<String, String> = {
            let logins = self.active_logins.lock().await;
            logins
                .iter()
                .map(|(account_id, active)| (account_id.clone(), active.authorization_url.clone()))
                .collect()
        };
        let entries = self.agy_entries.read().expect("agy entries read lock");
        let mut views = Vec::with_capacity(entries.len());
        if let Some(default_entry) = entries.get(AGY_DEFAULT_AGENT_ID) {
            views.push(entry_to_account_view(
                default_entry,
                pending_urls.get(AGY_DEFAULT_ACCOUNT_ID).cloned(),
            ));
        }
        for (agent_id, entry) in entries.iter() {
            if agent_id == AGY_DEFAULT_AGENT_ID {
                continue;
            }
            views.push(entry_to_account_view(
                entry,
                pending_urls.get(&entry.account_id).cloned(),
            ));
        }
        views
    }

    pub async fn create_or_update_agy_account(
        &self,
        input: UpsertAgyAccountInput,
    ) -> Result<AgyAccountView, RuntimeApiError> {
        let label_input = match input.label {
            Some(raw) => {
                let trimmed = raw.trim().to_string();
                if trimmed.chars().count() > 80 {
                    return Err(RuntimeApiError::BadRequest(
                        "Account label must be 80 characters or fewer.".to_string(),
                    ));
                }
                Some(trimmed)
            }
            None => None,
        };
        let requested_id = match input.id.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            Some(raw) => Some(validate_account_id(raw)?),
            None => None,
        };
        if let Some(ref id) = requested_id
            && is_reserved_account_id(id)
        {
            return Err(RuntimeApiError::BadRequest(format!(
                "Account ID '{id}' is reserved for the host Antigravity profile."
            )));
        }

        let gcp_project = input
            .gcp_project
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        let gcp_location = input
            .gcp_location
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        let submitted_api_key = input
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        let auth_method = input.auth_method;

        let (account_id, agent_id, generation, driver_config, old_runner) = {
            let _mutation = self.mutation_lock.lock().await;
            let db = self.db.clone();
            let credentials = self.credentials.clone();
            let state_dir = self.state_dir.clone();
            let label_for_db = label_input.clone();
            let gcp_project_for_db = gcp_project.clone();
            let gcp_location_for_db = gcp_location.clone();
            let submitted_for_db = submitted_api_key.clone();

            let (account_id, record, effective_api_key, auth_changed) =
                tokio::task::spawn_blocking(move || -> Result<_, RuntimeApiError> {
                    let account_id = match requested_id {
                        Some(id) => id,
                        None => {
                            let id_seed = label_for_db
                                .as_deref()
                                .filter(|value| !value.is_empty())
                                .or(gcp_project_for_db.as_deref())
                                .unwrap_or("");
                            derive_unique_account_id(&db, id_seed)?
                        }
                    };
                    let existing_records = load_agy_account_records(&db)?;
                    let existing = existing_records
                        .iter()
                        .find(|r| r.id == account_id)
                        .cloned();
                    if existing.is_none() && existing_records.len() >= MAX_AGY_ACCOUNTS {
                        return Err(RuntimeApiError::BadRequest(format!(
                            "Maximum of {MAX_AGY_ACCOUNTS} Antigravity accounts reached."
                        )));
                    }

                    let existing_api_key = read_account_api_key(&db, &credentials, &account_id);
                    let effective_api_key = match auth_method {
                        AgyAuthMethod::GeminiApiKey | AgyAuthMethod::AgentPlatform => {
                            submitted_for_db.clone().or(existing_api_key)
                        }
                        AgyAuthMethod::OAuthPersonal | AgyAuthMethod::OAuthBusiness => None,
                    };

                    let auth_cfg = AgyAuthConfig {
                        method: auth_method,
                        api_key: effective_api_key.clone(),
                        gcp_project: gcp_project_for_db.clone(),
                        gcp_location: gcp_location_for_db.clone(),
                    };
                    auth_cfg.validate().map_err(RuntimeApiError::BadRequest)?;

                    let now = now_unix_millis();
                    let profile_dir = resolve_agy_profile_dir(&state_dir, &account_id);
                    let resolved_label = match label_for_db {
                        Some(explicit) => explicit,
                        None => existing
                            .as_ref()
                            .map_or_else(String::new, |r| r.label.clone()),
                    };
                    let record = AgyAccountRecord {
                        id: account_id.clone(),
                        label: resolved_label,
                        auth_method,
                        gcp_project: gcp_project_for_db,
                        gcp_location: gcp_location_for_db,
                        profile_dir: profile_dir.to_string_lossy().to_string(),
                        created_at: existing.as_ref().map_or(now, |r| r.created_at),
                        updated_at: now,
                    };

                    // Persist API key encrypted via UpstreamCredentialStore (never plaintext in kv_state or settings.json).
                    let connection = db.connect()?;
                    let cred_profile = agy_credential_profile(&account_id);
                    match auth_method {
                        AgyAuthMethod::GeminiApiKey | AgyAuthMethod::AgentPlatform => {
                            if let Some(new_key) = submitted_for_db.as_deref() {
                                credentials.save(
                                    &connection,
                                    AGY_CREDENTIAL_OWNER,
                                    &UpstreamCredentials {
                                        base_url: AGY_CREDENTIAL_BASE_URL.to_string(),
                                        provider: AGY_CREDENTIAL_PROVIDER.to_string(),
                                        api_key: new_key.to_string(),
                                    },
                                    Some(&cred_profile),
                                )?;
                            }
                        }
                        AgyAuthMethod::OAuthPersonal | AgyAuthMethod::OAuthBusiness => {
                            let _ = credentials.delete(
                                &connection,
                                AGY_CREDENTIAL_OWNER,
                                Some(&cred_profile),
                            );
                        }
                    }
                    let auth_changed = existing.as_ref().is_some_and(|prev| {
                        prev.auth_method != auth_method
                            || prev.gcp_project != record.gcp_project
                            || prev.gcp_location != record.gcp_location
                    }) || submitted_for_db.is_some();
                    save_agy_account_record(&db, &record)?;
                    if auth_changed {
                        delete_agy_usage_quota(&db, &account_id)?;
                    }
                    Ok((account_id, record, effective_api_key, auth_changed))
                })
                .await
                .map_err(|error| RuntimeApiError::Internal(error.to_string()))??;

            if let Some(active) = self.active_logins.lock().await.remove(&account_id) {
                active.handle.cancel().await;
            }

            let agent_id = agy_agent_id(&account_id);
            let driver_config = build_isolated_agy_driver_config(
                &self.agy_binary,
                self.agy_probe_timeout,
                &record,
                effective_api_key.clone(),
            );
            let runner = build_agy_runner(
                self.db.clone(),
                driver_config.clone(),
                &agent_id,
                Some(&account_id),
                self.action_tools_factory.clone(),
            );
            let mut initial = initial_agy_probe_state(&driver_config, false);
            if auth_method.uses_browser() && initial.status != AgyProbeStatus::BinaryNotFound {
                initial.status = AgyProbeStatus::AuthenticationRequired;
                initial.message =
                    Some("Sign in required for this Antigravity account.".to_string());
            }

            let generation = self.alloc_generation();
            let old_runner = {
                let mut entries = self.agy_entries.write().expect("agy entries write lock");
                let preserved_usage_quota = (!auth_changed)
                    .then(|| {
                        entries
                            .get(&agent_id)
                            .and_then(|old| old.usage_quota.clone())
                    })
                    .flatten();
                entries
                    .insert(
                        agent_id.clone(),
                        ManagedAgyRuntime {
                            generation,
                            account_id: account_id.clone(),
                            agent_id: agent_id.clone(),
                            label: record.label.clone(),
                            is_default: false,
                            auth_method: record.auth_method,
                            gcp_project: record.gcp_project.clone(),
                            gcp_location: record.gcp_location.clone(),
                            has_api_key: effective_api_key.is_some(),
                            driver_config: driver_config.clone(),
                            runner,
                            probe: initial,
                            usage_quota: preserved_usage_quota,
                        },
                    )
                    .map(|old| old.runner)
            };
            (account_id, agent_id, generation, driver_config, old_runner)
        };

        if let Some(old_runner) = old_runner {
            old_runner.shutdown().await;
        }

        if !auth_method.uses_browser() {
            let probe = {
                let _guard = self.probe_lock.lock().await;
                probe_agy_runtime(&driver_config, &self.default_workspace_root).await
            };
            let mut entries = self.agy_entries.write().expect("agy entries write lock");
            if let Some(entry) = entries.get_mut(&agent_id)
                && entry.generation == generation
            {
                entry.probe = probe;
            }
        }

        self.broadcast_agents_snapshot();
        self.account_view_by_id(&account_id).await
    }

    pub async fn delete_agy_account(&self, account_id: &str) -> Result<bool, RuntimeApiError> {
        let account_id = validate_account_id(account_id)?;
        if is_reserved_account_id(&account_id) {
            return Err(RuntimeApiError::BadRequest(
                "Cannot delete the built-in default Antigravity profile.".to_string(),
            ));
        }

        let _mutation = self.mutation_lock.lock().await;
        if let Some(active) = self.active_logins.lock().await.remove(&account_id) {
            active.handle.cancel().await;
        }

        let agent_id = agy_agent_id(&account_id);
        let removed_entry = self
            .agy_entries
            .write()
            .expect("agy entries write lock")
            .remove(&agent_id);
        if let Some(entry) = removed_entry {
            entry.runner.shutdown().await;
        }

        let db = self.db.clone();
        let credentials = self.credentials.clone();
        let state_dir = self.state_dir.clone();
        let id_for_db = account_id.clone();
        let deleted_record =
            tokio::task::spawn_blocking(move || -> Result<bool, RuntimeApiError> {
                let deleted_record = delete_agy_account_record(&db, &id_for_db)?;
                delete_agy_usage_quota(&db, &id_for_db)?;
                let connection = db.connect()?;
                let _ = credentials.delete(
                    &connection,
                    AGY_CREDENTIAL_OWNER,
                    Some(&agy_credential_profile(&id_for_db)),
                );
                let profile_dir = resolve_agy_profile_dir(&state_dir, &id_for_db);
                let providers_root = state_dir.join("providers").join("agy");
                if profile_dir.starts_with(&providers_root) && profile_dir.exists() {
                    let _ = fs::remove_dir_all(&profile_dir);
                }
                Ok(deleted_record)
            })
            .await
            .map_err(|error| RuntimeApiError::Internal(error.to_string()))??;

        self.broadcast_agents_snapshot();
        Ok(deleted_record)
    }

    pub async fn start_agy_account_login(
        &self,
        account_id: &str,
    ) -> Result<AgyLoginStartView, RuntimeApiError> {
        self.sweep_expired_logins().await;
        let account_id = normalize_target_account_id(account_id)?;
        let (agent_id, captured_generation, driver_config, uses_browser) = {
            let entries = self.agy_entries.read().expect("agy entries read lock");
            let entry = find_entry_by_account_id(&entries, &account_id).ok_or_else(|| {
                RuntimeApiError::NotFound(format!("Unknown Antigravity account '{account_id}'."))
            })?;
            (
                entry.agent_id.clone(),
                entry.generation,
                entry.driver_config.clone(),
                entry.auth_method.uses_browser(),
            )
        };
        if !uses_browser {
            return Err(RuntimeApiError::BadRequest(
                "Interactive Google OAuth login is only used for OAuth accounts.".to_string(),
            ));
        }

        // Cancel any previous login flow for this account before spawning a fresh one.
        if let Some(previous) = self.active_logins.lock().await.remove(&account_id) {
            previous.handle.cancel().await;
        }

        let handle = start_agy_login(&driver_config, &HashMap::new())
            .await
            .map_err(|error| {
                eprintln!("[ads-http] agy login startup failed for {account_id}: {error}");
                RuntimeApiError::Unavailable(
                    "Unable to start Antigravity sign-in flow. Ensure 'agy' CLI is installed and reachable."
                        .to_string(),
                )
            })?;
        let auth = handle.authorization().clone();
        let flow_id = format!("agy-login-{}", uuid::Uuid::new_v4().simple());

        let still_valid = {
            let entries = self.agy_entries.read().expect("agy entries read lock");
            entries
                .get(&agent_id)
                .is_some_and(|entry| entry.generation == captured_generation)
        };
        if !still_valid {
            handle.cancel().await;
            return Err(RuntimeApiError::Conflict(
                "Account changed or was removed while starting sign-in. Please try again."
                    .to_string(),
            ));
        }

        let replaced = self.active_logins.lock().await.insert(
            account_id.clone(),
            ActiveAgyLogin {
                authorization_url: auth.authorization_url.clone(),
                created_at: Instant::now(),
                handle,
            },
        );
        if let Some(previous) = replaced {
            previous.handle.cancel().await;
        }

        Ok(AgyLoginStartView {
            account_id,
            agent_id,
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
        let account_id = normalize_target_account_id(account_id)?;
        let code = code.trim();
        if code.is_empty() {
            return Err(RuntimeApiError::BadRequest(
                "Authorization code or callback URL is required.".to_string(),
            ));
        }

        let mut active = {
            let mut logins = self.active_logins.lock().await;
            let Some(existing) = logins.get(&account_id) else {
                return Err(RuntimeApiError::BadRequest(
                    "No active sign-in flow for this account. Start sign-in first.".to_string(),
                ));
            };
            if validate_agy_login_response(existing.handle.authorization(), code).is_none() {
                return Err(RuntimeApiError::BadRequest(
                    "Invalid authorization code or callback URL. Check the value and try again."
                        .to_string(),
                ));
            }
            logins
                .remove(&account_id)
                .expect("validated active login entry")
        };

        if let Err(error) = active.handle.submit_response(code).await {
            return Err(RuntimeApiError::BadRequest(error.to_string()));
        }

        // Re-authenticating may bind a different identity; drop any prior cached quota snapshot.
        self.clear_agy_usage_quota_cache(&account_id).await?;
        self.refresh_agy_account(&account_id).await
    }

    pub async fn cancel_agy_account_login(
        &self,
        account_id: &str,
    ) -> Result<bool, RuntimeApiError> {
        self.sweep_expired_logins().await;
        let account_id = normalize_target_account_id(account_id)?;
        if let Some(active) = self.active_logins.lock().await.remove(&account_id) {
            active.handle.cancel().await;
            return Ok(true);
        }
        Ok(false)
    }

    pub async fn logout_agy_account(
        &self,
        account_id: &str,
    ) -> Result<AgyAccountView, RuntimeApiError> {
        let account_id = normalize_target_account_id(account_id)?;
        let _mutation = self.mutation_lock.lock().await;
        if let Some(active) = self.active_logins.lock().await.remove(&account_id) {
            active.handle.cancel().await;
        }

        let new_generation = self.alloc_generation();
        let (agent_id, runner, isolated_dir) = {
            let mut entries = self.agy_entries.write().expect("agy entries write lock");
            let entry = entries
                .values_mut()
                .find(|entry| entry.account_id == account_id)
                .ok_or_else(|| {
                    RuntimeApiError::NotFound(format!(
                        "Unknown Antigravity account '{account_id}'."
                    ))
                })?;
            let isolated_dir = match &entry.driver_config.profile {
                AgyProfileMode::Isolated(profile) => Some(profile.profile_dir.clone()),
                AgyProfileMode::HostDefault => None,
            };
            if isolated_dir.is_none() {
                return Err(RuntimeApiError::BadRequest(
                    "Sign-out is supported on isolated Antigravity accounts; use 'agy' CLI to sign out the host default profile."
                        .to_string(),
                ));
            }
            entry.generation = new_generation;
            (
                entry.agent_id.clone(),
                Arc::clone(&entry.runner),
                isolated_dir,
            )
        };

        runner.shutdown().await;
        if let Some(profile_dir) = isolated_dir {
            let db = self.db.clone();
            let id_for_db = account_id.clone();
            tokio::task::spawn_blocking(move || -> Result<(), RuntimeApiError> {
                logout_agy_profile(&profile_dir)
                    .map_err(|error| RuntimeApiError::Internal(error.to_string()))?;
                delete_agy_usage_quota(&db, &id_for_db)?;
                Ok(())
            })
            .await
            .map_err(|error| RuntimeApiError::Internal(error.to_string()))??;
        }

        {
            let mut entries = self.agy_entries.write().expect("agy entries write lock");
            if let Some(entry) = entries.get_mut(&agent_id)
                && entry.generation == new_generation
            {
                entry.probe = AgyProbeResult {
                    status: AgyProbeStatus::AuthenticationRequired,
                    binary_path: entry.probe.binary_path.clone(),
                    version: entry.probe.version.clone(),
                    account_email: None,
                    tier: None,
                    auth_methods: entry.probe.auth_methods.clone(),
                    models: Vec::new(),
                    thought_levels: Vec::new(),
                    modes: None,
                    config_options: Vec::new(),
                    message: Some("Signed out. Sign in again to use this account.".to_string()),
                    probed_at_ms: now_unix_millis(),
                };
                entry.usage_quota = None;
            }
        }

        self.broadcast_agents_snapshot();
        self.account_view_by_id(&account_id).await
    }

    async fn clear_agy_usage_quota_cache(&self, account_id: &str) -> Result<(), RuntimeApiError> {
        let _mutation = self.mutation_lock.lock().await;
        let db = self.db.clone();
        let id_for_db = account_id.to_string();
        tokio::task::spawn_blocking(move || delete_agy_usage_quota(&db, &id_for_db))
            .await
            .map_err(|error| RuntimeApiError::Internal(error.to_string()))??;
        let agent_id = agy_agent_id(account_id);
        let new_generation = self.alloc_generation();
        let mut entries = self.agy_entries.write().expect("agy entries write lock");
        if let Some(entry) = entries.get_mut(&agent_id) {
            entry.generation = new_generation;
            entry.usage_quota = None;
        }
        Ok(())
    }

    fn resolve_usage_target_account_id(
        &self,
        active_agent_id: Option<&str>,
    ) -> Result<String, RuntimeApiError> {
        let candidate = active_agent_id
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| self.default_active_agent_id());
        if candidate.eq_ignore_ascii_case(AGY_DEFAULT_AGENT_ID) {
            return Ok(AGY_DEFAULT_ACCOUNT_ID.to_string());
        }
        if let Some(rest) = candidate
            .get(..4)
            .filter(|prefix| prefix.eq_ignore_ascii_case("agy:"))
            .and_then(|_| candidate.get(4..))
        {
            return normalize_target_account_id(rest);
        }
        Ok(AGY_DEFAULT_ACCOUNT_ID.to_string())
    }

    pub async fn query_active_agy_usage(
        &self,
        active_agent_id: Option<&str>,
    ) -> Result<AgyAccountView, RuntimeApiError> {
        let account_id = self.resolve_usage_target_account_id(active_agent_id)?;
        self.query_agy_account_usage(&account_id).await
    }

    pub async fn query_agy_account_usage(
        &self,
        account_id: &str,
    ) -> Result<AgyAccountView, RuntimeApiError> {
        let account_id = normalize_target_account_id(account_id)?;
        let (agent_id, captured_generation, driver_config) = {
            let entries = self.agy_entries.read().expect("agy entries read lock");
            let entry = find_entry_by_account_id(&entries, &account_id).ok_or_else(|| {
                RuntimeApiError::NotFound(format!("Unknown Antigravity account '{account_id}'."))
            })?;
            (
                entry.agent_id.clone(),
                entry.generation,
                entry.driver_config.clone(),
            )
        };
        if let Some(reason) = agy_usage_quota_unsupported_reason(&driver_config.profile) {
            return Err(RuntimeApiError::BadRequest(reason.to_string()));
        }

        let _usage_guard = self.usage_query_lock.lock().await;
        let still_valid = {
            let entries = self.agy_entries.read().expect("agy entries read lock");
            entries
                .get(&agent_id)
                .is_some_and(|entry| entry.generation == captured_generation)
        };
        if !still_valid {
            return Err(RuntimeApiError::Conflict(
                "Account changed or was removed while querying usage. Please try again."
                    .to_string(),
            ));
        }

        let snapshot =
            match query_agy_usage_quota(&driver_config, &self.default_workspace_root).await {
                Ok(snapshot) => snapshot,
                Err(AgyUsageQuotaError::Unsupported(message)) => {
                    return Err(RuntimeApiError::BadRequest(message));
                }
                Err(AgyUsageQuotaError::AuthenticationRequired(message)) => {
                    let _mutation = self.mutation_lock.lock().await;
                    let still_valid = {
                        let entries = self.agy_entries.read().expect("agy entries read lock");
                        entries
                            .get(&agent_id)
                            .is_some_and(|entry| entry.generation == captured_generation)
                    };
                    if still_valid {
                        let db = self.db.clone();
                        let id_for_db = account_id.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            delete_agy_usage_quota(&db, &id_for_db)
                        })
                        .await;
                        let mut entries = self.agy_entries.write().expect("agy entries write lock");
                        if let Some(entry) = entries.get_mut(&agent_id)
                            && entry.generation == captured_generation
                        {
                            entry.usage_quota = None;
                        }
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

        {
            let _mutation = self.mutation_lock.lock().await;
            let still_valid = {
                let entries = self.agy_entries.read().expect("agy entries read lock");
                entries
                    .get(&agent_id)
                    .is_some_and(|entry| entry.generation == captured_generation)
            };
            if !still_valid {
                return Err(RuntimeApiError::Conflict(
                    "Account changed or was removed while querying usage. Please try again."
                        .to_string(),
                ));
            }
            let db = self.db.clone();
            let id_for_db = account_id.clone();
            let snapshot_for_db = snapshot.clone();
            tokio::task::spawn_blocking(move || {
                save_agy_usage_quota(&db, &id_for_db, &snapshot_for_db)
            })
            .await
            .map_err(|error| RuntimeApiError::Internal(error.to_string()))??;
            let mut entries = self.agy_entries.write().expect("agy entries write lock");
            if let Some(entry) = entries.get_mut(&agent_id)
                && entry.generation == captured_generation
            {
                entry.usage_quota = Some(snapshot);
            }
        }

        self.account_view_by_id(&account_id).await
    }

    pub async fn refresh_agy_account(
        &self,
        account_id: &str,
    ) -> Result<AgyAccountView, RuntimeApiError> {
        let account_id = normalize_target_account_id(account_id)?;
        let (agent_id, captured_generation, driver_config) = {
            let entries = self.agy_entries.read().expect("agy entries read lock");
            let entry = find_entry_by_account_id(&entries, &account_id).ok_or_else(|| {
                RuntimeApiError::NotFound(format!("Unknown Antigravity account '{account_id}'."))
            })?;
            (
                entry.agent_id.clone(),
                entry.generation,
                entry.driver_config.clone(),
            )
        };

        let probe = {
            let _guard = self.probe_lock.lock().await;
            probe_agy_runtime(&driver_config, &self.default_workspace_root).await
        };
        {
            let mut entries = self.agy_entries.write().expect("agy entries write lock");
            if let Some(entry) = entries.get_mut(&agent_id)
                && entry.generation == captured_generation
            {
                entry.probe = probe;
            }
        }
        self.broadcast_agents_snapshot();
        self.account_view_by_id(&account_id).await
    }

    pub async fn shutdown_all(&self) {
        let logins: Vec<ActiveAgyLogin> = {
            let mut guard = self.active_logins.lock().await;
            guard.drain().map(|(_, value)| value).collect()
        };
        for login in logins {
            login.handle.cancel().await;
        }
        self.codex_runner.shutdown().await;
        let runners: Vec<Arc<AcpPromptRunner>> = {
            let entries = self.agy_entries.read().expect("agy entries read lock");
            entries.values().map(|e| Arc::clone(&e.runner)).collect()
        };
        for runner in runners {
            runner.shutdown().await;
        }
    }

    async fn account_view_by_id(
        &self,
        account_id: &str,
    ) -> Result<AgyAccountView, RuntimeApiError> {
        self.sweep_expired_logins().await;
        let pending_url = self
            .active_logins
            .lock()
            .await
            .get(account_id)
            .map(|active| active.authorization_url.clone());
        let entries = self.agy_entries.read().expect("agy entries read lock");
        let entry = find_entry_by_account_id(&entries, account_id).ok_or_else(|| {
            RuntimeApiError::NotFound(format!("Unknown Antigravity account '{account_id}'."))
        })?;
        Ok(entry_to_account_view(entry, pending_url))
    }

    /// Returns an instantiated ACP driver for `agent_id` (`codex`, `agy`, or `agy:<account_id>`)
    /// if that runtime has probed as ready.
    pub fn acp_driver_for(&self, agent_id: &str) -> Result<Arc<dyn AcpDriver>, String> {
        if agent_id == CODEX_AGENT_ID {
            let probe = self.codex_probe.read().expect("codex probe lock");
            if probe.status != CodexProbeStatus::Ready {
                return Err(probe
                    .message
                    .clone()
                    .unwrap_or_else(|| "Codex ACP runtime is not ready.".to_string()));
            }
            return Ok(Arc::new(CodexDriver::new(self.codex_driver_config.clone())));
        }

        let entries = self.agy_entries.read().expect("agy entries read lock");
        let Some(entry) = entries.get(agent_id) else {
            return Err(format!("Unknown ACP runtime '{agent_id}'."));
        };
        if let Some(error) = describe_agy_probe_error(&entry.probe) {
            return Err(error);
        }
        Ok(Arc::new(AgyDriver::new(entry.driver_config.clone())))
    }

    /// Selects a ready `agy*` agent ID (preferred account if ready and compatible, else default
    /// `agy` preferred, else any ready account), preferring entries whose cached catalog
    /// advertises `model_hint`.
    fn select_ready_agy_agent(
        &self,
        preferred_agent: Option<&str>,
        model_hint: Option<&str>,
    ) -> String {
        let entries = self.agy_entries.read().expect("agy entries read lock");
        let hint = model_hint.map(str::trim).filter(|value| !value.is_empty());
        if let Some(preferred) = preferred_agent
            && let Some(entry) = entries.get(preferred)
            && entry.probe.status == AgyProbeStatus::Ready
            && hint.is_none_or(|candidate| {
                entry.probe.models.is_empty()
                    || entry.probe.models.iter().any(|model| {
                        model.value.trim().eq_ignore_ascii_case(candidate)
                            || model.name.trim().eq_ignore_ascii_case(candidate)
                    })
            })
        {
            return entry.agent_id.clone();
        }

        let mut ordered_keys: Vec<String> = Vec::with_capacity(entries.len());
        if entries.contains_key(AGY_DEFAULT_AGENT_ID) {
            ordered_keys.push(AGY_DEFAULT_AGENT_ID.to_string());
        }
        for key in entries.keys() {
            if key != AGY_DEFAULT_AGENT_ID {
                ordered_keys.push(key.clone());
            }
        }

        if let Some(hint) = hint {
            for agent_id in &ordered_keys {
                if let Some(entry) = entries.get(agent_id)
                    && entry.probe.status == AgyProbeStatus::Ready
                    && entry.probe.models.iter().any(|model| {
                        model.value.trim().eq_ignore_ascii_case(hint)
                            || model.name.trim().eq_ignore_ascii_case(hint)
                    })
                {
                    return entry.agent_id.clone();
                }
            }
        }

        for agent_id in ordered_keys {
            if let Some(entry) = entries.get(&agent_id)
                && entry.probe.status == AgyProbeStatus::Ready
            {
                return entry.agent_id.clone();
            }
        }

        preferred_agent.unwrap_or(AGY_DEFAULT_AGENT_ID).to_string()
    }

    /// Classifies a configured Reviewer role `model_id` into either Native execution (`Ok(None)`)
    /// or an ACP target agent ID (`Ok(Some("codex" | "agy" | "agy:<account>"))`).
    pub fn resolve_reviewer_acp_agent(&self, model_ref: &str) -> Result<Option<String>, String> {
        self.resolve_reviewer_acp_agent_with_preference(model_ref, None)
    }

    /// Infers the active role runtime agent ID (`native`, `codex`, `agy`, or `agy:<account>`)
    /// for `model_ref`, preserving `preferred_agent` when it is compatible with `model_ref`.
    pub fn infer_role_agent_for_model(
        &self,
        model_ref: &str,
        preferred_agent: Option<&str>,
    ) -> Result<String, String> {
        match self.resolve_reviewer_acp_agent_with_preference(model_ref, preferred_agent)? {
            Some(agent) => Ok(agent),
            None => Ok(NATIVE_AGENT_ID.to_string()),
        }
    }

    pub fn infer_reviewer_agent_for_model(
        &self,
        model_ref: &str,
        preferred_agent: Option<&str>,
    ) -> Result<String, String> {
        self.infer_role_agent_for_model(model_ref, preferred_agent)
    }

    fn resolve_reviewer_acp_agent_with_preference(
        &self,
        model_ref: &str,
        preferred_agent: Option<&str>,
    ) -> Result<Option<String>, String> {
        let preferred_agy = preferred_agent
            .map(str::trim)
            .filter(|value| *value == AGY_DEFAULT_AGENT_ID || value.starts_with("agy:"));
        let trimmed = model_ref.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        if trimmed.starts_with("codex:") {
            return Ok(Some(CODEX_AGENT_ID.to_string()));
        }
        if let Some(inner) = trimmed.strip_prefix("agy:") {
            return Ok(Some(
                self.select_ready_agy_agent(preferred_agy, Some(inner.trim())),
            ));
        }

        let connection = self.db.connect().map_err(|error| error.to_string())?;
        let saved = find_model_config_for_reference(&connection, trimmed)
            .map_err(|error| error.to_string())?;
        drop(connection);

        if let Some(saved) = saved {
            return match classify_db_model_for_reviewer(&saved) {
                ReviewerModelRoute::Native => Ok(None),
                ReviewerModelRoute::Acp(agent) if agent == CODEX_AGENT_ID => {
                    Ok(Some(CODEX_AGENT_ID.to_string()))
                }
                ReviewerModelRoute::Acp(agent) => {
                    let preferred = preferred_agy.or(Some(agent.as_str()));
                    Ok(Some(
                        self.select_ready_agy_agent(preferred, Some(&saved.model_id)),
                    ))
                }
            };
        }

        {
            let probe = self.codex_probe.read().expect("codex probe lock");
            if probe.status == CodexProbeStatus::Ready
                && probe
                    .models
                    .iter()
                    .any(|option| codex_option_matches(&option.value, &option.name, trimmed))
            {
                return Ok(Some(CODEX_AGENT_ID.to_string()));
            }
        }

        {
            let entries = self.agy_entries.read().expect("agy entries read lock");
            if let Some(preferred) = preferred_agy
                && let Some(entry) = entries.get(preferred)
                && entry.probe.status == AgyProbeStatus::Ready
                && entry.probe.models.iter().any(|option| {
                    option.value.trim().eq_ignore_ascii_case(trimmed)
                        || option.name.trim().eq_ignore_ascii_case(trimmed)
                })
            {
                return Ok(Some(entry.agent_id.clone()));
            }
            if let Some(default_entry) = entries.get(AGY_DEFAULT_AGENT_ID)
                && default_entry.probe.status == AgyProbeStatus::Ready
                && default_entry.probe.models.iter().any(|option| {
                    option.value.trim().eq_ignore_ascii_case(trimmed)
                        || option.name.trim().eq_ignore_ascii_case(trimmed)
                })
            {
                return Ok(Some(default_entry.agent_id.clone()));
            }
            for entry in entries.values() {
                if entry.agent_id == AGY_DEFAULT_AGENT_ID
                    || entry.probe.status != AgyProbeStatus::Ready
                {
                    continue;
                }
                if entry.probe.models.iter().any(|option| {
                    option.value.trim().eq_ignore_ascii_case(trimmed)
                        || option.name.trim().eq_ignore_ascii_case(trimmed)
                }) {
                    return Ok(Some(entry.agent_id.clone()));
                }
            }
        }

        Ok(None)
    }

    /// Builds a `ReviewerRunner` bound to this `RuntimeRegistry`.
    pub fn reviewer_runner(self: &Arc<Self>) -> ReviewerRunner {
        let cell = Arc::new(OnceLock::new());
        let _ = cell.set(Arc::downgrade(self));
        build_deferred_reviewer_runner(self.db.clone(), cell)
    }

    fn build_ready_actions_reviewer_sync(
        &self,
        agents: &[RuntimeAgentDescriptor],
    ) -> Option<(String, Value)> {
        let connection = self.db.connect().ok()?;
        let profile = get_default_role_profile(&connection, ROLE_REVIEWER).ok()??;
        let explicit_agent = profile
            .agent_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let should_sync = match explicit_agent {
            Some(agent) => self.is_agent_ready(agent).is_ok(),
            None => {
                !profile.model_id.trim().is_empty()
                    && !is_legacy_seeded_role_model(&profile.model_id)
            }
        };
        if !should_sync {
            return None;
        }
        let (active_agent_id, effective_model, effective_effort) =
            self.resolve_effective_reviewer_state(&connection);
        if active_agent_id.trim().is_empty()
            || self.is_agent_ready(&active_agent_id).is_err()
            || (effective_model.is_none() && effective_effort.is_none())
        {
            return None;
        }
        let mut sync_frame = serde_json::Map::new();
        sync_frame.insert("type".to_string(), json!("agents"));
        sync_frame.insert("agents".to_string(), json!(agents));
        sync_frame.insert("activeAgentId".to_string(), json!(active_agent_id));
        if let Some(model) = effective_model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            sync_frame.insert("effectiveModel".to_string(), json!(model));
        }
        if let Some(effort) = effective_effort
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            sync_frame.insert("effectiveModelReasoningEffort".to_string(), json!(effort));
        }
        sync_frame.insert("authoritative".to_string(), json!(true));
        Some((active_agent_id, Value::Object(sync_frame)))
    }

    fn broadcast_agents_snapshot(&self) {
        let hub = self.ws_hub.read().expect("runtime ws hub lock").clone();
        if let Some(hub) = hub {
            let agents = self.list_agents();
            // Leave `activeAgentId` empty for general lanes so live clients update availability
            // without overwriting an active runtime unless it became unavailable, while syncing
            // connected Actions lanes to the authoritative Reviewer config once ready.
            let frame = json!({
                "type": "agents",
                "agents": agents,
            });
            let actions_sync = self.build_ready_actions_reviewer_sync(&agents);
            hub.broadcast_agents_with_actions_sync(
                &frame,
                actions_sync
                    .as_ref()
                    .map(|(agent_id, sync_frame)| (agent_id.as_str(), sync_frame)),
            );
        }
    }
}

enum ReviewerModelRoute {
    Native,
    Acp(String),
}

enum ReviewerRouteHint {
    NativeDirect,
    ExplicitAcp(String),
    Inspect(String),
}

fn is_legacy_seeded_role_model(model_ref: &str) -> bool {
    matches!(
        model_ref.trim(),
        "gpt-5.5" | "model-seed-codex-gpt-5-5" | "model-seed-codex-gpt-5-6"
    )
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

fn classify_db_model_for_reviewer(saved: &ModelConfig) -> ReviewerModelRoute {
    if saved
        .provider_id
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
    {
        return ReviewerModelRoute::Native;
    }
    if let Some(cfg) = saved.config_json.as_ref().and_then(Value::as_object) {
        if let Some(runtime) = cfg.get("runtime").and_then(Value::as_str) {
            let rt = runtime.trim().to_ascii_lowercase();
            if rt == NATIVE_AGENT_ID {
                return ReviewerModelRoute::Native;
            }
            if rt == CODEX_AGENT_ID {
                return ReviewerModelRoute::Acp(CODEX_AGENT_ID.to_string());
            }
            if rt == AGY_DEFAULT_AGENT_ID || rt.starts_with("agy:") {
                return ReviewerModelRoute::Acp(rt);
            }
        }
        if let Some(allowed) = cfg.get("allowedAgents").and_then(Value::as_array) {
            let agents: Vec<String> = allowed
                .iter()
                .filter_map(Value::as_str)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .collect();
            if !agents.is_empty() {
                if agents.iter().any(|agent| agent == NATIVE_AGENT_ID) {
                    return ReviewerModelRoute::Native;
                }
                if agents.iter().any(|agent| agent == CODEX_AGENT_ID) {
                    return ReviewerModelRoute::Acp(CODEX_AGENT_ID.to_string());
                }
                if let Some(agy_agent) = agents
                    .iter()
                    .find(|agent| *agent == AGY_DEFAULT_AGENT_ID || agent.starts_with("agy:"))
                {
                    return ReviewerModelRoute::Acp(agy_agent.clone());
                }
            }
        }
    }
    match saved.provider.trim().to_ascii_lowercase().as_str() {
        CODEX_AGENT_ID => ReviewerModelRoute::Acp(CODEX_AGENT_ID.to_string()),
        "antigravity" | AGY_DEFAULT_AGENT_ID => {
            ReviewerModelRoute::Acp(AGY_DEFAULT_AGENT_ID.to_string())
        }
        _ => ReviewerModelRoute::Native,
    }
}

fn find_model_config_for_reference(
    connection: &rusqlite::Connection,
    reference: &str,
) -> StateResult<Option<ModelConfig>> {
    if let Some(model) = get_model_config(connection, reference)? {
        return Ok(Some(model));
    }
    if let Ok(model) = resolve_conversation_model(connection, reference) {
        return Ok(Some(model));
    }
    Ok(
        get_model_config_by_agent_model_id(connection, reference, None)
            .ok()
            .flatten(),
    )
}

fn inspect_reviewer_route_hint(
    db: &StateDb,
    profile_id: Option<&str>,
) -> Result<ReviewerRouteHint, ReviewError> {
    let connection = db.connect()?;
    let profile = match profile_id {
        Some(id) => get_role_profile_by_id(&connection, id)?,
        None => get_default_role_profile(&connection, ROLE_REVIEWER)?,
    };
    let Some(profile) = profile else {
        return Ok(ReviewerRouteHint::NativeDirect);
    };
    if profile.role != ROLE_REVIEWER
        || profile.is_enabled != 1
        || profile.model_id.trim().is_empty()
        || profile.system_prompt.trim().is_empty()
    {
        return Ok(ReviewerRouteHint::NativeDirect);
    }

    if let Some(explicit_agent) = profile
        .agent_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if explicit_agent == NATIVE_AGENT_ID {
            return Ok(ReviewerRouteHint::NativeDirect);
        }
        if RuntimeRegistry::is_acp_agent_id(explicit_agent) {
            return Ok(ReviewerRouteHint::ExplicitAcp(explicit_agent.to_string()));
        }
    }

    let model_ref = profile.model_id.trim();
    if model_ref.starts_with("codex:") || model_ref.starts_with("agy:") {
        return Ok(ReviewerRouteHint::Inspect(model_ref.to_string()));
    }

    if let Some(saved) = find_model_config_for_reference(&connection, model_ref)?
        && saved
            .provider_id
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
    {
        return Ok(ReviewerRouteHint::NativeDirect);
    }

    Ok(ReviewerRouteHint::Inspect(model_ref.to_string()))
}

/// Builds a `ReviewerRunner` that dynamically routes each review job based on the active
/// Reviewer role profile's configured runtime (`agent_id`) and model (`Native` for
/// provider-backed/Native models, `codex`/`agy`/`agy:<account>` ACP via `run_acp_review`).
/// Using `OnceLock<Weak<RuntimeRegistry>>` lets `ReviewQueue` be constructed before
/// `RuntimeRegistry` without creating an `Arc` cycle.
pub fn build_deferred_reviewer_runner(
    db: StateDb,
    registry_cell: Arc<OnceLock<Weak<RuntimeRegistry>>>,
) -> ReviewerRunner {
    let native_runner = default_reviewer_runner(
        db.clone(),
        resolve_reviewer_idle_timeout(),
        resolve_reviewer_max_duration(),
    );
    Arc::new(move |request: ReviewerRequest| {
        let db = db.clone();
        let registry_cell = Arc::clone(&registry_cell);
        let native_runner = Arc::clone(&native_runner);
        Box::pin(async move {
            if request.payload.diff_capture_error.is_some() {
                return native_runner(request).await;
            }
            let db_for_hint = db.clone();
            let profile_id_for_hint = request.profile_id.clone();
            let hint = tokio::task::spawn_blocking(move || {
                inspect_reviewer_route_hint(&db_for_hint, profile_id_for_hint.as_deref())
            })
            .await
            .map_err(|error| ReviewError::Other(error.to_string()))??;

            let (registry, agent_id) = match hint {
                ReviewerRouteHint::NativeDirect => return native_runner(request).await,
                ReviewerRouteHint::ExplicitAcp(agent_id) => {
                    let Some(registry) = registry_cell.get().and_then(Weak::upgrade) else {
                        return Err(ReviewError::Other(format!(
                            "Reviewer ACP runtime '{agent_id}' is unavailable."
                        )));
                    };
                    registry.ensure_probed().await;
                    (registry, agent_id)
                }
                ReviewerRouteHint::Inspect(model_ref) => {
                    let Some(registry) = registry_cell.get().and_then(Weak::upgrade) else {
                        return native_runner(request).await;
                    };
                    registry.ensure_probed().await;
                    let acp_agent = registry
                        .resolve_reviewer_acp_agent(&model_ref)
                        .map_err(ReviewError::Other)?;
                    let Some(agent_id) = acp_agent else {
                        return native_runner(request).await;
                    };
                    (registry, agent_id)
                }
            };

            let driver = registry
                .acp_driver_for(&agent_id)
                .map_err(ReviewError::Other)?;
            run_acp_review(AcpReviewRequest {
                db,
                driver,
                payload: request.payload,
                repo_path: request.repo_path,
                profile_id: request.profile_id,
                job_id: request.job_id,
                idle_timeout: ads_acp::resolve_reviewer_idle_timeout(),
                max_duration: ads_acp::resolve_reviewer_max_duration(),
                cancellation: request.cancellation,
                verification_report: request.verification_report,
                on_step: request.on_step,
            })
            .await
            .map_err(ReviewError::from)
        })
    })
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

    pub(crate) fn reconcile_handoff_turn(&self, target: &str, entry: &mut LaneTurn) {
        crate::agent_messages::reconcile_handoff_payload_for_agent(
            &self.registry.db,
            &entry.lane_namespace,
            &entry.history_key,
            target,
            &self.registry,
            &mut entry.payload,
        );
    }

    fn resolve_target_agent(&self, entry: &LaneTurn) -> String {
        // Reviewer → Acopilot handoff wakes historically carry a legacy `"agentId": "codex"`
        // field from `ReviewVerdictHandoff::to_payload_map()`; always route handoffs to the
        // lane's active ready runtime (falling back to the default ready runtime).
        if entry.kind == LaneTurnKind::AgentHandoff {
            return self.registry.resolve_active_agent_for_namespace(
                &entry.lane_namespace,
                &entry.logical_history_key,
            );
        }
        if let Some(explicit) = entry
            .payload
            .get("agentId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return explicit.to_string();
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
            let mut entry = entry;
            let target = self.resolve_target_agent(&entry);
            let runner = match self.registry.runner_for(&target) {
                Ok(runner) => runner,
                Err(message) => {
                    let is_auth = message.to_ascii_lowercase().contains("sign in")
                        || message.to_ascii_lowercase().contains("auth");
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
                        "errorInfo": {
                            "code": if is_auth { "acp_auth_required" } else { "runtime_unavailable" },
                            "retryable": false,
                            "needsReset": false,
                        },
                        "ts": completed_at,
                    }));
                    return Ok(PromptQueueRunOutcome::failure(message));
                }
            };
            if entry.kind == LaneTurnKind::AgentHandoff {
                self.reconcile_handoff_turn(&target, &mut entry);
            }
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

fn agy_agent_id(account_id: &str) -> String {
    if account_id == AGY_DEFAULT_ACCOUNT_ID {
        AGY_DEFAULT_AGENT_ID.to_string()
    } else {
        format!("{AGY_DEFAULT_AGENT_ID}:{account_id}")
    }
}

fn agy_credential_profile(account_id: &str) -> String {
    format!("agy-account-{account_id}")
}

fn is_reserved_account_id(account_id: &str) -> bool {
    account_id == AGY_DEFAULT_ACCOUNT_ID || account_id == AGY_DEFAULT_AGENT_ID
}

fn normalize_target_account_id(raw: &str) -> Result<String, RuntimeApiError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if is_reserved_account_id(&trimmed) {
        return Ok(AGY_DEFAULT_ACCOUNT_ID.to_string());
    }
    validate_account_id(&trimmed)
}

fn validate_account_id(raw: &str) -> Result<String, RuntimeApiError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err(RuntimeApiError::BadRequest(
            "Account ID must be 1 to 64 characters.".to_string(),
        ));
    }
    let mut chars = trimmed.chars();
    if !chars
        .next()
        .is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
        || !chars
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '-' | '_'))
    {
        return Err(RuntimeApiError::BadRequest(
            "Account ID must start with a letter or digit and contain only lowercase letters, digits, '-' or '_'."
                .to_string(),
        ));
    }
    Ok(trimmed)
}

fn derive_unique_account_id(db: &StateDb, label: &str) -> Result<String, RuntimeApiError> {
    let existing: HashSet<String> = load_agy_account_records(db)?
        .into_iter()
        .map(|record| record.id)
        .collect();
    let mut slug = String::new();
    for ch in label.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= 32 {
            break;
        }
    }
    let base = slug.trim_matches('-').to_string();
    let base = if base.is_empty() || is_reserved_account_id(&base) {
        format!("acct-{}", &uuid::Uuid::new_v4().simple().to_string()[..8])
    } else {
        base
    };
    if !existing.contains(&base) {
        return Ok(base);
    }
    for suffix in 2..1000 {
        let candidate = format!("{base}-{suffix}");
        if !existing.contains(&candidate) {
            return Ok(candidate);
        }
    }
    Ok(format!(
        "acct-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    ))
}

fn find_entry_by_account_id<'a>(
    entries: &'a BTreeMap<String, ManagedAgyRuntime>,
    account_id: &str,
) -> Option<&'a ManagedAgyRuntime> {
    entries.get(&agy_agent_id(account_id))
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
    action_tools_factory: Option<ads_acp::ActionToolsFactory>,
) -> Arc<AcpPromptRunner> {
    let driver: Arc<dyn AcpDriver> = Arc::new(CodexDriver::new(driver_config));
    let mut runner_cfg = AcpPromptRunnerConfig::new(driver).with_agent_id(CODEX_AGENT_ID);
    if let Some(factory) = action_tools_factory {
        runner_cfg = runner_cfg.with_action_tools_factory(factory);
    }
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

fn initial_agy_probe_state(config: &AgyDriverConfig, is_default: bool) -> AgyProbeResult {
    let now = now_unix_millis();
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
            probed_at_ms: now,
        };
    };
    AgyProbeResult {
        status: AgyProbeStatus::Error,
        binary_path: Some(binary_path.to_string_lossy().to_string()),
        version: None,
        account_email: None,
        tier: None,
        auth_methods: Vec::new(),
        models: Vec::new(),
        thought_levels: Vec::new(),
        modes: None,
        config_options: Vec::new(),
        message: Some(if is_default {
            "Probing Antigravity runtime...".to_string()
        } else {
            "Pending probe or sign-in.".to_string()
        }),
        probed_at_ms: now,
    }
}

fn build_isolated_agy_driver_config(
    binary: &str,
    probe_timeout: Duration,
    record: &AgyAccountRecord,
    api_key: Option<String>,
) -> AgyDriverConfig {
    let profile =
        AgyIsolatedProfile::new(PathBuf::from(&record.profile_dir)).with_auth(AgyAuthConfig {
            method: record.auth_method,
            api_key,
            gcp_project: record.gcp_project.clone(),
            gcp_location: record.gcp_location.clone(),
        });
    let mut cfg = AgyDriverConfig::isolated(profile)
        .with_id(agy_agent_id(&record.id))
        .with_binary(binary);
    cfg.probe_timeout = probe_timeout;
    cfg
}

fn build_agy_runner(
    db: StateDb,
    driver_config: AgyDriverConfig,
    agent_id: &str,
    account_id: Option<&str>,
    action_tools_factory: Option<ads_acp::ActionToolsFactory>,
) -> Arc<AcpPromptRunner> {
    let driver: Arc<dyn AcpDriver> = Arc::new(AgyDriver::new(driver_config));
    let mut runner_cfg = AcpPromptRunnerConfig::new(driver).with_agent_id(agent_id);
    if let Some(account_id) = account_id {
        runner_cfg = runner_cfg.with_account_id(account_id);
    }
    if let Some(factory) = action_tools_factory {
        runner_cfg = runner_cfg.with_action_tools_factory(factory);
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
        AgyProbeStatus::Error => Some(
            probe
                .message
                .clone()
                .unwrap_or_else(|| "Antigravity runtime unavailable.".to_string()),
        ),
    }
}

fn auth_method_display_label(method: AgyAuthMethod) -> &'static str {
    match method {
        AgyAuthMethod::OAuthPersonal => "Google OAuth (Personal)",
        AgyAuthMethod::OAuthBusiness => "Gemini Enterprise (GCP)",
        AgyAuthMethod::GeminiApiKey => "Gemini API Key",
        AgyAuthMethod::AgentPlatform => "Agent Platform",
    }
}

fn resolve_account_display_label(entry: &ManagedAgyRuntime) -> String {
    if entry.probe.status == AgyProbeStatus::Ready
        && let Some(email) = entry
            .probe
            .account_email
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
    {
        return email.to_string();
    }
    let explicit = entry.label.trim();
    if !explicit.is_empty() {
        return explicit.to_string();
    }
    if let Some(project) = entry
        .gcp_project
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        return project.to_string();
    }
    auth_method_display_label(entry.auth_method).to_string()
}

fn entry_to_descriptor(entry: &ManagedAgyRuntime) -> RuntimeAgentDescriptor {
    let ready = entry.probe.status == AgyProbeStatus::Ready;
    let name = if entry.is_default {
        "Antigravity".to_string()
    } else {
        resolve_account_display_label(entry)
    };
    RuntimeAgentDescriptor {
        id: entry.agent_id.clone(),
        name,
        kind: "agy".to_string(),
        ready,
        error: describe_agy_probe_error(&entry.probe),
        account_id: Some(entry.account_id.clone()),
        auth_method: Some(entry.auth_method.as_wire_str().to_string()),
        version: entry.probe.version.clone(),
        account_email: ready.then(|| entry.probe.account_email.clone()).flatten(),
        tier: ready.then(|| entry.probe.tier.clone()).flatten(),
    }
}

fn entry_to_account_view(
    entry: &ManagedAgyRuntime,
    authorization_url: Option<String>,
) -> AgyAccountView {
    let ready = entry.probe.status == AgyProbeStatus::Ready;
    let unsupported_reason = agy_usage_quota_unsupported_reason(&entry.driver_config.profile);
    AgyAccountView {
        id: entry.account_id.clone(),
        agent_id: entry.agent_id.clone(),
        label: resolve_account_display_label(entry),
        is_default: entry.is_default,
        auth_method: entry.auth_method,
        gcp_project: entry.gcp_project.clone(),
        gcp_location: entry.gcp_location.clone(),
        has_api_key: entry.has_api_key,
        ready,
        status: entry.probe.status,
        version: entry.probe.version.clone(),
        account_email: ready.then(|| entry.probe.account_email.clone()).flatten(),
        tier: ready.then(|| entry.probe.tier.clone()).flatten(),
        error: describe_agy_probe_error(&entry.probe),
        model_count: entry.probe.models.len(),
        login_pending: authorization_url.is_some(),
        authorization_url,
        usage_quota_supported: unsupported_reason.is_none(),
        usage_quota_unsupported_reason: unsupported_reason.map(ToString::to_string),
        usage_quota: entry.usage_quota.clone(),
    }
}

fn read_account_api_key(
    db: &StateDb,
    credentials: &UpstreamCredentialStore,
    account_id: &str,
) -> Option<String> {
    let connection = db.connect().ok()?;
    credentials
        .get_credentials(
            &connection,
            AGY_CREDENTIAL_OWNER,
            Some(&agy_credential_profile(account_id)),
        )
        .ok()
        .flatten()
        .map(|cred| cred.api_key)
}

fn load_agy_account_records(db: &StateDb) -> StateResult<Vec<AgyAccountRecord>> {
    let connection = db.connect()?;
    let mut statement =
        connection.prepare("SELECT value FROM kv_state WHERE namespace = ?1 ORDER BY key ASC")?;
    let rows = statement.query_map(params![AGY_ACCOUNTS_NAMESPACE], |row| {
        row.get::<_, String>(0)
    })?;
    let mut records = Vec::new();
    for row in rows {
        let raw = row?;
        if let Ok(record) = serde_json::from_str::<AgyAccountRecord>(&raw) {
            records.push(record);
        }
    }
    Ok(records)
}

fn save_agy_account_record(db: &StateDb, record: &AgyAccountRecord) -> StateResult<()> {
    let connection = db.connect()?;
    let encoded = serde_json::to_string(record)?;
    connection.execute(
        "INSERT INTO kv_state (namespace, key, value, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(namespace, key) DO UPDATE SET
           value = excluded.value,
           updated_at = excluded.updated_at",
        params![
            AGY_ACCOUNTS_NAMESPACE,
            record.id,
            encoded,
            now_unix_millis()
        ],
    )?;
    Ok(())
}

fn delete_agy_account_record(db: &StateDb, account_id: &str) -> StateResult<bool> {
    let connection = db.connect()?;
    let deleted = connection.execute(
        "DELETE FROM kv_state WHERE namespace = ?1 AND key = ?2",
        params![AGY_ACCOUNTS_NAMESPACE, account_id],
    )?;
    Ok(deleted > 0)
}

fn load_agy_usage_quotas(db: &StateDb) -> StateResult<HashMap<String, AgyUsageQuotaSnapshot>> {
    let connection = db.connect()?;
    let mut statement = connection
        .prepare("SELECT key, value FROM kv_state WHERE namespace = ?1 ORDER BY key ASC")?;
    let rows = statement.query_map(params![AGY_USAGE_QUOTA_NAMESPACE], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut snapshots = HashMap::new();
    for row in rows {
        let (key, raw) = row?;
        if let Ok(snapshot) = serde_json::from_str::<AgyUsageQuotaSnapshot>(&raw) {
            snapshots.insert(key, snapshot);
        }
    }
    Ok(snapshots)
}

fn save_agy_usage_quota(
    db: &StateDb,
    account_id: &str,
    snapshot: &AgyUsageQuotaSnapshot,
) -> StateResult<()> {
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
            account_id,
            encoded,
            now_unix_millis()
        ],
    )?;
    Ok(())
}

fn delete_agy_usage_quota(db: &StateDb, account_id: &str) -> StateResult<bool> {
    let connection = db.connect()?;
    let deleted = connection.execute(
        "DELETE FROM kv_state WHERE namespace = ?1 AND key = ?2",
        params![AGY_USAGE_QUOTA_NAMESPACE, account_id],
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
