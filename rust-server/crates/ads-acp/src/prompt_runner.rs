use std::collections::{HashMap, HashSet};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use ads_contract::time::now_unix_millis;
use ads_contract::ws::HistoryEntry;
use ads_runtime::scheduler::{
    ScheduleExecuteFuture, ScheduleExecutor, SchedulerExecutionInput, normalize_workspace_root,
};
use ads_runtime::{
    ContextHandoffBuildInput, ContextHandoffDecision, LaneTurn, LaneTurnKey, LaneTurnKind,
    PromptEventEmitter, PromptQueueDeferredResume, PromptQueueFuture, PromptQueueRunOutcome,
    PromptQueueRunner, PromptRunContext, build_context_handoff,
    build_context_handoff_with_snapshot, compose_prompt_with_handoff, decide_handoff_mode,
    estimate_handoff_tokens, resolve_handoff_token_cap,
};
use ads_state::{
    CONTEXT_HANDOFF_WATERMARK_NAMESPACE, ContextHandoffWatermark,
    DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION, DEFAULT_HISTORY_MAX_TEXT_LENGTH, HistoryAddOutcome,
    HistoryStore, IndexedHistoryEntry, PromptExecutionMetadata, SESSION_CONTEXT_USAGE_NAMESPACE,
    SessionContextUsageSnapshot, StateDb, StateError, StateResult,
    build_client_message_history_kind, build_session_context_usage_key, context_models_compatible,
    history_client_message_id, is_intermediate_assistant_history_kind,
    load_context_handoff_watermark, save_context_handoff_watermark, save_session_context_usage,
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::bridge::{AcpStreamEvent, AutoApprovePermissionHandler};
use crate::driver::AcpDriver;
use crate::drivers::{
    AGY_QUOTA_CONTINUATION_PROMPT, AGY_QUOTA_MAX_AUTO_RESUME_DELAY_MS, AgyUsageQuotaError,
    AgyUsageQuotaSnapshot, check_agy_usage_quota_blocked_until_ms,
    resolve_agy_quota_max_auto_resumes, resolve_agy_quota_resume_buffer_ms,
    resolve_agy_usage_quota_reset_at_ms, strip_trailing_agy_quota_banner,
};
use crate::error::{QuotaExhaustedDetails, VerificationRequiredDetails};
use crate::protocol::{ConfigOptionsState, ContentBlock, SessionMode, StopReason};
use crate::session::{
    AcpPromptRequest, AcpTurnLiveness, BackgroundSubagentState, DesiredConfigAlignment,
    WatchdogTimeoutKind, spawn_turn_watchdog,
};
use crate::supervisor::{
    AcpSessionSupervisor, AcpSupervisorConfig, SessionAttachMode, SupervisedSessionRequest,
    SupervisedTurnResult,
};

pub const ACP_THREAD_NAMESPACE: &str = "web_acp_thread";

pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
pub const DEFAULT_POST_OUTPUT_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
pub const ACP_POST_OUTPUT_IDLE_TIMEOUT_ENV: &str = "ADS_ACP_POST_OUTPUT_IDLE_TIMEOUT_MS";
const DEFAULT_MAX_IMAGE_BYTES: usize = 25 * 1024 * 1024;
const DEFAULT_MAX_REQUEST_IMAGE_BYTES: usize = 50 * 1024 * 1024;
const PROACTIVE_ROLLOVER_THRESHOLD_NUMERATOR: u128 = 92;
const PROACTIVE_ROLLOVER_THRESHOLD_DENOMINATOR: u128 = 100;
const PROACTIVE_ROLLOVER_IMAGE_TOKEN_ALLOWANCE: u64 = 8_192;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnSuccessMetrics {
    pub turn_generation: Option<u64>,
    pub elapsed_ms: i64,
    pub tool_call_count: usize,
    pub subagent_count: usize,
    pub workspace_root: PathBuf,
}

pub type TurnGenerationReader = Arc<dyn Fn() -> u64 + Send + Sync>;
pub type VerificationRequiredCallback =
    Arc<dyn Fn(VerificationRequiredDetails, Option<u64>) + Send + Sync>;
pub type TurnSucceededCallback = Arc<dyn Fn(TurnSuccessMetrics) + Send + Sync>;
pub type QuotaUsageCheckerFuture =
    Pin<Box<dyn Future<Output = Result<AgyUsageQuotaSnapshot, AgyUsageQuotaError>> + Send>>;
pub type QuotaUsageChecker = Arc<dyn Fn(PathBuf) -> QuotaUsageCheckerFuture + Send + Sync>;

#[derive(Clone)]
pub struct AcpPromptRunnerConfig {
    pub driver: Arc<dyn AcpDriver>,
    pub supervisor_config: AcpSupervisorConfig,
    pub agent_id: String,
    pub account_id: Option<String>,
    pub default_model: Option<String>,
    pub default_thought_level: Option<String>,
    pub idle_timeout: Option<Duration>,
    pub post_output_idle_timeout: Option<Duration>,
    pub upstream_retry_count: usize,
    pub retry_backoff_ms: Option<Vec<u64>>,
    pub max_history_entries_per_session: usize,
    pub max_history_text_length: usize,
    pub turn_generation_reader: Option<TurnGenerationReader>,
    pub on_verification_required: Option<VerificationRequiredCallback>,
    pub on_turn_succeeded: Option<TurnSucceededCallback>,
    pub quota_usage_checker: Option<QuotaUsageChecker>,
    pub quota_resume_buffer_ms: i64,
    pub max_quota_auto_resumes: u32,
    pub max_quota_auto_resume_delay_ms: i64,
    pub workspace_state_dir: Option<PathBuf>,
    pub workspaces_db_path: Option<PathBuf>,
}

impl AcpPromptRunnerConfig {
    pub fn new(driver: Arc<dyn AcpDriver>) -> Self {
        let agent_id = driver.id().to_string();
        Self {
            driver,
            supervisor_config: AcpSupervisorConfig::from_env(),
            agent_id,
            account_id: None,
            default_model: None,
            default_thought_level: None,
            idle_timeout: resolve_acp_idle_timeout(),
            post_output_idle_timeout: resolve_acp_post_output_idle_timeout(),
            upstream_retry_count: ads_native::resolve_transient_model_retry_count(),
            retry_backoff_ms: None,
            max_history_entries_per_session: DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
            max_history_text_length: DEFAULT_HISTORY_MAX_TEXT_LENGTH,
            turn_generation_reader: None,
            on_verification_required: None,
            on_turn_succeeded: None,
            quota_usage_checker: None,
            quota_resume_buffer_ms: resolve_agy_quota_resume_buffer_ms(),
            max_quota_auto_resumes: resolve_agy_quota_max_auto_resumes(),
            max_quota_auto_resume_delay_ms: AGY_QUOTA_MAX_AUTO_RESUME_DELAY_MS,
            workspace_state_dir: None,
            workspaces_db_path: None,
        }
    }

    pub fn with_agent_id(mut self, agent_id: impl Into<String>) -> Self {
        self.agent_id = agent_id.into();
        self
    }

    pub fn with_account_id(mut self, account_id: impl Into<String>) -> Self {
        let trimmed = account_id.into();
        self.account_id = (!trimmed.trim().is_empty()).then_some(trimmed);
        self
    }

    pub fn with_default_model(mut self, model: impl Into<String>) -> Self {
        let model = model.into();
        self.default_model = (!model.trim().is_empty()).then_some(model);
        self
    }

    pub fn with_default_thought_level(mut self, level: impl Into<String>) -> Self {
        let level = level.into();
        self.default_thought_level = (!level.trim().is_empty()).then_some(level);
        self
    }

    pub fn with_idle_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.idle_timeout = timeout;
        self
    }

    pub fn with_post_output_idle_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.post_output_idle_timeout = timeout;
        self
    }

    pub fn with_upstream_retry_count(mut self, count: usize) -> Self {
        self.upstream_retry_count = count;
        self
    }

    pub fn with_retry_backoff_ms(mut self, backoff_ms: Option<Vec<u64>>) -> Self {
        self.retry_backoff_ms = backoff_ms;
        self
    }

    pub fn with_supervisor_config(mut self, config: AcpSupervisorConfig) -> Self {
        self.supervisor_config = config;
        self
    }

    pub fn with_turn_generation_reader(mut self, reader: TurnGenerationReader) -> Self {
        self.turn_generation_reader = Some(reader);
        self
    }

    pub fn with_on_verification_required(mut self, callback: VerificationRequiredCallback) -> Self {
        self.on_verification_required = Some(callback);
        self
    }

    pub fn with_on_turn_succeeded(mut self, callback: TurnSucceededCallback) -> Self {
        self.on_turn_succeeded = Some(callback);
        self
    }

    pub fn with_quota_usage_checker(mut self, checker: QuotaUsageChecker) -> Self {
        self.quota_usage_checker = Some(checker);
        self
    }

    pub fn with_quota_resume_buffer_ms(mut self, buffer_ms: i64) -> Self {
        self.quota_resume_buffer_ms = buffer_ms.max(0);
        self
    }

    pub fn with_max_quota_auto_resumes(mut self, max_resumes: u32) -> Self {
        self.max_quota_auto_resumes = max_resumes;
        self
    }

    pub fn with_max_quota_auto_resume_delay_ms(mut self, max_delay_ms: i64) -> Self {
        self.max_quota_auto_resume_delay_ms = max_delay_ms.max(0);
        self
    }

    pub fn with_workspace_state_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.workspace_state_dir = Some(dir.into());
        self
    }

    pub fn with_workspaces_db_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.workspaces_db_path = Some(path.into());
        self
    }
}

enum QuotaResumeDecision {
    Schedule {
        deferred: PromptQueueDeferredResume,
        reset_at_ms: i64,
        scheduled_for_ms: i64,
        resume_mode: &'static str,
        next_attempt: u32,
        max_attempts: u32,
    },
    CannotSchedule {
        reason: &'static str,
        message: String,
        reset_at_ms: Option<i64>,
    },
}

struct ActiveTurnRegistration<'a> {
    active_turns: &'a StdMutex<HashMap<LaneTurnKey, watch::Sender<bool>>>,
    key: LaneTurnKey,
}

impl Drop for ActiveTurnRegistration<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.active_turns.lock() {
            guard.remove(&self.key);
        }
    }
}

pub struct AcpPromptRunner {
    db: StateDb,
    config: AcpPromptRunnerConfig,
    workspace_supervisor: Arc<AcpSessionSupervisor>,
    active_turns: StdMutex<HashMap<LaneTurnKey, watch::Sender<bool>>>,
    pre_answer_eof_sessions: StdMutex<HashMap<String, String>>,
    session_persist_lock: StdMutex<()>,
}

impl AcpPromptRunner {
    pub fn new(db: StateDb, config: AcpPromptRunnerConfig) -> Self {
        let workspace_supervisor = AcpSessionSupervisor::new(
            Arc::clone(&config.driver),
            Arc::new(AutoApprovePermissionHandler),
            config.supervisor_config.clone(),
        );
        Self {
            db,
            config,
            workspace_supervisor,
            active_turns: StdMutex::new(HashMap::new()),
            pre_answer_eof_sessions: StdMutex::new(HashMap::new()),
            session_persist_lock: StdMutex::new(()),
        }
    }

    pub fn agent_id(&self) -> &str {
        &self.config.agent_id
    }

    pub fn account_id(&self) -> Option<&str> {
        self.config.account_id.as_deref()
    }

    pub fn driver_id(&self) -> &str {
        self.config.driver.id()
    }

    /// Shuts down any live subprocess and forgets the in-memory cached ACP session ID for a
    /// specific lane storage key (used when switching or resetting a single lane without
    /// recycling unrelated projects).
    pub async fn discard_session(&self, storage_key: &str) {
        self.clear_pre_answer_eof_session(storage_key);
        self.workspace_supervisor.discard_session(storage_key).await;
    }

    /// Persists an explicit ACP session ID for `storage_key` under `session_persist_lock`
    /// so the next turn on that lane attaches via native `session/resume` or `session/load`.
    pub fn bind_session_id(&self, storage_key: &str, session_id: &str) -> StateResult<()> {
        let _persist = self
            .session_persist_lock
            .lock()
            .expect("acp session persist lock");
        self.clear_pre_answer_eof_session(storage_key);
        save_acp_session_id(&self.db, storage_key, session_id)
    }

    /// Cancels currently active turns, recycles all live ACP subprocesses, and clears both
    /// in-memory and persisted SQLite (`web_acp_thread`) session IDs for this runner so
    /// subsequent turns spawn fresh subprocesses with new sessions (for example after OAuth
    /// sign-out or re-authentication). Unlike [`Self::shutdown`], the runner remains reusable.
    pub async fn recycle(&self) {
        self.cancel_active_turns();
        self.clear_all_pre_answer_eof_sessions();
        let recycle = {
            let _persist = self
                .session_persist_lock
                .lock()
                .expect("acp session persist lock");
            let recycle = self.workspace_supervisor.begin_recycle_all(true);
            if let Err(error) = clear_acp_runner_session_states_with_retry(
                &self.db,
                self.config.driver.id(),
                self.config.account_id.as_deref(),
            ) {
                eprintln!(
                    "[ads-acp] failed to clear persisted ACP sessions on recycle for driver={} account={}: {error}",
                    self.config.driver.id(),
                    self.config.account_id.as_deref().unwrap_or("default"),
                );
            }
            recycle
        };
        recycle.finish().await;
    }

    /// Permanently shuts down the runner, cancels active turns, stops its idle reaper, and
    /// rejects all future turns. Intended only for server/registry teardown.
    pub async fn shutdown(&self) {
        self.cancel_active_turns();
        self.workspace_supervisor.shutdown_all().await;
    }

    fn cancel_active_turns(&self) {
        let active_cancels: Vec<watch::Sender<bool>> = self
            .active_turns
            .lock()
            .expect("active acp turns")
            .values()
            .cloned()
            .collect();
        for cancel_tx in active_cancels {
            let _ = cancel_tx.send(true);
        }
    }

    fn record_pre_answer_eof_session(&self, storage_key: &str, session_id: &str) {
        let sid = session_id.trim();
        if sid.is_empty() {
            return;
        }
        self.pre_answer_eof_sessions
            .lock()
            .expect("pre-answer eof sessions lock")
            .insert(storage_key.to_string(), sid.to_string());
    }

    fn matches_pre_answer_eof_session(&self, storage_key: &str, session_id: &str) -> bool {
        let sid = session_id.trim();
        if sid.is_empty() {
            return false;
        }
        self.pre_answer_eof_sessions
            .lock()
            .expect("pre-answer eof sessions lock")
            .get(storage_key)
            .is_some_and(|recorded| recorded == sid)
    }

    fn clear_pre_answer_eof_session(&self, storage_key: &str) {
        self.pre_answer_eof_sessions
            .lock()
            .expect("pre-answer eof sessions lock")
            .remove(storage_key);
    }

    fn clear_all_pre_answer_eof_sessions(&self) {
        self.pre_answer_eof_sessions
            .lock()
            .expect("pre-answer eof sessions lock")
            .clear();
    }

    fn has_running_lane_background_subagent(&self, entry: &LaneTurn) -> bool {
        // Fail closed on transient SQLite connect/query errors so broken-session recovery never
        // risks discarding a session that may still own active background subagent work.
        let Ok(conn) = self.db.connect() else {
            return true;
        };
        ads_state::has_running_background_subagent_for_lane(
            &conn,
            &entry.auth_user_id,
            &entry.session_id,
            &entry.logical_history_key,
        )
        .unwrap_or(true)
    }

    #[allow(clippy::too_many_arguments)]
    fn save_turn_watermark(
        &self,
        storage_key: &str,
        turn_epoch: u64,
        session_id: &str,
        history: &HistoryStore,
        history_key: &str,
        usage: Option<&crate::protocol::UsageUpdateInfo>,
        model: Option<&str>,
        updated_at: i64,
    ) -> StateResult<()> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return Ok(());
        }
        let _persist = self
            .session_persist_lock
            .lock()
            .expect("acp session persist lock");
        if self.workspace_supervisor.epoch() != turn_epoch {
            return Ok(());
        }
        let connection = self.db.connect()?;
        let latest_history_id = history
            .latest_entry_id(&connection, history_key)?
            .unwrap_or(0);
        let prev = load_context_handoff_watermark(&connection, storage_key)?;
        let prev_same_session = prev
            .as_ref()
            .filter(|wm| wm.session_id.trim() == session_id);
        let incoming_used = usage.and_then(|u| u.used).filter(|v| *v > 0);
        let incoming_size = usage.and_then(|u| u.size).filter(|v| *v > 0);
        let incoming_model = model.map(str::trim).filter(|v| !v.is_empty());
        let prev_model_compatible = prev_same_session
            .is_some_and(|wm| context_models_compatible(incoming_model, wm.last_model.as_deref()));
        let last_context_used = incoming_used.or_else(|| {
            prev_same_session
                .and_then(|wm| wm.last_context_used)
                .filter(|v| *v > 0)
        });
        let last_context_size = incoming_size.or_else(|| {
            prev_model_compatible
                .then(|| {
                    prev_same_session
                        .and_then(|wm| wm.last_context_size)
                        .filter(|v| *v > 0)
                })
                .flatten()
        });
        let normalized_model = incoming_model
            .map(str::to_string)
            .or_else(|| prev_same_session.and_then(|wm| wm.last_model.clone()));
        save_context_handoff_watermark(
            &connection,
            storage_key,
            &ContextHandoffWatermark {
                session_id: session_id.to_string(),
                last_seen_history_id: latest_history_id,
                last_context_used,
                last_context_size,
                last_model: normalized_model.clone(),
                updated_at,
            },
        )?;
        let has_fresh_usage = incoming_used.is_some() || incoming_size.is_some();
        if (has_fresh_usage || prev_model_compatible)
            && (last_context_used.is_some() || last_context_size.is_some())
        {
            let _ = save_session_context_usage(
                &connection,
                self.config.driver.id(),
                session_id,
                &SessionContextUsageSnapshot {
                    used: last_context_used,
                    size: last_context_size,
                    model: normalized_model,
                    updated_at,
                },
            );
        }
        Ok(())
    }

    fn history(&self, namespace: &str) -> HistoryStore {
        HistoryStore::new(
            namespace,
            self.config.max_history_entries_per_session,
            self.config.max_history_text_length,
        )
    }

    fn add_error_history(&self, entry: &LaneTurn, message: &str) -> StateResult<()> {
        if entry.payload.get("skipHistoryPersist") == Some(&Value::Bool(true)) {
            return Ok(());
        }
        let connection = self.db.connect()?;
        let history = self.history(&entry.lane_namespace);
        let kind = if entry.kind == LaneTurnKind::AgentHandoff
            || entry.payload.get("origin").and_then(Value::as_str) == Some("agent")
        {
            format!("agent_message_error:{}", entry.client_message_id)
        } else {
            "error".to_string()
        };
        history.add(
            &connection,
            &entry.history_key,
            HistoryEntry {
                role: "status".to_string(),
                text: message.to_string(),
                ts: now_unix_millis(),
                kind: Some(kind),
            },
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn fail_after_user_persisted(
        &self,
        entry: &LaneTurn,
        context: &PromptRunContext,
        turn_started_at: i64,
        message: String,
        code: &str,
        auth_required: bool,
        retryable: bool,
    ) -> StateResult<PromptQueueRunOutcome> {
        self.fail_after_user_persisted_with_details(
            entry,
            context,
            turn_started_at,
            message,
            code,
            auth_required,
            retryable,
            None,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn fail_after_user_persisted_with_verification(
        &self,
        entry: &LaneTurn,
        context: &PromptRunContext,
        turn_started_at: i64,
        message: String,
        code: &str,
        auth_required: bool,
        retryable: bool,
        verification: Option<&VerificationRequiredDetails>,
    ) -> StateResult<PromptQueueRunOutcome> {
        self.fail_after_user_persisted_with_details(
            entry,
            context,
            turn_started_at,
            message,
            code,
            auth_required,
            retryable,
            verification,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn fail_after_user_persisted_with_quota(
        &self,
        entry: &LaneTurn,
        context: &PromptRunContext,
        turn_started_at: i64,
        message: String,
        code: &str,
        auth_required: bool,
        retryable: bool,
        reset_at_ms: Option<i64>,
        quota_reason: Option<&str>,
    ) -> StateResult<PromptQueueRunOutcome> {
        self.fail_after_user_persisted_with_details(
            entry,
            context,
            turn_started_at,
            message,
            code,
            auth_required,
            retryable,
            None,
            reset_at_ms,
            quota_reason,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn fail_after_user_persisted_with_details(
        &self,
        entry: &LaneTurn,
        context: &PromptRunContext,
        turn_started_at: i64,
        message: String,
        code: &str,
        auth_required: bool,
        retryable: bool,
        verification: Option<&VerificationRequiredDetails>,
        reset_at_ms: Option<i64>,
        quota_reason: Option<&str>,
    ) -> StateResult<PromptQueueRunOutcome> {
        let completed_at = now_unix_millis().max(turn_started_at);
        let is_stopped = code == "turn_cancelled";
        let outcome = if is_stopped { "stopped" } else { "failed" };
        if entry.payload.get("skipHistoryPersist") != Some(&Value::Bool(true)) {
            let connection = self.db.connect()?;
            self.history(&entry.lane_namespace)
                .update_prompt_execution_metadata(
                    &connection,
                    &entry.history_key,
                    &entry.client_message_id,
                    &PromptExecutionMetadata {
                        turn_started_at: Some(turn_started_at),
                        turn_completed_at: Some(completed_at),
                        turn_outcome: Some(outcome.to_string()),
                        ..PromptExecutionMetadata::default()
                    },
                )?;
        }
        self.add_error_history(entry, &message)?;
        emit_error_event(
            context,
            &entry.client_message_id,
            &message,
            code,
            auth_required,
            retryable,
            is_stopped,
            outcome,
            turn_started_at,
            completed_at,
            verification,
            reset_at_ms,
            quota_reason,
        );
        Ok(PromptQueueRunOutcome::failure(message))
    }

    async fn resolve_quota_resume_plan(
        &self,
        entry: &LaneTurn,
        details: &QuotaExhaustedDetails,
        requested_model: Option<&str>,
        is_mid_turn: bool,
    ) -> QuotaResumeDecision {
        let now = now_unix_millis();
        let mut reset_at_ms = details.reset_at_ms.filter(|ts| *ts > now);
        if reset_at_ms.is_none()
            && let Some(checker) = self.config.quota_usage_checker.as_ref()
            && let Ok(snapshot) = checker(PathBuf::from(&entry.workspace_root)).await
        {
            reset_at_ms = resolve_agy_usage_quota_reset_at_ms(&snapshot, requested_model, now);
        }

        if entry.kind == LaneTurnKind::Scheduler {
            return QuotaResumeDecision::CannotSchedule {
                reason: "scheduler_lane_unsupported",
                message: details.message.clone(),
                reset_at_ms,
            };
        }

        let current_attempt = entry
            .payload
            .get("resumeAttempt")
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32;
        let max_attempts = self.config.max_quota_auto_resumes;
        if max_attempts == 0 || current_attempt >= max_attempts {
            return QuotaResumeDecision::CannotSchedule {
                reason: "max_auto_resumes_reached",
                message: format!(
                    "{} Auto-resume limit reached ({current_attempt}/{max_attempts}).",
                    details.message.trim()
                ),
                reset_at_ms,
            };
        }

        let Some(reset_at_ms) = reset_at_ms else {
            return QuotaResumeDecision::CannotSchedule {
                reason: "missing_reset_time",
                message: format!(
                    "{} Could not determine official reset time for automatic resume.",
                    details.message.trim()
                ),
                reset_at_ms: None,
            };
        };

        let buffer_ms = self.config.quota_resume_buffer_ms.max(0);
        let scheduled_for_ms = reset_at_ms.saturating_add(buffer_ms);
        let delay_ms = scheduled_for_ms.saturating_sub(now);
        if delay_ms > self.config.max_quota_auto_resume_delay_ms {
            return QuotaResumeDecision::CannotSchedule {
                reason: "reset_window_exceeds_limit",
                message: format!(
                    "{} Reset window exceeds automatic resume limit.",
                    details.message.trim()
                ),
                reset_at_ms: Some(reset_at_ms),
            };
        }

        let next_attempt = current_attempt.saturating_add(1);
        let resume_mode = if is_mid_turn {
            "continue_session"
        } else {
            "retry_original"
        };
        let source_client_message_id = entry
            .payload
            .get("sourceClientMessageId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(&entry.client_message_id)
            .to_string();

        let mut next_payload = if is_mid_turn {
            let mut map = Map::new();
            map.insert(
                "text".to_string(),
                Value::String(AGY_QUOTA_CONTINUATION_PROMPT.to_string()),
            );
            map.insert("images".to_string(), Value::Array(Vec::new()));
            map.insert(
                "historyDisplayText".to_string(),
                Value::String("Auto-resumed after Antigravity quota reset".to_string()),
            );
            for key in [
                "agentId",
                "model",
                "modelReasoningEffort",
                "model_reasoning_effort",
                "reasoningEffort",
                "thoughtLevel",
                "origin",
            ] {
                if let Some(value) = entry.payload.get(key) {
                    map.insert(key.to_string(), value.clone());
                }
            }
            map
        } else {
            let mut map = entry.payload.clone();
            map.remove("manualPromote");
            map.remove("precheckReschedules");
            map.remove("replay_incomplete");
            map.insert(
                "historyDisplayText".to_string(),
                Value::String("Auto-retried after Antigravity quota reset".to_string()),
            );
            map
        };

        next_payload.insert(
            "resumeOrigin".to_string(),
            Value::String("quota_reset".to_string()),
        );
        if let Some(model) = requested_model
            .map(str::trim)
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("auto"))
        {
            let existing_model_missing = next_payload
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_none_or(|value| value.is_empty() || value.eq_ignore_ascii_case("auto"));
            if existing_model_missing {
                next_payload.insert("model".to_string(), Value::String(model.to_string()));
            }
        }
        next_payload.insert(
            "resumeMode".to_string(),
            Value::String(resume_mode.to_string()),
        );
        next_payload.insert("resumeAttempt".to_string(), json!(next_attempt));
        next_payload.insert("maxResumeAttempts".to_string(), json!(max_attempts));
        next_payload.insert("scheduledForMs".to_string(), json!(scheduled_for_ms));
        next_payload.insert(
            "sourceClientMessageId".to_string(),
            Value::String(source_client_message_id),
        );
        next_payload.insert(
            "quotaResetNotice".to_string(),
            Value::String(details.message.clone()),
        );

        QuotaResumeDecision::Schedule {
            deferred: PromptQueueDeferredResume {
                not_before_ms: scheduled_for_ms,
                payload: next_payload,
                reason: "agy_quota_exhausted".to_string(),
                resume_attempt: next_attempt,
            },
            reset_at_ms,
            scheduled_for_ms,
            resume_mode,
            next_attempt,
            max_attempts,
        }
    }

    async fn run_inner(
        &self,
        entry: LaneTurn,
        context: PromptRunContext,
        cancel_tx: watch::Sender<bool>,
        cancel_rx: watch::Receiver<bool>,
    ) -> StateResult<PromptQueueRunOutcome> {
        let turn_started_at = entry
            .started_at
            .filter(|value| *value > 0)
            .unwrap_or_else(now_unix_millis);
        let payload = entry.payload.clone();
        let text = prompt_text(&payload);
        let state_dir = self.db.path().parent().unwrap_or_else(|| Path::new("."));
        let workspace_state_dir = self
            .config
            .workspace_state_dir
            .clone()
            .unwrap_or_else(|| state_dir.to_path_buf());
        let workspace_state_dir_for_images = workspace_state_dir.clone();
        let workspaces_db_path = self
            .config
            .workspaces_db_path
            .clone()
            .unwrap_or_else(|| workspace_state_dir.join("workspaces.db"));
        let workspace_root_for_images = PathBuf::from(&entry.workspace_root);
        let payload_for_images = payload.clone();
        let decoded_images = tokio::task::spawn_blocking(move || {
            decode_image_blocks(
                &payload_for_images,
                &workspace_root_for_images,
                &workspace_state_dir_for_images,
                &workspaces_db_path,
            )
        })
        .await
        .map_err(|error| {
            StateError::InvalidInput(format!("Image decode worker failed: {error}"))
        })?;
        let images = match decoded_images {
            Ok(images) => images,
            Err(message) => {
                emit_error_event(
                    &context,
                    &entry.client_message_id,
                    &message,
                    "acp_invalid_input",
                    false,
                    false,
                    false,
                    "failed",
                    turn_started_at,
                    now_unix_millis(),
                    None,
                    None,
                    None,
                );
                return Ok(PromptQueueRunOutcome::failure(message));
            }
        };

        if text.is_none()
            && images.is_empty()
            && payload.get("retry_original") != Some(&Value::Bool(true))
        {
            let message = "payload 不能为空".to_string();
            emit_error_event(
                &context,
                &entry.client_message_id,
                &message,
                "acp_invalid_input",
                false,
                false,
                false,
                "failed",
                turn_started_at,
                now_unix_millis(),
                None,
                None,
                None,
            );
            return Ok(PromptQueueRunOutcome::failure(message));
        }

        let user_text = text.unwrap_or_default();
        let history_text = entry
            .history_display_text
            .as_deref()
            .or_else(|| payload.get("historyDisplayText").and_then(Value::as_str))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| build_history_text(&user_text, images.len()));

        let requested_model = payload
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("auto"))
            .map(str::to_string)
            .or_else(|| {
                self.config
                    .default_model
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("auto"))
                    .map(str::to_string)
            });

        // Pre-run `/usage` safety check for automatic quota resumes (bypassed on manual Retry now).
        // If quota still reports 0% with a future official reset time, reschedule once without
        // consuming another `resumeAttempt` or persisting a duplicate user turn.
        let is_quota_resume =
            payload.get("resumeOrigin").and_then(Value::as_str) == Some("quota_reset");
        let is_manual_promote = payload.get("manualPromote") == Some(&Value::Bool(true));
        let precheck_reschedules = payload
            .get("precheckReschedules")
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32;
        if entry.kind != LaneTurnKind::Scheduler
            && is_quota_resume
            && !is_manual_promote
            && precheck_reschedules < 1
            && let Some(checker) = self.config.quota_usage_checker.as_ref()
            && let Ok(snapshot) = checker(PathBuf::from(&entry.workspace_root)).await
        {
            let now = now_unix_millis();
            if let Some(reset_at_ms) =
                check_agy_usage_quota_blocked_until_ms(&snapshot, requested_model.as_deref(), now)
            {
                let scheduled_for_ms =
                    reset_at_ms.saturating_add(self.config.quota_resume_buffer_ms.max(0));
                let delay_ms = scheduled_for_ms.saturating_sub(now);
                if delay_ms > 0 && delay_ms <= self.config.max_quota_auto_resume_delay_ms {
                    let resume_attempt = payload
                        .get("resumeAttempt")
                        .and_then(Value::as_u64)
                        .unwrap_or(1) as u32;
                    let mut rescheduled = payload.clone();
                    rescheduled.insert(
                        "precheckReschedules".to_string(),
                        json!(precheck_reschedules.saturating_add(1)),
                    );
                    rescheduled.insert("scheduledForMs".to_string(), json!(scheduled_for_ms));
                    rescheduled.insert(
                        "quotaResetNotice".to_string(),
                        Value::String(
                            "Antigravity quota has not reset yet; auto-resume rescheduled."
                                .to_string(),
                        ),
                    );
                    return Ok(PromptQueueRunOutcome::deferred_resume(
                        PromptQueueDeferredResume {
                            not_before_ms: scheduled_for_ms,
                            payload: rescheduled,
                            reason: "agy_quota_precheck_pending".to_string(),
                            resume_attempt,
                        },
                    ));
                }
            }
        }
        let requested_thought = payload
            .get("modelReasoningEffort")
            .or_else(|| payload.get("model_reasoning_effort"))
            .or_else(|| payload.get("reasoningEffort"))
            .or_else(|| payload.get("thoughtLevel"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .or_else(|| self.config.default_thought_level.clone());

        let skip_history_persist = payload.get("skipHistoryPersist") == Some(&Value::Bool(true));

        let history_kind = build_client_message_history_kind(
            &entry.client_message_id,
            Some(&PromptExecutionMetadata {
                agent_id: payload
                    .get("agentId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| Some(self.config.agent_id.clone())),
                model: requested_model.clone(),
                model_reasoning_effort: requested_thought.clone(),
                origin: payload
                    .get("origin")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                turn_started_at: Some(turn_started_at),
                ..PromptExecutionMetadata::default()
            }),
        );

        let history = self.history(&entry.lane_namespace);
        let prior_indexed = {
            let connection = self.db.connect()?;
            let existing = history.get_indexed(&connection, &entry.history_key)?;
            let existing_entries: Vec<HistoryEntry> =
                existing.iter().map(|item| item.entry.clone()).collect();
            if !skip_history_persist {
                if !has_persisted_prompt(&existing_entries, &entry.client_message_id) {
                    let entry_ts = entry.created_at.max(1);
                    let outcome = history.add(
                        &connection,
                        &entry.history_key,
                        HistoryEntry {
                            role: "user".to_string(),
                            text: history_text.clone(),
                            ts: entry_ts,
                            kind: Some(history_kind.clone()),
                        },
                    )?;
                    if outcome == HistoryAddOutcome::Invalid {
                        let message = "Queued prompt history could not be persisted".to_string();
                        emit_error_event(
                            &context,
                            &entry.client_message_id,
                            &message,
                            "acp_history_error",
                            false,
                            false,
                            false,
                            "failed",
                            turn_started_at,
                            now_unix_millis(),
                            None,
                            None,
                            None,
                        );
                        return Ok(PromptQueueRunOutcome::failure(message));
                    }
                    context.emit(json!({
                        "type": "user",
                        "clientMessageId": entry.client_message_id,
                        "text": history_text,
                        "ts": entry_ts,
                        "eventId": format!("user:{}", entry.client_message_id),
                        "kind": history_kind,
                    }));
                } else {
                    history.update_prompt_execution_metadata(
                        &connection,
                        &entry.history_key,
                        &entry.client_message_id,
                        &PromptExecutionMetadata {
                            agent_id: payload
                                .get("agentId")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                .or_else(|| Some(self.config.agent_id.clone())),
                            model: requested_model.clone(),
                            model_reasoning_effort: requested_thought.clone(),
                            turn_started_at: Some(turn_started_at),
                            ..PromptExecutionMetadata::default()
                        },
                    )?;
                }
            }
            existing
        };

        context.emit(json!({
            "type": "in_flight",
            "inFlight": true,
            "clientMessageId": entry.client_message_id,
            "startedAt": turn_started_at,
        }));

        let supervisor = &self.workspace_supervisor;
        let storage_key = session_storage_key(
            &entry,
            self.config.driver.id(),
            self.config.account_id.as_deref(),
        );
        let (mut saved_acp_session_id, mut saved_watermark, turn_epoch) = {
            let _persist = self
                .session_persist_lock
                .lock()
                .expect("acp session persist lock");
            let epoch = supervisor.epoch();
            let saved = load_acp_session_id(&self.db, &storage_key)?;
            let connection = self.db.connect()?;
            let watermark = load_context_handoff_watermark(&connection, &storage_key)?;
            (saved, watermark, epoch)
        };
        let desired_mode = SessionMode::AcceptEdits;
        let handoff_token_cap = resolve_handoff_token_cap();
        let known_context_window = saved_acp_session_id
            .as_deref()
            .and_then(|saved_id| {
                saved_watermark
                    .as_ref()
                    .filter(|wm| wm.session_id.trim() == saved_id.trim())
            })
            .and_then(|wm| wm.last_context_size)
            .filter(|size| *size > 0);
        let mut initial_rolled_over = false;

        if !skip_history_persist
            && let Some(proactive) = check_proactive_acp_rollover(
                saved_acp_session_id.as_deref(),
                saved_watermark.as_ref(),
                &prior_indexed,
                &entry.client_message_id,
                &self.config.agent_id,
                &user_text,
                images.len(),
                handoff_token_cap,
            )
        {
            supervisor.discard_session(&storage_key).await;
            self.clear_pre_answer_eof_session(&storage_key);
            {
                let _persist = self
                    .session_persist_lock
                    .lock()
                    .expect("acp session persist lock");
                if supervisor.epoch() == turn_epoch {
                    let _ = clear_acp_session_state(&self.db, &storage_key);
                }
            }
            saved_acp_session_id = None;
            saved_watermark = None;
            initial_rolled_over = true;
            context.emit(json!({
                "type": "context",
                "id": format!("{}-rollover-proactive", entry.client_message_id),
                "text": format!(
                    "ACP context window projected at {}% ({}/{} tokens used); started a fresh session with budgeted context handoff.",
                    proactive.projected_pct,
                    proactive.used,
                    proactive.size
                ),
                "ts": now_unix_millis(),
            }));
        }

        let mut session_req = SupervisedSessionRequest::new(
            storage_key.clone(),
            Path::new(&entry.workspace_root).to_path_buf(),
        )
        .with_expected_epoch(turn_epoch);
        if let Some(saved_id) = saved_acp_session_id.as_deref() {
            session_req = session_req.with_preferred_session_id(saved_id);
        }

        let saw_fresh_attach = AtomicBool::new(false);
        let build_round_blocks =
            |attach_mode: SessionAttachMode, force_fresh: bool| -> Vec<ContentBlock> {
                if attach_mode.is_fresh_session() || force_fresh {
                    saw_fresh_attach.store(true, Ordering::Release);
                }
                let attached_fresh = attach_mode.is_fresh_session()
                    || force_fresh
                    || saw_fresh_attach.load(Ordering::Acquire);
                let is_fresh = saved_acp_session_id.is_none() || attached_fresh;
                let active_session_id = (!is_fresh)
                    .then_some(saved_acp_session_id.as_deref())
                    .flatten();
                let decision = decide_handoff_mode(
                    is_fresh,
                    active_session_id,
                    saved_watermark.as_ref(),
                    &prior_indexed,
                    &entry.client_message_id,
                    &self.config.agent_id,
                );
                let (handoff_plan, _) = build_context_handoff_with_snapshot(
                    &ContextHandoffBuildInput {
                        decision,
                        entries: &prior_indexed,
                        current_client_message_id: &entry.client_message_id,
                        current_user_text: &user_text,
                        current_image_count: images.len(),
                        target_runtime_id: &self.config.agent_id,
                        token_cap: handoff_token_cap,
                        target_context_window: known_context_window,
                        omitted_snapshot_path: None,
                    },
                    Some(workspace_state_dir.as_path()),
                    &entry.history_key,
                );
                let prompt_text_for_acp =
                    compose_prompt_with_handoff(&user_text, handoff_plan.as_ref());
                let mut blocks = images.clone();
                if !prompt_text_for_acp.is_empty() || blocks.is_empty() {
                    blocks.push(ContentBlock::text(prompt_text_for_acp));
                }
                blocks
            };

        let (supervised, emitted_mid_turn) = match self
            .execute_supervised_turn(
                supervisor,
                &storage_key,
                turn_epoch,
                &entry,
                &context,
                turn_started_at,
                &session_req,
                &build_round_blocks,
                &desired_mode,
                requested_model.as_deref(),
                requested_thought.as_deref(),
                0,
                initial_rolled_over,
                &cancel_tx,
                &cancel_rx,
            )
            .await?
        {
            Ok(result) => result,
            Err(outcome) => return Ok(outcome),
        };

        if !supervised.turn.session_id.trim().is_empty() {
            let _persist = self
                .session_persist_lock
                .lock()
                .expect("acp session persist lock");
            if supervisor.epoch() == turn_epoch {
                save_acp_session_id(&self.db, &storage_key, &supervised.turn.session_id)?;
            }
        }

        let mut accumulated_prose: Vec<String> = Vec::new();
        let mut accumulated_extra_results: Vec<String> = Vec::new();
        let mut accumulated_phases = collect_raw_assistant_phases(&supervised.turn.events);

        if accumulated_phases.is_empty() {
            let raw_output = supervised.turn.response_text.trim().to_string();
            accumulated_extra_results.extend(ads_native::execute_tool_directives_in(
                state_dir,
                &entry.workspace_root,
                &raw_output,
            ));
            let cleaned = ads_native::strip_tool_directives(&raw_output);
            if !cleaned.is_empty() {
                accumulated_prose.push(cleaned);
            }
        } else {
            for (_, phase_text) in &mut accumulated_phases {
                accumulated_extra_results.extend(ads_native::execute_tool_directives_in(
                    state_dir,
                    &entry.workspace_root,
                    phase_text,
                ));
                let cleaned = ads_native::strip_tool_directives(phase_text);
                *phase_text = cleaned.clone();
                if !cleaned.is_empty() {
                    accumulated_prose.push(cleaned);
                }
            }
        }

        let combined_prose = accumulated_prose.join("\n\n");
        let output = if accumulated_extra_results.is_empty() {
            combined_prose
        } else if combined_prose.is_empty() {
            accumulated_extra_results.join("\n")
        } else {
            [
                combined_prose.as_str(),
                "",
                &accumulated_extra_results.join("\n"),
            ]
            .join("\n")
            .trim()
            .to_string()
        };

        let cfg_state = ConfigOptionsState::from_vec(supervised.turn.config_options.clone());
        let effective_model = cfg_state
            .resolve_model()
            .map(|opt| opt.current_value.clone())
            .or(requested_model)
            .unwrap_or_default();
        let effective_thought = cfg_state
            .resolve_thought_level()
            .map(|opt| opt.current_value.clone())
            .or(requested_thought);

        let completed_at = now_unix_millis().max(turn_started_at);
        let elapsed_ms = completed_at.saturating_sub(turn_started_at);
        let assistant_phases = finalize_assistant_phases(
            accumulated_phases,
            &entry.client_message_id,
            &output,
            &accumulated_extra_results,
        );
        let context_mode = match supervised.attach_mode {
            SessionAttachMode::ReusedLive | SessionAttachMode::Resumed => "resumed",
            SessionAttachMode::Loaded => "loaded",
            SessionAttachMode::CreatedNew | SessionAttachMode::CreatedAfterResumeFallback => {
                "fresh"
            }
        };

        // Evaluate quota exhaustion, shut down the idle subprocess, and resolve any async
        // `/usage` fallback BEFORE recording `turn_outcome = "completed"` in `HistoryStore`
        // so crashes during resolution cannot trick startup reconciliation into dropping recovery
        // and unschedulable quota failures never record a false `completed` outcome.
        if let Some(quota_details) = supervised.turn.quota_exhausted.as_ref() {
            // Release the idle ACP subprocess while preserving persisted `acp_session_id`
            // in `kv_state` so the delayed resume reattaches to the same conversation.
            supervisor.shutdown_session(&storage_key).await;

            let had_tool_or_subagent = supervised.turn.events.iter().any(|event| match event {
                AcpStreamEvent::ToolCall { .. } => true,
                AcpStreamEvent::RawUpdate { payload, .. } => payload
                    .get("sessionUpdate")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind.starts_with("subagent_")),
                _ => false,
            });
            let had_prior_output =
                !strip_trailing_agy_quota_banner(&supervised.turn.response_text).is_empty();
            let already_continuing =
                entry.payload.get("resumeMode").and_then(Value::as_str) == Some("continue_session");
            let is_mid_turn = had_tool_or_subagent || had_prior_output || already_continuing;
            let model_hint = (!effective_model.is_empty()).then_some(effective_model.as_str());

            match self
                .resolve_quota_resume_plan(&entry, quota_details, model_hint, is_mid_turn)
                .await
            {
                QuotaResumeDecision::Schedule {
                    deferred,
                    reset_at_ms,
                    scheduled_for_ms,
                    resume_mode,
                    next_attempt,
                    max_attempts,
                } => {
                    let completed_at = now_unix_millis().max(turn_started_at);
                    let elapsed_ms = completed_at.saturating_sub(turn_started_at);
                    if !skip_history_persist {
                        let connection = self.db.connect()?;
                        history.update_prompt_execution_metadata(
                            &connection,
                            &entry.history_key,
                            &entry.client_message_id,
                            &PromptExecutionMetadata {
                                effective_agent_id: Some(self.config.agent_id.clone()),
                                effective_model: (!effective_model.is_empty())
                                    .then(|| effective_model.clone()),
                                effective_model_reasoning_effort: effective_thought.clone(),
                                turn_started_at: Some(turn_started_at),
                                turn_completed_at: Some(completed_at),
                                turn_outcome: Some("completed".to_string()),
                                ..PromptExecutionMetadata::default()
                            },
                        )?;
                        let non_empty_phases: Vec<&(String, String)> = assistant_phases
                            .iter()
                            .filter(|(_, text)| !text.trim().is_empty())
                            .collect();
                        if !non_empty_phases.is_empty() {
                            let last_idx = non_empty_phases.len() - 1;
                            for (idx, (item_id, item_text)) in non_empty_phases.iter().enumerate() {
                                history.upsert_assistant_phase(
                                    &connection,
                                    &entry.history_key,
                                    &entry.client_message_id,
                                    item_id,
                                    item_text,
                                    completed_at,
                                    idx == last_idx,
                                )?;
                            }
                        } else if !output.is_empty() {
                            history.add(
                                &connection,
                                &entry.history_key,
                                HistoryEntry {
                                    role: "ai".to_string(),
                                    text: output.clone(),
                                    ts: completed_at,
                                    kind: None,
                                },
                            )?;
                        }
                    }
                    if is_mid_turn {
                        self.save_turn_watermark(
                            &storage_key,
                            turn_epoch,
                            &supervised.turn.session_id,
                            &history,
                            &entry.history_key,
                            supervised.turn.usage.as_ref(),
                            (!effective_model.is_empty()).then_some(effective_model.as_str()),
                            completed_at,
                        )?;
                    }
                    let last_phase_idx = assistant_phases.len().saturating_sub(1);
                    for (idx, (item_id, item_text)) in assistant_phases.iter().enumerate() {
                        if emitted_mid_turn
                            .get(item_id)
                            .is_some_and(|emitted| emitted == item_text)
                        {
                            continue;
                        }
                        context.emit(json!({
                            "type": "assistant_item",
                            "clientMessageId": entry.client_message_id,
                            "assistantItemId": item_id,
                            "assistantItemText": item_text,
                            "terminal": idx == last_phase_idx,
                            "ts": completed_at,
                        }));
                    }
                    context.emit(json!({
                        "type": "phase_complete",
                        "phase": "assistant",
                        "ts": completed_at,
                    }));
                    let assistant_items: Vec<Value> = assistant_phases
                        .into_iter()
                        .map(|(id, text)| json!({ "id": id, "text": text }))
                        .collect();
                    context.emit(json!({
                        "type": "result",
                        "ok": true,
                        "clientMessageId": entry.client_message_id,
                        "output": output,
                        "assistantItems": assistant_items,
                        "threadId": supervised.turn.session_id,
                        "effectiveModel": effective_model,
                        "effectiveModelReasoningEffort": effective_thought,
                        "activeAgentId": self.config.agent_id,
                        "contextMode": context_mode,
                        "stopReason": supervised.turn.stop_reason.as_wire_str(),
                        "outcome": "completed",
                        "quotaPaused": true,
                        "quotaResetAtMs": reset_at_ms,
                        "resumeAtMs": scheduled_for_ms,
                        "resumeMode": resume_mode,
                        "resumeAttempt": next_attempt,
                        "maxResumeAttempts": max_attempts,
                        "quotaResetNotice": quota_details.message,
                        "startedAt": turn_started_at,
                        "completedAt": completed_at,
                        "elapsedMs": elapsed_ms,
                        "ts": completed_at,
                    }));
                    return Ok(PromptQueueRunOutcome::deferred_resume(deferred));
                }
                QuotaResumeDecision::CannotSchedule {
                    reason,
                    message,
                    reset_at_ms,
                } => {
                    let seal_ts = now_unix_millis().max(turn_started_at);
                    if had_prior_output {
                        for (item_id, item_text) in &assistant_phases {
                            let cleaned = strip_trailing_agy_quota_banner(item_text);
                            if cleaned.is_empty() {
                                continue;
                            }
                            if !skip_history_persist {
                                let _ = upsert_assistant_phase_with_retry(
                                    &self.db,
                                    &history,
                                    &entry.history_key,
                                    &entry.client_message_id,
                                    item_id,
                                    &cleaned,
                                    seal_ts,
                                    false,
                                );
                            }
                            if !emitted_mid_turn
                                .get(item_id)
                                .is_some_and(|emitted| emitted == &cleaned)
                            {
                                context.emit(json!({
                                    "type": "assistant_item",
                                    "clientMessageId": entry.client_message_id,
                                    "assistantItemId": item_id,
                                    "assistantItemText": cleaned,
                                    "terminal": false,
                                    "ts": seal_ts,
                                }));
                            }
                        }
                        context.emit(json!({
                            "type": "phase_complete",
                            "phase": "assistant",
                            "ts": seal_ts,
                        }));
                    }
                    return self.fail_after_user_persisted_with_quota(
                        &entry,
                        &context,
                        turn_started_at,
                        message,
                        "agy_quota_exhausted",
                        false,
                        true,
                        reset_at_ms,
                        Some(reason),
                    );
                }
            }
        }

        if !skip_history_persist {
            let connection = self.db.connect()?;
            history.update_prompt_execution_metadata(
                &connection,
                &entry.history_key,
                &entry.client_message_id,
                &PromptExecutionMetadata {
                    effective_agent_id: Some(self.config.agent_id.clone()),
                    effective_model: (!effective_model.is_empty()).then(|| effective_model.clone()),
                    effective_model_reasoning_effort: effective_thought.clone(),
                    turn_started_at: Some(turn_started_at),
                    turn_completed_at: Some(completed_at),
                    turn_outcome: Some("completed".to_string()),
                    ..PromptExecutionMetadata::default()
                },
            )?;
            let non_empty_phases: Vec<&(String, String)> = assistant_phases
                .iter()
                .filter(|(_, text)| !text.trim().is_empty())
                .collect();
            if !non_empty_phases.is_empty() {
                let last_idx = non_empty_phases.len() - 1;
                for (idx, (item_id, item_text)) in non_empty_phases.iter().enumerate() {
                    history.upsert_assistant_phase(
                        &connection,
                        &entry.history_key,
                        &entry.client_message_id,
                        item_id,
                        item_text,
                        completed_at,
                        idx == last_idx,
                    )?;
                }
            } else if !output.is_empty() {
                history.add(
                    &connection,
                    &entry.history_key,
                    HistoryEntry {
                        role: "ai".to_string(),
                        text: output.clone(),
                        ts: completed_at,
                        kind: None,
                    },
                )?;
            }
        }
        self.save_turn_watermark(
            &storage_key,
            turn_epoch,
            &supervised.turn.session_id,
            &history,
            &entry.history_key,
            supervised.turn.usage.as_ref(),
            (!effective_model.is_empty()).then_some(effective_model.as_str()),
            completed_at,
        )?;

        let ts = completed_at;
        let last_phase_idx = assistant_phases.len().saturating_sub(1);
        for (idx, (item_id, item_text)) in assistant_phases.iter().enumerate() {
            if emitted_mid_turn
                .get(item_id)
                .is_some_and(|emitted| emitted == item_text)
            {
                continue;
            }
            context.emit(json!({
                "type": "assistant_item",
                "clientMessageId": entry.client_message_id,
                "assistantItemId": item_id,
                "assistantItemText": item_text,
                "terminal": idx == last_phase_idx,
                "ts": ts,
            }));
        }
        context.emit(json!({
            "type": "phase_complete",
            "phase": "assistant",
            "ts": ts,
        }));
        let assistant_items: Vec<Value> = assistant_phases
            .into_iter()
            .map(|(id, text)| json!({ "id": id, "text": text }))
            .collect();

        context.emit(json!({
            "type": "result",
            "ok": true,
            "clientMessageId": entry.client_message_id,
            "output": output,
            "assistantItems": assistant_items,
            "threadId": supervised.turn.session_id,
            "effectiveModel": effective_model,
            "effectiveModelReasoningEffort": effective_thought,
            "activeAgentId": self.config.agent_id,
            "contextMode": context_mode,
            "stopReason": supervised.turn.stop_reason.as_wire_str(),
            "outcome": "completed",
            "startedAt": turn_started_at,
            "completedAt": completed_at,
            "elapsedMs": elapsed_ms,
            "ts": completed_at,
        }));
        Ok(PromptQueueRunOutcome::success())
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_supervised_turn<F>(
        &self,
        supervisor: &AcpSessionSupervisor,
        storage_key: &str,
        turn_epoch: u64,
        entry: &LaneTurn,
        context: &PromptRunContext,
        turn_started_at: i64,
        session_req: &SupervisedSessionRequest,
        build_blocks: &F,
        desired_mode: &SessionMode,
        requested_model: Option<&str>,
        requested_thought: Option<&str>,
        phase_index_offset: usize,
        initial_rolled_over: bool,
        cancel_tx: &watch::Sender<bool>,
        cancel_rx: &watch::Receiver<bool>,
    ) -> StateResult<Result<(SupervisedTurnResult, HashMap<String, String>), PromptQueueRunOutcome>>
    where
        F: Fn(SessionAttachMode, bool) -> Vec<ContentBlock>,
    {
        let turn_generation = self
            .config
            .turn_generation_reader
            .as_ref()
            .map(|reader| reader());
        let attempts = ads_native::max_attempts(self.config.upstream_retry_count);
        let turn_cancel_rx = cancel_rx.clone();
        let timeout_message = |kind: WatchdogTimeoutKind| match kind {
            WatchdogTimeoutKind::PostOutputSilence => {
                let label = self
                    .config
                    .post_output_idle_timeout
                    .map(format_idle_duration)
                    .unwrap_or_else(|| "the configured post-output silence window".to_string());
                format!(
                    "ACP agent finished streaming output but did not end the turn for {label}; preserved output, stopped the turn, and restarted the agent process."
                )
            }
            WatchdogTimeoutKind::Inactivity | WatchdogTimeoutKind::None => {
                let idle_label = self
                    .config
                    .idle_timeout
                    .map(format_idle_duration)
                    .unwrap_or_else(|| "the configured inactivity window".to_string());
                format!(
                    "ACP agent sent no activity for {idle_label}; stopped the turn and restarted the agent process."
                )
            }
        };

        let mut effective_session_req = session_req.clone();
        let mut rolled_over_once = initial_rolled_over;
        let mut rolled_over_for_eof = false;
        let mut stream_eof_retries_on_session = 0usize;
        let mut attempt = 1usize;
        let (supervised, emitted_assistant_items, is_timed_out, timeout_kind, is_signal_cancelled) = loop {
            if *turn_cancel_rx.borrow() {
                return Ok(Err(self.fail_after_user_persisted(
                    entry,
                    context,
                    turn_started_at,
                    "已中断，输出可能不完整".to_string(),
                    "turn_cancelled",
                    false,
                    false,
                )?));
            }

            let liveness = AcpTurnLiveness::new();
            {
                let db = self.db.clone();
                let auth_user_id = entry.auth_user_id.clone();
                let session_id = entry.session_id.clone();
                let parent_logical_history_key = entry.logical_history_key.clone();
                let parent_client_message_id = entry.client_message_id.clone();
                liveness.set_active_background_subagent_check(Arc::new(move || {
                    let conn = db.connect().ok()?;
                    let activity = ads_state::background_subagent_activity_for_parent_turn(
                        &conn,
                        &auth_user_id,
                        &session_id,
                        &parent_logical_history_key,
                        &parent_client_message_id,
                    )
                    .ok()?;
                    Some(BackgroundSubagentState {
                        has_running: activity.has_running,
                        latest_activity_ms: activity.latest_activity_ms,
                    })
                }));
            }
            let timed_out = Arc::new(AtomicBool::new(false));
            let unsafe_to_retry = Arc::new(AtomicBool::new(false));
            let emitted_assistant_items = Arc::new(StdMutex::new(HashMap::new()));
            let skip_history_persist =
                entry.payload.get("skipHistoryPersist") == Some(&Value::Bool(true));
            let activity_context = wrap_context_with_activity(
                context,
                Arc::clone(&liveness),
                (!skip_history_persist).then(|| {
                    (
                        self.db.clone(),
                        self.history(&entry.lane_namespace),
                        entry.history_key.clone(),
                        entry.client_message_id.clone(),
                    )
                }),
                Arc::clone(&emitted_assistant_items),
                self.config.agent_id.clone(),
            );

            let (watchdog_stop_tx, watchdog_stop_rx) = watch::channel(false);
            let watchdog_handle = spawn_turn_watchdog(
                self.config.idle_timeout,
                self.config.post_output_idle_timeout,
                Arc::clone(&liveness),
                Arc::clone(&timed_out),
                cancel_tx.clone(),
                watchdog_stop_rx,
            );

            let had_existing_session = effective_session_req.preferred_session_id.is_some()
                || supervisor.known_session_id(storage_key).is_some();
            let attempt_attached_fresh = AtomicBool::new(false);
            let turn_res = supervisor
                .run_turn_with_prompt(effective_session_req.clone(), |attach_mode| {
                    if attach_mode.is_fresh_session() {
                        attempt_attached_fresh.store(true, Ordering::Release);
                    }
                    AcpPromptRequest::with_blocks(
                        entry.client_message_id.clone(),
                        build_blocks(attach_mode, rolled_over_once),
                    )
                    .with_alignment(DesiredConfigAlignment {
                        mode: Some(desired_mode.clone()),
                        model: requested_model.map(str::to_string),
                        thought_level: requested_thought.map(str::to_string),
                        extra_options: Vec::new(),
                    })
                    .with_context(activity_context)
                    .with_cancel(cancel_rx.clone())
                    .with_liveness(Arc::clone(&liveness))
                    .with_retry_fence(Arc::clone(&unsafe_to_retry))
                    .with_phase_index_offset(phase_index_offset)
                })
                .await;
            let _ = watchdog_stop_tx.send(true);
            if let Some(handle) = watchdog_handle {
                handle.abort();
                let _ = handle.await;
            }

            let is_timed_out = timed_out.load(Ordering::Acquire);
            let timeout_kind = liveness.timeout_kind();
            let is_signal_cancelled = !is_timed_out && *turn_cancel_rx.borrow();

            if is_timed_out {
                // Recycle the stalled subprocess and forget both in-memory and persisted session
                // / protocol bootstrap state (matching T3 Code's inactivity recovery) so the next
                // turn starts cleanly with full role + review handoff instructions.
                supervisor.discard_session(storage_key).await;
                self.clear_pre_answer_eof_session(storage_key);
                let _ = clear_acp_session_state(&self.db, storage_key);
            }

            match turn_res {
                Ok(supervised) => {
                    if !is_timed_out
                        && (supervised.turn.stop_reason != StopReason::Cancelled
                            || unsafe_to_retry.load(Ordering::Acquire))
                    {
                        self.clear_pre_answer_eof_session(storage_key);
                    }
                    let emitted = emitted_assistant_items
                        .lock()
                        .expect("emitted assistant items")
                        .clone();
                    break (
                        supervised,
                        emitted,
                        is_timed_out,
                        timeout_kind,
                        is_signal_cancelled,
                    );
                }
                Err(error) => {
                    let can_rollover = had_existing_session
                        && !rolled_over_once
                        && !is_timed_out
                        && !is_signal_cancelled
                        && !unsafe_to_retry.load(Ordering::Acquire)
                        && !attempt_attached_fresh.load(Ordering::Acquire)
                        && error.is_context_overflow();
                    if can_rollover {
                        supervisor.discard_session(storage_key).await;
                        self.clear_pre_answer_eof_session(storage_key);
                        {
                            let _persist = self
                                .session_persist_lock
                                .lock()
                                .expect("acp session persist lock");
                            if supervisor.epoch() == turn_epoch {
                                let _ = clear_acp_session_state(&self.db, storage_key);
                            }
                        }
                        effective_session_req.preferred_session_id = None;
                        rolled_over_once = true;
                        stream_eof_retries_on_session = 0;
                        context.emit(json!({
                            "type": "context",
                            "id": format!("{}-rollover-reactive", entry.client_message_id),
                            "text": "ACP context window exceeded; started a fresh session with budgeted context handoff.",
                            "ts": now_unix_millis(),
                        }));
                        continue;
                    }

                    let is_stream_eof =
                        !is_timed_out && !is_signal_cancelled && error.is_stream_reading_eof();
                    let is_cancelled_err = is_signal_cancelled || error.is_cancelled();
                    if !is_stream_eof
                        && (!is_cancelled_err || unsafe_to_retry.load(Ordering::Acquire))
                    {
                        self.clear_pre_answer_eof_session(storage_key);
                    }
                    let mut reset_broken_eof_for_next_retry = false;
                    if is_stream_eof {
                        let eof_meta = error.stream_eof_metadata().unwrap_or_default();
                        let failed_session_id = supervisor
                            .known_session_id(storage_key)
                            .or_else(|| effective_session_req.preferred_session_id.clone())
                            .map(|id| id.trim().to_string())
                            .filter(|id| !id.is_empty());
                        let established_session = had_existing_session
                            && !attempt_attached_fresh.load(Ordering::Acquire)
                            && eof_meta.has_prior_done != Some(false);
                        let is_pre_answer_attempt =
                            !unsafe_to_retry.load(Ordering::Acquire) || eof_meta.pre_answer;

                        if eof_meta.had_checkpoint_since_prev {
                            self.clear_pre_answer_eof_session(storage_key);
                        }
                        let already_saw_prev_eof = !eof_meta.had_checkpoint_since_prev
                            && (eof_meta.repeated_stream_eof
                                || failed_session_id.as_deref().is_some_and(|sid| {
                                    self.matches_pre_answer_eof_session(storage_key, sid)
                                }));

                        if established_session && is_pre_answer_attempt {
                            if already_saw_prev_eof {
                                let has_running_bg =
                                    self.has_running_lane_background_subagent(entry);
                                if !has_running_bg {
                                    if !unsafe_to_retry.load(Ordering::Acquire) && !rolled_over_once
                                    {
                                        supervisor.discard_session(storage_key).await;
                                        self.clear_pre_answer_eof_session(storage_key);
                                        {
                                            let _persist = self
                                                .session_persist_lock
                                                .lock()
                                                .expect("acp session persist lock");
                                            if supervisor.epoch() == turn_epoch {
                                                let _ =
                                                    clear_acp_session_state(&self.db, storage_key);
                                            }
                                        }
                                        effective_session_req.preferred_session_id = None;
                                        rolled_over_once = true;
                                        rolled_over_for_eof = true;
                                        stream_eof_retries_on_session = 0;
                                        context.emit(json!({
                                            "type": "context",
                                            "id": format!(
                                                "{}-rollover-broken-eof",
                                                entry.client_message_id
                                            ),
                                            "text": "ACP session repeatedly dropped with stream reading EOF before responding; started a fresh session with budgeted context handoff.",
                                            "ts": now_unix_millis(),
                                        }));
                                        continue;
                                    }
                                    if unsafe_to_retry.load(Ordering::Acquire)
                                        && eof_meta.pre_answer
                                    {
                                        // Error banner was already streamed to the client; do not
                                        // replay in-turn, but discard the wedged session so the
                                        // next retry opens a fresh session with Full handoff.
                                        supervisor.discard_session(storage_key).await;
                                        self.clear_pre_answer_eof_session(storage_key);
                                        {
                                            let _persist = self
                                                .session_persist_lock
                                                .lock()
                                                .expect("acp session persist lock");
                                            if supervisor.epoch() == turn_epoch {
                                                let _ =
                                                    clear_acp_session_state(&self.db, storage_key);
                                            }
                                        }
                                        reset_broken_eof_for_next_retry = true;
                                    }
                                }
                            } else if let Some(sid) = failed_session_id.as_deref() {
                                self.record_pre_answer_eof_session(storage_key, sid);
                            }
                        } else if !is_pre_answer_attempt {
                            self.clear_pre_answer_eof_session(storage_key);
                        }
                    }

                    let stream_eof_retry_allowed = if is_stream_eof {
                        !rolled_over_for_eof && stream_eof_retries_on_session == 0
                    } else {
                        true
                    };
                    let can_retry = attempt < attempts
                        && !is_timed_out
                        && !is_signal_cancelled
                        && !unsafe_to_retry.load(Ordering::Acquire)
                        && stream_eof_retry_allowed
                        && error.is_retryable();
                    if can_retry {
                        if is_stream_eof {
                            stream_eof_retries_on_session += 1;
                        }
                        let message = error.to_string();
                        let delay_ms = ads_native::resolve_transient_retry_delay_ms(
                            &message,
                            attempt,
                            self.config.retry_backoff_ms.as_deref(),
                            now_unix_millis(),
                        );
                        context.emit(json!({
                            "type": "retry",
                            "clientMessageId": entry.client_message_id,
                            "message": message,
                            "retryCount": attempt,
                            "nextAttempt": attempt + 1,
                            "maxAttempts": attempts,
                            "delayMs": delay_ms,
                            "ts": now_unix_millis(),
                        }));
                        if delay_ms > 0 {
                            let mut wait_cancel_rx = turn_cancel_rx.clone();
                            tokio::select! {
                                biased;
                                _ = wait_until_cancelled(&mut wait_cancel_rx) => {
                                    return Ok(Err(self.fail_after_user_persisted(
                                        entry,
                                        context,
                                        turn_started_at,
                                        "已中断，输出可能不完整".to_string(),
                                        "turn_cancelled",
                                        false,
                                        false,
                                    )?));
                                }
                                _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                            }
                        }
                        attempt += 1;
                        continue;
                    }

                    let is_cancelled =
                        !is_timed_out && (error.is_cancelled() || is_signal_cancelled);
                    if !is_timed_out
                        && !is_cancelled
                        && let Some(verification) = error.verification_details().cloned()
                    {
                        // Recycle the blocked ACP subprocess while preserving `acp_session_id`
                        // so retrying after browser verification resumes on a clean process.
                        supervisor.shutdown_session(storage_key).await;
                        if let Some(callback) = self.config.on_verification_required.as_ref() {
                            callback(verification.clone(), turn_generation);
                        }
                        return Ok(Err(self.fail_after_user_persisted_with_verification(
                            entry,
                            context,
                            turn_started_at,
                            verification.message.clone(),
                            "agy_verification_required",
                            false,
                            true,
                            Some(&verification),
                        )?));
                    }
                    if !is_timed_out
                        && !is_cancelled
                        && let Some(quota_details) = error.quota_exhausted_details().cloned()
                    {
                        let persisted_known_session_id = supervisor
                            .known_session_id(storage_key)
                            .filter(|value| !value.trim().is_empty());
                        if let Some(known_session_id) = persisted_known_session_id.as_deref() {
                            let _persist = self
                                .session_persist_lock
                                .lock()
                                .expect("acp session persist lock");
                            if supervisor.epoch() == turn_epoch {
                                save_acp_session_id(&self.db, storage_key, known_session_id)?;
                            }
                        }
                        supervisor.shutdown_session(storage_key).await;
                        let is_mid_turn = unsafe_to_retry.load(Ordering::Acquire)
                            || entry.payload.get("resumeMode").and_then(Value::as_str)
                                == Some("continue_session");
                        match self
                            .resolve_quota_resume_plan(
                                entry,
                                &quota_details,
                                requested_model,
                                is_mid_turn,
                            )
                            .await
                        {
                            QuotaResumeDecision::Schedule {
                                deferred,
                                reset_at_ms,
                                scheduled_for_ms,
                                resume_mode,
                                next_attempt,
                                max_attempts,
                            } => {
                                let completed_at = now_unix_millis().max(turn_started_at);
                                let elapsed_ms = completed_at.saturating_sub(turn_started_at);
                                let history = self.history(&entry.lane_namespace);
                                if entry.payload.get("skipHistoryPersist")
                                    != Some(&Value::Bool(true))
                                {
                                    let connection = self.db.connect()?;
                                    history.update_prompt_execution_metadata(
                                        &connection,
                                        &entry.history_key,
                                        &entry.client_message_id,
                                        &PromptExecutionMetadata {
                                            effective_agent_id: Some(self.config.agent_id.clone()),
                                            effective_model: requested_model.map(str::to_string),
                                            effective_model_reasoning_effort: requested_thought
                                                .map(str::to_string),
                                            turn_started_at: Some(turn_started_at),
                                            turn_completed_at: Some(completed_at),
                                            turn_outcome: Some("completed".to_string()),
                                            ..PromptExecutionMetadata::default()
                                        },
                                    )?;
                                }
                                if is_mid_turn
                                    && let Some(known_session_id) =
                                        persisted_known_session_id.as_deref()
                                {
                                    self.save_turn_watermark(
                                        storage_key,
                                        turn_epoch,
                                        known_session_id,
                                        &history,
                                        &entry.history_key,
                                        None,
                                        requested_model,
                                        completed_at,
                                    )?;
                                }
                                context.emit(json!({
                                    "type": "result",
                                    "ok": true,
                                    "clientMessageId": entry.client_message_id,
                                    "output": "",
                                    "assistantItems": [],
                                    "activeAgentId": self.config.agent_id,
                                    "outcome": "completed",
                                    "quotaPaused": true,
                                    "quotaResetAtMs": reset_at_ms,
                                    "resumeAtMs": scheduled_for_ms,
                                    "resumeMode": resume_mode,
                                    "resumeAttempt": next_attempt,
                                    "maxResumeAttempts": max_attempts,
                                    "quotaResetNotice": quota_details.message,
                                    "startedAt": turn_started_at,
                                    "completedAt": completed_at,
                                    "elapsedMs": elapsed_ms,
                                    "ts": completed_at,
                                }));
                                return Ok(Err(PromptQueueRunOutcome::deferred_resume(deferred)));
                            }
                            QuotaResumeDecision::CannotSchedule {
                                reason,
                                message,
                                reset_at_ms,
                            } => {
                                return Ok(Err(self.fail_after_user_persisted_with_quota(
                                    entry,
                                    context,
                                    turn_started_at,
                                    message,
                                    "agy_quota_exhausted",
                                    false,
                                    true,
                                    reset_at_ms,
                                    Some(reason),
                                )?));
                            }
                        }
                    }
                    let message = if is_timed_out {
                        timeout_message(timeout_kind)
                    } else if is_cancelled {
                        "已中断，输出可能不完整".to_string()
                    } else if reset_broken_eof_for_next_retry {
                        format!(
                            "{error} (Reset wedged ACP session; retry to continue in a fresh session with full context handoff.)"
                        )
                    } else {
                        error.to_string()
                    };
                    let code = if is_timed_out {
                        "acp_timeout"
                    } else if is_cancelled {
                        "turn_cancelled"
                    } else if error.is_auth_required() {
                        "acp_auth_required"
                    } else if error.is_context_overflow() {
                        "acp_context_overflow"
                    } else if error.is_timeout() {
                        "acp_timeout"
                    } else {
                        "acp_runtime_error"
                    };
                    let retryable = !is_timed_out && !is_cancelled && error.is_retryable();
                    return Ok(Err(self.fail_after_user_persisted(
                        entry,
                        context,
                        turn_started_at,
                        message,
                        code,
                        error.is_auth_required(),
                        retryable,
                    )?));
                }
            }
        };

        if is_timed_out
            || is_signal_cancelled
            || supervised.turn.stop_reason == StopReason::Cancelled
        {
            let skip_history_persist =
                entry.payload.get("skipHistoryPersist") == Some(&Value::Bool(true));
            let seal_ts = now_unix_millis();
            for (phase_id, raw_text) in collect_raw_assistant_phases(&supervised.turn.events) {
                let trimmed = raw_text.trim();
                if trimmed.is_empty() || emitted_assistant_items.contains_key(&phase_id) {
                    continue;
                }
                if !skip_history_persist {
                    let _ = upsert_assistant_phase_with_retry(
                        &self.db,
                        &self.history(&entry.lane_namespace),
                        &entry.history_key,
                        &entry.client_message_id,
                        &phase_id,
                        trimmed,
                        seal_ts,
                        false,
                    );
                }
                context.emit(json!({
                    "type": "assistant_item",
                    "clientMessageId": entry.client_message_id,
                    "assistantItemId": phase_id,
                    "assistantItemText": trimmed,
                    "terminal": false,
                    "ts": seal_ts,
                }));
                context.emit(json!({
                    "type": "phase_complete",
                    "phase": "assistant",
                    "ts": seal_ts,
                }));
            }
            if is_timed_out {
                return Ok(Err(self.fail_after_user_persisted(
                    entry,
                    context,
                    turn_started_at,
                    timeout_message(timeout_kind),
                    "acp_timeout",
                    false,
                    false,
                )?));
            }
            return Ok(Err(self.fail_after_user_persisted(
                entry,
                context,
                turn_started_at,
                "已中断，输出可能不完整".to_string(),
                "turn_cancelled",
                false,
                false,
            )?));
        }

        if supervised.turn.quota_exhausted.is_none()
            && let Some(callback) = self.config.on_turn_succeeded.as_ref()
        {
            let tool_call_count = count_turn_tool_calls(&supervised.turn.events);
            let elapsed_ms = now_unix_millis()
                .max(turn_started_at)
                .saturating_sub(turn_started_at);
            callback(TurnSuccessMetrics {
                turn_generation,
                elapsed_ms,
                tool_call_count,
                subagent_count: supervised.turn.subagent_count,
                workspace_root: PathBuf::from(&entry.workspace_root),
            });
        }

        Ok(Ok((supervised, emitted_assistant_items)))
    }

    pub async fn run_schedule_prompt(
        &self,
        workspace_root: &str,
        owner: &str,
        history_key: &str,
        prompt: &str,
    ) -> Result<String, String> {
        let workspace_root = normalize_workspace_root(workspace_root);
        let owner = {
            let trimmed = owner.trim();
            if trimmed.is_empty() {
                "scheduler"
            } else {
                trimmed
            }
        };
        let history_key = {
            let trimmed = history_key.trim();
            if trimmed.is_empty() {
                format!("schedule-{}", uuid::Uuid::new_v4())
            } else {
                trimmed.to_string()
            }
        };
        let mut payload = Map::new();
        payload.insert("text".to_string(), Value::String(prompt.to_string()));
        payload.insert("images".to_string(), Value::Array(Vec::new()));
        if let Ok(model) = std::env::var("ADS_SCHEDULER_MODEL") {
            let model = model.trim();
            if !model.is_empty() {
                payload.insert("model".to_string(), Value::String(model.to_string()));
            }
        }
        let client_message_id = format!("scheduler:{}", uuid::Uuid::new_v4());
        let now = now_unix_millis();
        let entry = LaneTurn {
            key: LaneTurnKey::Scheduler(client_message_id.clone()),
            kind: LaneTurnKind::Scheduler,
            client_message_id,
            auth_user_id: owner.to_string(),
            user_id: hash_task_id(&history_key),
            session_id: history_key.clone(),
            chat_session_id: history_key.clone(),
            history_key: history_key.clone(),
            logical_history_key: history_key,
            lane_namespace: "scheduler".to_string(),
            lane_generation: 1,
            workspace_root,
            payload,
            history_display_text: None,
            created_at: now,
            started_at: Some(now),
        };

        let output = Arc::new(StdMutex::new(String::new()));
        let error_message = Arc::new(StdMutex::new(None::<String>));
        let output_handle = Arc::clone(&output);
        let error_handle = Arc::clone(&error_message);
        let emit: PromptEventEmitter =
            Arc::new(
                move |event: Value| match event.get("type").and_then(Value::as_str) {
                    Some("result") => {
                        if let Some(text) = event.get("output").and_then(Value::as_str) {
                            *output_handle.lock().expect("schedule output") = text.to_string();
                        }
                    }
                    Some("error") => {
                        if let Some(message) = event.get("message").and_then(Value::as_str) {
                            *error_handle.lock().expect("schedule error") =
                                Some(message.to_string());
                        }
                    }
                    _ => {}
                },
            );

        let outcome = self
            .run_lane_turn(entry, PromptRunContext::new(emit))
            .await
            .map_err(|error| error.to_string())?;
        if outcome.ok {
            return Ok(output.lock().expect("schedule output").clone());
        }
        Err(error_message
            .lock()
            .expect("schedule error")
            .clone()
            .or(outcome.error)
            .unwrap_or_else(|| "Scheduled prompt failed".to_string()))
    }
}

impl PromptQueueRunner for AcpPromptRunner {
    fn reconcile_lane_turn<'a>(
        &'a self,
        entry: &'a LaneTurn,
    ) -> PromptQueueFuture<'a, StateResult<Option<PromptQueueRunOutcome>>> {
        Box::pin(async move {
            let connection = self.db.connect()?;
            let history = self.history(&entry.lane_namespace);
            let entries = history.get(&connection, &entry.history_key)?;
            let outcome = prompt_history_outcome(&entries, &entry.client_message_id);
            Ok(match outcome {
                PromptHistoryOutcome::Completed => Some(PromptQueueRunOutcome::success()),
                PromptHistoryOutcome::Failed
                    if entry.payload.get("replay_incomplete") != Some(&Value::Bool(true)) =>
                {
                    Some(PromptQueueRunOutcome::failure(
                        "Prompt execution failed before queue completion",
                    ))
                }
                _ => None,
            })
        })
    }

    fn run_lane_turn<'a>(
        &'a self,
        entry: LaneTurn,
        context: PromptRunContext,
    ) -> PromptQueueFuture<'a, StateResult<PromptQueueRunOutcome>> {
        Box::pin(async move {
            let (cancel_tx, cancel_rx) = watch::channel(false);
            let key = entry.key.clone();
            {
                self.active_turns
                    .lock()
                    .expect("active acp turns")
                    .insert(key.clone(), cancel_tx.clone());
            }
            let _registration = ActiveTurnRegistration {
                active_turns: &self.active_turns,
                key,
            };
            self.run_inner(entry, context, cancel_tx, cancel_rx).await
        })
    }

    fn abort_lane_turn(&self, entry: &LaneTurn) {
        if let Some(cancel_tx) = self
            .active_turns
            .lock()
            .expect("active acp turns")
            .get(&entry.key)
        {
            let _ = cancel_tx.send(true);
        }
    }
}

impl ScheduleExecutor for AcpPromptRunner {
    fn execute<'a>(&'a self, input: SchedulerExecutionInput) -> ScheduleExecuteFuture<'a> {
        Box::pin(async move {
            self.run_schedule_prompt(
                &input.workspace_root,
                &input.owner,
                &input.payload.external_id,
                &input.prompt,
            )
            .await
        })
    }
}

fn collect_raw_assistant_phases(events: &[AcpStreamEvent]) -> Vec<(String, String)> {
    let mut phases: Vec<(String, String)> = Vec::new();
    for event in events {
        if let AcpStreamEvent::MessageDelta {
            text,
            assistant_item_id,
            ..
        } = event
        {
            if let Some(last) = phases.last_mut()
                && last.0 == *assistant_item_id
            {
                last.1.push_str(text);
            } else {
                phases.push((assistant_item_id.clone(), text.clone()));
            }
        }
    }
    phases
}

fn finalize_assistant_phases(
    mut phases: Vec<(String, String)>,
    client_message_id: &str,
    final_output: &str,
    extra_results: &[String],
) -> Vec<(String, String)> {
    if phases.is_empty() {
        return vec![(
            format!("{client_message_id}-assistant-1"),
            final_output.to_string(),
        )];
    }
    if phases.len() == 1 {
        phases[0].1 = final_output.to_string();
        return phases;
    }
    if !extra_results.is_empty() {
        let summary = extra_results.join("\n");
        if let Some((_, last_text)) = phases.last_mut() {
            if last_text.trim().is_empty() {
                *last_text = summary;
            } else {
                *last_text = format!("{last_text}\n\n{summary}").trim().to_string();
            }
        }
    }
    phases
}

#[allow(clippy::too_many_arguments)]
fn upsert_assistant_phase_with_retry(
    db: &StateDb,
    history: &HistoryStore,
    history_key: &str,
    client_message_id: &str,
    assistant_item_id: &str,
    text: &str,
    ts: i64,
    terminal: bool,
) -> StateResult<bool> {
    ads_state::retry_on_busy("acp.upsert_assistant_phase", || {
        let connection = db.connect()?;
        history.upsert_assistant_phase(
            &connection,
            history_key,
            client_message_id,
            assistant_item_id,
            text,
            ts,
            terminal,
        )
    })
}

fn wrap_context_with_activity(
    inner: &PromptRunContext,
    liveness: Arc<AcpTurnLiveness>,
    history_target: Option<(StateDb, HistoryStore, String, String)>,
    emitted_assistant_items: Arc<StdMutex<HashMap<String, String>>>,
    agent_id: String,
) -> PromptRunContext {
    let inner = inner.clone();
    PromptRunContext::new(Arc::new(move |mut payload: Value| {
        liveness.touch();
        if payload.get("type").and_then(Value::as_str) == Some("usage")
            && !agent_id.trim().is_empty()
            && let Some(obj) = payload.as_object_mut()
            && !obj.contains_key("agentId")
        {
            obj.insert("agentId".to_string(), json!(agent_id));
        }
        if payload.get("type").and_then(Value::as_str) == Some("assistant_item") {
            let item_id = payload
                .get("assistantItemId")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            let item_text = payload
                .get("assistantItemText")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let wants_persist =
                payload.get("persistHistory").and_then(Value::as_bool) == Some(true);
            if !item_id.is_empty() {
                emitted_assistant_items
                    .lock()
                    .expect("emitted assistant items")
                    .insert(item_id.clone(), item_text.clone());
            }
            if wants_persist {
                if let Some((db, history, history_key, default_cmid)) = history_target.as_ref()
                    && !item_id.is_empty()
                    && !item_text.trim().is_empty()
                {
                    let cmid = payload
                        .get("clientMessageId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .unwrap_or(default_cmid.as_str());
                    let terminal = payload
                        .get("terminal")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let ts = payload
                        .get("ts")
                        .and_then(Value::as_i64)
                        .filter(|value| *value > 0)
                        .unwrap_or_else(now_unix_millis);
                    let _ = upsert_assistant_phase_with_retry(
                        db,
                        history,
                        history_key,
                        cmid,
                        &item_id,
                        &item_text,
                        ts,
                        terminal,
                    );
                }
                // Strip persistHistory once handled (or suppressed by skipHistoryPersist)
                // so ads-http does not issue a redundant duplicate DB write.
                if let Some(obj) = payload.as_object_mut() {
                    obj.remove("persistHistory");
                }
            }
        }
        inner.emit(payload);
    }))
}

fn format_idle_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs >= 60 && secs % 60 == 0 {
        let mins = secs / 60;
        if mins == 1 {
            "1 minute".to_string()
        } else {
            format!("{mins} minutes")
        }
    } else if secs > 0 {
        format!("{secs}s")
    } else {
        format!("{}ms", duration.as_millis())
    }
}

async fn wait_until_cancelled(cancel: &mut watch::Receiver<bool>) {
    if *cancel.borrow() {
        return;
    }
    while cancel.changed().await.is_ok() {
        if *cancel.borrow() {
            return;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_error_event(
    context: &PromptRunContext,
    client_message_id: &str,
    message: &str,
    code: &str,
    auth_required: bool,
    retryable: bool,
    aborted: bool,
    outcome: &str,
    started_at: i64,
    completed_at: i64,
    verification: Option<&VerificationRequiredDetails>,
    reset_at_ms: Option<i64>,
    quota_reason: Option<&str>,
) {
    let completed_at = completed_at.max(started_at);
    let elapsed_ms = completed_at.saturating_sub(started_at);
    let mut error_info = Map::new();
    error_info.insert("code".to_string(), Value::String(code.to_string()));
    error_info.insert("retryable".to_string(), Value::Bool(retryable));
    error_info.insert("needsReset".to_string(), Value::Bool(false));
    if let Some(details) = verification {
        error_info.insert(
            "verificationUrl".to_string(),
            Value::String(details.url.clone()),
        );
        if let Some(link_text) = details.link_text.as_deref() {
            error_info.insert(
                "verificationLinkText".to_string(),
                Value::String(link_text.to_string()),
            );
        }
        if let Some(learn_more_url) = details.learn_more_url.as_deref() {
            error_info.insert(
                "learnMoreUrl".to_string(),
                Value::String(learn_more_url.to_string()),
            );
        }
    }
    if let Some(reset_at_ms) = reset_at_ms {
        error_info.insert("resetAtMs".to_string(), json!(reset_at_ms));
    }
    if let Some(quota_reason) = quota_reason {
        error_info.insert(
            "quotaReason".to_string(),
            Value::String(quota_reason.to_string()),
        );
    }
    context.emit(json!({
        "type": "error",
        "clientMessageId": client_message_id,
        "message": message,
        "authRequired": auth_required,
        "aborted": aborted,
        "outcome": outcome,
        "startedAt": started_at,
        "completedAt": completed_at,
        "elapsedMs": elapsed_ms,
        "errorInfo": Value::Object(error_info),
        "ts": completed_at,
    }));
}

pub fn build_acp_session_storage_key(
    history_key: &str,
    workspace_root: &str,
    driver_id: &str,
    account_id: Option<&str>,
    lane_namespace: &str,
) -> String {
    let lane_suffix = if lane_namespace.trim() == ads_state::WEB_ACOPILOT_NAMESPACE {
        "acopilot"
    } else {
        "default"
    };
    format!(
        "{}::{}::{}::{}::{}",
        history_key,
        workspace_root,
        driver_id,
        account_id.unwrap_or("default"),
        lane_suffix,
    )
}

fn session_storage_key(entry: &LaneTurn, driver_id: &str, account_id: Option<&str>) -> String {
    build_acp_session_storage_key(
        &entry.history_key,
        &entry.workspace_root,
        driver_id,
        account_id,
        &entry.lane_namespace,
    )
}

pub fn load_acp_session_id_on_conn(
    connection: &rusqlite::Connection,
    key: &str,
) -> StateResult<Option<String>> {
    connection
        .query_row(
            "SELECT value FROM kv_state WHERE namespace = ?1 AND key = ?2",
            params![ACP_THREAD_NAMESPACE, key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(StateError::from)
}

pub fn load_acp_session_id(db: &StateDb, key: &str) -> StateResult<Option<String>> {
    let connection = db.connect()?;
    load_acp_session_id_on_conn(&connection, key)
}

pub fn save_acp_session_id(db: &StateDb, key: &str, session_id: &str) -> StateResult<()> {
    let connection = db.connect()?;
    connection.execute(
        "INSERT INTO kv_state (namespace, key, value, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(namespace, key) DO UPDATE SET
           value = excluded.value,
           updated_at = excluded.updated_at",
        params![ACP_THREAD_NAMESPACE, key, session_id, now_unix_millis()],
    )?;
    Ok(())
}

pub fn clear_acp_session_state(db: &StateDb, key: &str) -> StateResult<()> {
    let mut connection = db.connect()?;
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "DELETE FROM kv_state WHERE namespace = ?1 AND key = ?2",
        params![ACP_THREAD_NAMESPACE, key],
    )?;
    tx.execute(
        "DELETE FROM kv_state WHERE namespace = ?1 AND key = ?2",
        params![CONTEXT_HANDOFF_WATERMARK_NAMESPACE, key],
    )?;
    tx.commit()?;
    Ok(())
}

/// Atomically clears the lane's persisted ACP session ID, handoff watermark, and (when a session
/// was bound) its durable per-session context usage snapshot in a single SQLite write transaction.
pub fn clear_acp_session_state_and_usage(
    db: &StateDb,
    key: &str,
    driver_id: &str,
) -> StateResult<()> {
    let mut connection = db.connect()?;
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let session_id: Option<String> = tx
        .query_row(
            "SELECT value FROM kv_state WHERE namespace = ?1 AND key = ?2",
            params![ACP_THREAD_NAMESPACE, key],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(session_id) = session_id {
        let usage_key = build_session_context_usage_key(driver_id, &session_id);
        if !usage_key.is_empty() {
            tx.execute(
                "DELETE FROM kv_state WHERE namespace = ?1 AND key = ?2",
                params![SESSION_CONTEXT_USAGE_NAMESPACE, usage_key],
            )?;
        }
    }
    tx.execute(
        "DELETE FROM kv_state WHERE namespace = ?1 AND key = ?2",
        params![ACP_THREAD_NAMESPACE, key],
    )?;
    tx.execute(
        "DELETE FROM kv_state WHERE namespace = ?1 AND key = ?2",
        params![CONTEXT_HANDOFF_WATERMARK_NAMESPACE, key],
    )?;
    tx.commit()?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProactiveRolloverTrigger {
    used: u64,
    size: u64,
    projected_pct: u64,
}

#[allow(clippy::too_many_arguments)]
fn check_proactive_acp_rollover(
    saved_acp_session_id: Option<&str>,
    saved_watermark: Option<&ContextHandoffWatermark>,
    prior_indexed: &[IndexedHistoryEntry],
    current_client_message_id: &str,
    agent_id: &str,
    user_text: &str,
    image_count: usize,
    handoff_token_cap: usize,
) -> Option<ProactiveRolloverTrigger> {
    let saved_id = saved_acp_session_id
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    let wm = saved_watermark?;
    if wm.session_id.trim() != saved_id {
        return None;
    }
    let used = wm.last_context_used?;
    let size = wm.last_context_size.filter(|value| *value > 0)?;
    if decide_handoff_mode(
        true,
        None,
        None,
        prior_indexed,
        current_client_message_id,
        agent_id,
    ) != ContextHandoffDecision::Full
    {
        return None;
    }

    let delta_tokens = match decide_handoff_mode(
        false,
        Some(saved_id),
        Some(wm),
        prior_indexed,
        current_client_message_id,
        agent_id,
    ) {
        ContextHandoffDecision::Delta { after_history_id } => {
            build_context_handoff(&ContextHandoffBuildInput {
                decision: ContextHandoffDecision::Delta { after_history_id },
                entries: prior_indexed,
                current_client_message_id,
                current_user_text: user_text,
                current_image_count: image_count,
                target_runtime_id: agent_id,
                token_cap: handoff_token_cap,
                target_context_window: Some(size),
                omitted_snapshot_path: None,
            })
            .map_or(0, |plan| plan.estimated_tokens as u64)
        }
        ContextHandoffDecision::None | ContextHandoffDecision::Full => 0,
    };

    let estimated_input = (estimate_handoff_tokens(user_text) as u64)
        .saturating_add(
            (image_count as u64).saturating_mul(PROACTIVE_ROLLOVER_IMAGE_TOKEN_ALLOWANCE),
        )
        .saturating_add(delta_tokens);
    let projected = u128::from(used).saturating_add(u128::from(estimated_input));
    let size_u128 = u128::from(size);
    if projected.saturating_mul(PROACTIVE_ROLLOVER_THRESHOLD_DENOMINATOR)
        >= size_u128.saturating_mul(PROACTIVE_ROLLOVER_THRESHOLD_NUMERATOR)
    {
        let projected_pct = u64::try_from(projected.saturating_mul(100) / size_u128).unwrap_or(100);
        return Some(ProactiveRolloverTrigger {
            used,
            size,
            projected_pct,
        });
    }
    None
}

fn storage_key_matches_runner(key: &str, driver_id: &str, account_id: Option<&str>) -> bool {
    let account = account_id.unwrap_or("default");
    let acopilot_suffix = format!("::{driver_id}::{account}::acopilot");
    let default_suffix = format!("::{driver_id}::{account}::default");
    key.ends_with(&acopilot_suffix) || key.ends_with(&default_suffix)
}

fn clear_acp_runner_session_states(
    db: &StateDb,
    driver_id: &str,
    account_id: Option<&str>,
) -> StateResult<usize> {
    let mut connection = db.connect()?;
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let matching_keys: Vec<String> = {
        let mut stmt = tx.prepare("SELECT key FROM kv_state WHERE namespace = ?1")?;
        let rows = stmt.query_map(params![ACP_THREAD_NAMESPACE], |row| row.get::<_, String>(0))?;
        let mut keys = Vec::new();
        for row in rows {
            let key = row?;
            if storage_key_matches_runner(&key, driver_id, account_id) {
                keys.push(key);
            }
        }
        keys
    };
    let matching_watermark_keys: Vec<String> = {
        let mut stmt = tx.prepare("SELECT key FROM kv_state WHERE namespace = ?1")?;
        let rows = stmt.query_map(params![CONTEXT_HANDOFF_WATERMARK_NAMESPACE], |row| {
            row.get::<_, String>(0)
        })?;
        let mut keys = Vec::new();
        for row in rows {
            let key = row?;
            if storage_key_matches_runner(&key, driver_id, account_id) {
                keys.push(key);
            }
        }
        keys
    };
    let mut deleted = 0usize;
    for key in &matching_keys {
        deleted += tx.execute(
            "DELETE FROM kv_state WHERE namespace = ?1 AND key = ?2",
            params![ACP_THREAD_NAMESPACE, key],
        )?;
    }
    for key in &matching_watermark_keys {
        tx.execute(
            "DELETE FROM kv_state WHERE namespace = ?1 AND key = ?2",
            params![CONTEXT_HANDOFF_WATERMARK_NAMESPACE, key],
        )?;
    }
    tx.commit()?;
    Ok(deleted)
}

fn clear_acp_runner_session_states_with_retry(
    db: &StateDb,
    driver_id: &str,
    account_id: Option<&str>,
) -> StateResult<usize> {
    ads_state::retry_on_busy("acp.clear_runner_session_states", || {
        clear_acp_runner_session_states(db, driver_id, account_id)
    })
}

fn resolve_acp_idle_timeout() -> Option<Duration> {
    ["ADS_ACP_IDLE_TIMEOUT_MS", "ADS_AGENT_IDLE_TIMEOUT_MS"]
        .iter()
        .filter_map(|key| {
            std::env::var(key)
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })
        .next()
        .and_then(|value| value.parse::<u64>().ok())
        .map_or(Some(DEFAULT_IDLE_TIMEOUT), |milliseconds| {
            (milliseconds > 0).then(|| Duration::from_millis(milliseconds))
        })
}

fn resolve_acp_post_output_idle_timeout() -> Option<Duration> {
    std::env::var(ACP_POST_OUTPUT_IDLE_TIMEOUT_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<u64>().ok())
        .map_or(Some(DEFAULT_POST_OUTPUT_IDLE_TIMEOUT), |milliseconds| {
            (milliseconds > 0).then(|| Duration::from_millis(milliseconds))
        })
}

fn prompt_text(payload: &Map<String, Value>) -> Option<String> {
    payload
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn build_history_text(text: &str, image_count: usize) -> String {
    let mut lines = Vec::new();
    if !text.is_empty() {
        lines.push(text.to_string());
    }
    if image_count > 0 && (text.is_empty() || !text.contains("/api/attachments/")) {
        lines.push(format!("Images: {image_count}"));
    }
    lines.join("\n")
}

fn decode_image_blocks(
    payload: &Map<String, Value>,
    workspace_root: &Path,
    workspace_state_dir: &Path,
    workspaces_db_path: &Path,
) -> Result<Vec<ContentBlock>, String> {
    let explicit_images = match payload.get("images") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) if items.is_empty() => None,
        Some(Value::Array(items)) => Some(items),
        Some(_) => return Err("images must be an array".to_string()),
    };
    let Some(images) = explicit_images else {
        let text = payload
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let attachments = ads_state::resolve_workspace_image_attachments_from_text_in(
            workspace_state_dir,
            workspaces_db_path,
            workspace_root,
            text,
            DEFAULT_MAX_IMAGE_BYTES,
            DEFAULT_MAX_REQUEST_IMAGE_BYTES,
        )?;
        return Ok(attachments
            .into_iter()
            .map(|attachment| ContentBlock::Image {
                data: STANDARD.encode(&attachment.bytes),
                mime_type: attachment.mime_type,
                uri: url::Url::from_file_path(&attachment.file_path)
                    .ok()
                    .map(|url| url.to_string()),
            })
            .collect());
    };

    let mut allowed_roots: Vec<PathBuf> = Vec::new();
    if let Ok(canon) = fs::canonicalize(workspace_root) {
        allowed_roots.push(canon);
    }
    if let Ok(canon) = fs::canonicalize(workspace_state_dir) {
        allowed_roots.push(canon);
    }

    let mut blocks = Vec::with_capacity(images.len());
    let mut total_bytes = 0usize;
    for image in images {
        let record = image
            .as_object()
            .ok_or_else(|| "invalid image payload".to_string())?;
        if let Some(raw_path) = record
            .get("path")
            .or_else(|| record.get("localPath"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let resolved_candidate = {
                let path = Path::new(raw_path);
                if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    workspace_root.join(path)
                }
            };
            let canonical_path = fs::canonicalize(&resolved_candidate)
                .map_err(|error| format!("读取图片失败 ({raw_path}): {error}"))?;
            if !allowed_roots
                .iter()
                .any(|root| canonical_path.starts_with(root))
            {
                return Err(format!("图片路径不在工作区范围内: {raw_path}"));
            }
            let meta = fs::metadata(&canonical_path)
                .map_err(|error| format!("读取图片失败 ({raw_path}): {error}"))?;
            if !meta.is_file() {
                return Err(format!("图片路径不是普通文件: {raw_path}"));
            }
            let file_len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
            if file_len == 0 {
                return Err("图片内容为空".to_string());
            }
            if file_len > DEFAULT_MAX_IMAGE_BYTES {
                return Err(format!(
                    "图片超过 25MB 限制 ({}KB)",
                    file_len.div_ceil(1024)
                ));
            }
            let bytes = fs::read(&canonical_path)
                .map_err(|error| format!("读取图片失败 ({raw_path}): {error}"))?;
            if bytes.len() > DEFAULT_MAX_IMAGE_BYTES {
                return Err(format!(
                    "图片超过 25MB 限制 ({}KB)",
                    bytes.len().div_ceil(1024)
                ));
            }
            total_bytes = total_bytes.saturating_add(bytes.len());
            if total_bytes > DEFAULT_MAX_REQUEST_IMAGE_BYTES {
                return Err("单次请求图片总大小超过 50MB 限制".to_string());
            }
            let detected_mime = detect_image_mime(&bytes).ok_or_else(|| {
                "不支持或无效的图片格式（仅支持 PNG、JPEG、WebP、GIF、BMP）".to_string()
            })?;
            if let Some(explicit) = record.get("mime").and_then(Value::as_str) {
                let normalized = normalize_image_mime(explicit)?;
                if normalized != detected_mime {
                    return Err(format!("图片格式声明与内容不匹配: {explicit}"));
                }
            }
            let uri = url::Url::from_file_path(&canonical_path)
                .ok()
                .map(|url| url.to_string());
            blocks.push(ContentBlock::Image {
                data: STANDARD.encode(&bytes),
                mime_type: detected_mime.to_string(),
                uri,
            });
            continue;
        }

        let data = record
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| "图片缺少数据".to_string())?;
        let (header_mime, raw_encoded) = parse_data_uri(data);
        let encoded: String = raw_encoded.split_ascii_whitespace().collect();
        let bytes = STANDARD
            .decode(&encoded)
            .map_err(|_| "图片数据无效".to_string())?;
        if bytes.is_empty() {
            return Err("图片内容为空".to_string());
        }
        if bytes.len() > DEFAULT_MAX_IMAGE_BYTES {
            return Err(format!(
                "图片超过 25MB 限制 ({}KB)",
                bytes.len().div_ceil(1024)
            ));
        }
        total_bytes = total_bytes.saturating_add(bytes.len());
        if total_bytes > DEFAULT_MAX_REQUEST_IMAGE_BYTES {
            return Err("单次请求图片总大小超过 50MB 限制".to_string());
        }
        let detected_mime = detect_image_mime(&bytes).ok_or_else(|| {
            "不支持或无效的图片格式（仅支持 PNG、JPEG、WebP、GIF、BMP）".to_string()
        })?;
        if let Some(explicit) = record
            .get("mime")
            .and_then(Value::as_str)
            .filter(|v| !v.trim().is_empty())
            .or(header_mime)
        {
            let normalized = normalize_image_mime(explicit)?;
            if normalized != detected_mime {
                return Err(format!("图片格式声明与内容不匹配: {explicit}"));
            }
        }
        blocks.push(ContentBlock::Image {
            data: encoded,
            mime_type: detected_mime.to_string(),
            uri: None,
        });
    }
    Ok(blocks)
}

fn parse_data_uri(data: &str) -> (Option<&str>, &str) {
    let trimmed = data.trim();
    if let Some(rest) = trimmed.strip_prefix("data:")
        && let Some((header, body)) = rest.split_once(',')
    {
        let mime = header
            .split(';')
            .next()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        return (mime, body);
    }
    (None, trimmed)
}

fn normalize_image_mime(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "image/png" => Ok("image/png"),
        "image/jpeg" | "image/jpg" => Ok("image/jpeg"),
        "image/webp" => Ok("image/webp"),
        "image/gif" => Ok("image/gif"),
        "image/bmp" => Ok("image/bmp"),
        other => Err(format!("不支持的图片类型: {other}")),
    }
}

fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.starts_with(b"BM") {
        return Some("image/bmp");
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptHistoryOutcome {
    Running,
    Completed,
    Failed,
}

fn prompt_history_outcome(
    entries: &[HistoryEntry],
    client_message_id: &str,
) -> PromptHistoryOutcome {
    let mut in_turn = false;
    let mut terminal = None;
    for entry in entries {
        if entry.role == "user" {
            in_turn = history_client_message_id(entry.kind.as_deref()) == client_message_id;
            if in_turn {
                terminal = None;
            }
            continue;
        }
        if !in_turn {
            continue;
        }
        if entry.role == "ai" && !is_intermediate_assistant_history_kind(entry.kind.as_deref()) {
            terminal = Some(PromptHistoryOutcome::Completed);
        } else if entry.role == "status"
            && (entry.kind.as_deref() == Some("error")
                || entry
                    .kind
                    .as_deref()
                    .is_some_and(|kind| kind.starts_with("agent_message_error:")))
        {
            terminal = Some(PromptHistoryOutcome::Failed);
        }
    }
    terminal.unwrap_or(PromptHistoryOutcome::Running)
}

fn has_persisted_prompt(entries: &[HistoryEntry], client_message_id: &str) -> bool {
    entries.iter().any(|entry| {
        entry.role == "user"
            && history_client_message_id(entry.kind.as_deref()) == client_message_id
    })
}

fn hash_task_id(task_id: &str) -> i64 {
    let normalized = task_id.trim();
    if normalized.is_empty() {
        return 0;
    }
    let compact = normalized.replace('-', "");
    let hex = compact.chars().take(8).collect::<String>();
    if let Ok(parsed) = u32::from_str_radix(&hex, 16) {
        return i64::from(parsed);
    }
    let mut hash: u32 = 2_166_136_261;
    for byte in normalized.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(16_777_619);
    }
    i64::from(hash)
}

fn count_turn_tool_calls(events: &[AcpStreamEvent]) -> usize {
    let mut tool_ids: HashSet<&str> = HashSet::new();
    let mut anonymous_tools: usize = 0;

    for event in events {
        if let AcpStreamEvent::ToolCall {
            tool_call,
            is_update,
            ..
        } = event
        {
            let id = tool_call.tool_call_id.trim();
            if !id.is_empty() {
                tool_ids.insert(id);
            } else if !is_update {
                anonymous_tools = anonymous_tools.saturating_add(1);
            }
        }
    }

    tool_ids.len().saturating_add(anonymous_tools)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ToolCallInfo;

    fn make_tool_call(id: &str) -> ToolCallInfo {
        ToolCallInfo {
            tool_call_id: id.to_string(),
            title: None,
            kind: None,
            status: None,
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: None,
            raw_output: None,
            extra: Map::new(),
        }
    }

    #[test]
    fn count_turn_tool_calls_deduplicates_updates_by_id() {
        let events = vec![
            AcpStreamEvent::ToolCall {
                tool_call: make_tool_call("call-1"),
                is_update: false,
                ts: 1,
            },
            AcpStreamEvent::ToolCall {
                tool_call: make_tool_call("call-1"),
                is_update: true,
                ts: 2,
            },
            AcpStreamEvent::ToolCall {
                tool_call: make_tool_call("call-2"),
                is_update: false,
                ts: 3,
            },
            AcpStreamEvent::ToolCall {
                tool_call: make_tool_call(""),
                is_update: false,
                ts: 4,
            },
            AcpStreamEvent::ToolCall {
                tool_call: make_tool_call(""),
                is_update: true,
                ts: 5,
            },
        ];

        assert_eq!(count_turn_tool_calls(&events), 3);
    }

    #[test]
    fn decode_image_blocks_resolves_workspace_attachment_urls_when_images_omitted() {
        use ads_state::{
            AttachmentStore, CreateImageAttachment, WorkspaceDb, derive_workspace_state_id,
            workspace_state_path_in,
        };

        const PNG: &[u8] = &[
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H',
            b'D', b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, b'I', b'D', b'A', b'T', 0x78,
            0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00,
            0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
        ];

        let dir = tempfile::tempdir().expect("tempdir");
        let state_dir = dir.path().join("state");
        let workspaces_db_path = dir.path().join("db").join("custom-workspaces.db");
        let ws_a = dir.path().join("ws-a");
        let ws_b = dir.path().join("ws-b");
        fs::create_dir_all(&ws_a).expect("ws_a");
        fs::create_dir_all(&ws_b).expect("ws_b");

        let db = WorkspaceDb::open(&workspaces_db_path).expect("workspaces db");
        let sha256 = "a".repeat(64);
        let storage_key = format!("attachments/{}/{sha256}.png", &sha256[..2]);
        let path_a = workspace_state_path_in(&state_dir, &ws_a, &storage_key);
        fs::create_dir_all(path_a.parent().expect("parent")).expect("mkdir");
        fs::write(&path_a, PNG).expect("write png");
        let att_a = AttachmentStore::new(
            &db.connect().expect("conn"),
            &derive_workspace_state_id(&ws_a),
        )
        .create_or_get_image_attachment(CreateImageAttachment {
            task_id: None,
            filename: Some("a.png".to_string()),
            content_type: "image/png".to_string(),
            size_bytes: PNG.len() as i64,
            width: 1,
            height: 1,
            sha256,
            storage_key,
            now: Some(1_700_000_000_000),
        })
        .expect("create attachment");

        let mut payload = Map::new();
        payload.insert(
            "text".to_string(),
            json!(format!(
                "Inspect\n\n![attachment 1](/api/attachments/{}/raw)",
                att_a.id
            )),
        );
        let blocks = decode_image_blocks(&payload, &ws_a, &state_dir, &workspaces_db_path)
            .expect("resolve image block");
        assert_eq!(blocks.len(), 1);
        match &blocks[0] {
            ContentBlock::Image {
                data,
                mime_type,
                uri,
            } => {
                assert_eq!(mime_type, "image/png");
                assert_eq!(data, &STANDARD.encode(PNG));
                assert!(uri.as_deref().is_some_and(|u| u.starts_with("file://")));
            }
            other => panic!("expected image block, got {other:?}"),
        }

        // Cross-workspace lookup must fail cleanly.
        let cross_err = decode_image_blocks(&payload, &ws_b, &state_dir, &workspaces_db_path)
            .expect_err("cross-workspace attachment must fail");
        assert!(
            cross_err.contains("not found"),
            "unexpected err: {cross_err}"
        );

        // Missing attachment ID must fail cleanly.
        let mut missing_payload = Map::new();
        missing_payload.insert(
            "text".to_string(),
            json!("![attachment 1](/api/attachments/missing-id/raw)"),
        );
        let missing_err =
            decode_image_blocks(&missing_payload, &ws_a, &state_dir, &workspaces_db_path)
                .expect_err("missing attachment must fail");
        assert!(
            missing_err.contains("not found"),
            "unexpected err: {missing_err}"
        );
    }

    #[tokio::test]
    async fn save_turn_watermark_does_not_poison_context_size_across_model_switch_or_zero_usage() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = StateDb::open(dir.path().join("state.db")).expect("open db");
        let config = AcpPromptRunnerConfig::new(Arc::new(crate::driver::GenericAcpDriver::new(
            "agy", "agy",
        )));
        let runner = AcpPromptRunner::new(db.clone(), config);
        let history = HistoryStore::new("web-acopilot", 200, 16_000);
        let storage_key = "u1::p1::acopilot:generation:1::/repo::agy::default::web-acopilot";
        let epoch = runner.workspace_supervisor.epoch();

        // Turn 1: Gemini reports authoritative 1M window.
        runner
            .save_turn_watermark(
                storage_key,
                epoch,
                "sess-model-switch",
                &history,
                "u1::p1::acopilot:generation:1",
                Some(&crate::protocol::UsageUpdateInfo {
                    used: Some(300_000),
                    size: Some(1_048_576),
                    ..Default::default()
                }),
                Some("gemini-4-neon"),
                1_000,
            )
            .expect("save turn 1");

        // Turn 2: Same model family with zero usage must not clobber positive cached values.
        runner
            .save_turn_watermark(
                storage_key,
                epoch,
                "sess-model-switch",
                &history,
                "u1::p1::acopilot:generation:1",
                Some(&crate::protocol::UsageUpdateInfo {
                    used: Some(0),
                    size: Some(0),
                    ..Default::default()
                }),
                Some("gemini-4-neon-xhigh"),
                1_500,
            )
            .expect("save turn 2");
        {
            let conn = db.connect().expect("conn");
            let wm = load_context_handoff_watermark(&conn, storage_key)
                .expect("load wm")
                .expect("wm present");
            assert_eq!(wm.last_context_used, Some(300_000));
            assert_eq!(wm.last_context_size, Some(1_048_576));
            let cached = ads_state::load_session_context_usage(&conn, "agy", "sess-model-switch")
                .expect("load cache")
                .expect("cache present");
            assert_eq!(cached.used, Some(300_000));
            assert_eq!(cached.size, Some(1_048_576));
        }

        // Turn 3: User switches to Claude and hits quota pause (usage: None) -> must NOT carry
        // forward Gemini's 1M context size onto Claude in either watermark or durable cache.
        runner
            .save_turn_watermark(
                storage_key,
                epoch,
                "sess-model-switch",
                &history,
                "u1::p1::acopilot:generation:1",
                None,
                Some("claude-opus-4-6-thinking-high"),
                2_000,
            )
            .expect("save turn 3");
        {
            let conn = db.connect().expect("conn");
            let wm = load_context_handoff_watermark(&conn, storage_key)
                .expect("load wm")
                .expect("wm present");
            assert_eq!(wm.last_context_used, Some(300_000));
            assert_eq!(
                wm.last_context_size, None,
                "must not carry previous model's context size onto a different model family"
            );
            assert_eq!(
                wm.last_model.as_deref(),
                Some("claude-opus-4-6-thinking-high")
            );
            let cached = ads_state::load_session_context_usage(&conn, "agy", "sess-model-switch")
                .expect("load cache")
                .expect("cache present");
            assert_eq!(
                cached.model.as_deref(),
                Some("gemini-4-neon-xhigh"),
                "durable cache must not be poisoned with new model + old size"
            );
            assert_eq!(cached.size, Some(1_048_576));
        }
    }
}
