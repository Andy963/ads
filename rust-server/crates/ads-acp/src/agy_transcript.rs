use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::Duration;

use ads_state::{PromptExecutionMetadata, build_client_message_history_kind};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::bridge::{
    build_subagent_card_summary, build_unified_diff_section, parse_agy_spawn_json_from_text,
};

const MAX_AGY_TOOL_OUTPUT_CHARS: usize = 64_000;
const MAX_AGY_ASSISTANT_TEXT_CHARS: usize = 256_000;
const MAX_AGY_CARD_STEPS: usize = 64;
const DISCOVERY_TIMESTAMP_WINDOW_MS: i64 = 120_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyChildDiscovery {
    pub upstream_conversation_id: String,
    pub transcript_path: PathBuf,
    pub acp_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyConversationSummary {
    pub conversation_id: String,
    pub title: String,
    pub status: String,
    pub agent_name: String,
    pub parent_conversation_id: String,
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
    pub terminal_status: Option<&'static str>,
    pub summary_row: Option<AgyConversationSummary>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawTranscriptStep {
    #[serde(default)]
    step_index: Option<i64>,
    #[serde(rename = "type", default)]
    step_type: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    model: Option<String>,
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

#[derive(Debug, Clone)]
struct PendingToolCall {
    step_id: String,
    kind: String,
    title: String,
    detail: Option<String>,
    skip_generic_card: bool,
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

pub fn agy_transcript_path_for(acp_dir: &Path, conversation_id: &str) -> PathBuf {
    acp_dir
        .join("brain")
        .join(conversation_id.trim())
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl")
}

/// Parses RFC3339 or SQLite/Go UTC timestamps (e.g. `2026-12-01T04:43:17Z` or
/// `2026-12-01 04:45:22.824472884+00:00`) into Unix epoch milliseconds.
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
        let digits_len = after_dot
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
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
    } else if (rest.starts_with('+') || rest.starts_with('-')) && rest.len() >= 6 {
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

/// Opens `<acp_dir>/conversation_summaries.db` in read-only, non-blocking mode and queries a row.
pub fn query_agy_conversation_summary(
    acp_dir: &Path,
    conversation_id: &str,
) -> Option<AgyConversationSummary> {
    let db_path = acp_dir.join("conversation_summaries.db");
    if !db_path.is_file() {
        return None;
    }
    let conn = open_readonly_sqlite(&db_path)?;
    conn.query_row(
        "SELECT conversation_id, title, status, agent_name, parent_conversation_id,
                not_fully_idle, killed, step_count, last_modified_time
         FROM conversation_summaries
         WHERE conversation_id = ?1",
        params![conversation_id.trim()],
        map_summary_row,
    )
    .optional()
    .ok()
    .flatten()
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
    let not_fully_idle = row.get::<_, i64>(5).unwrap_or(0) != 0;
    let killed = row.get::<_, i64>(6).unwrap_or(0) != 0;
    Ok(AgyConversationSummary {
        conversation_id: row.get(0)?,
        title: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
        status: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
        agent_name: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
        parent_conversation_id: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
        not_fully_idle,
        killed,
        step_count: row.get::<_, i64>(7).unwrap_or(0),
        last_modified_ms: parse_agy_timestamp_ms(&last_mod),
    })
}

/// Discovers the on-disk Antigravity ACP child `transcript.jsonl` and upstream conversation ID
/// using explicit hints, the parent conversation's transcript, or `conversation_summaries.db`.
#[allow(clippy::too_many_arguments)]
pub fn discover_agy_child_transcript(
    explicit_transcript_path: Option<&str>,
    explicit_upstream_id: Option<&str>,
    parent_upstream_session_id: Option<&str>,
    prompt: &str,
    role: &str,
    started_at_ms: i64,
    data_dirs: &[PathBuf],
    claimed_upstream_ids: &HashSet<String>,
) -> Option<AgyChildDiscovery> {
    // 1. Explicit transcript path (e.g. from ToolCallUpdate logAbsoluteUri).
    if let Some(path_str) = explicit_transcript_path
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        let path = PathBuf::from(path_str);
        if path.is_file() {
            let (acp_dir, derived_id) = derive_acp_dir_and_conv_id(&path);
            let conv_id = explicit_upstream_id
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
                .or(derived_id);
            if let (Some(acp_dir), Some(upstream_conversation_id)) = (acp_dir, conv_id) {
                return Some(AgyChildDiscovery {
                    upstream_conversation_id,
                    transcript_path: path,
                    acp_dir,
                });
            }
        }
    }

    // 2. Explicit upstream conversation ID searched across candidate AGY data dirs.
    if let Some(conv_id) = explicit_upstream_id
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        for dir in data_dirs {
            let candidate = agy_transcript_path_for(dir, conv_id);
            if candidate.is_file() {
                return Some(AgyChildDiscovery {
                    upstream_conversation_id: conv_id.to_string(),
                    transcript_path: candidate,
                    acp_dir: dir.clone(),
                });
            }
        }
    }

    let prompt_needle = normalize_prompt_needle(prompt);

    // 3. Parent conversation transcript scan (`invoke_subagent` -> `Created the following subagent`).
    if let Some(parent_id) = parent_upstream_session_id
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        for dir in data_dirs {
            let parent_transcript = agy_transcript_path_for(dir, parent_id);
            if !parent_transcript.is_file() {
                continue;
            }
            if let Some(found) = discover_from_parent_transcript(
                dir,
                &parent_transcript,
                &prompt_needle,
                role,
                started_at_ms,
                claimed_upstream_ids,
            ) {
                return Some(found);
            }
        }
    }

    // 4. `conversation_summaries.db` lookup (strictly matched by prompt + timestamp window).
    let mut matches: Vec<AgyChildDiscovery> = Vec::new();
    for dir in data_dirs {
        let db_path = dir.join("conversation_summaries.db");
        if !db_path.is_file() {
            continue;
        }
        let Some(conn) = open_readonly_sqlite(&db_path) else {
            continue;
        };
        let rows: Vec<AgyConversationSummary> = if let Some(parent_id) = parent_upstream_session_id
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            let Ok(mut stmt) = conn.prepare(
                "SELECT conversation_id, title, status, agent_name, parent_conversation_id,
                        not_fully_idle, killed, step_count, last_modified_time
                 FROM conversation_summaries
                 WHERE parent_conversation_id = ?1
                 ORDER BY last_modified_time DESC
                 LIMIT 32",
            ) else {
                continue;
            };
            stmt.query_map(params![parent_id], map_summary_row)
                .ok()
                .map(|iter| iter.flatten().collect())
                .unwrap_or_default()
        } else {
            let Ok(mut stmt) = conn.prepare(
                "SELECT conversation_id, title, status, agent_name, parent_conversation_id,
                        not_fully_idle, killed, step_count, last_modified_time
                 FROM conversation_summaries
                 WHERE parent_conversation_id != ''
                 ORDER BY last_modified_time DESC
                 LIMIT 64",
            ) else {
                continue;
            };
            stmt.query_map([], map_summary_row)
                .ok()
                .map(|iter| iter.flatten().collect())
                .unwrap_or_default()
        };

        for row in rows {
            if claimed_upstream_ids.contains(&row.conversation_id) {
                continue;
            }
            let transcript = agy_transcript_path_for(dir, &row.conversation_id);
            if !transcript.is_file() {
                continue;
            }
            if matches_child_step0(&transcript, &prompt_needle, started_at_ms) {
                matches.push(AgyChildDiscovery {
                    upstream_conversation_id: row.conversation_id,
                    transcript_path: transcript,
                    acp_dir: dir.clone(),
                });
            }
        }
    }

    if matches.len() == 1 {
        return matches.into_iter().next();
    }
    // If multiple matches exist (e.g. identical retry prompt), pick the one closest to started_at_ms.
    matches.into_iter().min_by_key(|cand| {
        read_step0_timestamp_ms(&cand.transcript_path)
            .map(|ts| (ts - started_at_ms).abs())
            .unwrap_or(i64::MAX)
    })
}

fn discover_from_parent_transcript(
    acp_dir: &Path,
    parent_transcript: &Path,
    prompt_needle: &str,
    role: &str,
    started_at_ms: i64,
    claimed_upstream_ids: &HashSet<String>,
) -> Option<AgyChildDiscovery> {
    let steps = read_raw_steps(parent_transcript);
    if steps.is_empty() {
        return None;
    }
    let mut best: Option<(i64, AgyChildDiscovery)> = None;
    let mut pending_invoke_calls: VecDeque<(String, String, Option<i64>)> = VecDeque::new();

    for (idx, step) in steps.iter().enumerate() {
        let step_type = step.step_type.as_deref().unwrap_or("");
        let step_ts = step
            .created_at
            .as_deref()
            .and_then(parse_agy_timestamp_ms);
        if step_type == "PLANNER_RESPONSE" {
            pending_invoke_calls.clear();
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
                        .or_else(|| tc.args.get("TypeName"))
                        .and_then(unwrap_agy_arg_string)
                        .unwrap_or_default();
                    pending_invoke_calls.push_back((tc_prompt, tc_role, step_ts));
                } else {
                    pending_invoke_calls.push_back((String::new(), String::new(), step_ts));
                }
            }
        } else if step_type == "GENERIC" {
            let Some((tc_prompt, tc_role, call_ts)) = pending_invoke_calls.pop_front() else {
                continue;
            };
            let Some(content) = step.content.as_deref() else {
                continue;
            };
            if !content.contains("Created the following subagent:") {
                continue;
            }
            let (conv_id_opt, path_opt) = parse_agy_spawn_json_from_text(content);
            let Some(conv_id) = conv_id_opt else {
                continue;
            };
            if claimed_upstream_ids.contains(&conv_id) {
                continue;
            }
            let transcript_path = path_opt
                .map(PathBuf::from)
                .unwrap_or_else(|| agy_transcript_path_for(acp_dir, &conv_id));
            if !transcript_path.is_file() {
                continue;
            }
            let prompt_match = !prompt_needle.is_empty()
                && normalize_prompt_needle(&tc_prompt).starts_with(prompt_needle);
            let role_match = !role.trim().is_empty()
                && !tc_role.trim().is_empty()
                && tc_role.trim().eq_ignore_ascii_case(role.trim());
            let time_delta = call_ts
                .or(step_ts)
                .map(|ts| (ts - started_at_ms).abs())
                .unwrap_or(0);
            if !prompt_match && !(role_match && time_delta <= DISCOVERY_TIMESTAMP_WINDOW_MS) {
                // Also verify against child's own step 0 in case parent's Prompt arg was truncated.
                if !matches_child_step0(&transcript_path, prompt_needle, started_at_ms) {
                    continue;
                }
            }
            let score = time_delta - if prompt_match { 10_000 } else { 0 } - (idx as i64);
            let (derived_acp_dir, _) = derive_acp_dir_and_conv_id(&transcript_path);
            let discovery = AgyChildDiscovery {
                upstream_conversation_id: conv_id,
                transcript_path,
                acp_dir: derived_acp_dir.unwrap_or_else(|| acp_dir.to_path_buf()),
            };
            if best.as_ref().is_none_or(|(best_score, _)| score < *best_score) {
                best = Some((score, discovery));
            }
        }
    }
    best.map(|(_, d)| d)
}

fn normalize_prompt_needle(prompt: &str) -> String {
    prompt
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(120)
        .collect()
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

fn matches_child_step0(transcript_path: &Path, prompt_needle: &str, started_at_ms: i64) -> bool {
    if prompt_needle.is_empty() {
        return false;
    }
    let Some(step0) = read_step0(transcript_path) else {
        return false;
    };
    if let Some(ts) = step0
        .created_at
        .as_deref()
        .and_then(parse_agy_timestamp_ms)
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
    let hay = normalize_prompt_needle(&extracted);
    if hay.is_empty() {
        return false;
    }
    hay.starts_with(prompt_needle) || prompt_needle.starts_with(&hay)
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

    let summary_row = effective_acp_dir
        .zip(effective_conv_id)
        .and_then(|(dir, conv_id)| query_agy_conversation_summary(dir, conv_id));
    result.summary_row = summary_row.clone();

    let mut steps = read_raw_steps(transcript_path);
    result.total_step_count = steps.len() as i64;
    if steps.is_empty() {
        return result;
    }

    // Hydrate any truncated fields from sibling `transcript_full.jsonl` for steps we need
    // to emit OR for any `PLANNER_RESPONSE` containing a `send_message` call (so we always
    // recover the full verdict report for card preview & final result).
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
                .any(|tc| tc.name == "send_message");
            (is_new || has_send_message).then_some(idx)
        })
        .collect();
    if !needed_full.is_empty() {
        let full_map = load_full_steps_for(transcript_path, &needed_full);
        for (pos, step) in steps.iter_mut().enumerate() {
            let idx = step.step_index.unwrap_or(pos as i64);
            if let Some(full) = full_map.get(&idx) {
                if step.truncated_fields.iter().any(|f| f == "thinking")
                    && full.thinking.is_some()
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

    let summary_is_terminal_idle = summary_row.as_ref().is_some_and(|row| {
        let upper = row.status.to_ascii_uppercase();
        (upper == "CASCADE_RUN_STATUS_IDLE" && !row.not_fully_idle)
            || upper.contains("ERROR")
            || upper.contains("FAILED")
            || upper.contains("CANCEL")
            || row.killed
    });

    let child_cmid = format!("subagent:{subagent_id}");
    let normalized_initial_prompt = normalize_prompt_needle(initial_prompt);
    let mut pending_tools: VecDeque<PendingToolCall> = VecDeque::new();
    let mut latest_send_message_report: Option<String> = None;
    let mut latest_assistant_content: Option<String> = None;
    let mut persisted_until = already_ingested_steps.max(0);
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
        let step_idx_label = step.step_index.unwrap_or(pos_i64);

        match step_type {
            "USER_INPUT" => {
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
                if let Some(raw) = step.content.as_deref()
                    && let Some(parsed) = parse_agy_system_message(raw)
                {
                    if pos == 0 {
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
                    } else if !parsed.is_task_notification {
                        // Follow-up message from parent or peer agent in multi-turn subagent thread.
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
                }
            }
            "PLANNER_RESPONSE" => {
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
                    let bounded = truncate_agy_chars(thinking, MAX_AGY_ASSISTANT_TEXT_CHARS);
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
                        if let Some(report) = report_msg {
                            let bounded =
                                truncate_agy_chars(&report, MAX_AGY_ASSISTANT_TEXT_CHARS);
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
                        pending_tools.push_back(PendingToolCall {
                            step_id,
                            kind: "tool".to_string(),
                            title: "send_message".to_string(),
                            detail: None,
                            skip_generic_card: true,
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
                            patch: None,
                        });
                        continue;
                    }

                    let pending = describe_agy_tool_call(&step_id, tool_name, &tc.args);
                    if is_new {
                        // Emit running command card immediately when tool call is planned.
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
                    let bounded = truncate_agy_chars(content, MAX_AGY_ASSISTANT_TEXT_CHARS);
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
                        if is_new && !is_trailing_running {
                            persisted_until = persisted_until.max(pos_i64 + 1);
                        }
                        continue;
                    }
                    push_agy_card_step(
                        &mut result.card_steps,
                        &pending.step_id,
                        &pending.kind,
                        &pending.title,
                        step_status,
                        exit_code,
                    );
                    if is_new {
                        let bounded_output = (!cleaned_output.is_empty())
                            .then(|| truncate_agy_chars(&cleaned_output, MAX_AGY_TOOL_OUTPUT_CHARS));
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
                        let command_value = Value::Object(cmd);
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
                            result.new_events.push(AgyChildEvent {
                                event: json!({
                                    "type": "patch",
                                    "clientMessageId": child_cmid,
                                    "eventId": format!("patch:{subagent_id}:{}", pending.step_id),
                                    "ts": step_ts,
                                    "patch": patch_value,
                                }),
                                persist_history: Some(json!({
                                    "role": "status",
                                    "text": patch_value.to_string(),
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
    if let Some(row) = summary_row.as_ref() {
        let upper = row.status.trim().to_ascii_uppercase();
        let all_known_steps_ingested = row.step_count <= 0
            || result.new_ingested_step_count >= row.step_count.min(result.total_step_count);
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
            && !row.not_fully_idle
            && (row.step_count > 0 || result.final_output.is_some())
            && all_known_steps_ingested
        {
            result.terminal_status = Some("completed");
        }
    }

    let _ = child_session_id;
    result
}

fn emit_user_step(
    events: &mut Vec<AgyChildEvent>,
    child_cmid: &str,
    step_idx: i64,
    text: &str,
    model: Option<&str>,
    ts: i64,
) {
    let history_kind = build_client_message_history_kind(
        child_cmid,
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
            "clientMessageId": child_cmid,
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
        "run_command" | "manage_task" => "command",
        _ => "tool",
    };

    let (title, detail, patch) = match lower.as_str() {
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
            let verb = if lower == "write_file" { "Write" } else { "Edit" };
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
        patch,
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
        let is_task_notification = sender
            .as_deref()
            .is_some_and(|s| s.contains("/task-"))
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

fn push_agy_card_step(
    steps: &mut Vec<Value>,
    step_id: &str,
    kind: &str,
    title: &str,
    status: &str,
    exit_code: Option<i64>,
) {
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
        return;
    }
    steps.push(val);
    if steps.len() > MAX_AGY_CARD_STEPS {
        let excess = steps.len() - MAX_AGY_CARD_STEPS;
        steps.drain(0..excess);
    }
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
            prompt,
            "research",
            started_ms,
            std::slice::from_ref(&acp_dir),
            &HashSet::new(),
        )
        .expect("discover via summaries db");
        assert_eq!(discovered.upstream_conversation_id, child_id);
        assert_eq!(discovered.transcript_path, transcript_path);

        let synced = sync_agy_transcript(
            &transcript_path,
            Some(&acp_dir),
            Some(child_id),
            "sub-797",
            "subagent-797",
            prompt,
            0,
        );
        assert_eq!(synced.new_ingested_step_count, 5);
        assert_eq!(synced.latest_model.as_deref(), Some("gemini-4-hydrogen-high"));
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
        );
        assert!(resynced.new_events.is_empty());
        assert_eq!(resynced.new_ingested_step_count, 5);
    }
}
