use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{StateError, StateResult};

const MAX_NAME_CHARS: usize = 120;
const MAX_PROVIDER_CHARS: usize = 32;
const MAX_EMAIL_CHARS: usize = 254;
const MAX_NOTE_CHARS: usize = 500;
const MAX_AGY_QUOTA_JSON_BYTES: usize = 64 * 1024;
const MAX_JS_TIMESTAMP_MS: i64 = 8_640_000_000_000_000;
const DEFAULT_PROVIDER: &str = "agy";

const ACCOUNT_RESET_RECORDS_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS account_reset_records (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  provider TEXT NOT NULL DEFAULT 'agy',
  account_email TEXT NOT NULL DEFAULT '',
  note TEXT NOT NULL DEFAULT '',
  five_hour_reset_at INTEGER,
  five_hour_exhausted INTEGER NOT NULL DEFAULT 0 CHECK(five_hour_exhausted IN (0, 1)),
  weekly_reset_at INTEGER,
  weekly_exhausted INTEGER NOT NULL DEFAULT 0 CHECK(weekly_exhausted IN (0, 1)),
  agy_quota_json TEXT,
  last_synced_at INTEGER,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_account_reset_records_provider_email
  ON account_reset_records(provider, account_email);
"#;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountResetRecord {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub account_email: String,
    pub note: String,
    pub five_hour_reset_at: Option<i64>,
    pub five_hour_exhausted: bool,
    pub weekly_reset_at: Option<i64>,
    pub weekly_exhausted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_quota: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_synced_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CreateAccountResetInput {
    pub name: String,
    pub provider: Option<String>,
    pub account_email: Option<String>,
    pub note: Option<String>,
    pub five_hour_reset_at: Option<i64>,
    pub five_hour_exhausted: bool,
    pub weekly_reset_at: Option<i64>,
    pub weekly_exhausted: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateAccountResetInput {
    pub name: Option<String>,
    pub provider: Option<String>,
    pub account_email: Option<String>,
    pub note: Option<String>,
    pub five_hour_reset_at: Option<Option<i64>>,
    pub five_hour_exhausted: Option<bool>,
    pub weekly_reset_at: Option<Option<i64>>,
    pub weekly_exhausted: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyQuotaSyncUpdate {
    pub five_hour_reset_at: Option<i64>,
    pub five_hour_exhausted: bool,
    pub weekly_reset_at: Option<i64>,
    pub weekly_exhausted: bool,
    pub agy_quota_json: String,
}

pub fn ensure_account_reset_tables(connection: &Connection) -> StateResult<()> {
    connection.execute_batch(ACCOUNT_RESET_RECORDS_SCHEMA_SQL)?;
    Ok(())
}

pub fn list_account_reset_records(connection: &Connection) -> StateResult<Vec<AccountResetRecord>> {
    let mut statement = connection.prepare(
        "SELECT id, name, provider, account_email, note,
                five_hour_reset_at, five_hour_exhausted,
                weekly_reset_at, weekly_exhausted,
                agy_quota_json, last_synced_at,
                created_at, updated_at
         FROM account_reset_records
         ORDER BY updated_at DESC, created_at DESC, id ASC",
    )?;
    let rows = statement
        .query_map([], map_account_reset_record)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub fn get_account_reset_record(
    connection: &Connection,
    id: &str,
) -> StateResult<Option<AccountResetRecord>> {
    let id = id.trim();
    if id.is_empty() {
        return Ok(None);
    }
    connection
        .query_row(
            "SELECT id, name, provider, account_email, note,
                    five_hour_reset_at, five_hour_exhausted,
                    weekly_reset_at, weekly_exhausted,
                    agy_quota_json, last_synced_at,
                    created_at, updated_at
             FROM account_reset_records
             WHERE id = ?1",
            params![id],
            map_account_reset_record,
        )
        .optional()
        .map_err(StateError::from)
}

pub fn create_account_reset_record(
    connection: &Connection,
    input: &CreateAccountResetInput,
    now: i64,
) -> StateResult<AccountResetRecord> {
    let name = normalize_name(&input.name)?;
    let provider = normalize_provider(input.provider.as_deref())?;
    let account_email = normalize_optional_email(input.account_email.as_deref())?;
    let note = normalize_note(input.note.as_deref())?;
    let five_hour_reset_at = normalize_timestamp("fiveHourResetAt", input.five_hour_reset_at)?;
    let weekly_reset_at = normalize_timestamp("weeklyResetAt", input.weekly_reset_at)?;

    let id = Uuid::new_v4().to_string();
    connection.execute(
        "INSERT INTO account_reset_records (
           id, name, provider, account_email, note,
           five_hour_reset_at, five_hour_exhausted,
           weekly_reset_at, weekly_exhausted,
           agy_quota_json, last_synced_at,
           created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, NULL, ?10, ?10)",
        params![
            &id,
            &name,
            &provider,
            &account_email,
            &note,
            five_hour_reset_at,
            i64::from(input.five_hour_exhausted),
            weekly_reset_at,
            i64::from(input.weekly_exhausted),
            now,
        ],
    )?;

    Ok(AccountResetRecord {
        id,
        name,
        provider,
        account_email,
        note,
        five_hour_reset_at,
        five_hour_exhausted: input.five_hour_exhausted,
        weekly_reset_at,
        weekly_exhausted: input.weekly_exhausted,
        agy_quota: None,
        last_synced_at: None,
        created_at: now,
        updated_at: now,
    })
}

pub fn update_account_reset_record(
    connection: &Connection,
    id: &str,
    input: &UpdateAccountResetInput,
    now: i64,
) -> StateResult<Option<AccountResetRecord>> {
    let id = id.trim();
    if id.is_empty() {
        return Ok(None);
    }
    let tx = crate::write_transaction(connection)?;
    let Some(existing) = get_account_reset_record(&tx, id)? else {
        return Ok(None);
    };

    let name = match input.name.as_deref() {
        Some(raw) => normalize_name(raw)?,
        None => existing.name.clone(),
    };
    let provider = match input.provider.as_deref() {
        Some(raw) => normalize_provider(Some(raw))?,
        None => existing.provider.clone(),
    };
    let account_email = match input.account_email.as_deref() {
        Some(raw) => normalize_optional_email(Some(raw))?,
        None => existing.account_email.clone(),
    };
    let note = match input.note.as_deref() {
        Some(raw) => normalize_note(Some(raw))?,
        None => existing.note.clone(),
    };
    let five_hour_reset_at = match input.five_hour_reset_at {
        Some(next) => normalize_timestamp("fiveHourResetAt", next)?,
        None => existing.five_hour_reset_at,
    };
    let five_hour_exhausted = input
        .five_hour_exhausted
        .unwrap_or(existing.five_hour_exhausted);
    let weekly_reset_at = match input.weekly_reset_at {
        Some(next) => normalize_timestamp("weeklyResetAt", next)?,
        None => existing.weekly_reset_at,
    };
    let weekly_exhausted = input.weekly_exhausted.unwrap_or(existing.weekly_exhausted);

    let reset_fields_edited = input.five_hour_reset_at.is_some()
        || input.five_hour_exhausted.is_some()
        || input.weekly_reset_at.is_some()
        || input.weekly_exhausted.is_some();
    let prev_match_key = effective_agy_match_key(&existing.name, &existing.account_email);
    let next_match_key = effective_agy_match_key(&name, &account_email);
    let match_identity_changed = provider != "agy" || prev_match_key != next_match_key;
    let clear_synced_quota = reset_fields_edited || match_identity_changed;

    let (agy_quota_json, agy_quota, last_synced_at) = if clear_synced_quota {
        (None, None, None)
    } else {
        let encoded = existing
            .agy_quota
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        (encoded, existing.agy_quota.clone(), existing.last_synced_at)
    };

    let updated = tx.execute(
        "UPDATE account_reset_records
         SET name = ?1,
             provider = ?2,
             account_email = ?3,
             note = ?4,
             five_hour_reset_at = ?5,
             five_hour_exhausted = ?6,
             weekly_reset_at = ?7,
             weekly_exhausted = ?8,
             agy_quota_json = ?9,
             last_synced_at = ?10,
             updated_at = ?11
         WHERE id = ?12",
        params![
            &name,
            &provider,
            &account_email,
            &note,
            five_hour_reset_at,
            i64::from(five_hour_exhausted),
            weekly_reset_at,
            i64::from(weekly_exhausted),
            agy_quota_json.as_deref(),
            last_synced_at,
            now,
            id,
        ],
    )?;
    if updated == 0 {
        return Ok(None);
    }
    tx.commit()?;

    Ok(Some(AccountResetRecord {
        id: existing.id,
        name,
        provider,
        account_email,
        note,
        five_hour_reset_at,
        five_hour_exhausted,
        weekly_reset_at,
        weekly_exhausted,
        agy_quota,
        last_synced_at,
        created_at: existing.created_at,
        updated_at: now,
    }))
}

pub fn delete_account_reset_record(connection: &Connection, id: &str) -> StateResult<bool> {
    let id = id.trim();
    if id.is_empty() {
        return Ok(false);
    }
    let deleted = connection.execute(
        "DELETE FROM account_reset_records WHERE id = ?1",
        params![id],
    )?;
    Ok(deleted > 0)
}

/// Updates existing `provider = 'agy'` account reset records matching `email`
/// (either via explicit `account_email`, or via `name` when `account_email` is empty).
/// Unregistered emails are never auto-created, and user-authored `name` and `note` are preserved.
pub fn sync_matched_agy_account_reset_records(
    connection: &Connection,
    email: &str,
    update: &AgyQuotaSyncUpdate,
    now: i64,
) -> StateResult<usize> {
    let normalized_email = match normalize_optional_email(Some(email)) {
        Ok(value) if !value.is_empty() => value,
        _ => return Ok(0),
    };
    let (five_hour_reset_at, weekly_reset_at) = validate_agy_quota_sync_update(update)?;

    let updated = connection.execute(
        "UPDATE account_reset_records
         SET five_hour_reset_at = ?1,
             five_hour_exhausted = ?2,
             weekly_reset_at = ?3,
             weekly_exhausted = ?4,
             agy_quota_json = ?5,
             last_synced_at = ?6,
             updated_at = ?6
         WHERE lower(trim(provider)) = 'agy'
           AND (
             lower(trim(account_email)) = ?7
             OR (trim(account_email) = '' AND lower(trim(name)) = ?7)
           )",
        params![
            five_hour_reset_at,
            i64::from(update.five_hour_exhausted),
            weekly_reset_at,
            i64::from(update.weekly_exhausted),
            &update.agy_quota_json,
            now,
            &normalized_email,
        ],
    )?;
    Ok(updated)
}

/// Applies an `AgyQuotaSyncUpdate` transactionally to a single record by `id`,
/// verifying inside the write transaction that the record still belongs to
/// `provider = 'agy'` and matches `expected_email`.
pub fn apply_agy_quota_sync_to_record(
    connection: &Connection,
    id: &str,
    expected_email: &str,
    update: &AgyQuotaSyncUpdate,
    now: i64,
) -> StateResult<Option<AccountResetRecord>> {
    let id = id.trim();
    if id.is_empty() {
        return Ok(None);
    }
    let normalized_email = match normalize_optional_email(Some(expected_email)) {
        Ok(value) if !value.is_empty() => value,
        _ => return Ok(None),
    };
    let (five_hour_reset_at, weekly_reset_at) = validate_agy_quota_sync_update(update)?;

    let tx = crate::write_transaction(connection)?;
    let updated = tx.execute(
        "UPDATE account_reset_records
         SET five_hour_reset_at = ?1,
             five_hour_exhausted = ?2,
             weekly_reset_at = ?3,
             weekly_exhausted = ?4,
             agy_quota_json = ?5,
             last_synced_at = ?6,
             updated_at = ?6
         WHERE id = ?7
           AND lower(trim(provider)) = 'agy'
           AND (
             lower(trim(account_email)) = ?8
             OR (trim(account_email) = '' AND lower(trim(name)) = ?8)
           )",
        params![
            five_hour_reset_at,
            i64::from(update.five_hour_exhausted),
            weekly_reset_at,
            i64::from(update.weekly_exhausted),
            &update.agy_quota_json,
            now,
            id,
            &normalized_email,
        ],
    )?;
    if updated == 0 {
        return Ok(None);
    }
    let record = get_account_reset_record(&tx, id)?;
    tx.commit()?;
    Ok(record)
}

fn validate_agy_quota_sync_update(
    update: &AgyQuotaSyncUpdate,
) -> StateResult<(Option<i64>, Option<i64>)> {
    let five_hour_reset_at = normalize_timestamp("fiveHourResetAt", update.five_hour_reset_at)?;
    let weekly_reset_at = normalize_timestamp("weeklyResetAt", update.weekly_reset_at)?;
    if update.agy_quota_json.len() > MAX_AGY_QUOTA_JSON_BYTES {
        return Err(StateError::InvalidInput(
            "AGY quota snapshot exceeds maximum allowed size".to_string(),
        ));
    }
    serde_json::from_str::<Value>(&update.agy_quota_json).map_err(|error| {
        StateError::InvalidInput(format!("Invalid AGY quota snapshot JSON: {error}"))
    })?;
    Ok((five_hour_reset_at, weekly_reset_at))
}

fn effective_agy_match_key(name: &str, account_email: &str) -> String {
    let trimmed_email = account_email.trim();
    if !trimmed_email.is_empty() {
        trimmed_email.to_ascii_lowercase()
    } else {
        name.trim().to_ascii_lowercase()
    }
}

fn normalize_name(raw: &str) -> StateResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StateError::InvalidInput(
            "Account name is required".to_string(),
        ));
    }
    if trimmed.chars().count() > MAX_NAME_CHARS {
        return Err(StateError::InvalidInput(format!(
            "Account name exceeds {MAX_NAME_CHARS} characters"
        )));
    }
    Ok(trimmed.to_string())
}

fn normalize_provider(raw: Option<&str>) -> StateResult<String> {
    let trimmed = raw.unwrap_or("").trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Ok(DEFAULT_PROVIDER.to_string());
    }
    if trimmed.chars().count() > MAX_PROVIDER_CHARS {
        return Err(StateError::InvalidInput(format!(
            "Provider exceeds {MAX_PROVIDER_CHARS} characters"
        )));
    }
    if !trimmed
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(StateError::InvalidInput(
            "Provider may only contain letters, digits, '-' and '_'".to_string(),
        ));
    }
    Ok(trimmed)
}

fn normalize_optional_email(raw: Option<&str>) -> StateResult<String> {
    let trimmed = raw.unwrap_or("").trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.chars().count() > MAX_EMAIL_CHARS {
        return Err(StateError::InvalidInput(format!(
            "Account email exceeds {MAX_EMAIL_CHARS} characters"
        )));
    }
    if trimmed
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(StateError::InvalidInput(
            "Account email must not contain whitespace".to_string(),
        ));
    }
    let Some((local, domain)) = trimmed.split_once('@') else {
        return Err(StateError::InvalidInput(
            "Account email must be a valid email address".to_string(),
        ));
    };
    if local.is_empty()
        || domain.is_empty()
        || domain.contains('@')
        || !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
    {
        return Err(StateError::InvalidInput(
            "Account email must be a valid email address".to_string(),
        ));
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn normalize_note(raw: Option<&str>) -> StateResult<String> {
    let trimmed = raw.unwrap_or("").trim();
    if trimmed.chars().count() > MAX_NOTE_CHARS {
        return Err(StateError::InvalidInput(format!(
            "Note exceeds {MAX_NOTE_CHARS} characters"
        )));
    }
    Ok(trimmed.to_string())
}

fn normalize_timestamp(field: &str, value: Option<i64>) -> StateResult<Option<i64>> {
    if let Some(ts) = value
        && !(0..=MAX_JS_TIMESTAMP_MS).contains(&ts)
    {
        return Err(StateError::InvalidInput(format!(
            "{field} must be a valid Unix timestamp in milliseconds"
        )));
    }
    Ok(value)
}

fn map_account_reset_record(row: &Row<'_>) -> rusqlite::Result<AccountResetRecord> {
    let agy_quota_raw: Option<String> = row.get(9)?;
    let agy_quota = agy_quota_raw.and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    Ok(AccountResetRecord {
        id: row.get(0)?,
        name: row.get(1)?,
        provider: row.get(2)?,
        account_email: row.get(3)?,
        note: row.get(4)?,
        five_hour_reset_at: row.get(5)?,
        five_hour_exhausted: row.get::<_, i64>(6)? != 0,
        weekly_reset_at: row.get(7)?,
        weekly_exhausted: row.get::<_, i64>(8)? != 0,
        agy_quota,
        last_synced_at: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn open_test_conn() -> Connection {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        ensure_account_reset_tables(&conn).expect("schema");
        conn
    }

    #[test]
    fn crud_lifecycle_normalizes_and_validates_fields() {
        let conn = open_test_conn();
        let created = create_account_reset_record(
            &conn,
            &CreateAccountResetInput {
                name: "  Main AGY  ".to_string(),
                provider: Some(" AGY ".to_string()),
                account_email: Some("  Alice@Example.COM ".to_string()),
                note: Some("  Pro plan  ".to_string()),
                five_hour_reset_at: Some(1_767_000_000_000),
                five_hour_exhausted: true,
                weekly_reset_at: Some(1_767_500_000_000),
                weekly_exhausted: false,
            },
            1_766_990_000_000,
        )
        .expect("create");

        assert_eq!(created.name, "Main AGY");
        assert_eq!(created.provider, "agy");
        assert_eq!(created.account_email, "alice@example.com");
        assert_eq!(created.note, "Pro plan");
        assert_eq!(created.five_hour_reset_at, Some(1_767_000_000_000));
        assert!(created.five_hour_exhausted);
        assert_eq!(created.weekly_reset_at, Some(1_767_500_000_000));
        assert!(!created.weekly_exhausted);
        assert!(created.agy_quota.is_none());

        let listed = list_account_reset_records(&conn).expect("list");
        assert_eq!(listed, vec![created.clone()]);

        // Partial update keeps unspecified fields and clears nullable timestamps when Some(None).
        let updated = update_account_reset_record(
            &conn,
            &created.id,
            &UpdateAccountResetInput {
                note: Some("Updated note".to_string()),
                five_hour_reset_at: Some(None),
                five_hour_exhausted: Some(false),
                ..UpdateAccountResetInput::default()
            },
            1_766_995_000_000,
        )
        .expect("update")
        .expect("record exists");
        assert_eq!(updated.name, "Main AGY");
        assert_eq!(updated.note, "Updated note");
        assert_eq!(updated.five_hour_reset_at, None);
        assert!(!updated.five_hour_exhausted);
        assert_eq!(updated.weekly_reset_at, Some(1_767_500_000_000));

        assert!(delete_account_reset_record(&conn, &created.id).expect("delete"));
        assert!(!delete_account_reset_record(&conn, &created.id).expect("delete missing"));
        assert!(list_account_reset_records(&conn).expect("empty").is_empty());

        // Validation guards.
        assert!(
            create_account_reset_record(
                &conn,
                &CreateAccountResetInput {
                    name: "   ".to_string(),
                    ..CreateAccountResetInput::default()
                },
                100,
            )
            .is_err()
        );
        assert!(
            create_account_reset_record(
                &conn,
                &CreateAccountResetInput {
                    name: "Bad Email".to_string(),
                    account_email: Some("not-an-email".to_string()),
                    ..CreateAccountResetInput::default()
                },
                100,
            )
            .is_err()
        );
        assert!(
            create_account_reset_record(
                &conn,
                &CreateAccountResetInput {
                    name: "Bad Ts".to_string(),
                    five_hour_reset_at: Some(-1),
                    ..CreateAccountResetInput::default()
                },
                100,
            )
            .is_err()
        );
        assert!(
            create_account_reset_record(
                &conn,
                &CreateAccountResetInput {
                    name: "Overflow Ts".to_string(),
                    five_hour_reset_at: Some(MAX_JS_TIMESTAMP_MS + 1),
                    ..CreateAccountResetInput::default()
                },
                100,
            )
            .is_err()
        );
    }

    #[test]
    fn matched_agy_sync_updates_only_matching_agy_records_and_preserves_manual_metadata() {
        let conn = open_test_conn();
        // Record 1: explicit account_email with custom alias and note.
        let alias_rec = create_account_reset_record(
            &conn,
            &CreateAccountResetInput {
                name: "Primary".to_string(),
                provider: Some("agy".to_string()),
                account_email: Some("Alice@Example.com".to_string()),
                note: Some("Main account".to_string()),
                ..CreateAccountResetInput::default()
            },
            1_000,
        )
        .expect("alias record");

        // Record 2: email directly in `name` with blank `account_email`.
        let name_email_rec = create_account_reset_record(
            &conn,
            &CreateAccountResetInput {
                name: "bob@example.com".to_string(),
                provider: Some("agy".to_string()),
                account_email: None,
                note: Some("Backup".to_string()),
                ..CreateAccountResetInput::default()
            },
            1_000,
        )
        .expect("name-email record");

        // Record 3: Codex provider with the same email must NOT be touched by AGY sync.
        let codex_rec = create_account_reset_record(
            &conn,
            &CreateAccountResetInput {
                name: "Codex Alice".to_string(),
                provider: Some("codex".to_string()),
                account_email: Some("alice@example.com".to_string()),
                five_hour_reset_at: Some(9_000),
                five_hour_exhausted: true,
                ..CreateAccountResetInput::default()
            },
            1_000,
        )
        .expect("codex record");

        let quota_payload = json!({
            "queriedAt": 2_000,
            "groups": [{
                "name": "Gemini Models",
                "buckets": [
                    { "id": "g-5h", "name": "Five Hour", "window": "5h", "remainingFraction": 0.0, "remainingPercent": 0, "resetTime": "2026-12-29T18:00:00Z" },
                    { "id": "g-w", "name": "Weekly", "window": "weekly", "remainingFraction": 0.8, "remainingPercent": 80, "resetTime": "2027-01-03T10:00:00Z" }
                ]
            }]
        });

        let sync_update = AgyQuotaSyncUpdate {
            five_hour_reset_at: Some(50_000),
            five_hour_exhausted: true,
            weekly_reset_at: Some(500_000),
            weekly_exhausted: false,
            agy_quota_json: quota_payload.to_string(),
        };

        // Unmatched email never auto-creates a row.
        let unmatched = sync_matched_agy_account_reset_records(
            &conn,
            "unregistered@example.com",
            &sync_update,
            2_000,
        )
        .expect("unmatched sync");
        assert_eq!(unmatched, 0);
        assert_eq!(list_account_reset_records(&conn).expect("count").len(), 3);

        // Matching Alice updates alias_rec only, not codex_rec.
        let matched_alice =
            sync_matched_agy_account_reset_records(&conn, "ALICE@EXAMPLE.COM", &sync_update, 2_000)
                .expect("alice sync");
        assert_eq!(matched_alice, 1);

        let after_alice = get_account_reset_record(&conn, &alias_rec.id)
            .expect("get")
            .expect("exists");
        assert_eq!(after_alice.name, "Primary");
        assert_eq!(after_alice.note, "Main account");
        assert_eq!(after_alice.five_hour_reset_at, Some(50_000));
        assert!(after_alice.five_hour_exhausted);
        assert_eq!(after_alice.weekly_reset_at, Some(500_000));
        assert!(!after_alice.weekly_exhausted);
        assert_eq!(after_alice.agy_quota, Some(quota_payload.clone()));
        assert_eq!(after_alice.last_synced_at, Some(2_000));

        let codex_after = get_account_reset_record(&conn, &codex_rec.id)
            .expect("get codex")
            .expect("exists");
        assert_eq!(codex_after.five_hour_reset_at, Some(9_000));
        assert!(codex_after.agy_quota.is_none());

        // Matching Bob via blank account_email + name.
        let matched_bob =
            sync_matched_agy_account_reset_records(&conn, "bob@example.com", &sync_update, 2_500)
                .expect("bob sync");
        assert_eq!(matched_bob, 1);
        let after_bob = get_account_reset_record(&conn, &name_email_rec.id)
            .expect("get bob")
            .expect("exists");
        assert_eq!(after_bob.name, "bob@example.com");
        assert_eq!(after_bob.note, "Backup");
        assert_eq!(after_bob.last_synced_at, Some(2_500));

        // Editing only note preserves synced AGY quota detail.
        let note_only = update_account_reset_record(
            &conn,
            &alias_rec.id,
            &UpdateAccountResetInput {
                note: Some("Still synced".to_string()),
                ..UpdateAccountResetInput::default()
            },
            3_000,
        )
        .expect("note edit")
        .expect("exists");
        assert_eq!(note_only.agy_quota, Some(quota_payload));
        assert_eq!(note_only.last_synced_at, Some(2_000));

        // Editing reset fields manually clears stale synced AGY quota detail.
        let manual_override = update_account_reset_record(
            &conn,
            &alias_rec.id,
            &UpdateAccountResetInput {
                five_hour_exhausted: Some(false),
                five_hour_reset_at: Some(None),
                ..UpdateAccountResetInput::default()
            },
            3_500,
        )
        .expect("manual override")
        .expect("exists");
        assert!(manual_override.agy_quota.is_none());
        assert!(manual_override.last_synced_at.is_none());
        assert!(!manual_override.five_hour_exhausted);
        assert_eq!(manual_override.five_hour_reset_at, None);

        // Changing effective match identity on Bob clears stale synced AGY quota detail.
        let email_changed = update_account_reset_record(
            &conn,
            &name_email_rec.id,
            &UpdateAccountResetInput {
                account_email: Some("other@example.com".to_string()),
                ..UpdateAccountResetInput::default()
            },
            4_000,
        )
        .expect("email change")
        .expect("exists");
        assert!(email_changed.agy_quota.is_none());
        assert!(email_changed.last_synced_at.is_none());

        // Single-record sync updates only the targeted matching AGY record.
        let targeted = apply_agy_quota_sync_to_record(
            &conn,
            &alias_rec.id,
            "alice@example.com",
            &sync_update,
            4_500,
        )
        .expect("targeted sync")
        .expect("updated record");
        assert_eq!(targeted.id, alias_rec.id);
        assert_eq!(targeted.five_hour_reset_at, Some(50_000));
        assert_eq!(targeted.last_synced_at, Some(4_500));

        // Mismatched email or non-agy provider is rejected without mutating the row.
        assert!(
            apply_agy_quota_sync_to_record(
                &conn,
                &alias_rec.id,
                "wrong@example.com",
                &sync_update,
                4_600,
            )
            .expect("wrong email")
            .is_none()
        );
        assert!(
            apply_agy_quota_sync_to_record(
                &conn,
                &codex_rec.id,
                "alice@example.com",
                &sync_update,
                4_600,
            )
            .expect("codex target")
            .is_none()
        );
    }
}
