use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use ads_contract::auth::LoginRequest;
use ads_contract::time::now_unix_seconds;
use ads_contract::{DEFAULT_SESSION_TTL_SECONDS, MIN_SESSION_TTL_SECONDS};
use ads_state::{
    NewWebSession, ResetAdminRecord, StateDb, StateError, WebUser, count_users, create_session,
    find_primary_active_user, find_user_by_id, find_user_credential_by_username,
    insert_user_if_empty, lookup_session_by_token_hash, record_login, reset_admin_user,
    revoke_session_by_token_hash, touch_session,
};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use rand::rngs::OsRng;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use thiserror::Error;
use uuid::Uuid;

use crate::password::{DUMMY_SCRYPT_HASH, verify_password_scrypt};
use crate::rate_limit::{
    DEFAULT_BASE_LOCKOUT, DEFAULT_MAX_ATTEMPTS, LoginRateLimiter, build_login_rate_limit_keys,
};

/// Conservative default maximum simultaneous login scrypt verifications.
/// Each verification allocates ~16 MiB (`N=16384, r=8, p=1`), so 4 caps active
/// scrypt memory at ~64 MiB while preventing Tokio blocking-pool exhaustion.
pub const DEFAULT_LOGIN_MAX_CONCURRENCY: usize = 4;
pub const LOGIN_MAX_CONCURRENCY_ENV: &str = "ADS_WEB_LOGIN_MAX_CONCURRENCY";
pub const SESSION_PEPPER_ENV: &str = "ADS_WEB_SESSION_PEPPER";

pub type PasswordVerifier = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AuthConfigError {
    #[error(
        "ADS_WEB_SESSION_PEPPER must be set to a non-empty secret to start the ADS Web server. \
         Configure ADS_WEB_SESSION_PEPPER in your environment or .env file \
         (note: enabling or changing the pepper invalidates existing Web sessions and requires users to log in again)."
    )]
    MissingSessionPepper,
}

#[derive(Debug, Clone)]
pub struct AuthConfig {
    pub session_ttl_seconds: i64,
    pub session_pepper: String,
    pub sliding_sessions: bool,
    pub login_max_attempts: u32,
    pub login_base_lockout: Duration,
    pub login_max_concurrency: usize,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            session_ttl_seconds: DEFAULT_SESSION_TTL_SECONDS,
            session_pepper: String::new(),
            sliding_sessions: false,
            login_max_attempts: DEFAULT_MAX_ATTEMPTS,
            login_base_lockout: DEFAULT_BASE_LOCKOUT,
            login_max_concurrency: DEFAULT_LOGIN_MAX_CONCURRENCY,
        }
    }
}

impl AuthConfig {
    /// Reads auth settings from environment variables without enforcing the
    /// Web-server-only `ADS_WEB_SESSION_PEPPER` requirement. Appropriate for
    /// offline admin CLI commands (`init-admin`, `reset-admin`) that do not
    /// issue Web sessions.
    pub fn from_env() -> Self {
        Self {
            session_ttl_seconds: parse_env_i64("ADS_WEB_SESSION_TTL_SECONDS")
                .unwrap_or(DEFAULT_SESSION_TTL_SECONDS)
                .max(MIN_SESSION_TTL_SECONDS),
            session_pepper: std::env::var(SESSION_PEPPER_ENV)
                .unwrap_or_default()
                .trim()
                .to_string(),
            sliding_sessions: parse_env_bool("ADS_WEB_SESSION_SLIDING", false),
            login_max_attempts: parse_env_u32("ADS_WEB_LOGIN_MAX_ATTEMPTS")
                .unwrap_or(DEFAULT_MAX_ATTEMPTS)
                .max(1),
            login_base_lockout: Duration::from_millis(
                parse_env_u64("ADS_WEB_LOGIN_LOCKOUT_MS")
                    .unwrap_or(DEFAULT_BASE_LOCKOUT.as_millis() as u64)
                    .max(1_000),
            ),
            login_max_concurrency: parse_login_max_concurrency(
                std::env::var(LOGIN_MAX_CONCURRENCY_ENV).ok().as_deref(),
            ),
        }
    }

    /// Reads auth settings from the environment and validates all requirements
    /// for starting the HTTP/WebSocket server (including a non-empty
    /// `ADS_WEB_SESSION_PEPPER`).
    pub fn from_env_for_server() -> Result<Self, AuthConfigError> {
        let config = Self::from_env();
        config.validate_for_server()?;
        Ok(config)
    }

    /// Validates that this configuration is safe for starting the Web server.
    pub fn validate_for_server(&self) -> Result<(), AuthConfigError> {
        if self.session_pepper.trim().is_empty() {
            return Err(AuthConfigError::MissingSessionPepper);
        }
        Ok(())
    }

    pub fn with_login_max_concurrency(mut self, max_concurrency: usize) -> Self {
        self.login_max_concurrency = max_concurrency.max(1);
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct RequestMetadata {
    pub ip: Option<String>,
    pub user_agent: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AuthenticatedSession {
    pub user: WebUser,
    pub token_hash: String,
    pub refresh_expires_at: Option<i64>,
}

#[derive(Debug)]
pub enum LoginOutcome {
    Success {
        token: String,
        expires_at: i64,
        user: WebUser,
    },
    Unauthorized,
    Locked {
        retry_after: Duration,
    },
    InvalidPayload,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InitAdminOutcome {
    Created { user_id: String, username: String },
    AlreadyInitialized,
    InvalidInput(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResetAdminOutcome {
    Created {
        user_id: String,
        username: String,
    },
    Updated {
        user_id: String,
        username: String,
        previous_username: String,
    },
    InvalidInput(&'static str),
}

#[derive(Debug, Error)]
pub enum AuthError {
    #[error(transparent)]
    State(#[from] StateError),
}

struct VerificationSemaphore {
    state: Mutex<usize>,
    available: Condvar,
}

impl VerificationSemaphore {
    fn new(permits: usize) -> Self {
        Self {
            state: Mutex::new(permits.max(1)),
            available: Condvar::new(),
        }
    }

    fn acquire(&self) -> VerificationPermit<'_> {
        let mut available = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while *available == 0 {
            available = self
                .available
                .wait(available)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        *available -= 1;
        VerificationPermit { semaphore: self }
    }
}

struct VerificationPermit<'a> {
    semaphore: &'a VerificationSemaphore,
}

impl Drop for VerificationPermit<'_> {
    fn drop(&mut self) {
        let mut available = self
            .semaphore
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *available += 1;
        self.semaphore.available.notify_one();
    }
}

struct RateLimitReservationGuard<'a> {
    limiter: &'a Mutex<LoginRateLimiter>,
    keys: Vec<String>,
    settled: bool,
}

impl<'a> RateLimitReservationGuard<'a> {
    fn new(limiter: &'a Mutex<LoginRateLimiter>, keys: Vec<String>) -> Self {
        Self {
            limiter,
            keys,
            settled: false,
        }
    }

    fn complete_failure(mut self) {
        self.settled = true;
        self.limiter
            .lock()
            .expect("login limiter lock")
            .complete_failure(&self.keys);
    }

    fn complete_success(mut self) {
        self.settled = true;
        self.limiter
            .lock()
            .expect("login limiter lock")
            .complete_success(&self.keys);
    }
}

impl Drop for RateLimitReservationGuard<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.limiter
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .release_reservation(&self.keys);
        }
    }
}

pub struct AuthService {
    db: StateDb,
    config: AuthConfig,
    limiter: Mutex<LoginRateLimiter>,
    verification_semaphore: VerificationSemaphore,
    password_verifier: PasswordVerifier,
}

impl AuthService {
    pub fn new(db: StateDb, mut config: AuthConfig) -> Self {
        config.login_max_concurrency = config.login_max_concurrency.max(1);
        let limiter = LoginRateLimiter::new(config.login_max_attempts, config.login_base_lockout);
        let verification_semaphore = VerificationSemaphore::new(config.login_max_concurrency);
        Self {
            db,
            config,
            limiter: Mutex::new(limiter),
            verification_semaphore,
            password_verifier: Arc::new(verify_password_scrypt),
        }
    }

    pub fn with_password_verifier(mut self, verifier: PasswordVerifier) -> Self {
        self.password_verifier = verifier;
        self
    }

    pub fn login_max_concurrency(&self) -> usize {
        self.config.login_max_concurrency
    }

    pub fn check_login_locked(
        &self,
        request: &LoginRequest,
        metadata: &RequestMetadata,
    ) -> Option<Duration> {
        let keys = build_login_rate_limit_keys(request.username.trim(), metadata.ip.as_deref());
        let state = self
            .limiter
            .lock()
            .expect("login limiter lock")
            .check(&keys);
        state.locked.then_some(state.retry_after)
    }

    fn verify_password_bounded(&self, password: &str, stored_hash: &str) -> bool {
        let _permit = self.verification_semaphore.acquire();
        (self.password_verifier)(password, stored_hash)
    }

    pub fn db(&self) -> &StateDb {
        &self.db
    }

    pub fn status(&self) -> Result<bool, AuthError> {
        Ok(count_users(&self.db)? > 0)
    }

    pub fn init_admin(
        &self,
        username: &str,
        password: &str,
    ) -> Result<InitAdminOutcome, AuthError> {
        let username = username.trim();
        if username.is_empty() {
            return Ok(InitAdminOutcome::InvalidInput("username is required"));
        }
        if password.is_empty() {
            return Ok(InitAdminOutcome::InvalidInput("password is required"));
        }
        if count_users(&self.db)? > 0 {
            return Ok(InitAdminOutcome::AlreadyInitialized);
        }

        let user_id = Uuid::new_v4().to_string();
        let password_hash = crate::hash_password_scrypt(password);
        let created = insert_user_if_empty(
            &self.db,
            &user_id,
            username,
            &password_hash,
            now_unix_seconds(),
        )?;
        if !created {
            return Ok(InitAdminOutcome::AlreadyInitialized);
        }
        Ok(InitAdminOutcome::Created {
            user_id,
            username: username.to_string(),
        })
    }

    pub fn reset_admin(
        &self,
        username: &str,
        password: &str,
    ) -> Result<ResetAdminOutcome, AuthError> {
        self.reset_admin_at(username, password, now_unix_seconds())
    }

    pub fn reset_admin_at(
        &self,
        username: &str,
        password: &str,
        now_seconds: i64,
    ) -> Result<ResetAdminOutcome, AuthError> {
        let username = username.trim();
        if username.is_empty() {
            return Ok(ResetAdminOutcome::InvalidInput("username is required"));
        }
        if password.is_empty() {
            return Ok(ResetAdminOutcome::InvalidInput("password is required"));
        }

        let password_hash = crate::hash_password_scrypt(password);
        let new_user_id = Uuid::new_v4().to_string();
        match reset_admin_user(
            &self.db,
            &new_user_id,
            username,
            &password_hash,
            now_seconds,
        )? {
            ResetAdminRecord::Created { user_id } => Ok(ResetAdminOutcome::Created {
                user_id,
                username: username.to_string(),
            }),
            ResetAdminRecord::Updated {
                user_id,
                previous_username,
            } => Ok(ResetAdminOutcome::Updated {
                user_id,
                username: username.to_string(),
                previous_username,
            }),
        }
    }

    pub fn login(
        &self,
        request: &LoginRequest,
        metadata: &RequestMetadata,
    ) -> Result<LoginOutcome, AuthError> {
        self.login_at(request, metadata, now_unix_seconds())
    }

    pub fn login_at(
        &self,
        request: &LoginRequest,
        metadata: &RequestMetadata,
        now_seconds: i64,
    ) -> Result<LoginOutcome, AuthError> {
        if !request.is_valid() {
            return Ok(LoginOutcome::InvalidPayload);
        }

        let username = request.username.trim();
        let keys = build_login_rate_limit_keys(username, metadata.ip.as_deref());
        let lock_state = self
            .limiter
            .lock()
            .expect("login limiter lock")
            .try_reserve(&keys);
        if lock_state.locked {
            return Ok(LoginOutcome::Locked {
                retry_after: lock_state.retry_after,
            });
        }
        let reservation = RateLimitReservationGuard::new(&self.limiter, keys);

        let credential = find_user_credential_by_username(&self.db, username)?;
        let (target_hash, account_active) = match credential.as_ref() {
            Some(cred) if cred.user.disabled_at.is_none() => (cred.password_hash.as_str(), true),
            _ => (DUMMY_SCRYPT_HASH, false),
        };
        let password_matches = self.verify_password_bounded(&request.password, target_hash);
        let valid = account_active && password_matches;
        if !valid {
            reservation.complete_failure();
            return Ok(LoginOutcome::Unauthorized);
        }
        reservation.complete_success();

        let credential = credential.expect("validated credential is present");
        let token = generate_session_token();
        let token_hash = hash_session_token(&token, &self.config.session_pepper);
        let session_id = Uuid::new_v4().to_string();
        let expires_at = now_seconds + self.config.session_ttl_seconds;
        create_session(
            &self.db,
            NewWebSession {
                id: &session_id,
                user_id: &credential.user.id,
                token_hash: &token_hash,
                created_at: now_seconds,
                expires_at,
                last_seen_ip: metadata.ip.as_deref(),
                user_agent: metadata.user_agent.as_deref(),
            },
        )?;
        record_login(&self.db, &credential.user.id, now_seconds)?;

        Ok(LoginOutcome::Success {
            token,
            expires_at,
            user: credential.user,
        })
    }

    pub fn authenticate_connector(
        &self,
        authorization: Option<&str>,
    ) -> Result<Option<AuthenticatedSession>, AuthError> {
        let connector_token = std::env::var("ADS_CONNECTOR_TOKEN")
            .unwrap_or_default()
            .trim()
            .to_string();
        self.authenticate_connector_with_token(authorization, &connector_token)
    }

    pub fn authenticate_connector_with_token(
        &self,
        authorization: Option<&str>,
        expected_connector_token: &str,
    ) -> Result<Option<AuthenticatedSession>, AuthError> {
        let connector_token = expected_connector_token.trim();
        if connector_token.is_empty() {
            return Ok(None);
        }
        let Some(bearer_token) = parse_bearer_token(authorization) else {
            return Ok(None);
        };
        if !constant_time_token_eq(connector_token, &bearer_token) {
            return Ok(None);
        }

        let configured_user_id = std::env::var("ADS_CONNECTOR_USER_ID")
            .unwrap_or_default()
            .trim()
            .to_string();
        let (user_id, username) =
            if !configured_user_id.is_empty() && configured_user_id != "connector" {
                (configured_user_id.clone(), configured_user_id)
            } else {
                match find_primary_active_user(&self.db) {
                    Ok(Some(user)) => (user.id, user.username),
                    _ => {
                        let fallback = if configured_user_id.is_empty() {
                            "connector".to_string()
                        } else {
                            configured_user_id
                        };
                        (fallback.clone(), fallback)
                    }
                }
            };

        Ok(Some(AuthenticatedSession {
            user: WebUser {
                id: user_id,
                username,
                created_at: 0,
                updated_at: 0,
                last_login_at: None,
                disabled_at: None,
            },
            token_hash: hash_session_token(&bearer_token, &self.config.session_pepper),
            refresh_expires_at: None,
        }))
    }

    pub fn authenticate(
        &self,
        token: &str,
        metadata: &RequestMetadata,
    ) -> Result<Option<AuthenticatedSession>, AuthError> {
        self.authenticate_at(token, metadata, now_unix_seconds())
    }

    pub fn authenticate_at(
        &self,
        token: &str,
        metadata: &RequestMetadata,
        now_seconds: i64,
    ) -> Result<Option<AuthenticatedSession>, AuthError> {
        let token = token.trim();
        if token.is_empty() {
            return Ok(None);
        }

        let token_hash = hash_session_token(token, &self.config.session_pepper);
        let Some(session) = lookup_session_by_token_hash(&self.db, &token_hash)? else {
            return Ok(None);
        };
        if session.revoked_at.is_some() || session.expires_at <= now_seconds {
            return Ok(None);
        }
        let Some(user) = find_user_by_id(&self.db, &session.user_id)? else {
            return Ok(None);
        };

        let refresh_expires_at = if self.config.sliding_sessions
            && session.expires_at - now_seconds < self.config.session_ttl_seconds / 2
        {
            Some(now_seconds + self.config.session_ttl_seconds)
        } else {
            None
        };
        touch_session(
            &self.db,
            &session.token_hash,
            now_seconds,
            metadata.ip.as_deref(),
            metadata.user_agent.as_deref(),
            refresh_expires_at,
        )?;

        Ok(Some(AuthenticatedSession {
            user,
            token_hash,
            refresh_expires_at,
        }))
    }

    pub fn logout(&self, token: &str) -> Result<bool, AuthError> {
        self.logout_at(token, now_unix_seconds())
    }

    pub fn logout_at(&self, token: &str, now_seconds: i64) -> Result<bool, AuthError> {
        let token = token.trim();
        if token.is_empty() {
            return Ok(false);
        }
        let token_hash = hash_session_token(token, &self.config.session_pepper);
        Ok(revoke_session_by_token_hash(
            &self.db,
            &token_hash,
            now_seconds,
        )?)
    }

    pub fn session_ttl_seconds(&self) -> i64 {
        self.config.session_ttl_seconds
    }
}

fn constant_time_token_eq(expected: &str, candidate: &str) -> bool {
    static COMPARE_KEY: OnceLock<[u8; 32]> = OnceLock::new();
    let key = COMPARE_KEY.get_or_init(|| {
        let mut bytes = [0_u8; 32];
        OsRng.fill_bytes(&mut bytes);
        bytes
    });
    let digest = |value: &str| {
        let mut hasher = Sha256::new();
        hasher.update(b"ads-connector-token-eq-v1:");
        hasher.update(key);
        hasher.update((value.len() as u64).to_le_bytes());
        hasher.update(value.as_bytes());
        hasher.finalize()
    };
    let expected_digest = digest(expected);
    let candidate_digest = digest(candidate);
    expected_digest
        .as_slice()
        .ct_eq(candidate_digest.as_slice())
        .into()
}

fn parse_bearer_token(authorization: Option<&str>) -> Option<String> {
    let raw = authorization?.trim();
    let (scheme, token) = raw.split_once(char::is_whitespace)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    (!token.is_empty()).then(|| token.to_string())
}

pub fn hash_session_token(token: &str, pepper: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    if !pepper.is_empty() {
        hasher.update(b":");
        hasher.update(pepper.as_bytes());
    }
    hex::encode(hasher.finalize())
}

fn generate_session_token() -> String {
    let mut bytes = [0_u8; 32];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn parse_env_i64(name: &str) -> Option<i64> {
    std::env::var(name).ok()?.trim().parse().ok()
}

fn parse_env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.trim().parse().ok()
}

fn parse_env_u32(name: &str) -> Option<u32> {
    std::env::var(name).ok()?.trim().parse().ok()
}

fn parse_login_max_concurrency(raw: Option<&str>) -> usize {
    raw.and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_LOGIN_MAX_CONCURRENCY)
        .max(1)
}

fn parse_env_bool(name: &str, default: bool) -> bool {
    let Ok(raw) = std::env::var(name) else {
        return default;
    };
    match raw.trim().to_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => default,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_LOGIN_MAX_CONCURRENCY, constant_time_token_eq, parse_bearer_token,
        parse_login_max_concurrency,
    };

    #[test]
    fn parses_bearer_tokens_like_node() {
        assert_eq!(
            parse_bearer_token(Some("Bearer connector-secret")).as_deref(),
            Some("connector-secret")
        );
        assert_eq!(
            parse_bearer_token(Some("bearer\ttoken")).as_deref(),
            Some("token")
        );
        assert_eq!(parse_bearer_token(Some("Basic abc")), None);
        assert_eq!(parse_bearer_token(Some("Bearer   ")), None);
        assert_eq!(parse_bearer_token(None), None);
    }

    #[test]
    fn parses_login_max_concurrency_with_conservative_default_and_lower_bound() {
        assert_eq!(
            parse_login_max_concurrency(None),
            DEFAULT_LOGIN_MAX_CONCURRENCY
        );
        assert_eq!(
            parse_login_max_concurrency(Some("invalid")),
            DEFAULT_LOGIN_MAX_CONCURRENCY
        );
        assert_eq!(parse_login_max_concurrency(Some("0")), 1);
        assert_eq!(parse_login_max_concurrency(Some("8")), 8);
    }

    #[test]
    fn constant_time_token_comparison_matches_only_exact_token() {
        assert!(constant_time_token_eq("secret-token", "secret-token"));
        assert!(!constant_time_token_eq("secret-token", "secret-tokeN"));
        assert!(!constant_time_token_eq("secret-token", "secret-token-extra"));
        assert!(!constant_time_token_eq("secret-token", "secret"));
    }
}
