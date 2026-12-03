use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use std::time::{Duration, Instant};

use ads_acp::{
    AGY_ADS_HOST_SYSTEM_PROMPT_APPEND, AcpDriver, AcpPromptRunner, AcpPromptRunnerConfig,
    AgyAuthConfig, AgyAuthMethod, AgyDriver, AgyDriverConfig, AgyIsolatedProfile, AgyLoginHandle,
    AgyProbeResult, AgyProbeStatus, AgyUsageQuotaError, AgyUsageQuotaSnapshot,
    CODEX_ACP_BINARY_ENV, CodexDriver, CodexDriverConfig, CodexProbeResult, CodexProbeStatus,
    DEFAULT_CODEX_ACP_BINARY, agy_usage_quota_unsupported_reason, clear_host_agy_oauth_credentials,
    has_host_agy_oauth_credentials, import_host_agy_oauth_credentials, logout_agy_profile,
    probe_agy_runtime, probe_codex_runtime, query_agy_usage_quota, resolve_acp_probe_timeout,
    resolve_agy_binary, resolve_agy_host_gemini_dir, resolve_agy_profile_dir,
    resolve_codex_acp_binary, start_agy_login, sync_agy_profile_credentials_to_host,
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
    CONVERSATION_SERVICE, DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION, DEFAULT_HISTORY_MAX_TEXT_LENGTH,
    HistoryStore, PromptExecutionMetadata, StateDb, StateError, StateResult,
    UpstreamCredentialStore, UpstreamCredentials, list_service_models, resolve_conversation_model,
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
pub const AGY_DEFAULT_ACCOUNT_NAMESPACE: &str = "web_agy_default_account";
pub const AGY_USAGE_QUOTA_NAMESPACE: &str = "web_agy_usage_quota";
pub const LANE_AGENT_NAMESPACE: &str = "web_lane_agent";

const AGY_DEFAULT_ACCOUNT_KEY: &str = "account_id";
const AGY_HOST_IMPORT_DONE_KEY: &str = "host_import_v1";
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
    pub is_default: Option<bool>,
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
    profile_dir: PathBuf,
    created_at: i64,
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
    pub codex_acp_binary: String,
    pub codex_home: Option<PathBuf>,
    pub codex_probe_timeout: Duration,
    pub agy_binary: String,
    pub agy_probe_timeout: Duration,
    pub agy_host_gemini_dir: Option<PathBuf>,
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
            codex_acp_binary,
            codex_home,
            codex_probe_timeout: probe_timeout,
            agy_binary,
            agy_probe_timeout: probe_timeout,
            agy_host_gemini_dir: None,
        }
    }
}

pub struct RuntimeRegistry {
    db: StateDb,
    credentials: UpstreamCredentialStore,
    state_dir: PathBuf,
    host_gemini_dir: Option<PathBuf>,
    default_workspace_root: PathBuf,
    preferred_default_agent_id: String,
    native_runner: Option<Arc<dyn PromptQueueRunner>>,
    native_scheduler: Option<Arc<dyn ScheduleExecutor>>,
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
        let codex_runner = build_codex_runner(config.db.clone(), codex_cfg.clone());
        let mut agy_entries = BTreeMap::new();
        let mut cached_quotas = load_agy_usage_quotas(&config.db).unwrap_or_default();
        let mut generation_seq: u64 = 1;

        let mut records = load_agy_account_records(&config.db).unwrap_or_default();
        let mut persisted_default_id = load_default_agy_account_id(&config.db).unwrap_or(None);
        let host_import_done = is_host_agy_import_done(&config.db).unwrap_or(false);

        // One-time non-destructive migration: import pre-existing host `~/.gemini/antigravity-cli/`
        // OAuth credentials into an isolated managed default account without disturbing host state.
        if !host_import_done && let Some(host_dir) = host_gemini_dir.as_deref() {
            if has_host_agy_oauth_credentials(host_dir) {
                let imported_id =
                    derive_unique_account_id(&config.db, "host").unwrap_or_else(|_| {
                        format!("host-{}", &uuid::Uuid::new_v4().simple().to_string()[..8])
                    });
                let profile_dir = resolve_agy_profile_dir(&config.state_dir, &imported_id);
                match import_host_agy_oauth_credentials(host_dir, &profile_dir) {
                    Ok(true) => {
                        let now = now_unix_millis();
                        let imported_record = AgyAccountRecord {
                            id: imported_id.clone(),
                            label: String::new(),
                            auth_method: AgyAuthMethod::OAuthPersonal,
                            gcp_project: None,
                            gcp_location: None,
                            profile_dir: profile_dir.to_string_lossy().to_string(),
                            created_at: now,
                            updated_at: now,
                        };
                        if let Err(error) = save_agy_account_record(&config.db, &imported_record) {
                            eprintln!(
                                "[ads-http] failed to persist imported host agy account: {error}"
                            );
                        } else {
                            if let Some(legacy_quota) = cached_quotas.remove(AGY_DEFAULT_ACCOUNT_ID)
                            {
                                let _ =
                                    save_agy_usage_quota(&config.db, &imported_id, &legacy_quota);
                                let _ = delete_agy_usage_quota(&config.db, AGY_DEFAULT_ACCOUNT_ID);
                                cached_quotas.insert(imported_id.clone(), legacy_quota);
                            }
                            let _ = save_default_agy_account_id(&config.db, &imported_id);
                            let _ = mark_host_agy_import_done(&config.db);
                            persisted_default_id = Some(imported_id);
                            records.push(imported_record);
                        }
                    }
                    Ok(false) => {
                        let _ = mark_host_agy_import_done(&config.db);
                    }
                    Err(error) => {
                        eprintln!(
                            "[ads-http] failed to import host agy OAuth credentials: {error}"
                        );
                    }
                }
            } else {
                let _ = mark_host_agy_import_done(&config.db);
            }
        }

        records.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let effective_default_id = if records.is_empty() {
            if persisted_default_id.is_some() {
                let _ = clear_default_agy_account_id(&config.db);
            }
            None
        } else if persisted_default_id
            .as_deref()
            .is_some_and(|id| records.iter().any(|record| record.id == id))
        {
            persisted_default_id
        } else {
            let fallback_id = records[0].id.clone();
            let _ = save_default_agy_account_id(&config.db, &fallback_id);
            Some(fallback_id)
        };

        // Register all managed isolated `agy` accounts uniformly.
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
            let is_default = effective_default_id.as_deref() == Some(record.id.as_str());
            let probe = initial_agy_probe_state(&driver_cfg, is_default);
            let runner = build_agy_runner(
                config.db.clone(),
                driver_cfg.clone(),
                &agent_id,
                Some(&record.id),
            );
            let entry_gen = generation_seq;
            generation_seq += 1;
            let usage_quota = cached_quotas.remove(&record.id);
            let profile_dir = PathBuf::from(&record.profile_dir);
            agy_entries.insert(
                agent_id.clone(),
                ManagedAgyRuntime {
                    generation: entry_gen,
                    account_id: record.id,
                    agent_id,
                    label: record.label,
                    is_default,
                    auth_method: record.auth_method,
                    gcp_project: record.gcp_project,
                    gcp_location: record.gcp_location,
                    has_api_key,
                    profile_dir,
                    created_at: record.created_at,
                    driver_config: driver_cfg,
                    runner,
                    probe,
                    usage_quota,
                },
            );
        }

        Arc::new(Self {
            db: config.db,
            credentials,
            state_dir: config.state_dir,
            host_gemini_dir,
            default_workspace_root: config.default_workspace_root,
            preferred_default_agent_id: config.preferred_default_agent_id,
            native_runner: config.native_runner,
            native_scheduler: config.native_scheduler,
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

    pub fn default_agy_account_id(&self) -> Option<String> {
        let entries = self.agy_entries.read().expect("agy entries read lock");
        default_agy_entry(&entries).map(|entry| entry.account_id.clone())
    }

    /// Resolves a runtime agent ID: maps the legacy/default `"agy"` alias dynamically to the
    /// current default managed Antigravity account's runtime ID (`"agy:<default_account_id>"`).
    pub fn resolve_runtime_agent_id(&self, agent_id: &str) -> Option<String> {
        let trimmed = agent_id.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.eq_ignore_ascii_case(AGY_DEFAULT_AGENT_ID) {
            let entries = self.agy_entries.read().expect("agy entries read lock");
            return default_agy_entry(&entries).map(|entry| entry.agent_id.clone());
        }
        Some(trimmed.to_string())
    }

    fn resolve_target_account_id(&self, raw: &str) -> Result<String, RuntimeApiError> {
        let trimmed = raw.trim().to_ascii_lowercase();
        if is_reserved_account_id(&trimmed) {
            return self.default_agy_account_id().ok_or_else(|| {
                RuntimeApiError::NotFound(
                    "No default Antigravity account is configured.".to_string(),
                )
            });
        }
        validate_account_id(&trimmed)
    }

    pub fn list_agents(&self) -> Vec<RuntimeAgentDescriptor> {
        let mut agents = Vec::new();
        if self.native_runner.is_some() {
            agents.push(RuntimeAgentDescriptor {
                id: NATIVE_AGENT_ID.to_string(),
                name: "Native".to_string(),
                kind: "native".to_string(),
                ready: true,
                is_default: None,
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
                is_default: None,
                error: describe_codex_probe_error(&codex_probe),
                account_id: None,
                auth_method: ready.then(|| codex_probe.auth_method.clone()).flatten(),
                version: codex_probe.version.clone(),
                account_email: ready.then(|| codex_probe.account_email.clone()).flatten(),
                tier: None,
            });
        }

        let agy_entries = self.agy_entries.read().expect("agy entries read lock");
        // Emit the current default Antigravity account first, followed by remaining isolated accounts.
        for entry in ordered_agy_entries(&agy_entries) {
            agents.push(entry_to_descriptor(entry));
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

    pub fn resolve_active_agent_for_lane(&self, logical_history_key: &str) -> String {
        if let Ok(Some(saved)) = load_lane_agent(&self.db, logical_history_key)
            && let Some(resolved) = self.resolve_runtime_agent_id(&saved)
            && self.is_agent_ready(&resolved).is_ok()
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
                && is_codex_db_model(&model)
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
            let Some(resolved_target) = self.resolve_runtime_agent_id(target) else {
                return Ok(None);
            };
            let first_value = {
                let entries = self.agy_entries.read().expect("agy entries read lock");
                entries
                    .get(&resolved_target)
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
                return self.resolve_catalog_model_for_agent(connection, &resolved_target, &value);
            }
        }

        Ok(None)
    }

    pub fn is_agent_ready(&self, agent_id: &str) -> Result<(), String> {
        let target = agent_id.trim();
        if target.is_empty() {
            return Err("Agent ID is required.".to_string());
        }
        let Some(resolved_target) = self.resolve_runtime_agent_id(target) else {
            return Err(
                "No Antigravity account is configured. Add one in Settings -> Runtimes."
                    .to_string(),
            );
        };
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
            let resolved_target = self.resolve_runtime_agent_id(target)?;
            let entries = self.agy_entries.read().expect("agy entries read lock");
            let entry = entries.get(&resolved_target)?;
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
        let Some(resolved_target) = self.resolve_runtime_agent_id(target) else {
            return Err(
                "No Antigravity account is configured. Add one in Settings -> Runtimes."
                    .to_string(),
            );
        };
        let entries = self.agy_entries.read().expect("agy entries read lock");
        let Some(entry) = entries.get(&resolved_target) else {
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
        if let Some(resolved) = self.resolve_runtime_agent_id(agent_id)
            && let Some(entry) = self
                .agy_entries
                .read()
                .expect("agy entries read lock")
                .get(&resolved)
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
        if let Some(resolved) = self.resolve_runtime_agent_id(&target)
            && let Some(entry) = self
                .agy_entries
                .read()
                .expect("agy entries read lock")
                .get(&resolved)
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
        let ordered = ordered_agy_entries(&entries);

        let mut model_order: Vec<String> = Vec::new();
        let mut by_model_id: HashMap<String, AggregatedModel> = HashMap::new();
        for entry in ordered {
            if entry.probe.status != AgyProbeStatus::Ready {
                continue;
            }
            let mut agent_tags = vec![entry.agent_id.clone()];
            if entry.is_default {
                agent_tags.push(AGY_DEFAULT_AGENT_ID.to_string());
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
                    for tag in &agent_tags {
                        if !existing.allowed_agents.contains(tag) {
                            existing.allowed_agents.push(tag.clone());
                        }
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
                            allowed_agents: agent_tags.clone(),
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
        let ordered = ordered_agy_entries(&entries);
        let mut views = Vec::with_capacity(ordered.len());
        for entry in ordered {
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
                "Account ID '{id}' is reserved."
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
            let host_gemini_dir = self.host_gemini_dir.clone();
            let label_for_db = label_input.clone();
            let gcp_project_for_db = gcp_project.clone();
            let gcp_location_for_db = gcp_location.clone();
            let submitted_for_db = submitted_api_key.clone();

            let (account_id, record, effective_api_key, auth_changed, is_default) =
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

                    let current_default_id = load_default_agy_account_id(&db)?;
                    let is_default = if existing.is_some() {
                        current_default_id.as_deref() == Some(account_id.as_str())
                    } else {
                        existing_records.is_empty() || current_default_id.is_none()
                    };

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
                            if existing
                                .as_ref()
                                .is_some_and(|prev| prev.auth_method.uses_browser())
                            {
                                let _ = logout_agy_profile(&profile_dir);
                                if is_default && let Some(host_dir) = host_gemini_dir.as_deref() {
                                    let _ = clear_host_agy_oauth_credentials(host_dir);
                                }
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
                    if is_default && current_default_id.as_deref() != Some(account_id.as_str()) {
                        save_default_agy_account_id(&db, &account_id)?;
                    }
                    if auth_changed {
                        delete_agy_usage_quota(&db, &account_id)?;
                    }
                    Ok((
                        account_id,
                        record,
                        effective_api_key,
                        auth_changed,
                        is_default,
                    ))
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
            );
            let mut initial = initial_agy_probe_state(&driver_config, is_default);
            if auth_method.uses_browser() && initial.status != AgyProbeStatus::BinaryNotFound {
                initial.status = AgyProbeStatus::AuthenticationRequired;
                initial.message =
                    Some("Sign in required for this Antigravity account.".to_string());
            }

            let generation = self.alloc_generation();
            let profile_dir = PathBuf::from(&record.profile_dir);
            let old_runner = {
                let mut entries = self.agy_entries.write().expect("agy entries write lock");
                let preserved_usage_quota = (!auth_changed)
                    .then(|| {
                        entries
                            .get(&agent_id)
                            .and_then(|old| old.usage_quota.clone())
                    })
                    .flatten();
                if is_default {
                    for existing_entry in entries.values_mut() {
                        existing_entry.is_default = false;
                    }
                }
                entries
                    .insert(
                        agent_id.clone(),
                        ManagedAgyRuntime {
                            generation,
                            account_id: account_id.clone(),
                            agent_id: agent_id.clone(),
                            label: record.label.clone(),
                            is_default,
                            auth_method: record.auth_method,
                            gcp_project: record.gcp_project.clone(),
                            gcp_location: record.gcp_location.clone(),
                            has_api_key: effective_api_key.is_some(),
                            profile_dir,
                            created_at: record.created_at,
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

    pub async fn set_default_agy_account(
        &self,
        account_id: &str,
    ) -> Result<AgyAccountView, RuntimeApiError> {
        let _mutation = self.mutation_lock.lock().await;
        let account_id = self.resolve_target_account_id(account_id)?;

        let (agent_id, profile_dir, auth_method, previous_default_was_oauth) = {
            let entries = self.agy_entries.read().expect("agy entries read lock");
            let previous_default_was_oauth =
                default_agy_entry(&entries).is_some_and(|entry| entry.auth_method.uses_browser());
            let entry = find_entry_by_account_id(&entries, &account_id).ok_or_else(|| {
                RuntimeApiError::NotFound(format!("Unknown Antigravity account '{account_id}'."))
            })?;
            (
                entry.agent_id.clone(),
                entry.profile_dir.clone(),
                entry.auth_method,
                previous_default_was_oauth,
            )
        };

        let db = self.db.clone();
        let host_gemini_dir = self.host_gemini_dir.clone();
        let id_for_db = account_id.clone();
        tokio::task::spawn_blocking(move || -> Result<(), RuntimeApiError> {
            if let Some(host_dir) = host_gemini_dir.as_deref() {
                if auth_method.uses_browser() {
                    sync_agy_profile_credentials_to_host(&profile_dir, host_dir)
                        .map_err(|error| RuntimeApiError::Internal(error.to_string()))?;
                } else if previous_default_was_oauth {
                    clear_host_agy_oauth_credentials(host_dir)
                        .map_err(|error| RuntimeApiError::Internal(error.to_string()))?;
                }
            }
            save_default_agy_account_id(&db, &id_for_db)?;
            Ok(())
        })
        .await
        .map_err(|error| RuntimeApiError::Internal(error.to_string()))??;

        {
            let mut entries = self.agy_entries.write().expect("agy entries write lock");
            if !entries.contains_key(&agent_id) {
                return Err(RuntimeApiError::NotFound(format!(
                    "Unknown Antigravity account '{account_id}'."
                )));
            }
            for entry in entries.values_mut() {
                entry.is_default = entry.account_id == account_id;
            }
        }

        self.broadcast_agents_snapshot();
        self.account_view_by_id(&account_id).await
    }

    pub async fn delete_agy_account(&self, account_id: &str) -> Result<bool, RuntimeApiError> {
        let trimmed = account_id.trim().to_ascii_lowercase();
        let validated_non_reserved = if is_reserved_account_id(&trimmed) {
            None
        } else {
            Some(validate_account_id(&trimmed)?)
        };

        let _mutation = self.mutation_lock.lock().await;
        let account_id = match validated_non_reserved {
            Some(id) => id,
            None => {
                let Some(current_default) = self.default_agy_account_id() else {
                    return Ok(false);
                };
                current_default
            }
        };
        if let Some(active) = self.active_logins.lock().await.remove(&account_id) {
            active.handle.cancel().await;
        }

        let agent_id = agy_agent_id(&account_id);
        let (removed_entry, promoted) = {
            let mut entries = self.agy_entries.write().expect("agy entries write lock");
            let removed = entries.remove(&agent_id);
            let was_default = removed.as_ref().is_some_and(|entry| entry.is_default);
            let promoted = if was_default {
                select_next_default_entry(&entries).map(|entry| {
                    (
                        entry.account_id.clone(),
                        entry.agent_id.clone(),
                        entry.profile_dir.clone(),
                        entry.auth_method,
                    )
                })
            } else {
                None
            };
            if let Some((_, ref promoted_agent_id, _, _)) = promoted {
                for entry in entries.values_mut() {
                    entry.is_default = entry.agent_id == *promoted_agent_id;
                }
            }
            (removed, promoted)
        };
        let (was_default, was_oauth) = match removed_entry {
            Some(entry) => {
                let was_default = entry.is_default;
                let was_oauth = entry.auth_method.uses_browser();
                entry.runner.shutdown().await;
                (was_default, was_oauth)
            }
            None => (false, false),
        };

        let db = self.db.clone();
        let credentials = self.credentials.clone();
        let state_dir = self.state_dir.clone();
        let host_gemini_dir = self.host_gemini_dir.clone();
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
                if was_default {
                    match promoted {
                        Some((promoted_id, _, promoted_profile_dir, promoted_auth)) => {
                            save_default_agy_account_id(&db, &promoted_id)?;
                            if let Some(host_dir) = host_gemini_dir.as_deref() {
                                if promoted_auth.uses_browser() {
                                    if let Err(error) = sync_agy_profile_credentials_to_host(
                                        &promoted_profile_dir,
                                        host_dir,
                                    ) {
                                        eprintln!(
                                            "[ads-http] failed syncing promoted default agy credentials to host: {error}"
                                        );
                                    }
                                } else if was_oauth {
                                    let _ = clear_host_agy_oauth_credentials(host_dir);
                                }
                            }
                        }
                        None => {
                            clear_default_agy_account_id(&db)?;
                            if was_oauth
                                && let Some(host_dir) = host_gemini_dir.as_deref()
                            {
                                let _ = clear_host_agy_oauth_credentials(host_dir);
                            }
                        }
                    }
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
        let account_id = self.resolve_target_account_id(account_id)?;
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
        let account_id = self.resolve_target_account_id(account_id)?;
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

        // Re-authenticating may bind a different identity: drop prior cached quota and, if
        // this account is the current default OAuth account, sync credentials to host CLI.
        self.finalize_completed_oauth_login(&account_id).await?;
        self.refresh_agy_account(&account_id).await
    }

    pub async fn cancel_agy_account_login(
        &self,
        account_id: &str,
    ) -> Result<bool, RuntimeApiError> {
        self.sweep_expired_logins().await;
        let account_id = self.resolve_target_account_id(account_id)?;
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
        let _mutation = self.mutation_lock.lock().await;
        let account_id = self.resolve_target_account_id(account_id)?;
        if let Some(active) = self.active_logins.lock().await.remove(&account_id) {
            active.handle.cancel().await;
        }

        let new_generation = self.alloc_generation();
        let (agent_id, runner, profile_dir, was_default) = {
            let mut entries = self.agy_entries.write().expect("agy entries write lock");
            let entry = entries
                .values_mut()
                .find(|entry| entry.account_id == account_id)
                .ok_or_else(|| {
                    RuntimeApiError::NotFound(format!(
                        "Unknown Antigravity account '{account_id}'."
                    ))
                })?;
            if !entry.auth_method.uses_browser() {
                return Err(RuntimeApiError::BadRequest(
                    "Sign-out is only supported for OAuth Antigravity accounts.".to_string(),
                ));
            }
            entry.generation = new_generation;
            (
                entry.agent_id.clone(),
                Arc::clone(&entry.runner),
                entry.profile_dir.clone(),
                entry.is_default,
            )
        };

        runner.shutdown().await;
        let db = self.db.clone();
        let host_gemini_dir = self.host_gemini_dir.clone();
        let id_for_db = account_id.clone();
        tokio::task::spawn_blocking(move || -> Result<(), RuntimeApiError> {
            logout_agy_profile(&profile_dir)
                .map_err(|error| RuntimeApiError::Internal(error.to_string()))?;
            delete_agy_usage_quota(&db, &id_for_db)?;
            if was_default && let Some(host_dir) = host_gemini_dir.as_deref() {
                clear_host_agy_oauth_credentials(host_dir)
                    .map_err(|error| RuntimeApiError::Internal(error.to_string()))?;
            }
            Ok(())
        })
        .await
        .map_err(|error| RuntimeApiError::Internal(error.to_string()))??;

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

    async fn finalize_completed_oauth_login(
        &self,
        account_id: &str,
    ) -> Result<(), RuntimeApiError> {
        let _mutation = self.mutation_lock.lock().await;
        let agent_id = agy_agent_id(account_id);
        let (is_default, uses_browser, profile_dir, runner) = {
            let entries = self.agy_entries.read().expect("agy entries read lock");
            let Some(entry) = entries.get(&agent_id) else {
                return Err(RuntimeApiError::Conflict(
                    "Account was removed while completing sign-in.".to_string(),
                ));
            };
            (
                entry.is_default,
                entry.auth_method.uses_browser(),
                entry.profile_dir.clone(),
                Arc::clone(&entry.runner),
            )
        };
        runner.shutdown().await;
        let db = self.db.clone();
        let host_gemini_dir = self.host_gemini_dir.clone();
        let id_for_db = account_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<(), RuntimeApiError> {
            delete_agy_usage_quota(&db, &id_for_db)?;
            if is_default
                && uses_browser
                && let Some(host_dir) = host_gemini_dir.as_deref()
            {
                sync_agy_profile_credentials_to_host(&profile_dir, host_dir)
                    .map_err(|error| RuntimeApiError::Internal(error.to_string()))?;
            }
            Ok(())
        })
        .await
        .map_err(|error| RuntimeApiError::Internal(error.to_string()))??;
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
        if let Some(rest) = candidate
            .get(..4)
            .filter(|prefix| prefix.eq_ignore_ascii_case("agy:"))
            .and_then(|_| candidate.get(4..))
        {
            return self.resolve_target_account_id(rest);
        }
        self.default_agy_account_id().ok_or_else(|| {
            RuntimeApiError::NotFound("No Antigravity account is configured.".to_string())
        })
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
        let account_id = self.resolve_target_account_id(account_id)?;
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
        let account_id = self.resolve_target_account_id(account_id)?;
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
    format!("{AGY_DEFAULT_AGENT_ID}:{account_id}")
}

fn agy_credential_profile(account_id: &str) -> String {
    format!("agy-account-{account_id}")
}

fn is_reserved_account_id(account_id: &str) -> bool {
    account_id == AGY_DEFAULT_ACCOUNT_ID || account_id == AGY_DEFAULT_AGENT_ID
}

fn default_agy_entry(entries: &BTreeMap<String, ManagedAgyRuntime>) -> Option<&ManagedAgyRuntime> {
    entries.values().find(|entry| entry.is_default)
}

fn ordered_agy_entries(entries: &BTreeMap<String, ManagedAgyRuntime>) -> Vec<&ManagedAgyRuntime> {
    let mut ordered: Vec<&ManagedAgyRuntime> = entries.values().collect();
    ordered.sort_by(|a, b| {
        (!a.is_default)
            .cmp(&(!b.is_default))
            .then_with(|| a.created_at.cmp(&b.created_at))
            .then_with(|| a.account_id.cmp(&b.account_id))
    });
    ordered
}

fn select_next_default_entry(
    entries: &BTreeMap<String, ManagedAgyRuntime>,
) -> Option<&ManagedAgyRuntime> {
    let mut candidates: Vec<&ManagedAgyRuntime> = entries.values().collect();
    candidates.sort_by(|a, b| {
        let a_ready = a.probe.status == AgyProbeStatus::Ready;
        let b_ready = b.probe.status == AgyProbeStatus::Ready;
        (!a_ready)
            .cmp(&(!b_ready))
            .then_with(|| a.created_at.cmp(&b.created_at))
            .then_with(|| a.account_id.cmp(&b.account_id))
    });
    candidates.into_iter().next()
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

fn build_codex_runner(db: StateDb, driver_config: CodexDriverConfig) -> Arc<AcpPromptRunner> {
    let driver: Arc<dyn AcpDriver> = Arc::new(CodexDriver::new(driver_config));
    let runner_cfg = AcpPromptRunnerConfig::new(driver).with_agent_id(CODEX_AGENT_ID);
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
        .with_binary(binary)
        .with_system_prompt_append(AGY_ADS_HOST_SYSTEM_PROMPT_APPEND);
    cfg.probe_timeout = probe_timeout;
    cfg
}

fn build_agy_runner(
    db: StateDb,
    driver_config: AgyDriverConfig,
    agent_id: &str,
    account_id: Option<&str>,
) -> Arc<AcpPromptRunner> {
    let driver: Arc<dyn AcpDriver> = Arc::new(AgyDriver::new(driver_config));
    let mut runner_cfg = AcpPromptRunnerConfig::new(driver).with_agent_id(agent_id);
    if let Some(account_id) = account_id {
        runner_cfg = runner_cfg.with_account_id(account_id);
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
    RuntimeAgentDescriptor {
        id: entry.agent_id.clone(),
        name: resolve_account_display_label(entry),
        kind: "agy".to_string(),
        ready,
        is_default: Some(entry.is_default),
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

pub(crate) fn load_default_agy_account_id_from_conn(
    connection: &rusqlite::Connection,
) -> StateResult<Option<String>> {
    connection
        .query_row(
            "SELECT value FROM kv_state WHERE namespace = ?1 AND key = ?2",
            params![AGY_DEFAULT_ACCOUNT_NAMESPACE, AGY_DEFAULT_ACCOUNT_KEY],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map(|opt| {
            opt.map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })
        .map_err(StateError::from)
}

fn load_default_agy_account_id(db: &StateDb) -> StateResult<Option<String>> {
    let connection = db.connect()?;
    load_default_agy_account_id_from_conn(&connection)
}

fn save_default_agy_account_id(db: &StateDb, account_id: &str) -> StateResult<()> {
    let connection = db.connect()?;
    connection.execute(
        "INSERT INTO kv_state (namespace, key, value, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(namespace, key) DO UPDATE SET
           value = excluded.value,
           updated_at = excluded.updated_at",
        params![
            AGY_DEFAULT_ACCOUNT_NAMESPACE,
            AGY_DEFAULT_ACCOUNT_KEY,
            account_id.trim(),
            now_unix_millis()
        ],
    )?;
    Ok(())
}

fn clear_default_agy_account_id(db: &StateDb) -> StateResult<()> {
    let connection = db.connect()?;
    connection.execute(
        "DELETE FROM kv_state WHERE namespace = ?1 AND key = ?2",
        params![AGY_DEFAULT_ACCOUNT_NAMESPACE, AGY_DEFAULT_ACCOUNT_KEY],
    )?;
    Ok(())
}

fn is_host_agy_import_done(db: &StateDb) -> StateResult<bool> {
    let connection = db.connect()?;
    let value = connection
        .query_row(
            "SELECT value FROM kv_state WHERE namespace = ?1 AND key = ?2",
            params![AGY_DEFAULT_ACCOUNT_NAMESPACE, AGY_HOST_IMPORT_DONE_KEY],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    Ok(value.is_some())
}

fn mark_host_agy_import_done(db: &StateDb) -> StateResult<()> {
    let connection = db.connect()?;
    connection.execute(
        "INSERT INTO kv_state (namespace, key, value, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(namespace, key) DO UPDATE SET
           value = excluded.value,
           updated_at = excluded.updated_at",
        params![
            AGY_DEFAULT_ACCOUNT_NAMESPACE,
            AGY_HOST_IMPORT_DONE_KEY,
            "1",
            now_unix_millis()
        ],
    )?;
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_isolated_agy_driver_config_attaches_host_runtime_guidance() {
        let record = AgyAccountRecord {
            id: "work".to_string(),
            label: "Work".to_string(),
            profile_dir: "/tmp/agy-work".to_string(),
            auth_method: AgyAuthMethod::OAuthPersonal,
            gcp_project: None,
            gcp_location: None,
            created_at: 1,
            updated_at: 1,
        };
        let cfg = build_isolated_agy_driver_config("agy", Duration::from_secs(30), &record, None);
        assert_eq!(
            cfg.system_prompt_append.as_deref(),
            Some(AGY_ADS_HOST_SYSTEM_PROMPT_APPEND)
        );
    }
}
