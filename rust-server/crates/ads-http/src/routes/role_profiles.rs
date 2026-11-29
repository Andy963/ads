use ads_contract::role_profiles::{RoleProfile, UpdateRoleProfileRequest};
use ads_contract::time::now_unix_millis;
use ads_state::{
    REASONING_EFFORTS, ROLE_ACOPILOT, ROLE_REVIEWER, SaveRoleProfile, StateError,
    get_role_profile_by_id, initialize_model_services, list_role_profiles,
    resolve_conversation_model, save_role_profile_with_agent,
};
use axum::Json;
use axum::extract::{Path, Request, State};
use axum::http::HeaderMap;

use super::{JsonDecodeError, read_json, require_session};
use crate::AppState;
use crate::error::ApiError;
use crate::runtimes::{AGY_DEFAULT_AGENT_ID, CODEX_AGENT_ID, NATIVE_AGENT_ID};

pub(super) async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<RoleProfile>>, ApiError> {
    let _session = require_session(&state, &headers).await?;
    let db = state.auth.db().clone();
    let registry = state.runtime_registry.clone();
    let profiles = tokio::task::spawn_blocking(move || {
        let connection = db.connect()?;
        let mut profiles = list_role_profiles(&connection, None)?;
        if let Some(registry) = registry.as_deref() {
            for profile in &mut profiles {
                if matches!(profile.role.as_str(), ROLE_REVIEWER | ROLE_ACOPILOT)
                    && profile.agent_id.is_none()
                {
                    let (effective_agent, _, _) =
                        registry.resolve_effective_role_state(&connection, &profile.role);
                    profile.agent_id = Some(effective_agent);
                }
            }
        }
        Ok::<Vec<RoleProfile>, StateError>(profiles)
    })
    .await
    .map_err(|error| {
        eprintln!("[ads-http] role profile worker failed: {error}");
        ApiError::internal()
    })?
    .map_err(map_state_error)?;
    Ok(Json(profiles))
}

fn resolve_discovered_acp_model(
    connection: &rusqlite::Connection,
    registry: &crate::runtimes::RuntimeRegistry,
    trimmed: &str,
) -> Result<Option<String>, ads_state::StateError> {
    let existing = ads_state::list_service_models(connection, ads_state::CONVERSATION_SERVICE)?;
    let existing_ids = crate::runtimes::collect_model_collision_ids(&existing);
    let discovered = registry.discovered_acp_models(&existing_ids);
    if let Some(exact) = discovered.iter().find(|model| model.id == trimmed) {
        return Ok(Some(exact.id.clone()));
    }
    let mut by_model_id = discovered.iter().filter(|model| {
        if model.model_id == trimmed && !existing_ids.contains(trimmed) {
            return true;
        }
        let runtime = model
            .config_json
            .as_ref()
            .and_then(|cfg| cfg.get("runtime"))
            .and_then(serde_json::Value::as_str);
        runtime.is_some_and(|rt| trimmed == format!("{rt}:{}", model.model_id))
    });
    if let Some(first) = by_model_id.next()
        && by_model_id.next().is_none()
    {
        return Ok(Some(first.id.clone()));
    }
    Ok(None)
}

fn resolve_role_profile_model(
    connection: &rusqlite::Connection,
    registry: Option<&crate::runtimes::RuntimeRegistry>,
    reference: &str,
) -> Result<String, ads_state::StateError> {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        return resolve_conversation_model(connection, trimmed).map(|model| model.id);
    }

    // Explicit ACP runtime prefixes (`codex:<model>`, `agy:<model>`) must resolve
    // against discovered ACP models before DB `model_id` fallback so a Native DB row
    // can never shadow an explicitly selected ACP model.
    if (trimmed.starts_with("codex:") || trimmed.starts_with("agy:"))
        && let Some(registry) = registry
        && let Some(acp_id) = resolve_discovered_acp_model(connection, registry, trimmed)?
    {
        return Ok(acp_id);
    }

    match resolve_conversation_model(connection, trimmed) {
        Ok(model) => Ok(model.id),
        Err(db_err) => {
            let Some(registry) = registry else {
                return Err(db_err);
            };
            if let Some(acp_id) = resolve_discovered_acp_model(connection, registry, trimmed)? {
                return Ok(acp_id);
            }
            Err(db_err)
        }
    }
}

fn validate_agent_id_without_registry(agent_id: &str) -> Result<(), StateError> {
    let trimmed = agent_id.trim();
    if trimmed == NATIVE_AGENT_ID
        || trimmed == CODEX_AGENT_ID
        || trimmed == AGY_DEFAULT_AGENT_ID
        || trimmed
            .strip_prefix("agy:")
            .is_some_and(|suffix| !suffix.trim().is_empty())
    {
        Ok(())
    } else {
        Err(StateError::InvalidInput(format!(
            "Unknown runtime agent '{trimmed}'."
        )))
    }
}

pub(super) async fn update(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(profile_id): Path<String>,
    body: Request,
) -> Result<Json<RoleProfile>, ApiError> {
    let _session = require_session(&state, &headers).await?;
    let profile_id = profile_id.trim().to_string();
    let request = read_json::<UpdateRoleProfileRequest>(body, &state)
        .await
        .map_err(|error| match error {
            JsonDecodeError::InvalidPayload => ApiError::bad_request("Invalid payload"),
            JsonDecodeError::TooLarge | JsonDecodeError::InvalidJson => {
                ApiError::bad_request("Invalid JSON body")
            }
        })?;
    let patch = validate_patch(request)?;
    let broadcast_reviewer_config =
        patch.agent_id.is_some() || patch.model_id.is_some() || patch.reasoning_effort.is_some();

    let db = state.auth.db().clone();
    let registry = state.runtime_registry.clone();
    if (patch.model_id.is_some() || patch.agent_id.is_some())
        && let Some(registry) = registry.as_ref()
    {
        registry.ensure_probed().await;
    }
    let result = tokio::task::spawn_blocking(move || {
        let mut connection = db.connect().map_err(ProfileRouteError::State)?;
        initialize_model_services(&connection).map_err(ProfileRouteError::State)?;
        let Some(existing) =
            get_role_profile_by_id(&connection, &profile_id).map_err(ProfileRouteError::State)?
        else {
            return Err(ProfileRouteError::NotFound);
        };

        if let Some(target_agent) = patch.agent_id.as_deref() {
            match registry.as_deref() {
                Some(registry) => registry
                    .is_agent_ready(target_agent)
                    .map_err(|message| ProfileRouteError::State(StateError::InvalidInput(message)))?,
                None => validate_agent_id_without_registry(target_agent)
                    .map_err(ProfileRouteError::State)?,
            }
        }

        let (model_id, next_agent_id) = match (patch.agent_id.as_deref(), patch.model_id.as_deref())
        {
            (Some(target_agent), Some(reference)) => {
                let resolved = match registry.as_deref() {
                    Some(registry) => registry
                        .resolve_catalog_model_for_agent(&connection, target_agent, reference)
                        .map_err(ProfileRouteError::State)?
                        .map(|(id, _)| id)
                        .ok_or_else(|| {
                            ProfileRouteError::State(StateError::InvalidInput(format!(
                                "Model '{reference}' is not compatible with runtime '{target_agent}'."
                            )))
                        })?,
                    None => resolve_role_profile_model(&connection, None, reference)
                        .map_err(ProfileRouteError::State)?,
                };
                (resolved, Some(Some(target_agent.to_string())))
            }
            (Some(target_agent), None) => {
                let resolved = match registry.as_deref() {
                    Some(registry) => {
                        if let Some((id, _)) = registry
                            .resolve_catalog_model_for_agent(
                                &connection,
                                target_agent,
                                &existing.model_id,
                            )
                            .map_err(ProfileRouteError::State)?
                        {
                            id
                        } else if let Some((id, _)) = registry
                            .default_catalog_model_for_agent(&connection, target_agent)
                            .map_err(ProfileRouteError::State)?
                        {
                            id
                        } else {
                            existing.model_id.clone()
                        }
                    }
                    None => existing.model_id.clone(),
                };
                (resolved, Some(Some(target_agent.to_string())))
            }
            (None, Some(reference)) => {
                let resolved =
                    resolve_role_profile_model(&connection, registry.as_deref(), reference)
                        .map_err(ProfileRouteError::State)?;
                let inferred_agent =
                    if matches!(existing.role.as_str(), ROLE_REVIEWER | ROLE_ACOPILOT) {
                        registry.as_deref().and_then(|reg| {
                            reg.infer_role_agent_for_model(&resolved, existing.agent_id.as_deref())
                                .ok()
                                .map(Some)
                        })
                    } else {
                        None
                    };
                (resolved, inferred_agent)
            }
            (None, None) => (existing.model_id.clone(), None),
        };

        let next_agent_ref = next_agent_id
            .as_ref()
            .map(|inner| inner.as_deref());
        let mut saved = save_role_profile_with_agent(
            &mut connection,
            SaveRoleProfile {
                id: &existing.id,
                role: &existing.role,
                name: patch.name.as_deref().unwrap_or(&existing.name),
                model_id: &model_id,
                reasoning_effort: patch
                    .reasoning_effort
                    .as_deref()
                    .unwrap_or(&existing.reasoning_effort),
                system_prompt: patch
                    .system_prompt
                    .as_deref()
                    .unwrap_or(&existing.system_prompt),
                is_enabled: patch.is_enabled.unwrap_or(existing.is_enabled != 0),
                is_default: patch.is_default.unwrap_or(existing.is_default != 0),
            },
            next_agent_ref,
            now_unix_millis(),
        )
        .map_err(ProfileRouteError::State)?;

        let effective_role_state = if matches!(saved.role.as_str(), ROLE_REVIEWER | ROLE_ACOPILOT)
            && (saved.agent_id.is_none()
                || (saved.role == ROLE_REVIEWER && broadcast_reviewer_config))
        {
            Some(match registry.as_deref() {
                Some(registry) => registry.resolve_effective_role_state(&connection, &saved.role),
                None => (
                    saved.agent_id.clone().unwrap_or_default(),
                    (!saved.model_id.trim().is_empty()).then(|| saved.model_id.clone()),
                    (!saved.reasoning_effort.trim().is_empty())
                        .then(|| saved.reasoning_effort.clone()),
                ),
            })
        } else {
            None
        };
        if matches!(saved.role.as_str(), ROLE_REVIEWER | ROLE_ACOPILOT)
            && saved.agent_id.is_none()
            && let Some((ref effective_agent, _, _)) = effective_role_state
            && !effective_agent.trim().is_empty()
        {
            saved.agent_id = Some(effective_agent.clone());
        }
        let reviewer_sync = if saved.role == ROLE_REVIEWER && broadcast_reviewer_config {
            effective_role_state
        } else {
            None
        };

        Ok((saved, reviewer_sync))
    })
    .await
    .map_err(|error| {
        eprintln!("[ads-http] role profile worker failed: {error}");
        ApiError::internal()
    })?;

    let (saved, reviewer_sync) = result.map_err(ProfileRouteError::into_api_error)?;
    if let Some((active_agent_id, effective_model, effective_effort)) = reviewer_sync
        && (effective_model.is_some() || effective_effort.is_some())
    {
        let frame = crate::ws::build_actions_reviewer_sync_frame(
            &state,
            &active_agent_id,
            effective_model.as_deref(),
            effective_effort.as_deref(),
        );
        state
            .ws
            .broadcast_actions_reviewer_config(&active_agent_id, &frame, None);
    }

    Ok(Json(saved))
}

struct RoleProfilePatch {
    name: Option<String>,
    model_id: Option<String>,
    agent_id: Option<String>,
    reasoning_effort: Option<String>,
    system_prompt: Option<String>,
    is_enabled: Option<bool>,
    is_default: Option<bool>,
}

fn validate_patch(request: UpdateRoleProfileRequest) -> Result<RoleProfilePatch, ApiError> {
    let invalid = || ApiError::bad_request("Invalid payload");
    if request.name.as_ref().is_some_and(Option::is_none)
        || request.model_id.as_ref().is_some_and(Option::is_none)
        || request.agent_id.as_ref().is_some_and(Option::is_none)
        || request
            .reasoning_effort
            .as_ref()
            .is_some_and(Option::is_none)
        || request.system_prompt.as_ref().is_some_and(Option::is_none)
        || request.is_enabled.as_ref().is_some_and(Option::is_none)
        || request.is_default.as_ref().is_some_and(Option::is_none)
    {
        return Err(invalid());
    }

    let agent_id = match request.agent_id.flatten() {
        Some(value) => {
            let trimmed = value.trim().to_string();
            if trimmed.is_empty() {
                return Err(invalid());
            }
            Some(trimmed)
        }
        None => None,
    };

    let reasoning_effort = request
        .reasoning_effort
        .flatten()
        .map(|value| value.trim().to_ascii_lowercase());
    if reasoning_effort
        .as_deref()
        .is_some_and(|value| !REASONING_EFFORTS.contains(&value))
    {
        return Err(invalid());
    }

    let system_prompt = match request.system_prompt.flatten() {
        Some(value) => {
            let value = value.trim().to_string();
            if value.is_empty() || value.encode_utf16().count() > 100_000 {
                return Err(invalid());
            }
            Some(value)
        }
        None => None,
    };

    Ok(RoleProfilePatch {
        name: request.name.flatten(),
        model_id: request.model_id.flatten(),
        agent_id,
        reasoning_effort,
        system_prompt,
        is_enabled: request.is_enabled.flatten(),
        is_default: request.is_default.flatten(),
    })
}

enum ProfileRouteError {
    NotFound,
    State(StateError),
}

impl ProfileRouteError {
    fn into_api_error(self) -> ApiError {
        match self {
            Self::NotFound => ApiError::not_found("Role profile not found"),
            Self::State(error) => map_state_error(error),
        }
    }
}

fn map_state_error(error: StateError) -> ApiError {
    match error {
        StateError::InvalidInput(message) => ApiError::bad_request(message),
        other => {
            eprintln!("[ads-http] role profile state operation failed: {other}");
            ApiError::internal()
        }
    }
}
