use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::{StateError, StateResult, derive_project_session_id};

pub const WEB_NATIVE_TRANSCRIPT_NAMESPACE: &str = "web_native_transcript";

const MAX_SESSION_TITLE_CHARS: usize = 120;
const MAX_SESSION_PREVIEW_CHARS: usize = 240;

const NATIVE_SESSIONS_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS native_sessions (
  transcript_id TEXT PRIMARY KEY,
  auth_user_id TEXT NOT NULL,
  project_id TEXT NOT NULL,
  chat_session_id TEXT NOT NULL,
  cwd TEXT NOT NULL,
  title TEXT NOT NULL DEFAULT '',
  preview TEXT NOT NULL DEFAULT '',
  turn_count INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  archived_at INTEGER
);

CREATE INDEX IF NOT EXISTS idx_native_sessions_user_updated
  ON native_sessions(auth_user_id, updated_at DESC);
"#;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeSessionRecord {
    pub transcript_id: String,
    pub auth_user_id: String,
    pub project_id: String,
    pub chat_session_id: String,
    pub cwd: String,
    pub title: String,
    pub preview: String,
    pub turn_count: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub archived_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertNativeSessionInput {
    pub transcript_id: String,
    pub auth_user_id: String,
    pub project_id: String,
    pub chat_session_id: String,
    pub cwd: String,
    pub title: String,
    pub preview: String,
    pub turn_count: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub archived_at: Option<i64>,
}

pub fn ensure_native_session_tables(connection: &Connection) -> StateResult<()> {
    connection.execute_batch(NATIVE_SESSIONS_SCHEMA_SQL)?;
    Ok(())
}

/// Deterministic SHA-256 transcript identifier shared between `ads-native` and `ads-http`.
/// Key order matches the v2 transcript identity contract in `ads-native`.
pub fn derive_native_transcript_id(
    auth_user_id: &str,
    user_id: i64,
    workspace_root: &str,
    lane_namespace: &str,
) -> String {
    let project_id = derive_project_session_id(workspace_root);
    let lane = if lane_namespace == crate::WEB_ACTIONS_NAMESPACE {
        "actions"
    } else {
        "acopilot"
    };
    let value = json!({
        "version": 2,
        "owner": auth_user_id,
        "sessionKey": user_id.to_string(),
        "projectId": project_id,
        "domain": "default",
        "lane": lane,
        "lifecycle": "durable",
    });
    format!("{:x}", Sha256::digest(value.to_string().as_bytes()))
}

const RECALLED_MEMORY_OPEN: &str = "<recalled_memory>";
const RECALLED_MEMORY_CLOSE: &str = "</recalled_memory>";

/// Removes leading or trailing `<recalled_memory>...</recalled_memory>` middleware wrappers so
/// titles, previews, and backfilled UI messages reflect only what the user wrote.
pub fn strip_recalled_memory_prefix(raw: &str) -> String {
    let mut current = raw.trim();
    loop {
        if let Some(rest) = current.strip_prefix(RECALLED_MEMORY_OPEN) {
            let Some(end_idx) = rest.find(RECALLED_MEMORY_CLOSE) else {
                break;
            };
            current = rest[end_idx + RECALLED_MEMORY_CLOSE.len()..].trim();
            continue;
        }
        if let Some(before_close) = current.strip_suffix(RECALLED_MEMORY_CLOSE) {
            let mut search_end = before_close.len();
            let mut stripped = None;
            while let Some(open_idx) = before_close[..search_end].rfind(RECALLED_MEMORY_OPEN) {
                let body = &before_close[open_idx + RECALLED_MEMORY_OPEN.len()..];
                if body.contains(RECALLED_MEMORY_CLOSE) {
                    break;
                }
                if open_idx == 0 || before_close[..open_idx].ends_with('\n') {
                    stripped = Some(before_close[..open_idx].trim());
                    break;
                }
                search_end = open_idx;
            }
            if let Some(next) = stripped {
                current = next;
                continue;
            }
        }
        break;
    }
    current.to_string()
}

pub fn normalize_session_snippet(raw: &str, max_chars: usize) -> String {
    let cleaned = strip_recalled_memory_prefix(raw);
    let single_line = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = single_line.trim();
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

pub fn upsert_native_session(
    connection: &Connection,
    input: &UpsertNativeSessionInput,
) -> StateResult<()> {
    let transcript_id = input.transcript_id.trim();
    let auth_user_id = input.auth_user_id.trim();
    let project_id = input.project_id.trim();
    let chat_session_id = input.chat_session_id.trim();
    let cwd = input.cwd.trim();
    if transcript_id.is_empty() || auth_user_id.is_empty() || project_id.is_empty() {
        return Err(StateError::InvalidInput(
            "transcript_id, auth_user_id, and project_id are required".to_string(),
        ));
    }
    let title = normalize_session_snippet(&input.title, MAX_SESSION_TITLE_CHARS);
    let preview = normalize_session_snippet(&input.preview, MAX_SESSION_PREVIEW_CHARS);
    let turn_count = input.turn_count.max(0);
    let created_at = input.created_at.max(0);
    let updated_at = input.updated_at.max(created_at);

    connection.execute(
        "INSERT INTO native_sessions (
           transcript_id, auth_user_id, project_id, chat_session_id, cwd,
           title, preview, turn_count, created_at, updated_at, archived_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(transcript_id) DO UPDATE SET
           cwd = CASE WHEN excluded.cwd != '' THEN excluded.cwd ELSE native_sessions.cwd END,
           title = CASE WHEN native_sessions.title != '' THEN native_sessions.title ELSE excluded.title END,
           preview = CASE WHEN excluded.preview != '' THEN excluded.preview ELSE native_sessions.preview END,
           turn_count = MAX(native_sessions.turn_count, excluded.turn_count),
           created_at = CASE
             WHEN native_sessions.created_at > 0 AND excluded.created_at > 0
               THEN MIN(native_sessions.created_at, excluded.created_at)
             WHEN native_sessions.created_at > 0 THEN native_sessions.created_at
             ELSE excluded.created_at
           END,
           updated_at = MAX(native_sessions.updated_at, excluded.updated_at),
           archived_at = excluded.archived_at",
        params![
            transcript_id,
            auth_user_id,
            project_id,
            chat_session_id,
            cwd,
            title,
            preview,
            turn_count,
            created_at,
            updated_at,
            input.archived_at,
        ],
    )?;
    Ok(())
}

pub fn archive_native_session(
    connection: &Connection,
    auth_user_id: &str,
    transcript_id: &str,
    archived_at: i64,
) -> StateResult<usize> {
    let auth_user_id = auth_user_id.trim();
    let transcript_id = transcript_id.trim();
    if auth_user_id.is_empty() || transcript_id.is_empty() {
        return Ok(0);
    }
    let updated = connection.execute(
        "UPDATE native_sessions
         SET archived_at = COALESCE(archived_at, ?3)
         WHERE auth_user_id = ?1 AND transcript_id = ?2",
        params![auth_user_id, transcript_id, archived_at],
    )?;
    Ok(updated)
}

pub fn delete_native_session(
    connection: &Connection,
    auth_user_id: &str,
    transcript_id: &str,
) -> StateResult<usize> {
    let auth_user_id = auth_user_id.trim();
    let transcript_id = transcript_id.trim();
    if auth_user_id.is_empty() || transcript_id.is_empty() {
        return Ok(0);
    }
    let deleted = connection.execute(
        "DELETE FROM native_sessions WHERE auth_user_id = ?1 AND transcript_id = ?2",
        params![auth_user_id, transcript_id],
    )?;
    Ok(deleted)
}

pub fn get_native_session(
    connection: &Connection,
    auth_user_id: &str,
    transcript_id: &str,
) -> StateResult<Option<NativeSessionRecord>> {
    let auth_user_id = auth_user_id.trim();
    let transcript_id = transcript_id.trim();
    if auth_user_id.is_empty() || transcript_id.is_empty() {
        return Ok(None);
    }
    let row = connection
        .query_row(
            "SELECT transcript_id, auth_user_id, project_id, chat_session_id, cwd,
                    title, preview, turn_count, created_at, updated_at, archived_at
             FROM native_sessions
             WHERE auth_user_id = ?1 AND transcript_id = ?2",
            params![auth_user_id, transcript_id],
            map_native_session,
        )
        .optional()?;
    Ok(row)
}

pub fn list_native_sessions(
    connection: &Connection,
    auth_user_id: &str,
    limit: usize,
) -> StateResult<Vec<NativeSessionRecord>> {
    let auth_user_id = auth_user_id.trim();
    if auth_user_id.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let mut statement = connection.prepare(
        "SELECT transcript_id, auth_user_id, project_id, chat_session_id, cwd,
                title, preview, turn_count, created_at, updated_at, archived_at
         FROM native_sessions
         WHERE auth_user_id = ?1 AND turn_count > 0
         ORDER BY updated_at DESC, created_at DESC
         LIMIT ?2",
    )?;
    let rows = statement
        .query_map(params![auth_user_id, limit as i64], map_native_session)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub fn load_native_transcript_override(
    connection: &Connection,
    lane_history_key: &str,
) -> StateResult<Option<String>> {
    let key = lane_history_key.trim();
    if key.is_empty() {
        return Ok(None);
    }
    let value = connection
        .query_row(
            "SELECT value FROM kv_state WHERE namespace = ?1 AND key = ?2",
            params![WEB_NATIVE_TRANSCRIPT_NAMESPACE, key],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    Ok(value.and_then(|v| {
        let trimmed = v.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }))
}

pub fn save_native_transcript_override(
    connection: &Connection,
    lane_history_key: &str,
    transcript_id: &str,
    now: i64,
) -> StateResult<()> {
    let key = lane_history_key.trim();
    let transcript_id = transcript_id.trim();
    if key.is_empty() || transcript_id.is_empty() {
        return Err(StateError::InvalidInput(
            "lane_history_key and transcript_id are required".to_string(),
        ));
    }
    connection.execute(
        "INSERT INTO kv_state (namespace, key, value, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(namespace, key) DO UPDATE SET
           value = excluded.value,
           updated_at = excluded.updated_at",
        params![WEB_NATIVE_TRANSCRIPT_NAMESPACE, key, transcript_id, now],
    )?;
    Ok(())
}

pub fn clear_native_transcript_override(
    connection: &Connection,
    lane_history_key: &str,
) -> StateResult<()> {
    let key = lane_history_key.trim();
    if key.is_empty() {
        return Ok(());
    }
    connection.execute(
        "DELETE FROM kv_state WHERE namespace = ?1 AND key = ?2",
        params![WEB_NATIVE_TRANSCRIPT_NAMESPACE, key],
    )?;
    Ok(())
}

fn map_native_session(row: &Row<'_>) -> rusqlite::Result<NativeSessionRecord> {
    Ok(NativeSessionRecord {
        transcript_id: row.get(0)?,
        auth_user_id: row.get(1)?,
        project_id: row.get(2)?,
        chat_session_id: row.get(3)?,
        cwd: row.get(4)?,
        title: row.get(5)?,
        preview: row.get(6)?,
        turn_count: row.get(7)?,
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
        archived_at: row.get(10)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StateDb;
    use tempfile::tempdir;

    #[test]
    fn strip_recalled_memory_prefix_removes_wrappers() {
        let leading = "<recalled_memory>\n- item 1\n</recalled_memory>\n\nfix session resume";
        assert_eq!(strip_recalled_memory_prefix(leading), "fix session resume");
        let trailing = "fix session resume\n\n<recalled_memory>\n- item 1\n</recalled_memory>";
        assert_eq!(strip_recalled_memory_prefix(trailing), "fix session resume");
        let mixed = "<recalled_memory>\n- old\n</recalled_memory>\n\nfix session resume\n\n<recalled_memory>\n- new\n</recalled_memory>";
        assert_eq!(strip_recalled_memory_prefix(mixed), "fix session resume");
        let inline = "Explain <recalled_memory>example</recalled_memory>";
        assert_eq!(strip_recalled_memory_prefix(inline), inline);
        let trailing_with_literal_open_inside = "fix session resume\n\n<recalled_memory>\n- avoid literal <recalled_memory> tag\n</recalled_memory>";
        assert_eq!(
            strip_recalled_memory_prefix(trailing_with_literal_open_inside),
            "fix session resume"
        );
        assert_eq!(strip_recalled_memory_prefix("plain prompt"), "plain prompt");
    }

    #[test]
    fn native_session_crud_and_override_round_trip() {
        let dir = tempdir().expect("tempdir");
        let db = StateDb::open(dir.path().join("state.db")).expect("open db");
        let conn = db.connect().expect("connect");

        upsert_native_session(
            &conn,
            &UpsertNativeSessionInput {
                transcript_id: "tx-1".to_string(),
                auth_user_id: "user-a".to_string(),
                project_id: "proj-1".to_string(),
                chat_session_id: "acopilot".to_string(),
                cwd: "/repo/ads".to_string(),
                title: "<recalled_memory>\n- memo\n</recalled_memory>\n\nInitial Title".to_string(),
                preview: "Initial Title".to_string(),
                turn_count: 1,
                created_at: 100,
                updated_at: 100,
                archived_at: None,
            },
        )
        .expect("upsert 1");

        // Second turn preserves original title while updating preview, turn_count, and updated_at.
        upsert_native_session(
            &conn,
            &UpsertNativeSessionInput {
                transcript_id: "tx-1".to_string(),
                auth_user_id: "user-a".to_string(),
                project_id: "proj-1".to_string(),
                chat_session_id: "acopilot".to_string(),
                cwd: "/repo/ads".to_string(),
                title: "Later Turn".to_string(),
                preview: "Later Turn".to_string(),
                turn_count: 2,
                created_at: 200,
                updated_at: 250,
                archived_at: None,
            },
        )
        .expect("upsert 2");

        let record = get_native_session(&conn, "user-a", "tx-1")
            .expect("get")
            .expect("exists");
        assert_eq!(record.title, "Initial Title");
        assert_eq!(record.preview, "Later Turn");
        assert_eq!(record.turn_count, 2);
        assert_eq!(record.created_at, 100);
        assert_eq!(record.updated_at, 250);
        assert!(record.archived_at.is_none());

        // Cross-user isolation.
        assert!(
            get_native_session(&conn, "user-b", "tx-1")
                .expect("get b")
                .is_none()
        );

        archive_native_session(&conn, "user-a", "tx-1", 300).expect("archive");
        let archived = get_native_session(&conn, "user-a", "tx-1")
            .expect("get")
            .expect("exists");
        assert_eq!(archived.archived_at, Some(300));

        save_native_transcript_override(
            &conn,
            "user-a::proj-1::acopilot:generation:2",
            "tx-1",
            310,
        )
        .expect("save override");
        assert_eq!(
            load_native_transcript_override(&conn, "user-a::proj-1::acopilot:generation:2")
                .expect("load override")
                .as_deref(),
            Some("tx-1")
        );
        clear_native_transcript_override(&conn, "user-a::proj-1::acopilot:generation:2")
            .expect("clear override");
        assert!(
            load_native_transcript_override(&conn, "user-a::proj-1::acopilot:generation:2")
                .expect("load cleared")
                .is_none()
        );

        assert_eq!(
            delete_native_session(&conn, "user-a", "tx-1").expect("delete"),
            1
        );
        assert!(
            get_native_session(&conn, "user-a", "tx-1")
                .expect("gone")
                .is_none()
        );
    }

    #[test]
    fn list_native_sessions_excludes_zero_turn_rows_and_preserves_limit() {
        let dir = tempdir().expect("tempdir");
        let db = StateDb::open(dir.path().join("state.db")).expect("open db");
        let conn = db.connect().expect("connect");

        for idx in 0..5 {
            upsert_native_session(
                &conn,
                &UpsertNativeSessionInput {
                    transcript_id: format!("tx-empty-{idx}"),
                    auth_user_id: "user-a".to_string(),
                    project_id: "proj-1".to_string(),
                    chat_session_id: "acopilot".to_string(),
                    cwd: "/repo/ads".to_string(),
                    title: format!("Empty {idx}"),
                    preview: String::new(),
                    turn_count: 0,
                    created_at: 500 + idx,
                    updated_at: 500 + idx,
                    archived_at: None,
                },
            )
            .expect("upsert empty");
        }
        for (idx, id) in ["tx-real-1", "tx-real-2"].iter().enumerate() {
            upsert_native_session(
                &conn,
                &UpsertNativeSessionInput {
                    transcript_id: (*id).to_string(),
                    auth_user_id: "user-a".to_string(),
                    project_id: "proj-1".to_string(),
                    chat_session_id: "acopilot".to_string(),
                    cwd: "/repo/ads".to_string(),
                    title: format!("Real {idx}"),
                    preview: format!("Preview {idx}"),
                    turn_count: (idx as i64) + 1,
                    created_at: 100 + idx as i64,
                    updated_at: 200 + idx as i64,
                    archived_at: None,
                },
            )
            .expect("upsert real");
        }

        let listed = list_native_sessions(&conn, "user-a", 2).expect("list");
        let ids: Vec<&str> = listed.iter().map(|r| r.transcript_id.as_str()).collect();
        assert_eq!(ids, vec!["tx-real-2", "tx-real-1"]);
    }
}
