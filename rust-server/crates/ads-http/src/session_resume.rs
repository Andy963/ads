use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use ads_acp::{
    BackfillChatMessage, SessionContextUsage, build_acp_session_storage_key, compact_snippet,
    find_codex_rollout_path, is_agy_runtime_id, is_safe_agy_conversation_id, is_safe_session_id,
    list_agy_resumable_conversations, list_codex_resumable_sessions, load_acp_session_id,
    query_agy_conversation_summary, read_agy_backfill_with_usage, read_codex_backfill_with_usage,
    truncate_text_chars,
};
use ads_contract::native_transcript::{NativeTranscriptTurnRecord, NativeTranscriptTurnStatus};
use ads_contract::ws::HistoryEntry;
use ads_state::{
    NativeTranscriptStore, SessionContextUsageSnapshot, StateDb, UpsertNativeSessionInput,
    WEB_ACOPILOT_NAMESPACE, derive_native_transcript_id, get_lane_generation, get_native_session,
    list_native_sessions, list_session_context_usage_for_runtime, list_web_projects,
    load_native_transcript_override, load_session_context_usage, logical_history_key,
    normalize_session_snippet, strip_recalled_memory_prefix, upsert_native_session,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::runtimes::{CODEX_AGENT_ID, NATIVE_AGENT_ID, RuntimeRegistry};
use crate::ws::derive_web_user_id_for_parts;

const SESSION_PAGE_SIZE: usize = 30;
const MAX_AGY_SUMMARY_SCAN: usize = 400;
const MAX_CODEX_ROLLOUT_SCAN: usize = 400;
const MAX_NATIVE_SESSION_SCAN: usize = 400;
const MAX_LEGACY_NATIVE_GENERATIONS_SCAN: i64 = 200;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionListQuery {
    #[serde(default)]
    pub search: Option<String>,
    #[serde(default)]
    pub include_all_cwds: bool,
    #[serde(default)]
    pub include_noise: bool,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumableSessionDto {
    pub agent_id: String,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_turns: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub single_turn: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
    pub updated_at: i64,
    pub source: &'static str,
    pub is_current: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_usage: Option<SessionContextUsage>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumableSessionsHiddenDto {
    pub single_turn: usize,
    pub duplicates: usize,
    pub forks: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionListResponse {
    pub items: Vec<ResumableSessionDto>,
    pub next_cursor: Option<String>,
    pub appended: bool,
    pub hidden: ResumableSessionsHiddenDto,
    pub degraded: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LaneSessionContext {
    pub auth_user_id: String,
    pub project_id: String,
    pub chat_session_id: String,
    pub namespace: String,
    pub history_key: String,
    pub generation: i64,
    pub workspace_root: PathBuf,
    pub active_agent_id: String,
}

#[derive(Debug, Clone)]
pub struct PreparedSessionResume {
    pub target_session_id: String,
    pub target_title: String,
    pub agent_id: String,
    pub backfill_entries: Vec<HistoryEntry>,
    pub context_usage: Option<SessionContextUsage>,
    pub old_acp_storage_key: Option<String>,
    pub acp_driver_id: Option<String>,
    pub acp_account_id: Option<String>,
}

pub fn normalize_workspace_path(path: &Path) -> (String, Option<String>) {
    let raw = path
        .to_string_lossy()
        .trim()
        .trim_end_matches('/')
        .to_string();
    let canonical = std::fs::canonicalize(path)
        .ok()
        .map(|p| p.to_string_lossy().trim().trim_end_matches('/').to_string());
    (raw, canonical)
}

fn candidate_matches_workspace(
    candidate: &str,
    raw_cwd: &str,
    canonical_cwd: Option<&str>,
) -> bool {
    let trimmed = candidate.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return false;
    }
    if trimmed == raw_cwd || canonical_cwd.is_some_and(|c| trimmed == c) {
        return true;
    }
    std::fs::canonicalize(trimmed)
        .ok()
        .map(|p| p.to_string_lossy().trim().trim_end_matches('/').to_string())
        .is_some_and(|canon| canon == raw_cwd || canonical_cwd.is_some_and(|c| canon == c))
}

fn matches_search(item: &ResumableSessionDto, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    item.session_id.to_ascii_lowercase().contains(needle_lower)
        || item
            .title
            .as_deref()
            .is_some_and(|v| v.to_lowercase().contains(needle_lower))
        || item
            .preview
            .as_deref()
            .is_some_and(|v| v.to_lowercase().contains(needle_lower))
        || item
            .cwd
            .as_deref()
            .is_some_and(|v| v.to_lowercase().contains(needle_lower))
}

pub fn resolve_active_native_transcript_id(
    connection: &Connection,
    ctx: &LaneSessionContext,
) -> String {
    if let Ok(Some(override_id)) = load_native_transcript_override(connection, &ctx.history_key) {
        return override_id;
    }
    let user_id = derive_web_user_id_for_parts(
        &ctx.auth_user_id,
        &ctx.project_id,
        &ctx.chat_session_id,
        ctx.generation,
    );
    derive_native_transcript_id(
        &ctx.auth_user_id,
        user_id,
        &ctx.workspace_root.to_string_lossy(),
        &ctx.namespace,
    )
}

pub fn current_session_id_for_lane(
    db: &StateDb,
    registry: Option<&RuntimeRegistry>,
    ctx: &LaneSessionContext,
    effective_agent_id: &str,
) -> Option<String> {
    if effective_agent_id == NATIVE_AGENT_ID {
        let conn = db.connect().ok()?;
        let transcript_id = resolve_active_native_transcript_id(&conn, ctx);
        let has_turns: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM native_transcript_turns WHERE transcript_id = ?1",
                rusqlite::params![&transcript_id],
                |row| row.get(0),
            )
            .unwrap_or(0);
        return (has_turns > 0).then_some(transcript_id);
    }
    let registry = registry?;
    let runner = registry.acp_runner_for_agent(effective_agent_id)?;
    let storage_key = build_acp_session_storage_key(
        &ctx.history_key,
        &ctx.workspace_root.to_string_lossy(),
        runner.driver_id(),
        runner.account_id(),
        &ctx.namespace,
    );
    load_acp_session_id(db, &storage_key).ok().flatten()
}

pub fn backfill_legacy_native_sessions_for_user(
    connection: &mut Connection,
    auth_user_id: &str,
    current_project_id: &str,
    current_cwd: &Path,
) {
    let auth_user_id = auth_user_id.trim();
    if auth_user_id.is_empty() {
        return;
    }

    let existing_turns: HashSet<String> = {
        let Ok(mut stmt) =
            connection.prepare("SELECT DISTINCT transcript_id FROM native_transcript_turns")
        else {
            return;
        };
        let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) else {
            return;
        };
        rows.flatten().collect()
    };
    if existing_turns.is_empty() {
        return;
    }

    let already_indexed: HashSet<String> = {
        let Ok(mut stmt) =
            connection.prepare("SELECT transcript_id FROM native_sessions WHERE auth_user_id = ?1")
        else {
            return;
        };
        let Ok(rows) = stmt.query_map(rusqlite::params![auth_user_id], |row| {
            row.get::<_, String>(0)
        }) else {
            return;
        };
        rows.flatten().collect()
    };

    let mut project_cwds: Vec<(String, String)> = Vec::new();
    let mut seen_projects: HashSet<(String, String)> = HashSet::new();
    let current_cwd_str = current_cwd.to_string_lossy().to_string();
    if !current_project_id.trim().is_empty() && !current_cwd_str.trim().is_empty() {
        let pair = (current_project_id.trim().to_string(), current_cwd_str);
        seen_projects.insert(pair.clone());
        project_cwds.push(pair);
    }
    if let Ok(projects) = list_web_projects(connection, auth_user_id) {
        for project in projects {
            let pair = (project.id.clone(), project.workspace_root.clone());
            if seen_projects.insert(pair.clone()) {
                project_cwds.push(pair);
            }
        }
    }

    let now = ads_contract::time::now_unix_millis();
    for (project_id, cwd) in project_cwds {
        let logical_key = logical_history_key(auth_user_id, &project_id, "acopilot");
        let max_gen = get_lane_generation(connection, WEB_ACOPILOT_NAMESPACE, &logical_key, now)
            .unwrap_or(1)
            .max(1);
        let start_gen = (max_gen - MAX_LEGACY_NATIVE_GENERATIONS_SCAN + 1).max(1);
        for generation in start_gen..=max_gen {
            let user_id =
                derive_web_user_id_for_parts(auth_user_id, &project_id, "acopilot", generation);
            let transcript_id =
                derive_native_transcript_id(auth_user_id, user_id, &cwd, WEB_ACOPILOT_NAMESPACE);
            if already_indexed.contains(&transcript_id) || !existing_turns.contains(&transcript_id)
            {
                continue;
            }
            let summary = summarize_native_transcript_turns(connection, &transcript_id);
            if summary.turn_count <= 0 {
                continue;
            }
            let _ = upsert_native_session(
                connection,
                &UpsertNativeSessionInput {
                    transcript_id,
                    auth_user_id: auth_user_id.to_string(),
                    project_id: project_id.clone(),
                    chat_session_id: "acopilot".to_string(),
                    cwd: cwd.clone(),
                    title: summary.title,
                    preview: summary.preview,
                    turn_count: summary.turn_count,
                    created_at: summary.created_at,
                    updated_at: summary.updated_at,
                    archived_at: (generation < max_gen).then_some(summary.updated_at),
                },
            );
        }
    }
}

struct NativeTranscriptSummary {
    title: String,
    preview: String,
    turn_count: i64,
    created_at: i64,
    updated_at: i64,
}

fn summarize_native_transcript_turns(
    connection: &Connection,
    transcript_id: &str,
) -> NativeTranscriptSummary {
    let store = NativeTranscriptStore::new(connection, &[]);
    let turns = store
        .list_turns(transcript_id, None, false)
        .unwrap_or_default();
    let mut title = String::new();
    let mut preview = String::new();
    let mut created_at = 0i64;
    let mut updated_at = 0i64;
    for turn in &turns {
        if created_at == 0 || (turn.created_at > 0 && turn.created_at < created_at) {
            created_at = turn.created_at;
        }
        if turn.updated_at > updated_at {
            updated_at = turn.updated_at;
        }
        let msgs = extract_messages_from_native_turn(turn, 400);
        for msg in msgs {
            if msg.role == "user" {
                if title.is_empty() {
                    title = normalize_session_snippet(&msg.text, 120);
                }
                preview = normalize_session_snippet(&msg.text, 240);
            } else if preview.is_empty() {
                preview = normalize_session_snippet(&msg.text, 240);
            }
        }
    }
    NativeTranscriptSummary {
        title,
        preview,
        turn_count: turns.len() as i64,
        created_at,
        updated_at,
    }
}

pub fn read_native_backfill_with_usage(
    connection: &Connection,
    transcript_id: &str,
    max_messages: usize,
    max_text_len: usize,
) -> (Vec<BackfillChatMessage>, Option<SessionContextUsage>) {
    let store = NativeTranscriptStore::new(connection, &[]);
    let turns = store
        .list_turns(transcript_id, None, false)
        .unwrap_or_default();
    let mut messages: Vec<BackfillChatMessage> = Vec::new();
    for turn in &turns {
        for msg in extract_messages_from_native_turn(turn, max_text_len) {
            if let Some(prev) = messages.last() {
                if prev.role == msg.role && prev.text == msg.text {
                    continue;
                }
            }
            messages.push(msg);
        }
    }
    if max_messages > 0 && messages.len() > max_messages {
        let drop_count = messages.len() - max_messages;
        messages.drain(0..drop_count);
    }
    let usage = extract_native_context_usage(connection, transcript_id, &turns);
    (messages, usage)
}

fn snapshot_to_display_context_usage(
    snapshot: SessionContextUsageSnapshot,
) -> Option<SessionContextUsage> {
    let used = snapshot.used.filter(|v| *v > 0)?;
    Some(SessionContextUsage {
        used: Some(used),
        size: snapshot.size.filter(|v| *v > 0),
        model: snapshot.model,
    })
}

fn normalize_model_family_for_context_match(raw: &str) -> String {
    let mut normalized = raw.trim().to_ascii_lowercase();
    for prefix in ["agy:", "codex:", "native:"] {
        if let Some(rest) = normalized.strip_prefix(prefix) {
            normalized = rest.trim().to_string();
            break;
        }
    }
    for suffix in [
        "-minimal",
        "-low",
        "-medium",
        "-high",
        "-xhigh",
        "-max",
        "-thinking",
    ] {
        if let Some(base) = normalized.strip_suffix(suffix) {
            if !base.is_empty() {
                normalized = base.to_string();
                break;
            }
        }
    }
    normalized
}

fn context_models_compatible(a: Option<&str>, b: Option<&str>) -> bool {
    match (
        a.map(str::trim).filter(|v| !v.is_empty()),
        b.map(str::trim).filter(|v| !v.is_empty()),
    ) {
        (Some(lhs), Some(rhs)) => {
            normalize_model_family_for_context_match(lhs)
                == normalize_model_family_for_context_match(rhs)
        }
        _ => true,
    }
}

fn merge_with_cached_session_usage(
    extracted: Option<SessionContextUsage>,
    cached: Option<SessionContextUsageSnapshot>,
) -> Option<SessionContextUsage> {
    match (extracted, cached) {
        (Some(mut usage), Some(cache)) => {
            let compatible =
                context_models_compatible(usage.model.as_deref(), cache.model.as_deref());
            if usage.used.filter(|v| *v > 0).is_none() && compatible {
                usage.used = cache.used.filter(|v| *v > 0);
            }
            if usage.size.filter(|v| *v > 0).is_none() && compatible {
                usage.size = cache.size.filter(|v| *v > 0);
            }
            if usage.model.is_none() {
                usage.model = cache.model;
            }
            usage
                .used
                .filter(|v| *v > 0)
                .map(|used| SessionContextUsage {
                    used: Some(used),
                    size: usage.size.filter(|v| *v > 0),
                    model: usage.model,
                })
        }
        (Some(usage), None) => usage
            .used
            .filter(|v| *v > 0)
            .map(|used| SessionContextUsage {
                used: Some(used),
                size: usage.size.filter(|v| *v > 0),
                model: usage.model,
            }),
        (None, Some(cache)) => snapshot_to_display_context_usage(cache),
        (None, None) => None,
    }
}

fn native_turn_has_tool_calls(turn: &NativeTranscriptTurnRecord) -> bool {
    let Some(messages) = turn.messages.as_array() else {
        return false;
    };
    messages.iter().any(|msg| {
        msg.get("role").and_then(Value::as_str) == Some("tool")
            || msg
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|calls| !calls.is_empty())
    })
}

fn extract_native_context_usage(
    connection: &Connection,
    transcript_id: &str,
    turns: &[NativeTranscriptTurnRecord],
) -> Option<SessionContextUsage> {
    let non_running: Vec<&NativeTranscriptTurnRecord> = turns
        .iter()
        .filter(|turn| turn.status != NativeTranscriptTurnStatus::Running)
        .collect();
    if non_running.is_empty() {
        return None;
    }

    let latest_turn = *non_running.last()?;
    let model = non_running.iter().rev().find_map(|turn| {
        turn.provider
            .as_ref()
            .and_then(|provider| provider.get("model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    });

    let latest_usage_obj = latest_turn.usage.as_ref().and_then(Value::as_object);
    let recorded_context_used = latest_usage_obj
        .and_then(|u| u.get("context_used").or_else(|| u.get("contextUsed")))
        .and_then(Value::as_u64)
        .filter(|v| *v > 0);
    let recorded_context_size = latest_usage_obj
        .and_then(|u| u.get("context_size").or_else(|| u.get("contextSize")))
        .and_then(Value::as_u64)
        .filter(|v| *v > 0);

    let cached = load_session_context_usage(connection, "native", transcript_id)
        .ok()
        .flatten();
    let cached_compatible = cached
        .as_ref()
        .filter(|snap| context_models_compatible(model.as_deref(), snap.model.as_deref()));

    let size = recorded_context_size
        .or_else(|| cached_compatible.and_then(|snap| snap.size.filter(|v| *v > 0)))
        .or_else(|| ads_native::resolve_saved_native_context_window(connection, model.as_deref()))
        .or(Some(ads_native::DEFAULT_CONTEXT_WINDOW));

    // Prefer exact latest-round context_used persisted by NativePromptRunner.
    // For legacy turns recorded before context_used existed:
    // - single-round turns without tool calls have non-cumulative input/output tokens;
    // - multi-round legacy turns (or turns without usage) fall back to estimating the
    //   projected continuation messages so cumulative billing totals are never surfaced.
    let used = recorded_context_used
        .or_else(|| {
            if native_turn_has_tool_calls(latest_turn) {
                return None;
            }
            let u = latest_usage_obj?;
            let input = u
                .get("input_tokens")
                .or_else(|| u.get("inputTokens"))
                .and_then(Value::as_u64);
            let output = u
                .get("output_tokens")
                .or_else(|| u.get("outputTokens"))
                .and_then(Value::as_u64);
            let total = u
                .get("total_tokens")
                .or_else(|| u.get("totalTokens"))
                .and_then(Value::as_u64);
            input
                .map(|i| i.saturating_add(output.unwrap_or(0)))
                .or(total)
                .filter(|v| *v > 0)
        })
        .or_else(|| {
            let store = NativeTranscriptStore::new(connection, &[]);
            let projected = store.list_turns(transcript_id, None, true).ok()?;
            ads_native::estimate_native_continuation_tokens(&projected)
        })
        .or_else(|| cached_compatible.and_then(|snap| snap.used.filter(|v| *v > 0)));

    used.map(|used| SessionContextUsage {
        used: Some(used),
        size: size.filter(|v| *v > 0),
        model,
    })
}

fn extract_messages_from_native_turn(
    turn: &ads_contract::native_transcript::NativeTranscriptTurnRecord,
    max_text_len: usize,
) -> Vec<BackfillChatMessage> {
    let mut out = Vec::new();
    let ts = turn.created_at.max(turn.updated_at).max(1);
    let raw_messages: Vec<&Value> = if let Value::Array(entries) = &turn.entries {
        entries
            .iter()
            .filter_map(|entry| {
                if entry.get("kind").and_then(Value::as_str) == Some("message") {
                    entry.get("message")
                } else {
                    None
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    let all_messages: Vec<&Value> = if !raw_messages.is_empty() {
        raw_messages
    } else if let Value::Array(msgs) = &turn.messages {
        msgs.iter().collect()
    } else {
        Vec::new()
    };

    for message in all_messages {
        let Some(role) = message.get("role").and_then(Value::as_str) else {
            continue;
        };
        if role != "user" && role != "assistant" {
            continue;
        }
        let raw_text = extract_native_message_text(message.get("content"));
        if raw_text.trim().is_empty() {
            continue;
        }
        let cleaned = if role == "user" {
            strip_native_user_envelopes(&raw_text)
        } else {
            raw_text
        };
        let text = truncate_text_chars(&cleaned, max_text_len);
        if text.is_empty() {
            continue;
        }
        out.push(BackfillChatMessage {
            role: role.to_string(),
            text,
            ts,
        });
    }
    out
}

fn extract_native_message_text(content: Option<&Value>) -> String {
    let Some(content) = content else {
        return String::new();
    };
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    let Some(parts) = content.as_array() else {
        return String::new();
    };
    let mut chunks = Vec::new();
    for part in parts {
        let part_type = part.get("type").and_then(Value::as_str).unwrap_or("text");
        if part_type != "text" && part_type != "input_text" && part_type != "output_text" {
            continue;
        }
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                chunks.push(trimmed);
            }
        }
    }
    chunks.join("\n")
}

pub fn list_resumable_sessions_for_lane(
    db: &StateDb,
    registry: Option<&RuntimeRegistry>,
    ctx: &LaneSessionContext,
    query: &SessionListQuery,
) -> SessionListResponse {
    let effective_agent_id = query
        .agent_id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .and_then(|id| {
            registry
                .and_then(|reg| reg.resolve_runtime_agent_id(id))
                .or_else(|| Some(id.to_string()))
        })
        .unwrap_or_else(|| ctx.active_agent_id.clone());

    let current_session_id = current_session_id_for_lane(db, registry, ctx, &effective_agent_id);
    let (raw_cwd, canonical_cwd) = normalize_workspace_path(&ctx.workspace_root);
    let search_lower = query
        .search
        .as_deref()
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_default();

    let mut degraded = Vec::new();
    let mut raw_items: Vec<ResumableSessionDto> = Vec::new();
    let cached_usage_scope = if is_agy_runtime_id(Some(&effective_agent_id)) {
        Some("agy")
    } else if effective_agent_id == CODEX_AGENT_ID {
        Some("codex")
    } else if effective_agent_id == NATIVE_AGENT_ID {
        Some("native")
    } else {
        None
    };
    let cached_usage_map: HashMap<String, SessionContextUsage> = cached_usage_scope
        .and_then(|scope| {
            let conn = db.connect().ok()?;
            list_session_context_usage_for_runtime(&conn, scope).ok()
        })
        .map(|entries| {
            entries
                .into_iter()
                .filter_map(|(sid, snap)| {
                    snapshot_to_display_context_usage(snap).map(|usage| (sid, usage))
                })
                .collect()
        })
        .unwrap_or_default();

    if is_agy_runtime_id(Some(&effective_agent_id)) {
        let data_dirs = registry
            .map(RuntimeRegistry::agy_data_dirs)
            .unwrap_or_default();
        let mut by_id: HashMap<String, ResumableSessionDto> = HashMap::new();
        for dir in data_dirs {
            match list_agy_resumable_conversations(&dir, MAX_AGY_SUMMARY_SCAN) {
                Ok(conversations) => {
                    for conv in conversations {
                        if !query.include_all_cwds {
                            let matched = conv.workspace_paths.iter().any(|p| {
                                candidate_matches_workspace(p, &raw_cwd, canonical_cwd.as_deref())
                            });
                            if !matched {
                                continue;
                            }
                        }
                        let is_current =
                            current_session_id.as_deref() == Some(conv.conversation_id.as_str());
                        if conv.step_count <= 0 && !is_current {
                            continue;
                        }
                        let is_single_turn_noise = conv.step_count == 1 && !is_current;
                        let title = compact_snippet(&conv.title, 120);
                        let preview = compact_snippet(&conv.preview, 240);
                        let dto = ResumableSessionDto {
                            agent_id: effective_agent_id.clone(),
                            session_id: conv.conversation_id.clone(),
                            cwd: conv.cwd,
                            title: (!title.is_empty()).then_some(title),
                            preview: (!preview.is_empty()).then_some(preview),
                            message_count: (conv.step_count > 0)
                                .then_some(conv.step_count as usize),
                            user_turns: None,
                            single_turn: Some(is_single_turn_noise),
                            created_at: None,
                            updated_at: conv.updated_at_ms,
                            source: "agy_summary",
                            is_current,
                            context_usage: cached_usage_map.get(&conv.conversation_id).cloned(),
                        };
                        match by_id.get(&conv.conversation_id) {
                            Some(existing) if existing.updated_at >= dto.updated_at => {}
                            _ => {
                                by_id.insert(conv.conversation_id, dto);
                            }
                        }
                    }
                }
                Err(error) => {
                    degraded.push(error);
                }
            }
        }
        raw_items.extend(by_id.into_values());
    } else if effective_agent_id == CODEX_AGENT_ID {
        let codex_home = registry.and_then(RuntimeRegistry::codex_home_dir);
        if let Some(home) = codex_home {
            let workspace_filter =
                (!query.include_all_cwds).then_some(ctx.workspace_root.as_path());
            match list_codex_resumable_sessions(&home, MAX_CODEX_ROLLOUT_SCAN, workspace_filter) {
                Ok(sessions) => {
                    for session in sessions {
                        let is_current =
                            current_session_id.as_deref() == Some(session.session_id.as_str());
                        let is_zero_turn = session.scan_complete
                            && session.user_turns == 0
                            && session.message_count == 0;
                        if is_zero_turn && !is_current {
                            continue;
                        }
                        let is_noise = session.scan_complete
                            && session.message_count < 2
                            && session.user_turns <= 1
                            && !is_current;
                        let cached_usage = cached_usage_map.get(&session.session_id).cloned();
                        raw_items.push(ResumableSessionDto {
                            agent_id: effective_agent_id.clone(),
                            session_id: session.session_id,
                            cwd: session.cwd,
                            title: (!session.title.is_empty()).then_some(session.title),
                            preview: (!session.preview.is_empty()).then_some(session.preview),
                            message_count: (session.message_count > 0)
                                .then_some(session.message_count),
                            user_turns: (session.user_turns > 0).then_some(session.user_turns),
                            single_turn: Some(is_noise),
                            created_at: (session.created_at_ms > 0)
                                .then_some(session.created_at_ms),
                            updated_at: session.updated_at_ms,
                            source: "rollout_file",
                            is_current,
                            context_usage: cached_usage,
                        });
                    }
                }
                Err(error) => {
                    degraded.push(error);
                }
            }
        }
    } else if effective_agent_id == NATIVE_AGENT_ID {
        match db.connect() {
            Ok(mut conn) => {
                backfill_legacy_native_sessions_for_user(
                    &mut conn,
                    &ctx.auth_user_id,
                    &ctx.project_id,
                    &ctx.workspace_root,
                );
                match list_native_sessions(&conn, &ctx.auth_user_id, MAX_NATIVE_SESSION_SCAN) {
                    Ok(records) => {
                        for record in records {
                            if !query.include_all_cwds
                                && !candidate_matches_workspace(
                                    &record.cwd,
                                    &raw_cwd,
                                    canonical_cwd.as_deref(),
                                )
                            {
                                continue;
                            }
                            let is_current = current_session_id.as_deref()
                                == Some(record.transcript_id.as_str());
                            if record.turn_count <= 0 && !is_current {
                                continue;
                            }
                            let cached_usage = cached_usage_map.get(&record.transcript_id).cloned();
                            raw_items.push(ResumableSessionDto {
                                agent_id: effective_agent_id.clone(),
                                session_id: record.transcript_id,
                                cwd: (!record.cwd.is_empty()).then_some(record.cwd),
                                title: (!record.title.is_empty()).then_some(record.title),
                                preview: (!record.preview.is_empty()).then_some(record.preview),
                                message_count: None,
                                user_turns: (record.turn_count > 0)
                                    .then_some(record.turn_count as usize),
                                single_turn: Some(false),
                                created_at: (record.created_at > 0).then_some(record.created_at),
                                updated_at: record.updated_at,
                                source: "native_transcript",
                                is_current,
                                context_usage: cached_usage,
                            });
                        }
                    }
                    Err(error) => degraded.push(error.to_string()),
                }
            }
            Err(error) => degraded.push(error.to_string()),
        }
    }

    raw_items.sort_by(|a, b| {
        b.is_current
            .cmp(&a.is_current)
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.session_id.cmp(&b.session_id))
    });

    let mut hidden = ResumableSessionsHiddenDto::default();
    let mut filtered = Vec::with_capacity(raw_items.len());
    for item in raw_items {
        if !matches_search(&item, &search_lower) {
            continue;
        }
        if !query.include_noise && item.single_turn == Some(true) && !item.is_current {
            hidden.single_turn += 1;
            continue;
        }
        filtered.push(item);
    }

    let offset = query
        .cursor
        .as_deref()
        .and_then(|c| c.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let appended = offset > 0;
    let total = filtered.len();
    let page_items: Vec<ResumableSessionDto> = filtered
        .into_iter()
        .skip(offset)
        .take(SESSION_PAGE_SIZE)
        .collect();
    let next_offset = offset + page_items.len();
    let next_cursor = (next_offset < total).then(|| next_offset.to_string());

    SessionListResponse {
        items: page_items,
        next_cursor,
        appended,
        hidden,
        degraded,
        error: None,
    }
}

pub fn prepare_session_resume(
    db: &StateDb,
    registry: Option<&RuntimeRegistry>,
    ctx: &LaneSessionContext,
    requested_session_id: Option<&str>,
    max_history_entries: usize,
    max_text_length: usize,
) -> Result<PreparedSessionResume, String> {
    let effective_agent_id = ctx.active_agent_id.clone();
    let explicit_id = requested_session_id
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);

    let target_session_id = match explicit_id {
        Some(id) => id,
        None => {
            let listing = list_resumable_sessions_for_lane(
                db,
                registry,
                ctx,
                &SessionListQuery {
                    include_all_cwds: false,
                    include_noise: true,
                    agent_id: Some(effective_agent_id.clone()),
                    ..SessionListQuery::default()
                },
            );
            listing
                .items
                .iter()
                .find(|item| !item.is_current)
                .map(|item| item.session_id.clone())
                .ok_or_else(|| "当前目录下没有可恢复的历史会话".to_string())?
        }
    };

    let (
        target_title,
        raw_messages,
        context_usage,
        old_acp_storage_key,
        acp_driver_id,
        acp_account_id,
    ) = if is_agy_runtime_id(Some(&effective_agent_id)) {
        if !is_safe_agy_conversation_id(&target_session_id) {
            return Err("无效的 Antigravity 会话 ID".to_string());
        }
        let registry = registry.ok_or_else(|| "Antigravity 运行时当前不可用".to_string())?;
        let data_dirs = registry.agy_data_dirs();
        let mut matched_dir: Option<PathBuf> = None;
        let mut title = String::new();
        for dir in &data_dirs {
            if let Some(summary) = query_agy_conversation_summary(dir, &target_session_id) {
                if !summary.parent_conversation_id.trim().is_empty() {
                    return Err("不能将子代理会话作为主对话恢复".to_string());
                }
                title = compact_snippet(&summary.title, 120);
                matched_dir = Some(dir.clone());
                break;
            }
            if ads_acp::agy_transcript_path_for(dir, &target_session_id)
                .is_some_and(|p| p.is_file())
            {
                matched_dir = Some(dir.clone());
                break;
            }
        }
        let acp_dir =
            matched_dir.ok_or_else(|| format!("未找到 Antigravity 会话：{target_session_id}"))?;
        let (msgs, extracted_usage) = read_agy_backfill_with_usage(
            &acp_dir,
            &target_session_id,
            max_history_entries,
            max_text_length,
        );
        let cached_usage = db
            .connect()
            .ok()
            .and_then(|conn| load_session_context_usage(&conn, "agy", &target_session_id).ok())
            .flatten();
        let context_usage = merge_with_cached_session_usage(extracted_usage, cached_usage);
        let runner = registry
            .acp_runner_for_agent(&effective_agent_id)
            .ok_or_else(|| "Antigravity 运行时当前不可用".to_string())?;
        let old_key = build_acp_session_storage_key(
            &ctx.history_key,
            &ctx.workspace_root.to_string_lossy(),
            runner.driver_id(),
            runner.account_id(),
            &ctx.namespace,
        );
        (
            title,
            msgs,
            context_usage,
            Some(old_key),
            Some(runner.driver_id().to_string()),
            runner.account_id().map(str::to_string),
        )
    } else if effective_agent_id == CODEX_AGENT_ID {
        if !is_safe_session_id(&target_session_id) {
            return Err("无效的 Codex 会话 ID".to_string());
        }
        let registry = registry.ok_or_else(|| "Codex 运行时当前不可用".to_string())?;
        let codex_home = registry
            .codex_home_dir()
            .ok_or_else(|| "未能解析 CODEX_HOME 目录".to_string())?;
        let rollout_path = find_codex_rollout_path(&codex_home, &target_session_id)
            .ok_or_else(|| format!("未找到 Codex 会话文件：{target_session_id}"))?;
        let (msgs, extracted_usage) =
            read_codex_backfill_with_usage(&rollout_path, max_history_entries, max_text_length);
        let cached_usage = db
            .connect()
            .ok()
            .and_then(|conn| load_session_context_usage(&conn, "codex", &target_session_id).ok())
            .flatten();
        let context_usage = merge_with_cached_session_usage(extracted_usage, cached_usage);
        let title = msgs
            .iter()
            .find(|m| m.role == "user")
            .map(|m| compact_snippet(&m.text, 120))
            .unwrap_or_default();
        let runner = registry
            .acp_runner_for_agent(&effective_agent_id)
            .ok_or_else(|| "Codex 运行时当前不可用".to_string())?;
        let old_key = build_acp_session_storage_key(
            &ctx.history_key,
            &ctx.workspace_root.to_string_lossy(),
            runner.driver_id(),
            runner.account_id(),
            &ctx.namespace,
        );
        (
            title,
            msgs,
            context_usage,
            Some(old_key),
            Some(runner.driver_id().to_string()),
            runner.account_id().map(str::to_string),
        )
    } else if effective_agent_id == NATIVE_AGENT_ID {
        let mut conn = db.connect().map_err(|e| e.to_string())?;
        backfill_legacy_native_sessions_for_user(
            &mut conn,
            &ctx.auth_user_id,
            &ctx.project_id,
            &ctx.workspace_root,
        );
        let record = get_native_session(&conn, &ctx.auth_user_id, &target_session_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("未找到 Native 会话或无访问权限：{target_session_id}"))?;
        let (msgs, context_usage) = read_native_backfill_with_usage(
            &conn,
            &record.transcript_id,
            max_history_entries,
            max_text_length,
        );
        (record.title, msgs, context_usage, None, None, None)
    } else {
        return Err(format!("当前运行时 {effective_agent_id} 暂不支持会话恢复"));
    };

    let now = ads_contract::time::now_unix_millis();
    let backfill_entries = convert_backfill_messages_to_history_entries(raw_messages, now);

    Ok(PreparedSessionResume {
        target_session_id,
        target_title,
        agent_id: effective_agent_id,
        backfill_entries,
        context_usage,
        old_acp_storage_key,
        acp_driver_id,
        acp_account_id,
    })
}

fn convert_backfill_messages_to_history_entries(
    messages: Vec<BackfillChatMessage>,
    fallback_ts: i64,
) -> Vec<HistoryEntry> {
    let mut entries = Vec::with_capacity(messages.len());
    let mut last_ts = 0i64;
    for msg in messages {
        let text = msg.text.trim();
        if text.is_empty() {
            continue;
        }
        let role = if msg.role == "user" { "user" } else { "ai" };
        let ts = if msg.ts > 0 {
            msg.ts.max(last_ts)
        } else {
            fallback_ts.max(last_ts + 1)
        };
        last_ts = ts;
        entries.push(HistoryEntry {
            role: role.to_string(),
            text: text.to_string(),
            ts,
            kind: None,
        });
    }
    entries
}

fn strip_native_user_envelopes(raw: &str) -> String {
    let mut current = raw.trim().to_string();
    loop {
        let stripped_handoff = ads_runtime::strip_context_handoff_prefix(&current);
        let stripped_memory = strip_recalled_memory_prefix(&stripped_handoff);
        let next = stripped_memory.trim().to_string();
        if next == current {
            return next;
        }
        current = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ads_contract::native_transcript::{NativeTranscriptTurnRecord, NativeTranscriptTurnStatus};
    use serde_json::json;

    #[test]
    fn extract_messages_from_native_turn_strips_nested_handoff_and_recalled_memory_on_fallback() {
        let turn = NativeTranscriptTurnRecord {
            turn_id: "turn-1".to_string(),
            status: NativeTranscriptTurnStatus::Completed,
            messages: json!([
                {
                    "role": "user",
                    "content": "<ads_context_handoff mode=\"full\" target=\"native\">\n[Context Handoff]\nUser [via agy]: Prior goal\n</ads_context_handoff>\n\n<recalled_memory>\n- memo item\n</recalled_memory>\n\nReal user prompt after compaction"
                },
                {
                    "role": "assistant",
                    "content": "Completed answer."
                }
            ]),
            entries: json!([]),
            provider: Some(json!({})),
            usage: None,
            error_message: None,
            created_at: 100,
            updated_at: 200,
        };

        let messages = extract_messages_from_native_turn(&turn, 4000);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].text, "Real user prompt after compaction");
        assert_eq!(messages[1].role, "assistant");
        assert_eq!(messages[1].text, "Completed answer.");

        // Also verify reverse nesting (<recalled_memory> outside <ads_context_handoff>).
        let reverse = strip_native_user_envelopes(
            "<recalled_memory>\n- memo\n</recalled_memory>\n\n<ads_context_handoff mode=\"delta\" target=\"native\">\nUser [via codex]: Update\n</ads_context_handoff>\n\nClean prompt",
        );
        assert_eq!(reverse, "Clean prompt");

        // Verify trailing orderings (user prompt first, envelopes appended).
        let trailing_handoff_then_memory = strip_native_user_envelopes(
            "Clean prompt\n\n<ads_context_handoff mode=\"full\" target=\"native\">\n[Context Handoff]\nUser [via agy]: Prior goal\n</ads_context_handoff>\n\n<recalled_memory>\n- memo item\n</recalled_memory>",
        );
        assert_eq!(trailing_handoff_then_memory, "Clean prompt");

        let trailing_memory_then_handoff = strip_native_user_envelopes(
            "Clean prompt\n\n<recalled_memory>\n- memo item\n</recalled_memory>\n\n<ads_context_handoff mode=\"delta\" target=\"native\">\nUser [via codex]: Update\n</ads_context_handoff>",
        );
        assert_eq!(trailing_memory_then_handoff, "Clean prompt");
    }

    #[test]
    fn merge_with_cached_session_usage_matches_effort_suffixes_and_blocks_mismatched_models() {
        let extracted = Some(SessionContextUsage {
            used: Some(425_705),
            size: None,
            model: Some("gemini-4-neon-xhigh".to_string()),
        });
        let cached_same = Some(SessionContextUsageSnapshot {
            used: Some(374_109),
            size: Some(1_048_576),
            model: Some("agy:gemini-4-neon".to_string()),
            updated_at: 100,
        });
        let merged = merge_with_cached_session_usage(extracted.clone(), cached_same)
            .expect("merged compatible");
        assert_eq!(merged.used, Some(425_705));
        assert_eq!(merged.size, Some(1_048_576));
        assert_eq!(merged.model.as_deref(), Some("gemini-4-neon-xhigh"));

        let cached_other_model = Some(SessionContextUsageSnapshot {
            used: Some(100_000),
            size: Some(200_000),
            model: Some("claude-sonnet-4-6".to_string()),
            updated_at: 100,
        });
        let merged_mismatch = merge_with_cached_session_usage(extracted, cached_other_model)
            .expect("merged mismatch");
        assert_eq!(merged_mismatch.used, Some(425_705));
        assert_eq!(
            merged_mismatch.size, None,
            "mismatched model family must not reuse another model's context size"
        );
    }

    #[test]
    fn extract_native_context_usage_avoids_legacy_multi_round_billing_sum() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = StateDb::open(dir.path().join("state.db")).expect("open db");
        let conn = db.connect().expect("connect");
        let store = NativeTranscriptStore::new(&conn, &[]);
        store
            .claim_transcript("tx-legacy-multi", "w1")
            .expect("claim");
        store
            .begin_turn(ads_state::BeginNativeTurn {
                transcript_id: "tx-legacy-multi".to_string(),
                turn_id: "turn-1".to_string(),
                messages: json!([
                    { "role": "user", "content": "Inspect repository state" },
                    {
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [{
                            "id": "call-1",
                            "type": "function",
                            "function": { "name": "read_file", "arguments": "{}" }
                        }]
                    },
                    { "role": "tool", "tool_call_id": "call-1", "content": "file contents" },
                    { "role": "assistant", "content": "Done." }
                ]),
                entries: json!([]),
                provider: json!({ "provider": "openai", "model": "gpt-5.6-luna" }),
                writer_id: Some("w1".to_string()),
                incremental: false,
            })
            .expect("begin");
        store
            .update_turn(ads_state::UpdateNativeTurn {
                transcript_id: "tx-legacy-multi".to_string(),
                turn_id: "turn-1".to_string(),
                status: NativeTranscriptTurnStatus::Completed,
                messages: json!([
                    { "role": "user", "content": "Inspect repository state" },
                    {
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [{
                            "id": "call-1",
                            "type": "function",
                            "function": { "name": "read_file", "arguments": "{}" }
                        }]
                    },
                    { "role": "tool", "tool_call_id": "call-1", "content": "file contents" },
                    { "role": "assistant", "content": "Done." }
                ]),
                entries: json!([]),
                usage: Some(json!({
                    "input_tokens": 4_782_624,
                    "output_tokens": 25_665,
                    "total_tokens": 4_808_289
                })),
                error_message: None,
                writer_id: Some("w1".to_string()),
            })
            .expect("update");

        let (_msgs, usage) = read_native_backfill_with_usage(&conn, "tx-legacy-multi", 50, 4000);
        let usage = usage.expect("estimated legacy multi-round usage");
        let used = usage.used.expect("used tokens");
        assert!(used > 0 && used < 100_000, "got unexpected used={used}");
        assert_eq!(usage.size, Some(ads_native::DEFAULT_CONTEXT_WINDOW));
        assert_eq!(usage.model.as_deref(), Some("gpt-5.6-luna"));
    }
}
