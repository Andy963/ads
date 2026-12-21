use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use ads_contract::attachments::{Attachment, AttachmentKind};
use regex::Regex;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};
use url::form_urlencoded;
use uuid::Uuid;

use crate::{
    StateError, StateResult, derive_workspace_state_id, retry_on_busy, workspace_state_path_in,
    write_transaction,
};

#[derive(Debug, Clone)]
pub struct CreateImageAttachment {
    pub task_id: Option<String>,
    pub filename: Option<String>,
    pub content_type: String,
    pub size_bytes: i64,
    pub width: i64,
    pub height: i64,
    pub sha256: String,
    pub storage_key: String,
    pub now: Option<i64>,
}

pub struct AttachmentStore<'a> {
    connection: &'a Connection,
    workspace_id: String,
}

impl<'a> AttachmentStore<'a> {
    pub fn new(connection: &'a Connection, workspace_id: &str) -> Self {
        Self {
            connection,
            workspace_id: workspace_id.trim().to_string(),
        }
    }

    pub fn get_attachment(&self, id: &str) -> StateResult<Option<Attachment>> {
        let id = id.trim();
        if id.is_empty() {
            return Ok(None);
        }
        self.connection
            .query_row(
                "SELECT * FROM attachments WHERE workspace_id = ?1 AND id = ?2 LIMIT 1",
                params![self.workspace_id, id],
                AttachmentRow::from_row,
            )
            .optional()?
            .map(AttachmentRow::parse)
            .transpose()
    }

    pub fn get_attachment_by_sha256(&self, sha256: &str) -> StateResult<Option<Attachment>> {
        let Some(sha256) = normalize_hex_sha256(sha256) else {
            return Ok(None);
        };
        self.connection
            .query_row(
                "SELECT * FROM attachments WHERE workspace_id = ?1 AND sha256 = ?2 LIMIT 1",
                params![self.workspace_id, sha256],
                AttachmentRow::from_row,
            )
            .optional()?
            .map(AttachmentRow::parse)
            .transpose()
    }

    pub fn create_or_get_image_attachment(
        &self,
        mut input: CreateImageAttachment,
    ) -> StateResult<Attachment> {
        let sha256 = normalize_hex_sha256(&input.sha256)
            .ok_or_else(|| StateError::InvalidInput("Invalid sha256".to_string()))?;
        let now = input
            .now
            .unwrap_or_else(ads_contract::time::now_unix_millis);
        let filename = normalize_filename(input.filename.take().as_deref());

        let transaction = write_transaction(self.connection)?;
        if let Some(existing) = self.get_attachment_by_sha256(&sha256)? {
            if let Some(filename) = filename.filter(|_| {
                existing
                    .filename
                    .as_deref()
                    .is_none_or(|value| value.trim().is_empty())
            }) {
                let _ = transaction.execute(
                    "UPDATE attachments
                     SET filename = ?1
                     WHERE workspace_id = ?2 AND id = ?3
                       AND (filename IS NULL OR TRIM(filename) = '')",
                    params![filename, self.workspace_id, existing.id],
                );
                transaction.commit()?;
                return self.get_attachment(&existing.id)?.ok_or_else(|| {
                    StateError::InvalidInput("Failed to read attachment".to_string())
                });
            }
            return Ok(existing);
        }

        let id = Uuid::new_v4().to_string();
        let inserted = transaction.execute(
            "INSERT INTO attachments (
               workspace_id, id, task_id, kind, filename, content_type,
               size_bytes, width, height, sha256, storage_key, created_at
             ) VALUES (?1, ?2, ?3, 'image', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                self.workspace_id,
                id,
                input.task_id,
                filename,
                input.content_type,
                input.size_bytes,
                input.width,
                input.height,
                sha256,
                input.storage_key,
                now
            ],
        );
        if let Err(error) = inserted {
            drop(transaction);
            if is_unique_violation(&error) {
                if let Some(raced) = self.get_attachment_by_sha256(&sha256)? {
                    return Ok(raced);
                }
            }
            return Err(StateError::Sqlite(error));
        }
        transaction.commit()?;
        self.get_attachment(&id)?.ok_or_else(|| {
            StateError::InvalidInput("Failed to read created attachment".to_string())
        })
    }

    pub fn list_attachments_for_task(&self, task_id: &str) -> StateResult<Vec<Attachment>> {
        let task_id = task_id.trim();
        if task_id.is_empty() {
            return Ok(Vec::new());
        }
        let mut statement = self.connection.prepare(
            "SELECT * FROM attachments
             WHERE workspace_id = ?1 AND task_id = ?2
             ORDER BY created_at ASC, id ASC",
        )?;
        let rows = statement
            .query_map(params![self.workspace_id, task_id], AttachmentRow::from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter().map(AttachmentRow::parse).collect()
    }

    pub fn assign_attachments_to_task(
        &self,
        task_id: &str,
        attachment_ids: &[String],
    ) -> StateResult<()> {
        let task_id = task_id.trim();
        if task_id.is_empty() {
            return Err(StateError::InvalidInput("Task id is required".to_string()));
        }
        let ids = attachment_ids
            .iter()
            .map(|id| id.trim())
            .filter(|id| !id.is_empty())
            .collect::<Vec<_>>();
        if ids.is_empty() {
            return Ok(());
        }

        let transaction = write_transaction(self.connection)?;
        for id in ids {
            let existing = self
                .get_attachment(id)?
                .ok_or_else(|| StateError::InvalidInput(format!("Attachment not found: {id}")))?;
            let updated = transaction.execute(
                "UPDATE attachments
                 SET task_id = ?1
                 WHERE workspace_id = ?2 AND id = ?3
                   AND (task_id IS NULL OR task_id = ?1)",
                params![task_id, self.workspace_id, existing.id],
            )?;
            if updated != 1 {
                let current = self.get_attachment(&existing.id)?;
                let owner = current.and_then(|attachment| attachment.task_id);
                if owner.as_deref().is_some_and(|owner| owner != task_id) {
                    return Err(StateError::InvalidInput(format!(
                        "Attachment already assigned to another task: {}",
                        existing.id
                    )));
                }
                return Err(StateError::InvalidInput(format!(
                    "Failed to assign attachment: {}",
                    existing.id
                )));
            }
        }
        transaction.commit()?;
        Ok(())
    }
}

struct AttachmentRow {
    id: String,
    task_id: Option<String>,
    kind: String,
    filename: Option<String>,
    content_type: String,
    size_bytes: i64,
    width: i64,
    height: i64,
    sha256: String,
    storage_key: String,
    created_at: i64,
}

impl AttachmentRow {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            task_id: row.get("task_id")?,
            kind: row.get("kind")?,
            filename: row.get("filename")?,
            content_type: row.get("content_type")?,
            size_bytes: row.get("size_bytes")?,
            width: row.get("width")?,
            height: row.get("height")?,
            sha256: row.get("sha256")?,
            storage_key: row.get("storage_key")?,
            created_at: row.get("created_at")?,
        })
    }

    fn parse(self) -> StateResult<Attachment> {
        let _ = self.kind;
        Ok(Attachment {
            id: self.id.trim().to_string(),
            task_id: normalize_optional_string(self.task_id),
            kind: AttachmentKind::Image,
            filename: normalize_optional_string(self.filename),
            content_type: {
                let value = self.content_type.trim();
                if value.is_empty() {
                    "application/octet-stream".to_string()
                } else {
                    value.to_string()
                }
            },
            size_bytes: self.size_bytes,
            width: self.width,
            height: self.height,
            sha256: self.sha256.trim().to_ascii_lowercase(),
            storage_key: self.storage_key.trim().to_string(),
            created_at: self.created_at,
        })
    }
}

fn normalize_hex_sha256(value: &str) -> Option<String> {
    let value = value.trim().to_ascii_lowercase();
    if value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Some(value)
    } else {
        None
    }
}

fn normalize_filename(value: Option<&str>) -> Option<String> {
    let raw = value?.trim();
    if raw.is_empty() {
        return None;
    }
    let basename = raw.rsplit(['\\', '/']).next().unwrap_or(raw);
    let cleaned = basename
        .chars()
        .filter(|character| {
            !character.is_ascii_control()
                || !matches!(*character, '\u{0000}'..='\u{001f}' | '\u{007f}')
        })
        .collect::<String>();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return None;
    }
    let utf16 = cleaned.encode_utf16().take(200).collect::<Vec<_>>();
    let truncated = String::from_utf16_lossy(&utf16);
    if truncated.is_empty() {
        None
    } else {
        Some(truncated)
    }
}

fn normalize_optional_string(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let value = value.trim();
        if value.is_empty() {
            None
        } else {
            Some(value.to_string())
        }
    })
}

fn is_unique_violation(error: &rusqlite::Error) -> bool {
    error
        .to_string()
        .to_ascii_lowercase()
        .contains("unique constraint")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptAttachmentReference {
    pub id: String,
    pub workspace: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWorkspaceImageAttachment {
    pub id: String,
    pub bytes: Vec<u8>,
    pub mime_type: String,
    pub file_path: PathBuf,
}

fn markdown_image_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"!\[[^\]]*\]\(([^)]+)\)").expect("valid markdown image regex"))
}

fn strip_markdown_code_regions(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut in_fence: Option<char> = None;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if let Some(fence_char) = in_fence {
            let closes = trimmed.chars().take_while(|c| *c == fence_char).count() >= 3;
            if closes {
                in_fence = None;
            }
            output.push('\n');
            continue;
        }
        if trimmed.starts_with("```") {
            in_fence = Some('`');
            output.push('\n');
            continue;
        }
        if trimmed.starts_with("~~~") {
            in_fence = Some('~');
            output.push('\n');
            continue;
        }
        let mut in_inline_code = false;
        for ch in line.chars() {
            if ch == '`' {
                in_inline_code = !in_inline_code;
                output.push(' ');
            } else if in_inline_code {
                output.push(' ');
            } else {
                output.push(ch);
            }
        }
    }
    output
}

fn decode_percent_strict(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[index + 1] as char).to_digit(16)?;
            let lo = (bytes[index + 2] as char).to_digit(16)?;
            decoded.push(((hi << 4) | lo) as u8);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn parse_attachment_raw_target(
    raw_target: &str,
) -> Option<Result<PromptAttachmentReference, String>> {
    let trimmed = raw_target.trim();
    if trimmed.is_empty() {
        return None;
    }
    let destination = if let Some(inner) = trimmed.strip_prefix('<') {
        inner.split_once('>').map(|(head, _)| head).unwrap_or(inner)
    } else {
        trimmed.split_whitespace().next().unwrap_or(trimmed)
    };
    let without_fragment = destination.split('#').next().unwrap_or(destination);
    let (path, query) = match without_fragment.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (without_fragment, None),
    };
    let encoded_id = path
        .strip_prefix("/api/attachments/")
        .and_then(|rest| rest.strip_suffix("/raw"))?;
    let Some(decoded_id) = decode_percent_strict(encoded_id) else {
        return Some(Err(format!("Invalid attachment id in URL: {encoded_id}")));
    };
    let id = decoded_id.trim().to_string();
    if id.is_empty()
        || id.contains('/')
        || id.contains('\\')
        || id.contains("..")
        || id.chars().any(|ch| ch.is_control())
    {
        return Some(Err(format!("Invalid attachment id: {encoded_id}")));
    }
    let workspace = query.and_then(|raw_query| {
        form_urlencoded::parse(raw_query.as_bytes())
            .find(|(key, _)| key == "workspace")
            .map(|(_, value)| value.trim().to_string())
            .filter(|value| !value.is_empty())
    });
    Some(Ok(PromptAttachmentReference { id, workspace }))
}

/// Extracts `/api/attachments/<id>/raw` markdown image references from prompt text,
/// ignoring fenced and inline code regions.
pub fn extract_prompt_attachment_references(
    text: &str,
) -> Result<Vec<PromptAttachmentReference>, String> {
    if !text.contains("/api/attachments/") {
        return Ok(Vec::new());
    }
    let stripped = strip_markdown_code_regions(text);
    let mut references = Vec::new();
    for captures in markdown_image_regex().captures_iter(&stripped) {
        let Some(target) = captures.get(1).map(|matched| matched.as_str()) else {
            continue;
        };
        if let Some(parsed) = parse_attachment_raw_target(target) {
            references.push(parsed?);
        }
    }
    Ok(references)
}

fn safe_relative_storage_path(workspace_state_root: &Path, storage_key: &str) -> Option<PathBuf> {
    let relative = Path::new(storage_key);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return None;
    }
    Some(workspace_state_root.join(relative))
}

fn detect_attachment_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.starts_with(b"BM") {
        return Some("image/bmp");
    }
    None
}

/// Resolves workspace-scoped image attachments referenced via markdown links
/// (`/api/attachments/<id>/raw[?workspace=...]`) in prompt text.
pub fn resolve_workspace_image_attachments_from_text(
    state_dir: &Path,
    workspace_root: &Path,
    text: &str,
    max_image_bytes: usize,
    max_total_bytes: usize,
) -> Result<Vec<ResolvedWorkspaceImageAttachment>, String> {
    let references = extract_prompt_attachment_references(text)?;
    if references.is_empty() {
        return Ok(Vec::new());
    }

    let workspace_id = derive_workspace_state_id(workspace_root);
    let mut unique_ids = Vec::with_capacity(references.len());
    let mut seen_ids = HashSet::new();
    for reference in references {
        if let Some(ref_workspace) = reference.workspace.as_deref() {
            let ref_workspace_id = derive_workspace_state_id(Path::new(ref_workspace));
            if ref_workspace_id != workspace_id {
                return Err(format!(
                    "Cross-workspace attachment reference is not allowed: {}",
                    reference.id
                ));
            }
        }
        if seen_ids.insert(reference.id.clone()) {
            unique_ids.push(reference.id);
        }
    }

    let workspaces_db_path = state_dir.join("workspaces.db");
    if !workspaces_db_path.is_file() {
        return Err(format!(
            "Attachment not found in current workspace: {}",
            unique_ids[0]
        ));
    }

    let workspace_state_root = workspace_state_path_in(state_dir, workspace_root, "");
    let canonical_workspace_state_root = fs::canonicalize(&workspace_state_root).map_err(|_| {
        format!(
            "Attachment not found in current workspace: {}",
            unique_ids[0]
        )
    })?;

    let records = retry_on_busy(
        "state.attachments.resolve",
        || -> StateResult<Vec<(String, String, String)>> {
            let connection = Connection::open_with_flags(
                &workspaces_db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            connection.busy_timeout(Duration::from_millis(5_000))?;
            let store = AttachmentStore::new(&connection, &workspace_id);
            let mut resolved = Vec::with_capacity(unique_ids.len());
            for id in &unique_ids {
                let raw_kind: Option<String> = connection
                    .query_row(
                        "SELECT kind FROM attachments WHERE workspace_id = ?1 AND id = ?2 LIMIT 1",
                        params![&workspace_id, id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(kind) = raw_kind else {
                    return Err(StateError::InvalidInput(format!(
                        "Attachment not found in current workspace: {id}"
                    )));
                };
                if !kind.trim().eq_ignore_ascii_case("image") {
                    return Err(StateError::InvalidInput(format!(
                        "Unsupported attachment kind for {id}"
                    )));
                }
                let Some(attachment) = store.get_attachment(id)? else {
                    return Err(StateError::InvalidInput(format!(
                        "Attachment not found in current workspace: {id}"
                    )));
                };
                if attachment.kind != AttachmentKind::Image {
                    return Err(StateError::InvalidInput(format!(
                        "Unsupported attachment kind for {id}"
                    )));
                }
                resolved.push((
                    attachment.id,
                    attachment.storage_key,
                    attachment.content_type,
                ));
            }
            Ok(resolved)
        },
    )
    .map_err(|error| match error {
        StateError::InvalidInput(message) => message,
        other => format!("Failed to resolve workspace attachment: {other}"),
    })?;

    let mut total_bytes = 0usize;
    let mut resolved = Vec::with_capacity(records.len());
    for (id, storage_key, _content_type) in records {
        let Some(candidate_path) = safe_relative_storage_path(&workspace_state_root, &storage_key)
        else {
            return Err(format!("Invalid attachment storage key for {id}"));
        };
        let canonical_path = fs::canonicalize(&candidate_path)
            .map_err(|_| format!("Attachment file not found for {id}"))?;
        if !canonical_path.starts_with(&canonical_workspace_state_root) {
            return Err(format!("Attachment path escapes workspace state dir: {id}"));
        }
        let metadata = fs::metadata(&canonical_path)
            .map_err(|_| format!("Attachment file not found for {id}"))?;
        if !metadata.is_file() {
            return Err(format!("Attachment path is not a regular file: {id}"));
        }
        let file_len = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
        if file_len == 0 {
            return Err(format!("Attachment file is empty: {id}"));
        }
        if file_len > max_image_bytes {
            return Err(format!(
                "Attachment exceeds size limit ({}KB): {id}",
                file_len.div_ceil(1024)
            ));
        }
        let bytes = fs::read(&canonical_path)
            .map_err(|error| format!("Failed to read attachment {id}: {error}"))?;
        if bytes.is_empty() {
            return Err(format!("Attachment file is empty: {id}"));
        }
        if bytes.len() > max_image_bytes {
            return Err(format!(
                "Attachment exceeds size limit ({}KB): {id}",
                bytes.len().div_ceil(1024)
            ));
        }
        total_bytes = total_bytes.saturating_add(bytes.len());
        if total_bytes > max_total_bytes {
            return Err("Combined attachment images exceed total size limit".to_string());
        }
        let detected_mime = detect_attachment_image_mime(&bytes)
            .ok_or_else(|| format!("Unsupported or invalid image attachment: {id}"))?;
        resolved.push(ResolvedWorkspaceImageAttachment {
            id,
            bytes,
            mime_type: detected_mime.to_string(),
            file_path: canonical_path,
        });
    }

    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WorkspaceDb;
    use sha2::{Digest, Sha256};

    const SAMPLE_PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, b'I', b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, b'I',
        b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
    ];

    fn seed_attachment(state_dir: &Path, workspace: &Path, bytes: &[u8]) -> Attachment {
        let db = WorkspaceDb::open(state_dir.join("workspaces.db")).expect("workspaces db");
        let sha256 = hex::encode(Sha256::digest(bytes));
        let storage_key = format!("attachments/{}/{sha256}.png", &sha256[..2]);
        let path = workspace_state_path_in(state_dir, workspace, &storage_key);
        fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
        fs::write(&path, bytes).expect("write image");
        let workspace_id = derive_workspace_state_id(workspace);
        let connection = db.connect().expect("connect");
        AttachmentStore::new(&connection, &workspace_id)
            .create_or_get_image_attachment(CreateImageAttachment {
                task_id: None,
                filename: Some("shot.png".to_string()),
                content_type: "image/png".to_string(),
                size_bytes: bytes.len() as i64,
                width: 1,
                height: 1,
                sha256,
                storage_key,
                now: Some(1_700_000_000_000),
            })
            .expect("create attachment")
    }

    #[test]
    fn extract_ignores_fenced_and_inline_code_and_parses_query() {
        let text = "Look at `![inline](/api/attachments/skip-inline/raw)`\n```md\n![fenced](/api/attachments/skip-fenced/raw)\n```\nReal:\n![attachment 1](/api/attachments/att-1/raw?workspace=%2Ftmp%2Fproj)\n![attachment 2](/api/attachments/att-2/raw)";
        let refs = extract_prompt_attachment_references(text).expect("extract");
        assert_eq!(
            refs,
            vec![
                PromptAttachmentReference {
                    id: "att-1".to_string(),
                    workspace: Some("/tmp/proj".to_string()),
                },
                PromptAttachmentReference {
                    id: "att-2".to_string(),
                    workspace: None,
                },
            ]
        );
    }

    #[test]
    fn resolve_workspace_attachments_loads_current_workspace_and_rejects_cross_workspace() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_dir = dir.path().join("state");
        let ws_a = dir.path().join("ws-a");
        let ws_b = dir.path().join("ws-b");
        fs::create_dir_all(&ws_a).expect("ws_a");
        fs::create_dir_all(&ws_b).expect("ws_b");
        let att_a = seed_attachment(&state_dir, &ws_a, SAMPLE_PNG);
        let att_b = seed_attachment(&state_dir, &ws_b, SAMPLE_PNG);

        let encoded_ws_a = url::form_urlencoded::byte_serialize(ws_a.to_string_lossy().as_bytes())
            .collect::<String>();
        let ok_text = format!(
            "Check this\n\n![attachment 1](/api/attachments/{}/raw?workspace={})",
            att_a.id, encoded_ws_a
        );
        let resolved = resolve_workspace_image_attachments_from_text(
            &state_dir,
            &ws_a,
            &ok_text,
            25 * 1024 * 1024,
            50 * 1024 * 1024,
        )
        .expect("resolve current workspace attachment");
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].id, att_a.id);
        assert_eq!(resolved[0].mime_type, "image/png");
        assert_eq!(resolved[0].bytes, SAMPLE_PNG);

        // Cross-workspace query param must fail.
        let encoded_ws_b = url::form_urlencoded::byte_serialize(ws_b.to_string_lossy().as_bytes())
            .collect::<String>();
        let cross_query = format!(
            "![attachment 1](/api/attachments/{}/raw?workspace={})",
            att_b.id, encoded_ws_b
        );
        let err = resolve_workspace_image_attachments_from_text(
            &state_dir,
            &ws_a,
            &cross_query,
            25 * 1024 * 1024,
            50 * 1024 * 1024,
        )
        .expect_err("cross-workspace query must be rejected");
        assert!(err.contains("Cross-workspace"), "unexpected error: {err}");

        // Attachment belonging to ws_b without workspace query param must still be isolated.
        let cross_id_only = format!("![attachment 1](/api/attachments/{}/raw)", att_b.id);
        let err = resolve_workspace_image_attachments_from_text(
            &state_dir,
            &ws_a,
            &cross_id_only,
            25 * 1024 * 1024,
            50 * 1024 * 1024,
        )
        .expect_err("other workspace attachment id must not resolve");
        assert!(err.contains("not found"), "unexpected error: {err}");

        // Plain text without attachment links succeeds even when workspaces.db is absent.
        let empty_state = dir.path().join("no-db");
        let empty = resolve_workspace_image_attachments_from_text(
            &empty_state,
            &ws_a,
            "plain text only",
            25 * 1024 * 1024,
            50 * 1024 * 1024,
        )
        .expect("plain text returns empty");
        assert!(empty.is_empty());
        assert!(!empty_state.join("workspaces.db").exists());
    }
}
