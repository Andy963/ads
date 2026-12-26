use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::{StateResult, write_transaction};

pub const CONTEXT_HANDOFF_WATERMARK_NAMESPACE: &str = "web_context_handoff_watermark";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextHandoffWatermark {
    pub session_id: String,
    pub last_seen_history_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_context_used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_context_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_model: Option<String>,
    pub updated_at: i64,
}

pub fn build_native_handoff_watermark_key(history_key: &str, transcript_id: &str) -> String {
    format!("native::{}::{}", history_key.trim(), transcript_id.trim())
}

pub fn load_context_handoff_watermark(
    connection: &Connection,
    key: &str,
) -> StateResult<Option<ContextHandoffWatermark>> {
    let key = key.trim();
    if key.is_empty() {
        return Ok(None);
    }
    let raw = connection
        .query_row(
            "SELECT value FROM kv_state WHERE namespace = ?1 AND key = ?2",
            params![CONTEXT_HANDOFF_WATERMARK_NAMESPACE, key],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let parsed = serde_json::from_str::<ContextHandoffWatermark>(&raw)
        .ok()
        .filter(|wm| !wm.session_id.trim().is_empty() && wm.last_seen_history_id >= 0);
    Ok(parsed)
}

pub fn save_context_handoff_watermark(
    connection: &Connection,
    key: &str,
    watermark: &ContextHandoffWatermark,
) -> StateResult<()> {
    let key = key.trim();
    let session_id = watermark.session_id.trim();
    if key.is_empty() || session_id.is_empty() {
        return Ok(());
    }
    let normalized = ContextHandoffWatermark {
        session_id: session_id.to_string(),
        last_seen_history_id: watermark.last_seen_history_id.max(0),
        last_context_used: watermark.last_context_used,
        last_context_size: watermark.last_context_size,
        last_model: watermark
            .last_model
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string),
        updated_at: watermark.updated_at.max(0),
    };
    let serialized = serde_json::to_string(&normalized)?;
    connection.execute(
        "INSERT INTO kv_state (namespace, key, value, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(namespace, key) DO UPDATE SET
           value = excluded.value,
           updated_at = excluded.updated_at",
        params![
            CONTEXT_HANDOFF_WATERMARK_NAMESPACE,
            key,
            serialized,
            normalized.updated_at
        ],
    )?;
    Ok(())
}

pub fn clear_context_handoff_watermark(connection: &Connection, key: &str) -> StateResult<usize> {
    let key = key.trim();
    if key.is_empty() {
        return Ok(0);
    }
    let deleted = connection.execute(
        "DELETE FROM kv_state WHERE namespace = ?1 AND key = ?2",
        params![CONTEXT_HANDOFF_WATERMARK_NAMESPACE, key],
    )?;
    Ok(deleted)
}

pub fn clear_context_handoff_watermarks_matching<F>(
    connection: &mut Connection,
    mut predicate: F,
) -> StateResult<usize>
where
    F: FnMut(&str) -> bool,
{
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let matching_keys: Vec<String> = {
        let mut stmt = tx.prepare("SELECT key FROM kv_state WHERE namespace = ?1")?;
        let rows = stmt.query_map(params![CONTEXT_HANDOFF_WATERMARK_NAMESPACE], |row| {
            row.get::<_, String>(0)
        })?;
        let mut keys = Vec::new();
        for row in rows {
            let key = row?;
            if predicate(&key) {
                keys.push(key);
            }
        }
        keys
    };
    let mut deleted = 0usize;
    for key in &matching_keys {
        deleted += tx.execute(
            "DELETE FROM kv_state WHERE namespace = ?1 AND key = ?2",
            params![CONTEXT_HANDOFF_WATERMARK_NAMESPACE, key],
        )?;
    }
    tx.commit()?;
    Ok(deleted)
}

pub fn clear_context_handoff_watermarks_for_prefix(
    connection: &Connection,
    prefix: &str,
) -> StateResult<usize> {
    let prefix = prefix.trim();
    if prefix.is_empty() {
        return Ok(0);
    }
    let tx = write_transaction(connection)?;
    let like_pattern = format!("{prefix}%");
    let deleted = tx.execute(
        "DELETE FROM kv_state WHERE namespace = ?1 AND key LIKE ?2",
        params![CONTEXT_HANDOFF_WATERMARK_NAMESPACE, like_pattern],
    )?;
    tx.commit()?;
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StateDb;
    use tempfile::tempdir;

    #[test]
    fn context_handoff_watermark_round_trip_update_and_clear() {
        let dir = tempdir().expect("tempdir");
        let db = StateDb::open(dir.path().join("state.db")).expect("open db");
        let mut conn = db.connect().expect("connect");

        let key = "user-1::proj-1::acopilot:generation:1::/repo/ads::agy::default::acopilot";
        assert_eq!(
            load_context_handoff_watermark(&conn, key).expect("load empty"),
            None
        );

        let wm1 = ContextHandoffWatermark {
            session_id: "sess-agy-1".to_string(),
            last_seen_history_id: 14,
            last_context_used: Some(4_200),
            last_context_size: Some(200_000),
            last_model: Some("gemini-3-pro".to_string()),
            updated_at: 1_700_000_000,
        };
        save_context_handoff_watermark(&conn, key, &wm1).expect("save 1");
        assert_eq!(
            load_context_handoff_watermark(&conn, key).expect("load 1"),
            Some(wm1)
        );

        let wm2 = ContextHandoffWatermark {
            session_id: "sess-agy-1".to_string(),
            last_seen_history_id: 22,
            last_context_used: Some(9_500),
            last_context_size: Some(200_000),
            last_model: Some("gemini-3-pro".to_string()),
            updated_at: 1_700_000_100,
        };
        save_context_handoff_watermark(&conn, key, &wm2).expect("save 2");
        assert_eq!(
            load_context_handoff_watermark(&conn, key).expect("load 2"),
            Some(wm2)
        );

        let other_key =
            "user-1::proj-1::acopilot:generation:1::/repo/ads::codex::default::acopilot";
        save_context_handoff_watermark(
            &conn,
            other_key,
            &ContextHandoffWatermark {
                session_id: "sess-codex-1".to_string(),
                last_seen_history_id: 18,
                last_context_used: None,
                last_context_size: None,
                last_model: None,
                updated_at: 1_700_000_050,
            },
        )
        .expect("save other");

        let deleted = clear_context_handoff_watermarks_matching(&mut conn, |k| {
            k.ends_with("::agy::default::acopilot")
        })
        .expect("clear matching");
        assert_eq!(deleted, 1);
        assert!(
            load_context_handoff_watermark(&conn, key)
                .expect("load cleared")
                .is_none()
        );
        assert!(
            load_context_handoff_watermark(&conn, other_key)
                .expect("load other")
                .is_some()
        );

        assert_eq!(
            clear_context_handoff_watermark(&conn, other_key).expect("clear single"),
            1
        );
        assert!(
            load_context_handoff_watermark(&conn, other_key)
                .expect("load other gone")
                .is_none()
        );
    }
}
