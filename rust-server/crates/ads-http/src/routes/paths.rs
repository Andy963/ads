use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use ads_state::derive_project_session_id;
use axum::Json;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};

use super::{PeerIp, require_session};
use crate::AppState;
use crate::error::ApiError;
use crate::paths::{PathValidationFailure, validate_workspace_path_detailed};

#[derive(Debug, Deserialize)]
pub(super) struct ValidatePathQuery {
    path: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SubdirsResponse {
    dirs: Vec<String>,
    allowed_dirs: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PathValidateResponse {
    ok: bool,
    allowed: bool,
    exists: bool,
    is_directory: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    resolved_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_root: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    project_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_dirs: Option<Vec<String>>,
}

pub(super) async fn subdirs(
    State(state): State<AppState>,
    PeerIp(peer_ip): PeerIp,
    headers: HeaderMap,
) -> Result<Json<SubdirsResponse>, ApiError> {
    let _session = require_session(&state, &headers, peer_ip).await?;
    let allowed_dirs = (*state.allowed_dirs).clone();
    let dirs = tokio::task::spawn_blocking(move || list_direct_subdirs(&allowed_dirs))
        .await
        .map_err(|error| {
            eprintln!("[ads-http] path subdirs worker failed: {error}");
            ApiError::internal()
        })?;

    Ok(Json(SubdirsResponse {
        dirs,
        allowed_dirs: format_allowed_dirs(&state.allowed_dirs),
    }))
}

pub(super) async fn validate(
    State(state): State<AppState>,
    PeerIp(peer_ip): PeerIp,
    headers: HeaderMap,
    Query(query): Query<ValidatePathQuery>,
) -> Result<Json<PathValidateResponse>, ApiError> {
    let _session = require_session(&state, &headers, peer_ip).await?;
    let candidate = query.path.unwrap_or_default();
    let allowed_dirs = (*state.allowed_dirs).clone();

    let result = tokio::task::spawn_blocking(move || {
        validate_workspace_path_detailed(&candidate, &allowed_dirs, true)
    })
    .await
    .map_err(|error| {
        eprintln!("[ads-http] path validation worker failed: {error}");
        ApiError::internal()
    })?;

    let response = match result {
        Ok(validated) => {
            let resolved_path = path_to_string(&validated.resolved_path);
            let workspace_root = path_to_string(&validated.workspace_root);
            let project_session_id = derive_project_session_id(&workspace_root);
            PathValidateResponse {
                ok: true,
                allowed: true,
                exists: true,
                is_directory: true,
                resolved_path: Some(resolved_path),
                workspace_root: Some(workspace_root),
                project_session_id: Some(project_session_id),
                error: None,
                allowed_dirs: None,
            }
        }
        Err(error) => match error.failure {
            PathValidationFailure::MissingPath => PathValidateResponse {
                ok: false,
                allowed: false,
                exists: false,
                is_directory: false,
                resolved_path: None,
                workspace_root: None,
                project_session_id: None,
                error: Some(error.failure.message()),
                allowed_dirs: None,
            },
            PathValidationFailure::NotAllowed => PathValidateResponse {
                ok: false,
                allowed: false,
                exists: false,
                is_directory: false,
                resolved_path: None,
                workspace_root: None,
                project_session_id: None,
                error: Some(error.failure.message()),
                allowed_dirs: Some(format_allowed_dirs(&state.allowed_dirs)),
            },
            PathValidationFailure::NotExists => PathValidateResponse {
                ok: false,
                allowed: true,
                exists: false,
                is_directory: false,
                resolved_path: Some(
                    error
                        .absolute_path
                        .as_deref()
                        .map(path_to_string)
                        .unwrap_or_default(),
                ),
                workspace_root: None,
                project_session_id: None,
                error: Some(error.failure.message()),
                allowed_dirs: None,
            },
            PathValidationFailure::NotDirectory => PathValidateResponse {
                ok: false,
                allowed: true,
                exists: true,
                is_directory: false,
                resolved_path: Some(
                    error
                        .resolved_path
                        .as_deref()
                        .or(error.absolute_path.as_deref())
                        .map(path_to_string)
                        .unwrap_or_default(),
                ),
                workspace_root: None,
                project_session_id: None,
                error: Some(error.failure.message()),
                allowed_dirs: None,
            },
        },
    };

    Ok(Json(response))
}

fn list_direct_subdirs(allowed_dirs: &[PathBuf]) -> Vec<String> {
    let mut dirs = BTreeSet::new();
    for allowed_dir in allowed_dirs {
        let Ok(entries) = fs::read_dir(allowed_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            // Use entry.file_type() instead of Path::is_dir() to match legacy Dirent.isDirectory()
            // semantics, which exclude symlinks from the directory listing.
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !name.starts_with('.') {
                dirs.insert(name);
            }
        }
    }
    dirs.into_iter().collect()
}

fn format_allowed_dirs(allowed_dirs: &[PathBuf]) -> Vec<String> {
    allowed_dirs
        .iter()
        .map(|path| path_to_string(path))
        .collect()
}

fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().to_string()
}
