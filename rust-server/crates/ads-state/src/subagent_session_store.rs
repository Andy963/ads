use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::{StateError, StateResult, WEB_SUBAGENT_NAMESPACE, write_transaction};

pub const SUBAGENT_TRANSCRIPT_FULL_STREAM: &str = "full_stream";
pub const SUBAGENT_TRANSCRIPT_ACP_BRIDGED: &str = "acp_bridged";
pub const SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT: &str = "upstream_snapshot";

const SUBAGENT_SESSIONS_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS subagent_sessions (
  child_session_id TEXT PRIMARY KEY,
  subagent_id TEXT NOT NULL,
  auth_user_id TEXT NOT NULL,
  session_id TEXT NOT NULL,
  parent_namespace TEXT NOT NULL,
  parent_chat_session_id TEXT NOT NULL,
  parent_logical_history_key TEXT NOT NULL,
  parent_lane_generation INTEGER NOT NULL DEFAULT 1,
  parent_client_message_id TEXT NOT NULL DEFAULT '',
  child_history_key TEXT NOT NULL,
  role TEXT NOT NULL,
  title TEXT NOT NULL,
  prompt TEXT NOT NULL DEFAULT '',
  runtime_id TEXT,
  model_id TEXT,
  read_only INTEGER NOT NULL DEFAULT 0,
  transcript_mode TEXT NOT NULL DEFAULT 'full_stream'
    CHECK(transcript_mode IN ('full_stream', 'acp_bridged', 'upstream_snapshot')),
  status TEXT NOT NULL DEFAULT 'running',
  summary TEXT,
  output TEXT,
  started_at INTEGER NOT NULL,
  completed_at INTEGER,
  elapsed_ms INTEGER,
  revision INTEGER NOT NULL DEFAULT 1,
  updated_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_subagent_sessions_parent
  ON subagent_sessions(auth_user_id, session_id, parent_logical_history_key, started_at DESC);

CREATE INDEX IF NOT EXISTS idx_subagent_sessions_user_child
  ON subagent_sessions(auth_user_id, session_id, child_session_id);
"#;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentSessionRecord {
    pub child_session_id: String,
    pub subagent_id: String,
    pub auth_user_id: String,
    pub session_id: String,
    pub parent_namespace: String,
    pub parent_chat_session_id: String,
    pub parent_logical_history_key: String,
    pub parent_lane_generation: i64,
    pub parent_client_message_id: String,
    pub child_history_key: String,
    pub role: String,
    pub title: String,
    pub prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    pub read_only: bool,
    pub transcript_mode: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    pub started_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<i64>,
    pub revision: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct UpsertSubagentSession<'a> {
    pub child_session_id: &'a str,
    pub subagent_id: &'a str,
    pub auth_user_id: &'a str,
    pub session_id: &'a str,
    pub parent_namespace: &'a str,
    pub parent_chat_session_id: &'a str,
    pub parent_logical_history_key: &'a str,
    pub parent_lane_generation: i64,
    pub parent_client_message_id: &'a str,
    pub child_history_key: &'a str,
    pub role: &'a str,
    pub title: &'a str,
    pub prompt: &'a str,
    pub runtime_id: Option<&'a str>,
    pub model_id: Option<&'a str>,
    pub read_only: bool,
    pub transcript_mode: &'a str,
    pub status: &'a str,
    pub summary: Option<&'a str>,
    pub output: Option<&'a str>,
    pub started_at: i64,
    pub completed_at: Option<i64>,
    pub elapsed_ms: Option<i64>,
    pub revision: i64,
    pub updated_at: i64,
}

pub fn ensure_subagent_session_tables(connection: &Connection) -> StateResult<()> {
    connection.execute_batch(SUBAGENT_SESSIONS_SCHEMA_SQL)?;
    Ok(())
}

pub fn normalize_transcript_mode(raw: &str) -> &'static str {
    match raw.trim() {
        SUBAGENT_TRANSCRIPT_FULL_STREAM => SUBAGENT_TRANSCRIPT_FULL_STREAM,
        SUBAGENT_TRANSCRIPT_ACP_BRIDGED => SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
        SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT => SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT,
        _ => SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT,
    }
}

fn transcript_mode_rank(mode: &str) -> u8 {
    match mode {
        SUBAGENT_TRANSCRIPT_FULL_STREAM => 3,
        SUBAGENT_TRANSCRIPT_ACP_BRIDGED => 2,
        _ => 1,
    }
}

pub fn upsert_subagent_session(
    connection: &Connection,
    input: &UpsertSubagentSession<'_>,
) -> StateResult<SubagentSessionRecord> {
    let child_session_id = input.child_session_id.trim();
    let subagent_id = input.subagent_id.trim();
    let auth_user_id = input.auth_user_id.trim();
    let session_id = input.session_id.trim();
    let child_history_key = input.child_history_key.trim();
    if child_session_id.is_empty()
        || subagent_id.is_empty()
        || auth_user_id.is_empty()
        || session_id.is_empty()
        || child_history_key.is_empty()
    {
        return Err(StateError::InvalidInput(
            "Subagent session requires non-empty childSessionId, subagentId, authUserId, sessionId, and childHistoryKey"
                .to_string(),
        ));
    }

    let role = normalize_or_default(input.role, "subagent");
    let title = normalize_or_default(input.title, "Subagent task");
    let status = normalize_or_default(input.status, "running");
    let incoming_mode = normalize_transcript_mode(input.transcript_mode);
    let revision = input.revision.max(1);
    let started_at = input.started_at.max(1);
    let updated_at = input.updated_at.max(started_at);
    let parent_lane_generation = input.parent_lane_generation.max(1);

    let transaction = write_transaction(connection)?;
    let existing = get_subagent_session_by_child_id_on(&transaction, child_session_id)?;
    if let Some(current) = existing.as_ref() {
        if current.auth_user_id != auth_user_id || current.session_id != session_id {
            return Err(StateError::InvalidInput(
                "Subagent childSessionId belongs to a different user or project scope".to_string(),
            ));
        }
        if revision < current.revision {
            transaction.commit()?;
            return Ok(current.clone());
        }
    }

    let merged_mode = existing
        .as_ref()
        .map(|current| {
            if transcript_mode_rank(&current.transcript_mode) > transcript_mode_rank(incoming_mode) {
                current.transcript_mode.as_str()
            } else {
                incoming_mode
            }
        })
        .unwrap_or(incoming_mode);
    let merged_prompt = if !input.prompt.trim().is_empty() {
        input.prompt.trim().to_string()
    } else {
        existing
            .as_ref()
            .map(|current| current.prompt.clone())
            .unwrap_or_default()
    };
    let merged_read_only = input.read_only || existing.as_ref().is_some_and(|c| c.read_only);
    let merged_runtime_id = opt_trimmed(input.runtime_id)
        .or_else(|| existing.as_ref().and_then(|c| c.runtime_id.clone()));
    let merged_model_id =
        opt_trimmed(input.model_id).or_else(|| existing.as_ref().and_then(|c| c.model_id.clone()));
    let merged_summary =
        opt_trimmed(input.summary).or_else(|| existing.as_ref().and_then(|c| c.summary.clone()));
    let merged_output =
        opt_trimmed(input.output).or_else(|| existing.as_ref().and_then(|c| c.output.clone()));
    let merged_started_at = existing
        .as_ref()
        .map(|c| c.started_at.min(started_at))
        .unwrap_or(started_at);
    let merged_completed_at = input
        .completed_at
        .filter(|value| *value > 0)
        .or_else(|| existing.as_ref().and_then(|c| c.completed_at));
    let merged_elapsed_ms = input
        .elapsed_ms
        .filter(|value| *value >= 0)
        .or_else(|| existing.as_ref().and_then(|c| c.elapsed_ms));

    transaction.execute(
        "INSERT INTO subagent_sessions (
           child_session_id, subagent_id, auth_user_id, session_id,
           parent_namespace, parent_chat_session_id, parent_logical_history_key,
           parent_lane_generation, parent_client_message_id, child_history_key,
           role, title, prompt, runtime_id, model_id, read_only, transcript_mode,
           status, summary, output, started_at, completed_at, elapsed_ms,
           revision, updated_at
         ) VALUES (
           ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
           ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25
         )
         ON CONFLICT(child_session_id) DO UPDATE SET
           role = excluded.role,
           title = excluded.title,
           prompt = excluded.prompt,
           runtime_id = excluded.runtime_id,
           model_id = excluded.model_id,
           read_only = excluded.read_only,
           transcript_mode = excluded.transcript_mode,
           status = excluded.status,
           summary = excluded.summary,
           output = excluded.output,
           started_at = excluded.started_at,
           completed_at = excluded.completed_at,
           elapsed_ms = excluded.elapsed_ms,
           revision = excluded.revision,
           updated_at = excluded.updated_at",
        params![
            child_session_id,
            subagent_id,
            auth_user_id,
            session_id,
            input.parent_namespace.trim(),
            input.parent_chat_session_id.trim(),
            input.parent_logical_history_key.trim(),
            parent_lane_generation,
            input.parent_client_message_id.trim(),
            child_history_key,
            role,
            title,
            merged_prompt,
            merged_runtime_id,
            merged_model_id,
            i64::from(merged_read_only),
            merged_mode,
            status,
            merged_summary,
            merged_output,
            merged_started_at,
            merged_completed_at,
            merged_elapsed_ms,
            revision,
            updated_at,
        ],
    )?;

    let saved = get_subagent_session_by_child_id_on(&transaction, child_session_id)?
        .ok_or_else(|| StateError::InvalidInput("Failed to read saved subagent session".into()))?;
    transaction.commit()?;
    Ok(saved)
}

pub fn get_subagent_session(
    connection: &Connection,
    auth_user_id: &str,
    session_id: &str,
    child_session_id: &str,
) -> StateResult<Option<SubagentSessionRecord>> {
    let auth_user_id = auth_user_id.trim();
    let session_id = session_id.trim();
    let child_session_id = child_session_id.trim();
    if auth_user_id.is_empty() || session_id.is_empty() || child_session_id.is_empty() {
        return Ok(None);
    }
    connection
        .query_row(
            "SELECT child_session_id, subagent_id, auth_user_id, session_id,
                    parent_namespace, parent_chat_session_id, parent_logical_history_key,
                    parent_lane_generation, parent_client_message_id, child_history_key,
                    role, title, prompt, runtime_id, model_id, read_only, transcript_mode,
                    status, summary, output, started_at, completed_at, elapsed_ms,
                    revision, updated_at
             FROM subagent_sessions
             WHERE auth_user_id = ?1 AND session_id = ?2 AND child_session_id = ?3",
            params![auth_user_id, session_id, child_session_id],
            map_subagent_session,
        )
        .optional()
        .map_err(Into::into)
}

pub fn list_subagent_sessions_for_parent(
    connection: &Connection,
    auth_user_id: &str,
    session_id: &str,
    parent_logical_history_key: Option<&str>,
    limit: usize,
) -> StateResult<Vec<SubagentSessionRecord>> {
    let auth_user_id = auth_user_id.trim();
    let session_id = session_id.trim();
    if auth_user_id.is_empty() || session_id.is_empty() {
        return Ok(Vec::new());
    }
    let limit = limit.clamp(1, 200) as i64;
    if let Some(parent_key) = parent_logical_history_key
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let mut statement = connection.prepare(
            "SELECT child_session_id, subagent_id, auth_user_id, session_id,
                    parent_namespace, parent_chat_session_id, parent_logical_history_key,
                    parent_lane_generation, parent_client_message_id, child_history_key,
                    role, title, prompt, runtime_id, model_id, read_only, transcript_mode,
                    status, summary, output, started_at, completed_at, elapsed_ms,
                    revision, updated_at
             FROM subagent_sessions
             WHERE auth_user_id = ?1 AND session_id = ?2 AND parent_logical_history_key = ?3
             ORDER BY started_at DESC
             LIMIT ?4",
        )?;
        let rows = statement.query_map(
            params![auth_user_id, session_id, parent_key, limit],
            map_subagent_session,
        )?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    } else {
        let mut statement = connection.prepare(
            "SELECT child_session_id, subagent_id, auth_user_id, session_id,
                    parent_namespace, parent_chat_session_id, parent_logical_history_key,
                    parent_lane_generation, parent_client_message_id, child_history_key,
                    role, title, prompt, runtime_id, model_id, read_only, transcript_mode,
                    status, summary, output, started_at, completed_at, elapsed_ms,
                    revision, updated_at
             FROM subagent_sessions
             WHERE auth_user_id = ?1 AND session_id = ?2
             ORDER BY started_at DESC
             LIMIT ?3",
        )?;
        let rows = statement.query_map(
            params![auth_user_id, session_id, limit],
            map_subagent_session,
        )?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }
}

pub fn delete_subagent_sessions_for_parent(
    connection: &Connection,
    auth_user_id: &str,
    session_id: &str,
    parent_logical_history_key: &str,
) -> StateResult<Vec<String>> {
    let auth_user_id = auth_user_id.trim();
    let session_id = session_id.trim();
    let parent_logical_history_key = parent_logical_history_key.trim();
    if auth_user_id.is_empty() || session_id.is_empty() || parent_logical_history_key.is_empty() {
        return Ok(Vec::new());
    }

    let transaction = write_transaction(connection)?;
    let rows = {
        let mut statement = transaction.prepare(
            "SELECT child_session_id, child_history_key
             FROM subagent_sessions
             WHERE auth_user_id = ?1 AND session_id = ?2 AND parent_logical_history_key = ?3",
        )?;
        statement
            .query_map(
                params![auth_user_id, session_id, parent_logical_history_key],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )?
            .collect::<Result<Vec<_>, _>>()?
    };
    let child_history_keys = delete_child_rows_in_tx(&transaction, &rows)?;
    transaction.commit()?;
    Ok(child_history_keys)
}

pub fn delete_subagent_sessions_for_project(
    connection: &Connection,
    auth_user_id: &str,
    session_id: &str,
) -> StateResult<Vec<String>> {
    let auth_user_id = auth_user_id.trim();
    let session_id = session_id.trim();
    if auth_user_id.is_empty() || session_id.is_empty() {
        return Ok(Vec::new());
    }

    let transaction = write_transaction(connection)?;
    let rows = {
        let mut statement = transaction.prepare(
            "SELECT child_session_id, child_history_key
             FROM subagent_sessions
             WHERE auth_user_id = ?1 AND session_id = ?2",
        )?;
        statement
            .query_map(params![auth_user_id, session_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?
    };
    let child_history_keys = delete_child_rows_in_tx(&transaction, &rows)?;
    transaction.commit()?;
    Ok(child_history_keys)
}

fn delete_child_rows_in_tx(
    transaction: &rusqlite::Transaction<'_>,
    rows: &[(String, String)],
) -> StateResult<Vec<String>> {
    let mut deleted_history_keys = Vec::with_capacity(rows.len());
    for (child_session_id, child_history_key) in rows {
        transaction.execute(
            "DELETE FROM history_entries WHERE namespace = ?1 AND session_id = ?2",
            params![WEB_SUBAGENT_NAMESPACE, child_history_key],
        )?;
        transaction.execute(
            "DELETE FROM history_session_links WHERE namespace = ?1 AND session_id = ?2",
            params![WEB_SUBAGENT_NAMESPACE, child_history_key],
        )?;
        transaction.execute(
            "DELETE FROM sync_events WHERE namespace = ?1 AND lane_key = ?2",
            params![WEB_SUBAGENT_NAMESPACE, child_history_key],
        )?;
        transaction.execute(
            "DELETE FROM sync_lane_state WHERE namespace = ?1 AND lane_key = ?2",
            params![WEB_SUBAGENT_NAMESPACE, child_history_key],
        )?;
        transaction.execute(
            "DELETE FROM subagent_sessions WHERE child_session_id = ?1",
            params![child_session_id],
        )?;
        deleted_history_keys.push(child_history_key.clone());
    }
    Ok(deleted_history_keys)
}

fn get_subagent_session_by_child_id_on(
    connection: &Connection,
    child_session_id: &str,
) -> StateResult<Option<SubagentSessionRecord>> {
    connection
        .query_row(
            "SELECT child_session_id, subagent_id, auth_user_id, session_id,
                    parent_namespace, parent_chat_session_id, parent_logical_history_key,
                    parent_lane_generation, parent_client_message_id, child_history_key,
                    role, title, prompt, runtime_id, model_id, read_only, transcript_mode,
                    status, summary, output, started_at, completed_at, elapsed_ms,
                    revision, updated_at
             FROM subagent_sessions
             WHERE child_session_id = ?1",
            params![child_session_id],
            map_subagent_session,
        )
        .optional()
        .map_err(Into::into)
}

fn map_subagent_session(row: &Row<'_>) -> rusqlite::Result<SubagentSessionRecord> {
    Ok(SubagentSessionRecord {
        child_session_id: row.get(0)?,
        subagent_id: row.get(1)?,
        auth_user_id: row.get(2)?,
        session_id: row.get(3)?,
        parent_namespace: row.get(4)?,
        parent_chat_session_id: row.get(5)?,
        parent_logical_history_key: row.get(6)?,
        parent_lane_generation: row.get(7)?,
        parent_client_message_id: row.get(8)?,
        child_history_key: row.get(9)?,
        role: row.get(10)?,
        title: row.get(11)?,
        prompt: row.get(12)?,
        runtime_id: row.get(13)?,
        model_id: row.get(14)?,
        read_only: row.get::<_, i64>(15)? != 0,
        transcript_mode: row.get(16)?,
        status: row.get(17)?,
        summary: row.get(18)?,
        output: row.get(19)?,
        started_at: row.get(20)?,
        completed_at: row.get(21)?,
        elapsed_ms: row.get(22)?,
        revision: row.get(23)?,
        updated_at: row.get(24)?,
    })
}

fn normalize_or_default(value: &str, fallback: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn opt_trimmed(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use ads_contract::ws::HistoryEntry;
    use serde_json::json;

    use super::*;
    use crate::{
        AppendSyncEvent, DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION, DEFAULT_HISTORY_MAX_TEXT_LENGTH,
        HistoryStore, StateDb, SyncEventStore, logical_history_key, subagent_chat_session_id,
    };

    #[test]
    fn upsert_enforces_revision_mode_upgrade_and_scope_isolation() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = StateDb::open(dir.path().join("state.db")).expect("state db");
        let conn = db.connect().expect("conn");

        let child_id = subagent_chat_session_id("cm-1", "sub-1");
        let parent_key = logical_history_key("user-1", "proj-1", "main");
        let child_key = logical_history_key("user-1", "proj-1", &child_id);

        let initial = upsert_subagent_session(
            &conn,
            &UpsertSubagentSession {
                child_session_id: &child_id,
                subagent_id: "sub-1",
                auth_user_id: "user-1",
                session_id: "proj-1",
                parent_namespace: "web-acopilot",
                parent_chat_session_id: "main",
                parent_logical_history_key: &parent_key,
                parent_lane_generation: 1,
                parent_client_message_id: "cm-1",
                child_history_key: &child_key,
                role: "reviewer",
                title: "Review PR",
                prompt: "Audit changes",
                runtime_id: Some("acp"),
                model_id: Some("codex"),
                read_only: true,
                transcript_mode: SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT,
                status: "running",
                summary: None,
                output: None,
                started_at: 1_000,
                completed_at: None,
                elapsed_ms: None,
                revision: 2,
                updated_at: 1_000,
            },
        )
        .expect("initial upsert");
        assert_eq!(initial.transcript_mode, SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT);
        assert!(initial.read_only);

        // Stale revision is ignored.
        let stale = upsert_subagent_session(
            &conn,
            &UpsertSubagentSession {
                child_session_id: &child_id,
                subagent_id: "sub-1",
                auth_user_id: "user-1",
                session_id: "proj-1",
                parent_namespace: "web-acopilot",
                parent_chat_session_id: "main",
                parent_logical_history_key: &parent_key,
                parent_lane_generation: 1,
                parent_client_message_id: "cm-1",
                child_history_key: &child_key,
                role: "reviewer",
                title: "Stale title",
                prompt: "",
                runtime_id: None,
                model_id: None,
                read_only: false,
                transcript_mode: SUBAGENT_TRANSCRIPT_FULL_STREAM,
                status: "failed",
                summary: Some("stale"),
                output: None,
                started_at: 1_000,
                completed_at: Some(1_100),
                elapsed_ms: Some(100),
                revision: 1,
                updated_at: 1_100,
            },
        )
        .expect("stale upsert returns current");
        assert_eq!(stale.title, "Review PR");
        assert_eq!(stale.status, "running");

        // Higher revision upgrades transcript_mode from upstream_snapshot -> acp_bridged.
        let upgraded = upsert_subagent_session(
            &conn,
            &UpsertSubagentSession {
                child_session_id: &child_id,
                subagent_id: "sub-1",
                auth_user_id: "user-1",
                session_id: "proj-1",
                parent_namespace: "web-acopilot",
                parent_chat_session_id: "main",
                parent_logical_history_key: &parent_key,
                parent_lane_generation: 1,
                parent_client_message_id: "cm-1",
                child_history_key: &child_key,
                role: "reviewer",
                title: "Review PR",
                prompt: "",
                runtime_id: None,
                model_id: None,
                read_only: false,
                transcript_mode: SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                status: "running",
                summary: Some("Inspecting files"),
                output: None,
                started_at: 1_050,
                completed_at: None,
                elapsed_ms: None,
                revision: 3,
                updated_at: 1_200,
            },
        )
        .expect("upgraded upsert");
        assert_eq!(upgraded.transcript_mode, SUBAGENT_TRANSCRIPT_ACP_BRIDGED);
        assert_eq!(upgraded.prompt, "Audit changes");
        assert!(upgraded.read_only);
        assert_eq!(upgraded.started_at, 1_000);

        // Terminal update with lower transcript_mode never downgrades acp_bridged.
        let completed = upsert_subagent_session(
            &conn,
            &UpsertSubagentSession {
                child_session_id: &child_id,
                subagent_id: "sub-1",
                auth_user_id: "user-1",
                session_id: "proj-1",
                parent_namespace: "web-acopilot",
                parent_chat_session_id: "main",
                parent_logical_history_key: &parent_key,
                parent_lane_generation: 1,
                parent_client_message_id: "cm-1",
                child_history_key: &child_key,
                role: "reviewer",
                title: "Review PR",
                prompt: "",
                runtime_id: None,
                model_id: None,
                read_only: false,
                transcript_mode: SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT,
                status: "completed",
                summary: Some("Looks good"),
                output: Some("All checks passed"),
                started_at: 1_000,
                completed_at: Some(2_000),
                elapsed_ms: Some(1_000),
                revision: 4,
                updated_at: 2_000,
            },
        )
        .expect("completed upsert");
        assert_eq!(completed.transcript_mode, SUBAGENT_TRANSCRIPT_ACP_BRIDGED);
        assert_eq!(completed.status, "completed");
        assert_eq!(completed.output.as_deref(), Some("All checks passed"));

        // Different user/project scope cannot overwrite or read.
        let wrong_scope = upsert_subagent_session(
            &conn,
            &UpsertSubagentSession {
                child_session_id: &child_id,
                subagent_id: "sub-1",
                auth_user_id: "user-2",
                session_id: "proj-1",
                parent_namespace: "web-acopilot",
                parent_chat_session_id: "main",
                parent_logical_history_key: &parent_key,
                parent_lane_generation: 1,
                parent_client_message_id: "cm-1",
                child_history_key: &child_key,
                role: "reviewer",
                title: "Hijack",
                prompt: "",
                runtime_id: None,
                model_id: None,
                read_only: false,
                transcript_mode: SUBAGENT_TRANSCRIPT_FULL_STREAM,
                status: "failed",
                summary: None,
                output: None,
                started_at: 1_000,
                completed_at: None,
                elapsed_ms: None,
                revision: 99,
                updated_at: 3_000,
            },
        );
        assert!(wrong_scope.is_err());
        assert!(
            get_subagent_session(&conn, "user-2", "proj-1", &child_id)
                .expect("query")
                .is_none()
        );
        assert!(
            get_subagent_session(&conn, "user-1", "proj-2", &child_id)
                .expect("query")
                .is_none()
        );
    }

    #[test]
    fn delete_cascades_child_history_and_sync_events() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = StateDb::open(dir.path().join("state.db")).expect("state db");
        let mut conn = db.connect().expect("conn");

        let child_id = subagent_chat_session_id("cm-2", "sub-2");
        let parent_key = logical_history_key("user-1", "proj-1", "main");
        let child_key = logical_history_key("user-1", "proj-1", &child_id);

        upsert_subagent_session(
            &conn,
            &UpsertSubagentSession {
                child_session_id: &child_id,
                subagent_id: "sub-2",
                auth_user_id: "user-1",
                session_id: "proj-1",
                parent_namespace: "web-acopilot",
                parent_chat_session_id: "main",
                parent_logical_history_key: &parent_key,
                parent_lane_generation: 1,
                parent_client_message_id: "cm-2",
                child_history_key: &child_key,
                role: "research",
                title: "Inspect store",
                prompt: "Read files",
                runtime_id: Some("native"),
                model_id: Some("gpt-5"),
                read_only: true,
                transcript_mode: SUBAGENT_TRANSCRIPT_FULL_STREAM,
                status: "completed",
                summary: Some("Done"),
                output: Some("Summary"),
                started_at: 1_000,
                completed_at: Some(1_500),
                elapsed_ms: Some(500),
                revision: 1,
                updated_at: 1_500,
            },
        )
        .expect("upsert");

        let history = HistoryStore::new(
            WEB_SUBAGENT_NAMESPACE,
            DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
            DEFAULT_HISTORY_MAX_TEXT_LENGTH,
        );
        history
            .add(
                &conn,
                &child_key,
                HistoryEntry {
                    role: "user".to_string(),
                    text: "Read files".to_string(),
                    ts: 1_000,
                    kind: None,
                },
            )
            .expect("add child history");
        let sync = SyncEventStore::default();
        let thought_payload = json!({ "type": "thought", "delta": "Checking" });
        sync.append(
            &mut conn,
            AppendSyncEvent {
                namespace: WEB_SUBAGENT_NAMESPACE,
                lane_key: &child_key,
                event_type: "thought",
                event_id: None,
                revision: None,
                payload: &thought_payload,
                ts: Some(1_050),
                run_id: None,
            },
        )
        .expect("append sync event");

        let listed =
            list_subagent_sessions_for_parent(&conn, "user-1", "proj-1", Some(&parent_key), 20)
                .expect("list");
        assert_eq!(listed.len(), 1);

        let deleted = delete_subagent_sessions_for_parent(&conn, "user-1", "proj-1", &parent_key)
            .expect("delete");
        assert_eq!(deleted, vec![child_key.clone()]);
        assert!(
            get_subagent_session(&conn, "user-1", "proj-1", &child_id)
                .expect("get after delete")
                .is_none()
        );
        assert!(history.get(&conn, &child_key).expect("history").is_empty());
        assert!(
            sync.read_after(&conn, WEB_SUBAGENT_NAMESPACE, &child_key, None, Some(50))
                .expect("sync read")
                .events
                .is_empty()
        );
    }
}
