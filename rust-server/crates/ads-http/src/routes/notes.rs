use ads_contract::projects::SuccessResponse;
use ads_contract::time::now_unix_millis;
use ads_state::{
    ProjectNote, create_project_note, delete_project_note, list_project_notes, update_project_note,
};
use axum::Json;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use serde::{Deserialize, Serialize};

use super::{PeerIp, read_json_payload, require_session, run_db};
use crate::AppState;
use crate::error::ApiError;

#[derive(Debug, Deserialize)]
pub(super) struct NotesProjectQuery {
    #[serde(rename = "projectId", alias = "project_id")]
    project_id: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct NotesListResponse {
    notes: Vec<ProjectNote>,
}

#[derive(Debug, Deserialize)]
struct CreateNoteRequest {
    #[serde(rename = "projectId", alias = "project_id")]
    project_id: Option<String>,
    content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UpdateNoteRequest {
    #[serde(rename = "projectId", alias = "project_id")]
    project_id: Option<String>,
    content: Option<String>,
}

fn require_project_id(raw: Option<String>) -> Result<String, ApiError> {
    raw.map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::bad_request("projectId is required"))
}

pub(super) async fn list(
    State(state): State<AppState>,
    PeerIp(peer_ip): PeerIp,
    headers: HeaderMap,
    Query(query): Query<NotesProjectQuery>,
) -> Result<Json<NotesListResponse>, ApiError> {
    let session = require_session(&state, &headers, peer_ip).await?;
    let user_id = session.user.id;
    let project_id = require_project_id(query.project_id)?;

    let notes = run_db(state.auth.db().clone(), move |connection| {
        list_project_notes(&connection, &user_id, &project_id)
    })
    .await?;

    Ok(Json(NotesListResponse { notes }))
}

pub(super) async fn create(
    State(state): State<AppState>,
    PeerIp(peer_ip): PeerIp,
    headers: HeaderMap,
    body: Request,
) -> Result<(StatusCode, Json<ProjectNote>), ApiError> {
    let session = require_session(&state, &headers, peer_ip).await?;
    let request = read_json_payload::<CreateNoteRequest>(body, &state).await?;
    let project_id = request.project_id.unwrap_or_default().trim().to_string();
    let content = request.content.unwrap_or_default();
    if project_id.is_empty() || content.trim().is_empty() {
        return Err(ApiError::bad_request(
            "projectId and non-empty content are required",
        ));
    }
    let user_id = session.user.id;
    let now = now_unix_millis();
    let note = run_db(state.auth.db().clone(), move |connection| {
        create_project_note(&connection, &user_id, &project_id, &content, now)
    })
    .await?;
    Ok((StatusCode::CREATED, Json(note)))
}

pub(super) async fn update(
    State(state): State<AppState>,
    PeerIp(peer_ip): PeerIp,
    headers: HeaderMap,
    Path(note_id): Path<String>,
    Query(query): Query<NotesProjectQuery>,
    body: Request,
) -> Result<Json<ProjectNote>, ApiError> {
    let session = require_session(&state, &headers, peer_ip).await?;
    let request = read_json_payload::<UpdateNoteRequest>(body, &state).await?;
    let query_project_id = query
        .project_id
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let body_project_id = request
        .project_id
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let project_id = match (query_project_id, body_project_id) {
        (Some(from_query), Some(from_body)) if from_query != from_body => {
            return Err(ApiError::bad_request("Conflicting projectId values"));
        }
        (Some(from_query), _) => from_query,
        (None, Some(from_body)) => from_body,
        (None, None) => return Err(ApiError::bad_request("projectId is required")),
    };
    let Some(content) = request.content else {
        return Err(ApiError::bad_request("Note content is required"));
    };
    if content.trim().is_empty() {
        return Err(ApiError::bad_request("Note content cannot be empty"));
    }
    let user_id = session.user.id;
    let now = now_unix_millis();
    let updated = run_db(state.auth.db().clone(), move |connection| {
        update_project_note(
            &connection,
            &user_id,
            &project_id,
            &note_id,
            content.as_str(),
            now,
        )
    })
    .await?;
    let Some(note) = updated else {
        return Err(ApiError::not_found("Note not found"));
    };
    Ok(Json(note))
}

pub(super) async fn delete(
    State(state): State<AppState>,
    PeerIp(peer_ip): PeerIp,
    headers: HeaderMap,
    Path(note_id): Path<String>,
    Query(query): Query<NotesProjectQuery>,
) -> Result<Json<SuccessResponse>, ApiError> {
    let session = require_session(&state, &headers, peer_ip).await?;
    let project_id = require_project_id(query.project_id)?;
    let user_id = session.user.id;
    let deleted = run_db(state.auth.db().clone(), move |connection| {
        delete_project_note(&connection, &user_id, &project_id, &note_id)
    })
    .await?;
    if !deleted {
        return Err(ApiError::not_found("Note not found"));
    }
    Ok(Json(SuccessResponse { success: true }))
}
