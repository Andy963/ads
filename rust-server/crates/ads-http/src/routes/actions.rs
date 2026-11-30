use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use super::require_session;
use crate::AppState;
use crate::error::ApiError;

pub(super) async fn retired_jobs(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    retired_with(
        &state,
        &headers,
        "The Actions review queue is retired; PR reviews now run inline as read-only Reviewer subagents inside the Acopilot conversation.",
    )
    .await
}

pub(super) async fn retired(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    retired_with(
        &state,
        &headers,
        "Asynchronous Actions job operations are retired; continue implementation and review in Acopilot.",
    )
    .await
}

pub(super) async fn retired_dispatch(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    retired_with(
        &state,
        &headers,
        "Asynchronous Actions dispatch is retired; implement in Acopilot.",
    )
    .await
}

pub(super) async fn retired_queue(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    retired_with(
        &state,
        &headers,
        "Asynchronous Actions queue execution is retired; continue in Acopilot.",
    )
    .await
}

async fn retired_with(
    state: &AppState,
    headers: &HeaderMap,
    message: &str,
) -> Result<Response, ApiError> {
    require_session(state, headers).await?;
    Ok((StatusCode::GONE, Json(json!({ "error": message }))).into_response())
}
