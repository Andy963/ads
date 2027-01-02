use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::StateResult;

pub const CONTEXT_HANDOFF_WATERMARK_NAMESPACE: &str = "web_context_handoff_watermark";
pub const SESSION_CONTEXT_USAGE_NAMESPACE: &str = "web_session_context_usage";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionContextUsageSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub updated_at: i64,
}

impl SessionContextUsageSnapshot {
    pub fn is_empty(&self) -> bool {
        self.used.is_none() && self.size.is_none()
    }
}

pub fn build_session_context_usage_key(runtime_scope: &str, session_id: &str) -> String {
    let scope = runtime_scope.trim().to_ascii_lowercase();
    let sid = session_id.trim();
    if scope.is_empty() || sid.is_empty() {
        return String::new();
    }
    format!("{scope}::{sid}")
}

/// Normalizes a model identifier to its base model family for context-window compatibility
/// checks by stripping runtime prefixes (`agy:`, `codex:`, `native:`) and stacked trailing
/// effort/thinking suffixes (`-minimal`, `-low`, `-medium`, `-high`, `-xhigh`, `-max`, `-thinking`).
pub fn normalize_model_family_for_context_match(raw: &str) -> String {
    let mut normalized = raw.trim().to_ascii_lowercase();
    for prefix in ["agy:", "codex:", "native:"] {
        if let Some(rest) = normalized.strip_prefix(prefix) {
            normalized = rest.trim().to_string();
            break;
        }
    }
    loop {
        let mut stripped = false;
        for suffix in [
            "-minimal",
            "-low",
            "-medium",
            "-high",
            "-xhigh",
            "-max",
            "-thinking",
        ] {
            if let Some(base) = normalized.strip_suffix(suffix)
                && !base.is_empty()
            {
                normalized = base.to_string();
                stripped = true;
                break;
            }
        }
        if !stripped {
            break;
        }
    }
    normalized
}

/// Returns `true` when two optional model identifiers refer to the same base model family
/// (or when either side is absent).
pub fn context_models_compatible(a: Option<&str>, b: Option<&str>) -> bool {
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

pub fn save_session_context_usage(
    connection: &Connection,
    runtime_scope: &str,
    session_id: &str,
    snapshot: &SessionContextUsageSnapshot,
) -> StateResult<()> {
    let key = build_session_context_usage_key(runtime_scope, session_id);
    if key.is_empty() {
        return Ok(());
    }
    let normalized = SessionContextUsageSnapshot {
        used: snapshot.used.filter(|value| *value > 0),
        size: snapshot.size.filter(|value| *value > 0),
        model: snapshot
            .model
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string),
        updated_at: snapshot.updated_at.max(0),
    };
    if normalized.is_empty() {
        return Ok(());
    }
    let serialized = serde_json::to_string(&normalized)?;
    connection.execute(
        "INSERT INTO kv_state (namespace, key, value, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(namespace, key) DO UPDATE SET
           value = excluded.value,
           updated_at = excluded.updated_at",
        params![
            SESSION_CONTEXT_USAGE_NAMESPACE,
            key,
            serialized,
            normalized.updated_at
        ],
    )?;
    Ok(())
}

pub fn load_session_context_usage(
    connection: &Connection,
    runtime_scope: &str,
    session_id: &str,
) -> StateResult<Option<SessionContextUsageSnapshot>> {
    let key = build_session_context_usage_key(runtime_scope, session_id);
    if key.is_empty() {
        return Ok(None);
    }
    let raw = connection
        .query_row(
            "SELECT value FROM kv_state WHERE namespace = ?1 AND key = ?2",
            params![SESSION_CONTEXT_USAGE_NAMESPACE, key],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let parsed = serde_json::from_str::<SessionContextUsageSnapshot>(&raw)
        .ok()
        .map(|mut snap| {
            snap.used = snap.used.filter(|value| *value > 0);
            snap.size = snap.size.filter(|value| *value > 0);
            snap.model = snap
                .model
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            snap
        })
        .filter(|snap| !snap.is_empty());
    Ok(parsed)
}

pub fn list_session_context_usage_for_runtime(
    connection: &Connection,
    runtime_scope: &str,
) -> StateResult<HashMap<String, SessionContextUsageSnapshot>> {
    let scope = runtime_scope.trim().to_ascii_lowercase();
    if scope.is_empty() {
        return Ok(HashMap::new());
    }
    let prefix = format!("{scope}::");
    let upper = format!("{scope}:;");
    let mut stmt = connection.prepare(
        "SELECT key, value FROM kv_state
         WHERE namespace = ?1 AND key >= ?2 AND key < ?3",
    )?;
    let rows = stmt.query_map(
        params![SESSION_CONTEXT_USAGE_NAMESPACE, &prefix, &upper],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )?;
    let mut out = HashMap::new();
    for row in rows {
        let (key, raw) = row?;
        let Some(session_id) = key.strip_prefix(&prefix) else {
            continue;
        };
        if session_id.trim().is_empty() {
            continue;
        }
        if let Ok(mut snap) = serde_json::from_str::<SessionContextUsageSnapshot>(&raw) {
            snap.used = snap.used.filter(|value| *value > 0);
            snap.size = snap.size.filter(|value| *value > 0);
            snap.model = snap
                .model
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            if !snap.is_empty() {
                out.insert(session_id.to_string(), snap);
            }
        }
    }
    Ok(out)
}

pub fn clear_session_context_usage(
    connection: &Connection,
    runtime_scope: &str,
    session_id: &str,
) -> StateResult<usize> {
    let key = build_session_context_usage_key(runtime_scope, session_id);
    if key.is_empty() {
        return Ok(0);
    }
    let deleted = connection.execute(
        "DELETE FROM kv_state WHERE namespace = ?1 AND key = ?2",
        params![SESSION_CONTEXT_USAGE_NAMESPACE, key],
    )?;
    Ok(deleted)
}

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

    #[test]
    fn session_context_usage_snapshot_round_trip_list_and_clear() {
        let dir = tempdir().expect("tempdir");
        let db = StateDb::open(dir.path().join("state.db")).expect("open db");
        let conn = db.connect().expect("connect");

        let agy_snap = SessionContextUsageSnapshot {
            used: Some(374_109),
            size: Some(1_048_576),
            model: Some(" gemini-4-neon ".to_string()),
            updated_at: 1_700_000_000,
        };
        save_session_context_usage(&conn, "AGY", "conv-1", &agy_snap).expect("save agy");
        save_session_context_usage(
            &conn,
            "codex",
            "codex-1",
            &SessionContextUsageSnapshot {
                used: Some(45_618),
                size: Some(258_400),
                model: Some("gpt-5.4".to_string()),
                updated_at: 1_700_000_050,
            },
        )
        .expect("save codex");

        let loaded = load_session_context_usage(&conn, "agy", "conv-1")
            .expect("load agy")
            .expect("agy present");
        assert_eq!(loaded.used, Some(374_109));
        assert_eq!(loaded.size, Some(1_048_576));
        assert_eq!(loaded.model.as_deref(), Some("gemini-4-neon"));

        let listed = list_session_context_usage_for_runtime(&conn, "agy").expect("list agy");
        assert_eq!(listed.len(), 1);
        assert!(listed.contains_key("conv-1"));
        assert!(!listed.contains_key("codex-1"));

        assert_eq!(
            clear_session_context_usage(&conn, "agy", "conv-1").expect("clear agy"),
            1
        );
        assert!(
            load_session_context_usage(&conn, "agy", "conv-1")
                .expect("load cleared")
                .is_none()
        );
        assert!(
            load_session_context_usage(&conn, "codex", "codex-1")
                .expect("codex intact")
                .is_some()
        );

        // Zero-value snapshots must never overwrite a positive cached snapshot.
        save_session_context_usage(
            &conn,
            "codex",
            "codex-1",
            &SessionContextUsageSnapshot {
                used: Some(0),
                size: Some(0),
                model: Some("gpt-5.4".to_string()),
                updated_at: 1_700_000_200,
            },
        )
        .expect("ignore zero overwrite");
        let preserved = load_session_context_usage(&conn, "codex", "codex-1")
            .expect("load preserved")
            .expect("preserved present");
        assert_eq!(preserved.used, Some(45_618));
        assert_eq!(preserved.size, Some(258_400));

        assert_eq!(
            normalize_model_family_for_context_match("agy:claude-opus-4-6-thinking-high"),
            "claude-opus-4-6"
        );
        assert!(context_models_compatible(
            Some("claude-opus-4-6-thinking-high"),
            Some("claude-opus-4-6")
        ));
        assert!(!context_models_compatible(
            Some("gemini-4-neon-xhigh"),
            Some("claude-opus-4-6-thinking-high")
        ));
    }
}
