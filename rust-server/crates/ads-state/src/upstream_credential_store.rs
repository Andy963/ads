use std::collections::HashSet;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hkdf::Hkdf;
use rand::RngCore;
use rand::rngs::OsRng;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::{StateDb, StateError, StateResult, resolve_ads_state_dir};

pub const CREDENTIAL_MASTER_KEY_ENV: &str = "ADS_CREDENTIAL_MASTER_KEY";
pub const CREDENTIAL_KEY_ID_ENV: &str = "ADS_CREDENTIAL_KEY_ID";
pub const CREDENTIAL_PREVIOUS_KEYS_ENV: &str = "ADS_CREDENTIAL_PREVIOUS_KEYS";

const NAMESPACE: &str = "web_upstream_credentials";
const KEY_INFO_V1: &[u8] = b"ads:upstream-credentials:v1";
const KEY_INFO_V2: &[u8] = b"ads:upstream-credentials:v2";
const KEY_ID_DOMAIN: &[u8] = b"ads:upstream-credentials:kid:v2\0";
const MAX_KEY_BYTES: usize = 16_384;
const MAX_KEY_ID_LEN: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamCredentials {
    pub base_url: String,
    pub provider: String,
    pub api_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamCredentialMetadata {
    pub base_url: String,
    pub provider: String,
    pub has_api_key: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialRotationReport {
    pub total: usize,
    pub rotated: usize,
    pub skipped_already_active: usize,
    pub target_version: u8,
    pub target_key_id: Option<String>,
    pub dry_run: bool,
}

#[derive(Clone)]
pub struct UpstreamCredentialStore {
    db_path: Option<PathBuf>,
    key_file: Option<PathBuf>,
    master_key: Option<String>,
    master_key_id: Option<String>,
    previous_keys: Vec<String>,
    pepper: Option<String>,
}

#[derive(Clone)]
struct ActiveWriteKey {
    version: u8,
    key_id: Option<String>,
    key: [u8; 32],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CredentialEnvelope {
    version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key_id: Option<String>,
    base_url: String,
    provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
    iv: String,
    tag: String,
    ciphertext: String,
}

impl UpstreamCredentialStore {
    pub fn for_state_db(db_path: impl AsRef<Path>) -> Self {
        let db_path = db_path.as_ref().to_path_buf();
        let master_key = read_non_empty_env(CREDENTIAL_MASTER_KEY_ENV);
        let master_key_id = read_non_empty_env(CREDENTIAL_KEY_ID_ENV);
        let previous_keys = std::env::var(CREDENTIAL_PREVIOUS_KEYS_ENV)
            .ok()
            .map(|raw| parse_previous_keys(&raw))
            .unwrap_or_default();
        let pepper = read_non_empty_env("ADS_WEB_SESSION_PEPPER");
        let key_file = Some(
            db_path
                .parent()
                .map_or_else(resolve_ads_state_dir, Path::to_path_buf)
                .join("upstream-credentials.key"),
        );
        Self {
            db_path: Some(db_path),
            key_file,
            master_key,
            master_key_id,
            previous_keys,
            pepper,
        }
    }

    pub fn with_master_key(master_key: impl Into<String>) -> Self {
        Self {
            db_path: None,
            key_file: None,
            master_key: Some(master_key.into()),
            master_key_id: None,
            previous_keys: Vec::new(),
            pepper: None,
        }
    }

    pub fn with_key_id(mut self, key_id: impl Into<String>) -> Self {
        self.master_key_id = Some(key_id.into());
        self
    }

    pub fn with_previous_keys<I, S>(mut self, keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut seen = HashSet::new();
        self.previous_keys = keys
            .into_iter()
            .map(|value| value.into().trim().to_string())
            .filter(|value| !value.is_empty() && seen.insert(value.clone()))
            .collect();
        self
    }

    pub fn with_legacy_pepper(mut self, pepper: impl Into<String>) -> Self {
        self.pepper = Some(pepper.into());
        self
    }

    pub fn with_db_path(mut self, db_path: impl Into<PathBuf>) -> Self {
        let db_path = db_path.into();
        if self.key_file.is_none() {
            self.key_file = Some(
                db_path
                    .parent()
                    .map_or_else(resolve_ads_state_dir, Path::to_path_buf)
                    .join("upstream-credentials.key"),
            );
        }
        self.db_path = Some(db_path);
        self
    }

    pub fn with_pepper(pepper: impl Into<String>) -> Self {
        Self {
            db_path: None,
            key_file: None,
            master_key: None,
            master_key_id: None,
            previous_keys: Vec::new(),
            pepper: Some(pepper.into()),
        }
    }

    pub fn with_key_file(key_file: impl Into<PathBuf>) -> Self {
        Self {
            db_path: None,
            key_file: Some(key_file.into()),
            master_key: None,
            master_key_id: None,
            previous_keys: Vec::new(),
            pepper: None,
        }
    }

    pub fn has_dedicated_master_key(&self) -> bool {
        self.trimmed_master_key().is_some()
    }

    pub fn validate_configuration(&self) -> StateResult<()> {
        if let Some(raw_id) = self.master_key_id.as_deref() {
            let trimmed = raw_id.trim();
            if trimmed.is_empty() {
                return Ok(());
            }
            if !self.has_dedicated_master_key() {
                return Err(StateError::InvalidInput(format!(
                    "{CREDENTIAL_KEY_ID_ENV} requires {CREDENTIAL_MASTER_KEY_ENV} to be set"
                )));
            }
            if !is_valid_key_id(trimmed) {
                return Err(StateError::InvalidInput(format!(
                    "{CREDENTIAL_KEY_ID_ENV} must be 1..={MAX_KEY_ID_LEN} ASCII letters, numbers, dots, underscores, or hyphens starting with a letter or number"
                )));
            }
        }
        Ok(())
    }

    pub fn active_key_id(&self) -> StateResult<Option<String>> {
        self.validate_configuration()?;
        let Some(master_key) = self.trimmed_master_key() else {
            return Ok(None);
        };
        let key = derive_key_v2(master_key)?;
        Ok(Some(self.resolve_master_key_id(&key)?))
    }

    pub fn get_metadata(
        &self,
        connection: &rusqlite::Connection,
        owner: &str,
        profile: Option<&str>,
    ) -> StateResult<Option<UpstreamCredentialMetadata>> {
        let value = self.read_envelope(connection, owner, profile)?;
        Ok(value.map(|value| UpstreamCredentialMetadata {
            base_url: value.base_url,
            provider: value.provider,
            has_api_key: true,
        }))
    }

    pub fn get_credentials(
        &self,
        connection: &rusqlite::Connection,
        owner: &str,
        profile: Option<&str>,
    ) -> StateResult<Option<UpstreamCredentials>> {
        self.validate_configuration()?;
        let normalized_profile = profile_key(profile)?;
        let Some(value) = self.read_envelope(connection, owner, Some(&normalized_profile))? else {
            return Ok(None);
        };
        if value.profile.as_deref().unwrap_or("") != normalized_profile {
            return Err(decryption_error());
        }

        let (api_key, _) = self.decrypt_envelope(&value, owner, &normalized_profile)?;
        Ok(Some(UpstreamCredentials {
            base_url: value.base_url,
            provider: value.provider,
            api_key,
        }))
    }

    pub fn save(
        &self,
        connection: &rusqlite::Connection,
        owner: &str,
        credentials: &UpstreamCredentials,
        profile: Option<&str>,
    ) -> StateResult<()> {
        self.validate_configuration()?;
        let normalized_profile = profile_key(profile)?;
        require_owner(owner)?;
        let base_url = normalize_upstream_base_url(&credentials.base_url)?;
        let provider = credentials.provider.trim();
        let provider = if provider.is_empty() {
            "openai".to_string()
        } else {
            provider.to_string()
        };
        if utf16_len(&provider) > 128 {
            return Err(StateError::InvalidInput(
                "Invalid upstream credentials".to_string(),
            ));
        }
        let api_key = credentials.api_key.trim();
        if api_key.is_empty() || api_key.len() > MAX_KEY_BYTES {
            return Err(StateError::InvalidInput(
                "Invalid upstream credentials".to_string(),
            ));
        }

        let active = self.resolve_active_key(true)?.ok_or_else(|| {
            StateError::InvalidInput("Upstream encryption key is not configured".to_string())
        })?;
        let envelope = seal_envelope(
            &active,
            owner,
            &normalized_profile,
            base_url,
            provider,
            api_key,
        )?;
        let value = serde_json::to_string(&envelope).map_err(|error| {
            StateError::InvalidInput(format!("Invalid upstream credentials: {error}"))
        })?;

        self.restrict_database_permissions()?;
        connection.execute(
            "INSERT INTO kv_state (namespace, key, value, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(namespace, key) DO UPDATE SET
               value = excluded.value,
               updated_at = excluded.updated_at",
            params![
                NAMESPACE,
                record_key(owner, &normalized_profile),
                value,
                now_millis()
            ],
        )?;
        Ok(())
    }

    pub fn delete(
        &self,
        connection: &rusqlite::Connection,
        owner: &str,
        profile: Option<&str>,
    ) -> StateResult<bool> {
        let normalized_profile = profile_key(profile)?;
        require_owner(owner)?;
        let deleted = connection.execute(
            "DELETE FROM kv_state WHERE namespace = ?1 AND key = ?2",
            params![NAMESPACE, record_key(owner, &normalized_profile)],
        )?;
        Ok(deleted > 0)
    }

    /// Re-encrypts all persisted upstream credentials under the active key inside a
    /// single `BEGIN IMMEDIATE` transaction. If any stored record fails validation
    /// or decryption, no rows are modified and the error is returned.
    pub fn rotate_all(
        &self,
        connection: &mut rusqlite::Connection,
        dry_run: bool,
    ) -> StateResult<CredentialRotationReport> {
        self.validate_configuration()?;
        let active = self.resolve_active_key(!dry_run)?.ok_or_else(|| {
            StateError::InvalidInput("Upstream encryption key is not configured".to_string())
        })?;

        let behavior = if dry_run {
            TransactionBehavior::Deferred
        } else {
            TransactionBehavior::Immediate
        };
        let transaction = connection.transaction_with_behavior(behavior)?;
        let rows: Vec<(String, String)> = {
            let mut stmt = transaction
                .prepare("SELECT key, value FROM kv_state WHERE namespace = ?1 ORDER BY key ASC")?;
            let mapped = stmt.query_map(params![NAMESPACE], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut collected = Vec::new();
            for row in mapped {
                collected.push(row?);
            }
            collected
        };

        let mut rotated = 0usize;
        let mut skipped_already_active = 0usize;
        let updated_at = now_millis();

        for (raw_key, raw_value) in &rows {
            let (owner, profile) = parse_record_key(raw_key)?;
            let envelope: CredentialEnvelope =
                serde_json::from_str(raw_value).map_err(|_| invalid_configuration_error())?;
            validate_envelope(&envelope)?;
            if envelope.profile.as_deref().unwrap_or("") != profile {
                return Err(decryption_error());
            }

            let (api_key, already_active) = self.decrypt_envelope(&envelope, owner, profile)?;
            if already_active {
                skipped_already_active += 1;
                continue;
            }

            let new_envelope = seal_envelope(
                &active,
                owner,
                profile,
                envelope.base_url,
                envelope.provider,
                &api_key,
            )?;
            let encoded = serde_json::to_string(&new_envelope).map_err(|error| {
                StateError::InvalidInput(format!("Invalid upstream credentials: {error}"))
            })?;
            if !dry_run {
                transaction.execute(
                    "UPDATE kv_state SET value = ?1, updated_at = ?2 WHERE namespace = ?3 AND key = ?4",
                    params![encoded, updated_at, NAMESPACE, raw_key],
                )?;
            }
            rotated += 1;
        }

        if !dry_run {
            if rotated > 0 {
                self.restrict_database_permissions()?;
            }
            transaction.commit()?;
        }

        Ok(CredentialRotationReport {
            total: rows.len(),
            rotated,
            skipped_already_active,
            target_version: active.version,
            target_key_id: active.key_id,
            dry_run,
        })
    }

    pub fn rotate_all_in_db(
        &self,
        db: &StateDb,
        dry_run: bool,
    ) -> StateResult<CredentialRotationReport> {
        crate::retry_on_busy("credentials.rotate_all", || {
            let mut connection = db.connect()?;
            self.rotate_all(&mut connection, dry_run)
        })
    }

    /// Runs `rotate_all` against an already-existing SQLite state database path.
    /// Rejects missing paths without creating directories or files. Under `dry_run`,
    /// opens SQLite strictly read-only without running `StateDb::open` DDL or migrations.
    pub fn rotate_all_in_existing_db_path(
        &self,
        db_path: impl AsRef<Path>,
        dry_run: bool,
    ) -> StateResult<CredentialRotationReport> {
        self.validate_configuration()?;
        let db_path = db_path.as_ref();
        if !db_path.is_file() {
            return Err(StateError::InvalidInput(format!(
                "State database not found at {}; check ADS_STATE_DIR or ADS_STATE_DB_PATH",
                db_path.display()
            )));
        }

        if dry_run {
            return crate::retry_on_busy("credentials.rotate_all_dry_run", || {
                let mut connection = Connection::open_with_flags(
                    db_path,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )?;
                connection.busy_timeout(crate::SESSION_BUSY_TIMEOUT)?;
                connection.pragma_update(None, "query_only", "ON")?;
                validate_existing_state_schema_readonly(&connection)?;
                self.rotate_all(&mut connection, true)
            });
        }

        let state_db = StateDb::open(db_path)?;
        self.rotate_all_in_db(&state_db, false)
    }

    /// Verifies in strictly read-only mode that every persisted upstream credential
    /// record in an existing `state.db` passes schema validation and decrypts with
    /// the currently configured key(s). Never creates missing database or key files.
    pub fn verify_all_in_existing_db_path(&self, db_path: impl AsRef<Path>) -> StateResult<usize> {
        self.validate_configuration()?;
        let db_path = db_path.as_ref();
        if !db_path.is_file() {
            return Err(StateError::InvalidInput(format!(
                "State database not found at {}; check ADS_STATE_DIR or ADS_STATE_DB_PATH",
                db_path.display()
            )));
        }

        crate::retry_on_busy("credentials.verify_all", || {
            let connection = Connection::open_with_flags(
                db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            connection.busy_timeout(crate::SESSION_BUSY_TIMEOUT)?;
            connection.pragma_update(None, "query_only", "ON")?;
            validate_existing_state_schema_readonly(&connection)?;

            let mut stmt = connection
                .prepare("SELECT key, value FROM kv_state WHERE namespace = ?1 ORDER BY key ASC")?;
            let mapped = stmt.query_map(params![NAMESPACE], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut rows = Vec::new();
            for row in mapped {
                rows.push(row?);
            }
            for (raw_key, raw_value) in &rows {
                let (owner, profile) = parse_record_key(raw_key)?;
                let envelope: CredentialEnvelope =
                    serde_json::from_str(raw_value).map_err(|_| invalid_configuration_error())?;
                validate_envelope(&envelope)?;
                if envelope.profile.as_deref().unwrap_or("") != profile {
                    return Err(decryption_error());
                }
                let _ = self.decrypt_envelope(&envelope, owner, profile)?;
            }
            Ok(rows.len())
        })
    }

    fn read_envelope(
        &self,
        connection: &rusqlite::Connection,
        owner: &str,
        profile: Option<&str>,
    ) -> StateResult<Option<CredentialEnvelope>> {
        let normalized_profile = profile_key(profile)?;
        require_owner(owner)?;
        let value: Option<String> = connection
            .query_row(
                "SELECT value FROM kv_state WHERE namespace = ?1 AND key = ?2",
                params![NAMESPACE, record_key(owner, &normalized_profile)],
                |row| row.get(0),
            )
            .optional()?;
        let Some(value) = value else {
            return Ok(None);
        };
        let envelope: CredentialEnvelope =
            serde_json::from_str(&value).map_err(|_| invalid_configuration_error())?;
        validate_envelope(&envelope)?;
        Ok(Some(envelope))
    }

    fn trimmed_master_key(&self) -> Option<&str> {
        self.master_key
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    fn trimmed_pepper(&self) -> Option<&str> {
        self.pepper
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    fn resolve_master_key_id(&self, aes_key: &[u8; 32]) -> StateResult<String> {
        if let Some(custom) = self
            .master_key_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            if !is_valid_key_id(custom) {
                return Err(StateError::InvalidInput(format!(
                    "{CREDENTIAL_KEY_ID_ENV} must be 1..={MAX_KEY_ID_LEN} ASCII letters, numbers, dots, underscores, or hyphens starting with a letter or number"
                )));
            }
            return Ok(custom.to_string());
        }
        Ok(derive_default_key_id(aes_key))
    }

    fn resolve_active_in_memory_key(&self) -> StateResult<Option<ActiveWriteKey>> {
        if let Some(master_key) = self.trimmed_master_key() {
            let key = derive_key_v2(master_key)?;
            let key_id = self.resolve_master_key_id(&key)?;
            return Ok(Some(ActiveWriteKey {
                version: 2,
                key_id: Some(key_id),
                key,
            }));
        }

        if let Some(pepper) = self.trimmed_pepper() {
            let key = derive_key_v1(pepper)?;
            return Ok(Some(ActiveWriteKey {
                version: 1,
                key_id: None,
                key,
            }));
        }

        Ok(None)
    }

    fn resolve_active_key(&self, create_key_file: bool) -> StateResult<Option<ActiveWriteKey>> {
        if let Some(in_memory) = self.resolve_active_in_memory_key()? {
            return Ok(Some(in_memory));
        }

        let Some(key_file) = self.key_file.as_deref() else {
            return Ok(None);
        };
        if create_key_file {
            let key = read_or_create_private_key(key_file)?;
            Ok(Some(ActiveWriteKey {
                version: 1,
                key_id: None,
                key,
            }))
        } else {
            Ok(
                read_existing_private_key(key_file)?.map(|key| ActiveWriteKey {
                    version: 1,
                    key_id: None,
                    key,
                }),
            )
        }
    }

    fn decrypt_envelope(
        &self,
        envelope: &CredentialEnvelope,
        owner: &str,
        profile: &str,
    ) -> StateResult<(String, bool)> {
        let (iv, tag, ciphertext) = decode_ciphertext(envelope)?;
        let mut sealed = ciphertext;
        sealed.extend_from_slice(&tag);
        let aad = build_aad(
            envelope.version,
            envelope.key_id.as_deref(),
            owner,
            profile,
            &envelope.base_url,
            &envelope.provider,
        );
        let candidates = self.in_memory_decryption_candidates(envelope)?;

        for (key, is_exact_active) in candidates {
            if let Some(api_key) = try_decrypt_with_key(&key, &iv, &sealed, aad.as_bytes())? {
                return Ok((api_key, is_exact_active));
            }
        }

        // Evaluate key-file fallback lazily only after all in-memory keys have been
        // exhausted so a leftover/corrupt/non-private key file never blocks pepper
        // or master-key decryption.
        if envelope.version == 1
            && let Some(key_file) = self.key_file.as_deref()
            && let Some(file_key) = read_existing_private_key(key_file)?
            && let Some(api_key) = try_decrypt_with_key(&file_key, &iv, &sealed, aad.as_bytes())?
        {
            let is_exact_active =
                self.trimmed_master_key().is_none() && self.trimmed_pepper().is_none();
            return Ok((api_key, is_exact_active));
        }

        Err(decryption_error())
    }

    fn in_memory_decryption_candidates(
        &self,
        envelope: &CredentialEnvelope,
    ) -> StateResult<Vec<([u8; 32], bool)>> {
        let active = self.resolve_active_in_memory_key()?;
        let mut candidates: Vec<([u8; 32], bool)> = Vec::new();
        let push_unique =
            |list: &mut Vec<([u8; 32], bool)>, key: [u8; 32], is_exact_active: bool| {
                if let Some(existing) = list.iter_mut().find(|(candidate, _)| *candidate == key) {
                    if is_exact_active {
                        existing.1 = true;
                    }
                } else {
                    list.push((key, is_exact_active));
                }
            };

        match envelope.version {
            2 => {
                let env_kid = envelope.key_id.as_deref();
                if let Some(ref act) = active
                    && act.version == 2
                    && act.key_id.as_deref() == env_kid
                {
                    push_unique(&mut candidates, act.key, true);
                }

                let mut prev_derived = Vec::with_capacity(self.previous_keys.len());
                for secret in &self.previous_keys {
                    let key = derive_key_v2(secret)?;
                    let kid = derive_default_key_id(&key);
                    prev_derived.push((key, kid));
                }
                for (key, kid) in &prev_derived {
                    if Some(kid.as_str()) == env_kid {
                        push_unique(&mut candidates, *key, false);
                    }
                }
                if let Some(ref act) = active
                    && act.version == 2
                    && act.key_id.as_deref() != env_kid
                {
                    push_unique(&mut candidates, act.key, false);
                }
                for (key, _) in prev_derived {
                    push_unique(&mut candidates, key, false);
                }
                if let Some(pepper) = self.trimmed_pepper() {
                    push_unique(&mut candidates, derive_key_v2(pepper)?, false);
                }
            }
            1 => {
                if let Some(ref act) = active
                    && act.version == 1
                {
                    push_unique(&mut candidates, act.key, true);
                }
                if let Some(pepper) = self.trimmed_pepper() {
                    push_unique(&mut candidates, derive_key_v1(pepper)?, false);
                }
                for secret in &self.previous_keys {
                    push_unique(&mut candidates, derive_key_v1(secret)?, false);
                }
                if let Some(master) = self.trimmed_master_key() {
                    push_unique(&mut candidates, derive_key_v1(master)?, false);
                }
            }
            _ => return Err(invalid_configuration_error()),
        }

        Ok(candidates)
    }

    fn restrict_database_permissions(&self) -> StateResult<()> {
        let Some(db_path) = self.db_path.as_deref() else {
            return Ok(());
        };
        for suffix in ["", "-wal", "-shm"] {
            let path = PathBuf::from(format!("{}{suffix}", db_path.to_string_lossy()));
            match fs::set_permissions(&path, private_file_permissions()) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(StateError::Io(error)),
            }
        }
        Ok(())
    }
}

pub fn normalize_upstream_base_url(input: &str) -> StateResult<String> {
    let value = input.trim();
    if value.is_empty() {
        return Err(StateError::InvalidInput(
            "Upstream base URL is required".to_string(),
        ));
    }
    let candidate = if value.starts_with("//") {
        format!("https:{value}")
    } else if value.contains("://") {
        value.to_string()
    } else {
        format!("https://{value}")
    };
    let mut url = Url::parse(&candidate)
        .map_err(|_| StateError::InvalidInput("Invalid upstream base URL".to_string()))?;
    if !matches!(url.scheme(), "https" | "http") {
        return Err(StateError::InvalidInput(
            "Upstream base URL must use HTTP or HTTPS".to_string(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(StateError::InvalidInput(
            "Upstream base URL must not contain credentials".to_string(),
        ));
    }

    let mut pathname = url.path().trim_end_matches('/').to_string();
    for suffix in ["/responses", "/chat/completions", "/completions", "/models"] {
        if pathname.ends_with(suffix) {
            pathname.truncate(pathname.len() - suffix.len());
            break;
        }
    }
    if pathname.is_empty() {
        pathname = "/v1".to_string();
    }
    url.set_path(&pathname);
    url.set_query(None);
    url.set_fragment(None);
    let normalized = url.to_string();
    if utf16_len(&normalized) > 2048 {
        return Err(StateError::InvalidInput(
            "Upstream base URL is too long".to_string(),
        ));
    }
    Ok(normalized)
}

fn profile_key(profile: Option<&str>) -> StateResult<String> {
    let normalized = profile.unwrap_or("").trim().to_string();
    if utf16_len(&normalized) > 128 {
        return Err(StateError::InvalidInput(
            "Credential profile is too long".to_string(),
        ));
    }
    if !normalized.is_empty() {
        let mut chars = normalized.chars();
        let valid_first = chars
            .next()
            .is_some_and(|value| value.is_ascii_alphanumeric());
        if !valid_first
            || !normalized
                .chars()
                .all(|value| value.is_ascii_alphanumeric() || matches!(value, '.' | '_' | '-'))
        {
            return Err(StateError::InvalidInput(
                "Credential profile must contain only letters, numbers, dots, underscores, and hyphens"
                    .to_string(),
            ));
        }
    }
    Ok(normalized)
}

fn require_owner(owner: &str) -> StateResult<()> {
    if owner.trim().is_empty() {
        return Err(StateError::InvalidInput(
            "An authenticated owner is required".to_string(),
        ));
    }
    Ok(())
}

fn record_key(owner: &str, profile: &str) -> String {
    if profile.is_empty() {
        owner.to_string()
    } else {
        format!("{owner}\0profile:{profile}")
    }
}

fn parse_record_key(raw: &str) -> StateResult<(&str, &str)> {
    let (owner, profile) = match raw.split_once("\0profile:") {
        Some((owner, profile)) => (owner, profile),
        None => (raw, ""),
    };
    require_owner(owner)?;
    let _ = profile_key(if profile.is_empty() {
        None
    } else {
        Some(profile)
    })?;
    Ok((owner, profile))
}

fn read_non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn parse_previous_keys(raw: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    raw.split([',', '\n'])
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .filter(|value| seen.insert((*value).to_string()))
        .map(str::to_string)
        .collect()
}

fn is_valid_key_id(value: &str) -> bool {
    if value.is_empty() || value.len() > MAX_KEY_ID_LEN {
        return false;
    }
    let mut chars = value.chars();
    let valid_first = chars.next().is_some_and(|ch| ch.is_ascii_alphanumeric());
    valid_first
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

fn derive_key_v1(secret: &str) -> StateResult<[u8; 32]> {
    let hkdf = Hkdf::<Sha256>::new(None, secret.as_bytes());
    let mut key = [0_u8; 32];
    hkdf.expand(KEY_INFO_V1, &mut key)
        .map_err(|_| StateError::InvalidInput("Invalid upstream encryption key".to_string()))?;
    Ok(key)
}

fn derive_key_v2(secret: &str) -> StateResult<[u8; 32]> {
    let hkdf = Hkdf::<Sha256>::new(None, secret.as_bytes());
    let mut key = [0_u8; 32];
    hkdf.expand(KEY_INFO_V2, &mut key)
        .map_err(|_| StateError::InvalidInput("Invalid upstream encryption key".to_string()))?;
    Ok(key)
}

fn derive_default_key_id(aes_key: &[u8; 32]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(KEY_ID_DOMAIN);
    hasher.update(aes_key);
    let digest = hasher.finalize();
    let mut hex_prefix = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex_prefix, "{byte:02x}");
    }
    format!("k-{hex_prefix}")
}

fn seal_envelope(
    active: &ActiveWriteKey,
    owner: &str,
    normalized_profile: &str,
    base_url: String,
    provider: String,
    api_key: &str,
) -> StateResult<CredentialEnvelope> {
    let mut iv = [0_u8; 12];
    OsRng.fill_bytes(&mut iv);
    let cipher = Aes256Gcm::new_from_slice(&active.key)
        .map_err(|_| StateError::InvalidInput("Invalid upstream credentials".to_string()))?;
    let aad = build_aad(
        active.version,
        active.key_id.as_deref(),
        owner,
        normalized_profile,
        &base_url,
        &provider,
    );
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&iv),
            Payload {
                msg: api_key.as_bytes(),
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| StateError::InvalidInput("Invalid upstream credentials".to_string()))?;
    let (payload, encrypted) = ciphertext.split_at(ciphertext.len() - 16);

    Ok(CredentialEnvelope {
        version: active.version,
        key_id: active.key_id.clone(),
        base_url,
        provider,
        profile: (!normalized_profile.is_empty()).then(|| normalized_profile.to_string()),
        iv: STANDARD.encode(iv),
        tag: STANDARD.encode(encrypted),
        ciphertext: STANDARD.encode(payload),
    })
}

fn build_aad(
    version: u8,
    key_id: Option<&str>,
    owner: &str,
    profile: &str,
    base_url: &str,
    provider: &str,
) -> String {
    if version == 2 {
        let kid = key_id.unwrap_or_default();
        if profile.is_empty() {
            serde_json::json!(["v2", NAMESPACE, kid, owner, base_url, provider]).to_string()
        } else {
            serde_json::json!(["v2", NAMESPACE, kid, owner, profile, base_url, provider])
                .to_string()
        }
    } else if profile.is_empty() {
        serde_json::json!([NAMESPACE, owner, base_url, provider]).to_string()
    } else {
        serde_json::json!([NAMESPACE, owner, profile, base_url, provider]).to_string()
    }
}

fn validate_envelope(value: &CredentialEnvelope) -> StateResult<()> {
    let version_valid = match value.version {
        1 => value.key_id.is_none(),
        2 => value.key_id.as_deref().is_some_and(is_valid_key_id),
        _ => false,
    };
    let valid = version_valid
        && (1..=2048).contains(&utf16_len(&value.base_url))
        && (1..=128).contains(&utf16_len(&value.provider))
        && value
            .profile
            .as_deref()
            .is_none_or(|profile| utf16_len(profile) <= 128)
        && utf16_len(&value.iv) <= 32
        && utf16_len(&value.tag) <= 32
        && (1..=32_768).contains(&utf16_len(&value.ciphertext));
    if !valid {
        return Err(invalid_configuration_error());
    }
    Ok(())
}

fn try_decrypt_with_key(
    key: &[u8; 32],
    iv: &[u8],
    sealed: &[u8],
    aad: &[u8],
) -> StateResult<Option<String>> {
    let Ok(cipher) = Aes256Gcm::new_from_slice(key) else {
        return Ok(None);
    };
    let Ok(plaintext) = cipher.decrypt(Nonce::from_slice(iv), Payload { msg: sealed, aad }) else {
        return Ok(None);
    };
    String::from_utf8(plaintext)
        .map(Some)
        .map_err(|_| decryption_error())
}

fn validate_existing_state_schema_readonly(connection: &Connection) -> StateResult<()> {
    let has_schema_version: bool = connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_version'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if has_schema_version {
        let found: i64 = connection.query_row(
            "SELECT version FROM schema_version WHERE id = 1",
            [],
            |row| row.get(0),
        )?;
        if found > crate::STATE_SCHEMA_VERSION {
            return Err(StateError::UnsupportedSchemaVersion {
                database: "state",
                found,
                expected: crate::STATE_SCHEMA_VERSION,
            });
        }
    }
    Ok(())
}

fn decode_ciphertext(value: &CredentialEnvelope) -> StateResult<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    let iv = STANDARD.decode(&value.iv).map_err(|_| decryption_error())?;
    let tag = STANDARD
        .decode(&value.tag)
        .map_err(|_| decryption_error())?;
    let ciphertext = STANDARD
        .decode(&value.ciphertext)
        .map_err(|_| decryption_error())?;
    if iv.len() != 12 || tag.len() != 16 || ciphertext.is_empty() {
        return Err(decryption_error());
    }
    Ok((iv, tag, ciphertext))
}

fn read_or_create_private_key(filename: &Path) -> StateResult<[u8; 32]> {
    if let Some(parent) = filename.parent() {
        let mut builder = DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(parent)?;
    }

    let mut create = OpenOptions::new();
    create.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        create.mode(0o600);
    }
    match create.open(filename) {
        Ok(mut file) => {
            let mut key = [0_u8; 32];
            OsRng.fill_bytes(&mut key);
            std::io::Write::write_all(&mut file, &key)?;
            return Ok(key);
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(StateError::Io(error)),
    }

    read_existing_private_key(filename)?
        .ok_or_else(|| StateError::InvalidInput("Invalid upstream encryption key".to_string()))
}

fn read_existing_private_key(filename: &Path) -> StateResult<Option<[u8; 32]>> {
    let mut open = OpenOptions::new();
    open.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = match open.open(filename) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(StateError::Io(error)),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.mode() & 0o077 != 0 {
            return Err(StateError::InvalidInput(
                "Upstream encryption key must be a private file".to_string(),
            ));
        }
    }
    let mut key = Vec::new();
    file.read_to_end(&mut key)?;
    if key.len() != 32 {
        return Err(StateError::InvalidInput(
            "Invalid upstream encryption key".to_string(),
        ));
    }
    key.try_into()
        .map(Some)
        .map_err(|_| StateError::InvalidInput("Invalid upstream encryption key".to_string()))
}

fn private_file_permissions() -> fs::Permissions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::Permissions::from_mode(0o600)
    }
    #[cfg(not(unix))]
    {
        fs::Permissions::readonly()
    }
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis() as i64)
        .unwrap_or(0)
}

fn invalid_configuration_error() -> StateError {
    StateError::InvalidInput(
        "Saved upstream configuration is invalid; re-enter the endpoint and API key".to_string(),
    )
}

fn decryption_error() -> StateError {
    StateError::InvalidInput(
        "Saved upstream credentials cannot be decrypted; re-enter the API key".to_string(),
    )
}
