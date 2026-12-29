use ads_contract::projects::SuccessResponse;
use ads_contract::time::now_unix_millis;
use ads_state::{
    AccountResetRecord, CreateAccountResetInput, UpdateAccountResetInput,
    apply_agy_quota_sync_to_record, create_account_reset_record, delete_account_reset_record,
    list_account_reset_records, update_account_reset_record,
};
use axum::Json;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode};
use serde::{Deserialize, Deserializer, Serialize};

use super::{PeerIp, read_json_payload, require_session, run_db};
use crate::AppState;
use crate::error::ApiError;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct AccountResetListResponse {
    records: Vec<AccountResetRecord>,
}

#[derive(Debug, Deserialize)]
struct CreateAccountResetRequest {
    name: Option<String>,
    provider: Option<String>,
    #[serde(rename = "accountEmail", alias = "account_email")]
    account_email: Option<String>,
    note: Option<String>,
    #[serde(rename = "fiveHourResetAt", alias = "five_hour_reset_at")]
    five_hour_reset_at: Option<i64>,
    #[serde(default, rename = "fiveHourExhausted", alias = "five_hour_exhausted")]
    five_hour_exhausted: bool,
    #[serde(rename = "weeklyResetAt", alias = "weekly_reset_at")]
    weekly_reset_at: Option<i64>,
    #[serde(default, rename = "weeklyExhausted", alias = "weekly_exhausted")]
    weekly_exhausted: bool,
    #[serde(default, rename = "syncFromActiveAgy", alias = "sync_from_active_agy")]
    sync_from_active_agy: bool,
}

#[derive(Debug, Default, Deserialize)]
struct UpdateAccountResetRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default, rename = "accountEmail", alias = "account_email")]
    account_email: Option<String>,
    #[serde(default)]
    note: Option<String>,
    #[serde(
        default,
        rename = "fiveHourResetAt",
        alias = "five_hour_reset_at",
        deserialize_with = "deserialize_nullable_i64"
    )]
    five_hour_reset_at: Option<Option<i64>>,
    #[serde(default, rename = "fiveHourExhausted", alias = "five_hour_exhausted")]
    five_hour_exhausted: Option<bool>,
    #[serde(
        default,
        rename = "weeklyResetAt",
        alias = "weekly_reset_at",
        deserialize_with = "deserialize_nullable_i64"
    )]
    weekly_reset_at: Option<Option<i64>>,
    #[serde(default, rename = "weeklyExhausted", alias = "weekly_exhausted")]
    weekly_exhausted: Option<bool>,
    #[serde(default, rename = "syncFromActiveAgy", alias = "sync_from_active_agy")]
    sync_from_active_agy: bool,
}

fn deserialize_nullable_i64<'de, D>(deserializer: D) -> Result<Option<Option<i64>>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<i64>::deserialize(deserializer).map(Some)
}

pub(super) async fn list(
    State(state): State<AppState>,
    PeerIp(peer_ip): PeerIp,
    headers: HeaderMap,
) -> Result<Json<AccountResetListResponse>, ApiError> {
    let _session = require_session(&state, &headers, peer_ip).await?;
    let records = run_db(state.auth.db().clone(), |connection| {
        list_account_reset_records(&connection)
    })
    .await?;
    Ok(Json(AccountResetListResponse { records }))
}

fn record_matches_agy_email(record: &AccountResetRecord, email: &str) -> bool {
    if !record.provider.eq_ignore_ascii_case("agy") {
        return false;
    }
    let target = email.trim();
    if target.is_empty() {
        return false;
    }
    let key = if !record.account_email.trim().is_empty() {
        record.account_email.trim()
    } else {
        record.name.trim()
    };
    key.eq_ignore_ascii_case(target)
}

async fn hydrate_record_from_active_agy(
    state: &AppState,
    record: AccountResetRecord,
    now: i64,
) -> AccountResetRecord {
    if !record.provider.eq_ignore_ascii_case("agy") {
        return record;
    }
    let Some(registry) = state.runtime_registry.as_ref() else {
        return record;
    };
    let Some((confirmed_email, sync_update)) = registry.current_verified_agy_quota_sync(now).await
    else {
        return record;
    };
    if !record_matches_agy_email(&record, &confirmed_email) {
        return record;
    }
    let record_id = record.id.clone();
    match run_db(state.auth.db().clone(), move |connection| {
        apply_agy_quota_sync_to_record(&connection, &record_id, &confirmed_email, &sync_update, now)
    })
    .await
    {
        Ok(Some(hydrated)) => hydrated,
        Ok(None) => record,
        Err(error) => {
            eprintln!(
                "[ads-http] failed to hydrate account reset record from active AGY cache: {}",
                error.message()
            );
            record
        }
    }
}

pub(super) async fn create(
    State(state): State<AppState>,
    PeerIp(peer_ip): PeerIp,
    headers: HeaderMap,
    body: Request,
) -> Result<(StatusCode, Json<AccountResetRecord>), ApiError> {
    let _session = require_session(&state, &headers, peer_ip).await?;
    let request = read_json_payload::<CreateAccountResetRequest>(body, &state).await?;
    let name = request.name.unwrap_or_default();
    let has_manual_windows = request.five_hour_reset_at.is_some()
        || request.five_hour_exhausted
        || request.weekly_reset_at.is_some()
        || request.weekly_exhausted;
    let should_hydrate_active_agy = request.sync_from_active_agy || !has_manual_windows;
    let input = CreateAccountResetInput {
        name,
        provider: request.provider,
        account_email: request.account_email,
        note: request.note,
        five_hour_reset_at: request.five_hour_reset_at,
        five_hour_exhausted: request.five_hour_exhausted,
        weekly_reset_at: request.weekly_reset_at,
        weekly_exhausted: request.weekly_exhausted,
    };
    let now = now_unix_millis();
    let record = run_db(state.auth.db().clone(), move |connection| {
        create_account_reset_record(&connection, &input, now)
    })
    .await?;
    let record = if should_hydrate_active_agy {
        hydrate_record_from_active_agy(&state, record, now).await
    } else {
        record
    };
    Ok((StatusCode::CREATED, Json(record)))
}

pub(super) async fn update(
    State(state): State<AppState>,
    PeerIp(peer_ip): PeerIp,
    headers: HeaderMap,
    Path(record_id): Path<String>,
    body: Request,
) -> Result<Json<AccountResetRecord>, ApiError> {
    let _session = require_session(&state, &headers, peer_ip).await?;
    let request = read_json_payload::<UpdateAccountResetRequest>(body, &state).await?;
    let sync_from_active_agy = request.sync_from_active_agy;
    let input = UpdateAccountResetInput {
        name: request.name,
        provider: request.provider,
        account_email: request.account_email,
        note: request.note,
        five_hour_reset_at: request.five_hour_reset_at,
        five_hour_exhausted: request.five_hour_exhausted,
        weekly_reset_at: request.weekly_reset_at,
        weekly_exhausted: request.weekly_exhausted,
    };
    let now = now_unix_millis();
    let updated = run_db(state.auth.db().clone(), move |connection| {
        update_account_reset_record(&connection, &record_id, &input, now)
    })
    .await?;
    let Some(record) = updated else {
        return Err(ApiError::not_found("Account reset record not found"));
    };
    let record = if sync_from_active_agy {
        hydrate_record_from_active_agy(&state, record, now).await
    } else {
        record
    };
    Ok(Json(record))
}

pub(super) async fn delete(
    State(state): State<AppState>,
    PeerIp(peer_ip): PeerIp,
    headers: HeaderMap,
    Path(record_id): Path<String>,
) -> Result<Json<SuccessResponse>, ApiError> {
    let _session = require_session(&state, &headers, peer_ip).await?;
    let deleted = run_db(state.auth.db().clone(), move |connection| {
        delete_account_reset_record(&connection, &record_id)
    })
    .await?;
    if !deleted {
        return Err(ApiError::not_found("Account reset record not found"));
    }
    Ok(Json(SuccessResponse { success: true }))
}
