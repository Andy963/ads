use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use ads_state::{PromptExecutionMetadata, build_client_message_history_kind};
use rusqlite::types::ValueRef;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, TransactionBehavior, params, params_from_iter,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::bridge::{
    build_subagent_card_summary, build_unified_diff_section, parse_agy_spawn_json_from_text,
};

const MAX_AGY_TOOL_OUTPUT_CHARS: usize = 24_000;
const MAX_AGY_ASSISTANT_TEXT_CHARS: usize = 60_000;
const MAX_HISTORY_JSON_UTF16_UNITS: usize = 58_000;
const MAX_AGY_CARD_STEPS: usize = 64;
const DISCOVERY_TIMESTAMP_WINDOW_MS: i64 = 120_000;
const MIN_PREFIX_MATCH_CHARS: usize = 24;
const MIN_EXACT_MATCH_CHARS: usize = 8;
const SUMMARY_STALE_TIMESTAMP_TOLERANCE_MS: i64 = 2_000;
const MAX_AGY_DESCENDANT_DEPTH: usize = 4;
const MAX_AGY_DESCENDANT_VISITED: usize = 256;

/// Options controlling terminal-idle grace behavior during [`sync_agy_transcript_with_options`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AgyTranscriptSyncOptions {
    pub allow_short_step_count_finalize: bool,
    /// When set alongside `allow_short_step_count_finalize`, only honor flush-lag grace
    /// expiry if `total_step_count` still matches this observed count so a newly appended
    /// step invalidates stale grace counts on the same tick.
    pub confirmed_short_step_count: Option<i64>,
    pub allow_idle_confirmation_finalize: bool,
    /// When set alongside `allow_idle_confirmation_finalize`, only honor quiet-idle
    /// confirmation if `total_step_count` still matches this observed count so a newly
    /// appended step at the expiry boundary immediately invalidates confirmation.
    pub confirmed_idle_step_count: Option<i64>,
}

/// Returns `true` when `runtime_id` identifies an Antigravity ACP runtime, including
/// both the host default `"agy"` and isolated accounts `"agy:<account_id>"`.
pub fn is_agy_runtime_id(runtime_id: Option<&str>) -> bool {
    let Some(trimmed) = runtime_id.map(str::trim).filter(|v| !v.is_empty()) else {
        return false;
    };
    trimmed.eq_ignore_ascii_case("agy") || agy_account_id_from_runtime_id(Some(trimmed)).is_some()
}

/// Extracts `<account_id>` from an isolated Antigravity runtime ID `"agy:<account_id>"`.
pub fn agy_account_id_from_runtime_id(runtime_id: Option<&str>) -> Option<&str> {
    let trimmed = runtime_id.map(str::trim)?;
    let prefix = trimmed.get(..4)?;
    if prefix.eq_ignore_ascii_case("agy:") {
        let acct = trimmed.get(4..)?.trim();
        (!acct.is_empty()).then_some(acct)
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyChildDiscovery {
    pub upstream_conversation_id: String,
    pub transcript_path: PathBuf,
    pub acp_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyResumableConversation {
    pub conversation_id: String,
    pub title: String,
    pub preview: String,
    pub cwd: Option<String>,
    pub workspace_paths: Vec<String>,
    pub step_count: i64,
    pub updated_at_ms: i64,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyConversationSummary {
    pub conversation_id: String,
    pub title: String,
    pub status: String,
    pub agent_name: String,
    pub parent_conversation_id: String,
    pub workspace_uris: String,
    pub not_fully_idle: bool,
    pub killed: bool,
    pub step_count: i64,
    pub last_modified_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct AgyChildEvent {
    pub event: Value,
    pub persist_history: Option<Value>,
}

#[derive(Debug, Clone, Default)]
pub struct AgyTranscriptSyncResult {
    pub new_events: Vec<AgyChildEvent>,
    pub new_ingested_step_count: i64,
    pub total_step_count: i64,
    pub first_step_ts: Option<i64>,
    pub last_step_ts: Option<i64>,
    pub latest_model: Option<String>,
    pub final_output: Option<String>,
    pub card_summary: Option<String>,
    pub active_step_summary: Option<String>,
    pub card_steps: Vec<Value>,
    pub card_step_count: usize,
    pub terminal_status: Option<&'static str>,
    pub awaiting_transcript_flush: bool,
    pub awaiting_idle_confirmation: bool,
    pub trailing_running_step_key: Option<String>,
    pub summary_row: Option<AgyConversationSummary>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawTranscriptStep {
    #[serde(default)]
    step_index: Option<i64>,
    #[serde(default)]
    source: Option<String>,
    #[serde(rename = "type", default)]
    step_type: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    cache_read_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    thinking: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<RawToolCall>,
    #[serde(default)]
    truncated_fields: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawToolCall {
    #[serde(default)]
    name: String,
    #[serde(default)]
    args: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendMessageTrack {
    NotSendMessage,
    /// A `send_message` call that cannot confirm parent delivery (peer recipient,
    /// empty/unhydrated payload, parallel non-report tool, or non-DONE planner turn).
    DisqualifiedSendMessage,
    /// `send_message` explicitly named the expected parent conversation in `Recipient`.
    ExplicitParentRecipient,
    /// `send_message` omitted `Recipient`; require the paired `GENERIC` confirmation to name the parent.
    AwaitingGenericConfirmation,
}

#[derive(Debug, Clone)]
struct PendingToolCall {
    step_id: String,
    kind: String,
    title: String,
    detail: Option<String>,
    skip_generic_card: bool,
    send_message_track: SendMessageTrack,
    patch: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedSystemMessage {
    sender: Option<String>,
    content: String,
    is_task_notification: bool,
}

/// Derives the `<acp_dir>` root from a child transcript path of the form
/// `<acp_dir>/brain/<conversation_id>/.system_generated/logs/transcript.jsonl`.
pub fn derive_acp_dir_and_conv_id(transcript_path: &Path) -> (Option<PathBuf>, Option<String>) {
    let logs_dir = transcript_path.parent();
    let sys_gen_dir = logs_dir.and_then(Path::parent);
    let conv_dir = sys_gen_dir.and_then(Path::parent);
    let brain_dir = conv_dir.and_then(Path::parent);
    let acp_dir = brain_dir
        .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("brain"))
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    let conv_id = conv_dir
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    (acp_dir, conv_id)
}

/// Validates that `conversation_id` is a single normal path segment with no traversal
/// characters (`/`, `\`, `..`, or NUL).
pub fn is_safe_agy_conversation_id(conversation_id: &str) -> bool {
    let trimmed = conversation_id.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed == "."
        || trimmed == ".."
    {
        return false;
    }
    let mut components = Path::new(trimmed).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

pub fn agy_transcript_path_for(acp_dir: &Path, conversation_id: &str) -> Option<PathBuf> {
    if !is_safe_agy_conversation_id(conversation_id) {
        return None;
    }
    Some(
        acp_dir
            .join("brain")
            .join(conversation_id.trim())
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl"),
    )
}

fn canonicalize_allowed_roots(data_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut roots = Vec::with_capacity(data_dirs.len());
    for dir in data_dirs {
        if let Ok(canon) = std::fs::canonicalize(dir)
            && !roots.contains(&canon)
        {
            roots.push(canon);
        }
    }
    roots
}

fn validate_transcript_path_in_roots(path: &Path, allowed_roots: &[PathBuf]) -> Option<PathBuf> {
    if path.file_name() != Some(OsStr::new("transcript.jsonl")) {
        return None;
    }
    let canon = std::fs::canonicalize(path).ok()?;
    if !canon.is_file() || canon.file_name() != Some(OsStr::new("transcript.jsonl")) {
        return None;
    }
    let (_, conv_id) = derive_acp_dir_and_conv_id(&canon);
    if !conv_id.as_deref().is_some_and(is_safe_agy_conversation_id) {
        return None;
    }
    if !allowed_roots.iter().any(|root| canon.starts_with(root)) {
        return None;
    }
    Some(canon)
}

/// Parses RFC3339 or SQLite/Go UTC timestamps (e.g. `2026-12-01T04:43:17Z`,
/// `2026-12-01 04:45:22.824472884+00:00`, or `2026-12-01T12:43:17+0800`) into Unix epoch ms.
pub fn parse_agy_timestamp_ms(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.len() < 19 {
        return None;
    }
    let bytes = trimmed.as_bytes();
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || (bytes[10] != b'T' && bytes[10] != b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year: i64 = trimmed.get(0..4)?.parse().ok()?;
    let month: u32 = trimmed.get(5..7)?.parse().ok()?;
    let day: u32 = trimmed.get(8..10)?.parse().ok()?;
    let hour: i64 = trimmed.get(11..13)?.parse().ok()?;
    let minute: i64 = trimmed.get(14..16)?.parse().ok()?;
    let second: i64 = trimmed.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }

    let mut rest = trimmed.get(19..).unwrap_or("");
    let mut millis: i64 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        let frac = &after_dot[..digits_len];
        if !frac.is_empty() {
            let mut scaled = String::with_capacity(3);
            for ch in frac.chars().take(3) {
                scaled.push(ch);
            }
            while scaled.len() < 3 {
                scaled.push('0');
            }
            millis = scaled.parse::<i64>().ok()?;
        }
        rest = &after_dot[digits_len..];
    }

    let offset_secs: i64 = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else if (rest.starts_with('+') || rest.starts_with('-')) && rest.len() >= 5 {
        let sign = if rest.starts_with('+') { 1 } else { -1 };
        let tz_h: i64 = rest.get(1..3)?.parse().ok()?;
        let tz_m: i64 = if rest.as_bytes().get(3) == Some(&b':') {
            rest.get(4..6)?.parse().ok()?
        } else {
            rest.get(3..5)?.parse().ok()?
        };
        sign * (tz_h * 3600 + tz_m * 60)
    } else {
        0
    };

    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + hour * 3600 + minute * 60 + second - offset_secs;
    Some(secs * 1000 + millis)
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SummaryColumnPresence {
    Present,
    Absent,
    TableMissing,
}

fn try_summary_table_has_column(
    conn: &Connection,
    column: &str,
) -> rusqlite::Result<SummaryColumnPresence> {
    let (total_cols, matched_cols): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN name = ?1 THEN 1 ELSE 0 END), 0)
         FROM pragma_table_info('conversation_summaries')",
        params![column],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if total_cols == 0 {
        Ok(SummaryColumnPresence::TableMissing)
    } else if matched_cols > 0 {
        Ok(SummaryColumnPresence::Present)
    } else {
        Ok(SummaryColumnPresence::Absent)
    }
}

fn summary_table_has_workspace_uris(conn: &Connection) -> bool {
    summary_table_has_column(conn, "workspace_uris")
}

fn summary_table_has_column(conn: &Connection, column: &str) -> bool {
    matches!(
        try_summary_table_has_column(conn, column),
        Ok(SummaryColumnPresence::Present)
    )
}

pub fn parse_agy_workspace_paths(raw_uris: &str) -> Vec<String> {
    let trimmed = raw_uris.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let raw_items: Vec<String> = if trimmed.starts_with('[') {
        serde_json::from_str::<Vec<String>>(trimmed).unwrap_or_default()
    } else {
        trimmed
            .split([',', '\n'])
            .map(|token| {
                token
                    .trim()
                    .trim_matches(|c| matches!(c, '"' | '\'' | '[' | ']'))
                    .to_string()
            })
            .filter(|s| !s.is_empty())
            .collect()
    };
    let mut paths = Vec::new();
    for item in raw_items {
        let converted =
            crate::bridge::file_uri_to_path_string(&item).unwrap_or_else(|| item.clone());
        let normalized = converted.trim().trim_end_matches('/').to_string();
        if !normalized.is_empty() && !paths.contains(&normalized) {
            paths.push(normalized);
        }
    }
    paths
}

/// Lists top-level (non-subagent) Antigravity conversations from `<acp_dir>/conversation_summaries.db`.
pub fn list_agy_resumable_conversations(
    acp_dir: &Path,
    limit: usize,
) -> Result<Vec<AgyResumableConversation>, String> {
    let db_path = acp_dir.join("conversation_summaries.db");
    if !db_path.is_file() {
        return Ok(Vec::new());
    }
    let conn = open_readonly_sqlite(&db_path)
        .ok_or_else(|| format!("Failed to open {}", db_path.display()))?;
    let has_workspace_uris = summary_table_has_workspace_uris(&conn);
    let has_preview = summary_table_has_column(&conn, "preview");
    let has_parent = summary_table_has_column(&conn, "parent_conversation_id");
    let has_killed = summary_table_has_column(&conn, "killed");

    let workspace_expr = if has_workspace_uris {
        "COALESCE(workspace_uris, '')"
    } else {
        "''"
    };
    let preview_expr = if has_preview {
        "COALESCE(preview, '')"
    } else {
        "''"
    };
    let mut predicates = vec!["COALESCE(step_count, 0) > 0"];
    if has_parent {
        predicates.push("TRIM(COALESCE(parent_conversation_id, '')) = ''");
    }
    if has_killed {
        predicates.push("COALESCE(killed, 0) = 0");
    }
    let where_clause = if predicates.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", predicates.join(" AND "))
    };
    let sql = format!(
        "SELECT conversation_id, COALESCE(title, ''), {preview_expr}, COALESCE(status, ''),
                COALESCE(step_count, 0), COALESCE(last_modified_time, ''), {workspace_expr}
         FROM conversation_summaries
         {where_clause}
         ORDER BY last_modified_time DESC
         LIMIT ?1"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|error| format!("Failed to query {}: {error}", db_path.display()))?;
    let rows = stmt
        .query_map(params![limit.max(1) as i64], |row| {
            let conversation_id: String = row.get(0)?;
            let title: String = row.get(1)?;
            let preview: String = row.get(2)?;
            let status: String = row.get(3)?;
            let step_count: i64 = row.get(4)?;
            let last_mod: String = row.get(5)?;
            let workspace_uris: String = row.get(6)?;
            let workspace_paths = parse_agy_workspace_paths(&workspace_uris);
            let cwd = workspace_paths.first().cloned();
            let updated_at_ms = parse_agy_timestamp_ms(&last_mod).unwrap_or(0);
            Ok(AgyResumableConversation {
                conversation_id,
                title,
                preview,
                cwd,
                workspace_paths,
                step_count,
                updated_at_ms,
                status,
            })
        })
        .map_err(|error| format!("Failed to iterate {}: {error}", db_path.display()))?;
    let mut results = Vec::new();
    for row in rows.flatten() {
        if is_safe_agy_conversation_id(&row.conversation_id) {
            results.push(row);
        }
    }
    Ok(results)
}

/// Extracts readable user/assistant conversation turns from `<acp_dir>/brain/<id>/.system_generated/logs/transcript.jsonl`
/// Parses readable user and assistant messages from an Antigravity `transcript.jsonl`
/// (hydrating truncated `content` entries from `transcript_full.jsonl`) for Web UI history backfill.
pub fn read_agy_backfill_messages(
    acp_dir: &Path,
    conversation_id: &str,
    max_messages: usize,
    max_text_len: usize,
) -> Vec<crate::session_catalog::BackfillChatMessage> {
    read_agy_backfill_with_usage(acp_dir, conversation_id, max_messages, max_text_len).0
}

/// Parses readable user/assistant messages and the latest `PLANNER_RESPONSE` context usage
/// (`input_tokens + cache_read_tokens + output_tokens`, plus `model`) from an Antigravity
/// `transcript.jsonl` in a single pass.
pub fn read_agy_backfill_with_usage(
    acp_dir: &Path,
    conversation_id: &str,
    max_messages: usize,
    max_text_len: usize,
) -> (
    Vec<crate::session_catalog::BackfillChatMessage>,
    Option<crate::session_catalog::SessionContextUsage>,
) {
    let Some(transcript_path) = agy_transcript_path_for(acp_dir, conversation_id) else {
        return (Vec::new(), None);
    };
    if !transcript_path.is_file() {
        return (Vec::new(), None);
    }
    let mut steps = read_raw_steps(&transcript_path);
    if steps.is_empty() {
        return (Vec::new(), None);
    }
    let needed_full: HashSet<i64> = steps
        .iter()
        .enumerate()
        .filter_map(|(pos, step)| {
            let st = step.step_type.as_deref().map(str::trim);
            let is_relevant = matches!(st, Some("USER_INPUT" | "PLANNER_RESPONSE"));
            let has_trunc_content = step.truncated_fields.iter().any(|f| f == "content");
            (is_relevant && has_trunc_content).then(|| step.step_index.unwrap_or(pos as i64))
        })
        .collect();
    if !needed_full.is_empty() {
        let full_map = load_full_steps_for(&transcript_path, &needed_full);
        for (pos, step) in steps.iter_mut().enumerate() {
            let idx = step.step_index.unwrap_or(pos as i64);
            if let Some(full) = full_map.get(&idx) {
                if step.truncated_fields.iter().any(|f| f == "content") && full.content.is_some() {
                    step.content = full.content.clone();
                }
            }
        }
    }

    let mut messages = Vec::new();
    let mut latest_used: Option<u64> = None;
    let mut latest_usage_model: Option<String> = None;
    let mut last_seen_model: Option<String> = None;
    for step in steps {
        let Some(step_type) = step.step_type.as_deref().map(str::trim) else {
            continue;
        };
        let ts = step
            .created_at
            .as_deref()
            .and_then(parse_agy_timestamp_ms)
            .unwrap_or(0);
        match step_type {
            "USER_INPUT" => {
                let source = step.source.as_deref().unwrap_or("").trim();
                if source.eq_ignore_ascii_case("SYSTEM") {
                    continue;
                }
                let raw = step.content.as_deref().unwrap_or("");
                let cleaned = crate::session_catalog::strip_ads_bootstrap_history_prefix(raw);
                let text = crate::session_catalog::truncate_text_chars(&cleaned, max_text_len);
                if !text.is_empty() {
                    messages.push(crate::session_catalog::BackfillChatMessage {
                        role: "user".to_string(),
                        text,
                        ts,
                    });
                }
            }
            "PLANNER_RESPONSE" => {
                let step_model = step
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_string);
                if let Some(ref model) = step_model {
                    last_seen_model = Some(model.clone());
                }
                if step.input_tokens.is_some()
                    || step.cache_read_tokens.is_some()
                    || step.output_tokens.is_some()
                {
                    let total = step
                        .input_tokens
                        .unwrap_or(0)
                        .saturating_add(step.cache_read_tokens.unwrap_or(0))
                        .saturating_add(step.output_tokens.unwrap_or(0));
                    if total > 0 {
                        latest_used = Some(total);
                        latest_usage_model = step_model.or_else(|| last_seen_model.clone());
                    }
                }
                let raw = step.content.as_deref().unwrap_or("");
                let text = crate::session_catalog::truncate_text_chars(raw, max_text_len);
                if !text.is_empty() {
                    messages.push(crate::session_catalog::BackfillChatMessage {
                        role: "assistant".to_string(),
                        text,
                        ts,
                    });
                }
            }
            _ => {}
        }
    }

    if max_messages > 0 && messages.len() > max_messages {
        let drop_count = messages.len() - max_messages;
        messages.drain(0..drop_count);
    }
    let usage = latest_used.map(|used| crate::session_catalog::SessionContextUsage {
        used: Some(used),
        size: None,
        model: latest_usage_model,
    });
    (messages, usage)
}

/// Opens `<acp_dir>/conversation_summaries.db` in read-only, non-blocking mode and queries a row.
pub fn query_agy_conversation_summary(
    acp_dir: &Path,
    conversation_id: &str,
) -> Option<AgyConversationSummary> {
    if !is_safe_agy_conversation_id(conversation_id) {
        return None;
    }
    let db_path = acp_dir.join("conversation_summaries.db");
    if !db_path.is_file() {
        return None;
    }
    let conn = open_readonly_sqlite(&db_path)?;
    query_summary_on_conn(&conn, conversation_id)
}

fn query_summary_on_conn(
    conn: &Connection,
    conversation_id: &str,
) -> Option<AgyConversationSummary> {
    let workspace_expr = match try_summary_table_has_column(conn, "workspace_uris").ok()? {
        SummaryColumnPresence::Present => "workspace_uris",
        SummaryColumnPresence::Absent => "''",
        SummaryColumnPresence::TableMissing => return None,
    };
    let parent_expr = match try_summary_table_has_column(conn, "parent_conversation_id").ok()? {
        SummaryColumnPresence::Present => "parent_conversation_id",
        SummaryColumnPresence::Absent => "''",
        SummaryColumnPresence::TableMissing => return None,
    };
    let sql = format!(
        "SELECT conversation_id, title, status, agent_name, {parent_expr},
                not_fully_idle, killed, step_count, last_modified_time, {workspace_expr}
         FROM conversation_summaries
         WHERE conversation_id = ?1"
    );
    conn.query_row(&sql, params![conversation_id.trim()], map_summary_row)
        .optional()
        .ok()
        .flatten()
}

fn query_agy_conversation_summary_with_descendants(
    acp_dir: &Path,
    conversation_id: &str,
) -> Option<(AgyConversationSummary, bool)> {
    if !is_safe_agy_conversation_id(conversation_id) {
        return None;
    }
    let db_path = acp_dir.join("conversation_summaries.db");
    if !db_path.is_file() {
        return None;
    }
    let mut conn = open_readonly_sqlite(&db_path)?;
    // Keep the parent summary lookup and the entire descendant BFS on one SQLite read snapshot
    // so concurrent descendant-to-parent handoffs cannot yield a torn (parent=IDLE, child=IDLE) view.
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .ok()?;
    let summary = query_summary_on_conn(&tx, conversation_id)?;
    let has_active_descendant = if !summary.killed
        && summary
            .status
            .trim()
            .eq_ignore_ascii_case("CASCADE_RUN_STATUS_IDLE")
    {
        has_active_descendant_on_conn(&tx, &summary.conversation_id)
    } else {
        false
    };
    let _ = tx.finish();
    Some((summary, has_active_descendant))
}

fn sqlite_row_flag_is_true(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<bool> {
    match row.get_ref(idx)? {
        ValueRef::Null => Ok(false),
        ValueRef::Integer(v) => Ok(v != 0),
        ValueRef::Real(v) => Ok(v.is_finite() && v != 0.0),
        ValueRef::Text(bytes) => {
            let text = std::str::from_utf8(bytes).unwrap_or("").trim();
            if text.eq_ignore_ascii_case("true") {
                Ok(true)
            } else if text.eq_ignore_ascii_case("false") || text.is_empty() {
                Ok(false)
            } else if let Ok(v) = text.parse::<i64>() {
                Ok(v != 0)
            } else if let Ok(v) = text.parse::<f64>() {
                Ok(v.is_finite() && v != 0.0)
            } else {
                Ok(false)
            }
        }
        ValueRef::Blob(_) => Ok(false),
    }
}

fn is_agy_summary_active(status: &str, not_fully_idle: bool, killed: bool) -> bool {
    if killed {
        return false;
    }
    let upper = status.trim().to_ascii_uppercase();
    if upper.contains("ERROR") || upper.contains("FAILED") || upper.contains("CANCEL") {
        return false;
    }
    upper != "CASCADE_RUN_STATUS_IDLE" || not_fully_idle
}

/// Checks whether any descendant conversation under `root_conversation_id` (up to
/// `MAX_AGY_DESCENDANT_DEPTH` levels deep) is still active in `conversation_summaries.db`.
/// Fails closed (`true`) on transient SQLite read errors so an active subagent tree is never
/// finalized prematurely.
fn has_active_descendant_on_conn(conn: &Connection, root_conversation_id: &str) -> bool {
    let root_id = root_conversation_id.trim();
    if root_id.is_empty() {
        return false;
    }
    match try_summary_table_has_column(conn, "parent_conversation_id") {
        Ok(SummaryColumnPresence::Present) => {}
        Ok(SummaryColumnPresence::Absent) => return false,
        Ok(SummaryColumnPresence::TableMissing) | Err(_) => return true,
    }
    let mut visited = HashSet::new();
    visited.insert(root_id.to_string());
    let mut frontier = vec![root_id.to_string()];

    for _depth in 0..MAX_AGY_DESCENDANT_DEPTH {
        if frontier.is_empty() {
            break;
        }
        let placeholders = (1..=frontier.len())
            .map(|idx| format!("?{idx}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT conversation_id, status, not_fully_idle, killed
             FROM conversation_summaries
             WHERE parent_conversation_id IN ({placeholders})"
        );
        let Ok(mut stmt) = conn.prepare(&sql) else {
            return true;
        };
        let Ok(rows) = stmt.query_map(params_from_iter(frontier.iter()), |row| {
            Ok((
                row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                sqlite_row_flag_is_true(row, 2)?,
                sqlite_row_flag_is_true(row, 3)?,
            ))
        }) else {
            return true;
        };

        let mut next_frontier = Vec::new();
        for row_result in rows {
            let Ok((conv_id, status, not_fully_idle, killed)) = row_result else {
                return true;
            };
            let trimmed_id = conv_id.trim();
            if trimmed_id.is_empty() || !visited.insert(trimmed_id.to_string()) {
                continue;
            }
            if is_agy_summary_active(&status, not_fully_idle, killed) {
                return true;
            }
            if visited.len() < MAX_AGY_DESCENDANT_VISITED {
                next_frontier.push(trimmed_id.to_string());
            }
        }
        frontier = next_frontier;
    }
    false
}

fn open_readonly_sqlite(path: &Path) -> Option<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(250));
    Some(conn)
}

fn map_summary_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AgyConversationSummary> {
    let last_mod: String = row.get::<_, Option<String>>(8)?.unwrap_or_default();
    let not_fully_idle = sqlite_row_flag_is_true(row, 5)?;
    let killed = sqlite_row_flag_is_true(row, 6)?;
    Ok(AgyConversationSummary {
        conversation_id: row.get(0)?,
        title: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
        status: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
        agent_name: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
        parent_conversation_id: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
        workspace_uris: row.get::<_, Option<String>>(9)?.unwrap_or_default(),
        not_fully_idle,
        killed,
        step_count: row.get::<_, i64>(7).unwrap_or(0),
        last_modified_ms: parse_agy_timestamp_ms(&last_mod),
    })
}

fn summary_matches_workspace(workspace_uris: &str, workspace_root: Option<&Path>) -> bool {
    let Some(root) = workspace_root else {
        return true;
    };
    let raw_uris = workspace_uris.trim();
    if raw_uris.is_empty() {
        return false;
    }
    let raw_str = root.to_string_lossy();
    let canon_str = std::fs::canonicalize(root)
        .ok()
        .map(|p| p.to_string_lossy().to_string());
    raw_uris.split([',', '\n', ' ']).any(|token| {
        let cleaned = token
            .trim()
            .trim_matches(|c| matches!(c, '"' | '\'' | '[' | ']'));
        let decoded = cleaned.strip_prefix("file://").unwrap_or(cleaned);
        let decoded = decoded.trim_end_matches('/');
        let raw_trimmed = raw_str.trim_end_matches('/');
        decoded == raw_trimmed
            || canon_str
                .as_deref()
                .is_some_and(|c| decoded == c.trim_end_matches('/'))
    })
}

/// Discovers the on-disk Antigravity ACP child `transcript.jsonl` and upstream conversation ID
/// using explicit hints, the parent conversation's transcript, or `conversation_summaries.db`.
/// Every candidate path is canonicalized and verified to stay strictly within `data_dirs`.
#[allow(clippy::too_many_arguments)]
pub fn discover_agy_child_transcript(
    explicit_transcript_path: Option<&str>,
    explicit_upstream_id: Option<&str>,
    parent_upstream_session_id: Option<&str>,
    workspace_root: Option<&Path>,
    prompt: &str,
    role: &str,
    title: Option<&str>,
    started_at_ms: i64,
    data_dirs: &[PathBuf],
    claimed_upstream_ids: &HashSet<String>,
) -> Option<AgyChildDiscovery> {
    let allowed_roots = canonicalize_allowed_roots(data_dirs);
    if allowed_roots.is_empty() {
        return None;
    }

    // 1. Explicit transcript path (e.g. from ToolCallUpdate logAbsoluteUri), confined to allowed_roots.
    if let Some(path_str) = explicit_transcript_path
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        if let Some(valid_path) =
            validate_transcript_path_in_roots(Path::new(path_str), &allowed_roots)
        {
            let (acp_dir, derived_id) = derive_acp_dir_and_conv_id(&valid_path);
            let conv_id = explicit_upstream_id
                .map(str::trim)
                .filter(|v| is_safe_agy_conversation_id(v))
                .map(str::to_string)
                .or(derived_id);
            if let (Some(acp_dir), Some(upstream_conversation_id)) = (acp_dir, conv_id) {
                return Some(AgyChildDiscovery {
                    upstream_conversation_id,
                    transcript_path: valid_path,
                    acp_dir,
                });
            }
        }
    }

    // 2. Explicit upstream conversation ID searched strictly inside allowed AGY data dirs.
    if let Some(conv_id) = explicit_upstream_id
        .map(str::trim)
        .filter(|v| is_safe_agy_conversation_id(v))
    {
        for dir in &allowed_roots {
            if let Some(candidate) = agy_transcript_path_for(dir, conv_id)
                && let Some(valid_path) =
                    validate_transcript_path_in_roots(&candidate, &allowed_roots)
            {
                return Some(AgyChildDiscovery {
                    upstream_conversation_id: conv_id.to_string(),
                    transcript_path: valid_path,
                    acp_dir: dir.clone(),
                });
            }
        }
    }

    let prompt_needle = normalize_prompt_needle(prompt);

    // 3. Parent conversation transcript scan (`invoke_subagent` -> paired `GENERIC` response).
    if let Some(parent_id) = parent_upstream_session_id
        .map(str::trim)
        .filter(|v| is_safe_agy_conversation_id(v))
    {
        for dir in &allowed_roots {
            let Some(parent_transcript) = agy_transcript_path_for(dir, parent_id) else {
                continue;
            };
            let Some(valid_parent) =
                validate_transcript_path_in_roots(&parent_transcript, &allowed_roots)
            else {
                continue;
            };
            if let Some(found) = discover_from_parent_transcript(
                dir,
                &allowed_roots,
                &valid_parent,
                prompt,
                role,
                title,
                started_at_ms,
                claimed_upstream_ids,
            ) {
                return Some(found);
            }
        }
    }

    // 4. `conversation_summaries.db` lookup (strictly scoped by parent_id OR workspace_root,
    // excluding globally claimed upstream IDs and rejecting short ambiguous prefixes).
    let mut matches: Vec<AgyChildDiscovery> = Vec::new();
    let has_parent_id = parent_upstream_session_id
        .map(str::trim)
        .is_some_and(is_safe_agy_conversation_id);
    for dir in &allowed_roots {
        let db_path = dir.join("conversation_summaries.db");
        if !db_path.is_file() {
            continue;
        }
        let Some(conn) = open_readonly_sqlite(&db_path) else {
            continue;
        };
        let has_ws_col = summary_table_has_workspace_uris(&conn);
        let select_ws = if has_ws_col { "workspace_uris" } else { "''" };
        let rows: Vec<AgyConversationSummary> = if let Some(parent_id) = parent_upstream_session_id
            .map(str::trim)
            .filter(|v| is_safe_agy_conversation_id(v))
        {
            let sql = format!(
                "SELECT conversation_id, title, status, agent_name, parent_conversation_id,
                        not_fully_idle, killed, step_count, last_modified_time, {select_ws}
                 FROM conversation_summaries
                 WHERE parent_conversation_id = ?1
                 ORDER BY last_modified_time DESC
                 LIMIT 32"
            );
            let Ok(mut stmt) = conn.prepare(&sql) else {
                continue;
            };
            stmt.query_map(params![parent_id], map_summary_row)
                .ok()
                .map(|iter| iter.flatten().collect())
                .unwrap_or_default()
        } else {
            // Without parent_upstream_session_id, only search if we can bind to workspace_root
            // (or match a long exact prompt). Never match arbitrary short prompts across tenants.
            if workspace_root.is_none() && prompt_needle.chars().count() < MIN_PREFIX_MATCH_CHARS {
                continue;
            }
            let sql = format!(
                "SELECT conversation_id, title, status, agent_name, parent_conversation_id,
                        not_fully_idle, killed, step_count, last_modified_time, {select_ws}
                 FROM conversation_summaries
                 WHERE parent_conversation_id != ''
                 ORDER BY last_modified_time DESC
                 LIMIT 64"
            );
            let Ok(mut stmt) = conn.prepare(&sql) else {
                continue;
            };
            stmt.query_map([], map_summary_row)
                .ok()
                .map(|iter| iter.flatten().collect())
                .unwrap_or_default()
        };

        for row in rows {
            if !is_safe_agy_conversation_id(&row.conversation_id)
                || claimed_upstream_ids.contains(&row.conversation_id)
            {
                continue;
            }
            if !has_parent_id && workspace_root.is_some() {
                // Enforce workspace isolation when parent conversation ID is unknown.
                if !summary_matches_workspace(&row.workspace_uris, workspace_root) {
                    continue;
                }
            }
            let Some(transcript) = agy_transcript_path_for(dir, &row.conversation_id) else {
                continue;
            };
            let Some(valid_path) = validate_transcript_path_in_roots(&transcript, &allowed_roots)
            else {
                continue;
            };
            if matches_child_step0(&valid_path, prompt, started_at_ms) {
                matches.push(AgyChildDiscovery {
                    upstream_conversation_id: row.conversation_id,
                    transcript_path: valid_path,
                    acp_dir: dir.clone(),
                });
            }
        }
    }

    if matches.len() == 1 {
        return matches.into_iter().next();
    }
    matches.into_iter().min_by_key(|cand| {
        read_step0_timestamp_ms(&cand.transcript_path)
            .map(|ts| (ts - started_at_ms).abs())
            .unwrap_or(i64::MAX)
    })
}

#[allow(clippy::too_many_arguments)]
fn discover_from_parent_transcript(
    acp_dir: &Path,
    allowed_roots: &[PathBuf],
    parent_transcript: &Path,
    raw_prompt: &str,
    role: &str,
    title: Option<&str>,
    started_at_ms: i64,
    claimed_upstream_ids: &HashSet<String>,
) -> Option<AgyChildDiscovery> {
    let steps = read_raw_steps(parent_transcript);
    if steps.is_empty() {
        return None;
    }
    let norm_role = role.trim();
    let norm_role =
        (!norm_role.is_empty() && !norm_role.eq_ignore_ascii_case("subagent")).then_some(norm_role);
    let norm_title = title
        .map(str::trim)
        .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("subagent"));

    let mut best: Option<(i64, AgyChildDiscovery)> = None;
    // Track positional pairing: `Some(...)` ONLY for `invoke_subagent` calls, `None` for any
    // other tool call so malicious file reads containing spawn JSON can never hijack discovery.
    type PendingSubagentCall = (String, String, String, Option<i64>);
    let mut pending_calls: VecDeque<Option<PendingSubagentCall>> = VecDeque::new();

    for (idx, step) in steps.iter().enumerate() {
        let step_type = step.step_type.as_deref().unwrap_or("");
        let step_ts = step.created_at.as_deref().and_then(parse_agy_timestamp_ms);
        if step_type == "PLANNER_RESPONSE" {
            pending_calls.clear();
            for tc in &step.tool_calls {
                if tc.name == "invoke_subagent" {
                    let tc_prompt = tc
                        .args
                        .get("Prompt")
                        .or_else(|| tc.args.get("prompt"))
                        .and_then(unwrap_agy_arg_string)
                        .unwrap_or_default();
                    let tc_role = tc
                        .args
                        .get("Role")
                        .or_else(|| tc.args.get("role"))
                        .and_then(unwrap_agy_arg_string)
                        .unwrap_or_default();
                    let tc_type = tc
                        .args
                        .get("TypeName")
                        .or_else(|| tc.args.get("typeName"))
                        .or_else(|| tc.args.get("subagent_type"))
                        .and_then(unwrap_agy_arg_string)
                        .unwrap_or_default();
                    pending_calls.push_back(Some((tc_prompt, tc_role, tc_type, step_ts)));
                } else {
                    pending_calls.push_back(None);
                }
            }
        } else if step_type == "GENERIC" {
            let Some(Some((tc_prompt, tc_role, tc_type, call_ts))) = pending_calls.pop_front()
            else {
                continue;
            };
            let Some(content) = step.content.as_deref() else {
                continue;
            };
            if !content.contains("Created the following subagent:") {
                continue;
            }
            let (conv_id_opt, path_opt) = parse_agy_spawn_json_from_text(content);
            let Some(conv_id) = conv_id_opt.filter(|id| is_safe_agy_conversation_id(id)) else {
                continue;
            };
            if claimed_upstream_ids.contains(&conv_id) {
                continue;
            }
            let raw_candidate = path_opt
                .map(PathBuf::from)
                .or_else(|| agy_transcript_path_for(acp_dir, &conv_id));
            let Some(transcript_path) = raw_candidate
                .as_deref()
                .and_then(|p| validate_transcript_path_in_roots(p, allowed_roots))
            else {
                continue;
            };
            let prompt_match = prompt_texts_match(&tc_prompt, raw_prompt);
            let tc_role_trim = tc_role.trim();
            let tc_type_trim = tc_type.trim();
            let title_matches_role_arg = norm_title
                .is_some_and(|t| !tc_role_trim.is_empty() && tc_role_trim.eq_ignore_ascii_case(t));
            let role_matches_role_arg = norm_role
                .is_some_and(|r| !tc_role_trim.is_empty() && tc_role_trim.eq_ignore_ascii_case(r));
            let role_matches_type_arg = norm_role
                .is_some_and(|r| !tc_type_trim.is_empty() && tc_type_trim.eq_ignore_ascii_case(r));
            // When both the card title (from `Role`) and tool `Role` arg exist alongside `TypeName`,
            // require exact role-title agreement so concurrent siblings sharing `TypeName` cannot
            // cross-match; when `TypeName` is omitted, retain single-word `Role` fallback matching.
            let identity_match = if norm_title.is_some() && !tc_role_trim.is_empty() {
                title_matches_role_arg || (tc_type_trim.is_empty() && role_matches_role_arg)
            } else {
                role_matches_role_arg || role_matches_type_arg
            };
            let time_delta = call_ts
                .or(step_ts)
                .map(|ts| (ts - started_at_ms).abs())
                .unwrap_or(0);
            let step0_match = matches_child_step0(&transcript_path, raw_prompt, started_at_ms);
            if !prompt_match
                && !step0_match
                && !(identity_match && time_delta <= DISCOVERY_TIMESTAMP_WINDOW_MS)
            {
                continue;
            }
            let score = time_delta
                - if prompt_match || step0_match {
                    10_000
                } else {
                    0
                }
                - if title_matches_role_arg { 5_000 } else { 0 }
                - (idx as i64);
            let (derived_acp_dir, _) = derive_acp_dir_and_conv_id(&transcript_path);
            let discovery = AgyChildDiscovery {
                upstream_conversation_id: conv_id,
                transcript_path,
                acp_dir: derived_acp_dir.unwrap_or_else(|| acp_dir.to_path_buf()),
            };
            if best
                .as_ref()
                .is_none_or(|(best_score, _)| score < *best_score)
            {
                best = Some((score, discovery));
            }
        }
    }
    best.map(|(_, d)| d)
}

const LEGACY_HEAD_TRUNCATED_PREFIX: &str = "[Earlier output truncated]";
const PROMPT_TRUNCATED_SUFFIX: &str = "[Truncated]";

fn prompt_strings_match(hay: &str, needle: &str) -> bool {
    if hay.is_empty() || needle.is_empty() {
        return false;
    }
    if hay == needle {
        return needle.chars().count() >= MIN_EXACT_MATCH_CHARS;
    }
    let min_len = hay.chars().count().min(needle.chars().count());
    min_len >= MIN_PREFIX_MATCH_CHARS && (hay.starts_with(needle) || needle.starts_with(hay))
}

fn collapse_whitespace_limited(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    for word in text.split_whitespace() {
        if count > 0 {
            if count >= max_chars {
                break;
            }
            out.push(' ');
            count += 1;
        }
        for ch in word.chars() {
            if count >= max_chars {
                return out;
            }
            out.push(ch);
            count += 1;
        }
    }
    out
}

fn collapse_whitespace_tail(text: &str, max_chars: usize) -> String {
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let total = collapsed.chars().count();
    if total <= max_chars {
        collapsed
    } else {
        collapsed.chars().skip(total - max_chars).collect()
    }
}

fn strip_prompt_truncation_markers(prompt: &str) -> &str {
    let trimmed = prompt.trim();
    trimmed
        .strip_suffix(PROMPT_TRUNCATED_SUFFIX)
        .map(str::trim)
        .unwrap_or(trimmed)
}

fn prompt_texts_match(full_hay: &str, raw_record_prompt: &str) -> bool {
    let cleaned_prompt = strip_prompt_truncation_markers(raw_record_prompt);
    let hay_prefix = normalize_prompt_needle(full_hay);
    let needle_prefix = normalize_prompt_needle(cleaned_prompt);
    if prompt_strings_match(&hay_prefix, &needle_prefix) {
        return true;
    }
    // Legacy compatibility: previously `raw_input.Prompt` > 8 KB was tail-truncated with
    // `"[Earlier output truncated]\n\n"`. Match either the preserved tail or the body right
    // after the prefix against the whitespace-normalized candidate text.
    if let Some(after_marker) = cleaned_prompt.strip_prefix(LEGACY_HEAD_TRUNCATED_PREFIX) {
        let after_marker = after_marker.trim();
        if after_marker.is_empty() {
            return false;
        }
        let full_hay_norm = collapse_whitespace_limited(full_hay, 64_000);
        if full_hay_norm.is_empty() {
            return false;
        }
        let tail_needle = collapse_whitespace_tail(after_marker, 120);
        if tail_needle.chars().count() >= MIN_PREFIX_MATCH_CHARS
            && full_hay_norm.contains(&tail_needle)
        {
            return true;
        }
        let body_needle = normalize_prompt_needle(after_marker);
        if body_needle.chars().count() >= MIN_PREFIX_MATCH_CHARS
            && full_hay_norm.contains(&body_needle)
        {
            return true;
        }
    }
    false
}

fn normalize_prompt_needle(prompt: &str) -> String {
    collapse_whitespace_limited(strip_prompt_truncation_markers(prompt), 120)
}

fn read_step0(transcript_path: &Path) -> Option<RawTranscriptStep> {
    let file = File::open(transcript_path).ok()?;
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let bytes = reader.read_line(&mut line).ok()?;
    if bytes == 0 {
        return None;
    }
    serde_json::from_str::<RawTranscriptStep>(line.trim()).ok()
}

fn read_step0_timestamp_ms(transcript_path: &Path) -> Option<i64> {
    read_step0(transcript_path)?
        .created_at
        .as_deref()
        .and_then(parse_agy_timestamp_ms)
}

fn matches_child_step0(transcript_path: &Path, raw_prompt: &str, started_at_ms: i64) -> bool {
    if raw_prompt.trim().is_empty() {
        return false;
    }
    let Some(step0) = read_step0(transcript_path) else {
        return false;
    };
    if let Some(ts) = step0.created_at.as_deref().and_then(parse_agy_timestamp_ms)
        && started_at_ms > 0
        && (ts - started_at_ms).abs() > DISCOVERY_TIMESTAMP_WINDOW_MS
    {
        return false;
    }
    let Some(raw_content) = step0.content.as_deref() else {
        return false;
    };
    let extracted = parse_agy_system_message(raw_content)
        .map(|msg| msg.content)
        .unwrap_or_else(|| unwrap_user_request(raw_content));
    prompt_texts_match(&extracted, raw_prompt)
}

fn read_raw_steps(path: &Path) -> Vec<RawTranscriptStep> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file);
    let mut steps = Vec::new();
    for line_res in reader.lines() {
        let Ok(line) = line_res else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(step) = serde_json::from_str::<RawTranscriptStep>(trimmed) {
            steps.push(step);
        }
    }
    steps
}

fn load_full_steps_for(
    transcript_path: &Path,
    needed_indices: &HashSet<i64>,
) -> HashMap<i64, RawTranscriptStep> {
    let mut map = HashMap::new();
    if needed_indices.is_empty() {
        return map;
    }
    let full_path = transcript_path.with_file_name("transcript_full.jsonl");
    let Ok(file) = File::open(&full_path) else {
        return map;
    };
    let reader = BufReader::new(file);
    for (line_idx, line_res) in reader.lines().enumerate() {
        let Ok(line) = line_res else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(step) = serde_json::from_str::<RawTranscriptStep>(trimmed) else {
            continue;
        };
        let idx = step.step_index.unwrap_or(line_idx as i64);
        if needed_indices.contains(&idx) {
            map.insert(idx, step);
            if map.len() >= needed_indices.len() {
                break;
            }
        }
    }
    map
}

/// Incrementally parses an Antigravity ACP child conversation's `transcript.jsonl`
/// (hydrating `truncated_fields` from `transcript_full.jsonl`) and queries
/// `conversation_summaries.db` to determine real-time steps, model, final verdict,
/// duration timestamps, and terminal completion status.
#[allow(clippy::too_many_arguments)]
pub fn sync_agy_transcript(
    transcript_path: &Path,
    acp_dir: Option<&Path>,
    upstream_conversation_id: Option<&str>,
    subagent_id: &str,
    child_session_id: &str,
    initial_prompt: &str,
    already_ingested_steps: i64,
    last_running_step_key: Option<&str>,
    allow_short_step_count_finalize: bool,
) -> AgyTranscriptSyncResult {
    sync_agy_transcript_with_options(
        transcript_path,
        acp_dir,
        upstream_conversation_id,
        subagent_id,
        child_session_id,
        initial_prompt,
        already_ingested_steps,
        last_running_step_key,
        AgyTranscriptSyncOptions {
            allow_short_step_count_finalize,
            ..AgyTranscriptSyncOptions::default()
        },
    )
}

/// Variant of [`sync_agy_transcript`] accepting [`AgyTranscriptSyncOptions`] for
/// flush-lag and stale/non-terminal idle confirmation control.
#[allow(clippy::too_many_arguments)]
pub fn sync_agy_transcript_with_options(
    transcript_path: &Path,
    acp_dir: Option<&Path>,
    upstream_conversation_id: Option<&str>,
    subagent_id: &str,
    child_session_id: &str,
    initial_prompt: &str,
    already_ingested_steps: i64,
    last_running_step_key: Option<&str>,
    options: AgyTranscriptSyncOptions,
) -> AgyTranscriptSyncResult {
    let mut result = AgyTranscriptSyncResult {
        new_ingested_step_count: already_ingested_steps.max(0),
        ..AgyTranscriptSyncResult::default()
    };

    let (derived_acp_dir, derived_conv_id) = derive_acp_dir_and_conv_id(transcript_path);
    let effective_acp_dir = acp_dir.or(derived_acp_dir.as_deref());
    let effective_conv_id = upstream_conversation_id
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or(derived_conv_id.as_deref());

    let (summary_row, has_active_descendant) = effective_acp_dir
        .zip(effective_conv_id)
        .and_then(|(dir, conv_id)| query_agy_conversation_summary_with_descendants(dir, conv_id))
        .map_or((None, false), |(row, active_desc)| (Some(row), active_desc));
    result.summary_row = summary_row.clone();

    let mut steps = read_raw_steps(transcript_path);
    result.total_step_count = steps.len() as i64;
    if steps.is_empty() {
        return result;
    }

    let latest_transcript_step_ts = steps
        .iter()
        .rev()
        .find_map(|step| step.created_at.as_deref().and_then(parse_agy_timestamp_ms));
    let summary_step_count_behind = summary_row.as_ref().is_some_and(|row| {
        let upper = row.status.trim().to_ascii_uppercase();
        upper == "CASCADE_RUN_STATUS_IDLE"
            && !row.killed
            && row.step_count > 0
            && row.step_count < result.total_step_count
    });
    let summary_timestamp_behind = summary_row.as_ref().is_some_and(|row| {
        let upper = row.status.trim().to_ascii_uppercase();
        upper == "CASCADE_RUN_STATUS_IDLE"
            && !row.killed
            && row
                .last_modified_ms
                .zip(latest_transcript_step_ts)
                .is_some_and(|(summary_ts, step_ts)| {
                    summary_ts.saturating_add(SUMMARY_STALE_TIMESTAMP_TOLERANCE_MS) < step_ts
                })
    });
    let summary_is_stale = summary_step_count_behind || summary_timestamp_behind;

    let summary_is_terminal_idle = summary_row.as_ref().is_some_and(|row| {
        let upper = row.status.trim().to_ascii_uppercase();
        (upper == "CASCADE_RUN_STATUS_IDLE"
            && !row.not_fully_idle
            && !summary_is_stale
            && !has_active_descendant)
            || upper.contains("ERROR")
            || upper.contains("FAILED")
            || upper.contains("CANCEL")
            || row.killed
    });

    // Also include the last PLANNER_RESPONSE with truncated `content` so terminal output/summary
    // never reverts to `"truncated..."` on a subsequent tick once `ingested_step_count` advanced.
    let last_truncated_content_idx: Option<i64> =
        steps.iter().enumerate().rev().find_map(|(pos, step)| {
            let is_planner = step.step_type.as_deref().map(str::trim) == Some("PLANNER_RESPONSE");
            let has_trunc_content = step.truncated_fields.iter().any(|f| f == "content")
                && step
                    .content
                    .as_deref()
                    .is_some_and(|c| !c.trim().is_empty());
            (is_planner && has_trunc_content).then(|| step.step_index.unwrap_or(pos as i64))
        });

    let needed_full: HashSet<i64> = steps
        .iter()
        .enumerate()
        .filter_map(|(pos, step)| {
            if step.truncated_fields.is_empty() {
                return None;
            }
            let idx = step.step_index.unwrap_or(pos as i64);
            let is_new = (pos as i64) >= already_ingested_steps;
            let has_send_message = step
                .tool_calls
                .iter()
                .any(|tc| tc.name.trim() == "send_message")
                || (step.tool_calls.is_empty()
                    && step.truncated_fields.iter().any(|f| f == "tool_calls"));
            let is_truncated_system_message = step.step_type.as_deref().map(str::trim)
                == Some("SYSTEM_MESSAGE")
                && step.truncated_fields.iter().any(|f| f == "content");
            let is_last_content = last_truncated_content_idx == Some(idx);
            (is_new || has_send_message || is_truncated_system_message || is_last_content)
                .then_some(idx)
        })
        .collect();
    let full_map = if !needed_full.is_empty() {
        load_full_steps_for(transcript_path, &needed_full)
    } else {
        HashMap::new()
    };
    if !full_map.is_empty() {
        for (pos, step) in steps.iter_mut().enumerate() {
            let idx = step.step_index.unwrap_or(pos as i64);
            if let Some(full) = full_map.get(&idx) {
                if step.truncated_fields.iter().any(|f| f == "thinking") && full.thinking.is_some()
                {
                    step.thinking = full.thinking.clone();
                }
                if step.truncated_fields.iter().any(|f| f == "content") && full.content.is_some() {
                    step.content = full.content.clone();
                }
                if step.truncated_fields.iter().any(|f| f == "tool_calls")
                    && !full.tool_calls.is_empty()
                {
                    step.tool_calls = full.tool_calls.clone();
                }
            }
        }
    }

    let child_cmid = format!("subagent:{subagent_id}");
    let normalized_initial_prompt = normalize_prompt_needle(initial_prompt);
    let mut expected_parent_id: Option<String> = summary_row
        .as_ref()
        .map(|row| row.parent_conversation_id.trim())
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let mut pending_tools: VecDeque<PendingToolCall> = VecDeque::new();
    let mut seen_card_step_ids: HashSet<String> = HashSet::new();
    let mut latest_send_message_report: Option<String> = None;
    let mut latest_assistant_content: Option<String> = None;
    let mut delivered_to_parent_in_latest_round = false;
    let mut planner_turn_disqualified = false;
    let mut last_step_is_system_message = false;
    let mut last_step_is_terminal_planner_reply = false;
    let mut persisted_until = already_ingested_steps.max(0);
    let mut deferred_for_full_hydration = false;
    let total_len = steps.len();

    for (pos, step) in steps.iter().enumerate() {
        let pos_i64 = pos as i64;
        let is_new = pos_i64 >= already_ingested_steps;
        let is_last_step = pos + 1 == total_len;
        let step_status_upper = step
            .status
            .as_deref()
            .unwrap_or("DONE")
            .trim()
            .to_ascii_uppercase();
        let is_trailing_running =
            is_last_step && step_status_upper == "RUNNING" && !summary_is_terminal_idle;

        let step_idx_label = step.step_index.unwrap_or(pos_i64);
        // If `transcript.jsonl` wrote a truncated step before `transcript_full.jsonl` finished
        // flushing while the child is still running, pause before ingesting it so we do not
        // permanently persist `"truncated..."` placeholders.
        if is_new
            && !summary_is_terminal_idle
            && !step.truncated_fields.is_empty()
            && !full_map.contains_key(&step_idx_label)
        {
            deferred_for_full_hydration = true;
            break;
        }

        let step_ts = step
            .created_at
            .as_deref()
            .and_then(parse_agy_timestamp_ms)
            .unwrap_or_else(ads_contract::time::now_unix_millis);
        if result.first_step_ts.is_none() {
            result.first_step_ts = Some(step_ts);
        }
        result.last_step_ts = Some(step_ts);

        let step_type = step.step_type.as_deref().unwrap_or("").trim();
        last_step_is_system_message = step_type == "SYSTEM_MESSAGE";
        last_step_is_terminal_planner_reply = false;

        match step_type {
            "USER_INPUT" => {
                delivered_to_parent_in_latest_round = false;
                if let Some(raw) = step.content.as_deref() {
                    let text = unwrap_user_request(raw);
                    if !text.is_empty() && is_new && !is_trailing_running {
                        let duplicates_initial = pos == 0
                            && !normalized_initial_prompt.is_empty()
                            && normalize_prompt_needle(&text) == normalized_initial_prompt;
                        if !duplicates_initial {
                            emit_user_step(
                                &mut result.new_events,
                                &child_cmid,
                                step_idx_label,
                                &text,
                                result.latest_model.as_deref(),
                                step_ts,
                            );
                        }
                    }
                }
            }
            "SYSTEM_MESSAGE" => {
                let parsed = step.content.as_deref().and_then(parse_agy_system_message);
                if pos == 0 {
                    delivered_to_parent_in_latest_round = false;
                    if let Some(parsed) = parsed {
                        if expected_parent_id.is_none()
                            && !parsed.is_task_notification
                            && let Some(sender) =
                                parsed.sender.as_deref().map(str::trim).filter(|s| {
                                    !s.is_empty()
                                        && !s.eq_ignore_ascii_case("system")
                                        && !s.contains('/')
                                })
                        {
                            expected_parent_id = Some(sender.to_string());
                        }
                        let duplicates_initial = !normalized_initial_prompt.is_empty()
                            && (normalize_prompt_needle(&parsed.content)
                                .starts_with(&normalized_initial_prompt)
                                || normalized_initial_prompt
                                    .starts_with(&normalize_prompt_needle(&parsed.content)));
                        if is_new && !is_trailing_running && !duplicates_initial {
                            emit_user_step(
                                &mut result.new_events,
                                &child_cmid,
                                step_idx_label,
                                &parsed.content,
                                result.latest_model.as_deref(),
                                step_ts,
                            );
                        }
                    }
                } else if let Some(parsed) = parsed {
                    if !parsed.is_task_notification {
                        // Follow-up message from parent or peer agent starts a new round.
                        delivered_to_parent_in_latest_round = false;
                        if is_new && !is_trailing_running && !parsed.content.is_empty() {
                            emit_user_step(
                                &mut result.new_events,
                                &child_cmid,
                                step_idx_label,
                                &parsed.content,
                                result.latest_model.as_deref(),
                                step_ts,
                            );
                        }
                    }
                } else {
                    delivered_to_parent_in_latest_round = false;
                }
            }
            "PLANNER_RESPONSE" => {
                // Drop any unmatched tool calls from a previous planner turn so a missing
                // GENERIC step can never shift subsequent tool outputs out of alignment.
                pending_tools.clear();
                planner_turn_disqualified = false;

                let planner_has_non_report_tool = step
                    .tool_calls
                    .iter()
                    .any(|tc| !matches!(tc.name.trim(), "send_message" | "update_steps"));
                let planner_has_send_message = step
                    .tool_calls
                    .iter()
                    .any(|tc| tc.name.trim() == "send_message");
                let planner_tool_calls_unhydrated =
                    step.truncated_fields.iter().any(|f| f == "tool_calls")
                        && full_map
                            .get(&step_idx_label)
                            .is_none_or(|full| full.tool_calls.is_empty());
                let planner_has_non_parent_send = step.tool_calls.iter().any(|tc| {
                    if tc.name.trim() != "send_message" {
                        return false;
                    }
                    let recipient = tc
                        .args
                        .get("Recipient")
                        .or_else(|| tc.args.get("recipient"))
                        .and_then(unwrap_agy_arg_string)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    match (recipient.as_deref(), expected_parent_id.as_deref()) {
                        (Some(rcpt), Some(parent_id)) => rcpt != parent_id,
                        _ => false,
                    }
                });
                if step_status_upper != "DONE"
                    || planner_has_non_report_tool
                    || planner_has_non_parent_send
                    || planner_tool_calls_unhydrated
                {
                    planner_turn_disqualified = true;
                    delivered_to_parent_in_latest_round = false;
                } else if planner_has_send_message {
                    delivered_to_parent_in_latest_round = false;
                }

                if let Some(model) = step
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    result.latest_model = Some(model.to_string());
                }

                if let Some(thinking) = step
                    .thinking
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    && is_new
                    && !is_trailing_running
                {
                    let stripped_thinking =
                        ads_contract::text_sanitize::strip_inline_image_data_urls(thinking);
                    let bounded = truncate_agy_chars(
                        stripped_thinking.as_ref(),
                        MAX_AGY_ASSISTANT_TEXT_CHARS,
                    );
                    result.new_events.push(AgyChildEvent {
                        event: json!({
                            "type": "thought",
                            "clientMessageId": child_cmid,
                            "delta": "",
                            "text": bounded,
                            "done": true,
                            "ts": step_ts,
                        }),
                        persist_history: Some(json!({
                            "role": "status",
                            "text": bounded,
                            "ts": step_ts,
                            "kind": "thought",
                        })),
                    });
                }

                for (tc_idx, tc) in step.tool_calls.iter().enumerate() {
                    let tool_name = tc.name.trim();
                    let step_id = format!("agy-step-{step_idx_label}-tc-{tc_idx}");
                    if tool_name == "send_message" {
                        let report_msg = tc
                            .args
                            .get("Message")
                            .or_else(|| tc.args.get("message"))
                            .and_then(unwrap_agy_arg_string)
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty());
                        if let Some(report) = report_msg.as_deref() {
                            let stripped_report =
                                ads_contract::text_sanitize::strip_inline_image_data_urls(report);
                            let bounded = truncate_agy_chars(
                                stripped_report.as_ref(),
                                MAX_AGY_ASSISTANT_TEXT_CHARS,
                            );
                            latest_send_message_report = Some(bounded.clone());
                            if is_new && !is_trailing_running {
                                let item_id =
                                    format!("{child_cmid}-send-{step_idx_label}-{tc_idx}");
                                result.new_events.push(AgyChildEvent {
                                    event: json!({
                                        "type": "assistant_item",
                                        "clientMessageId": child_cmid,
                                        "assistantItemId": item_id,
                                        "assistantItemText": bounded,
                                        "ts": step_ts,
                                    }),
                                    persist_history: Some(json!({
                                        "role": "ai",
                                        "text": bounded,
                                        "ts": step_ts,
                                    })),
                                });
                                result.new_events.push(AgyChildEvent {
                                    event: json!({
                                        "type": "phase_complete",
                                        "phase": "assistant",
                                        "ts": step_ts,
                                    }),
                                    persist_history: None,
                                });
                            }
                        }
                        let recipient = tc
                            .args
                            .get("Recipient")
                            .or_else(|| tc.args.get("recipient"))
                            .and_then(unwrap_agy_arg_string)
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty());
                        let has_hydrated_report = !planner_tool_calls_unhydrated
                            && report_msg
                                .as_deref()
                                .is_some_and(|msg| msg != "truncated...");
                        let send_message_track = if !planner_turn_disqualified
                            && has_hydrated_report
                            && let Some(parent_id) = expected_parent_id.as_deref()
                        {
                            match recipient.as_deref() {
                                Some(rcpt) if rcpt == parent_id => {
                                    SendMessageTrack::ExplicitParentRecipient
                                }
                                Some(_) => {
                                    planner_turn_disqualified = true;
                                    SendMessageTrack::DisqualifiedSendMessage
                                }
                                None => SendMessageTrack::AwaitingGenericConfirmation,
                            }
                        } else {
                            planner_turn_disqualified = true;
                            SendMessageTrack::DisqualifiedSendMessage
                        };
                        pending_tools.push_back(PendingToolCall {
                            step_id,
                            kind: "tool".to_string(),
                            title: "send_message".to_string(),
                            detail: None,
                            skip_generic_card: true,
                            send_message_track,
                            patch: None,
                        });
                        continue;
                    }

                    if tool_name == "update_steps" {
                        pending_tools.push_back(PendingToolCall {
                            step_id,
                            kind: "tool".to_string(),
                            title: "update_steps".to_string(),
                            detail: None,
                            skip_generic_card: true,
                            send_message_track: SendMessageTrack::NotSendMessage,
                            patch: None,
                        });
                        continue;
                    }

                    let pending = describe_agy_tool_call(&step_id, tool_name, &tc.args);
                    let running_key = format!("planner:{}:running", pending.step_id);
                    if is_trailing_running {
                        result.trailing_running_step_key = Some(running_key.clone());
                    }
                    let skip_dup_running =
                        is_trailing_running && last_running_step_key == Some(running_key.as_str());
                    if is_new && !skip_dup_running {
                        let mut cmd = Map::new();
                        cmd.insert("id".to_string(), json!(pending.step_id));
                        cmd.insert("identity".to_string(), json!(pending.step_id));
                        cmd.insert("kind".to_string(), json!(pending.kind));
                        cmd.insert("title".to_string(), json!(pending.title));
                        cmd.insert("command".to_string(), json!(pending.title));
                        cmd.insert("status".to_string(), json!("running"));
                        if let Some(detail) = pending.detail.as_deref() {
                            cmd.insert("detail".to_string(), json!(detail));
                        }
                        result.new_events.push(AgyChildEvent {
                            event: json!({
                                "type": "command",
                                "clientMessageId": child_cmid,
                                "eventId": format!("command:{subagent_id}:{}:running", pending.step_id),
                                "ts": step_ts,
                                "command": Value::Object(cmd),
                            }),
                            persist_history: None,
                        });
                    }
                    push_agy_card_step(
                        &mut result.card_steps,
                        &mut seen_card_step_ids,
                        &mut result.card_step_count,
                        &pending.step_id,
                        &pending.kind,
                        &pending.title,
                        "running",
                        None,
                    );
                    pending_tools.push_back(pending);
                }

                if let Some(content) = step
                    .content
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    let content_unhydrated = step.truncated_fields.iter().any(|f| f == "content")
                        && full_map
                            .get(&step_idx_label)
                            .and_then(|full| full.content.as_deref())
                            .map(str::trim)
                            .is_none_or(|c| c.is_empty() || c == "truncated...");
                    if step_status_upper == "DONE"
                        && step.tool_calls.is_empty()
                        && !planner_tool_calls_unhydrated
                        && !content_unhydrated
                        && !is_trailing_running
                    {
                        last_step_is_terminal_planner_reply = true;
                    }
                    let stripped_content =
                        ads_contract::text_sanitize::strip_inline_image_data_urls(content);
                    let bounded =
                        truncate_agy_chars(stripped_content.as_ref(), MAX_AGY_ASSISTANT_TEXT_CHARS);
                    let duplicates_send_message = latest_send_message_report
                        .as_deref()
                        .is_some_and(|report| report == bounded);
                    latest_assistant_content = Some(bounded.clone());
                    if is_new && !is_trailing_running && !duplicates_send_message {
                        let item_id = format!("{child_cmid}-ai-{step_idx_label}");
                        result.new_events.push(AgyChildEvent {
                            event: json!({
                                "type": "assistant_item",
                                "clientMessageId": child_cmid,
                                "assistantItemId": item_id,
                                "assistantItemText": bounded,
                                "ts": step_ts,
                            }),
                            persist_history: Some(json!({
                                "role": "ai",
                                "text": bounded,
                                "ts": step_ts,
                            })),
                        });
                        result.new_events.push(AgyChildEvent {
                            event: json!({
                                "type": "phase_complete",
                                "phase": "assistant",
                                "ts": step_ts,
                            }),
                            persist_history: None,
                        });
                    }
                }
            }
            "GENERIC" => {
                let raw_output = step.content.as_deref().unwrap_or("");
                let cleaned_output = clean_agy_generic_output(raw_output);
                let exit_code = extract_agy_exit_code(&cleaned_output);
                let step_status = if is_trailing_running {
                    "running"
                } else if step_status_upper == "ERROR"
                    || exit_code.is_some_and(|c| c != 0)
                    || cleaned_output.starts_with("Encountered error")
                {
                    "failed"
                } else if step_status_upper == "CANCELED" || step_status_upper == "CANCELLED" {
                    "cancelled"
                } else {
                    "completed"
                };

                if let Some(pending) = pending_tools.pop_front() {
                    if pending.skip_generic_card {
                        if pending.send_message_track != SendMessageTrack::NotSendMessage {
                            let confirmed = !planner_turn_disqualified
                                && pending.send_message_track
                                    != SendMessageTrack::DisqualifiedSendMessage
                                && !is_trailing_running
                                && step_status == "completed"
                                && step_status_upper == "DONE"
                                && expected_parent_id.as_deref().is_some_and(|parent_id| {
                                    generic_confirms_parent_send(
                                        &cleaned_output,
                                        parent_id,
                                        pending.send_message_track,
                                    )
                                });
                            if confirmed {
                                delivered_to_parent_in_latest_round = true;
                            } else {
                                planner_turn_disqualified = true;
                                delivered_to_parent_in_latest_round = false;
                            }
                        }
                        if is_new && !is_trailing_running {
                            persisted_until = persisted_until.max(pos_i64 + 1);
                        }
                        continue;
                    }
                    push_agy_card_step(
                        &mut result.card_steps,
                        &mut seen_card_step_ids,
                        &mut result.card_step_count,
                        &pending.step_id,
                        &pending.kind,
                        &pending.title,
                        step_status,
                        exit_code,
                    );
                    let running_key = format!(
                        "generic:{}:{}:{}",
                        pending.step_id,
                        step_status,
                        cleaned_output.len()
                    );
                    if is_trailing_running {
                        result.trailing_running_step_key = Some(running_key.clone());
                    }
                    let skip_dup_running =
                        is_trailing_running && last_running_step_key == Some(running_key.as_str());
                    if is_new && !skip_dup_running {
                        let stripped_output =
                            ads_contract::text_sanitize::strip_inline_image_data_urls(
                                &cleaned_output,
                            );
                        let bounded_output = (!stripped_output.is_empty()).then(|| {
                            truncate_agy_chars(stripped_output.as_ref(), MAX_AGY_TOOL_OUTPUT_CHARS)
                        });
                        let mut cmd = Map::new();
                        cmd.insert("id".to_string(), json!(pending.step_id));
                        cmd.insert("identity".to_string(), json!(pending.step_id));
                        cmd.insert("kind".to_string(), json!(pending.kind));
                        cmd.insert("title".to_string(), json!(pending.title));
                        cmd.insert("command".to_string(), json!(pending.title));
                        cmd.insert("status".to_string(), json!(step_status));
                        if let Some(detail) = pending.detail.as_deref() {
                            cmd.insert("detail".to_string(), json!(detail));
                        }
                        if let Some(code) = exit_code {
                            cmd.insert("exit_code".to_string(), json!(code));
                        }
                        if let Some(out) = bounded_output.as_deref() {
                            cmd.insert("output".to_string(), json!(out));
                        }
                        let command_value = bound_command_json_for_history(Value::Object(cmd));
                        let persist_history = (!is_trailing_running).then(|| {
                            json!({
                                "role": "status",
                                "text": command_value.to_string(),
                                "ts": step_ts,
                                "kind": "command",
                            })
                        });
                        result.new_events.push(AgyChildEvent {
                            event: json!({
                                "type": "command",
                                "clientMessageId": child_cmid,
                                "eventId": format!("command:{subagent_id}:{}:{step_status}", pending.step_id),
                                "ts": step_ts,
                                "command": command_value,
                            }),
                            persist_history,
                        });

                        if !is_trailing_running
                            && step_status == "completed"
                            && let Some(patch_value) = pending.patch
                        {
                            let bounded_patch = bound_patch_json_for_history(patch_value);
                            result.new_events.push(AgyChildEvent {
                                event: json!({
                                    "type": "patch",
                                    "clientMessageId": child_cmid,
                                    "eventId": format!("patch:{subagent_id}:{}", pending.step_id),
                                    "ts": step_ts,
                                    "patch": bounded_patch,
                                }),
                                persist_history: Some(json!({
                                    "role": "status",
                                    "text": bounded_patch.to_string(),
                                    "ts": step_ts,
                                    "kind": "file_change",
                                })),
                            });
                        }
                    }
                }
            }
            "CHECKPOINT" => {
                // Internal compaction checkpoints are not user/assistant transcript turns.
            }
            _ => {}
        }

        if is_new && !is_trailing_running {
            persisted_until = persisted_until.max(pos_i64 + 1);
        }
    }

    result.new_ingested_step_count = persisted_until;

    // Active tool summary while running (for live card preview).
    result.active_step_summary = pending_tools
        .iter()
        .rev()
        .find(|tc| !tc.skip_generic_card)
        .map(|tc| format!("{}…", truncate_agy_chars(&tc.title, 120)))
        .or_else(|| {
            result.card_steps.iter().rev().find_map(|step| {
                let title = step.get("title").and_then(Value::as_str)?;
                let status = step.get("status").and_then(Value::as_str)?;
                (status == "running").then(|| format!("{}…", truncate_agy_chars(title, 120)))
            })
        });

    // Prefer the formal `send_message` report over a brief post-send wrap-up acknowledgement.
    let chosen_output = match (
        latest_send_message_report.as_deref(),
        latest_assistant_content.as_deref(),
    ) {
        (Some(report), Some(content)) => {
            if report.len() >= content.len() {
                Some(report.to_string())
            } else {
                Some(content.to_string())
            }
        }
        (Some(report), None) => Some(report.to_string()),
        (None, Some(content)) => Some(content.to_string()),
        (None, None) => None,
    };
    result.card_summary = chosen_output
        .as_deref()
        .and_then(build_subagent_card_summary);
    result.final_output = chosen_output;

    // Determine terminal status from `conversation_summaries.db`.
    if !deferred_for_full_hydration && let Some(row) = summary_row.as_ref() {
        let upper = row.status.trim().to_ascii_uppercase();
        let transcript_lagging_summary = row.step_count > result.total_step_count;
        let short_step_count_honored = options.allow_short_step_count_finalize
            && options
                .confirmed_short_step_count
                .is_none_or(|expected| expected == result.total_step_count);
        let idle_confirmation_honored = options.allow_idle_confirmation_finalize
            && options
                .confirmed_idle_step_count
                .is_none_or(|expected| expected == result.total_step_count);
        let transcript_has_delivered_parent_report = delivered_to_parent_in_latest_round
            && pending_tools.is_empty()
            && !last_step_is_system_message
            && result.final_output.is_some()
            && result.new_ingested_step_count >= result.total_step_count;
        let transcript_has_terminal_completion = pending_tools.is_empty()
            && !last_step_is_system_message
            && result.final_output.is_some()
            && result.new_ingested_step_count >= result.total_step_count
            && (delivered_to_parent_in_latest_round || last_step_is_terminal_planner_reply);
        // When an AGY child subagent has already delivered its latest-round `send_message`
        // report to the parent and its planner is `CASCADE_RUN_STATUS_IDLE`, an orphaned
        // background task (keeping `not_fully_idle = true`) must not leave `subagent_sessions`
        // stuck in `running` and starve the parent's `PostOutputSilence` watchdog—unless the
        // subagent still has active nested descendant subagents in `conversation_summaries.db`.
        let idle_with_delivered_parent_report = upper == "CASCADE_RUN_STATUS_IDLE"
            && row.not_fully_idle
            && !summary_step_count_behind
            && transcript_has_delivered_parent_report
            && !has_active_descendant;
        // Gate flush-lag grace across every terminal-idle path that can finalize, including
        // `!row.not_fully_idle` rows whose `last_modified_ms` lags behind the latest step, so
        // unflushed trailing steps are never dropped on the first tick.
        let summary_can_flush_lag = summary_is_terminal_idle
            || idle_with_delivered_parent_report
            || (upper == "CASCADE_RUN_STATUS_IDLE"
                && !row.not_fully_idle
                && !has_active_descendant);
        if summary_can_flush_lag && transcript_lagging_summary && !short_step_count_honored {
            result.awaiting_transcript_flush = true;
        } else {
            let all_known_steps_ingested =
                row.step_count <= 0 || result.new_ingested_step_count >= result.total_step_count;
            if upper.contains("ERROR") || upper.contains("FAILED") {
                result.terminal_status = Some("failed");
            } else if upper.contains("CANCEL") {
                result.terminal_status = Some("cancelled");
            } else if row.killed {
                if result.final_output.is_some() && all_known_steps_ingested {
                    result.terminal_status = Some("completed");
                } else {
                    result.terminal_status = Some("cancelled");
                }
            } else if upper == "CASCADE_RUN_STATUS_IDLE"
                && all_known_steps_ingested
                && !has_active_descendant
            {
                if summary_step_count_behind {
                    // `conversation_summaries.db` is strictly behind `transcript.jsonl`
                    // (for example, overwritten by a concurrent sibling `agy acp` process's
                    // startup reconciliation). Never finalize an unfinished transcript from a
                    // stale row; only allow quiet-confirmed completion when the transcript itself
                    // already has a confirmed terminal completion.
                    if (!row.not_fully_idle && transcript_has_terminal_completion)
                        || (row.not_fully_idle && transcript_has_delivered_parent_report)
                    {
                        if idle_confirmation_honored {
                            result.terminal_status = Some("completed");
                        } else {
                            result.awaiting_idle_confirmation = true;
                        }
                    }
                } else if row.not_fully_idle {
                    if idle_with_delivered_parent_report {
                        result.terminal_status = Some("completed");
                    }
                } else if row.step_count > 0 || result.final_output.is_some() {
                    if transcript_has_terminal_completion {
                        if summary_timestamp_behind {
                            if idle_confirmation_honored {
                                result.terminal_status = Some("completed");
                            } else {
                                result.awaiting_idle_confirmation = true;
                            }
                        } else {
                            result.terminal_status = Some("completed");
                        }
                    } else if !summary_timestamp_behind {
                        // Same-step `IDLE` with no terminal output (either a same-step sibling
                        // overwrite race or a genuinely aborted output-less child): hold for
                        // quiet-stability confirmation before finalizing.
                        if idle_confirmation_honored {
                            result.terminal_status = Some("completed");
                        } else {
                            result.awaiting_idle_confirmation = true;
                        }
                    }
                }
            }
        }
    }

    let _ = child_session_id;
    result
}

/// Ensures serialized JSON for a child `command` history entry stays strictly below
/// `HistoryStore`'s 64 KiB UTF-16 truncation limit so `JSON.parse` never sees broken JSON.
pub fn bound_command_json_for_history(value: Value) -> Value {
    let mut value = ads_contract::text_sanitize::strip_inline_image_data_urls_in_json(value);
    if value.to_string().encode_utf16().count() <= MAX_HISTORY_JSON_UTF16_UNITS {
        return value;
    }
    if let Some(obj) = value.as_object_mut() {
        for field in ["output", "detail"] {
            for limit in [16_000usize, 8_000, 2_000, 512] {
                if let Some(text) = obj.get(field).and_then(Value::as_str)
                    && text.chars().count() > limit
                {
                    obj.insert(
                        field.to_string(),
                        json!(format!(
                            "{}\n… [output truncated for storage]",
                            truncate_agy_chars(text, limit)
                        )),
                    );
                }
                if Value::Object(obj.clone())
                    .to_string()
                    .encode_utf16()
                    .count()
                    <= MAX_HISTORY_JSON_UTF16_UNITS
                {
                    return Value::Object(obj.clone());
                }
            }
        }
    }
    value
}

/// Ensures serialized JSON for a child `file_change` (`patch`) history entry stays strictly
/// below `HistoryStore`'s 64 KiB UTF-16 truncation limit without corrupting JSON syntax.
pub fn bound_patch_json_for_history(value: Value) -> Value {
    let mut value = ads_contract::text_sanitize::strip_inline_image_data_urls_in_json(value);
    if value.to_string().encode_utf16().count() <= MAX_HISTORY_JSON_UTF16_UNITS {
        return value;
    }
    if let Some(obj) = value.as_object_mut() {
        for limit in [20_000usize, 8_000, 2_000, 512] {
            if let Some(diff) = obj.get("diff").and_then(Value::as_str)
                && diff.chars().count() > limit
            {
                obj.insert(
                    "diff".to_string(),
                    json!(format!(
                        "{}\n… [diff truncated for storage]",
                        truncate_agy_chars(diff, limit)
                    )),
                );
                obj.insert("truncated".to_string(), json!(true));
            }
            if Value::Object(obj.clone())
                .to_string()
                .encode_utf16()
                .count()
                <= MAX_HISTORY_JSON_UTF16_UNITS
            {
                return Value::Object(obj.clone());
            }
        }
    }
    value
}

fn emit_user_step(
    events: &mut Vec<AgyChildEvent>,
    child_cmid: &str,
    step_idx: i64,
    text: &str,
    model: Option<&str>,
    ts: i64,
) {
    // Use a per-step client_message_id so multi-turn follow-up prompts never collide with
    // `idx_history_entries_client_message_id` and get silently dropped by `INSERT OR IGNORE`.
    let step_cmid = format!("{child_cmid}:step:{step_idx}");
    let history_kind = build_client_message_history_kind(
        &step_cmid,
        Some(&PromptExecutionMetadata {
            model: model.map(str::to_string),
            origin: Some("subagent".to_string()),
            turn_started_at: Some(ts),
            ..PromptExecutionMetadata::default()
        }),
    );
    events.push(AgyChildEvent {
        event: json!({
            "type": "user",
            "clientMessageId": step_cmid,
            "text": text,
            "ts": ts,
            "eventId": format!("user:{child_cmid}:step-{step_idx}"),
            "kind": history_kind,
        }),
        persist_history: Some(json!({
            "role": "user",
            "text": text,
            "ts": ts,
            "kind": history_kind,
        })),
    });
}

fn describe_agy_tool_call(
    step_id: &str,
    tool_name: &str,
    args: &Map<String, Value>,
) -> PendingToolCall {
    let arg = |keys: &[&str]| -> Option<String> {
        keys.iter()
            .find_map(|k| args.get(*k).and_then(unwrap_agy_arg_string))
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let lower = tool_name.to_ascii_lowercase();
    let kind = match lower.as_str() {
        "read_file" | "list_dir" | "view_file" | "view_file_outline" | "view_code_item" => "read",
        "grep_search" | "find_by_name" | "search_web" => "search",
        "edit_file" | "write_file" | "replace_file_content" | "multi_replace_file_content" => {
            "edit"
        }
        "run_command" => "command",
        _ => "tool",
    };

    let (title, detail, patch) = match lower.as_str() {
        "schedule" => {
            let formatted = crate::drivers::agy::format_agy_schedule_tool(args);
            (formatted.title, formatted.detail, None)
        }
        "manage_task" => {
            let formatted = crate::drivers::agy::format_agy_manage_task_tool(args);
            (formatted.title, formatted.detail, None)
        }
        "run_command" => {
            let cmd = arg(&["CommandLine", "command_line", "command"]);
            let summary = arg(&["toolSummary", "summary"]);
            let title = summary
                .clone()
                .or_else(|| {
                    cmd.as_deref()
                        .and_then(|c| c.lines().next())
                        .map(|l| truncate_agy_chars(l, 140))
                })
                .unwrap_or_else(|| "run_command".to_string());
            let detail = cmd.filter(|c| c != &title);
            (title, detail, None)
        }
        "read_file" => {
            let path = arg(&["Path", "path", "AbsolutePath"]);
            let start = arg(&["StartLine", "start_line"]);
            let end = arg(&["EndLine", "end_line"]);
            let short = path
                .as_deref()
                .and_then(|p| Path::new(p).file_name().and_then(|n| n.to_str()))
                .unwrap_or("file");
            let range = match (start.as_deref(), end.as_deref()) {
                (Some(s), Some(e)) => format!(" (L{s}-L{e})"),
                (Some(s), None) => format!(" (L{s}+)"),
                _ => String::new(),
            };
            (format!("Read {short}{range}"), path, None)
        }
        "edit_file" | "write_file" => {
            let path = arg(&["Path", "path", "TargetFile"]);
            let short = path
                .as_deref()
                .and_then(|p| Path::new(p).file_name().and_then(|n| n.to_str()))
                .unwrap_or("file");
            let patch_val = if lower == "edit_file" {
                let target = arg(&["Target", "target"]).unwrap_or_default();
                let replacement = arg(&["Replacement", "replacement"]).unwrap_or_default();
                if !target.is_empty() || !replacement.is_empty() {
                    let p = path.as_deref().unwrap_or(short);
                    let diff = build_unified_diff_section(p, &target, &replacement);
                    (!diff.is_empty()).then(|| {
                        json!({
                            "files": [{ "path": p, "kind": "update" }],
                            "diff": diff,
                            "truncated": false,
                        })
                    })
                } else {
                    None
                }
            } else {
                None
            };
            let verb = if lower == "write_file" {
                "Write"
            } else {
                "Edit"
            };
            (format!("{verb} {short}"), path, patch_val)
        }
        "grep_search" | "find_by_name" | "search_web" => {
            let q = arg(&["Query", "query", "Pattern", "pattern"]);
            let title = match q.as_deref() {
                Some(q) => format!("{tool_name}: {}", truncate_agy_chars(q, 100)),
                None => tool_name.to_string(),
            };
            (title, arg(&["SearchPath", "Path", "path"]), None)
        }
        _ => {
            let summary = arg(&["toolSummary", "Action", "Path", "Role"]);
            let title = match summary.as_deref() {
                Some(s) => format!("{tool_name}: {}", truncate_agy_chars(s, 100)),
                None => tool_name.to_string(),
            };
            (title, None, None)
        }
    };

    PendingToolCall {
        step_id: step_id.to_string(),
        kind: kind.to_string(),
        title,
        detail,
        skip_generic_card: false,
        send_message_track: SendMessageTrack::NotSendMessage,
        patch,
    }
}

fn generic_confirms_parent_send(
    cleaned_output: &str,
    expected_parent_id: &str,
    send_track: SendMessageTrack,
) -> bool {
    let expected_marker = format!("Message sent to \"{expected_parent_id}\"");
    match send_track {
        SendMessageTrack::NotSendMessage | SendMessageTrack::DisqualifiedSendMessage => false,
        SendMessageTrack::AwaitingGenericConfirmation => cleaned_output.contains(&expected_marker),
        SendMessageTrack::ExplicitParentRecipient => {
            if cleaned_output.contains("Message sent to \"") {
                cleaned_output.contains(&expected_marker)
            } else {
                true
            }
        }
    }
}

fn unwrap_agy_arg_string(value: &Value) -> Option<String> {
    match value {
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
                if let Ok(unquoted) = serde_json::from_str::<String>(trimmed) {
                    return Some(unquoted);
                }
            }
            Some(raw.clone())
        }
        Value::Number(num) => Some(num.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn unwrap_user_request(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(start) = trimmed.rfind("<USER_REQUEST>") {
        let after = &trimmed[start + "<USER_REQUEST>".len()..];
        if let Some(end) = after.find("</USER_REQUEST>") {
            return after[..end].trim().to_string();
        }
        return after.trim().to_string();
    }
    trimmed.to_string()
}

fn parse_agy_system_message(raw: &str) -> Option<ParsedSystemMessage> {
    let inner = if let Some(start) = raw.find("<SYSTEM_MESSAGE>\n[Message]") {
        let after = &raw[start + "<SYSTEM_MESSAGE>".len()..];
        match after.rfind("</SYSTEM_MESSAGE>") {
            Some(end) => after[..end].trim(),
            None => after.trim(),
        }
    } else if let Some(start) = raw.find("\n<SYSTEM_MESSAGE>\n") {
        let after = &raw[start + "\n<SYSTEM_MESSAGE>\n".len()..];
        match after.rfind("</SYSTEM_MESSAGE>") {
            Some(end) => after[..end].trim(),
            None => after.trim(),
        }
    } else if let Some(after) = raw.trim_start().strip_prefix("<SYSTEM_MESSAGE>") {
        match after.rfind("</SYSTEM_MESSAGE>") {
            Some(end) => after[..end].trim(),
            None => after.trim(),
        }
    } else {
        raw.trim()
    };
    if inner.is_empty() {
        return None;
    }
    if let Some(after_msg) = inner.strip_prefix("[Message]") {
        let sender = after_msg.find("sender=").map(|pos| {
            after_msg[pos + "sender=".len()..]
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim()
                .to_string()
        });
        let content = if let Some(pos) = after_msg.find("content=") {
            after_msg[pos + "content=".len()..].trim().to_string()
        } else {
            after_msg.trim().to_string()
        };
        let is_task_notification = sender.as_deref().is_some_and(|s| s.contains("/task-"))
            || content.starts_with("Task id \"");
        return Some(ParsedSystemMessage {
            sender,
            content,
            is_task_notification,
        });
    }
    Some(ParsedSystemMessage {
        sender: None,
        content: inner.to_string(),
        is_task_notification: inner.starts_with("Task id \""),
    })
}

fn clean_agy_generic_output(raw: &str) -> String {
    let mut lines: Vec<&str> = Vec::new();
    let mut skipping_header = true;
    for line in raw.lines() {
        let trimmed = line.trim();
        if skipping_header {
            if trimmed.is_empty()
                || trimmed.starts_with("Created At:")
                || trimmed.starts_with("Completed At:")
            {
                continue;
            }
            skipping_header = false;
        }
        lines.push(line);
    }
    lines.join("\n").trim().to_string()
}

fn extract_agy_exit_code(cleaned_output: &str) -> Option<i64> {
    for line in cleaned_output.lines().take(5) {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Command exited with code ") {
            let num_str = rest.trim_end_matches('.');
            if let Ok(code) = num_str.trim().parse::<i64>() {
                return Some(code);
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn push_agy_card_step(
    steps: &mut Vec<Value>,
    seen_step_ids: &mut HashSet<String>,
    card_step_count: &mut usize,
    step_id: &str,
    kind: &str,
    title: &str,
    status: &str,
    exit_code: Option<i64>,
) {
    if !step_id.is_empty() && seen_step_ids.insert(step_id.to_string()) {
        *card_step_count += 1;
    }
    let mut entry = Map::new();
    entry.insert("id".to_string(), json!(step_id));
    entry.insert("kind".to_string(), json!(kind));
    entry.insert("title".to_string(), json!(truncate_agy_chars(title, 160)));
    entry.insert("status".to_string(), json!(status));
    if let Some(code) = exit_code {
        entry.insert("exitCode".to_string(), json!(code));
    }
    let val = Value::Object(entry);
    if let Some(existing) = steps
        .iter_mut()
        .find(|item| item.get("id").and_then(Value::as_str) == Some(step_id))
    {
        *existing = val;
        *card_step_count = (*card_step_count).max(steps.len());
        return;
    }
    steps.push(val);
    if steps.len() > MAX_AGY_CARD_STEPS {
        let excess = steps.len() - MAX_AGY_CARD_STEPS;
        steps.drain(0..excess);
    }
    *card_step_count = (*card_step_count).max(steps.len());
}

fn truncate_agy_chars(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn create_summary_db(acp_dir: &Path) -> Connection {
        let conn = Connection::open(acp_dir.join("conversation_summaries.db")).expect("open db");
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id text PRIMARY KEY,
                title text NOT NULL DEFAULT '',
                preview text NOT NULL DEFAULT '',
                step_count integer NOT NULL DEFAULT 0,
                last_modified_time datetime NOT NULL,
                workspace_uris text NOT NULL DEFAULT '',
                status text NOT NULL DEFAULT '',
                source text NOT NULL DEFAULT '',
                project_id text NOT NULL DEFAULT '',
                agent_name text NOT NULL DEFAULT '',
                parent_conversation_id text NOT NULL DEFAULT '',
                nesting_depth integer NOT NULL DEFAULT 0,
                battle_id text NOT NULL DEFAULT '',
                winning_conversation_id text NOT NULL DEFAULT '',
                not_fully_idle numeric NOT NULL DEFAULT false,
                killed numeric NOT NULL DEFAULT false,
                last_user_input_time datetime NOT NULL DEFAULT '',
                last_user_input_step_index integer NOT NULL DEFAULT -1,
                app_data_dir text NOT NULL DEFAULT '',
                raw_summary blob,
                group_id text NOT NULL DEFAULT ''
            );",
        )
        .expect("schema");
        conn
    }

    #[test]
    fn parses_rfc3339_and_sqlite_utc_timestamps() {
        assert_eq!(
            parse_agy_timestamp_ms("2026-12-01T04:43:17Z"),
            Some(1_796_100_197_000)
        );
        assert_eq!(
            parse_agy_timestamp_ms("2026-12-01 04:45:22.824472884+00:00"),
            Some(1_796_100_322_824)
        );
        assert_eq!(
            parse_agy_timestamp_ms("2026-12-01T12:43:17+08:00"),
            Some(1_796_100_197_000)
        );
    }

    #[test]
    fn discovers_and_syncs_full_agy_child_transcript_with_truncated_send_message_hydration() {
        let dir = tempdir().expect("tempdir");
        let acp_dir = dir.path().join("antigravity-acp");
        let child_id = "child-conv-797";
        let parent_id = "parent-conv-797";
        let logs_dir = acp_dir
            .join("brain")
            .join(child_id)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs_dir).expect("mkdir");

        let conn = create_summary_db(&acp_dir);
        conn.execute(
            "INSERT INTO conversation_summaries (
                conversation_id, status, agent_name, parent_conversation_id,
                not_fully_idle, killed, step_count, last_modified_time
             ) VALUES (?1, 'CASCADE_RUN_STATUS_IDLE', 'research', ?2, 0, 0, 5, '2026-12-01 04:45:18.000+00:00')",
            params![child_id, parent_id],
        )
        .expect("insert summary");

        let prompt = "Perform an independent read-only review of PR #797.";
        let compact_lines = [
            json!({
                "step_index": 0,
                "source": "SYSTEM",
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "created_at": "2026-12-01T04:43:17Z",
                "content": format!("The following is a <SYSTEM_MESSAGE>\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-01T04:43:17Z sender={parent_id} priority=MESSAGE_PRIORITY_HIGH content={prompt}\n</SYSTEM_MESSAGE>")
            }),
            json!({
                "step_index": 1,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-01T04:43:19Z",
                "model": "gemini-4-hydrogen-high",
                "thinking": "Checking cookie extraction first.",
                "tool_calls": [{
                    "name": "run_command",
                    "args": {
                        "CommandLine": "\"git diff dev..HEAD\"",
                        "toolSummary": "\"Inspect PR diff\""
                    }
                }]
            }),
            json!({
                "step_index": 2,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-01T04:43:21Z",
                "content": "Created At: 2026-12-01T12:43:21+08:00\nCompleted At: 2026-12-01T12:43:23+08:00\nCommand exited with code 0.\n\nCommand output:\n+fn client_ip() {}"
            }),
            json!({
                "step_index": 3,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-01T04:45:17Z",
                "model": "gemini-4-hydrogen-high",
                "thinking": "truncated...",
                "tool_calls": [{
                    "name": "send_message",
                    "args": { "Message": "truncated..." }
                }],
                "truncated_fields": ["thinking", "tool_calls"]
            }),
            json!({
                "step_index": 4,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-01T04:45:18Z",
                "content": "Created At: ...\nMessage sent to \"parent-conv-797\"."
            }),
        ];
        let full_report = "## Review Verdict: **PASS**\n\nAll security boundaries verified.\nNo blocking issues found.";
        let mut full_lines = compact_lines.clone();
        full_lines[3] = json!({
            "step_index": 3,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-01T04:45:17Z",
            "model": "gemini-4-hydrogen-high",
            "thinking": "Full deep reasoning about CIDR canonicalization and trusted proxy headers.",
            "tool_calls": [{
                "name": "send_message",
                "args": {
                    "Message": full_report,
                    "Recipient": parent_id
                }
            }]
        });

        let transcript_path = logs_dir.join("transcript.jsonl");
        let full_path = logs_dir.join("transcript_full.jsonl");
        fs::write(
            &transcript_path,
            compact_lines
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .expect("write compact");
        fs::write(
            &full_path,
            full_lines
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .expect("write full");

        let started_ms = parse_agy_timestamp_ms("2026-12-01T04:43:15Z").unwrap();
        let discovered = discover_agy_child_transcript(
            None,
            None,
            Some(parent_id),
            None,
            prompt,
            "research",
            Some("PR Clean-Room Reviewer"),
            started_ms,
            std::slice::from_ref(&acp_dir),
            &HashSet::new(),
        )
        .expect("discover via summaries db");
        assert_eq!(discovered.upstream_conversation_id, child_id);
        assert_eq!(
            discovered.transcript_path,
            fs::canonicalize(&transcript_path).expect("canon transcript")
        );

        let synced = sync_agy_transcript(
            &transcript_path,
            Some(&acp_dir),
            Some(child_id),
            "sub-797",
            "subagent-797",
            prompt,
            0,
            None,
            false,
        );
        assert_eq!(synced.new_ingested_step_count, 5);
        assert_eq!(
            synced.latest_model.as_deref(),
            Some("gemini-4-hydrogen-high")
        );
        assert_eq!(synced.terminal_status, Some("completed"));
        assert_eq!(synced.final_output.as_deref(), Some(full_report));
        assert!(
            synced
                .card_summary
                .as_deref()
                .is_some_and(|s| s.contains("Review Verdict: PASS"))
        );

        let thoughts: Vec<&str> = synced
            .new_events
            .iter()
            .filter(|e| e.event["type"] == "thought")
            .filter_map(|e| e.event["text"].as_str())
            .collect();
        assert_eq!(thoughts.len(), 2);
        assert!(thoughts[1].contains("CIDR canonicalization"));

        let commands: Vec<&Value> = synced
            .new_events
            .iter()
            .filter(|e| e.event["type"] == "command" && e.persist_history.is_some())
            .map(|e| &e.event["command"])
            .collect();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0]["title"], "Inspect PR diff");
        assert_eq!(commands[0]["exit_code"], 0);
        assert!(
            commands[0]["output"]
                .as_str()
                .is_some_and(|o| o.contains("+fn client_ip() {}"))
        );

        let ai_items: Vec<&str> = synced
            .new_events
            .iter()
            .filter(|e| e.event["type"] == "assistant_item")
            .filter_map(|e| e.event["assistantItemText"].as_str())
            .collect();
        assert_eq!(ai_items, vec![full_report]);

        // Re-syncing from ingested_step_count = 5 produces zero duplicate events (idempotent).
        let resynced = sync_agy_transcript(
            &transcript_path,
            Some(&acp_dir),
            Some(child_id),
            "sub-797",
            "subagent-797",
            prompt,
            5,
            None,
            false,
        );
        assert!(resynced.new_events.is_empty());
        assert_eq!(resynced.new_ingested_step_count, 5);
    }

    #[test]
    fn enforces_path_confinement_short_prompt_guard_tz5_and_json_size_limits() {
        // 1. Runtime ID matching for both default and isolated AGY accounts (including non-ASCII safety).
        assert!(is_agy_runtime_id(Some("agy")));
        assert!(is_agy_runtime_id(Some("AGY:work")));
        assert!(!is_agy_runtime_id(Some("agy:")));
        assert!(!is_agy_runtime_id(Some("codex")));
        assert!(!is_agy_runtime_id(Some("\u{00E9}\u{00E9}\u{00E9}test")));
        assert_eq!(
            agy_account_id_from_runtime_id(Some("agy:work")),
            Some("work")
        );
        assert_eq!(agy_account_id_from_runtime_id(Some("agy")), None);
        assert_eq!(
            agy_account_id_from_runtime_id(Some("\u{2603}\u{2603}runtime")),
            None
        );

        // 2. 5-char compact timezone offset (+0800) matches +08:00.
        assert_eq!(
            parse_agy_timestamp_ms("2026-12-01T12:43:17+0800"),
            parse_agy_timestamp_ms("2026-12-01T04:43:17Z")
        );

        // 3. Path traversal conversation IDs and out-of-root explicit transcript paths are rejected.
        let dir = tempfile::tempdir().expect("temp dir");
        let allowed_root = dir.path().join("allowed-acp");
        let outside_root = dir.path().join("other-account-acp");
        fs::create_dir_all(&allowed_root).expect("allowed");
        let outside_logs = outside_root
            .join("brain")
            .join("secret-conv")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&outside_logs).expect("outside logs");
        let outside_transcript = outside_logs.join("transcript.jsonl");
        fs::write(&outside_transcript, "{}\n").expect("write outside");

        assert!(agy_transcript_path_for(&allowed_root, "../secret").is_none());
        assert!(agy_transcript_path_for(&allowed_root, "a/b").is_none());
        assert!(
            discover_agy_child_transcript(
                Some(outside_transcript.to_str().unwrap()),
                Some("secret-conv"),
                None,
                None,
                "Review PR #797 security boundaries thoroughly.",
                "research",
                None,
                0,
                std::slice::from_ref(&allowed_root),
                &HashSet::new(),
            )
            .is_none(),
            "explicit transcript path outside allowed data_dirs must be rejected"
        );

        #[cfg(unix)]
        {
            let allowed_logs = allowed_root
                .join("brain")
                .join("legit-conv")
                .join(".system_generated")
                .join("logs");
            fs::create_dir_all(&allowed_logs).expect("allowed logs");
            let non_transcript = allowed_logs.join("secret.json");
            fs::write(&non_transcript, "{\"secret\":true}\n").expect("write secret");
            let symlink_transcript = allowed_logs.join("transcript.jsonl");
            std::os::unix::fs::symlink(&non_transcript, &symlink_transcript)
                .expect("create symlink");
            assert!(
                discover_agy_child_transcript(
                    Some(symlink_transcript.to_str().unwrap()),
                    Some("legit-conv"),
                    None,
                    None,
                    "Review PR #797 security boundaries thoroughly.",
                    "research",
                    None,
                    0,
                    std::slice::from_ref(&allowed_root),
                    &HashSet::new(),
                )
                .is_none(),
                "symlink pointing to a non-transcript file inside allowed root must be rejected"
            );
        }

        // 4. Short ambiguous prompts cannot match cross-tenant conversations.
        assert!(!prompt_strings_match("Review PR #797 security", "R"));
        assert!(!prompt_strings_match("Review PR #797 security", "Review"));
        assert!(prompt_strings_match(
            "Review PR #797 security boundaries thoroughly",
            "Review PR #797 security boundaries"
        ));

        // 5. Oversized command & patch payloads stay valid JSON strictly under 64 KiB UTF-16.
        let huge = "x".repeat(120_000);
        let bounded_cmd = bound_command_json_for_history(json!({
            "id": "cmd-1",
            "title": "dump",
            "output": huge,
        }));
        let serialized_cmd = bounded_cmd.to_string();
        assert!(serialized_cmd.encode_utf16().count() <= MAX_HISTORY_JSON_UTF16_UNITS);
        assert!(serde_json::from_str::<Value>(&serialized_cmd).is_ok());

        let bounded_patch = bound_patch_json_for_history(json!({
            "files": [{ "path": "a.rs", "added": 1000, "removed": 0 }],
            "diff": "y".repeat(120_000),
        }));
        let serialized_patch = bounded_patch.to_string();
        assert!(serialized_patch.encode_utf16().count() <= MAX_HISTORY_JSON_UTF16_UNITS);
        assert!(serde_json::from_str::<Value>(&serialized_patch).is_ok());
    }

    #[test]
    fn formats_schedule_and_manage_task_steps_as_tools_with_parameters() {
        let mut sched_args = Map::new();
        sched_args.insert("DurationSeconds".to_string(), json!("90"));
        sched_args.insert("TimerCondition".to_string(), json!("\"any\""));
        sched_args.insert("Prompt".to_string(), json!("\"Check test status\""));
        let sched = describe_agy_tool_call("step-1", "schedule", &sched_args);
        assert_eq!(sched.kind, "tool");
        assert_eq!(sched.title, "Schedule timer (1m30s)");
        assert!(sched.detail.as_deref().is_some_and(
            |d| d.contains("Condition: any") && d.contains("Prompt: Check test status")
        ));

        let mut cron_args = Map::new();
        cron_args.insert("CronExpression".to_string(), json!("\"*/10 * * * *\""));
        cron_args.insert("IsDaemon".to_string(), json!("true"));
        cron_args.insert("MaxIterations".to_string(), json!(5));
        let cron = describe_agy_tool_call("step-2", "schedule", &cron_args);
        assert_eq!(cron.kind, "tool");
        assert_eq!(cron.title, "Schedule daemon cron (*/10 * * * *)");
        assert_eq!(cron.detail.as_deref(), Some("Max iterations: 5"));

        let mut mt_status_args = Map::new();
        mt_status_args.insert("Action".to_string(), json!("\"status\""));
        mt_status_args.insert("TaskId".to_string(), json!("\"task-42\""));
        let mt_status = describe_agy_tool_call("step-3", "manage_task", &mt_status_args);
        assert_eq!(mt_status.kind, "tool");
        assert_eq!(mt_status.title, "Manage task: status (task-42)");
        assert!(mt_status.detail.is_none());

        let mut mt_input_args = Map::new();
        mt_input_args.insert("Action".to_string(), json!("\"send_input\""));
        mt_input_args.insert("TaskId".to_string(), json!("\"task-42\""));
        mt_input_args.insert("Input".to_string(), json!("\"yes\\n\""));
        let mt_input = describe_agy_tool_call("step-4", "manage_task", &mt_input_args);
        assert_eq!(mt_input.kind, "tool");
        assert_eq!(mt_input.title, "Manage task: send_input (task-42)");
        assert_eq!(mt_input.detail.as_deref(), Some("Input: yes"));
    }

    #[test]
    fn tracks_true_card_step_count_beyond_64_while_bounding_card_steps() {
        let dir = tempdir().expect("tempdir");
        let acp_dir = dir.path().join("antigravity-acp");
        let conv_id = "conv-80-steps";
        let transcript = agy_transcript_path_for(&acp_dir, conv_id).expect("path");
        fs::create_dir_all(transcript.parent().expect("logs dir")).expect("mkdir");

        let mut lines: Vec<String> = Vec::new();
        lines.push(
            json!({
                "step_index": 0,
                "type": "USER_INPUT",
                "status": "DONE",
                "created_at": "2026-12-07T08:00:00Z",
                "content": "Inspect 80 files"
            })
            .to_string(),
        );
        let mut step_index = 1i64;
        for idx in 0..80usize {
            lines.push(
                json!({
                    "step_index": step_index,
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-12-07T08:00:01Z",
                    "model": "gemini-3-pro",
                    "tool_calls": [
                        {
                            "name": "read_file",
                            "args": { "Path": format!("/tmp/file_{idx}.rs") }
                        }
                    ]
                })
                .to_string(),
            );
            step_index += 1;
            lines.push(
                json!({
                    "step_index": step_index,
                    "type": "GENERIC",
                    "status": "DONE",
                    "created_at": "2026-12-07T08:00:02Z",
                    "content": "ok"
                })
                .to_string(),
            );
            step_index += 1;
        }
        fs::write(&transcript, format!("{}\n", lines.join("\n"))).expect("write transcript");

        let synced = sync_agy_transcript(
            &transcript,
            Some(&acp_dir),
            Some(conv_id),
            "sub-80",
            "subagent-80",
            "Inspect 80 files",
            0,
            None,
            false,
        );

        assert_eq!(synced.card_steps.len(), MAX_AGY_CARD_STEPS);
        assert_eq!(synced.card_step_count, 80);
        assert_eq!(
            synced
                .card_steps
                .last()
                .and_then(|s| s.get("title"))
                .and_then(Value::as_str),
            Some("Read file_79.rs")
        );
    }

    #[test]
    fn discovers_child_with_role_title_split_head_truncated_and_legacy_tail_truncated_prompts() {
        use crate::driver::AcpDriver;
        use crate::drivers::{AgyDriver, AgyDriverConfig, CodexDriver, CodexDriverConfig};
        use crate::protocol::{SessionUpdate, ToolCallInfo};

        // 1. Both AgyDriver and CodexDriver preserve the HEAD of >8KB raw_input.Prompt while
        //    keeping TAIL truncation for raw_output.
        let long_prompt = format!(
            "You are the independent PR Clean-Room Reviewer for #865.\n{}\nReturn ONLY PASS or REJECT.",
            "body-line ".repeat(1_200)
        );
        let long_output = format!(
            "EARLY_NOISE\n{}\nFINAL_TAIL_ERROR_MARKER",
            "log-line ".repeat(1_200)
        );
        for driver in [
            Box::new(AgyDriver::new(AgyDriverConfig::default())) as Box<dyn AcpDriver>,
            Box::new(CodexDriver::new(CodexDriverConfig::default())) as Box<dyn AcpDriver>,
        ] {
            let normalized = driver
                .normalize_session_update(
                    "sess-1",
                    SessionUpdate::ToolCall(ToolCallInfo {
                        tool_call_id: "call_long".to_string(),
                        title: Some("invoke_subagent".to_string()),
                        kind: Some("tool".to_string()),
                        status: Some("in_progress".to_string()),
                        content: Vec::new(),
                        locations: Vec::new(),
                        raw_input: Some(json!({
                            "TypeName": "research",
                            "Role": "PR Clean-Room Reviewer",
                            "Prompt": long_prompt,
                        })),
                        raw_output: Some(json!({ "text": long_output })),
                        extra: Map::new(),
                    }),
                )
                .expect("normalized update");
            let SessionUpdate::ToolCall(tc) = normalized else {
                panic!("expected ToolCall");
            };
            let norm_prompt = tc.raw_input.as_ref().unwrap()["Prompt"].as_str().unwrap();
            assert!(
                norm_prompt.starts_with("You are the independent PR Clean-Room Reviewer for #865."),
                "raw_input.Prompt must preserve head, got: {}",
                &norm_prompt[..norm_prompt.len().min(120)]
            );
            assert!(norm_prompt.ends_with("[Truncated]"));
            let norm_out = tc.raw_output.as_ref().unwrap()["text"].as_str().unwrap();
            assert!(norm_out.starts_with("[Earlier output truncated]"));
            assert!(norm_out.ends_with("FINAL_TAIL_ERROR_MARKER"));
        }

        // 2. Parent transcript with two concurrent `TypeName: "research"` siblings having distinct
        //    `Role` titles ("Codebase Researcher" vs "PR Clean-Room Reviewer").
        let dir = tempdir().expect("tempdir");
        let acp_dir = dir.path().join("antigravity-cli");
        let parent_id = "parent-865";
        let sibling_id = "child-sibling-researcher";
        let reviewer_id = "child-pr-reviewer";

        let sibling_path = agy_transcript_path_for(&acp_dir, sibling_id).expect("sibling path");
        let reviewer_path = agy_transcript_path_for(&acp_dir, reviewer_id).expect("reviewer path");
        let parent_path = agy_transcript_path_for(&acp_dir, parent_id).expect("parent path");
        fs::create_dir_all(sibling_path.parent().unwrap()).unwrap();
        fs::create_dir_all(reviewer_path.parent().unwrap()).unwrap();
        fs::create_dir_all(parent_path.parent().unwrap()).unwrap();

        let reviewer_tail_unique =
            "Return ONLY the structured Markdown review report pinned to 10e2c11b -> dev.";
        let sibling_step0 = json!({
            "step_index": 0,
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "created_at": "2026-12-11T01:31:20Z",
            "content": "<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-11T01:31:20Z sender=parent-865 priority=HIGH content=Survey the database layer and list all SQLite tables.\n</SYSTEM_MESSAGE>"
        });
        let reviewer_step0 = json!({
            "step_index": 0,
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "created_at": "2026-12-11T01:31:20Z",
            "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-11T01:31:20Z sender=parent-865 priority=HIGH content=You are the independent PR Clean-Room Reviewer for ADS.\n<truncated 6000 bytes>\n{reviewer_tail_unique}\n</SYSTEM_MESSAGE>")
        });
        fs::write(&sibling_path, format!("{sibling_step0}\n")).unwrap();
        fs::write(&reviewer_path, format!("{reviewer_step0}\n")).unwrap();

        let parent_lines = [
            json!({
                "step_index": 14,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-11T01:31:18Z",
                "tool_calls": [
                    {
                        "name": "invoke_subagent",
                        "args": {
                            "TypeName": "\"research\"",
                            "Role": "\"Codebase Researcher\"",
                            "Prompt": "\"Survey the database layer and list all SQLite tables.\""
                        }
                    },
                    {
                        "name": "invoke_subagent",
                        "args": {
                            "TypeName": "\"research\"",
                            "Role": "\"PR Clean-Room Reviewer\"",
                            "Prompt": "\"You are the independent PR Clean-Room Reviewer for ADS.\\n<truncated 6700 bytes>\""
                        }
                    }
                ]
            }),
            json!({
                "step_index": 15,
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-11T01:31:19Z",
                "content": format!("Created the following subagent:\n{{\"conversationId\":\"{sibling_id}\",\"logAbsoluteUri\":\"file://{}\"}}", sibling_path.display())
            }),
            json!({
                "step_index": 16,
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-11T01:31:20Z",
                "content": format!("Created the following subagent:\n{{\"conversationId\":\"{reviewer_id}\",\"logAbsoluteUri\":\"file://{}\"}}", reviewer_path.display())
            }),
        ];
        fs::write(
            &parent_path,
            parent_lines
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();

        let started_ms = parse_agy_timestamp_ms("2026-12-11T01:31:20Z").unwrap();

        // 2a. Legacy tail-truncated prompt (`[Earlier output truncated]`) + `role="research"` +
        //     `title="PR Clean-Room Reviewer"` must match reviewer_id (NOT sibling_id!).
        let legacy_truncated_prompt = format!(
            "[Earlier output truncated]\n\nplete, exact PR diff...\n{reviewer_tail_unique}"
        );
        let found_legacy = discover_agy_child_transcript(
            None,
            None,
            Some(parent_id),
            None,
            &legacy_truncated_prompt,
            "research",
            Some("PR Clean-Room Reviewer"),
            started_ms,
            std::slice::from_ref(&acp_dir),
            &HashSet::new(),
        )
        .expect("discover reviewer with legacy truncated prompt and Role title");
        assert_eq!(found_legacy.upstream_conversation_id, reviewer_id);

        // 2b. Role/title mismatch alone (non-matching prompt + Role title) still selects the exact
        //     sibling via Role == title without cross-matching the other `research` sibling.
        let found_by_role_title = discover_agy_child_transcript(
            None,
            None,
            Some(parent_id),
            None,
            "completely unrelated fallback text",
            "research",
            Some("PR Clean-Room Reviewer"),
            started_ms,
            std::slice::from_ref(&acp_dir),
            &HashSet::new(),
        )
        .expect("discover reviewer by Role == title");
        assert_eq!(found_by_role_title.upstream_conversation_id, reviewer_id);

        // 2c. Head-truncated prompt (`[Truncated]` suffix) matches cleanly.
        let head_truncated_prompt =
            "You are the independent PR Clean-Room Reviewer for ADS.\n\n[Truncated]";
        let found_head = discover_agy_child_transcript(
            None,
            None,
            Some(parent_id),
            None,
            head_truncated_prompt,
            "research",
            Some("PR Clean-Room Reviewer"),
            started_ms,
            std::slice::from_ref(&acp_dir),
            &HashSet::new(),
        )
        .expect("discover reviewer with head-truncated prompt");
        assert_eq!(found_head.upstream_conversation_id, reviewer_id);
    }

    #[test]
    fn list_agy_resumable_conversations_excludes_subagents_and_backfills_messages() {
        let dir = tempdir().expect("tempdir");
        let acp_dir = dir.path().join("antigravity-cli");
        fs::create_dir_all(&acp_dir).expect("mkdir acp_dir");

        let conn = Connection::open(acp_dir.join("conversation_summaries.db")).expect("open db");
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                preview TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT '',
                agent_name TEXT NOT NULL DEFAULT '',
                parent_conversation_id TEXT NOT NULL DEFAULT '',
                workspace_uris TEXT NOT NULL DEFAULT '',
                not_fully_idle INTEGER NOT NULL DEFAULT 0,
                killed INTEGER NOT NULL DEFAULT 0,
                step_count INTEGER NOT NULL DEFAULT 0,
                last_modified_time TEXT NOT NULL DEFAULT ''
            );",
        )
        .expect("schema");
        conn.execute(
            "INSERT INTO conversation_summaries VALUES
              ('conv-main-1', 'Main Session', 'Fix picker', 'CASCADE_RUN_STATUS_IDLE', '', '', '[\"file:///repo/ads\"]', 0, 0, 12, '2026-12-12 01:00:00+00:00'),
              ('conv-child-1', 'Child Subagent', 'Audit', 'CASCADE_RUN_STATUS_IDLE', 'research', 'conv-main-1', '[\"file:///repo/ads\"]', 0, 0, 5, '2026-12-12 01:01:00+00:00'),
              ('conv-killed-1', 'Killed Session', '', 'CASCADE_RUN_STATUS_IDLE', '', '', '[\"file:///repo/ads\"]', 0, 1, 2, '2026-12-12 01:02:00+00:00')",
            [],
        )
        .expect("seed");
        drop(conn);

        let listed = list_agy_resumable_conversations(&acp_dir, 50).expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].conversation_id, "conv-main-1");
        assert_eq!(listed[0].cwd.as_deref(), Some("/repo/ads"));
        assert_eq!(listed[0].title, "Main Session");

        let logs_dir = acp_dir
            .join("brain")
            .join("conv-main-1")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs_dir).expect("mkdir logs");
        fs::write(
            logs_dir.join("transcript.jsonl"),
            [
                r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-12T01:00:00Z","content":"truncated","truncated_fields":["content"]}"#,
                r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-12T01:00:02Z","thinking":"internal","tool_calls":[{"name":"read_file"}]}"#,
                r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-12T01:00:03Z","content":"tool stdout"}"#,
                r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-12T01:00:05Z","content":"Done fixing session resume."}"#,
            ]
            .join("\n"),
        )
        .expect("write compact");
        fs::write(
            logs_dir.join("transcript_full.jsonl"),
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-12T01:00:00Z","content":"<USER_REQUEST>\n[Recent Conversation History]\nAssistant: previous turn\n\nPlease fix session resume\n</USER_REQUEST>"}"#,
        )
        .expect("write full");

        let messages = read_agy_backfill_messages(&acp_dir, "conv-main-1", 100, 4000);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].text, "Please fix session resume");
        assert_eq!(messages[1].role, "assistant");
        assert_eq!(messages[1].text, "Done fixing session resume.");
    }

    #[test]
    fn completes_idle_not_fully_idle_child_after_confirmed_parent_send_message_and_respects_flush_lag()
     {
        let dir = tempdir().expect("tempdir");
        let acp_dir = dir.path().join("antigravity-cli");
        let parent_id = "parent-conv-870";
        let child_id = "child-conv-870-delivered";
        let logs_dir = acp_dir
            .join("brain")
            .join(child_id)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs_dir).expect("mkdir logs");

        let conn = create_summary_db(&acp_dir);
        conn.execute(
            "INSERT INTO conversation_summaries (
                conversation_id, status, agent_name, parent_conversation_id,
                not_fully_idle, killed, step_count, last_modified_time
             ) VALUES (?1, 'CASCADE_RUN_STATUS_IDLE', 'research', ?2, 1, 0, 6, '2026-12-12 06:14:29.000+00:00')",
            params![child_id, parent_id],
        )
        .expect("insert summary");

        let prompt = "Audit PR #869 cleanly.";
        let full_report = "### Independent Code Review (`99cbab81`)\n\n- **Verdict**: `PASS`\n- **Summary**: Clean-room Round 2 audit verified all fixes and tests.";
        let compact_steps = vec![
            json!({
                "step_index": 0,
                "source": "SYSTEM",
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "created_at": "2026-12-12T06:05:28Z",
                "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-12T06:05:28Z sender={parent_id} priority=MESSAGE_PRIORITY_HIGH content={prompt}\n</SYSTEM_MESSAGE>")
            }),
            json!({
                "step_index": 1,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-12T06:08:50Z",
                "model": "gemini-4-neon-xhigh",
                "tool_calls": [{
                    "name": "run_command",
                    "args": { "CommandLine": "\"grep -rn USER_REQUEST rust-server/\"" }
                }]
            }),
            json!({
                "step_index": 2,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "RUNNING",
                "created_at": "2026-12-12T06:08:54Z",
                "content": format!("Created At: 2026-12-12T14:08:54+08:00\nTool is running as a background task with task id: {child_id}/task-2")
            }),
            json!({
                "step_index": 3,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-12T06:13:42Z",
                "model": "gemini-4-neon-xhigh",
                "tool_calls": [{
                    "name": "send_message",
                    "args": { "Message": "truncated..." }
                }],
                "truncated_fields": ["tool_calls"]
            }),
            json!({
                "step_index": 4,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-12T06:14:19Z",
                "content": format!("Created At: 2026-12-12T14:14:19+08:00\nCompleted At: 2026-12-12T14:14:23+08:00\nMessage sent to \"{parent_id}\".")
            }),
        ];
        let mut full_steps = compact_steps.clone();
        full_steps[3] = json!({
            "step_index": 3,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-12T06:13:42Z",
            "model": "gemini-4-neon-xhigh",
            "tool_calls": [{
                "name": "send_message",
                "args": {
                    "Message": serde_json::to_string(full_report).expect("encode report"),
                    "Recipient": format!("\"{parent_id}\"")
                }
            }]
        });

        let transcript_path = logs_dir.join("transcript.jsonl");
        let full_path = logs_dir.join("transcript_full.jsonl");
        let write_lines = |path: &Path, lines: &[Value]| {
            fs::write(
                path,
                lines
                    .iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .expect("write jsonl");
        };
        write_lines(&transcript_path, &compact_steps);
        write_lines(&full_path, &full_steps);

        // 1. Summary reports step_count=6 while transcript only has 5 steps: flush-lag grace must hold.
        let lagging = sync_agy_transcript(
            &transcript_path,
            Some(&acp_dir),
            Some(child_id),
            "call_870",
            "subagent-870",
            prompt,
            0,
            None,
            false,
        );
        assert!(lagging.awaiting_transcript_flush);
        assert_eq!(lagging.terminal_status, None);

        // Allowing short step-count finalize (after FLUSH_LAG_GRACE_TICKS) completes cleanly.
        let lagging_grace_done = sync_agy_transcript(
            &transcript_path,
            Some(&acp_dir),
            Some(child_id),
            "call_870",
            "subagent-870",
            prompt,
            lagging.new_ingested_step_count,
            None,
            true,
        );
        assert_eq!(lagging_grace_done.terminal_status, Some("completed"));
        assert_eq!(
            lagging_grace_done.final_output.as_deref(),
            Some(full_report)
        );

        // 2. Append step 5 wrap-up PLANNER_RESPONSE (matching step_count=6): completes immediately.
        let mut with_wrapup = compact_steps.clone();
        with_wrapup.push(json!({
            "step_index": 5,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-12T06:14:23Z",
            "model": "gemini-4-neon-xhigh",
            "content": "Review completed (PASS) and sent to parent agent."
        }));
        write_lines(&transcript_path, &with_wrapup);
        let completed = sync_agy_transcript(
            &transcript_path,
            Some(&acp_dir),
            Some(child_id),
            "call_870",
            "subagent-870",
            prompt,
            0,
            None,
            false,
        );
        assert!(!completed.awaiting_transcript_flush);
        assert_eq!(completed.terminal_status, Some("completed"));
        assert_eq!(completed.final_output.as_deref(), Some(full_report));

        // 3. Trailing background task notification SYSTEM_MESSAGE holds completion until planner
        //    acknowledges it with a DONE no-tool wrap-up.
        let mut with_task_notif = with_wrapup.clone();
        with_task_notif.push(json!({
            "step_index": 6,
            "source": "SYSTEM",
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "created_at": "2026-12-12T06:14:40Z",
            "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-12T06:14:40Z sender={child_id}/task-2 priority=MESSAGE_PRIORITY_HIGH content=Task id \"{child_id}/task-2\" finished.\n</SYSTEM_MESSAGE>")
        }));
        conn.execute(
            "UPDATE conversation_summaries SET step_count = 7 WHERE conversation_id = ?1",
            params![child_id],
        )
        .expect("update step_count 7");
        write_lines(&transcript_path, &with_task_notif);
        let trailing_sys = sync_agy_transcript(
            &transcript_path,
            Some(&acp_dir),
            Some(child_id),
            "call_870",
            "subagent-870",
            prompt,
            0,
            None,
            false,
        );
        assert_eq!(
            trailing_sys.terminal_status, None,
            "trailing SYSTEM_MESSAGE must hold not_fully_idle completion until planner finishes"
        );

        with_task_notif.push(json!({
            "step_index": 7,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-12T06:14:42Z",
            "model": "gemini-4-neon-xhigh",
            "content": "Earlier background grep finished; review report was already sent."
        }));
        conn.execute(
            "UPDATE conversation_summaries SET step_count = 8 WHERE conversation_id = ?1",
            params![child_id],
        )
        .expect("update step_count 8");
        write_lines(&transcript_path, &with_task_notif);
        let after_task_wrapup = sync_agy_transcript(
            &transcript_path,
            Some(&acp_dir),
            Some(child_id),
            "call_870",
            "subagent-870",
            prompt,
            0,
            None,
            false,
        );
        assert_eq!(after_task_wrapup.terminal_status, Some("completed"));
        assert_eq!(after_task_wrapup.final_output.as_deref(), Some(full_report));

        // 4. Fallback parent resolution from step 0 SYSTEM_MESSAGE sender when DB parent_conversation_id
        //    is empty and send_message omits Recipient (confirmed by GENERIC output).
        let child_fallback = "child-conv-870-fallback";
        let fb_logs = acp_dir
            .join("brain")
            .join(child_fallback)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&fb_logs).expect("mkdir fb");
        conn.execute(
            "INSERT INTO conversation_summaries (
                conversation_id, status, agent_name, parent_conversation_id,
                not_fully_idle, killed, step_count, last_modified_time
             ) VALUES (?1, 'CASCADE_RUN_STATUS_IDLE', 'research', '', 1, 0, 3, '2026-12-12 06:15:00.000+00:00')",
            params![child_fallback],
        )
        .expect("insert fallback summary");
        let fb_path = fb_logs.join("transcript.jsonl");
        write_lines(
            &fb_path,
            &[
                json!({
                    "step_index": 0,
                    "source": "SYSTEM",
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:14:50Z",
                    "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-12T06:14:50Z sender={parent_id} priority=MESSAGE_PRIORITY_HIGH content={prompt}\n</SYSTEM_MESSAGE>")
                }),
                json!({
                    "step_index": 1,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:14:55Z",
                    "tool_calls": [{
                        "name": "send_message",
                        "args": { "Message": "\"PASS report\"" }
                    }]
                }),
                json!({
                    "step_index": 2,
                    "source": "MODEL",
                    "type": "GENERIC",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:14:56Z",
                    "content": format!("Created At: 2026-12-12T14:14:56+08:00\nMessage sent to \"{parent_id}\".")
                }),
            ],
        );
        let fb_synced = sync_agy_transcript(
            &fb_path,
            Some(&acp_dir),
            Some(child_fallback),
            "call_870_fb",
            "subagent-870-fb",
            prompt,
            0,
            None,
            false,
        );
        assert_eq!(fb_synced.terminal_status, Some("completed"));
    }

    #[test]
    fn keeps_idle_not_fully_idle_child_running_without_confirmed_latest_round_parent_report() {
        let dir = tempdir().expect("tempdir");
        let acp_dir = dir.path().join("antigravity-cli");
        fs::create_dir_all(&acp_dir).expect("mkdir acp_dir");
        let parent_id = "parent-conv-870-neg";
        let conn = create_summary_db(&acp_dir);

        let run_case = |case_id: &str, status: &str, lines: &[Value]| -> AgyTranscriptSyncResult {
            let logs_dir = acp_dir
                .join("brain")
                .join(case_id)
                .join(".system_generated")
                .join("logs");
            fs::create_dir_all(&logs_dir).expect("mkdir case");
            conn.execute(
                "INSERT OR REPLACE INTO conversation_summaries (
                    conversation_id, status, agent_name, parent_conversation_id,
                    not_fully_idle, killed, step_count, last_modified_time
                 ) VALUES (?1, ?2, 'research', ?3, 1, 0, ?4, '2026-12-12 06:15:00.000+00:00')",
                params![case_id, status, parent_id, lines.len() as i64],
            )
            .expect("insert case summary");
            let transcript_path = logs_dir.join("transcript.jsonl");
            fs::write(
                &transcript_path,
                lines
                    .iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .expect("write case transcript");
            sync_agy_transcript(
                &transcript_path,
                Some(&acp_dir),
                Some(case_id),
                "call_neg",
                "subagent-neg",
                "Check repo",
                0,
                None,
                false,
            )
        };

        let step0 = json!({
            "step_index": 0,
            "source": "SYSTEM",
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "created_at": "2026-12-12T06:00:00Z",
            "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-12T06:00:00Z sender={parent_id} priority=MESSAGE_PRIORITY_HIGH content=Check repo\n</SYSTEM_MESSAGE>")
        });
        let send_parent_step = |idx: i64| {
            json!({
                "step_index": idx,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-12T06:01:00Z",
                "tool_calls": [{
                    "name": "send_message",
                    "args": {
                        "Message": "\"PASS\"",
                        "Recipient": format!("\"{parent_id}\"")
                    }
                }]
            })
        };
        let sent_parent_generic = |idx: i64| {
            json!({
                "step_index": idx,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-12T06:01:01Z",
                "content": format!("Message sent to \"{parent_id}\".")
            })
        };

        // 1. Legitimately waiting on own background command (no send_message yet).
        let waiting_bg = run_case(
            "case-waiting-bg",
            "CASCADE_RUN_STATUS_IDLE",
            &[
                step0.clone(),
                json!({
                    "step_index": 1,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:00:02Z",
                    "tool_calls": [{ "name": "run_command", "args": { "CommandLine": "\"cargo test\"" } }]
                }),
                json!({
                    "step_index": 2,
                    "source": "MODEL",
                    "type": "GENERIC",
                    "status": "RUNNING",
                    "created_at": "2026-12-12T06:00:07Z",
                    "content": "Tool is running as a background task with task id: case-waiting-bg/task-2"
                }),
                json!({
                    "step_index": 3,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:00:08Z",
                    "content": "Waiting for cargo test to finish."
                }),
            ],
        );
        assert_eq!(waiting_bg.terminal_status, None);

        // 2. Sent message only to a peer subagent, not parent.
        let peer_only = run_case(
            "case-peer-only",
            "CASCADE_RUN_STATUS_IDLE",
            &[
                step0.clone(),
                json!({
                    "step_index": 1,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:01:00Z",
                    "tool_calls": [{
                        "name": "send_message",
                        "args": { "Message": "\"Please double-check\"", "Recipient": "\"peer-conv-99\"" }
                    }]
                }),
                json!({
                    "step_index": 2,
                    "source": "MODEL",
                    "type": "GENERIC",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:01:01Z",
                    "content": "Message sent to \"peer-conv-99\"."
                }),
            ],
        );
        assert_eq!(peer_only.terminal_status, None);

        // 3. Interim send_message paired with an action tool in the same planner step.
        let parallel_tool = run_case(
            "case-parallel-tool",
            "CASCADE_RUN_STATUS_IDLE",
            &[
                step0.clone(),
                json!({
                    "step_index": 1,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:01:00Z",
                    "tool_calls": [
                        { "name": "send_message", "args": { "Message": "\"Interim update\"", "Recipient": format!("\"{parent_id}\"") } },
                        { "name": "run_command", "args": { "CommandLine": "\"cargo test\"" } }
                    ]
                }),
                sent_parent_generic(2),
                json!({
                    "step_index": 3,
                    "source": "MODEL",
                    "type": "GENERIC",
                    "status": "RUNNING",
                    "created_at": "2026-12-12T06:01:05Z",
                    "content": "Tool is running as a background task with task id: case-parallel-tool/task-3"
                }),
            ],
        );
        assert_eq!(parallel_tool.terminal_status, None);

        // 4. send_message GENERIC step failed.
        let send_failed = run_case(
            "case-send-failed",
            "CASCADE_RUN_STATUS_IDLE",
            &[
                step0.clone(),
                send_parent_step(1),
                json!({
                    "step_index": 2,
                    "source": "MODEL",
                    "type": "GENERIC",
                    "status": "ERROR",
                    "created_at": "2026-12-12T06:01:01Z",
                    "content": "Encountered error in step execution: recipient unavailable"
                }),
            ],
        );
        assert_eq!(send_failed.terminal_status, None);

        // 5. send_message succeeded, then a later planner turn launched more work.
        let resumed_work = run_case(
            "case-resumed-work",
            "CASCADE_RUN_STATUS_IDLE",
            &[
                step0.clone(),
                send_parent_step(1),
                sent_parent_generic(2),
                json!({
                    "step_index": 3,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:02:00Z",
                    "tool_calls": [{ "name": "run_command", "args": { "CommandLine": "\"cargo test\"" } }]
                }),
                json!({
                    "step_index": 4,
                    "source": "MODEL",
                    "type": "GENERIC",
                    "status": "RUNNING",
                    "created_at": "2026-12-12T06:02:05Z",
                    "content": "Tool is running as a background task with task id: case-resumed-work/task-4"
                }),
            ],
        );
        assert_eq!(resumed_work.terminal_status, None);

        // 6. Multi-turn follow-up message from parent starts a new round after earlier send_message.
        let followup_round = run_case(
            "case-followup-round",
            "CASCADE_RUN_STATUS_IDLE",
            &[
                step0.clone(),
                send_parent_step(1),
                sent_parent_generic(2),
                json!({
                    "step_index": 3,
                    "source": "SYSTEM",
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:03:00Z",
                    "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-12T06:03:00Z sender={parent_id} priority=MESSAGE_PRIORITY_HIGH content=Please also check Round 2.\n</SYSTEM_MESSAGE>")
                }),
                json!({
                    "step_index": 4,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:03:05Z",
                    "content": "Checking Round 2 now."
                }),
            ],
        );
        assert_eq!(followup_round.terminal_status, None);

        // 7. Unhydrated truncated send_message (no transcript_full.jsonl) must not finalize.
        let truncated_unhydrated = run_case(
            "case-truncated-unhydrated",
            "CASCADE_RUN_STATUS_IDLE",
            &[
                step0.clone(),
                json!({
                    "step_index": 1,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:01:00Z",
                    "tool_calls": [{ "name": "send_message", "args": { "Message": "truncated..." } }],
                    "truncated_fields": ["tool_calls"]
                }),
                sent_parent_generic(2),
            ],
        );
        assert_eq!(truncated_unhydrated.terminal_status, None);

        // 8. Planner still CASCADE_RUN_STATUS_RUNNING must not finalize even after send_message.
        let still_running = run_case(
            "case-still-running",
            "CASCADE_RUN_STATUS_RUNNING",
            &[step0, send_parent_step(1), sent_parent_generic(2)],
        );
        assert_eq!(still_running.terminal_status, None);
    }

    #[test]
    fn rejects_disqualified_multi_send_message_turns_regardless_of_order_and_allows_update_steps_pairing()
     {
        let dir = tempdir().expect("tempdir");
        let acp_dir = dir.path().join("antigravity-cli");
        fs::create_dir_all(&acp_dir).expect("mkdir acp_dir");
        let parent_id = "parent-conv-870-multi";
        let conn = create_summary_db(&acp_dir);

        let run_case = |case_id: &str, lines: &[Value]| -> AgyTranscriptSyncResult {
            let logs_dir = acp_dir
                .join("brain")
                .join(case_id)
                .join(".system_generated")
                .join("logs");
            fs::create_dir_all(&logs_dir).expect("mkdir case");
            conn.execute(
                "INSERT OR REPLACE INTO conversation_summaries (
                    conversation_id, status, agent_name, parent_conversation_id,
                    not_fully_idle, killed, step_count, last_modified_time
                 ) VALUES (?1, 'CASCADE_RUN_STATUS_IDLE', 'research', ?2, 1, 0, ?3, '2026-12-12 06:16:00.000+00:00')",
                params![case_id, parent_id, lines.len() as i64],
            )
            .expect("insert summary");
            let transcript_path = logs_dir.join("transcript.jsonl");
            fs::write(
                &transcript_path,
                lines
                    .iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .expect("write transcript");
            sync_agy_transcript(
                &transcript_path,
                Some(&acp_dir),
                Some(case_id),
                "call_multi",
                "subagent-multi",
                "Audit PR",
                0,
                None,
                false,
            )
        };

        let step0 = json!({
            "step_index": 0,
            "source": "SYSTEM",
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "created_at": "2026-12-12T06:00:00Z",
            "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-12T06:00:00Z sender={parent_id} priority=MESSAGE_PRIORITY_HIGH content=Audit PR\n</SYSTEM_MESSAGE>")
        });
        let parent_msg = json!({
            "name": "send_message",
            "args": { "Message": "\"PASS report\"", "Recipient": format!("\"{parent_id}\"") }
        });
        let omitted_rcpt_msg = json!({
            "name": "send_message",
            "args": { "Message": "\"Note to peer\"" }
        });
        let empty_msg = json!({
            "name": "send_message",
            "args": { "Message": "\"\"", "Recipient": format!("\"{parent_id}\"") }
        });
        let generic_parent = |idx: i64| {
            json!({
                "step_index": idx,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-12T06:01:01Z",
                "content": format!("Message sent to \"{parent_id}\".")
            })
        };
        let generic_peer = |idx: i64| {
            json!({
                "step_index": idx,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-12T06:01:01Z",
                "content": "Message sent to \"peer-99\"."
            })
        };
        let generic_error = |idx: i64| {
            json!({
                "step_index": idx,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "ERROR",
                "created_at": "2026-12-12T06:01:01Z",
                "content": "Encountered error in step execution: delivery failed"
            })
        };

        // 1a. Omitted-recipient peer send BEFORE parent send in same planner turn must stay running.
        let peer_then_parent = run_case(
            "multi-peer-then-parent",
            &[
                step0.clone(),
                json!({
                    "step_index": 1,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:01:00Z",
                    "tool_calls": [omitted_rcpt_msg.clone(), parent_msg.clone()]
                }),
                generic_peer(2),
                generic_parent(3),
            ],
        );
        assert_eq!(peer_then_parent.terminal_status, None);

        // 1b. Parent send BEFORE omitted-recipient peer send must also stay running.
        let parent_then_peer = run_case(
            "multi-parent-then-peer",
            &[
                step0.clone(),
                json!({
                    "step_index": 1,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:01:00Z",
                    "tool_calls": [parent_msg.clone(), omitted_rcpt_msg]
                }),
                generic_parent(2),
                generic_peer(3),
            ],
        );
        assert_eq!(parent_then_peer.terminal_status, None);

        // 2. Failed send_message BEFORE succeeded parent send_message must stay running.
        let failed_then_ok = run_case(
            "multi-failed-then-ok",
            &[
                step0.clone(),
                json!({
                    "step_index": 1,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:01:00Z",
                    "tool_calls": [parent_msg.clone(), parent_msg.clone()]
                }),
                generic_error(2),
                generic_parent(3),
            ],
        );
        assert_eq!(failed_then_ok.terminal_status, None);

        // 3. Succeeded parent send_message BEFORE empty/disqualified send_message must stay running.
        let ok_then_empty_err = run_case(
            "multi-ok-then-empty-err",
            &[
                step0.clone(),
                json!({
                    "step_index": 1,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:01:00Z",
                    "tool_calls": [parent_msg.clone(), empty_msg]
                }),
                generic_parent(2),
                generic_error(3),
            ],
        );
        assert_eq!(ok_then_empty_err.terminal_status, None);

        // 4. Positive control: parent send_message paired with update_steps completes cleanly.
        let with_update_steps = run_case(
            "multi-parent-and-update-steps",
            &[
                step0,
                json!({
                    "step_index": 1,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:01:00Z",
                    "tool_calls": [
                        parent_msg,
                        { "name": "update_steps", "args": { "steps": "[]" } }
                    ]
                }),
                generic_parent(2),
                json!({
                    "step_index": 3,
                    "source": "MODEL",
                    "type": "GENERIC",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:01:02Z",
                    "content": "OK"
                }),
            ],
        );
        assert_eq!(with_update_steps.terminal_status, Some("completed"));
    }

    #[test]
    fn hydrates_truncated_system_messages_across_incremental_ticks_for_parent_fallback_and_task_notifications()
     {
        let dir = tempdir().expect("tempdir");
        let acp_dir = dir.path().join("antigravity-cli");
        fs::create_dir_all(&acp_dir).expect("mkdir acp_dir");
        let parent_id = "parent-conv-870-inc";
        let conn = create_summary_db(&acp_dir);

        let write_lines = |path: &Path, lines: &[Value]| {
            fs::write(
                path,
                lines
                    .iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .expect("write jsonl");
        };

        // 1. Empty DB parent_conversation_id + truncated step 0 SYSTEM_MESSAGE synced incrementally.
        let child_fb = "child-870-inc-step0";
        let fb_logs = acp_dir
            .join("brain")
            .join(child_fb)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&fb_logs).expect("mkdir fb");
        conn.execute(
            "INSERT INTO conversation_summaries (
                conversation_id, status, agent_name, parent_conversation_id,
                not_fully_idle, killed, step_count, last_modified_time
             ) VALUES (?1, 'CASCADE_RUN_STATUS_RUNNING', 'research', '', 1, 0, 1, '2026-12-12 06:00:00.000+00:00')",
            params![child_fb],
        )
        .expect("insert fb summary");

        let step0_compact = json!({
            "step_index": 0,
            "source": "SYSTEM",
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "created_at": "2026-12-12T06:00:00Z",
            "content": "truncated...",
            "truncated_fields": ["content"]
        });
        let step0_full = json!({
            "step_index": 0,
            "source": "SYSTEM",
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "created_at": "2026-12-12T06:00:00Z",
            "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-12T06:00:00Z sender={parent_id} priority=MESSAGE_PRIORITY_HIGH content=Review PR #871\n</SYSTEM_MESSAGE>")
        });
        let fb_compact_path = fb_logs.join("transcript.jsonl");
        let fb_full_path = fb_logs.join("transcript_full.jsonl");
        write_lines(&fb_compact_path, std::slice::from_ref(&step0_compact));
        write_lines(&fb_full_path, std::slice::from_ref(&step0_full));

        let tick1 = sync_agy_transcript(
            &fb_compact_path,
            Some(&acp_dir),
            Some(child_fb),
            "call_inc_fb",
            "subagent-inc-fb",
            "Review PR #871",
            0,
            None,
            false,
        );
        assert_eq!(tick1.new_ingested_step_count, 1);
        assert_eq!(tick1.terminal_status, None);

        // Tick 2 with already_ingested_steps = 1 must still hydrate step 0 to recover expected_parent_id.
        let step1 = json!({
            "step_index": 1,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-12T06:01:00Z",
            "tool_calls": [{
                "name": "send_message",
                "args": { "Message": "\"PASS review\"" }
            }]
        });
        let step2 = json!({
            "step_index": 2,
            "source": "MODEL",
            "type": "GENERIC",
            "status": "DONE",
            "created_at": "2026-12-12T06:01:01Z",
            "content": format!("Message sent to \"{parent_id}\".")
        });
        write_lines(
            &fb_compact_path,
            &[step0_compact, step1.clone(), step2.clone()],
        );
        write_lines(&fb_full_path, &[step0_full, step1, step2]);
        conn.execute(
            "UPDATE conversation_summaries SET status = 'CASCADE_RUN_STATUS_IDLE', step_count = 3 WHERE conversation_id = ?1",
            params![child_fb],
        )
        .expect("update fb summary");

        let tick2 = sync_agy_transcript(
            &fb_compact_path,
            Some(&acp_dir),
            Some(child_fb),
            "call_inc_fb",
            "subagent-inc-fb",
            "Review PR #871",
            tick1.new_ingested_step_count,
            None,
            false,
        );
        assert_eq!(tick2.terminal_status, Some("completed"));

        // 2. Truncated post-report background task notification SYSTEM_MESSAGE synced incrementally.
        let child_task = "child-870-inc-task-notif";
        let task_logs = acp_dir
            .join("brain")
            .join(child_task)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&task_logs).expect("mkdir task");
        conn.execute(
            "INSERT INTO conversation_summaries (
                conversation_id, status, agent_name, parent_conversation_id,
                not_fully_idle, killed, step_count, last_modified_time
             ) VALUES (?1, 'CASCADE_RUN_STATUS_IDLE', 'research', ?2, 1, 0, 5, '2026-12-12 06:02:00.000+00:00')",
            params![child_task, parent_id],
        )
        .expect("insert task summary");

        let report_body = "### Independent Code Review\n\n- **Verdict**: `PASS`\n- **Summary**: All checks verified.";
        let base_steps = vec![
            json!({
                "step_index": 0,
                "source": "SYSTEM",
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "created_at": "2026-12-12T06:00:00Z",
                "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-12T06:00:00Z sender={parent_id} priority=MESSAGE_PRIORITY_HIGH content=Review PR #871\n</SYSTEM_MESSAGE>")
            }),
            json!({
                "step_index": 1,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-12T06:01:00Z",
                "tool_calls": [{
                    "name": "send_message",
                    "args": {
                        "Message": serde_json::to_string(report_body).expect("encode"),
                        "Recipient": format!("\"{parent_id}\"")
                    }
                }]
            }),
            json!({
                "step_index": 2,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-12T06:01:01Z",
                "content": format!("Message sent to \"{parent_id}\".")
            }),
            json!({
                "step_index": 3,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-12T06:01:02Z",
                "content": "Review report sent."
            }),
        ];
        let notif_compact = json!({
            "step_index": 4,
            "source": "SYSTEM",
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "created_at": "2026-12-12T06:01:30Z",
            "content": "truncated...",
            "truncated_fields": ["content"]
        });
        let notif_full = json!({
            "step_index": 4,
            "source": "SYSTEM",
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "created_at": "2026-12-12T06:01:30Z",
            "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-12T06:01:30Z sender={child_task}/task-2 priority=MESSAGE_PRIORITY_HIGH content=Task id \"{child_task}/task-2\" finished.\n</SYSTEM_MESSAGE>")
        });
        let mut compact_t1 = base_steps.clone();
        compact_t1.push(notif_compact);
        let mut full_t1 = base_steps;
        full_t1.push(notif_full);

        let task_compact_path = task_logs.join("transcript.jsonl");
        let task_full_path = task_logs.join("transcript_full.jsonl");
        write_lines(&task_compact_path, &compact_t1);
        write_lines(&task_full_path, &full_t1);

        // Tick N: trailing truncated SYSTEM_MESSAGE holds completion and advances ingested count to 5.
        let notif_tick1 = sync_agy_transcript(
            &task_compact_path,
            Some(&acp_dir),
            Some(child_task),
            "call_inc_task",
            "subagent-inc-task",
            "Review PR #871",
            4,
            None,
            false,
        );
        assert_eq!(notif_tick1.new_ingested_step_count, 5);
        assert_eq!(notif_tick1.terminal_status, None);

        // Tick N+1: wrap-up PLANNER_RESPONSE arrives while already_ingested_steps == 5; step 4
        // must still be hydrated from transcript_full.jsonl as a task notification so completion succeeds.
        let wrapup = json!({
            "step_index": 5,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-12T06:01:32Z",
            "content": "Earlier background grep finished; report already sent."
        });
        compact_t1.push(wrapup.clone());
        full_t1.push(wrapup);
        write_lines(&task_compact_path, &compact_t1);
        write_lines(&task_full_path, &full_t1);
        conn.execute(
            "UPDATE conversation_summaries SET step_count = 6 WHERE conversation_id = ?1",
            params![child_task],
        )
        .expect("update task summary");

        let notif_tick2 = sync_agy_transcript(
            &task_compact_path,
            Some(&acp_dir),
            Some(child_task),
            "call_inc_task",
            "subagent-inc-task",
            "Review PR #871",
            notif_tick1.new_ingested_step_count,
            None,
            false,
        );
        assert_eq!(notif_tick2.terminal_status, Some("completed"));
        assert_eq!(notif_tick2.final_output.as_deref(), Some(report_body));
    }

    #[test]
    fn fails_closed_on_unhydrated_or_empty_full_tool_calls_after_parent_delivery_on_incremental_tick()
     {
        let dir = tempdir().expect("tempdir");
        let acp_dir = dir.path().join("antigravity-cli");
        fs::create_dir_all(&acp_dir).expect("mkdir acp_dir");
        let parent_id = "parent-conv-870-unhyd";
        let conn = create_summary_db(&acp_dir);

        let write_lines = |path: &Path, lines: &[Value]| {
            fs::write(
                path,
                lines
                    .iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .expect("write jsonl");
        };

        let make_steps = || {
            vec![
                json!({
                    "step_index": 0,
                    "source": "SYSTEM",
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:00:00Z",
                    "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-12T06:00:00Z sender={parent_id} priority=MESSAGE_PRIORITY_HIGH content=Audit\n</SYSTEM_MESSAGE>")
                }),
                json!({
                    "step_index": 1,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:01:00Z",
                    "tool_calls": [{
                        "name": "send_message",
                        "args": { "Message": "\"PASS\"", "Recipient": format!("\"{parent_id}\"") }
                    }]
                }),
                json!({
                    "step_index": 2,
                    "source": "MODEL",
                    "type": "GENERIC",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:01:01Z",
                    "content": format!("Message sent to \"{parent_id}\".")
                }),
                json!({
                    "step_index": 3,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-12-12T06:01:05Z",
                    "tool_calls": [],
                    "truncated_fields": ["tool_calls"]
                }),
            ]
        };

        // 1. Missing transcript_full.jsonl on a non-deferred incremental tick (already_ingested_steps=4).
        let child_missing = "child-870-unhyd-missing";
        let missing_logs = acp_dir
            .join("brain")
            .join(child_missing)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&missing_logs).expect("mkdir missing");
        conn.execute(
            "INSERT INTO conversation_summaries (
                conversation_id, status, agent_name, parent_conversation_id,
                not_fully_idle, killed, step_count, last_modified_time
             ) VALUES (?1, 'CASCADE_RUN_STATUS_IDLE', 'research', ?2, 1, 0, 4, '2026-12-12 06:01:05.000+00:00')",
            params![child_missing, parent_id],
        )
        .expect("insert missing summary");
        let missing_path = missing_logs.join("transcript.jsonl");
        write_lines(&missing_path, &make_steps());
        let res_missing = sync_agy_transcript(
            &missing_path,
            Some(&acp_dir),
            Some(child_missing),
            "call_unhyd_missing",
            "subagent-unhyd-missing",
            "Audit",
            4,
            None,
            false,
        );
        assert_eq!(res_missing.terminal_status, None);

        // 2. Present transcript_full.jsonl entry whose tool_calls is empty still counts as unhydrated.
        let child_empty_full = "child-870-unhyd-empty-full";
        let empty_logs = acp_dir
            .join("brain")
            .join(child_empty_full)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&empty_logs).expect("mkdir empty");
        conn.execute(
            "INSERT INTO conversation_summaries (
                conversation_id, status, agent_name, parent_conversation_id,
                not_fully_idle, killed, step_count, last_modified_time
             ) VALUES (?1, 'CASCADE_RUN_STATUS_IDLE', 'research', ?2, 1, 0, 4, '2026-12-12 06:01:05.000+00:00')",
            params![child_empty_full, parent_id],
        )
        .expect("insert empty summary");
        let empty_path = empty_logs.join("transcript.jsonl");
        let empty_full_path = empty_logs.join("transcript_full.jsonl");
        let steps = make_steps();
        write_lines(&empty_path, &steps);
        write_lines(&empty_full_path, &steps);
        let res_empty_full = sync_agy_transcript(
            &empty_path,
            Some(&acp_dir),
            Some(child_empty_full),
            "call_unhyd_empty",
            "subagent-unhyd-empty",
            "Audit",
            4,
            None,
            false,
        );
        assert_eq!(res_empty_full.terminal_status, None);
    }

    #[test]
    fn guards_against_stale_cross_process_summary_overwrites_and_unconfirmed_outputless_idle() {
        let temp = tempfile::tempdir().expect("tempdir");
        let acp_dir = temp.path().to_path_buf();
        let parent_id = "parent-873";
        let conn = create_summary_db(&acp_dir);

        let write_lines = |path: &Path, entries: &[Value]| {
            fs::write(
                path,
                entries
                    .iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .expect("write jsonl");
        };

        // 1. Stale summary (`step_count = 2 < total_step_count = 5`, `IDLE`, `not_fully_idle = 0`)
        //    even when an earlier tool-calling PLANNER_RESPONSE emitted intermediate prose:
        //    must NEVER complete and must NOT bypass `is_trailing_running` or hydration guards.
        let child_stale = "child-873-stale-steps";
        let stale_logs = acp_dir
            .join("brain")
            .join(child_stale)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&stale_logs).expect("mkdir stale");
        conn.execute(
            "INSERT INTO conversation_summaries (
                conversation_id, status, agent_name, parent_conversation_id,
                not_fully_idle, killed, step_count, last_modified_time
             ) VALUES (?1, 'CASCADE_RUN_STATUS_IDLE', 'research', ?2, 0, 0, 2, '2026-12-13 19:18:20.000+00:00')",
            params![child_stale, parent_id],
        )
        .expect("insert stale summary");

        let stale_steps = vec![
            json!({
                "step_index": 0,
                "source": "SYSTEM",
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "created_at": "2026-12-13T19:18:16Z",
                "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-13T19:18:16Z sender={parent_id} priority=MESSAGE_PRIORITY_HIGH content=Audit PR #417\n</SYSTEM_MESSAGE>")
            }),
            json!({
                "step_index": 1,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-13T19:18:17Z",
                "model": "gemini-4-neon-high",
                "content": "Checking locale parity first.",
                "tool_calls": [{ "name": "run_command", "args": { "CommandLine": "\"git status\"" } }]
            }),
            json!({
                "step_index": 2,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-13T19:18:20Z",
                "content": "Command exited with code 0."
            }),
            json!({
                "step_index": 3,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-13T19:21:47Z",
                "model": "gemini-4-neon-high",
                "tool_calls": [{ "name": "run_command", "args": { "CommandLine": "\"npm test\"" } }]
            }),
            json!({
                "step_index": 4,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-13T19:22:05Z",
                "content": "Command exited with code 0."
            }),
        ];
        let stale_path = stale_logs.join("transcript.jsonl");
        write_lines(&stale_path, &stale_steps);

        let stale_res = sync_agy_transcript_with_options(
            &stale_path,
            Some(&acp_dir),
            Some(child_stale),
            "call_873_stale",
            "subagent-873-stale",
            "Audit PR #417",
            0,
            None,
            AgyTranscriptSyncOptions {
                allow_short_step_count_finalize: true,
                confirmed_short_step_count: Some(5),
                allow_idle_confirmation_finalize: true,
                confirmed_idle_step_count: Some(5),
            },
        );
        assert!(stale_res.summary_row.is_some());
        assert_eq!(stale_res.terminal_status, None);
        assert!(!stale_res.awaiting_idle_confirmation);
        assert_eq!(stale_res.new_ingested_step_count, 5);

        // Trailing RUNNING step and unhydrated truncated step must NOT be bypassed by stale IDLE.
        let mut with_running = stale_steps.clone();
        with_running.push(json!({
            "step_index": 5,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "RUNNING",
            "created_at": "2026-12-13T19:22:06Z",
            "model": "gemini-4-neon-high",
            "tool_calls": [{ "name": "read_file", "args": { "Path": "\"src/router/index.ts\"" } }]
        }));
        write_lines(&stale_path, &with_running);
        let running_res = sync_agy_transcript(
            &stale_path,
            Some(&acp_dir),
            Some(child_stale),
            "call_873_stale",
            "subagent-873-stale",
            "Audit PR #417",
            5,
            None,
            false,
        );
        assert_eq!(running_res.terminal_status, None);
        assert_eq!(
            running_res.new_ingested_step_count, 5,
            "stale IDLE summary must not bypass is_trailing_running"
        );

        let mut with_unhydrated = stale_steps.clone();
        with_unhydrated.push(json!({
            "step_index": 5,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-13T19:22:10Z",
            "model": "gemini-4-neon-high",
            "thinking": "truncated...",
            "truncated_fields": ["thinking"]
        }));
        write_lines(&stale_path, &with_unhydrated);
        let unhyd_res = sync_agy_transcript(
            &stale_path,
            Some(&acp_dir),
            Some(child_stale),
            "call_873_stale",
            "subagent-873-stale",
            "Audit PR #417",
            5,
            None,
            false,
        );
        assert_eq!(unhyd_res.terminal_status, None);
        assert_eq!(
            unhyd_res.new_ingested_step_count, 5,
            "stale IDLE summary must not bypass deferred_for_full_hydration"
        );

        // 2. Stale `last_modified_time` behind `last_step_ts` at matching step_count (unfinished).
        conn.execute(
            "UPDATE conversation_summaries SET step_count = 5 WHERE conversation_id = ?1",
            params![child_stale],
        )
        .expect("update step_count 5");
        write_lines(&stale_path, &stale_steps);
        let ts_stale_res = sync_agy_transcript_with_options(
            &stale_path,
            Some(&acp_dir),
            Some(child_stale),
            "call_873_stale",
            "subagent-873-stale",
            "Audit PR #417",
            0,
            None,
            AgyTranscriptSyncOptions {
                allow_short_step_count_finalize: false,
                confirmed_short_step_count: None,
                allow_idle_confirmation_finalize: true,
                confirmed_idle_step_count: Some(5),
            },
        );
        assert_eq!(ts_stale_res.terminal_status, None);
        assert!(!ts_stale_res.awaiting_idle_confirmation);

        // 3. Same-step clobber (`step_count == total_step_count`, fresh `last_modified_time`,
        //    trailing non-terminal GENERIC): holds for quiet confirmation, rejects mismatched
        //    step count, and finalizes once quiet window is confirmed.
        conn.execute(
            "UPDATE conversation_summaries SET last_modified_time = '2026-12-13 19:22:06.000+00:00' WHERE conversation_id = ?1",
            params![child_stale],
        )
        .expect("refresh lmt");
        let hold_res = sync_agy_transcript_with_options(
            &stale_path,
            Some(&acp_dir),
            Some(child_stale),
            "call_873_stale",
            "subagent-873-stale",
            "Audit PR #417",
            0,
            None,
            AgyTranscriptSyncOptions::default(),
        );
        assert_eq!(hold_res.terminal_status, None);
        assert!(hold_res.awaiting_idle_confirmation);

        let mismatch_res = sync_agy_transcript_with_options(
            &stale_path,
            Some(&acp_dir),
            Some(child_stale),
            "call_873_stale",
            "subagent-873-stale",
            "Audit PR #417",
            5,
            None,
            AgyTranscriptSyncOptions {
                allow_short_step_count_finalize: false,
                confirmed_short_step_count: None,
                allow_idle_confirmation_finalize: true,
                confirmed_idle_step_count: Some(4),
            },
        );
        assert_eq!(mismatch_res.terminal_status, None);
        assert!(mismatch_res.awaiting_idle_confirmation);

        let confirmed_res = sync_agy_transcript_with_options(
            &stale_path,
            Some(&acp_dir),
            Some(child_stale),
            "call_873_stale",
            "subagent-873-stale",
            "Audit PR #417",
            5,
            None,
            AgyTranscriptSyncOptions {
                allow_short_step_count_finalize: false,
                confirmed_short_step_count: None,
                allow_idle_confirmation_finalize: true,
                confirmed_idle_step_count: Some(5),
            },
        );
        assert_eq!(confirmed_res.terminal_status, Some("completed"));
        assert!(!confirmed_res.awaiting_idle_confirmation);

        // 4. Child genuinely delivered confirmed `send_message` report while summary DB stays
        //    behind (`step_count = 2 < total_step_count = 7`): requests quiet confirmation first,
        //    then completes with full report once confirmed (does not strand `running`).
        let report = "### Independent Code Review\n\n- **Verdict**: `PASS`";
        let mut delivered_steps = stale_steps.clone();
        delivered_steps.push(json!({
            "step_index": 5,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-13T19:23:00Z",
            "model": "gemini-4-neon-high",
            "tool_calls": [{
                "name": "send_message",
                "args": {
                    "Message": serde_json::to_string(report).expect("encode"),
                    "Recipient": format!("\"{parent_id}\"")
                }
            }]
        }));
        delivered_steps.push(json!({
            "step_index": 6,
            "source": "MODEL",
            "type": "GENERIC",
            "status": "DONE",
            "created_at": "2026-12-13T19:23:01Z",
            "content": format!("Message sent to \"{parent_id}\".")
        }));
        write_lines(&stale_path, &delivered_steps);
        conn.execute(
            "UPDATE conversation_summaries SET step_count = 2, last_modified_time = '2026-12-13 19:18:20.000+00:00' WHERE conversation_id = ?1",
            params![child_stale],
        )
        .expect("keep summary stale");

        let delivered_hold = sync_agy_transcript_with_options(
            &stale_path,
            Some(&acp_dir),
            Some(child_stale),
            "call_873_stale",
            "subagent-873-stale",
            "Audit PR #417",
            0,
            None,
            AgyTranscriptSyncOptions::default(),
        );
        assert_eq!(delivered_hold.terminal_status, None);
        assert!(delivered_hold.awaiting_idle_confirmation);

        let delivered_done = sync_agy_transcript_with_options(
            &stale_path,
            Some(&acp_dir),
            Some(child_stale),
            "call_873_stale",
            "subagent-873-stale",
            "Audit PR #417",
            7,
            None,
            AgyTranscriptSyncOptions {
                allow_short_step_count_finalize: false,
                confirmed_short_step_count: None,
                allow_idle_confirmation_finalize: true,
                confirmed_idle_step_count: Some(7),
            },
        );
        assert_eq!(delivered_done.terminal_status, Some("completed"));
        assert_eq!(delivered_done.final_output.as_deref(), Some(report));

        // 5. Flush-lag with stale `last_modified_time` and already-present terminal completion
        //    (`row.step_count = 8 > total_step_count = 7`, `!not_fully_idle`, `lmt < last_step_ts`):
        //    must still honor `awaiting_transcript_flush` on tick 1, reject mismatched
        //    `confirmed_short_step_count`, then require quiet confirmation before completing.
        conn.execute(
            "UPDATE conversation_summaries SET step_count = 8, last_modified_time = '2026-12-13 19:18:20.000+00:00' WHERE conversation_id = ?1",
            params![child_stale],
        )
        .expect("set lagging step_count with stale lmt");
        let lag_stale_tick1 = sync_agy_transcript_with_options(
            &stale_path,
            Some(&acp_dir),
            Some(child_stale),
            "call_873_stale",
            "subagent-873-stale",
            "Audit PR #417",
            7,
            None,
            AgyTranscriptSyncOptions::default(),
        );
        assert_eq!(lag_stale_tick1.terminal_status, None);
        assert!(
            lag_stale_tick1.awaiting_transcript_flush,
            "stale lmt must not bypass awaiting_transcript_flush when row.step_count > total_step_count"
        );

        let lag_stale_mismatch = sync_agy_transcript_with_options(
            &stale_path,
            Some(&acp_dir),
            Some(child_stale),
            "call_873_stale",
            "subagent-873-stale",
            "Audit PR #417",
            7,
            None,
            AgyTranscriptSyncOptions {
                allow_short_step_count_finalize: true,
                confirmed_short_step_count: Some(6),
                allow_idle_confirmation_finalize: true,
                confirmed_idle_step_count: Some(7),
            },
        );
        assert_eq!(lag_stale_mismatch.terminal_status, None);
        assert!(lag_stale_mismatch.awaiting_transcript_flush);

        let lag_stale_need_idle_confirm = sync_agy_transcript_with_options(
            &stale_path,
            Some(&acp_dir),
            Some(child_stale),
            "call_873_stale",
            "subagent-873-stale",
            "Audit PR #417",
            7,
            None,
            AgyTranscriptSyncOptions {
                allow_short_step_count_finalize: true,
                confirmed_short_step_count: Some(7),
                allow_idle_confirmation_finalize: false,
                confirmed_idle_step_count: None,
            },
        );
        assert_eq!(lag_stale_need_idle_confirm.terminal_status, None);
        assert!(!lag_stale_need_idle_confirm.awaiting_transcript_flush);
        assert!(lag_stale_need_idle_confirm.awaiting_idle_confirmation);

        let lag_stale_confirmed = sync_agy_transcript_with_options(
            &stale_path,
            Some(&acp_dir),
            Some(child_stale),
            "call_873_stale",
            "subagent-873-stale",
            "Audit PR #417",
            7,
            None,
            AgyTranscriptSyncOptions {
                allow_short_step_count_finalize: true,
                confirmed_short_step_count: Some(7),
                allow_idle_confirmation_finalize: true,
                confirmed_idle_step_count: Some(7),
            },
        );
        assert_eq!(lag_stale_confirmed.terminal_status, Some("completed"));
        assert_eq!(lag_stale_confirmed.final_output.as_deref(), Some(report));

        // 6. Normal completed child (`step_count == total_step_count`, fresh lmt, terminal
        //    no-tool PLANNER_RESPONSE): completes immediately with zero quiet delay.
        delivered_steps.push(json!({
            "step_index": 7,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-13T19:23:02Z",
            "model": "gemini-4-neon-high",
            "content": "Review report delivered."
        }));
        write_lines(&stale_path, &delivered_steps);
        conn.execute(
            "UPDATE conversation_summaries SET step_count = 8, last_modified_time = '2026-12-13 19:23:03.000+00:00' WHERE conversation_id = ?1",
            params![child_stale],
        )
        .expect("refresh summary");
        let immediate = sync_agy_transcript(
            &stale_path,
            Some(&acp_dir),
            Some(child_stale),
            "call_873_stale",
            "subagent-873-stale",
            "Audit PR #417",
            0,
            None,
            false,
        );
        assert_eq!(immediate.terminal_status, Some("completed"));
        assert!(!immediate.awaiting_idle_confirmation);
        assert_eq!(immediate.final_output.as_deref(), Some(report));
    }

    #[test]
    fn keeps_subagent_running_while_descendant_subagent_is_active_and_respects_bounds() {
        let dir = tempdir().expect("tempdir");
        let acp_dir = dir.path().join("antigravity-cli");
        fs::create_dir_all(&acp_dir).expect("mkdir acp_dir");
        let conn = create_summary_db(&acp_dir);

        let root_parent = "parent-conv-914";
        let child_id = "child-conv-914";
        let logs_dir = acp_dir
            .join("brain")
            .join(child_id)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs_dir).expect("mkdir logs");
        let transcript_path = logs_dir.join("transcript.jsonl");

        let steps = [
            json!({
                "step_index": 0,
                "source": "SYSTEM",
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "created_at": "2026-12-23T06:00:00Z",
                "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-23T06:00:00Z sender={root_parent} priority=MESSAGE_PRIORITY_HIGH content=Delegate nested audits\n</SYSTEM_MESSAGE>")
            }),
            json!({
                "step_index": 1,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-23T06:01:00Z",
                "tool_calls": [{
                    "name": "send_message",
                    "args": {
                        "Message": "\"Interim progress update: waiting on nested subagent\"",
                        "Recipient": format!("\"{root_parent}\"")
                    }
                }]
            }),
            json!({
                "step_index": 2,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-23T06:01:01Z",
                "content": format!("Created At: 2026-12-23T14:01:01+08:00\nMessage sent to \"{root_parent}\".")
            }),
        ];
        fs::write(
            &transcript_path,
            steps
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .expect("write transcript");

        let upsert_row = |id: &str,
                          parent: &str,
                          status: &str,
                          not_fully_idle: i64,
                          killed: i64,
                          step_count: i64| {
            conn.execute(
                "INSERT OR REPLACE INTO conversation_summaries (
                    conversation_id, status, agent_name, parent_conversation_id,
                    not_fully_idle, killed, step_count, last_modified_time
                 ) VALUES (?1, ?2, 'research', ?3, ?4, ?5, ?6, '2026-12-23 06:01:05.000+00:00')",
                params![id, status, parent, not_fully_idle, killed, step_count],
            )
            .expect("upsert summary");
        };

        let sync_child = |opts: AgyTranscriptSyncOptions| {
            sync_agy_transcript_with_options(
                &transcript_path,
                Some(&acp_dir),
                Some(child_id),
                "call_914",
                "subagent-914",
                "Delegate nested audits",
                0,
                None,
                opts,
            )
        };

        // 1. Orphaned non-subagent background task (`not_fully_idle = 1`, no descendants)
        //    still finalizes immediately as `completed`.
        upsert_row(child_id, root_parent, "CASCADE_RUN_STATUS_IDLE", 1, 0, 3);
        let orphan_only = sync_child(AgyTranscriptSyncOptions::default());
        assert_eq!(orphan_only.terminal_status, Some("completed"));

        // 2. Active direct child (`depth = 1`, RUNNING) keeps parent subagent running.
        upsert_row("desc-1", child_id, "CASCADE_RUN_STATUS_RUNNING", 1, 0, 2);
        let with_running_child = sync_child(AgyTranscriptSyncOptions::default());
        assert_eq!(with_running_child.terminal_status, None);
        assert!(!with_running_child.awaiting_idle_confirmation);

        // Also blocks `summary_step_count_behind` quiet-idle finalization while descendant is active.
        upsert_row(child_id, root_parent, "CASCADE_RUN_STATUS_IDLE", 1, 0, 2);
        let behind_with_active_child = sync_child(AgyTranscriptSyncOptions {
            allow_idle_confirmation_finalize: true,
            confirmed_idle_step_count: Some(3),
            ..AgyTranscriptSyncOptions::default()
        });
        assert_eq!(behind_with_active_child.terminal_status, None);
        assert!(!behind_with_active_child.awaiting_idle_confirmation);

        // 3. Active nested descendant at depth 4 (`desc-1..desc-3` idle, `desc-4` IDLE + not_fully_idle)
        //    still keeps `child_id` running.
        upsert_row(child_id, root_parent, "CASCADE_RUN_STATUS_IDLE", 1, 0, 3);
        upsert_row("desc-1", child_id, "CASCADE_RUN_STATUS_IDLE", 0, 0, 4);
        upsert_row("desc-2", "desc-1", "CASCADE_RUN_STATUS_IDLE", 0, 0, 4);
        upsert_row("desc-3", "desc-2", "CASCADE_RUN_STATUS_IDLE", 0, 0, 4);
        upsert_row("desc-4", "desc-3", "CASCADE_RUN_STATUS_IDLE", 1, 0, 4);
        let depth4_active = sync_child(AgyTranscriptSyncOptions::default());
        assert_eq!(depth4_active.terminal_status, None);

        // 4. Depth 5 active descendant is outside MAX_AGY_DESCENDANT_DEPTH (4), so when depth 1..4
        //    are idle/terminal the walk terminates cleanly and allows completion.
        upsert_row("desc-4", "desc-3", "CASCADE_RUN_STATUS_IDLE", 0, 0, 4);
        upsert_row("desc-5", "desc-4", "CASCADE_RUN_STATUS_RUNNING", 1, 0, 2);
        let depth5_ignored = sync_child(AgyTranscriptSyncOptions::default());
        assert_eq!(depth5_ignored.terminal_status, Some("completed"));

        // 5. Terminal descendants (`ERROR`, `FAILED`, `CANCELLED`, `killed = 1`) do not block completion.
        conn.execute(
            "DELETE FROM conversation_summaries WHERE conversation_id LIKE 'desc-%'",
            [],
        )
        .expect("clear desc");
        upsert_row("desc-error", child_id, "CASCADE_RUN_STATUS_ERROR", 1, 0, 2);
        upsert_row("desc-fail", child_id, "CASCADE_RUN_STATUS_FAILED", 1, 0, 2);
        upsert_row(
            "desc-cancel",
            child_id,
            "CASCADE_RUN_STATUS_CANCELLED",
            1,
            0,
            2,
        );
        upsert_row(
            "desc-killed",
            child_id,
            "CASCADE_RUN_STATUS_RUNNING",
            1,
            1,
            2,
        );
        let terminal_descendants = sync_child(AgyTranscriptSyncOptions::default());
        assert_eq!(terminal_descendants.terminal_status, Some("completed"));

        // Text/real boolean encodings in `numeric` columns are decoded accurately.
        conn.execute(
            "INSERT OR REPLACE INTO conversation_summaries (
                conversation_id, status, agent_name, parent_conversation_id,
                not_fully_idle, killed, step_count, last_modified_time
             ) VALUES ('desc-text-active', 'CASCADE_RUN_STATUS_IDLE', 'research', ?1, 'true', 'false', 2, '2026-12-23 06:01:05.000+00:00')",
            params![child_id],
        )
        .expect("insert text flag row");
        assert!(has_active_descendant_on_conn(&conn, child_id));
        conn.execute(
            "UPDATE conversation_summaries SET not_fully_idle = 0.0, killed = 'true' WHERE conversation_id = 'desc-text-active'",
            [],
        )
        .expect("update text flag row");
        assert!(!has_active_descendant_on_conn(&conn, child_id));

        // 6. Cycles in `parent_conversation_id` (reachable self-loop and multi-node cycle back to
        //    `child_id`) terminate cleanly without infinite recursion.
        conn.execute(
            "DELETE FROM conversation_summaries WHERE conversation_id LIKE 'desc-%'",
            [],
        )
        .expect("clear desc");
        conn.execute(
            "UPDATE conversation_summaries SET parent_conversation_id = ?1 WHERE conversation_id = ?1",
            params![child_id],
        )
        .expect("self loop");
        assert!(!has_active_descendant_on_conn(&conn, child_id));

        upsert_row("desc-cycle-1", child_id, "CASCADE_RUN_STATUS_IDLE", 0, 0, 2);
        upsert_row(
            "desc-cycle-2",
            "desc-cycle-1",
            "CASCADE_RUN_STATUS_IDLE",
            0,
            0,
            2,
        );
        conn.execute(
            "UPDATE conversation_summaries SET parent_conversation_id = 'desc-cycle-2' WHERE conversation_id = ?1",
            params![child_id],
        )
        .expect("multi-node cycle");
        assert!(!has_active_descendant_on_conn(&conn, child_id));

        // 7. Even if `child_id` itself reports `not_fully_idle = 0`, an active descendant keeps
        //    it non-terminal until the descendant completes.
        conn.execute(
            "DELETE FROM conversation_summaries WHERE conversation_id LIKE 'desc-%'",
            [],
        )
        .expect("clear desc");
        upsert_row(child_id, root_parent, "CASCADE_RUN_STATUS_IDLE", 0, 0, 3);
        upsert_row("desc-live", child_id, "CASCADE_RUN_STATUS_RUNNING", 1, 0, 1);
        let idle_parent_active_child = sync_child(AgyTranscriptSyncOptions::default());
        assert_eq!(idle_parent_active_child.terminal_status, None);

        // Restore `child_id` as `summary_step_count_behind` + `not_fully_idle = 1` and verify
        // quiet-idle confirmation finalizes once the descendant reaches idle state.
        upsert_row("desc-live", child_id, "CASCADE_RUN_STATUS_IDLE", 0, 0, 2);
        upsert_row(child_id, root_parent, "CASCADE_RUN_STATUS_IDLE", 1, 0, 2);
        let behind_now_complete = sync_child(AgyTranscriptSyncOptions {
            allow_idle_confirmation_finalize: true,
            confirmed_idle_step_count: Some(3),
            ..AgyTranscriptSyncOptions::default()
        });
        assert_eq!(behind_now_complete.terminal_status, Some("completed"));
    }

    #[test]
    fn descendant_check_handles_legacy_schema_sqlite_errors_and_visited_bound() {
        // 1. Legacy schema without `parent_conversation_id` falls back to `false` and allows
        //    parent completion rather than failing closed or failing summary reads.
        let legacy_dir = tempdir().expect("legacy tempdir");
        let legacy_acp_dir = legacy_dir.path().join("antigravity-cli");
        fs::create_dir_all(&legacy_acp_dir).expect("mkdir legacy acp");
        let legacy_conn = Connection::open(legacy_acp_dir.join("conversation_summaries.db"))
            .expect("open legacy db");
        legacy_conn
            .execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id text PRIMARY KEY,
                    title text NOT NULL DEFAULT '',
                    step_count integer NOT NULL DEFAULT 0,
                    last_modified_time datetime NOT NULL,
                    status text NOT NULL DEFAULT '',
                    agent_name text NOT NULL DEFAULT '',
                    not_fully_idle numeric NOT NULL DEFAULT 0,
                    killed numeric NOT NULL DEFAULT 0
                );",
            )
            .expect("legacy schema");
        legacy_conn
            .execute(
                "INSERT INTO conversation_summaries (
                    conversation_id, status, agent_name, not_fully_idle, killed, step_count, last_modified_time
                 ) VALUES ('legacy-child', 'CASCADE_RUN_STATUS_IDLE', 'research', 0, 0, 2, '2026-12-23 06:01:05.000+00:00')",
                [],
            )
            .expect("insert legacy row");
        assert!(!has_active_descendant_on_conn(&legacy_conn, "legacy-child"));
        let (summary, has_active) =
            query_agy_conversation_summary_with_descendants(&legacy_acp_dir, "legacy-child")
                .expect("legacy summary query");
        assert_eq!(summary.conversation_id, "legacy-child");
        assert!(!has_active);

        // 2. Missing `conversation_summaries` table fails closed (`true`).
        let empty_conn = Connection::open_in_memory().expect("open empty db");
        assert!(has_active_descendant_on_conn(
            &empty_conn,
            "missing-table-child"
        ));

        // 3. Transient SQLite lock (`SQLITE_BUSY`) during schema/descendant lookup fails closed (`true`)
        //    instead of failing open (`false`).
        let busy_dir = tempdir().expect("busy tempdir");
        let busy_acp_dir = busy_dir.path().join("antigravity-cli");
        fs::create_dir_all(&busy_acp_dir).expect("mkdir busy acp");
        let writer_conn = create_summary_db(&busy_acp_dir);
        writer_conn
            .execute(
                "INSERT INTO conversation_summaries (
                    conversation_id, status, agent_name, parent_conversation_id,
                    not_fully_idle, killed, step_count, last_modified_time
                 ) VALUES ('busy-parent', 'CASCADE_RUN_STATUS_IDLE', 'research', 'root', 0, 0, 2, '2026-12-23 06:01:05.000+00:00')",
                [],
            )
            .expect("insert busy row");
        let reader_conn = Connection::open_with_flags(
            busy_acp_dir.join("conversation_summaries.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .expect("open readonly reader");
        reader_conn
            .busy_timeout(Duration::from_millis(0))
            .expect("zero busy timeout");
        writer_conn
            .execute_batch("BEGIN EXCLUSIVE")
            .expect("acquire exclusive lock");
        assert!(
            has_active_descendant_on_conn(&reader_conn, "busy-parent"),
            "SQLITE_BUSY on schema guard must fail closed"
        );
        writer_conn.execute_batch("ROLLBACK").expect("release lock");
        assert!(
            !has_active_descendant_on_conn(&reader_conn, "busy-parent"),
            "once lock is released with no descendants, check returns false"
        );

        // 4. `MAX_AGY_DESCENDANT_VISITED` bounds the BFS frontier cleanly without hitting
        //    SQLite parameter limits even with > MAX_AGY_DESCENDANT_VISITED wide children.
        let wide_dir = tempdir().expect("wide tempdir");
        let wide_acp_dir = wide_dir.path().join("antigravity-cli");
        fs::create_dir_all(&wide_acp_dir).expect("mkdir wide acp");
        let wide_conn = create_summary_db(&wide_acp_dir);
        let wide_root = "wide-root";
        wide_conn.execute_batch("BEGIN").expect("begin wide batch");
        wide_conn
            .execute(
                "INSERT INTO conversation_summaries (
                    conversation_id, status, agent_name, parent_conversation_id,
                    not_fully_idle, killed, step_count, last_modified_time
                 ) VALUES (?1, 'CASCADE_RUN_STATUS_IDLE', 'research', 'top', 0, 0, 2, '2026-12-23 06:01:05.000+00:00')",
                params![wide_root],
            )
            .expect("insert wide root");
        for idx in 0..(MAX_AGY_DESCENDANT_VISITED + 20) {
            let child = format!("wide-child-{idx:04}");
            wide_conn
                .execute(
                    "INSERT INTO conversation_summaries (
                        conversation_id, status, agent_name, parent_conversation_id,
                        not_fully_idle, killed, step_count, last_modified_time
                     ) VALUES (?1, 'CASCADE_RUN_STATUS_IDLE', 'research', ?2, 0, 0, 2, '2026-12-23 06:01:05.000+00:00')",
                    params![child, wide_root],
                )
                .expect("insert wide child");
        }
        // Depth-2 active child under the first direct child is within the bounded frontier.
        wide_conn
            .execute(
                "INSERT INTO conversation_summaries (
                    conversation_id, status, agent_name, parent_conversation_id,
                    not_fully_idle, killed, step_count, last_modified_time
                 ) VALUES ('wide-grandchild-active', 'CASCADE_RUN_STATUS_RUNNING', 'research', 'wide-child-0000', 1, 0, 1, '2026-12-23 06:01:05.000+00:00')",
                [],
            )
            .expect("insert wide grandchild");
        wide_conn
            .execute_batch("COMMIT")
            .expect("commit wide batch");
        assert!(has_active_descendant_on_conn(&wide_conn, wide_root));
        wide_conn
            .execute(
                "UPDATE conversation_summaries SET status = 'CASCADE_RUN_STATUS_IDLE', not_fully_idle = 0 WHERE conversation_id = 'wide-grandchild-active'",
                [],
            )
            .expect("idle wide grandchild");
        assert!(!has_active_descendant_on_conn(&wide_conn, wide_root));
    }

    #[test]
    fn bound_command_json_for_history_strips_inline_image_base64_before_size_truncation() {
        let huge_b64 = "F".repeat(70_000);
        let bounded = bound_command_json_for_history(json!({
            "id": "step-img",
            "output": format!("start data:image/png;base64,{huge_b64} end")
        }));
        assert_eq!(
            bounded["output"],
            json!("start [omitted data:image/png base64, ~52500 bytes] end")
        );
    }

    #[test]
    fn list_agy_resumable_conversations_drops_zero_step_rows_without_consuming_scan_limit() {
        let dir = tempdir().expect("tempdir");
        let acp_dir = dir.path().join("antigravity-cli");
        fs::create_dir_all(&acp_dir).expect("mkdir acp_dir");

        let conn = Connection::open(acp_dir.join("conversation_summaries.db")).expect("open db");
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                preview TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT '',
                agent_name TEXT NOT NULL DEFAULT '',
                parent_conversation_id TEXT NOT NULL DEFAULT '',
                workspace_uris TEXT NOT NULL DEFAULT '',
                not_fully_idle INTEGER NOT NULL DEFAULT 0,
                killed INTEGER NOT NULL DEFAULT 0,
                step_count INTEGER,
                last_modified_time TEXT NOT NULL DEFAULT ''
            );",
        )
        .expect("schema");

        // Seed 15 newer never-used rows (step_count = 0, -1, or NULL, even with a default title).
        for idx in 0..15 {
            let step_val: Option<i64> = match idx % 3 {
                0 => Some(0),
                1 => Some(-1),
                _ => None,
            };
            conn.execute(
                "INSERT INTO conversation_summaries VALUES
                 (?1, 'New conversation', '', 'CASCADE_RUN_STATUS_IDLE', '', '', '[\"file:///repo/ads\"]', 0, 0, ?2, ?3)",
                params![
                    format!("conv-zero-{idx:02}"),
                    step_val,
                    format!("2026-12-25 12:{idx:02}:00+00:00"),
                ],
            )
            .expect("insert zero-step row");
        }
        // Seed 1 single-step row and 3 older multi-step real conversations.
        conn.execute(
            "INSERT INTO conversation_summaries VALUES
              ('conv-single-1', 'Single Step', 'One prompt', 'CASCADE_RUN_STATUS_IDLE', '', '', '[\"file:///repo/ads\"]', 0, 0, 1, '2026-12-25 11:04:00+00:00'),
              ('conv-real-3', 'Real 3', 'Third', 'CASCADE_RUN_STATUS_IDLE', '', '', '[\"file:///repo/ads\"]', 0, 0, 8, '2026-12-25 11:03:00+00:00'),
              ('conv-real-2', 'Real 2', 'Second', 'CASCADE_RUN_STATUS_IDLE', '', '', '[\"file:///repo/ads\"]', 0, 0, 6, '2026-12-25 11:02:00+00:00'),
              ('conv-real-1', 'Real 1', 'First', 'CASCADE_RUN_STATUS_IDLE', '', '', '[\"file:///repo/ads\"]', 0, 0, 4, '2026-12-25 11:01:00+00:00')",
            [],
        )
        .expect("insert real rows");
        drop(conn);

        let listed = list_agy_resumable_conversations(&acp_dir, 4).expect("list");
        let ids: Vec<&str> = listed.iter().map(|c| c.conversation_id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["conv-single-1", "conv-real-3", "conv-real-2", "conv-real-1"],
            "zero-step rows must be excluded and never consume the bounded scan limit"
        );
    }

    #[test]
    fn read_agy_backfill_with_usage_sums_input_cache_and_output_of_latest_planner_step() {
        let dir = tempdir().expect("tempdir");
        let acp_dir = dir.path().join("antigravity-cli");
        let conv_id = "conv-usage-1";
        let logs_dir = acp_dir
            .join("brain")
            .join(conv_id)
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&logs_dir).expect("mkdir logs");
        let transcript = [
            json!({
                "step_index": 0,
                "type": "USER_INPUT",
                "source": "USER",
                "created_at": "2026-12-31T09:59:00Z",
                "content": "Summarize diff"
            }),
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-31T10:00:12Z",
                "model": "gemini-4-neon-xhigh",
                "input_tokens": 4_227,
                "cache_read_tokens": 368_694,
                "output_tokens": 366,
                "content": "Intermediate step"
            }),
            json!({
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-31T10:00:22Z",
                "model": "gemini-4-neon-xhigh",
                "input_tokens": 2_434,
                "cache_read_tokens": 370_874,
                "output_tokens": 801,
                "content": "Final summary"
            }),
            // A trailing zero-token or cancelled step after switching models must not decouple
            // `usage.model` from the step that actually produced `latest_used`.
            json!({
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "status": "ERROR",
                "created_at": "2026-12-31T10:01:00Z",
                "model": "claude-opus-4-6-thinking-high",
                "input_tokens": 0,
                "cache_read_tokens": 0,
                "output_tokens": 0,
                "content": ""
            }),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
        std::fs::write(logs_dir.join("transcript.jsonl"), transcript).expect("write transcript");

        let (messages, usage) = read_agy_backfill_with_usage(&acp_dir, conv_id, 100, 4000);
        assert_eq!(messages.len(), 3);
        let usage = usage.expect("agy usage");
        assert_eq!(usage.used, Some(374_109));
        assert_eq!(usage.size, None);
        assert_eq!(usage.model.as_deref(), Some("gemini-4-neon-xhigh"));
    }
}
