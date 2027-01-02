use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agy_transcript::parse_agy_timestamp_ms;

const MAX_SNIPPET_TITLE_CHARS: usize = 120;
const MAX_SNIPPET_PREVIEW_CHARS: usize = 240;
const CODEX_META_SCAN_MAX_LINES: usize = 15;
const CODEX_LIST_SCAN_MAX_LINES: usize = 2_000;
const CODEX_LIST_SCAN_MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackfillChatMessage {
    pub role: String,
    pub text: String,
    pub ts: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionContextUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl SessionContextUsage {
    pub fn is_empty(&self) -> bool {
        self.used.is_none() && self.size.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexResumableSession {
    pub session_id: String,
    pub rollout_path: PathBuf,
    pub cwd: Option<String>,
    pub title: String,
    pub preview: String,
    pub user_turns: usize,
    pub message_count: usize,
    pub scan_complete: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CodexSessionMeta {
    session_id: String,
    cwd: Option<String>,
    created_at_ms: i64,
    is_subagent: bool,
}

/// Validates that an external session identifier is safe for lookups and filename matching
/// (no path separators, parent traversal, or control characters).
pub fn is_safe_session_id(session_id: &str) -> bool {
    let trimmed = session_id.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 160
        && !trimmed.contains("..")
        && trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

/// Strips Antigravity `<USER_REQUEST>...</USER_REQUEST>` envelopes (ignoring trailing
/// `<ADDITIONAL_METADATA>` / `<USER_SETTINGS_CHANGE>` tags), ADR 0089
/// `<ads_context_handoff>...</ads_context_handoff>` envelopes, and legacy
/// `[Recent Conversation History]` bootstrap blocks so titles, previews, and
/// backfilled chat items reflect only the actual user message.
pub fn strip_ads_bootstrap_history_prefix(raw: &str) -> String {
    let mut text = raw.trim();
    if let Some(after_open) = text.strip_prefix("<USER_REQUEST>") {
        let inner = match after_open.find("</USER_REQUEST>") {
            Some(close_idx) => &after_open[..close_idx],
            None => after_open,
        };
        text = inner.trim();
    } else {
        for tag in ["<ADDITIONAL_METADATA>", "<USER_SETTINGS_CHANGE>"] {
            if let Some(idx) = text.find(tag) {
                text = text[..idx].trim();
            }
        }
    }
    let stripped_handoff = ads_runtime::strip_context_handoff_prefix(text);
    let text = stripped_handoff.as_str();
    if text.starts_with("[Recent Conversation History]\n")
        || text.starts_with("[Recent Conversation History]\r\n")
    {
        let normalized = text.replace("\r\n", "\n");
        if let Some((_, tail)) = normalized.rsplit_once("\n\n") {
            let trimmed_tail = tail.trim();
            if !trimmed_tail.is_empty()
                && !trimmed_tail.starts_with("User: ")
                && !trimmed_tail.starts_with("Assistant: ")
            {
                return trimmed_tail.to_string();
            }
        }
        if let Some(last_line) = normalized
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
        {
            if !last_line.starts_with("[Recent Conversation History]")
                && !last_line.starts_with("User: ")
                && !last_line.starts_with("Assistant: ")
            {
                return last_line.to_string();
            }
        }
        return String::new();
    }
    text.to_string()
}

/// Returns true when a Codex `role: "user"` rollout item is actually a synthetic
/// CLI/harness context wrapper rather than a real user message.
pub fn is_codex_boilerplate_user_text(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.is_empty()
        || trimmed.starts_with("# AGENTS.md instructions")
        || trimmed.starts_with("<INSTRUCTIONS>")
        || trimmed.starts_with("<environment_context>")
        || trimmed.starts_with("<permissions instructions>")
        || trimmed.starts_with("<user_instructions>")
        || trimmed.starts_with("<collaboration_mode>")
        || trimmed.starts_with("<turn_aborted>")
}

pub fn truncate_text_chars(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || max_chars == 0 {
        return String::new();
    }
    let mut chars = trimmed.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

pub fn compact_snippet(raw: &str, max_chars: usize) -> String {
    let single_line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_text_chars(&single_line, max_chars)
}

/// Scans `$CODEX_HOME/sessions` for `rollout-*.jsonl` files (newest first, up to `max_files`
/// resumable sessions within a bounded file inspection cap), skipping child subagent rollouts,
/// never-used zero-turn rollouts, and non-matching workspaces (when `workspace_filter` is
/// supplied).
pub fn list_codex_resumable_sessions(
    codex_home: &Path,
    max_files: usize,
    workspace_filter: Option<&Path>,
) -> Result<Vec<CodexResumableSession>, String> {
    let sessions_root = codex_home.join("sessions");
    if !sessions_root.is_dir() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    collect_rollout_files(&sessions_root, &mut files)?;
    files.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
    let max_inspect = if max_files > 0 {
        max_files.saturating_mul(16).max(4_096)
    } else {
        usize::MAX
    };

    let filter_paths = workspace_filter.map(normalize_workspace_filter);

    let mut sessions = Vec::new();
    for (path, mtime_ms) in files.into_iter().take(max_inspect) {
        if let Some(session) = summarize_codex_rollout(&path, mtime_ms, filter_paths.as_ref()) {
            sessions.push(session);
            if max_files > 0 && sessions.len() >= max_files {
                break;
            }
        }
    }
    sessions.sort_by(|a, b| {
        b.updated_at_ms
            .cmp(&a.updated_at_ms)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    Ok(sessions)
}

/// Finds the top-level (non-subagent) Codex rollout JSONL file whose `session_meta` ID
/// exactly matches `session_id` under `$CODEX_HOME/sessions`.
pub fn find_codex_rollout_path(codex_home: &Path, session_id: &str) -> Option<PathBuf> {
    if !is_safe_session_id(session_id) {
        return None;
    }
    let sessions_root = codex_home.join("sessions");
    if !sessions_root.is_dir() {
        return None;
    }
    let mut files = Vec::new();
    collect_rollout_files(&sessions_root, &mut files).ok()?;
    files.sort_by_key(|a| std::cmp::Reverse(a.1));

    let needle = session_id.trim();
    let suffix = format!("-{needle}.jsonl");
    for (path, _) in &files {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if name.ends_with(&suffix)
                && read_codex_session_meta(path)
                    .is_some_and(|meta| meta.session_id == needle && !meta.is_subagent)
            {
                return Some(path.clone());
            }
        }
    }
    files
        .into_iter()
        .take(200)
        .map(|(path, _)| path)
        .find(|path| {
            read_codex_session_meta(path)
                .is_some_and(|meta| meta.session_id == needle && !meta.is_subagent)
        })
}

/// Parses readable user and assistant messages from a Codex rollout JSONL file
/// for Web UI history backfill.
pub fn read_codex_backfill_messages(
    rollout_path: &Path,
    max_messages: usize,
    max_text_len: usize,
) -> Vec<BackfillChatMessage> {
    read_codex_backfill_with_usage(rollout_path, max_messages, max_text_len).0
}

/// Parses readable user/assistant messages and the latest valid context usage snapshot
/// (`token_count` `info.last_token_usage` / `info.model_context_window` and `turn_context.model`)
/// from a Codex rollout JSONL file in a single scan.
pub fn read_codex_backfill_with_usage(
    rollout_path: &Path,
    max_messages: usize,
    max_text_len: usize,
) -> (Vec<BackfillChatMessage>, Option<SessionContextUsage>) {
    let Ok(file) = File::open(rollout_path) else {
        return (Vec::new(), None);
    };
    let reader = BufReader::new(file);
    let mut response_items = Vec::new();
    let mut event_items = Vec::new();
    let mut latest_used: Option<u64> = None;
    let mut latest_size: Option<u64> = None;
    let mut latest_model: Option<String> = None;

    for line in reader.lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || (!line_might_be_message(trimmed)
                && !trimmed.contains("\"token_count\"")
                && !trimmed.contains("\"turn_context\""))
        {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let ts = value
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_agy_timestamp_ms)
            .unwrap_or(0);
        match value.get("type").and_then(Value::as_str) {
            Some("turn_context") => {
                if let Some(model) = value
                    .get("payload")
                    .and_then(|payload| payload.get("model"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    latest_model = Some(model.to_string());
                }
            }
            Some("response_item") => {
                if let Some(payload) = value.get("payload") {
                    if payload.get("type").and_then(Value::as_str) == Some("message") {
                        if let Some(msg) = parse_codex_response_message(payload, ts, max_text_len) {
                            response_items.push(msg);
                        }
                    }
                }
            }
            Some("event_msg") => {
                if let Some(payload) = value.get("payload") {
                    if payload.get("type").and_then(Value::as_str) == Some("token_count") {
                        if let Some((used, size)) = parse_codex_token_count_payload(payload) {
                            if let Some(u) = used {
                                latest_used = Some(u);
                            }
                            if let Some(s) = size {
                                latest_size = Some(s);
                            }
                        }
                    } else if let Some(msg) = parse_codex_event_message(payload, ts, max_text_len) {
                        event_items.push(msg);
                    }
                }
            }
            _ => {}
        }
    }

    let mut messages = if !response_items.is_empty() {
        response_items
    } else {
        event_items
    };

    // Collapse immediate duplicate assistant messages emitted identically in succession.
    let mut deduped: Vec<BackfillChatMessage> = Vec::with_capacity(messages.len());
    for message in messages.drain(..) {
        if let Some(prev) = deduped.last() {
            if prev.role == message.role && prev.text == message.text {
                continue;
            }
        }
        deduped.push(message);
    }

    if max_messages > 0 && deduped.len() > max_messages {
        let drop_count = deduped.len() - max_messages;
        deduped.drain(0..drop_count);
    }
    let usage = if latest_used.is_some() || latest_size.is_some() {
        Some(SessionContextUsage {
            used: latest_used,
            size: latest_size,
            model: latest_model,
        })
    } else {
        None
    };
    (deduped, usage)
}

fn parse_codex_token_count_payload(payload: &Value) -> Option<(Option<u64>, Option<u64>)> {
    let info = payload.get("info").and_then(Value::as_object)?;
    let last_usage = info.get("last_token_usage").and_then(Value::as_object);
    let used = last_usage.and_then(|usage| {
        let total = usage.get("total_tokens").and_then(Value::as_u64);
        let input = usage.get("input_tokens").and_then(Value::as_u64);
        let output = usage.get("output_tokens").and_then(Value::as_u64);
        total
            .filter(|v| *v > 0)
            .or_else(|| input.map(|i| i.saturating_add(output.unwrap_or(0))))
            .filter(|v| *v > 0)
    });
    let size = info
        .get("model_context_window")
        .and_then(Value::as_u64)
        .filter(|v| *v > 0);
    (used.is_some() || size.is_some()).then_some((used, size))
}

fn normalize_workspace_filter(path: &Path) -> (String, Option<String>) {
    let raw = path
        .to_string_lossy()
        .trim()
        .trim_end_matches('/')
        .to_string();
    let canonical = fs::canonicalize(path)
        .ok()
        .map(|p| p.to_string_lossy().trim().trim_end_matches('/').to_string());
    (raw, canonical)
}

fn cwd_matches_filter(candidate: &str, filter: &(String, Option<String>)) -> bool {
    let trimmed = candidate.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return false;
    }
    if trimmed == filter.0 || filter.1.as_deref().is_some_and(|c| trimmed == c) {
        return true;
    }
    fs::canonicalize(trimmed)
        .ok()
        .map(|p| p.to_string_lossy().trim().trim_end_matches('/').to_string())
        .is_some_and(|canon| canon == filter.0 || filter.1.as_deref().is_some_and(|c| canon == c))
}

fn is_codex_subagent_source(source: Option<&Value>) -> bool {
    match source {
        Some(Value::Object(map)) => map.contains_key("subagent"),
        Some(Value::String(s)) => s.trim().eq_ignore_ascii_case("subagent"),
        _ => false,
    }
}

fn line_might_be_message(line: &str) -> bool {
    (line.contains("\"response_item\"") && line.contains("\"message\""))
        || (line.contains("\"event_msg\"")
            && (line.contains("\"user_message\"") || line.contains("\"agent_message\"")))
}

fn collect_rollout_files(dir: &Path, out: &mut Vec<(PathBuf, i64)>) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|error| {
        format!(
            "Failed to read Codex sessions dir {}: {error}",
            dir.display()
        )
    })?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            let _ = collect_rollout_files(&path, out);
        } else if meta.is_file() {
            let is_rollout = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"));
            if is_rollout {
                let mtime_ms = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                out.push((path, mtime_ms));
            }
        }
    }
    Ok(())
}

fn read_codex_session_meta(path: &Path) -> Option<CodexSessionMeta> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);
    for line in reader
        .lines()
        .take(CODEX_META_SCAN_MAX_LINES)
        .map_while(Result::ok)
    {
        let trimmed = line.trim();
        if !trimmed.contains("\"session_meta\"") {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("session_meta") {
            continue;
        }
        let payload = value.get("payload")?;
        let session_id = payload
            .get("id")
            .or_else(|| payload.get("session_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())?
            .to_string();
        let cwd = payload
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        let created_at_ms = payload
            .get("timestamp")
            .or_else(|| value.get("timestamp"))
            .and_then(Value::as_str)
            .and_then(parse_agy_timestamp_ms)
            .unwrap_or(0);
        let is_subagent = is_codex_subagent_source(payload.get("source"));
        return Some(CodexSessionMeta {
            session_id,
            cwd,
            created_at_ms,
            is_subagent,
        });
    }
    None
}

fn summarize_codex_rollout(
    path: &Path,
    mtime_ms: i64,
    workspace_filter: Option<&(String, Option<String>)>,
) -> Option<CodexResumableSession> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);

    let mut session_id = String::new();
    let mut cwd: Option<String> = None;
    let mut created_at_ms = mtime_ms;
    let updated_at_ms = mtime_ms;
    let mut title = String::new();
    let mut preview = String::new();
    let mut user_turns = 0usize;
    let mut assistant_replies = 0usize;
    let mut message_count = 0usize;
    let mut bytes_read = 0usize;
    let mut lines_read = 0usize;
    let mut reached_eof = false;
    let mut line = String::new();

    loop {
        if lines_read >= CODEX_LIST_SCAN_MAX_LINES || bytes_read >= CODEX_LIST_SCAN_MAX_BYTES {
            break;
        }
        line.clear();
        let Ok(n) = reader.read_line(&mut line) else {
            break;
        };
        if n == 0 {
            reached_eof = true;
            break;
        }
        bytes_read += n;
        lines_read += 1;

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let is_meta = session_id.is_empty() && trimmed.contains("\"session_meta\"");
        let is_turn_ctx = cwd.is_none() && trimmed.contains("\"turn_context\"");
        let is_msg = line_might_be_message(trimmed);
        if !is_meta && !is_turn_ctx && !is_msg {
            continue;
        }

        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        match value.get("type").and_then(Value::as_str) {
            Some("session_meta") => {
                if let Some(payload) = value.get("payload") {
                    if is_codex_subagent_source(payload.get("source")) {
                        return None;
                    }
                    if let Some(id) = payload
                        .get("id")
                        .or_else(|| payload.get("session_id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                    {
                        session_id = id.to_string();
                    }
                    if let Some(meta_cwd) = payload
                        .get("cwd")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                    {
                        if let Some(filter) = workspace_filter {
                            if !cwd_matches_filter(meta_cwd, filter) {
                                return None;
                            }
                        }
                        cwd = Some(meta_cwd.to_string());
                    }
                    if let Some(ts) = payload
                        .get("timestamp")
                        .or_else(|| value.get("timestamp"))
                        .and_then(Value::as_str)
                        .and_then(parse_agy_timestamp_ms)
                    {
                        created_at_ms = ts;
                    }
                }
            }
            Some("turn_context") if cwd.is_none() => {
                if let Some(turn_cwd) = value
                    .get("payload")
                    .and_then(|p| p.get("cwd"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    if let Some(filter) = workspace_filter {
                        if !cwd_matches_filter(turn_cwd, filter) {
                            return None;
                        }
                    }
                    cwd = Some(turn_cwd.to_string());
                }
            }
            Some("response_item") => {
                if let Some(payload) = value.get("payload") {
                    if payload.get("type").and_then(Value::as_str) == Some("message") {
                        if let Some(msg) =
                            parse_codex_response_message(payload, updated_at_ms, 2000)
                        {
                            message_count += 1;
                            if msg.role == "user" {
                                user_turns += 1;
                                if title.is_empty() {
                                    title = compact_snippet(&msg.text, MAX_SNIPPET_TITLE_CHARS);
                                }
                                preview = compact_snippet(&msg.text, MAX_SNIPPET_PREVIEW_CHARS);
                            } else {
                                assistant_replies += 1;
                                if preview.is_empty() {
                                    preview = compact_snippet(&msg.text, MAX_SNIPPET_PREVIEW_CHARS);
                                }
                            }
                        }
                    }
                }
            }
            Some("event_msg") => {
                if let Some(payload) = value.get("payload") {
                    if let Some(msg) = parse_codex_event_message(payload, updated_at_ms, 2000) {
                        if msg.role == "user" {
                            if title.is_empty() {
                                title = compact_snippet(&msg.text, MAX_SNIPPET_TITLE_CHARS);
                            }
                            if preview.is_empty() {
                                preview = compact_snippet(&msg.text, MAX_SNIPPET_PREVIEW_CHARS);
                            }
                            if user_turns == 0 {
                                user_turns = 1;
                            }
                            if message_count == 0 {
                                message_count = 1;
                            }
                        } else if assistant_replies == 0 {
                            assistant_replies = 1;
                            if message_count < 2 {
                                message_count = 2;
                            }
                            if preview.is_empty() {
                                preview = compact_snippet(&msg.text, MAX_SNIPPET_PREVIEW_CHARS);
                            }
                        }
                    }
                }
            }
            _ => {}
        }

        // Stop early once header metadata, title/preview, and non-noise evidence are gathered.
        if !session_id.is_empty()
            && cwd.is_some()
            && !title.is_empty()
            && !preview.is_empty()
            && (user_turns >= 2 || (user_turns >= 1 && assistant_replies >= 1))
        {
            break;
        }
    }

    if session_id.is_empty() {
        return None;
    }
    if let Some(filter) = workspace_filter {
        let matched = cwd
            .as_deref()
            .is_some_and(|c| cwd_matches_filter(c, filter));
        if !matched {
            return None;
        }
    }
    if reached_eof && user_turns == 0 && message_count == 0 {
        return None;
    }
    Some(CodexResumableSession {
        session_id,
        rollout_path: path.to_path_buf(),
        cwd,
        title,
        preview,
        user_turns,
        message_count,
        scan_complete: reached_eof,
        created_at_ms,
        updated_at_ms,
    })
}

fn parse_codex_response_message(
    payload: &Value,
    ts: i64,
    max_text_len: usize,
) -> Option<BackfillChatMessage> {
    let role = payload.get("role").and_then(Value::as_str)?.trim();
    if role != "user" && role != "assistant" {
        return None;
    }
    let raw_text = extract_codex_content_text(payload.get("content")?);
    if raw_text.trim().is_empty() {
        return None;
    }
    if role == "user" {
        if is_codex_boilerplate_user_text(&raw_text) {
            return None;
        }
        let cleaned = strip_ads_bootstrap_history_prefix(&raw_text);
        if cleaned.trim().is_empty() || is_codex_boilerplate_user_text(&cleaned) {
            return None;
        }
        return Some(BackfillChatMessage {
            role: "user".to_string(),
            text: truncate_text_chars(&cleaned, max_text_len),
            ts,
        });
    }
    Some(BackfillChatMessage {
        role: "assistant".to_string(),
        text: truncate_text_chars(&raw_text, max_text_len),
        ts,
    })
}

fn parse_codex_event_message(
    payload: &Value,
    ts: i64,
    max_text_len: usize,
) -> Option<BackfillChatMessage> {
    let kind = payload.get("type").and_then(Value::as_str)?;
    let raw = payload.get("message").and_then(Value::as_str)?.trim();
    if raw.is_empty() {
        return None;
    }
    match kind {
        "user_message" => {
            if is_codex_boilerplate_user_text(raw) {
                return None;
            }
            let cleaned = strip_ads_bootstrap_history_prefix(raw);
            if cleaned.trim().is_empty() {
                return None;
            }
            Some(BackfillChatMessage {
                role: "user".to_string(),
                text: truncate_text_chars(&cleaned, max_text_len),
                ts,
            })
        }
        "agent_message" => Some(BackfillChatMessage {
            role: "assistant".to_string(),
            text: truncate_text_chars(raw, max_text_len),
            ts,
        }),
        _ => None,
    }
}

fn extract_codex_content_text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    let Some(parts) = content.as_array() else {
        return String::new();
    };
    let mut chunks = Vec::new();
    for part in parts {
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                chunks.push(trimmed);
            }
        }
    }
    chunks.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn strip_ads_bootstrap_unwraps_user_request_metadata_and_recent_history() {
        let wrapped = "<USER_REQUEST>\n[Recent Conversation History]\nUser: old question\nAssistant: old reply\n\ncontinue\n</USER_REQUEST>";
        assert_eq!(strip_ads_bootstrap_history_prefix(wrapped), "continue");

        let with_metadata = "<USER_REQUEST>\nFix top-right resume picker\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-12T08:11:53+08:00.\n</ADDITIONAL_METADATA>";
        assert_eq!(
            strip_ads_bootstrap_history_prefix(with_metadata),
            "Fix top-right resume picker"
        );

        let with_history_and_settings = "<USER_REQUEST>\n[Recent Conversation History]\nAssistant: previous turn\n\nImplement Plan A\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-12T08:11:53+08:00.\n\nUploaded: /tmp/.user_uploaded/a.png\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nThe user changed Model Selection.\n</USER_SETTINGS_CHANGE>";
        assert_eq!(
            strip_ads_bootstrap_history_prefix(with_history_and_settings),
            "Implement Plan A"
        );

        let multi_para_history = "[Recent Conversation History]\nAssistant: line 1\n\nparagraph 2\n\nAnalyze cf-mem necessity";
        assert_eq!(
            strip_ads_bootstrap_history_prefix(multi_para_history),
            "Analyze cf-mem necessity"
        );

        let handoff_wrapped = "<USER_REQUEST>\n<ads_context_handoff mode=\"full\" target=\"agy\">\n[Context Handoff: prior conversation in this project lane]\nUser [via codex]: Fix parser\nAssistant [via codex]: Fixed parser.\n</ads_context_handoff>\n\nShip the PR now\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-26T08:00:00+08:00.\n</ADDITIONAL_METADATA>";
        assert_eq!(
            strip_ads_bootstrap_history_prefix(handoff_wrapped),
            "Ship the PR now"
        );

        let delta_direct = "<ads_context_handoff mode=\"delta\" target=\"codex\">\n[Context Delta: updates in this project lane since your last turn]\nUser [via agy]: Review diff\n</ads_context_handoff>\n\nApply requested fixes";
        assert_eq!(
            strip_ads_bootstrap_history_prefix(delta_direct),
            "Apply requested fixes"
        );

        let trailing_handoff_wrapped = "<USER_REQUEST>\nShip the PR now\n\n<ads_context_handoff mode=\"full\" target=\"agy\">\n[Context Handoff: prior conversation in this project lane]\nUser [via codex]: Fix parser\nAssistant [via codex]: Fixed parser.\n</ads_context_handoff>\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2027-01-01T18:00:00+08:00.\n</ADDITIONAL_METADATA>";
        assert_eq!(
            strip_ads_bootstrap_history_prefix(trailing_handoff_wrapped),
            "Ship the PR now"
        );

        let trailing_delta_direct = "Apply requested fixes\n\n<ads_context_handoff mode=\"delta\" target=\"codex\">\n[Context Delta: updates in this project lane since your last turn]\nUser [via agy]: Review diff\n</ads_context_handoff>";
        assert_eq!(
            strip_ads_bootstrap_history_prefix(trailing_delta_direct),
            "Apply requested fixes"
        );
    }

    #[test]
    fn codex_rollout_listing_validation_subagent_filtering_and_backfill() {
        let dir = tempdir().expect("tempdir");
        let day_dir = dir.path().join("sessions/2026/12/12");
        fs::create_dir_all(&day_dir).expect("mkdir");

        let full_id = "01a25b24-5177-7261-af12-ed5b9633cbcf";
        let rollout = day_dir.join(format!("rollout-2026-12-12T08-00-00-{full_id}.jsonl"));
        let mut lines = vec![
            serde_json::json!({
                "timestamp": "2026-12-12T08:00:00Z",
                "type": "session_meta",
                "payload": {
                    "id": full_id,
                    "cwd": "/repo/ads",
                    "source": "vscode",
                    "timestamp": "2026-12-12T08:00:00Z"
                }
            }),
            serde_json::json!({
                "timestamp": "2026-12-12T08:00:01Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "developer",
                    "content": [{"type": "input_text", "text": "You are Codex"}]
                }
            }),
            serde_json::json!({
                "timestamp": "2026-12-12T08:00:02Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "# AGENTS.md instructions\n\n<INSTRUCTIONS>rules</INSTRUCTIONS>"}]
                }
            }),
            serde_json::json!({
                "timestamp": "2026-12-12T08:00:03Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "[Recent Conversation History]\nAssistant: earlier status\n\nInvestigate session resume"}]
                }
            }),
        ];
        // Insert 250 non-message tool lines before assistant answer to verify long turns are not misclassified.
        for i in 0..250 {
            lines.push(serde_json::json!({
                "timestamp": "2026-12-12T08:00:04Z",
                "type": "response_item",
                "payload": { "type": "custom_tool_call", "call_id": format!("call-{i}") }
            }));
        }
        lines.push(serde_json::json!({
            "timestamp": "2026-12-12T08:00:05Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "phase": "final_answer",
                "content": [{"type": "output_text", "text": "Found missing WS handler in ws.rs."}]
            }
        }));
        fs::write(
            &rollout,
            lines
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .expect("write rollout");

        // Subagent rollout should be excluded from both listing and find_codex_rollout_path.
        let sub_id = "sub-child-1111";
        let sub_rollout = day_dir.join(format!("rollout-2026-12-12T08-01-00-{sub_id}.jsonl"));
        fs::write(
            &sub_rollout,
            serde_json::json!({
                "timestamp": "2026-12-12T08:01:00Z",
                "type": "session_meta",
                "payload": {
                    "id": sub_id,
                    "cwd": "/repo/ads",
                    "source": { "subagent": { "thread_spawn": {} } },
                    "timestamp": "2026-12-12T08:01:00Z"
                }
            })
            .to_string(),
        )
        .expect("write sub rollout");

        // Workspace filter matches /repo/ads and excludes subagent.
        let sessions = list_codex_resumable_sessions(dir.path(), 50, Some(Path::new("/repo/ads")))
            .expect("list");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, full_id);
        assert_eq!(sessions[0].cwd.as_deref(), Some("/repo/ads"));
        assert_eq!(sessions[0].title, "Investigate session resume");
        assert_eq!(sessions[0].user_turns, 1);
        assert_eq!(sessions[0].message_count, 2);

        // Non-matching workspace filter returns empty cleanly.
        let other = list_codex_resumable_sessions(dir.path(), 50, Some(Path::new("/repo/other")))
            .expect("list other");
        assert!(other.is_empty());

        // Exact ID lookup succeeds; trailing UUID fragment and subagent ID are rejected.
        assert_eq!(
            find_codex_rollout_path(dir.path(), full_id),
            Some(rollout.clone())
        );
        assert_eq!(find_codex_rollout_path(dir.path(), "ed5b9633cbcf"), None);
        assert_eq!(find_codex_rollout_path(dir.path(), sub_id), None);

        let messages = read_codex_backfill_messages(&rollout, 100, 4000);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].text, "Investigate session resume");
        assert_eq!(messages[1].role, "assistant");
        assert_eq!(messages[1].text, "Found missing WS handler in ws.rs.");
    }

    #[test]
    fn list_codex_resumable_sessions_drops_zero_turn_rollouts_and_preserves_scan_budget() {
        let dir = tempdir().expect("tempdir");
        let day_dir = dir.path().join("sessions/2026/12/25");
        fs::create_dir_all(&day_dir).expect("mkdir");

        // Write 2 real multi-message rollouts and 1 single-turn rollout FIRST (older mtime + lower filename).
        let write_rollout = |name: &str, lines: &[Value]| {
            fs::write(
                day_dir.join(name),
                lines
                    .iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .expect("write rollout");
        };

        write_rollout(
            "rollout-2026-12-25T08-00-01-codex-real-1.jsonl",
            &[
                serde_json::json!({
                    "timestamp": "2026-12-25T08:00:01Z",
                    "type": "session_meta",
                    "payload": { "id": "codex-real-1", "cwd": "/repo/ads", "source": "vscode", "timestamp": "2026-12-25T08:00:01Z" }
                }),
                serde_json::json!({
                    "timestamp": "2026-12-25T08:00:02Z",
                    "type": "response_item",
                    "payload": { "type": "message", "role": "user", "content": [{"type": "input_text", "text": "First real task"}] }
                }),
                serde_json::json!({
                    "timestamp": "2026-12-25T08:00:03Z",
                    "type": "response_item",
                    "payload": { "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Done first"}] }
                }),
            ],
        );

        write_rollout(
            "rollout-2026-12-25T08-00-02-codex-single-1.jsonl",
            &[
                serde_json::json!({
                    "timestamp": "2026-12-25T08:00:02Z",
                    "type": "session_meta",
                    "payload": { "id": "codex-single-1", "cwd": "/repo/ads", "source": "vscode", "timestamp": "2026-12-25T08:00:02Z" }
                }),
                serde_json::json!({
                    "timestamp": "2026-12-25T08:00:03Z",
                    "type": "response_item",
                    "payload": { "type": "message", "role": "user", "content": [{"type": "input_text", "text": "Single turn user question"}] }
                }),
            ],
        );

        write_rollout(
            "rollout-2026-12-25T08-00-03-codex-real-2.jsonl",
            &[
                serde_json::json!({
                    "timestamp": "2026-12-25T08:00:03Z",
                    "type": "session_meta",
                    "payload": { "id": "codex-real-2", "cwd": "/repo/ads", "source": "vscode", "timestamp": "2026-12-25T08:00:03Z" }
                }),
                serde_json::json!({
                    "timestamp": "2026-12-25T08:00:04Z",
                    "type": "response_item",
                    "payload": { "type": "message", "role": "user", "content": [{"type": "input_text", "text": "Second real task"}] }
                }),
                serde_json::json!({
                    "timestamp": "2026-12-25T08:00:05Z",
                    "type": "response_item",
                    "payload": { "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Done second"}] }
                }),
            ],
        );

        // Write 20 newer zero-turn rollouts (header-only and boilerplate-only) that must be dropped
        // without displacing the 3 older sessions when `max_files == 3`.
        for idx in 0..20 {
            let sid = format!("codex-empty-{idx:02}");
            let mut lines = vec![serde_json::json!({
                "timestamp": "2026-12-25T09:00:00Z",
                "type": "session_meta",
                "payload": { "id": sid, "cwd": "/repo/ads", "source": "vscode", "timestamp": "2026-12-25T09:00:00Z" }
            })];
            if idx % 2 == 1 {
                lines.push(serde_json::json!({
                    "timestamp": "2026-12-25T09:00:01Z",
                    "type": "response_item",
                    "payload": { "type": "message", "role": "user", "content": [{"type": "input_text", "text": "# AGENTS.md instructions\n<INSTRUCTIONS>boilerplate</INSTRUCTIONS>"}] }
                }));
                lines.push(serde_json::json!({
                    "timestamp": "2026-12-25T09:00:02Z",
                    "type": "response_item",
                    "payload": { "type": "message", "role": "developer", "content": [{"type": "input_text", "text": "System instructions"}] }
                }));
            }
            write_rollout(
                &format!("rollout-2026-12-25T09-00-{idx:02}-codex-empty-{idx:02}.jsonl"),
                &lines,
            );
        }

        let sessions = list_codex_resumable_sessions(dir.path(), 3, Some(Path::new("/repo/ads")))
            .expect("list");
        let ids: Vec<&str> = sessions.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(sessions.len(), 3, "got {ids:?}");
        assert!(ids.contains(&"codex-real-1"), "got {ids:?}");
        assert!(ids.contains(&"codex-real-2"), "got {ids:?}");
        assert!(ids.contains(&"codex-single-1"), "got {ids:?}");
        assert!(
            !ids.iter().any(|id| id.starts_with("codex-empty-")),
            "zero-turn rollouts must never be returned: {ids:?}"
        );
        let single = sessions
            .iter()
            .find(|s| s.session_id == "codex-single-1")
            .expect("single-turn session");
        assert_eq!(single.user_turns, 1);
        assert_eq!(single.message_count, 1);
        assert!(single.scan_complete);
    }

    #[test]
    fn read_codex_backfill_with_usage_extracts_latest_last_token_usage_and_window() {
        let dir = tempdir().expect("tempdir");
        let rollout = dir.path().join("rollout-usage.jsonl");
        let lines = [
            serde_json::json!({
                "timestamp": "2027-01-01T01:48:00Z",
                "type": "turn_context",
                "payload": { "cwd": "/repo/ads", "model": "gpt-5.4" }
            }),
            serde_json::json!({
                "timestamp": "2027-01-01T01:48:01Z",
                "type": "event_msg",
                "payload": { "type": "token_count", "info": null }
            }),
            serde_json::json!({
                "timestamp": "2027-01-01T01:48:02Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "Analyze context"}]
                }
            }),
            serde_json::json!({
                "timestamp": "2027-01-01T01:48:03Z",
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": { "input_tokens": 554_196, "output_tokens": 2_425, "total_tokens": 556_621 },
                        "last_token_usage": { "input_tokens": 240_000, "output_tokens": 1_200, "total_tokens": 241_200 },
                        "model_context_window": 258_400
                    }
                }
            }),
            // Subsequent turn after compaction lowers last_token_usage while cumulative grows.
            serde_json::json!({
                "timestamp": "2027-01-01T01:49:59Z",
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": { "input_tokens": 719_111, "output_tokens": 7_195, "total_tokens": 726_306 },
                        "last_token_usage": { "input_tokens": 43_926, "cached_input_tokens": 43_288, "output_tokens": 1_692, "total_tokens": 45_618 },
                        "model_context_window": 258_400
                    }
                }
            }),
            serde_json::json!({
                "timestamp": "2027-01-01T01:50:00Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "Analysis complete."}]
                }
            }),
        ];
        fs::write(
            &rollout,
            lines
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .expect("write rollout");

        let (messages, usage) = read_codex_backfill_with_usage(&rollout, 100, 4000);
        assert_eq!(messages.len(), 2);
        let usage = usage.expect("codex usage");
        assert_eq!(usage.used, Some(45_618));
        assert_eq!(usage.size, Some(258_400));
        assert_eq!(usage.model.as_deref(), Some("gpt-5.4"));
    }
}
