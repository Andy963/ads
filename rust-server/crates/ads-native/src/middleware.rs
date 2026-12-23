use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use serde_json::Value;

use crate::tools::find_security_violation;

pub type MiddlewareFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MiddlewareChannel {
    Web,
}

#[derive(Debug, Clone)]
pub struct TurnContext {
    pub turn_id: String,
    pub session_id: String,
    pub workspace_root: PathBuf,
    pub channel: MiddlewareChannel,
    pub prompt: String,
    pub original_prompt: Option<String>,
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct MiddlewareItem {
    pub item_type: String,
    pub id: String,
    pub command: String,
    pub status: String,
    pub exit_code: Option<i32>,
    pub aggregated_output: String,
}

impl MiddlewareItem {
    pub fn command(
        id: impl Into<String>,
        command: impl Into<String>,
        status: impl Into<String>,
        exit_code: Option<i32>,
        aggregated_output: impl Into<String>,
    ) -> Self {
        Self {
            item_type: "command_execution".to_string(),
            id: id.into(),
            command: command.into(),
            status: status.into(),
            exit_code,
            aggregated_output: aggregated_output.into(),
        }
    }
}

pub trait AdsMiddleware: Send + Sync {
    fn name(&self) -> &str;

    fn on_before_input<'a>(
        &'a self,
        _ctx: &'a mut TurnContext,
    ) -> MiddlewareFuture<'a, Option<String>> {
        Box::pin(async { None })
    }

    fn on_turn_start<'a>(&'a self, _ctx: &'a TurnContext) -> MiddlewareFuture<'a, ()> {
        Box::pin(async {})
    }

    fn on_item_start<'a>(
        &'a self,
        _ctx: &'a TurnContext,
        _item: &'a MiddlewareItem,
    ) -> MiddlewareFuture<'a, Option<String>> {
        Box::pin(async { None })
    }

    fn on_item_end<'a>(
        &'a self,
        _ctx: &'a TurnContext,
        _item: &'a MiddlewareItem,
        _output: &'a str,
    ) -> MiddlewareFuture<'a, Option<String>> {
        Box::pin(async { None })
    }

    fn on_after_output<'a>(
        &'a self,
        _ctx: &'a TurnContext,
        _assistant_reply: &'a str,
    ) -> MiddlewareFuture<'a, ()> {
        Box::pin(async {})
    }

    fn on_turn_error<'a>(
        &'a self,
        _ctx: &'a TurnContext,
        _error: &'a str,
    ) -> MiddlewareFuture<'a, ()> {
        Box::pin(async {})
    }
}

#[derive(Clone, Default)]
pub struct MiddlewarePipeline {
    middlewares: Vec<Arc<dyn AdsMiddleware>>,
}

impl MiddlewarePipeline {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(mut self, middleware: Arc<dyn AdsMiddleware>) -> Self {
        self.middlewares.push(middleware);
        self
    }

    pub fn core() -> Self {
        let pipeline = Self::new()
            .with(Arc::new(GlobalRulesMiddleware::new()))
            .with(Arc::new(ContextArtifactMiddleware::new()));
        match crate::cfmem::CfMemClient::from_env() {
            Some(client) => pipeline.with(Arc::new(crate::cfmem::CfMemMiddleware::new(client))),
            None => pipeline,
        }
    }

    pub async fn execute_before_input(&self, ctx: &mut TurnContext) -> String {
        let mut prompt = ctx.prompt.clone();
        for middleware in &self.middlewares {
            let mut current = TurnContext {
                prompt: prompt.clone(),
                ..ctx.clone()
            };
            if let Some(modified) = middleware.on_before_input(&mut current).await {
                prompt = modified;
            }
        }
        ctx.prompt = prompt.clone();
        prompt
    }

    pub async fn execute_turn_start(&self, ctx: &TurnContext) {
        for middleware in &self.middlewares {
            let _ = middleware.on_turn_start(ctx).await;
        }
    }

    pub async fn execute_item_start(
        &self,
        ctx: &TurnContext,
        item: &MiddlewareItem,
    ) -> Option<String> {
        for middleware in &self.middlewares {
            if let Some(reason) = middleware.on_item_start(ctx, item).await {
                return Some(reason);
            }
        }
        None
    }

    pub async fn execute_item_end(
        &self,
        ctx: &TurnContext,
        item: &MiddlewareItem,
        output: &str,
    ) -> Option<String> {
        let mut modified = None;
        for middleware in &self.middlewares {
            if let Some(value) = middleware.on_item_end(ctx, item, output).await {
                modified = Some(value);
            }
        }
        modified
    }

    pub async fn execute_after_output(&self, ctx: &TurnContext, assistant_reply: &str) {
        for middleware in &self.middlewares {
            let _ = middleware.on_after_output(ctx, assistant_reply).await;
        }
    }

    pub async fn execute_turn_error(&self, ctx: &TurnContext, error: &str) {
        for middleware in &self.middlewares {
            let _ = middleware.on_turn_error(ctx, error).await;
        }
    }
}

pub struct GlobalRulesMiddleware;

impl GlobalRulesMiddleware {
    pub fn new() -> Self {
        Self
    }
}

impl Default for GlobalRulesMiddleware {
    fn default() -> Self {
        Self::new()
    }
}

impl AdsMiddleware for GlobalRulesMiddleware {
    fn name(&self) -> &str {
        "securityGuardrails"
    }

    fn on_item_start<'a>(
        &'a self,
        _ctx: &'a TurnContext,
        item: &'a MiddlewareItem,
    ) -> MiddlewareFuture<'a, Option<String>> {
        Box::pin(async move {
            if item.item_type != "command_execution" {
                return None;
            }
            let command = item.command.trim();
            find_security_violation(command)
                .map(|violation| format!("Command blocked by security rule: {violation}"))
        })
    }
}

pub struct ContextArtifactMiddleware {
    max_output_bytes: usize,
    artifacts_dir: Option<PathBuf>,
}

impl ContextArtifactMiddleware {
    pub fn new() -> Self {
        Self {
            max_output_bytes: 50 * 1024,
            artifacts_dir: None,
        }
    }

    pub fn with_max_output_bytes(mut self, max_output_bytes: usize) -> Self {
        self.max_output_bytes = max_output_bytes;
        self
    }

    pub fn with_artifacts_dir(mut self, artifacts_dir: PathBuf) -> Self {
        self.artifacts_dir = Some(artifacts_dir);
        self
    }
}

impl Default for ContextArtifactMiddleware {
    fn default() -> Self {
        Self::new()
    }
}

impl AdsMiddleware for ContextArtifactMiddleware {
    fn name(&self) -> &str {
        "contextArtifact"
    }

    fn on_item_end<'a>(
        &'a self,
        ctx: &'a TurnContext,
        item: &'a MiddlewareItem,
        _output: &'a str,
    ) -> MiddlewareFuture<'a, Option<String>> {
        Box::pin(async move {
            let raw_output = if item.item_type == "command_execution" {
                item.aggregated_output.as_str()
            } else {
                ""
            };
            if raw_output.is_empty() || raw_output.len() <= self.max_output_bytes {
                return None;
            }
            let base_dir = self.artifacts_dir.clone().unwrap_or_else(|| {
                let root = if ctx.workspace_root.as_os_str().is_empty() {
                    std::env::temp_dir()
                } else {
                    ctx.workspace_root.clone()
                };
                root.join(".ads").join("artifacts")
            });
            let _ = create_private_dir(&base_dir);
            let artifact_id = format!(
                "artifact-{}-{}.txt",
                ads_contract::time::now_unix_millis(),
                &uuid::Uuid::new_v4().simple().to_string()[..8]
            );
            let artifact_path = base_dir.join(artifact_id);
            if write_private_file(&artifact_path, raw_output.as_bytes()).is_err() {
                return None;
            }
            let raw_line_count = raw_output.split('\n').count();
            let raw_utf16_len = raw_output.encode_utf16().count();
            let sanitized = ads_contract::text_sanitize::strip_inline_image_data_urls(raw_output);
            Some(format_truncated_artifact_preview(
                sanitized.as_ref(),
                raw_utf16_len,
                raw_line_count,
                &artifact_path,
                self.max_output_bytes,
            ))
        })
    }
}

const ARTIFACT_PREVIEW_LINES_PER_SIDE: usize = 20;
const ARTIFACT_PREVIEW_MIN_SIDE_BYTES: usize = 256;
const ARTIFACT_PREVIEW_MAX_SIDE_BYTES: usize = 4_096;

fn format_truncated_artifact_preview(
    sanitized: &str,
    raw_utf16_len: usize,
    raw_line_count: usize,
    artifact_path: &Path,
    max_output_bytes: usize,
) -> String {
    let notice = format!(
        "... [Output truncated: {raw_utf16_len} characters / {raw_line_count} lines saved to artifact: {}] ...",
        artifact_path.display()
    );
    let side_budget = (max_output_bytes / 4)
        .min(ARTIFACT_PREVIEW_MAX_SIDE_BYTES)
        .max(ARTIFACT_PREVIEW_MIN_SIDE_BYTES.min(max_output_bytes.max(1)));
    let lines: Vec<&str> = sanitized.split('\n').collect();

    if lines.len() > ARTIFACT_PREVIEW_LINES_PER_SIDE * 2 {
        let head_joined = lines[..ARTIFACT_PREVIEW_LINES_PER_SIDE].join("\n");
        let tail_joined = lines[lines.len() - ARTIFACT_PREVIEW_LINES_PER_SIDE..].join("\n");
        let head = take_utf8_prefix(&head_joined, side_budget);
        let tail = take_utf8_suffix(&tail_joined, side_budget);
        return format!("{head}\n\n{notice}\n\n{tail}");
    }

    // With <= 40 lines, avoid slicing overlapping head/tail line windows. If the sanitized
    // text already fits within the two-side preview budget, emit it once without a duplicate tail;
    // otherwise slice disjoint UTF-8 prefix/suffix excerpts.
    if sanitized.len() <= side_budget.saturating_mul(2) {
        return format!("{sanitized}\n\n{notice}");
    }
    let head = take_utf8_prefix(sanitized, side_budget);
    let remainder = &sanitized[head.len()..];
    let tail = take_utf8_suffix(remainder, side_budget);
    if tail.is_empty() {
        format!("{head}\n\n{notice}")
    } else {
        format!("{head}\n\n{notice}\n\n{tail}")
    }
}

fn take_utf8_prefix(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn take_utf8_suffix(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = text.len().saturating_sub(max_bytes);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_private_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    fs::write(path, contents)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn context(root: &Path) -> TurnContext {
        TurnContext {
            turn_id: "turn-1".to_string(),
            session_id: "session-1".to_string(),
            workspace_root: root.to_path_buf(),
            channel: MiddlewareChannel::Web,
            prompt: "hello".to_string(),
            original_prompt: Some("hello".to_string()),
            metadata: None,
        }
    }

    #[tokio::test]
    async fn global_rules_block_commands_that_touch_ads_state() {
        let directory = tempdir().expect("temp dir");
        let ctx = context(directory.path());
        let pipeline = MiddlewarePipeline::new().with(Arc::new(GlobalRulesMiddleware::new()));
        let item = MiddlewareItem::command("call-1", "rm -f state.db", "in_progress", None, "");
        let reason = pipeline.execute_item_start(&ctx, &item).await;
        assert_eq!(
            reason.as_deref(),
            Some("Command blocked by security rule: rm -f state.db")
        );
    }

    #[tokio::test]
    async fn context_artifacts_replace_large_command_outputs() {
        let directory = tempdir().expect("temp dir");
        let ctx = context(directory.path());
        let pipeline = MiddlewarePipeline::new().with(Arc::new(ContextArtifactMiddleware::new()));
        let output = (0..8_000)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let item = MiddlewareItem::command("call-1", "print", "completed", Some(0), output.clone());
        let modified = pipeline
            .execute_item_end(&ctx, &item, "provider output")
            .await
            .expect("artifact output");
        assert!(modified.contains("Output truncated:"));
        assert!(modified.contains("saved to artifact:"));
        assert!(modified.starts_with("line 0\n"));
        assert!(modified.ends_with("line 7999"));
        let artifacts = directory.path().join(".ads").join("artifacts");
        let files = fs::read_dir(&artifacts)
            .expect("artifacts dir")
            .collect::<Result<Vec<_>, _>>()
            .expect("artifact entries");
        assert_eq!(files.len(), 1);
        let saved = fs::read_to_string(files[0].path()).expect("artifact");
        assert_eq!(saved, output);
    }

    #[tokio::test]
    async fn small_outputs_pass_through_unchanged() {
        let directory = tempdir().expect("temp dir");
        let ctx = context(directory.path());
        let pipeline = MiddlewarePipeline::new().with(Arc::new(ContextArtifactMiddleware::new()));
        let item = MiddlewareItem::command("call-1", "print", "completed", Some(0), "small");
        assert!(
            pipeline
                .execute_item_end(&ctx, &item, "provider output")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn single_line_and_short_line_oversized_outputs_never_duplicate_and_strip_inline_images()
    {
        let directory = tempdir().expect("temp dir");
        let ctx = context(directory.path());
        let middleware = ContextArtifactMiddleware::new().with_max_output_bytes(2_048);
        let pipeline = MiddlewarePipeline::new().with(Arc::new(middleware));

        // 1. Single-line oversized plain output produces disjoint prefix/suffix excerpts.
        let single_line = format!("START-{}-END", "X".repeat(6_000));
        let single_item = MiddlewareItem::command(
            "call-single",
            "dump",
            "completed",
            Some(0),
            single_line.clone(),
        );
        let modified_single = pipeline
            .execute_item_end(&ctx, &single_item, "provider output")
            .await
            .expect("single-line artifact preview");
        assert!(modified_single.starts_with("START-"));
        assert!(modified_single.ends_with("-END"));
        assert!(modified_single.contains("Output truncated:"));
        assert!(
            modified_single.len() < single_line.len(),
            "single-line preview must be strictly shorter than raw output: {} >= {}",
            modified_single.len(),
            single_line.len()
        );
        assert_eq!(modified_single.matches("START-").count(), 1);
        assert_eq!(modified_single.matches("-END").count(), 1);

        // 2. Short-line-count (<= 40 lines) oversized output never duplicates overlapping lines.
        let ten_lines = (0..10)
            .map(|idx| format!("MARKER_{idx:02}:{}", "Y".repeat(400)))
            .collect::<Vec<_>>()
            .join("\n");
        let ten_item = MiddlewareItem::command("call-ten", "dump", "completed", Some(0), ten_lines);
        let modified_ten = pipeline
            .execute_item_end(&ctx, &ten_item, "provider output")
            .await
            .expect("ten-line artifact preview");
        for idx in 0..10 {
            let marker = format!("MARKER_{idx:02}:");
            assert!(
                modified_ten.matches(&marker).count() <= 1,
                "line marker {marker} duplicated in preview: {modified_ten}"
            );
        }

        // 3. Single-line oversized data:image output strips base64 in preview without duplicating it
        //    while preserving full raw bytes in the saved artifact file.
        let b64 = "A".repeat(4_000);
        let img_output = format!("Captured image: data:image/png;base64,{b64}");
        let img_item = MiddlewareItem::command(
            "call-img",
            "screenshot",
            "completed",
            Some(0),
            img_output.clone(),
        );
        let modified_img = pipeline
            .execute_item_end(&ctx, &img_item, "provider output")
            .await
            .expect("image artifact preview");
        assert!(modified_img.contains("[omitted data:image/png base64, ~3000 bytes]"));
        assert_eq!(
            modified_img.matches("Captured image:").count(),
            1,
            "sanitized single line must not be repeated in tail: {modified_img}"
        );
        assert!(!modified_img.contains(&"A".repeat(64)));
    }
}
