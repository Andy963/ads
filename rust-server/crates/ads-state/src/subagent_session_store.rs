use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::{StateError, StateResult, WEB_SUBAGENT_NAMESPACE, write_transaction};

pub const SUBAGENT_TRANSCRIPT_FULL_STREAM: &str = "full_stream";
pub const SUBAGENT_TRANSCRIPT_ACP_BRIDGED: &str = "acp_bridged";
pub const SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT: &str = "upstream_snapshot";
pub const SUBAGENT_RESTART_INTERRUPTED_REASON: &str = "Subagent interrupted by server restart.";
pub const SUBAGENT_SYNC_TIMEOUT_DISCOVERY_REASON: &str =
    "Subagent sync timed out while locating upstream transcript.";
pub const SUBAGENT_SYNC_TIMEOUT_WATCH_REASON: &str =
    "Subagent sync timed out after exceeding maximum watch duration.";

fn is_recoverable_transient_error_summary(summary: Option<&str>) -> bool {
    matches!(
        summary,
        Some(
            SUBAGENT_RESTART_INTERRUPTED_REASON
                | SUBAGENT_SYNC_TIMEOUT_DISCOVERY_REASON
                | SUBAGENT_SYNC_TIMEOUT_WATCH_REASON
        )
    )
}

const SUBAGENT_SESSIONS_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS subagent_sessions (
  child_session_id TEXT NOT NULL,
  subagent_id TEXT NOT NULL,
  auth_user_id TEXT NOT NULL,
  session_id TEXT NOT NULL,
  parent_namespace TEXT NOT NULL,
  parent_chat_session_id TEXT NOT NULL,
  parent_logical_history_key TEXT NOT NULL,
  parent_lane_generation INTEGER NOT NULL DEFAULT 1 CHECK(parent_lane_generation >= 1),
  parent_client_message_id TEXT NOT NULL DEFAULT '',
  child_history_key TEXT NOT NULL,
  role TEXT NOT NULL,
  title TEXT NOT NULL,
  prompt TEXT NOT NULL DEFAULT '',
  runtime_id TEXT,
  model_id TEXT,
  reasoning_effort TEXT,
  read_only INTEGER NOT NULL DEFAULT 0 CHECK(read_only IN (0, 1)),
  transcript_mode TEXT NOT NULL DEFAULT 'full_stream'
    CHECK(transcript_mode IN ('full_stream', 'acp_bridged', 'upstream_snapshot')),
  status TEXT NOT NULL DEFAULT 'running',
  summary TEXT,
  output TEXT,
  started_at INTEGER NOT NULL,
  completed_at INTEGER,
  elapsed_ms INTEGER,
  upstream_session_id TEXT,
  parent_upstream_session_id TEXT,
  transcript_path TEXT,
  background_async INTEGER NOT NULL DEFAULT 0 CHECK(background_async IN (0, 1)),
  ingested_step_count INTEGER NOT NULL DEFAULT 0 CHECK(ingested_step_count >= 0),
  revision INTEGER NOT NULL DEFAULT 1 CHECK(revision >= 1),
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (auth_user_id, session_id, child_session_id)
);

CREATE INDEX IF NOT EXISTS idx_subagent_sessions_parent
  ON subagent_sessions(auth_user_id, session_id, parent_logical_history_key, started_at DESC);

CREATE INDEX IF NOT EXISTS idx_subagent_sessions_status
  ON subagent_sessions(status, updated_at);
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_session_id: Option<String>,
    #[serde(default, skip_serializing)]
    pub parent_upstream_session_id: Option<String>,
    #[serde(default, skip_serializing)]
    pub transcript_path: Option<String>,
    #[serde(default)]
    pub background_async: bool,
    #[serde(default)]
    pub ingested_step_count: i64,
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
    pub reasoning_effort: Option<&'a str>,
    pub read_only: bool,
    pub transcript_mode: &'a str,
    pub status: &'a str,
    pub summary: Option<&'a str>,
    pub output: Option<&'a str>,
    pub started_at: i64,
    pub completed_at: Option<i64>,
    pub elapsed_ms: Option<i64>,
    pub upstream_session_id: Option<&'a str>,
    pub parent_upstream_session_id: Option<&'a str>,
    pub transcript_path: Option<&'a str>,
    pub background_async: bool,
    pub ingested_step_count: i64,
    pub revision: i64,
    pub updated_at: i64,
}

/// Update-only payload for background transcript sync and on-demand HTTP backfill.
/// Never inserts a deleted row, protecting against clear/delete TOCTOU resurrection.
#[derive(Debug, Clone)]
pub struct UpdateSyncedSubagentSession<'a> {
    pub auth_user_id: &'a str,
    pub session_id: &'a str,
    pub child_session_id: &'a str,
    pub model_id: Option<&'a str>,
    pub reasoning_effort: Option<&'a str>,
    pub transcript_mode: &'a str,
    pub status: &'a str,
    pub summary: Option<&'a str>,
    pub output: Option<&'a str>,
    pub started_at: i64,
    pub completed_at: Option<i64>,
    pub elapsed_ms: Option<i64>,
    pub upstream_session_id: Option<&'a str>,
    pub parent_upstream_session_id: Option<&'a str>,
    pub transcript_path: Option<&'a str>,
    pub ingested_step_count: i64,
    pub updated_at: i64,
    pub clear_restart_error_summary: bool,
}

pub fn ensure_subagent_session_tables(connection: &Connection) -> StateResult<()> {
    connection.execute_batch(SUBAGENT_SESSIONS_SCHEMA_SQL)?;
    ensure_subagent_column(connection, "reasoning_effort", "TEXT")?;
    ensure_subagent_column(connection, "upstream_session_id", "TEXT")?;
    ensure_subagent_column(connection, "parent_upstream_session_id", "TEXT")?;
    ensure_subagent_column(connection, "transcript_path", "TEXT")?;
    ensure_subagent_column(
        connection,
        "background_async",
        "INTEGER NOT NULL DEFAULT 0 CHECK(background_async IN (0, 1))",
    )?;
    ensure_subagent_column(
        connection,
        "ingested_step_count",
        "INTEGER NOT NULL DEFAULT 0 CHECK(ingested_step_count >= 0)",
    )?;
    Ok(())
}

fn ensure_subagent_column(
    connection: &Connection,
    column: &str,
    definition: &str,
) -> StateResult<()> {
    let exists: i64 = connection.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('subagent_sessions') WHERE name = ?1",
        params![column],
        |row| row.get(0),
    )?;
    if exists == 0 {
        connection.execute(
            &format!("ALTER TABLE subagent_sessions ADD COLUMN {column} {definition}"),
            [],
        )?;
    }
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

fn is_terminal_subagent_status(status: &str) -> bool {
    !status.trim().eq_ignore_ascii_case("running")
}

pub fn upsert_subagent_session(
    connection: &Connection,
    input: &UpsertSubagentSession<'_>,
) -> StateResult<SubagentSessionRecord> {
    upsert_subagent_session_checked(connection, input).map(|(record, _)| record)
}

/// Inserts or updates a subagent session row and returns `(saved_record, applied)`.
/// When `applied == false`, the incoming update was stale (lower revision, or attempted
/// to regress a terminal/cancelled row without a higher revision) and the existing row
/// was returned untouched.
pub fn upsert_subagent_session_checked(
    connection: &Connection,
    input: &UpsertSubagentSession<'_>,
) -> StateResult<(SubagentSessionRecord, bool)> {
    let child_session_id = input.child_session_id.trim();
    let subagent_id = input.subagent_id.trim();
    let auth_user_id = input.auth_user_id.trim();
    let session_id = input.session_id.trim();
    let parent_logical_history_key = input.parent_logical_history_key.trim();
    let child_history_key = input.child_history_key.trim();
    if child_session_id.is_empty()
        || subagent_id.is_empty()
        || auth_user_id.is_empty()
        || session_id.is_empty()
        || parent_logical_history_key.is_empty()
        || child_history_key.is_empty()
    {
        return Err(StateError::InvalidInput(
            "Subagent session requires non-empty childSessionId, subagentId, authUserId, sessionId, parentLogicalHistoryKey, and childHistoryKey"
                .to_string(),
        ));
    }

    let incoming_status = normalize_or_default(input.status, "running");
    let incoming_mode = normalize_transcript_mode(input.transcript_mode);
    let mut revision = input.revision.max(1);
    let started_at = input.started_at.max(1);
    let updated_at = input.updated_at.max(started_at);
    let parent_lane_generation = input.parent_lane_generation.max(1);

    let transaction = write_transaction(connection)?;
    let existing = get_subagent_session(&transaction, auth_user_id, session_id, child_session_id)?;
    if let Some(current) = existing.as_ref() {
        if current.parent_logical_history_key != parent_logical_history_key {
            return Err(StateError::InvalidInput(
                "Subagent childSessionId belongs to a different parent conversation".to_string(),
            ));
        }
        // For dual-writer `background_async` subagents (where the background transcript
        // watcher may have already incremented the DB revision), allow an explicit terminal
        // cancellation/failure from the parent bridge to advance past the watcher's revision.
        // Single-writer rows strictly enforce monotonic revision ordering.
        let force_terminal_override = current.background_async
            && !is_terminal_subagent_status(&current.status)
            && matches!(incoming_status.as_str(), "cancelled" | "failed");
        if revision < current.revision {
            if force_terminal_override {
                revision = current.revision + 1;
            } else {
                transaction.commit()?;
                return Ok((current.clone(), false));
            }
        }
        // Sticky cancelled guard: never let a later completed frame overwrite an explicit cancel.
        if current.status == "cancelled" && incoming_status == "completed" {
            transaction.commit()?;
            return Ok((current.clone(), false));
        }
        // Authoritative completion guard for dual-writer `background_async` rows: once the
        // background transcript watcher has recorded `completed`, stale parent-bridge frames
        // (late `running` tool updates, synthetic `cancelled`, or `failed`) must never regress it.
        if current.background_async
            && current.status == "completed"
            && incoming_status != "completed"
        {
            transaction.commit()?;
            return Ok((current.clone(), false));
        }
    }

    let role = opt_trimmed(Some(input.role))
        .or_else(|| {
            existing
                .as_ref()
                .and_then(|current| opt_trimmed(Some(&current.role)))
        })
        .unwrap_or_else(|| "subagent".to_string());
    let title = opt_trimmed(Some(input.title))
        .or_else(|| {
            existing
                .as_ref()
                .and_then(|current| opt_trimmed(Some(&current.title)))
        })
        .unwrap_or_else(|| "Subagent task".to_string());
    let status = match existing.as_ref() {
        Some(current)
            if revision == current.revision
                && is_terminal_subagent_status(&current.status)
                && !is_terminal_subagent_status(&incoming_status) =>
        {
            current.status.clone()
        }
        _ => incoming_status,
    };

    let merged_mode = existing
        .as_ref()
        .map(|current| {
            if transcript_mode_rank(&current.transcript_mode) > transcript_mode_rank(incoming_mode)
            {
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
    let merged_reasoning_effort = opt_trimmed(input.reasoning_effort)
        .or_else(|| existing.as_ref().and_then(|c| c.reasoning_effort.clone()));
    let merged_summary =
        opt_trimmed(input.summary).or_else(|| existing.as_ref().and_then(|c| c.summary.clone()));
    let merged_output =
        opt_trimmed(input.output).or_else(|| existing.as_ref().and_then(|c| c.output.clone()));
    let merged_started_at = existing
        .as_ref()
        .map(|c| c.started_at.min(started_at))
        .unwrap_or(started_at);
    let (merged_completed_at, merged_elapsed_ms) = if !is_terminal_subagent_status(&status) {
        (None, None)
    } else {
        (
            input
                .completed_at
                .filter(|value| *value > 0)
                .or_else(|| existing.as_ref().and_then(|c| c.completed_at)),
            input
                .elapsed_ms
                .filter(|value| *value >= 0)
                .or_else(|| existing.as_ref().and_then(|c| c.elapsed_ms)),
        )
    };
    let merged_upstream_session_id = opt_trimmed(input.upstream_session_id).or_else(|| {
        existing
            .as_ref()
            .and_then(|c| c.upstream_session_id.clone())
    });
    let merged_parent_upstream_session_id =
        opt_trimmed(input.parent_upstream_session_id).or_else(|| {
            existing
                .as_ref()
                .and_then(|c| c.parent_upstream_session_id.clone())
        });
    let merged_transcript_path = opt_trimmed(input.transcript_path)
        .or_else(|| existing.as_ref().and_then(|c| c.transcript_path.clone()));
    let merged_background_async =
        input.background_async || existing.as_ref().is_some_and(|c| c.background_async);
    let incoming_ingested = input.ingested_step_count.max(0);
    let merged_ingested_step_count = existing
        .as_ref()
        .map(|c| c.ingested_step_count.max(incoming_ingested))
        .unwrap_or(incoming_ingested);

    transaction.execute(
        "INSERT INTO subagent_sessions (
           child_session_id, subagent_id, auth_user_id, session_id,
           parent_namespace, parent_chat_session_id, parent_logical_history_key,
           parent_lane_generation, parent_client_message_id, child_history_key,
           role, title, prompt, runtime_id, model_id, reasoning_effort,
           read_only, transcript_mode, status, summary, output, started_at,
           completed_at, elapsed_ms, upstream_session_id, parent_upstream_session_id,
           transcript_path, background_async, ingested_step_count, revision, updated_at
         ) VALUES (
           ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
           ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24,
           ?25, ?26, ?27, ?28, ?29, ?30, ?31
         )
         ON CONFLICT(auth_user_id, session_id, child_session_id) DO UPDATE SET
           role = excluded.role,
           title = excluded.title,
           prompt = excluded.prompt,
           runtime_id = excluded.runtime_id,
           model_id = excluded.model_id,
           reasoning_effort = excluded.reasoning_effort,
           read_only = excluded.read_only,
           transcript_mode = excluded.transcript_mode,
           status = excluded.status,
           summary = excluded.summary,
           output = excluded.output,
           started_at = excluded.started_at,
           completed_at = excluded.completed_at,
           elapsed_ms = excluded.elapsed_ms,
           upstream_session_id = excluded.upstream_session_id,
           parent_upstream_session_id = excluded.parent_upstream_session_id,
           transcript_path = excluded.transcript_path,
           background_async = excluded.background_async,
           ingested_step_count = excluded.ingested_step_count,
           revision = excluded.revision,
           updated_at = excluded.updated_at",
        params![
            child_session_id,
            subagent_id,
            auth_user_id,
            session_id,
            input.parent_namespace.trim(),
            input.parent_chat_session_id.trim(),
            parent_logical_history_key,
            parent_lane_generation,
            input.parent_client_message_id.trim(),
            child_history_key,
            role,
            title,
            merged_prompt,
            merged_runtime_id,
            merged_model_id,
            merged_reasoning_effort,
            i64::from(merged_read_only),
            merged_mode,
            status,
            merged_summary,
            merged_output,
            merged_started_at,
            merged_completed_at,
            merged_elapsed_ms,
            merged_upstream_session_id,
            merged_parent_upstream_session_id,
            merged_transcript_path,
            i64::from(merged_background_async),
            merged_ingested_step_count,
            revision,
            updated_at,
        ],
    )?;

    let saved = get_subagent_session(&transaction, auth_user_id, session_id, child_session_id)?
        .ok_or_else(|| StateError::InvalidInput("Failed to read saved subagent session".into()))?;
    transaction.commit()?;
    Ok((saved, true))
}

/// Update-only sync persistence for background transcript watchers and HTTP backfill.
/// Returns `Ok(None)` without writing if the row was concurrently deleted (preventing
/// TOCTOU resurrection) or if an explicit `cancelled` status would be overwritten.
pub fn update_synced_subagent_session(
    connection: &Connection,
    input: &UpdateSyncedSubagentSession<'_>,
) -> StateResult<Option<SubagentSessionRecord>> {
    let auth_user_id = input.auth_user_id.trim();
    let session_id = input.session_id.trim();
    let child_session_id = input.child_session_id.trim();
    if auth_user_id.is_empty() || session_id.is_empty() || child_session_id.is_empty() {
        return Ok(None);
    }

    let transaction = write_transaction(connection)?;
    let Some(current) =
        get_subagent_session(&transaction, auth_user_id, session_id, child_session_id)?
    else {
        transaction.commit()?;
        return Ok(None);
    };

    let incoming_status = normalize_or_default(input.status, &current.status);
    if current.status == "cancelled" && incoming_status != "cancelled" {
        transaction.commit()?;
        return Ok(None);
    }

    let incoming_mode = normalize_transcript_mode(input.transcript_mode);
    let merged_mode =
        if transcript_mode_rank(&current.transcript_mode) > transcript_mode_rank(incoming_mode) {
            current.transcript_mode.as_str()
        } else {
            incoming_mode
        };
    let merged_model_id = opt_trimmed(input.model_id).or_else(|| current.model_id.clone());
    let merged_reasoning_effort =
        opt_trimmed(input.reasoning_effort).or_else(|| current.reasoning_effort.clone());

    let existing_summary = if input.clear_restart_error_summary
        && is_recoverable_transient_error_summary(current.summary.as_deref())
    {
        None
    } else {
        current.summary.clone()
    };
    let existing_output = if input.clear_restart_error_summary
        && is_recoverable_transient_error_summary(current.output.as_deref())
    {
        None
    } else {
        current.output.clone()
    };
    let merged_summary = opt_trimmed(input.summary).or(existing_summary);
    let merged_output = opt_trimmed(input.output).or(existing_output);

    let merged_started_at = if input.started_at > 0 {
        current.started_at.min(input.started_at)
    } else {
        current.started_at
    };
    let (merged_completed_at, merged_elapsed_ms) = if !is_terminal_subagent_status(&incoming_status)
    {
        (None, None)
    } else {
        (
            input
                .completed_at
                .filter(|v| *v > 0)
                .or(current.completed_at),
            input.elapsed_ms.filter(|v| *v >= 0).or(current.elapsed_ms),
        )
    };
    let merged_upstream_session_id =
        opt_trimmed(input.upstream_session_id).or_else(|| current.upstream_session_id.clone());
    let merged_parent_upstream_session_id = opt_trimmed(input.parent_upstream_session_id)
        .or_else(|| current.parent_upstream_session_id.clone());
    let merged_transcript_path =
        opt_trimmed(input.transcript_path).or_else(|| current.transcript_path.clone());
    let merged_ingested = current
        .ingested_step_count
        .max(input.ingested_step_count.max(0));
    let next_revision = current.revision + 1;
    let updated_at = input.updated_at.max(merged_started_at);

    let changed = transaction.execute(
        "UPDATE subagent_sessions
         SET model_id = ?1,
             reasoning_effort = ?2,
             transcript_mode = ?3,
             status = ?4,
             summary = ?5,
             output = ?6,
             started_at = ?7,
             completed_at = ?8,
             elapsed_ms = ?9,
             upstream_session_id = ?10,
             parent_upstream_session_id = ?11,
             transcript_path = ?12,
             ingested_step_count = ?13,
             revision = ?14,
             updated_at = ?15
         WHERE auth_user_id = ?16 AND session_id = ?17 AND child_session_id = ?18",
        params![
            merged_model_id,
            merged_reasoning_effort,
            merged_mode,
            incoming_status,
            merged_summary,
            merged_output,
            merged_started_at,
            merged_completed_at,
            merged_elapsed_ms,
            merged_upstream_session_id,
            merged_parent_upstream_session_id,
            merged_transcript_path,
            merged_ingested,
            next_revision,
            updated_at,
            auth_user_id,
            session_id,
            child_session_id,
        ],
    )?;
    if changed == 0 {
        transaction.commit()?;
        return Ok(None);
    }

    if input.clear_restart_error_summary && incoming_status == "completed" {
        let _ = transaction.execute(
            "DELETE FROM history_entries
             WHERE namespace = ?1 AND session_id = ?2 AND role = 'status' AND kind = 'error'
               AND text IN (?3, ?4, ?5)",
            params![
                WEB_SUBAGENT_NAMESPACE,
                &current.child_history_key,
                SUBAGENT_RESTART_INTERRUPTED_REASON,
                SUBAGENT_SYNC_TIMEOUT_DISCOVERY_REASON,
                SUBAGENT_SYNC_TIMEOUT_WATCH_REASON,
            ],
        )?;
    }

    let saved = get_subagent_session(&transaction, auth_user_id, session_id, child_session_id)?;
    transaction.commit()?;
    Ok(saved)
}

/// Snapshot of unsynced discovery metadata observed by a watcher tick before discovery failed.
/// Used by `fail_running_subagent_session_on_timeout` to ensure `DiscoveryGrace` only fails a
/// row that has neither ingested disk transcript steps (`ingested_step_count > 0`) nor gained new
/// `upstream_session_id` / `transcript_path` values since the timed-out tick read it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubagentTimeoutDiscoveryGuard {
    pub expected_upstream_session_id: Option<String>,
    pub expected_transcript_path: Option<String>,
}

fn normalize_optional_discovery_field(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|trimmed| !trimmed.is_empty())
}

/// Atomically transitions a `running` subagent row to `failed` on watcher timeout without
/// overwriting concurrently finalized (`completed`/`failed`/`cancelled`), deleted, or (when
/// `discovery_guard` is provided) concurrently progressed or metadata-updated rows.
pub fn fail_running_subagent_session_on_timeout(
    connection: &Connection,
    auth_user_id: &str,
    session_id: &str,
    child_session_id: &str,
    discovery_guard: Option<&SubagentTimeoutDiscoveryGuard>,
    error_message: &str,
    now: i64,
) -> StateResult<Option<SubagentSessionRecord>> {
    let auth_user_id = auth_user_id.trim();
    let session_id = session_id.trim();
    let child_session_id = child_session_id.trim();
    if auth_user_id.is_empty() || session_id.is_empty() || child_session_id.is_empty() {
        return Ok(None);
    }

    let transaction = write_transaction(connection)?;
    let Some(current) =
        get_subagent_session(&transaction, auth_user_id, session_id, child_session_id)?
    else {
        transaction.commit()?;
        return Ok(None);
    };
    if current.status != "running" {
        transaction.commit()?;
        return Ok(None);
    }
    if let Some(guard) = discovery_guard {
        let already_progressed = current.ingested_step_count > 0;
        let metadata_changed =
            normalize_optional_discovery_field(current.upstream_session_id.as_deref())
                != normalize_optional_discovery_field(
                    guard.expected_upstream_session_id.as_deref(),
                )
                || normalize_optional_discovery_field(current.transcript_path.as_deref())
                    != normalize_optional_discovery_field(
                        guard.expected_transcript_path.as_deref(),
                    );
        if already_progressed || metadata_changed {
            transaction.commit()?;
            return Ok(None);
        }
    }

    let completed_at = now.max(current.started_at);
    let elapsed_ms = completed_at.saturating_sub(current.started_at);
    let next_revision = current.revision + 1;
    let changed = transaction.execute(
        "UPDATE subagent_sessions
         SET status = 'failed',
             summary = ?1,
             output = ?2,
             completed_at = ?3,
             elapsed_ms = ?4,
             revision = ?5,
             updated_at = ?6
         WHERE auth_user_id = ?7 AND session_id = ?8 AND child_session_id = ?9 AND status = 'running'",
        params![
            error_message,
            error_message,
            completed_at,
            elapsed_ms,
            next_revision,
            completed_at,
            auth_user_id,
            session_id,
            child_session_id,
        ],
    )?;
    if changed == 0 {
        transaction.commit()?;
        return Ok(None);
    }
    let saved = get_subagent_session(&transaction, auth_user_id, session_id, child_session_id)?;
    transaction.commit()?;
    Ok(saved)
}

/// Returns all `upstream_session_id` values claimed by any subagent row across all users
/// and sessions (excluding `exclude_child_session_id`) so transcript discovery cannot steal
/// another user's or project's upstream conversation.
pub fn list_all_claimed_upstream_session_ids(
    connection: &Connection,
    exclude_child_session_id: &str,
) -> StateResult<HashSet<String>> {
    let exclude = exclude_child_session_id.trim();
    let mut statement = connection.prepare(
        "SELECT DISTINCT upstream_session_id
         FROM subagent_sessions
         WHERE upstream_session_id IS NOT NULL
           AND TRIM(upstream_session_id) != ''
           AND child_session_id != ?1",
    )?;
    let rows = statement.query_map(params![exclude], |row| row.get::<_, String>(0))?;
    let mut set = HashSet::new();
    for row in rows {
        let id = row?;
        let trimmed = id.trim();
        if !trimmed.is_empty() {
            set.insert(trimmed.to_string());
        }
    }
    Ok(set)
}

pub fn advance_subagent_ingested_steps(
    connection: &Connection,
    auth_user_id: &str,
    session_id: &str,
    child_session_id: &str,
    ingested_step_count: i64,
    transcript_path: Option<&str>,
    upstream_session_id: Option<&str>,
) -> StateResult<bool> {
    let auth_user_id = auth_user_id.trim();
    let session_id = session_id.trim();
    let child_session_id = child_session_id.trim();
    if auth_user_id.is_empty() || session_id.is_empty() || child_session_id.is_empty() {
        return Ok(false);
    }
    let next_count = ingested_step_count.max(0);
    let clean_path = opt_trimmed(transcript_path);
    let clean_upstream = opt_trimmed(upstream_session_id);
    let updated = connection.execute(
        "UPDATE subagent_sessions
         SET ingested_step_count = MAX(ingested_step_count, ?1),
             transcript_path = COALESCE(?2, transcript_path),
             upstream_session_id = COALESCE(?3, upstream_session_id)
         WHERE auth_user_id = ?4 AND session_id = ?5 AND child_session_id = ?6",
        params![
            next_count,
            clean_path,
            clean_upstream,
            auth_user_id,
            session_id,
            child_session_id
        ],
    )?;
    Ok(updated > 0)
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
                    role, title, prompt, runtime_id, model_id, reasoning_effort,
                    read_only, transcript_mode, status, summary, output, started_at,
                    completed_at, elapsed_ms, upstream_session_id, parent_upstream_session_id,
                    transcript_path, background_async, ingested_step_count,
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
                    role, title, prompt, runtime_id, model_id, reasoning_effort,
                    read_only, transcript_mode, status, summary, output, started_at,
                    completed_at, elapsed_ms, upstream_session_id, parent_upstream_session_id,
                    transcript_path, background_async, ingested_step_count,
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
                    role, title, prompt, runtime_id, model_id, reasoning_effort,
                    read_only, transcript_mode, status, summary, output, started_at,
                    completed_at, elapsed_ms, upstream_session_id, parent_upstream_session_id,
                    transcript_path, background_async, ingested_step_count,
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
    let child_history_keys =
        delete_child_rows_in_tx(&transaction, auth_user_id, session_id, &rows)?;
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
    let child_history_keys =
        delete_subagent_sessions_for_project_in_tx(&transaction, auth_user_id, session_id)?;
    transaction.commit()?;
    Ok(child_history_keys)
}

pub(crate) fn delete_subagent_sessions_for_project_in_tx(
    transaction: &rusqlite::Transaction<'_>,
    auth_user_id: &str,
    session_id: &str,
) -> StateResult<Vec<String>> {
    let auth_user_id = auth_user_id.trim();
    let session_id = session_id.trim();
    if auth_user_id.is_empty() || session_id.is_empty() {
        return Ok(Vec::new());
    }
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
    delete_child_rows_in_tx(transaction, auth_user_id, session_id, &rows)
}

pub fn fail_interrupted_subagent_sessions(connection: &Connection, now: i64) -> StateResult<usize> {
    let now = now.max(1);
    let reason = SUBAGENT_RESTART_INTERRUPTED_REASON;
    let transaction = write_transaction(connection)?;
    let running_rows = {
        let mut statement = transaction.prepare(
            "SELECT auth_user_id, session_id, child_session_id, child_history_key, started_at
             FROM subagent_sessions
             WHERE status = 'running'",
        )?;
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?
    };
    let mut updated = 0usize;
    for (auth_user_id, session_id, child_session_id, child_history_key, started_at) in running_rows
    {
        let completed_at = now.max(started_at);
        let elapsed_ms = completed_at.saturating_sub(started_at);
        let changed = transaction.execute(
            "UPDATE subagent_sessions
             SET status = 'failed',
                 completed_at = COALESCE(completed_at, ?1),
                 elapsed_ms = COALESCE(elapsed_ms, ?2),
                 summary = COALESCE(summary, ?3),
                 output = COALESCE(output, ?3),
                 revision = revision + 1,
                 updated_at = ?1
             WHERE auth_user_id = ?4 AND session_id = ?5 AND child_session_id = ?6
               AND status = 'running'",
            params![
                completed_at,
                elapsed_ms,
                reason,
                auth_user_id,
                session_id,
                child_session_id
            ],
        )?;
        if changed > 0 {
            let _ = transaction.execute(
                "INSERT OR IGNORE INTO history_entries
                   (namespace, session_id, role, text, ts, kind)
                 VALUES (?1, ?2, 'status', ?3, ?4, 'error')",
                params![
                    WEB_SUBAGENT_NAMESPACE,
                    child_history_key,
                    reason,
                    completed_at
                ],
            )?;
            updated += 1;
        }
    }
    transaction.commit()?;
    Ok(updated)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackgroundSubagentActivity {
    pub has_running: bool,
    pub latest_activity_ms: i64,
}

#[allow(clippy::too_many_arguments)]
pub fn background_subagent_activity_for_parent_turn(
    connection: &Connection,
    auth_user_id: &str,
    session_id: &str,
    parent_logical_history_key: &str,
    parent_client_message_id: &str,
) -> StateResult<BackgroundSubagentActivity> {
    let auth_user_id = auth_user_id.trim();
    let session_id = session_id.trim();
    let parent_logical_history_key = parent_logical_history_key.trim();
    let parent_client_message_id = parent_client_message_id.trim();
    if auth_user_id.is_empty()
        || session_id.is_empty()
        || parent_logical_history_key.is_empty()
        || parent_client_message_id.is_empty()
    {
        return Ok(BackgroundSubagentActivity::default());
    }
    let (has_running, latest_activity_ms): (i64, i64) = connection.query_row(
        "SELECT
            COALESCE(MAX(CASE WHEN status = 'running' THEN 1 ELSE 0 END), 0),
            COALESCE(MAX(MAX(COALESCE(completed_at, 0), updated_at)), 0)
         FROM subagent_sessions
         WHERE auth_user_id = ?1
           AND session_id = ?2
           AND parent_logical_history_key = ?3
           AND parent_client_message_id = ?4
           AND background_async = 1",
        params![
            auth_user_id,
            session_id,
            parent_logical_history_key,
            parent_client_message_id
        ],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(BackgroundSubagentActivity {
        has_running: has_running != 0,
        latest_activity_ms,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn has_running_background_subagent_for_parent_turn(
    connection: &Connection,
    auth_user_id: &str,
    session_id: &str,
    parent_logical_history_key: &str,
    parent_client_message_id: &str,
) -> StateResult<bool> {
    Ok(background_subagent_activity_for_parent_turn(
        connection,
        auth_user_id,
        session_id,
        parent_logical_history_key,
        parent_client_message_id,
    )?
    .has_running)
}

/// Returns `true` when any `background_async` subagent in the given lane is still running
/// (across either the current turn or an earlier turn whose child outlived its parent turn).
pub fn has_running_background_subagent_for_lane(
    connection: &Connection,
    auth_user_id: &str,
    session_id: &str,
    parent_logical_history_key: &str,
) -> StateResult<bool> {
    let auth_user_id = auth_user_id.trim();
    let session_id = session_id.trim();
    let parent_logical_history_key = parent_logical_history_key.trim();
    if auth_user_id.is_empty() || session_id.is_empty() || parent_logical_history_key.is_empty() {
        return Ok(false);
    }
    let count: i64 = connection.query_row(
        "SELECT COUNT(1)
         FROM subagent_sessions
         WHERE auth_user_id = ?1
           AND session_id = ?2
           AND parent_logical_history_key = ?3
           AND background_async = 1
           AND status = 'running'",
        params![auth_user_id, session_id, parent_logical_history_key],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

#[allow(clippy::too_many_arguments)]
pub fn finalize_running_subagent_sessions_for_parent_turn(
    connection: &Connection,
    auth_user_id: &str,
    session_id: &str,
    parent_logical_history_key: &str,
    parent_client_message_id: &str,
    terminal_status: &str,
    reason: &str,
    now: i64,
    include_background_async: bool,
) -> StateResult<Vec<SubagentSessionRecord>> {
    let auth_user_id = auth_user_id.trim();
    let session_id = session_id.trim();
    let parent_logical_history_key = parent_logical_history_key.trim();
    let parent_client_message_id = parent_client_message_id.trim();
    if auth_user_id.is_empty()
        || session_id.is_empty()
        || parent_logical_history_key.is_empty()
        || parent_client_message_id.is_empty()
    {
        return Ok(Vec::new());
    }
    let status = match terminal_status.trim() {
        "cancelled" | "canceled" => "cancelled",
        "completed" => "completed",
        _ => "failed",
    };
    let reason = if reason.trim().is_empty() {
        if status == "cancelled" {
            "Subagent cancelled."
        } else {
            "Subagent interrupted before completion."
        }
    } else {
        reason.trim()
    };
    let now = now.max(1);
    let transaction = write_transaction(connection)?;
    let running_rows = {
        let mut statement = transaction.prepare(
            "SELECT child_session_id, child_history_key, started_at
             FROM subagent_sessions
             WHERE auth_user_id = ?1
               AND session_id = ?2
               AND parent_logical_history_key = ?3
               AND parent_client_message_id = ?4
               AND status = 'running'
               AND (?5 = 1 OR background_async = 0)",
        )?;
        statement
            .query_map(
                params![
                    auth_user_id,
                    session_id,
                    parent_logical_history_key,
                    parent_client_message_id,
                    i64::from(include_background_async)
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )?
            .collect::<Result<Vec<_>, _>>()?
    };
    let mut finalized = Vec::with_capacity(running_rows.len());
    for (child_session_id, child_history_key, started_at) in running_rows {
        let completed_at = now.max(started_at);
        let elapsed_ms = completed_at.saturating_sub(started_at);
        let changed = transaction.execute(
            "UPDATE subagent_sessions
             SET status = ?1,
                 completed_at = COALESCE(completed_at, ?2),
                 elapsed_ms = COALESCE(elapsed_ms, ?3),
                 summary = COALESCE(summary, ?4),
                 output = COALESCE(output, ?4),
                 revision = revision + 1,
                 updated_at = ?2
             WHERE auth_user_id = ?5 AND session_id = ?6 AND child_session_id = ?7
               AND status = 'running'",
            params![
                status,
                completed_at,
                elapsed_ms,
                reason,
                auth_user_id,
                session_id,
                child_session_id
            ],
        )?;
        if changed > 0 {
            if status != "completed" {
                let _ = transaction.execute(
                    "INSERT OR IGNORE INTO history_entries
                       (namespace, session_id, role, text, ts, kind)
                     VALUES (?1, ?2, 'status', ?3, ?4, 'error')",
                    params![
                        WEB_SUBAGENT_NAMESPACE,
                        child_history_key,
                        reason,
                        completed_at
                    ],
                )?;
            }
            if let Some(record) =
                get_subagent_session(&transaction, auth_user_id, session_id, &child_session_id)?
            {
                finalized.push(record);
            }
        }
    }
    transaction.commit()?;
    Ok(finalized)
}

fn delete_child_rows_in_tx(
    transaction: &rusqlite::Transaction<'_>,
    auth_user_id: &str,
    session_id: &str,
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
            "DELETE FROM subagent_sessions
             WHERE auth_user_id = ?1 AND session_id = ?2 AND child_session_id = ?3",
            params![auth_user_id, session_id, child_session_id],
        )?;
        deleted_history_keys.push(child_history_key.clone());
    }
    Ok(deleted_history_keys)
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
        reasoning_effort: row.get(15)?,
        read_only: row.get::<_, i64>(16)? != 0,
        transcript_mode: row.get(17)?,
        status: row.get(18)?,
        summary: row.get(19)?,
        output: row.get(20)?,
        started_at: row.get(21)?,
        completed_at: row.get(22)?,
        elapsed_ms: row.get(23)?,
        upstream_session_id: row.get(24)?,
        parent_upstream_session_id: row.get(25)?,
        transcript_path: row.get(26)?,
        background_async: row.get::<_, i64>(27)? != 0,
        ingested_step_count: row.get(28)?,
        revision: row.get(29)?,
        updated_at: row.get(30)?,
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
                reasoning_effort: Some("high"),
                read_only: true,
                transcript_mode: SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT,
                status: "running",
                summary: None,
                output: None,
                started_at: 1_000,
                completed_at: None,
                elapsed_ms: None,
                upstream_session_id: Some("upstream-1"),
                parent_upstream_session_id: Some("parent-up-1"),
                transcript_path: Some("/tmp/transcript.jsonl"),
                background_async: false,
                ingested_step_count: 0,
                revision: 2,
                updated_at: 1_000,
            },
        )
        .expect("initial upsert");
        assert_eq!(
            initial.transcript_mode,
            SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT
        );
        assert!(initial.read_only);
        assert_eq!(initial.upstream_session_id.as_deref(), Some("upstream-1"));
        assert_eq!(
            initial.transcript_path.as_deref(),
            Some("/tmp/transcript.jsonl")
        );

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
                reasoning_effort: None,
                read_only: false,
                transcript_mode: SUBAGENT_TRANSCRIPT_FULL_STREAM,
                status: "failed",
                summary: Some("stale"),
                output: None,
                started_at: 1_000,
                completed_at: Some(1_100),
                elapsed_ms: Some(100),
                upstream_session_id: None,
                parent_upstream_session_id: None,
                transcript_path: None,
                background_async: false,
                ingested_step_count: 0,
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
                reasoning_effort: None,
                read_only: false,
                transcript_mode: SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                status: "running",
                summary: Some("Inspecting files"),
                output: None,
                started_at: 1_050,
                completed_at: None,
                elapsed_ms: None,
                upstream_session_id: None,
                parent_upstream_session_id: None,
                transcript_path: None,
                background_async: false,
                ingested_step_count: 5,
                revision: 3,
                updated_at: 1_200,
            },
        )
        .expect("upgraded upsert");
        assert_eq!(upgraded.transcript_mode, SUBAGENT_TRANSCRIPT_ACP_BRIDGED);
        assert_eq!(upgraded.prompt, "Audit changes");
        assert!(upgraded.read_only);
        assert_eq!(upgraded.started_at, 1_000);
        assert_eq!(upgraded.ingested_step_count, 5);
        assert_eq!(upgraded.upstream_session_id.as_deref(), Some("upstream-1"));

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
                reasoning_effort: None,
                read_only: false,
                transcript_mode: SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT,
                status: "completed",
                summary: Some("Looks good"),
                output: Some("All checks passed"),
                started_at: 1_000,
                completed_at: Some(2_000),
                elapsed_ms: Some(1_000),
                upstream_session_id: None,
                parent_upstream_session_id: None,
                transcript_path: None,
                background_async: false,
                ingested_step_count: 2,
                revision: 4,
                updated_at: 2_000,
            },
        )
        .expect("completed upsert");
        assert_eq!(completed.transcript_mode, SUBAGENT_TRANSCRIPT_ACP_BRIDGED);
        assert_eq!(completed.status, "completed");
        assert_eq!(completed.output.as_deref(), Some("All checks passed"));
        assert_eq!(completed.ingested_step_count, 5);

        // Equal-revision running update never regresses terminal status or blanks role/title.
        let equal_rev_running = upsert_subagent_session(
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
                role: "",
                title: "",
                prompt: "",
                runtime_id: None,
                model_id: None,
                reasoning_effort: None,
                read_only: false,
                transcript_mode: SUBAGENT_TRANSCRIPT_UPSTREAM_SNAPSHOT,
                status: "running",
                summary: None,
                output: None,
                started_at: 1_000,
                completed_at: None,
                elapsed_ms: None,
                upstream_session_id: None,
                parent_upstream_session_id: None,
                transcript_path: None,
                background_async: false,
                ingested_step_count: 0,
                revision: 4,
                updated_at: 2_100,
            },
        )
        .expect("equal revision upsert");
        assert_eq!(equal_rev_running.status, "completed");
        assert_eq!(equal_rev_running.role, "reviewer");
        assert_eq!(equal_rev_running.title, "Review PR");

        // Different parent conversation within the same user/project scope cannot hijack child_id.
        let other_parent_key = logical_history_key("user-1", "proj-1", "acopilot");
        let wrong_parent = upsert_subagent_session(
            &conn,
            &UpsertSubagentSession {
                child_session_id: &child_id,
                subagent_id: "sub-1",
                auth_user_id: "user-1",
                session_id: "proj-1",
                parent_namespace: "web-acopilot",
                parent_chat_session_id: "acopilot",
                parent_logical_history_key: &other_parent_key,
                parent_lane_generation: 1,
                parent_client_message_id: "cm-1",
                child_history_key: &child_key,
                role: "reviewer",
                title: "Hijack",
                prompt: "",
                runtime_id: None,
                model_id: None,
                reasoning_effort: None,
                read_only: false,
                transcript_mode: SUBAGENT_TRANSCRIPT_FULL_STREAM,
                status: "failed",
                summary: None,
                output: None,
                started_at: 1_000,
                completed_at: None,
                elapsed_ms: None,
                upstream_session_id: None,
                parent_upstream_session_id: None,
                transcript_path: None,
                background_async: false,
                ingested_step_count: 0,
                revision: 99,
                updated_at: 3_000,
            },
        );
        assert!(wrong_parent.is_err());

        // Different user/project scopes are fully isolated (neither cross-tenant DoS nor data leak).
        let user2_parent_key = logical_history_key("user-2", "proj-1", "main");
        let user2_child_key = logical_history_key("user-2", "proj-1", &child_id);
        let user2_row = upsert_subagent_session(
            &conn,
            &UpsertSubagentSession {
                child_session_id: &child_id,
                subagent_id: "sub-1",
                auth_user_id: "user-2",
                session_id: "proj-1",
                parent_namespace: "web-acopilot",
                parent_chat_session_id: "main",
                parent_logical_history_key: &user2_parent_key,
                parent_lane_generation: 1,
                parent_client_message_id: "cm-1",
                child_history_key: &user2_child_key,
                role: "research",
                title: "User 2 task",
                prompt: "Isolated prompt",
                runtime_id: None,
                model_id: None,
                reasoning_effort: None,
                read_only: false,
                transcript_mode: SUBAGENT_TRANSCRIPT_FULL_STREAM,
                status: "running",
                summary: None,
                output: None,
                started_at: 1_500,
                completed_at: None,
                elapsed_ms: None,
                upstream_session_id: None,
                parent_upstream_session_id: None,
                transcript_path: None,
                background_async: false,
                ingested_step_count: 0,
                revision: 1,
                updated_at: 1_500,
            },
        )
        .expect("user-2 isolated row succeeds without cross-tenant collision");
        assert_eq!(user2_row.auth_user_id, "user-2");
        assert_eq!(user2_row.title, "User 2 task");

        let user1_reloaded = get_subagent_session(&conn, "user-1", "proj-1", &child_id)
            .expect("query user-1")
            .expect("user-1 row intact");
        assert_eq!(user1_reloaded.title, "Review PR");
        assert_eq!(user1_reloaded.status, "completed");

        assert!(
            get_subagent_session(&conn, "user-1", "proj-2", &child_id)
                .expect("query")
                .is_none()
        );
    }

    #[test]
    fn fail_interrupted_and_finalize_parent_turn_reconcile_running_sessions() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = StateDb::open(dir.path().join("state.db")).expect("state db");
        let conn = db.connect().expect("conn");

        let parent_key = logical_history_key("user-1", "proj-1", "acopilot");
        let child_a = subagent_chat_session_id("cm-a", "sub-a");
        let child_b = subagent_chat_session_id("cm-b", "sub-b");
        let child_a_key = logical_history_key("user-1", "proj-1", &child_a);
        let child_b_key = logical_history_key("user-1", "proj-1", &child_b);

        for (child_id, sub_id, cmid, child_key, background_async) in [
            (&child_a, "sub-a", "cm-a", &child_a_key, true),
            (&child_b, "sub-b", "cm-b", &child_b_key, false),
        ] {
            upsert_subagent_session(
                &conn,
                &UpsertSubagentSession {
                    child_session_id: child_id,
                    subagent_id: sub_id,
                    auth_user_id: "user-1",
                    session_id: "proj-1",
                    parent_namespace: "web-acopilot",
                    parent_chat_session_id: "acopilot",
                    parent_logical_history_key: &parent_key,
                    parent_lane_generation: 1,
                    parent_client_message_id: cmid,
                    child_history_key: child_key,
                    role: "research",
                    title: "Running task",
                    prompt: "Inspect repo",
                    runtime_id: Some("acp"),
                    model_id: None,
                    reasoning_effort: None,
                    read_only: true,
                    transcript_mode: SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                    status: "running",
                    summary: None,
                    output: None,
                    started_at: 1_000,
                    completed_at: None,
                    elapsed_ms: None,
                    upstream_session_id: None,
                    parent_upstream_session_id: None,
                    transcript_path: None,
                    background_async,
                    ingested_step_count: 0,
                    revision: 1,
                    updated_at: 1_000,
                },
            )
            .expect("insert running");
        }

        // Clean parent turn completion skips background_async sessions when include_background_async = false.
        let skipped = finalize_running_subagent_sessions_for_parent_turn(
            &conn,
            "user-1",
            "proj-1",
            &parent_key,
            "cm-a",
            "failed",
            "Parent turn ended.",
            2_000,
            false,
        )
        .expect("skip async on clean parent completion");
        assert!(skipped.is_empty());

        // Explicit cancellation finalizes background_async sessions when include_background_async = true.
        let finalized = finalize_running_subagent_sessions_for_parent_turn(
            &conn,
            "user-1",
            "proj-1",
            &parent_key,
            "cm-a",
            "cancelled",
            "Parent turn cancelled.",
            2_500,
            true,
        )
        .expect("finalize parent turn");
        assert_eq!(finalized.len(), 1);
        assert_eq!(finalized[0].child_session_id, child_a);
        assert_eq!(finalized[0].status, "cancelled");
        assert_eq!(finalized[0].elapsed_ms, Some(1_500));

        // Server restart recovery marks remaining running session cm-b as failed.
        let recovered = fail_interrupted_subagent_sessions(&conn, 4_000).expect("recover");
        assert_eq!(recovered, 1);
        let child_b_row = get_subagent_session(&conn, "user-1", "proj-1", &child_b)
            .expect("query b")
            .expect("row b");
        assert_eq!(child_b_row.status, "failed");
        assert_eq!(child_b_row.completed_at, Some(4_000));
        assert_eq!(child_b_row.elapsed_ms, Some(3_000));

        let history = HistoryStore::new(
            WEB_SUBAGENT_NAMESPACE,
            DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
            DEFAULT_HISTORY_MAX_TEXT_LENGTH,
        );
        let b_entries = history.get(&conn, &child_b_key).expect("child b history");
        assert_eq!(b_entries.len(), 1);
        assert_eq!(b_entries[0].kind.as_deref(), Some("error"));

        // Project-level list & delete work cleanly.
        let all_for_project =
            list_subagent_sessions_for_parent(&conn, "user-1", "proj-1", None, 20).expect("list");
        assert_eq!(all_for_project.len(), 2);
        let deleted = delete_subagent_sessions_for_project(&conn, "user-1", "proj-1")
            .expect("delete project");
        assert_eq!(deleted.len(), 2);
        assert!(
            list_subagent_sessions_for_parent(&conn, "user-1", "proj-1", None, 20)
                .expect("list empty")
                .is_empty()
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
                reasoning_effort: None,
                read_only: true,
                transcript_mode: SUBAGENT_TRANSCRIPT_FULL_STREAM,
                status: "completed",
                summary: Some("Done"),
                output: Some("Summary"),
                started_at: 1_000,
                completed_at: Some(1_500),
                elapsed_ms: Some(500),
                upstream_session_id: None,
                parent_upstream_session_id: None,
                transcript_path: None,
                background_async: false,
                ingested_step_count: 0,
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

    #[test]
    fn update_synced_never_resurrects_deleted_rows_or_overwrites_cancelled() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = StateDb::open(dir.path().join("state.db")).expect("state db");
        let conn = db.connect().expect("conn");

        let child_id = subagent_chat_session_id("cm-sync", "sub-sync");
        let parent_key = logical_history_key("user-1", "proj-1", "acopilot");
        let child_key = logical_history_key("user-1", "proj-1", &child_id);

        // Deleted / non-existent row must NEVER be resurrected by update_synced_subagent_session.
        let missing = update_synced_subagent_session(
            &conn,
            &UpdateSyncedSubagentSession {
                auth_user_id: "user-1",
                session_id: "proj-1",
                child_session_id: &child_id,
                model_id: Some("gemini-4"),
                reasoning_effort: None,
                transcript_mode: SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                status: "completed",
                summary: Some("Should not resurrect"),
                output: Some("Should not resurrect"),
                started_at: 1_000,
                completed_at: Some(2_000),
                elapsed_ms: Some(1_000),
                upstream_session_id: Some("conv-ghost"),
                parent_upstream_session_id: None,
                transcript_path: None,
                ingested_step_count: 3,
                updated_at: 2_000,
                clear_restart_error_summary: false,
            },
        )
        .expect("update missing");
        assert!(missing.is_none());
        assert!(
            get_subagent_session(&conn, "user-1", "proj-1", &child_id)
                .expect("get")
                .is_none()
        );

        // Insert running row then cancel it; update_synced_subagent_session must NOT overwrite cancelled.
        upsert_subagent_session(
            &conn,
            &UpsertSubagentSession {
                child_session_id: &child_id,
                subagent_id: "sub-sync",
                auth_user_id: "user-1",
                session_id: "proj-1",
                parent_namespace: "web-acopilot",
                parent_chat_session_id: "acopilot",
                parent_logical_history_key: &parent_key,
                parent_lane_generation: 1,
                parent_client_message_id: "cm-sync",
                child_history_key: &child_key,
                role: "research",
                title: "Audit",
                prompt: "Audit repo",
                runtime_id: Some("agy:work"),
                model_id: None,
                reasoning_effort: None,
                read_only: true,
                transcript_mode: SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                status: "cancelled",
                summary: Some("Cancelled by user"),
                output: None,
                started_at: 1_000,
                completed_at: Some(1_500),
                elapsed_ms: Some(500),
                upstream_session_id: Some("conv-claimed"),
                parent_upstream_session_id: Some("parent-up"),
                transcript_path: None,
                background_async: true,
                ingested_step_count: 1,
                revision: 2,
                updated_at: 1_500,
            },
        )
        .expect("insert cancelled");

        let blocked = update_synced_subagent_session(
            &conn,
            &UpdateSyncedSubagentSession {
                auth_user_id: "user-1",
                session_id: "proj-1",
                child_session_id: &child_id,
                model_id: Some("gemini-4"),
                reasoning_effort: None,
                transcript_mode: SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                status: "completed",
                summary: Some("Late complete"),
                output: Some("Late complete"),
                started_at: 1_000,
                completed_at: Some(3_000),
                elapsed_ms: Some(2_000),
                upstream_session_id: Some("conv-claimed"),
                parent_upstream_session_id: None,
                transcript_path: None,
                ingested_step_count: 4,
                updated_at: 3_000,
                clear_restart_error_summary: false,
            },
        )
        .expect("blocked update");
        assert!(blocked.is_none());

        // Cross-tenant claimed upstream ID list includes conv-claimed for any other child_session_id.
        let claimed = list_all_claimed_upstream_session_ids(&conn, "other-child").expect("claimed");
        assert!(claimed.contains("conv-claimed"));
        let claimed_self = list_all_claimed_upstream_session_ids(&conn, &child_id).expect("self");
        assert!(!claimed_self.contains("conv-claimed"));
    }

    #[test]
    fn completed_background_async_subagent_is_not_overwritten_by_cancel_or_fail_and_running_check_tracks_state()
     {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = StateDb::open(dir.path().join("state.db")).expect("state db");
        let conn = db.connect().expect("conn");

        let child_id = subagent_chat_session_id("cm-bg", "sub-bg");
        let parent_key = logical_history_key("user-1", "proj-1", "acopilot");
        let child_key = logical_history_key("user-1", "proj-1", &child_id);

        assert!(
            !has_running_background_subagent_for_parent_turn(
                &conn,
                "user-1",
                "proj-1",
                &parent_key,
                "cm-bg"
            )
            .expect("empty check")
        );

        upsert_subagent_session(
            &conn,
            &UpsertSubagentSession {
                child_session_id: &child_id,
                subagent_id: "sub-bg",
                auth_user_id: "user-1",
                session_id: "proj-1",
                parent_namespace: "web-acopilot",
                parent_chat_session_id: "acopilot",
                parent_logical_history_key: &parent_key,
                parent_lane_generation: 1,
                parent_client_message_id: "cm-bg",
                child_history_key: &child_key,
                role: "research",
                title: "Clean-Room PR Reviewer",
                prompt: "Review PR",
                runtime_id: Some("agy"),
                model_id: Some("gemini-4"),
                reasoning_effort: None,
                read_only: true,
                transcript_mode: SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                status: "running",
                summary: None,
                output: None,
                started_at: 1_000,
                completed_at: None,
                elapsed_ms: None,
                upstream_session_id: Some("conv-bg"),
                parent_upstream_session_id: None,
                transcript_path: None,
                background_async: true,
                ingested_step_count: 1,
                revision: 2,
                updated_at: 1_000,
            },
        )
        .expect("insert running bg");

        assert!(
            has_running_background_subagent_for_parent_turn(
                &conn,
                "user-1",
                "proj-1",
                &parent_key,
                "cm-bg"
            )
            .expect("running check")
        );

        let completed = update_synced_subagent_session(
            &conn,
            &UpdateSyncedSubagentSession {
                auth_user_id: "user-1",
                session_id: "proj-1",
                child_session_id: &child_id,
                model_id: Some("gemini-4"),
                reasoning_effort: None,
                transcript_mode: SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                status: "completed",
                summary: Some("All checks passed"),
                output: Some("All checks passed"),
                started_at: 1_000,
                completed_at: Some(2_000),
                elapsed_ms: Some(1_000),
                upstream_session_id: Some("conv-bg"),
                parent_upstream_session_id: None,
                transcript_path: None,
                ingested_step_count: 5,
                updated_at: 2_000,
                clear_restart_error_summary: false,
            },
        )
        .expect("complete bg")
        .expect("saved completed");
        assert_eq!(completed.status, "completed");

        let activity = background_subagent_activity_for_parent_turn(
            &conn,
            "user-1",
            "proj-1",
            &parent_key,
            "cm-bg",
        )
        .expect("completed activity");
        assert!(!activity.has_running);
        assert_eq!(activity.latest_activity_ms, 2_000);

        // Even a higher-revision stale running/cancel/fail frame must not overwrite a completed background_async row.
        for bad_status in ["running", "cancelled", "failed"] {
            let (saved, applied) = upsert_subagent_session_checked(
                &conn,
                &UpsertSubagentSession {
                    child_session_id: &child_id,
                    subagent_id: "sub-bg",
                    auth_user_id: "user-1",
                    session_id: "proj-1",
                    parent_namespace: "web-acopilot",
                    parent_chat_session_id: "acopilot",
                    parent_logical_history_key: &parent_key,
                    parent_lane_generation: 1,
                    parent_client_message_id: "cm-bg",
                    child_history_key: &child_key,
                    role: "research",
                    title: "Clean-Room PR Reviewer",
                    prompt: "Review PR",
                    runtime_id: Some("agy"),
                    model_id: Some("gemini-4"),
                    reasoning_effort: None,
                    read_only: true,
                    transcript_mode: SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                    status: bad_status,
                    summary: Some("Subagent cancelled."),
                    output: Some("Subagent cancelled."),
                    started_at: 1_000,
                    completed_at: Some(3_000),
                    elapsed_ms: Some(2_000),
                    upstream_session_id: Some("conv-bg"),
                    parent_upstream_session_id: None,
                    transcript_path: None,
                    background_async: true,
                    ingested_step_count: 0,
                    revision: completed.revision + 5,
                    updated_at: 3_000,
                },
            )
            .expect("guarded upsert");
            assert!(!applied, "{bad_status} must be rejected");
            assert_eq!(saved.status, "completed");
            assert_eq!(saved.summary.as_deref(), Some("All checks passed"));
        }
    }

    #[test]
    fn timeout_settlement_guards_and_recovery_clear_transient_timeout_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = StateDb::open(dir.path().join("state.db")).expect("state db");
        let conn = db.connect().expect("conn");
        let parent_key = logical_history_key("user-1", "proj-1", "acopilot");
        let child_history = HistoryStore::new(
            WEB_SUBAGENT_NAMESPACE,
            DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
            DEFAULT_HISTORY_MAX_TEXT_LENGTH,
        );

        // 1. Pre-populated spawn metadata (matching AcpEventBridge which promotes transcript_mode
        //    to `acp_bridged` as soon as `logAbsoluteUri` is seen, with `ingested_step_count == 0`)
        //    that never materialized on disk still settles on DiscoveryGrace when the guard
        //    matches what the timed-out tick read.
        let child_prepop = "subagent-prepop";
        let child_prepop_key = logical_history_key("user-1", "proj-1", child_prepop);
        upsert_subagent_session_checked(
            &conn,
            &UpsertSubagentSession {
                child_session_id: child_prepop,
                subagent_id: "call-prepop",
                auth_user_id: "user-1",
                session_id: "proj-1",
                parent_namespace: "web-acopilot",
                parent_chat_session_id: "acopilot",
                parent_logical_history_key: &parent_key,
                parent_lane_generation: 1,
                parent_client_message_id: "cm-prepop",
                child_history_key: &child_prepop_key,
                role: "research",
                title: "Prepopulated Missing Transcript",
                prompt: "Inspect repo",
                runtime_id: Some("agy"),
                model_id: None,
                reasoning_effort: None,
                read_only: true,
                transcript_mode: SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                status: "running",
                summary: None,
                output: None,
                started_at: 1_000,
                completed_at: None,
                elapsed_ms: None,
                upstream_session_id: Some("conv-missing"),
                parent_upstream_session_id: None,
                transcript_path: Some("/nonexistent/transcript.jsonl"),
                background_async: true,
                ingested_step_count: 0,
                revision: 1,
                updated_at: 1_500,
            },
        )
        .expect("insert prepop");

        // Mismatched guard (e.g. concurrent ToolCallUpdate supplied new metadata after tick read)
        // must abort DiscoveryGrace settlement.
        let stale_guard = SubagentTimeoutDiscoveryGuard {
            expected_upstream_session_id: None,
            expected_transcript_path: None,
        };
        assert!(
            fail_running_subagent_session_on_timeout(
                &conn,
                "user-1",
                "proj-1",
                child_prepop,
                Some(&stale_guard),
                SUBAGENT_SYNC_TIMEOUT_DISCOVERY_REASON,
                100_000,
            )
            .expect("mismatched guard")
            .is_none()
        );

        // Matching guard settles running -> failed despite pre-populated metadata.
        let matching_guard = SubagentTimeoutDiscoveryGuard {
            expected_upstream_session_id: Some("conv-missing".to_string()),
            expected_transcript_path: Some("/nonexistent/transcript.jsonl".to_string()),
        };
        let failed_discovery = fail_running_subagent_session_on_timeout(
            &conn,
            "user-1",
            "proj-1",
            child_prepop,
            Some(&matching_guard),
            SUBAGENT_SYNC_TIMEOUT_DISCOVERY_REASON,
            100_000,
        )
        .expect("matching guard")
        .expect("settled on matching guard");
        assert_eq!(failed_discovery.status, "failed");
        assert_eq!(
            failed_discovery.summary.as_deref(),
            Some(SUBAGENT_SYNC_TIMEOUT_DISCOVERY_REASON)
        );
        child_history
            .add(
                &conn,
                &child_prepop_key,
                HistoryEntry {
                    role: "status".to_string(),
                    text: SUBAGENT_SYNC_TIMEOUT_DISCOVERY_REASON.to_string(),
                    ts: 100_000,
                    kind: Some("error".to_string()),
                },
            )
            .expect("insert discovery timeout error history");

        // Recovering a discovery-timeout failed row to completed with clear_restart_error_summary
        // clears the stale timeout summary/output and deletes the error history entry.
        let recovered_discovery = update_synced_subagent_session(
            &conn,
            &UpdateSyncedSubagentSession {
                auth_user_id: "user-1",
                session_id: "proj-1",
                child_session_id: child_prepop,
                model_id: Some("gemini-4"),
                reasoning_effort: None,
                transcript_mode: SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                status: "completed",
                summary: None,
                output: None,
                started_at: 1_000,
                completed_at: Some(120_000),
                elapsed_ms: Some(119_000),
                upstream_session_id: Some("conv-missing"),
                parent_upstream_session_id: None,
                transcript_path: Some("/real/transcript.jsonl"),
                ingested_step_count: 2,
                updated_at: 120_000,
                clear_restart_error_summary: true,
            },
        )
        .expect("recover discovery timeout")
        .expect("saved recovered discovery");
        assert_eq!(recovered_discovery.status, "completed");
        assert_eq!(recovered_discovery.summary, None);
        assert_eq!(recovered_discovery.output, None);
        assert!(
            child_history
                .get(&conn, &child_prepop_key)
                .expect("history after discovery recovery")
                .is_empty()
        );

        // 2. A progressed (acp_bridged / ingested_step_count > 0) running row aborts
        //    DiscoveryGrace even with matching metadata, but settles on WatchLifetime (guard=None),
        //    and later recovery clears SUBAGENT_SYNC_TIMEOUT_WATCH_REASON as well.
        let child_watch = "subagent-watch-timeout";
        let child_watch_key = logical_history_key("user-1", "proj-1", child_watch);
        upsert_subagent_session_checked(
            &conn,
            &UpsertSubagentSession {
                child_session_id: child_watch,
                subagent_id: "call-watch",
                auth_user_id: "user-1",
                session_id: "proj-1",
                parent_namespace: "web-acopilot",
                parent_chat_session_id: "acopilot",
                parent_logical_history_key: &parent_key,
                parent_lane_generation: 1,
                parent_client_message_id: "cm-watch",
                child_history_key: &child_watch_key,
                role: "research",
                title: "Progressed Child",
                prompt: "Inspect repo",
                runtime_id: Some("agy"),
                model_id: Some("gemini-4"),
                reasoning_effort: None,
                read_only: true,
                transcript_mode: SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                status: "running",
                summary: None,
                output: None,
                started_at: 2_000,
                completed_at: None,
                elapsed_ms: None,
                upstream_session_id: Some("conv-watch"),
                parent_upstream_session_id: None,
                transcript_path: Some("/real/watch.jsonl"),
                background_async: true,
                ingested_step_count: 3,
                revision: 2,
                updated_at: 2_500,
            },
        )
        .expect("insert watch row");

        let watch_matching_guard = SubagentTimeoutDiscoveryGuard {
            expected_upstream_session_id: Some("conv-watch".to_string()),
            expected_transcript_path: Some("/real/watch.jsonl".to_string()),
        };
        assert!(
            fail_running_subagent_session_on_timeout(
                &conn,
                "user-1",
                "proj-1",
                child_watch,
                Some(&watch_matching_guard),
                SUBAGENT_SYNC_TIMEOUT_DISCOVERY_REASON,
                100_000,
            )
            .expect("progressed guard")
            .is_none()
        );

        let failed_watch = fail_running_subagent_session_on_timeout(
            &conn,
            "user-1",
            "proj-1",
            child_watch,
            None,
            SUBAGENT_SYNC_TIMEOUT_WATCH_REASON,
            3_700_000,
        )
        .expect("watch lifetime")
        .expect("settled on watch lifetime");
        assert_eq!(failed_watch.status, "failed");
        assert_eq!(
            failed_watch.summary.as_deref(),
            Some(SUBAGENT_SYNC_TIMEOUT_WATCH_REASON)
        );
        child_history
            .add(
                &conn,
                &child_watch_key,
                HistoryEntry {
                    role: "status".to_string(),
                    text: SUBAGENT_SYNC_TIMEOUT_WATCH_REASON.to_string(),
                    ts: 3_700_000,
                    kind: Some("error".to_string()),
                },
            )
            .expect("insert watch timeout error history");

        let recovered_watch = update_synced_subagent_session(
            &conn,
            &UpdateSyncedSubagentSession {
                auth_user_id: "user-1",
                session_id: "proj-1",
                child_session_id: child_watch,
                model_id: Some("gemini-4"),
                reasoning_effort: None,
                transcript_mode: SUBAGENT_TRANSCRIPT_ACP_BRIDGED,
                status: "completed",
                summary: None,
                output: None,
                started_at: 2_000,
                completed_at: Some(3_800_000),
                elapsed_ms: Some(3_798_000),
                upstream_session_id: Some("conv-watch"),
                parent_upstream_session_id: None,
                transcript_path: Some("/real/watch.jsonl"),
                ingested_step_count: 5,
                updated_at: 3_800_000,
                clear_restart_error_summary: true,
            },
        )
        .expect("recover watch timeout")
        .expect("saved recovered watch");
        assert_eq!(recovered_watch.status, "completed");
        assert_eq!(recovered_watch.summary, None);
        assert_eq!(recovered_watch.output, None);
        assert!(
            child_history
                .get(&conn, &child_watch_key)
                .expect("history after watch recovery")
                .is_empty()
        );
    }
}
