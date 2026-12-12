use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::Value;

use crate::agy_transcript::parse_agy_timestamp_ms;

const MAX_SNIPPET_TITLE_CHARS: usize = 120;
const MAX_SNIPPET_PREVIEW_CHARS: usize = 240;
const CODEX_LIST_SCAN_MAX_LINES: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackfillChatMessage {
    pub role: String,
    pub text: String,
    pub ts: i64,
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
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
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

/// Strips Antigravity `<USER_REQUEST>...</USER_REQUEST>` envelopes and ADS's
/// `[Recent Conversation History]` bootstrap block so titles, previews, and
/// backfilled chat items reflect the actual user message.
pub fn strip_ads_bootstrap_history_prefix(raw: &str) -> String {
    let mut text = raw.trim();
    if let Some(after_open) = text.strip_prefix("<USER_REQUEST>") {
        let unwrapped = after_open
            .strip_suffix("</USER_REQUEST>")
            .unwrap_or(after_open);
        text = unwrapped.trim();
    }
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

/// Scans `$CODEX_HOME/sessions` for `rollout-*.jsonl` files (newest `max_files` by mtime)
/// and extracts metadata suitable for the session resume picker.
pub fn list_codex_resumable_sessions(
    codex_home: &Path,
    max_files: usize,
) -> Result<Vec<CodexResumableSession>, String> {
    let sessions_root = codex_home.join("sessions");
    if !sessions_root.is_dir() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    collect_rollout_files(&sessions_root, &mut files)?;
    files.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
    if max_files > 0 && files.len() > max_files {
        files.truncate(max_files);
    }

    let mut sessions = Vec::new();
    for (path, mtime_ms) in files {
        if let Some(session) = summarize_codex_rollout(&path, mtime_ms) {
            sessions.push(session);
        }
    }
    sessions.sort_by(|a, b| {
        b.updated_at_ms
            .cmp(&a.updated_at_ms)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    Ok(sessions)
}

/// Finds the Codex rollout JSONL file matching `session_id` under `$CODEX_HOME/sessions`.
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
            if name.ends_with(&suffix) {
                return Some(path.clone());
            }
        }
    }
    files
        .into_iter()
        .take(200)
        .map(|(path, _)| path)
        .find(|path| read_codex_session_meta_id(path).as_deref() == Some(needle))
}

/// Parses readable user and assistant messages from a Codex rollout JSONL file
/// for Web UI history backfill.
pub fn read_codex_backfill_messages(
    rollout_path: &Path,
    max_messages: usize,
    max_text_len: usize,
) -> Vec<BackfillChatMessage> {
    let Ok(file) = File::open(rollout_path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file);
    let mut response_items = Vec::new();
    let mut event_items = Vec::new();

    for line in reader.lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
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
                    if let Some(msg) = parse_codex_event_message(payload, ts, max_text_len) {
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
    deduped
}

fn collect_rollout_files(dir: &Path, out: &mut Vec<(PathBuf, i64)>) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|error| format!("Failed to read Codex sessions dir {}: {error}", dir.display()))?;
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

fn read_codex_session_meta_id(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);
    for line in reader.lines().take(5).map_while(Result::ok) {
        let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) == Some("session_meta") {
            let payload = value.get("payload")?;
            let id = payload
                .get("id")
                .or_else(|| payload.get("session_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty());
            if let Some(id) = id {
                return Some(id.to_string());
            }
        }
    }
    None
}

fn summarize_codex_rollout(path: &Path, mtime_ms: i64) -> Option<CodexResumableSession> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);

    let mut session_id = String::new();
    let mut cwd: Option<String> = None;
    let mut created_at_ms = mtime_ms;
    let mut updated_at_ms = mtime_ms;
    let mut title = String::new();
    let mut preview = String::new();
    let mut user_turns = 0usize;
    let mut message_count = 0usize;

    for (idx, line) in reader.lines().map_while(Result::ok).enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(ts) = value
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_agy_timestamp_ms)
        {
            if idx == 0 || created_at_ms == 0 || ts < created_at_ms {
                created_at_ms = ts;
            }
            if ts > updated_at_ms {
                updated_at_ms = ts;
            }
        }

        match value.get("type").and_then(Value::as_str) {
            Some("session_meta") => {
                if let Some(payload) = value.get("payload") {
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
                        cwd = Some(meta_cwd.to_string());
                    }
                    if let Some(ts) = payload
                        .get("timestamp")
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
                    cwd = Some(turn_cwd.to_string());
                }
            }
            Some("response_item") if idx < CODEX_LIST_SCAN_MAX_LINES => {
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
                            } else if preview.is_empty() {
                                preview = compact_snippet(&msg.text, MAX_SNIPPET_PREVIEW_CHARS);
                            }
                        }
                    }
                }
            }
            Some("event_msg") if idx < CODEX_LIST_SCAN_MAX_LINES => {
                if let Some(payload) = value.get("payload") {
                    if payload.get("type").and_then(Value::as_str) == Some("user_message") {
                        if let Some(msg) = parse_codex_event_message(payload, updated_at_ms, 2000) {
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
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if session_id.is_empty() {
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
    fn strip_ads_bootstrap_unwraps_user_request_and_recent_history() {
        let wrapped = "<USER_REQUEST>\n[Recent Conversation History]\nUser: old question\nAssistant: old reply\n\ncontinue\n</USER_REQUEST>";
        assert_eq!(strip_ads_bootstrap_history_prefix(wrapped), "continue");

        let plain = "<USER_REQUEST>\nFix top-right resume picker\n</USER_REQUEST>";
        assert_eq!(
            strip_ads_bootstrap_history_prefix(plain),
            "Fix top-right resume picker"
        );

        let multi_para_history = "[Recent Conversation History]\nAssistant: line 1\n\nparagraph 2\n\nAnalyze cf-mem necessity";
        assert_eq!(
            strip_ads_bootstrap_history_prefix(multi_para_history),
            "Analyze cf-mem necessity"
        );
    }

    #[test]
    fn codex_rollout_listing_and_backfill_skip_boilerplate() {
        let dir = tempdir().expect("tempdir");
        let day_dir = dir.path().join("sessions/2026/12/12");
        fs::create_dir_all(&day_dir).expect("mkdir");
        let rollout = day_dir.join("rollout-2026-12-12T08-00-00-sess-codex-1.jsonl");
        let lines = [
            serde_json::json!({
                "timestamp": "2026-12-12T08:00:00Z",
                "type": "session_meta",
                "payload": {
                    "id": "sess-codex-1",
                    "cwd": "/repo/ads",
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
            serde_json::json!({
                "timestamp": "2026-12-12T08:00:05Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "phase": "final_answer",
                    "content": [{"type": "output_text", "text": "Found missing WS handler in ws.rs."}]
                }
            }),
        ];
        let body = lines
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout, body).expect("write rollout");

        let sessions = list_codex_resumable_sessions(dir.path(), 50).expect("list");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "sess-codex-1");
        assert_eq!(sessions[0].cwd.as_deref(), Some("/repo/ads"));
        assert_eq!(sessions[0].title, "Investigate session resume");
        assert_eq!(sessions[0].user_turns, 1);

        let found = find_codex_rollout_path(dir.path(), "sess-codex-1").expect("find");
        assert_eq!(found, rollout);

        let messages = read_codex_backfill_messages(&found, 100, 4000);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].text, "Investigate session resume");
        assert_eq!(messages[1].role, "assistant");
        assert_eq!(messages[1].text, "Found missing WS handler in ws.rs.");
    }
}
