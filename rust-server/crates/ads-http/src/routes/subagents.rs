use ads_contract::ws::HistoryEntry;
use ads_state::{
    DEFAULT_PROJECT_ID, SubagentSessionRecord, SyncEventStore, WEB_SUBAGENT_NAMESPACE,
    derive_project_session_id, get_subagent_session, list_subagent_sessions_for_parent,
    logical_history_key,
};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use rusqlite::TransactionBehavior;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{PeerIp, require_session, run_db};
use crate::AppState;
use crate::error::ApiError;
use crate::ws::{frame_sync_event_for_namespace, subagent_history_store};

fn resolve_subagent_session_id(state: &AppState, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed == DEFAULT_PROJECT_ID {
        derive_project_session_id(&state.default_workspace_root.to_string_lossy())
    } else {
        trimmed.to_string()
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct SubagentListQuery {
    #[serde(rename = "sessionId", alias = "session_id")]
    session_id: Option<String>,
    #[serde(rename = "parentChatSessionId", alias = "parent_chat_session_id")]
    parent_chat_session_id: Option<String>,
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(super) struct SubagentDetailQuery {
    #[serde(rename = "sessionId", alias = "session_id")]
    session_id: Option<String>,
    #[serde(rename = "afterSeq", alias = "after_seq")]
    after_seq: Option<i64>,
    limit: Option<i64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SubagentListResponse {
    sessions: Vec<SubagentSessionRecord>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SubagentDetailResponse {
    session: SubagentSessionRecord,
    in_flight: bool,
    latest_seq: i64,
    history: Vec<HistoryEntry>,
    events: Vec<Value>,
    has_more: bool,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    delta_snapshot: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    command_snapshot: Option<Value>,
}

pub(super) async fn list(
    State(state): State<AppState>,
    PeerIp(peer_ip): PeerIp,
    headers: HeaderMap,
    Query(query): Query<SubagentListQuery>,
) -> Result<Json<SubagentListResponse>, ApiError> {
    let session = require_session(&state, &headers, peer_ip).await?;
    let raw_session_id = query
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::bad_request("sessionId is required"))?;
    let session_id = resolve_subagent_session_id(&state, raw_session_id);
    let user_id = session.user.id;
    let parent_logical_key = query
        .parent_chat_session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|chat_id| logical_history_key(&user_id, &session_id, chat_id));
    let limit = query.limit.unwrap_or(50);

    let sessions = run_db(state.auth.db().clone(), move |connection| {
        list_subagent_sessions_for_parent(
            &connection,
            &user_id,
            &session_id,
            parent_logical_key.as_deref(),
            limit,
        )
    })
    .await?;

    Ok(Json(SubagentListResponse { sessions }))
}

pub(super) async fn detail(
    State(state): State<AppState>,
    PeerIp(peer_ip): PeerIp,
    headers: HeaderMap,
    Path(child_session_id): Path<String>,
    Query(query): Query<SubagentDetailQuery>,
) -> Result<Json<SubagentDetailResponse>, ApiError> {
    let session = require_session(&state, &headers, peer_ip).await?;
    let child_session_id = child_session_id.trim().to_string();
    if child_session_id.is_empty() {
        return Err(ApiError::bad_request("childSessionId is required"));
    }
    let raw_session_id = query
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::bad_request("sessionId is required"))?;
    let session_id = resolve_subagent_session_id(&state, raw_session_id);
    let user_id = session.user.id;
    let after_seq = query.after_seq.map(|value| value.max(0));
    let limit = query.limit.map(|value| value.clamp(1, 1000)).or(Some(1000));
    let db = state.auth.db().clone();
    let ws = state.ws.clone();
    let state_dir = state.workspace_state_dir.clone();

    let initial_record = {
        let user_id = user_id.clone();
        let session_id = session_id.clone();
        let child_session_id = child_session_id.clone();
        run_db(db.clone(), move |connection| {
            get_subagent_session(&connection, &user_id, &session_id, &child_session_id)
        })
        .await?
    };

    let Some(initial_record) = initial_record else {
        return Err(ApiError::not_found("Subagent session not found"));
    };

    // Resolve project workspace root so AGY fallback discovery stays strictly workspace-scoped.
    let workspace_root = if raw_session_id == DEFAULT_PROJECT_ID {
        Some(state.default_workspace_root.as_ref().clone())
    } else {
        let db_proj = db.clone();
        let uid = user_id.clone();
        let sid = session_id.clone();
        tokio::task::spawn_blocking(move || {
            let conn = db_proj.connect().ok()?;
            ads_state::get_web_project(&conn, &uid, &sid)
                .ok()
                .flatten()
                .map(|p| std::path::PathBuf::from(p.workspace_root))
        })
        .await
        .ok()
        .flatten()
    };

    // Idempotent on-demand backfill for AGY subagent transcripts so history & terminal
    // metadata survive restarts seamlessly without fabricating synthetic events.
    let explicit_agy_dirs = state
        .runtime_registry
        .as_ref()
        .map(|registry| registry.agy_data_dirs())
        .unwrap_or_default();
    let _ = crate::subagent_sync::backfill_subagent_from_disk(
        &db,
        &ws,
        state_dir.as_ref(),
        workspace_root.as_deref(),
        &explicit_agy_dirs,
        &initial_record,
    )
    .await;

    let loaded = run_db(db.clone(), move |mut connection| {
        let tx = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let Some(record) =
            get_subagent_session(&tx, &user_id, &session_id, &child_session_id)?
        else {
            tx.commit()?;
            return Ok(None);
        };
        let history_store = subagent_history_store();
        let history = history_store.get(&tx, &record.child_history_key)?;
        let sync_store = SyncEventStore::default();
        let read_result = sync_store.read_after(
            &tx,
            WEB_SUBAGENT_NAMESPACE,
            &record.child_history_key,
            after_seq,
            limit,
        )?;
        let events = read_result
            .events
            .iter()
            .map(|event| frame_sync_event_for_namespace(WEB_SUBAGENT_NAMESPACE, event))
            .collect::<Vec<_>>();
        tx.commit()?;

        let in_flight = ws.is_subagent_active(&record.child_history_key);
        let delta_snapshot = if in_flight {
            ws.delta_snapshot_for(&db, WEB_SUBAGENT_NAMESPACE, &record.child_history_key)
        } else {
            None
        };
        Ok(Some((
            record,
            in_flight,
            read_result.latest_seq,
            history,
            events,
            read_result.has_more,
            read_result.truncated,
            delta_snapshot,
        )))
    })
    .await?;

    let Some((record, in_flight, latest_seq, history, events, has_more, truncated, delta_snapshot)) =
        loaded
    else {
        return Err(ApiError::not_found("Subagent session not found"));
    };

    Ok(Json(SubagentDetailResponse {
        session: record,
        in_flight,
        latest_seq,
        history,
        events,
        has_more,
        truncated,
        delta_snapshot,
        command_snapshot: None,
    }))
}
