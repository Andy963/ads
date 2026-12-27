use std::collections::HashSet;

use ads_contract::ws::HistoryEntry;
use rusqlite::{Connection, OptionalExtension, params};

use crate::{StateResult, write_transaction};

pub const DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION: usize = 200;
pub const DEFAULT_HISTORY_MAX_TEXT_LENGTH: usize = 64 * 1024;

const PROMPT_STATUS_LOOKUP_SQL: &str = "SELECT id
                 FROM history_entries
                 WHERE namespace = ?1
                   AND session_id = ?2
                   AND kind LIKE 'client_message_id:%'
                   AND substr(
                         kind,
                         length('client_message_id:') + 1,
                         instr(kind || ';', ';') - length('client_message_id:') - 1
                       ) = ?3
                   AND role = 'user'
                 ORDER BY id DESC
                 LIMIT 1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedHistoryEntry {
    pub id: i64,
    pub entry: HistoryEntry,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryWindow {
    pub entries: Vec<IndexedHistoryEntry>,
    pub has_more: bool,
    pub oldest_id: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryAddOutcome {
    Inserted,
    Duplicate,
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptHistoryStatus {
    Running,
    Completed,
    Failed,
}

impl PromptHistoryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct HistoryStore {
    namespace: String,
    max_entries_per_session: usize,
    max_text_length: usize,
}

impl HistoryStore {
    pub fn new(
        namespace: impl Into<String>,
        max_entries_per_session: usize,
        max_text_length: usize,
    ) -> Self {
        Self {
            namespace: namespace.into(),
            max_entries_per_session: max_entries_per_session.max(1),
            max_text_length: max_text_length.max(1),
        }
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn get(&self, connection: &Connection, session_id: &str) -> StateResult<Vec<HistoryEntry>> {
        let Some(active_key) = self.resolve_active_key(connection, session_id)? else {
            return Ok(Vec::new());
        };
        self.get_by_key(connection, &active_key)
    }

    pub fn get_indexed(
        &self,
        connection: &Connection,
        session_id: &str,
    ) -> StateResult<Vec<IndexedHistoryEntry>> {
        let Some(active_key) = self.resolve_active_key(connection, session_id)? else {
            return Ok(Vec::new());
        };
        self.get_indexed_by_key(connection, &active_key)
    }

    pub fn latest_entry_id(
        &self,
        connection: &Connection,
        session_id: &str,
    ) -> StateResult<Option<i64>> {
        let Some(active_key) = self.resolve_active_key(connection, session_id)? else {
            return Ok(None);
        };
        connection
            .query_row(
                "SELECT MAX(id)
                 FROM history_entries
                 WHERE namespace = ?1 AND session_id = ?2",
                params![&self.namespace, &active_key],
                |row| row.get::<_, Option<i64>>(0),
            )
            .map_err(Into::into)
    }

    pub fn has_entries(&self, connection: &Connection, session_id: &str) -> StateResult<bool> {
        Ok(self.resolve_active_key(connection, session_id)?.is_some())
    }

    /// Reads only `(role, kind)` metadata without loading `text` blobs so warm
    /// WebSocket resumes can reconcile completed client message IDs cheaply.
    pub fn list_completed_client_message_ids(
        &self,
        connection: &Connection,
        session_id: &str,
    ) -> StateResult<Vec<String>> {
        let Some(active_key) = self.resolve_active_key(connection, session_id)? else {
            return Ok(Vec::new());
        };
        let mut statement = connection.prepare(
            "SELECT role, kind
             FROM history_entries
             WHERE namespace = ?1 AND session_id = ?2
             ORDER BY id ASC",
        )?;
        let rows = statement.query_map(params![&self.namespace, &active_key], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?;
        let mut completed = Vec::new();
        let mut seen = HashSet::new();
        let mut current = String::new();
        for row in rows {
            let (role, kind) = row?;
            if role == "user" {
                current = history_client_message_id(kind.as_deref());
                continue;
            }
            if current.is_empty() {
                continue;
            }
            if (role == "ai" && !is_intermediate_assistant_history_kind(kind.as_deref()))
                || (role == "status" && kind.as_deref() == Some("error"))
            {
                if seen.insert(current.clone()) {
                    completed.push(current.clone());
                }
                current.clear();
            }
        }
        Ok(completed)
    }

    /// Resolves the turn status for `client_message_id` using indexed metadata
    /// queries without loading `history_entries.text` blobs.
    pub fn prompt_status(
        &self,
        connection: &Connection,
        session_id: &str,
        client_message_id: &str,
    ) -> StateResult<Option<PromptHistoryStatus>> {
        let client_message_id = client_message_id.trim();
        if client_message_id.is_empty() {
            return Ok(None);
        }
        let Some(active_key) = self.resolve_active_key(connection, session_id)? else {
            return Ok(None);
        };
        let prompt_id: Option<i64> = connection
            .query_row(
                PROMPT_STATUS_LOOKUP_SQL,
                params![&self.namespace, &active_key, client_message_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(prompt_id) = prompt_id else {
            return Ok(None);
        };

        let mut statement = connection.prepare(
            "SELECT role, kind
             FROM history_entries
             WHERE namespace = ?1 AND session_id = ?2 AND id > ?3
             ORDER BY id ASC",
        )?;
        let rows = statement
            .query_map(params![&self.namespace, &active_key, prompt_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?;
        let mut last_terminal = None;
        for row in rows {
            let (role, kind) = row?;
            if role == "user" {
                break;
            }
            if role == "ai" && !is_intermediate_assistant_history_kind(kind.as_deref()) {
                last_terminal = Some(PromptHistoryStatus::Completed);
            } else if role == "status" && kind.as_deref() == Some("error") {
                last_terminal = Some(PromptHistoryStatus::Failed);
            }
        }
        Ok(Some(last_terminal.unwrap_or(PromptHistoryStatus::Running)))
    }

    /// Reads a bounded page of entries strictly older than `before_id` (or the
    /// newest entries when `before_id` is `None`), returned in ascending `id` order.
    pub fn get_window(
        &self,
        connection: &Connection,
        session_id: &str,
        before_id: Option<i64>,
        limit: usize,
    ) -> StateResult<HistoryWindow> {
        if limit == 0 {
            return Ok(HistoryWindow::default());
        }
        if let Some(cursor) = before_id
            && cursor <= 1
        {
            return Ok(HistoryWindow::default());
        }
        let Some(active_key) = self.resolve_active_key(connection, session_id)? else {
            return Ok(HistoryWindow::default());
        };
        let fetch_limit = i64::try_from(limit).unwrap_or(i64::MAX).saturating_add(1);
        let mut rows = if let Some(cursor) = before_id {
            let mut statement = connection.prepare(
                "SELECT id, role, text, ts, kind
                 FROM history_entries
                 WHERE namespace = ?1 AND session_id = ?2 AND id < ?3
                 ORDER BY id DESC
                 LIMIT ?4",
            )?;
            let mapped = statement.query_map(
                params![&self.namespace, &active_key, cursor, fetch_limit],
                |row| {
                    Ok(IndexedHistoryEntry {
                        id: row.get(0)?,
                        entry: HistoryEntry {
                            role: row.get(1)?,
                            text: row.get(2)?,
                            ts: row.get(3)?,
                            kind: row.get(4)?,
                        },
                    })
                },
            )?;
            mapped.collect::<Result<Vec<_>, _>>()?
        } else {
            let mut statement = connection.prepare(
                "SELECT id, role, text, ts, kind
                 FROM history_entries
                 WHERE namespace = ?1 AND session_id = ?2
                 ORDER BY id DESC
                 LIMIT ?3",
            )?;
            let mapped =
                statement.query_map(params![&self.namespace, &active_key, fetch_limit], |row| {
                    Ok(IndexedHistoryEntry {
                        id: row.get(0)?,
                        entry: HistoryEntry {
                            role: row.get(1)?,
                            text: row.get(2)?,
                            ts: row.get(3)?,
                            kind: row.get(4)?,
                        },
                    })
                })?;
            mapped.collect::<Result<Vec<_>, _>>()?
        };

        let has_more = rows.len() > limit;
        if has_more {
            rows.truncate(limit);
        }
        rows.reverse();
        let oldest_id = rows.first().map(|item| item.id);
        Ok(HistoryWindow {
            entries: rows,
            has_more,
            oldest_id,
        })
    }

    pub fn latest_cd_entry_id(
        &self,
        connection: &Connection,
        session_id: &str,
    ) -> StateResult<Option<i64>> {
        let Some(active_key) = self.resolve_active_key(connection, session_id)? else {
            return Ok(None);
        };
        let mut statement = connection.prepare(
            "SELECT id, text
             FROM history_entries
             WHERE namespace = ?1
               AND session_id = ?2
               AND role = 'user'
               AND lower(ltrim(text)) LIKE '/cd%'
             ORDER BY id DESC",
        )?;
        let rows = statement.query_map(params![&self.namespace, &active_key], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, text) = row?;
            if is_cd_command_text(&text) {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    fn resolve_active_key(
        &self,
        connection: &Connection,
        session_id: &str,
    ) -> StateResult<Option<String>> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return Ok(None);
        }
        if self.has_key_entries(connection, session_id)? {
            return Ok(Some(session_id.to_string()));
        }
        for retired_key in retired_lane_history_keys(session_id) {
            if self.has_key_entries(connection, &retired_key)? {
                return Ok(Some(retired_key));
            }
        }
        Ok(None)
    }

    fn has_key_entries(&self, connection: &Connection, session_id: &str) -> StateResult<bool> {
        let exists: Option<i64> = connection
            .query_row(
                "SELECT 1 FROM history_entries WHERE namespace = ?1 AND session_id = ?2 LIMIT 1",
                params![&self.namespace, session_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(exists.is_some())
    }

    pub fn add(
        &self,
        connection: &Connection,
        session_id: &str,
        entry: HistoryEntry,
    ) -> StateResult<HistoryAddOutcome> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return Ok(HistoryAddOutcome::Invalid);
        }
        let Some(entry) = self.normalize(entry) else {
            return Ok(HistoryAddOutcome::Invalid);
        };

        let transaction = write_transaction(connection)?;
        let inserted = transaction.execute(
            "INSERT OR IGNORE INTO history_entries
               (namespace, session_id, role, text, ts, kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                &self.namespace,
                session_id,
                entry.role,
                entry.text,
                entry.ts,
                entry.kind
            ],
        )?;
        if inserted > 0 {
            self.trim_sqlite(&transaction, session_id)?;
        }
        transaction.commit()?;
        Ok(if inserted > 0 {
            HistoryAddOutcome::Inserted
        } else {
            HistoryAddOutcome::Duplicate
        })
    }

    pub fn update_prompt_execution_metadata(
        &self,
        connection: &Connection,
        session_id: &str,
        client_message_id: &str,
        metadata: &PromptExecutionMetadata,
    ) -> StateResult<bool> {
        let session_id = session_id.trim();
        let client_message_id = client_message_id.trim();
        if session_id.is_empty() || client_message_id.is_empty() {
            return Ok(false);
        }
        let exact = format!("client_message_id:{client_message_id}");
        let prefix = format!("{exact};%");
        let existing = connection
            .query_row(
                "SELECT id, kind FROM history_entries
                 WHERE namespace = ?1 AND session_id = ?2
                   AND (kind = ?3 OR kind LIKE ?4)
                 ORDER BY id ASC LIMIT 1",
                params![&self.namespace, session_id, exact, prefix],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        let Some((id, kind)) = existing else {
            return Ok(false);
        };
        let kind = kind.unwrap_or_default();
        let merged = merge_prompt_execution_metadata_into_kind(&kind, metadata);
        if merged == kind {
            return Ok(false);
        }
        let updated = connection.execute(
            "UPDATE history_entries SET kind = ?1 WHERE id = ?2",
            params![merged, id],
        )?;
        Ok(updated > 0)
    }

    /// Chronologically insert or update an assistant phase row (`assistant_phase:`
    /// for intermediate/partial phases, `assistant_item:` for terminal completion)
    /// without moving its original row position relative to interleaved tool or
    /// subagent cards.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_assistant_phase(
        &self,
        connection: &Connection,
        session_id: &str,
        client_message_id: &str,
        assistant_item_id: &str,
        text: &str,
        ts: i64,
        terminal: bool,
    ) -> StateResult<bool> {
        let session_id = session_id.trim();
        let client_message_id = client_message_id.trim();
        let assistant_item_id = assistant_item_id.trim();
        if session_id.is_empty() || client_message_id.is_empty() || assistant_item_id.is_empty() {
            return Ok(false);
        }
        let phase_kind =
            build_assistant_phase_history_kind(client_message_id, assistant_item_id, false);
        let item_kind =
            build_assistant_phase_history_kind(client_message_id, assistant_item_id, true);
        let desired_kind = if terminal {
            item_kind.clone()
        } else {
            phase_kind.clone()
        };
        let Some(entry) = self.normalize(HistoryEntry {
            role: "ai".to_string(),
            text: text.to_string(),
            ts,
            kind: Some(desired_kind),
        }) else {
            return Ok(false);
        };

        let transaction = write_transaction(connection)?;
        let existing = transaction
            .query_row(
                "SELECT id, kind FROM history_entries
                 WHERE namespace = ?1 AND session_id = ?2 AND role = 'ai'
                   AND (kind = ?3 OR kind = ?4)
                 ORDER BY id ASC LIMIT 1",
                params![&self.namespace, session_id, &phase_kind, &item_kind],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .optional()?;

        if let Some((row_id, existing_kind)) = existing {
            let final_kind = if existing_kind.as_deref() == Some(item_kind.as_str()) {
                item_kind
            } else {
                entry.kind.unwrap_or(phase_kind)
            };
            transaction.execute(
                "UPDATE history_entries SET text = ?1, kind = ?2 WHERE id = ?3",
                params![entry.text, final_kind, row_id],
            )?;
            transaction.commit()?;
            return Ok(true);
        }

        let inserted = transaction.execute(
            "INSERT OR IGNORE INTO history_entries
               (namespace, session_id, role, text, ts, kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                &self.namespace,
                session_id,
                entry.role,
                entry.text,
                entry.ts,
                entry.kind
            ],
        )?;
        if inserted > 0 {
            self.trim_sqlite(&transaction, session_id)?;
        }
        transaction.commit()?;
        Ok(inserted > 0)
    }

    /// Updates the text of an existing user history row identified by its
    /// `client_message_id` prefix (used when a placeholder fallback prompt is
    /// replaced with the real user prompt without hitting the unique index).
    pub fn update_user_text_by_client_message_id(
        &self,
        connection: &Connection,
        session_id: &str,
        client_message_id: &str,
        new_text: &str,
    ) -> StateResult<bool> {
        let session_id = session_id.trim();
        let client_message_id = client_message_id.trim();
        let stripped = ads_contract::text_sanitize::strip_inline_image_data_urls(new_text.trim());
        let trimmed_text = stripped.trim();
        if session_id.is_empty() || client_message_id.is_empty() || trimmed_text.is_empty() {
            return Ok(false);
        }
        let text = truncate_utf16(trimmed_text, self.max_text_length);
        let exact_kind = format!("client_message_id:{client_message_id}");
        let prefix_like = format!("{exact_kind};%");
        let updated = connection.execute(
            "UPDATE history_entries
             SET text = ?1
             WHERE namespace = ?2
               AND session_id = ?3
               AND role = 'user'
               AND (kind = ?4 OR kind LIKE ?5)",
            params![text, &self.namespace, session_id, exact_kind, prefix_like],
        )?;
        Ok(updated > 0)
    }

    /// Removes matching `status` rows by exact `kind` and exact `text` (for example,
    /// cleaning up a stale server-restart interruption notice once on-demand backfill
    /// recovers the completed child transcript).
    pub fn delete_status_by_kind_and_text(
        &self,
        connection: &Connection,
        session_id: &str,
        kind: &str,
        text: &str,
    ) -> StateResult<usize> {
        let session_id = session_id.trim();
        let kind = kind.trim();
        let text = text.trim();
        if session_id.is_empty() || kind.is_empty() || text.is_empty() {
            return Ok(0);
        }
        let deleted = connection.execute(
            "DELETE FROM history_entries
             WHERE namespace = ?1 AND session_id = ?2 AND role = 'status' AND kind = ?3 AND text = ?4",
            params![&self.namespace, session_id, kind, text],
        )?;
        Ok(deleted)
    }

    /// Chronologically insert or update a `status` row keyed by exact `kind`
    /// (such as `subagent:<childSessionId>`) without changing its row `id`
    /// ordering relative to surrounding assistant phases and tool entries.
    pub fn upsert_status_by_kind(
        &self,
        connection: &Connection,
        session_id: &str,
        kind: &str,
        text: &str,
        ts: i64,
    ) -> StateResult<bool> {
        let session_id = session_id.trim();
        let kind = kind.trim();
        if session_id.is_empty() || kind.is_empty() {
            return Ok(false);
        }
        let Some(entry) = self.normalize(HistoryEntry {
            role: "status".to_string(),
            text: text.to_string(),
            ts,
            kind: Some(kind.to_string()),
        }) else {
            return Ok(false);
        };

        let transaction = write_transaction(connection)?;
        let existing_id: Option<i64> = transaction
            .query_row(
                "SELECT id FROM history_entries
                 WHERE namespace = ?1 AND session_id = ?2 AND role = 'status' AND kind = ?3
                 ORDER BY id ASC LIMIT 1",
                params![&self.namespace, session_id, kind],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(row_id) = existing_id {
            transaction.execute(
                "UPDATE history_entries SET text = ?1, ts = ?2 WHERE id = ?3",
                params![entry.text, entry.ts, row_id],
            )?;
            transaction.commit()?;
            return Ok(true);
        }

        let inserted = transaction.execute(
            "INSERT INTO history_entries
               (namespace, session_id, role, text, ts, kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                &self.namespace,
                session_id,
                entry.role,
                entry.text,
                entry.ts,
                entry.kind
            ],
        )?;
        if inserted > 0 {
            self.trim_sqlite(&transaction, session_id)?;
        }
        transaction.commit()?;
        Ok(inserted > 0)
    }

    pub fn replace_entries(
        &self,
        connection: &Connection,
        session_id: &str,
        entries: &[HistoryEntry],
    ) -> StateResult<bool> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return Ok(false);
        }
        let normalized = entries
            .iter()
            .filter_map(|entry| self.normalize(entry.clone()))
            .collect::<Vec<_>>();

        let transaction = write_transaction(connection)?;
        transaction.execute(
            "DELETE FROM history_entries WHERE namespace = ?1 AND session_id = ?2",
            params![&self.namespace, session_id],
        )?;
        for entry in normalized {
            transaction.execute(
                "INSERT INTO history_entries
                   (namespace, session_id, role, text, ts, kind)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    &self.namespace,
                    session_id,
                    entry.role,
                    entry.text,
                    entry.ts,
                    entry.kind
                ],
            )?;
        }
        self.trim_sqlite(&transaction, session_id)?;
        transaction.commit()?;
        Ok(true)
    }

    pub fn clear(&self, connection: &Connection, session_id: &str) -> StateResult<usize> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return Ok(0);
        }
        let transaction = write_transaction(connection)?;
        let deleted = transaction.execute(
            "DELETE FROM history_entries WHERE namespace = ?1 AND session_id = ?2",
            params![&self.namespace, session_id],
        )?;
        transaction.execute(
            "DELETE FROM history_session_links WHERE namespace = ?1 AND session_id = ?2",
            params![&self.namespace, session_id],
        )?;
        transaction.commit()?;
        Ok(deleted)
    }

    pub fn clear_logical_lane(
        &self,
        connection: &Connection,
        logical_lane_key: &str,
    ) -> StateResult<usize> {
        let logical_lane_key = logical_lane_key.trim();
        if logical_lane_key.is_empty() {
            return Ok(0);
        }
        let mut statement = connection.prepare(
            "SELECT session_id FROM history_entries WHERE namespace = ?1
             UNION
             SELECT session_id FROM history_session_links WHERE namespace = ?1",
        )?;
        let rows = statement.query_map(params![&self.namespace], |row| row.get::<_, String>(0))?;
        let mut keys = rows
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|key| history_key_belongs_to_logical_lane(key, logical_lane_key))
            .collect::<Vec<_>>();
        keys.sort();
        keys.dedup();
        if keys.is_empty() {
            return Ok(0);
        }

        let transaction = write_transaction(connection)?;
        let mut deleted = 0;
        for key in keys {
            deleted += transaction.execute(
                "DELETE FROM history_entries WHERE namespace = ?1 AND session_id = ?2",
                params![&self.namespace, key],
            )?;
            transaction.execute(
                "DELETE FROM history_session_links WHERE namespace = ?1 AND session_id = ?2",
                params![&self.namespace, key],
            )?;
        }
        transaction.commit()?;
        Ok(deleted)
    }

    fn get_by_key(
        &self,
        connection: &Connection,
        session_id: &str,
    ) -> StateResult<Vec<HistoryEntry>> {
        Ok(self
            .get_indexed_by_key(connection, session_id)?
            .into_iter()
            .map(|item| item.entry)
            .collect())
    }

    fn get_indexed_by_key(
        &self,
        connection: &Connection,
        session_id: &str,
    ) -> StateResult<Vec<IndexedHistoryEntry>> {
        let mut statement = connection.prepare(
            "SELECT id, role, text, ts, kind
             FROM history_entries
             WHERE namespace = ?1 AND session_id = ?2
             ORDER BY id ASC",
        )?;
        let rows = statement.query_map(params![&self.namespace, session_id], |row| {
            Ok(IndexedHistoryEntry {
                id: row.get(0)?,
                entry: HistoryEntry {
                    role: row.get(1)?,
                    text: row.get(2)?,
                    ts: row.get(3)?,
                    kind: row.get(4)?,
                },
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    fn trim_sqlite(&self, connection: &Connection, session_id: &str) -> StateResult<()> {
        let offset = self.max_entries_per_session.saturating_sub(1) as i64;
        let cutoff: Option<i64> = connection
            .query_row(
                "SELECT id FROM history_entries
                 WHERE namespace = ?1 AND session_id = ?2
                 ORDER BY id DESC
                 LIMIT 1 OFFSET ?3",
                params![&self.namespace, session_id, offset],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(cutoff) = cutoff {
            connection.execute(
                "DELETE FROM history_entries
                 WHERE namespace = ?1 AND session_id = ?2 AND id < ?3",
                params![&self.namespace, session_id, cutoff],
            )?;
        }
        Ok(())
    }

    fn normalize(&self, entry: HistoryEntry) -> Option<HistoryEntry> {
        let role = entry.role.trim().to_string();
        let stripped = ads_contract::text_sanitize::strip_inline_image_data_urls(entry.text.trim());
        let text = stripped.trim();
        if role.is_empty() || text.is_empty() {
            return None;
        }
        let text = truncate_utf16(text, self.max_text_length);
        let kind = entry
            .kind
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        Some(HistoryEntry {
            role,
            text,
            ts: entry.ts,
            kind,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptExecutionMetadata {
    pub agent_id: Option<String>,
    pub model: Option<String>,
    pub model_reasoning_effort: Option<String>,
    pub effective_agent_id: Option<String>,
    pub effective_model: Option<String>,
    pub effective_model_reasoning_effort: Option<String>,
    pub origin: Option<String>,
    pub turn_started_at: Option<i64>,
    pub turn_completed_at: Option<i64>,
    pub turn_outcome: Option<String>,
}

impl PromptExecutionMetadata {
    pub fn merge(&self, other: &Self) -> Self {
        let next_started_at = other.turn_started_at.filter(|value| *value > 0);
        let next_completed_at = other.turn_completed_at.filter(|value| *value > 0);
        let next_outcome = normalize_turn_outcome(other.turn_outcome.as_deref());
        // A start-only update (new execution attempt / retry with `turn_started_at`
        // set and no completion fields) clears stale terminal timing from prior attempts.
        let restarting_attempt =
            next_started_at.is_some() && next_completed_at.is_none() && next_outcome.is_none();
        let turn_started_at = next_started_at.or_else(|| self.turn_started_at.filter(|v| *v > 0));
        let (turn_completed_at, turn_outcome) = if restarting_attempt {
            (None, None)
        } else {
            (
                next_completed_at.or_else(|| self.turn_completed_at.filter(|v| *v > 0)),
                next_outcome.or_else(|| normalize_turn_outcome(self.turn_outcome.as_deref())),
            )
        };
        let next_agent_id = prefer(&other.agent_id, &self.agent_id);
        let incoming_agent = other
            .agent_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let existing_agent = self
            .agent_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let agent_changed =
            restarting_attempt && incoming_agent.is_some_and(|next| existing_agent != Some(next));
        let next_model = if agent_changed {
            other
                .model
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        } else {
            prefer(&other.model, &self.model)
        };
        let (effective_agent_id, effective_model, effective_model_reasoning_effort) =
            if restarting_attempt {
                (
                    other
                        .effective_agent_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string),
                    other
                        .effective_model
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string),
                    other
                        .effective_model_reasoning_effort
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string),
                )
            } else {
                (
                    prefer(&other.effective_agent_id, &self.effective_agent_id),
                    prefer(&other.effective_model, &self.effective_model),
                    prefer(
                        &other.effective_model_reasoning_effort,
                        &self.effective_model_reasoning_effort,
                    ),
                )
            };
        Self {
            agent_id: next_agent_id,
            model: next_model,
            model_reasoning_effort: prefer(
                &other.model_reasoning_effort,
                &self.model_reasoning_effort,
            ),
            effective_agent_id,
            effective_model,
            effective_model_reasoning_effort,
            origin: prefer(&other.origin, &self.origin),
            turn_started_at,
            turn_completed_at,
            turn_outcome,
        }
    }
}

fn normalize_turn_outcome(value: Option<&str>) -> Option<String> {
    match value
        .map(str::trim)
        .filter(|value| !value.is_empty())?
        .to_ascii_lowercase()
        .as_str()
    {
        "completed" => Some("completed".to_string()),
        "stopped" => Some("stopped".to_string()),
        "failed" => Some("failed".to_string()),
        _ => None,
    }
}

fn prefer(primary: &Option<String>, fallback: &Option<String>) -> Option<String> {
    primary
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            fallback
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        })
}

pub const ASSISTANT_PHASE_HISTORY_PREFIX: &str = "assistant_phase:";
pub const ASSISTANT_ITEM_HISTORY_PREFIX: &str = "assistant_item:";

pub fn build_assistant_phase_history_kind(
    client_message_id: &str,
    assistant_item_id: &str,
    terminal: bool,
) -> String {
    let prefix = if terminal {
        ASSISTANT_ITEM_HISTORY_PREFIX
    } else {
        ASSISTANT_PHASE_HISTORY_PREFIX
    };
    let encoded = serde_json::to_string(&[client_message_id.trim(), assistant_item_id.trim()])
        .unwrap_or_else(|_| format!("{}:{}", client_message_id.trim(), assistant_item_id.trim()));
    format!("{prefix}{encoded}")
}

pub fn is_intermediate_assistant_history_kind(kind: Option<&str>) -> bool {
    kind.map(str::trim)
        .is_some_and(|value| value.starts_with(ASSISTANT_PHASE_HISTORY_PREFIX))
}

pub fn assistant_phase_client_message_id(kind: Option<&str>) -> Option<String> {
    let raw = kind.map(str::trim)?;
    let rest = raw
        .strip_prefix(ASSISTANT_PHASE_HISTORY_PREFIX)
        .or_else(|| raw.strip_prefix(ASSISTANT_ITEM_HISTORY_PREFIX))?;
    if let Ok(parts) = serde_json::from_str::<Vec<String>>(rest) {
        let cmid = parts.first().map(|value| value.trim()).unwrap_or("");
        if !cmid.is_empty() {
            return Some(cmid.to_string());
        }
    }
    let cmid = rest.split(':').next().map(str::trim).unwrap_or("");
    (!cmid.is_empty()).then(|| cmid.to_string())
}

pub fn build_client_message_history_kind(
    client_message_id: &str,
    metadata: Option<&PromptExecutionMetadata>,
) -> String {
    let base = format!("client_message_id:{}", client_message_id.trim());
    let Some(metadata) = metadata else {
        return base;
    };
    let mut parts = Vec::new();
    push_meta(&mut parts, "agent", metadata.agent_id.as_deref(), false);
    push_meta(&mut parts, "model", metadata.model.as_deref(), false);
    push_meta(
        &mut parts,
        "effort",
        metadata.model_reasoning_effort.as_deref(),
        true,
    );
    push_meta(
        &mut parts,
        "eff_agent",
        metadata.effective_agent_id.as_deref(),
        false,
    );
    push_meta(
        &mut parts,
        "eff_model",
        metadata.effective_model.as_deref(),
        false,
    );
    push_meta(
        &mut parts,
        "eff_effort",
        metadata.effective_model_reasoning_effort.as_deref(),
        true,
    );
    push_meta(&mut parts, "origin", metadata.origin.as_deref(), false);
    if let Some(started_at) = metadata.turn_started_at.filter(|value| *value > 0) {
        parts.push(format!("started_at={started_at}"));
    }
    if let Some(completed_at) = metadata.turn_completed_at.filter(|value| *value > 0) {
        parts.push(format!("completed_at={completed_at}"));
    }
    if let Some(outcome) = normalize_turn_outcome(metadata.turn_outcome.as_deref()) {
        parts.push(format!("outcome={outcome}"));
    }
    if parts.is_empty() {
        base
    } else {
        format!("{base};prompt_meta:{}", parts.join(","))
    }
}

fn push_meta(parts: &mut Vec<String>, key: &str, value: Option<&str>, lowercase: bool) {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return;
    };
    let value = if lowercase {
        value.to_lowercase()
    } else {
        value.to_string()
    };
    parts.push(format!("{key}={}", encode_uri_component(&value)));
}

pub fn parse_prompt_execution_metadata(kind: Option<&str>) -> PromptExecutionMetadata {
    let raw = kind.unwrap_or("").trim();
    let Some(meta_start) = raw.find(";prompt_meta:") else {
        return PromptExecutionMetadata::default();
    };
    let mut metadata = PromptExecutionMetadata::default();
    for part in raw[meta_start + ";prompt_meta:".len()..].split(',') {
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        let key = key.trim();
        let value = decode_uri_component(value).trim().to_string();
        if key.is_empty() || value.is_empty() {
            continue;
        }
        match key {
            "agent" => metadata.agent_id = Some(value),
            "model" => metadata.model = Some(value),
            "effort" => metadata.model_reasoning_effort = Some(value),
            "eff_agent" => metadata.effective_agent_id = Some(value),
            "eff_model" => metadata.effective_model = Some(value),
            "eff_effort" => metadata.effective_model_reasoning_effort = Some(value),
            "origin" => metadata.origin = Some(value),
            "started_at" => {
                metadata.turn_started_at = value.parse::<i64>().ok().filter(|ts| *ts > 0);
            }
            "completed_at" => {
                metadata.turn_completed_at = value.parse::<i64>().ok().filter(|ts| *ts > 0);
            }
            "outcome" => {
                metadata.turn_outcome = normalize_turn_outcome(Some(&value));
            }
            _ => {}
        }
    }
    metadata
}

pub fn merge_prompt_execution_metadata_into_kind(
    kind: &str,
    metadata: &PromptExecutionMetadata,
) -> String {
    let client_message_id = history_client_message_id(Some(kind));
    if client_message_id.is_empty() {
        return kind.to_string();
    }
    let merged = parse_prompt_execution_metadata(Some(kind)).merge(metadata);
    build_client_message_history_kind(&client_message_id, Some(&merged))
}

fn encode_uri_component(value: &str) -> String {
    let mut output = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            )
        {
            output.push(char::from(byte));
        } else {
            output.push('%');
            output.push_str(&format!("{byte:02X}"));
        }
    }
    output
}

fn decode_uri_component(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(byte) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                output.push(byte);
                index += 3;
                continue;
            }
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&output).into_owned()
}

pub fn history_client_message_id(kind: Option<&str>) -> String {
    let raw = kind.unwrap_or("").trim();
    let Some(tail) = raw.strip_prefix("client_message_id:") else {
        return String::new();
    };
    tail.split(';').next().unwrap_or("").trim().to_string()
}

fn is_cd_command_text(text: &str) -> bool {
    let trimmed = text.trim();
    if !trimmed
        .get(..3)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("/cd"))
    {
        return false;
    }
    match trimmed.as_bytes().get(3) {
        None => true,
        Some(byte) => !(byte.is_ascii_alphanumeric() || *byte == b'_'),
    }
}

fn truncate_utf16(text: &str, max_units: usize) -> String {
    if text.encode_utf16().count() <= max_units {
        return text.to_string();
    }
    let target = max_units.saturating_sub(1);
    let mut result = String::new();
    let mut units = 0;
    for character in text.chars() {
        let width = character.len_utf16();
        if units + width > target {
            break;
        }
        result.push(character);
        units += width;
    }
    result.push('…');
    result
}

pub fn lane_history_keys(logical_lane_key: &str, generation: i64) -> Vec<String> {
    let generation = generation.max(1);
    let mut keys = (1..=generation)
        .map(|value| history_key_for_generation(logical_lane_key, value))
        .collect::<Vec<_>>();
    for retired_key in retired_lane_history_keys(logical_lane_key) {
        for value in 1..=generation {
            keys.push(history_key_for_generation(&retired_key, value));
        }
    }
    keys.sort();
    keys.dedup();
    keys
}

pub fn history_key_belongs_to_logical_lane(history_key: &str, logical_lane_key: &str) -> bool {
    let history_key = history_key.trim();
    let logical_lane_key = logical_lane_key.trim();
    if history_key.is_empty() || logical_lane_key.is_empty() {
        return false;
    }
    if history_key == logical_lane_key
        || history_key.starts_with(&format!("{logical_lane_key}:generation:"))
    {
        return true;
    }
    retired_lane_history_keys(logical_lane_key)
        .into_iter()
        .any(|retired_key| {
            history_key == retired_key
                || history_key.starts_with(&format!("{retired_key}:generation:"))
        })
}

pub fn history_key_for_generation(logical_lane_key: &str, generation: i64) -> String {
    if generation > 1 {
        format!("{logical_lane_key}:generation:{generation}")
    } else {
        logical_lane_key.to_string()
    }
}

fn retired_lane_history_keys(key: &str) -> Vec<String> {
    let (base, generation_suffix) = if let Some(index) = key.rfind(":generation:") {
        let suffix = &key[index + ":generation:".len()..];
        if !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit()) {
            (&key[..index], &key[index..])
        } else {
            (key, "")
        }
    } else {
        (key, "")
    };
    let Some(prefix) = base.strip_suffix("::acopilot") else {
        return Vec::new();
    };
    ["advisor", "planner"]
        .into_iter()
        .map(|lane| format!("{prefix}::{lane}{generation_suffix}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata() -> PromptExecutionMetadata {
        PromptExecutionMetadata {
            agent_id: Some("codex".to_string()),
            model: Some("model a".to_string()),
            model_reasoning_effort: Some("HIGH".to_string()),
            effective_agent_id: Some("codex".to_string()),
            effective_model: Some("fake/model".to_string()),
            effective_model_reasoning_effort: Some("Medium".to_string()),
            origin: Some("system".to_string()),
            ..PromptExecutionMetadata::default()
        }
    }

    #[test]
    fn builds_and_parses_prompt_metadata_kind() {
        let kind = build_client_message_history_kind("cm-1", Some(&metadata()));
        assert_eq!(
            kind,
            "client_message_id:cm-1;prompt_meta:agent=codex,model=model%20a,effort=high,eff_agent=codex,eff_model=fake%2Fmodel,eff_effort=medium,origin=system"
        );
        assert_eq!(history_client_message_id(Some(&kind)), "cm-1");
        assert_eq!(
            parse_prompt_execution_metadata(Some(&kind)),
            PromptExecutionMetadata {
                model_reasoning_effort: Some("high".to_string()),
                effective_model_reasoning_effort: Some("medium".to_string()),
                ..metadata()
            }
        );
    }

    #[test]
    fn merge_updates_only_effective_fields() {
        let initial = build_client_message_history_kind(
            "cm-2",
            Some(&PromptExecutionMetadata {
                model: Some("requested".to_string()),
                origin: Some("system".to_string()),
                ..PromptExecutionMetadata::default()
            }),
        );
        let merged = merge_prompt_execution_metadata_into_kind(
            &initial,
            &PromptExecutionMetadata {
                effective_agent_id: Some("codex".to_string()),
                effective_model: Some("effective".to_string()),
                effective_model_reasoning_effort: Some("LOW".to_string()),
                ..PromptExecutionMetadata::default()
            },
        );
        assert_eq!(
            merged,
            "client_message_id:cm-2;prompt_meta:model=requested,eff_agent=codex,eff_model=effective,eff_effort=low,origin=system"
        );
    }

    #[test]
    fn updates_kind_for_matching_client_message_only() {
        let connection = Connection::open_in_memory().expect("in-memory db");
        connection
            .execute_batch(
                "CREATE TABLE history_entries (
                   id INTEGER PRIMARY KEY AUTOINCREMENT,
                   namespace TEXT NOT NULL,
                   session_id TEXT NOT NULL,
                   role TEXT NOT NULL,
                   text TEXT NOT NULL,
                   ts INTEGER NOT NULL,
                   kind TEXT
                 );",
            )
            .expect("schema");
        let store = HistoryStore::new("web-acopilot", 100, 1_000);
        let initial = build_client_message_history_kind(
            "cm-3",
            Some(&PromptExecutionMetadata {
                model: Some("requested".to_string()),
                ..PromptExecutionMetadata::default()
            }),
        );
        store
            .add(
                &connection,
                "lane",
                HistoryEntry {
                    role: "user".to_string(),
                    text: "hello".to_string(),
                    ts: 1,
                    kind: Some(initial.clone()),
                },
            )
            .expect("user entry");
        store
            .add(
                &connection,
                "lane",
                HistoryEntry {
                    role: "user".to_string(),
                    text: "other".to_string(),
                    ts: 2,
                    kind: Some(build_client_message_history_kind("cm-4", None)),
                },
            )
            .expect("other entry");

        let updated = store
            .update_prompt_execution_metadata(
                &connection,
                "lane",
                "cm-3",
                &PromptExecutionMetadata {
                    effective_model: Some("effective".to_string()),
                    ..PromptExecutionMetadata::default()
                },
            )
            .expect("update");
        assert!(updated);

        let entries = store.get(&connection, "lane").expect("history");
        assert!(entries[0].kind.as_deref().is_some_and(|kind| {
            kind.contains("model=requested") && kind.contains("eff_model=effective")
        }));
        assert_eq!(entries[1].kind.as_deref(), Some("client_message_id:cm-4"));
    }

    #[test]
    fn round_trips_and_merges_turn_timing_metadata() {
        let initial = build_client_message_history_kind(
            "cm-timing",
            Some(&PromptExecutionMetadata {
                agent_id: Some("codex".to_string()),
                turn_started_at: Some(1_700_000_000_000),
                ..PromptExecutionMetadata::default()
            }),
        );
        assert_eq!(
            initial,
            "client_message_id:cm-timing;prompt_meta:agent=codex,started_at=1700000000000"
        );
        let parsed = parse_prompt_execution_metadata(Some(&initial));
        assert_eq!(parsed.turn_started_at, Some(1_700_000_000_000));
        assert_eq!(parsed.turn_completed_at, None);
        assert_eq!(parsed.turn_outcome, None);

        let completed = merge_prompt_execution_metadata_into_kind(
            &initial,
            &PromptExecutionMetadata {
                effective_model: Some("gpt-5".to_string()),
                turn_completed_at: Some(1_700_000_012_345),
                turn_outcome: Some("COMPLETED".to_string()),
                ..PromptExecutionMetadata::default()
            },
        );
        assert_eq!(
            completed,
            "client_message_id:cm-timing;prompt_meta:agent=codex,eff_model=gpt-5,started_at=1700000000000,completed_at=1700000012345,outcome=completed"
        );
        let parsed_completed = parse_prompt_execution_metadata(Some(&completed));
        assert_eq!(parsed_completed.turn_started_at, Some(1_700_000_000_000));
        assert_eq!(parsed_completed.turn_completed_at, Some(1_700_000_012_345));
        assert_eq!(parsed_completed.turn_outcome.as_deref(), Some("completed"));

        // Updating unrelated effective fields preserves existing turn timing.
        let preserved = merge_prompt_execution_metadata_into_kind(
            &completed,
            &PromptExecutionMetadata {
                effective_agent_id: Some("codex".to_string()),
                ..PromptExecutionMetadata::default()
            },
        );
        let parsed_preserved = parse_prompt_execution_metadata(Some(&preserved));
        assert_eq!(parsed_preserved.turn_started_at, Some(1_700_000_000_000));
        assert_eq!(parsed_preserved.turn_completed_at, Some(1_700_000_012_345));
        assert_eq!(parsed_preserved.turn_outcome.as_deref(), Some("completed"));

        // Starting a retry with a new turn_started_at clears stale completion fields.
        let restarted = merge_prompt_execution_metadata_into_kind(
            &completed,
            &PromptExecutionMetadata {
                turn_started_at: Some(1_700_000_050_000),
                ..PromptExecutionMetadata::default()
            },
        );
        let parsed_restarted = parse_prompt_execution_metadata(Some(&restarted));
        assert_eq!(parsed_restarted.turn_started_at, Some(1_700_000_050_000));
        assert_eq!(parsed_restarted.turn_completed_at, None);
        assert_eq!(parsed_restarted.turn_outcome, None);
        assert_eq!(parsed_restarted.effective_agent_id, None);
        assert_eq!(parsed_restarted.effective_model, None);

        // Retrying on a different runtime with no explicit model clears the previous runtime's model.
        let cross_runtime_retry = merge_prompt_execution_metadata_into_kind(
            &completed,
            &PromptExecutionMetadata {
                agent_id: Some("agy".to_string()),
                turn_started_at: Some(1_700_000_060_000),
                ..PromptExecutionMetadata::default()
            },
        );
        let parsed_cross = parse_prompt_execution_metadata(Some(&cross_runtime_retry));
        assert_eq!(parsed_cross.agent_id.as_deref(), Some("agy"));
        assert_eq!(parsed_cross.model, None);
        assert_eq!(parsed_cross.turn_started_at, Some(1_700_000_060_000));
        assert_eq!(parsed_cross.turn_outcome, None);

        // Legacy row with a model but no recorded agent_id also clears stale model when
        // retried on an explicit runtime without an explicit model.
        let legacy_no_agent = "client_message_id:legacy-rt;prompt_meta:model=old-native-model";
        let retried_legacy = merge_prompt_execution_metadata_into_kind(
            legacy_no_agent,
            &PromptExecutionMetadata {
                agent_id: Some("agy".to_string()),
                turn_started_at: Some(1_700_000_070_000),
                ..PromptExecutionMetadata::default()
            },
        );
        let parsed_retried_legacy = parse_prompt_execution_metadata(Some(&retried_legacy));
        assert_eq!(parsed_retried_legacy.agent_id.as_deref(), Some("agy"));
        assert_eq!(parsed_retried_legacy.model, None);

        // Legacy entries without timing fields parse cleanly as None.
        let legacy = parse_prompt_execution_metadata(Some(
            "client_message_id:legacy;prompt_meta:agent=codex,model=gpt-5,started_at=0,completed_at=-5,outcome=bogus",
        ));
        assert_eq!(legacy.turn_started_at, None);
        assert_eq!(legacy.turn_completed_at, None);
        assert_eq!(legacy.turn_outcome, None);
    }

    #[test]
    fn window_pagination_completed_ids_and_latest_cd_support_retired_keys() {
        let connection = Connection::open_in_memory().expect("in-memory db");
        connection
            .execute_batch(
                "CREATE TABLE history_entries (
                   id INTEGER PRIMARY KEY AUTOINCREMENT,
                   namespace TEXT NOT NULL,
                   session_id TEXT NOT NULL,
                   role TEXT NOT NULL,
                   text TEXT NOT NULL,
                   ts INTEGER NOT NULL,
                   kind TEXT
                 );
                 CREATE INDEX idx_history_entries_session
                   ON history_entries(namespace, session_id, id);",
            )
            .expect("schema");

        let store = HistoryStore::new("web-acopilot", 200, 4_096);
        let key = "user-1::proj-1::acopilot";
        assert!(!store.has_entries(&connection, key).expect("empty probe"));
        assert!(
            store
                .list_completed_client_message_ids(&connection, key)
                .expect("empty completed")
                .is_empty()
        );
        assert_eq!(
            store.latest_cd_entry_id(&connection, key).expect("no cd"),
            None
        );

        let entries = vec![
            HistoryEntry {
                role: "user".to_string(),
                text: "/cd /tmp/one".to_string(),
                ts: 1,
                kind: None,
            },
            HistoryEntry {
                role: "user".to_string(),
                text: "turn 1".to_string(),
                ts: 2,
                kind: Some("client_message_id:cm-1".to_string()),
            },
            HistoryEntry {
                role: "ai".to_string(),
                text: "phase 1".to_string(),
                ts: 3,
                kind: Some("assistant_phase:cm-1".to_string()),
            },
            HistoryEntry {
                role: "ai".to_string(),
                text: "answer 1".to_string(),
                ts: 4,
                kind: None,
            },
            HistoryEntry {
                role: "user".to_string(),
                text: "/cd /tmp/two".to_string(),
                ts: 5,
                kind: None,
            },
            HistoryEntry {
                role: "user".to_string(),
                text: "/cdn should not match".to_string(),
                ts: 6,
                kind: None,
            },
            HistoryEntry {
                role: "user".to_string(),
                text: "turn 2".to_string(),
                ts: 7,
                kind: Some("client_message_id:cm-2".to_string()),
            },
            HistoryEntry {
                role: "status".to_string(),
                text: "failed".to_string(),
                ts: 8,
                kind: Some("error".to_string()),
            },
            HistoryEntry {
                role: "user".to_string(),
                text: "turn 3 in flight".to_string(),
                ts: 9,
                kind: Some("client_message_id:cm-3".to_string()),
            },
        ];
        for entry in entries {
            store.add(&connection, key, entry).expect("insert");
        }

        assert!(store.has_entries(&connection, key).expect("has entries"));
        assert_eq!(
            store
                .list_completed_client_message_ids(&connection, key)
                .expect("completed ids"),
            vec!["cm-1".to_string(), "cm-2".to_string()]
        );

        // Page backwards in chunks of 4: [6..=9], [2..=5], [1]
        let page1 = store.get_window(&connection, key, None, 4).expect("page 1");
        assert!(page1.has_more);
        assert_eq!(page1.entries.len(), 4);
        assert_eq!(page1.oldest_id, Some(page1.entries[0].id));
        assert_eq!(page1.entries[0].entry.text, "/cdn should not match");
        assert_eq!(page1.entries[3].entry.text, "turn 3 in flight");

        let page2 = store
            .get_window(&connection, key, page1.oldest_id, 4)
            .expect("page 2");
        assert!(page2.has_more);
        assert_eq!(page2.entries.len(), 4);
        assert_eq!(page2.entries[0].entry.text, "turn 1");
        assert_eq!(page2.entries[3].entry.text, "/cd /tmp/two");
        assert_eq!(
            store
                .latest_cd_entry_id(&connection, key)
                .expect("latest cd"),
            Some(page2.entries[3].id)
        );

        let page3 = store
            .get_window(&connection, key, page2.oldest_id, 4)
            .expect("page 3");
        assert!(!page3.has_more);
        assert_eq!(page3.entries.len(), 1);
        assert_eq!(page3.entries[0].entry.text, "/cd /tmp/one");

        let empty = store
            .get_window(&connection, key, Some(1), 4)
            .expect("before 1");
        assert!(empty.entries.is_empty());
        assert!(!empty.has_more);
        assert_eq!(empty.oldest_id, None);

        // Retired lane key fallback (`::advisor` -> `::acopilot`) works for all window & probe helpers.
        let retired_key = "user-1::proj-retired::advisor";
        let canonical_key = "user-1::proj-retired::acopilot";
        store
            .add(
                &connection,
                retired_key,
                HistoryEntry {
                    role: "user".to_string(),
                    text: "/cd /tmp/retired".to_string(),
                    ts: 100,
                    kind: None,
                },
            )
            .expect("retired cd");
        store
            .add(
                &connection,
                retired_key,
                HistoryEntry {
                    role: "user".to_string(),
                    text: "legacy question".to_string(),
                    ts: 101,
                    kind: Some("client_message_id:legacy-1".to_string()),
                },
            )
            .expect("retired user");
        store
            .add(
                &connection,
                retired_key,
                HistoryEntry {
                    role: "ai".to_string(),
                    text: "legacy answer".to_string(),
                    ts: 102,
                    kind: None,
                },
            )
            .expect("retired ai");

        assert!(
            store
                .has_entries(&connection, canonical_key)
                .expect("retired has_entries")
        );
        assert_eq!(
            store
                .list_completed_client_message_ids(&connection, canonical_key)
                .expect("retired completed"),
            vec!["legacy-1".to_string()]
        );
        assert!(
            store
                .latest_cd_entry_id(&connection, canonical_key)
                .expect("retired cd id")
                .is_some()
        );
        let retired_page = store
            .get_window(&connection, canonical_key, None, 2)
            .expect("retired window");
        assert!(retired_page.has_more);
        assert_eq!(retired_page.entries.len(), 2);
        assert_eq!(retired_page.entries[0].entry.text, "legacy question");
        assert_eq!(retired_page.entries[1].entry.text, "legacy answer");
    }

    #[test]
    fn prompt_status_lookup_uses_client_message_id_index() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = crate::StateDb::open(dir.path().join("state.db")).expect("state db");
        let connection = db.connect().expect("connection");
        let explain_sql = format!("EXPLAIN QUERY PLAN {PROMPT_STATUS_LOOKUP_SQL}");
        let mut statement = connection.prepare(&explain_sql).expect("prepare explain");
        let details: Vec<String> = statement
            .query_map(["web-actions", "lane", "cm-1"], |row| {
                row.get::<_, String>(3)
            })
            .expect("query explain")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect explain");
        assert!(
            details
                .iter()
                .any(|line| line.contains("idx_history_entries_client_message_id")),
            "expected query plan to use idx_history_entries_client_message_id, got: {details:?}"
        );
    }

    #[test]
    fn append_strips_inline_image_data_urls_before_truncation_and_preserves_attachments() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = crate::StateDb::open(dir.path().join("state.db")).expect("state db");
        let connection = db.connect().expect("connection");
        let store = HistoryStore::new("web-actions", 50, 512);

        let huge_b64 = "B".repeat(4_000);
        let raw_text = format!(
            "before data:image/png;base64,{huge_b64} middle /api/attachments/img-1.png after"
        );
        store
            .add(
                &connection,
                "lane-img",
                HistoryEntry {
                    role: "status".to_string(),
                    text: raw_text,
                    ts: 1_700_000_000_000,
                    kind: Some("command".to_string()),
                },
            )
            .expect("add history");

        let entries = store.get(&connection, "lane-img").expect("get history");
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].text,
            "before [omitted data:image/png base64, ~3000 bytes] middle /api/attachments/img-1.png after"
        );
    }
}
