use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use ads_state::{
    ContextHandoffWatermark, IndexedHistoryEntry, assistant_phase_client_message_id,
    history_client_message_id, is_intermediate_assistant_history_kind,
    parse_prompt_execution_metadata,
};
use serde_json::Value;
use sha1::{Digest, Sha1};
use uuid::Uuid;

pub const CONTEXT_HANDOFF_TOKEN_CAP_ENV: &str = "ADS_CONTEXT_HANDOFF_TOKEN_CAP";
pub const DEFAULT_HANDOFF_TOKEN_CAP: usize = 16_000;
pub const MIN_HANDOFF_TOKEN_CAP: usize = 1_024;
pub const MAX_HANDOFF_TOKEN_CAP: usize = 64_000;
pub const HANDOFF_MAX_BYTES: usize = MAX_HANDOFF_TOKEN_CAP * BYTES_PER_TOKEN_ESTIMATE;
pub const HANDOFF_SNAPSHOTS_DIR_NAME: &str = "handoff-snapshots";
pub const HANDOFF_SNAPSHOT_MAX_BYTES: usize = 256 * 1024;

pub const HANDOFF_ENVELOPE_OPEN_PREFIX: &str = "<ads_context_handoff";
pub const HANDOFF_ENVELOPE_CLOSE: &str = "</ads_context_handoff>";

const BYTES_PER_TOKEN_ESTIMATE: usize = 4;
const IMAGE_TOKEN_ALLOWANCE: usize = 8_192;
const MIN_WINDOW_HEADROOM_TOKENS: usize = 16_000;
const ENVELOPE_OVERHEAD_BYTES: usize = 320;
const MAX_P1_GOAL_BYTES: usize = 4_096;
const MAX_ERROR_FACT_CHARS: usize = 400;
const MAX_SUBAGENT_FACT_CHARS: usize = 600;
const MAX_COMMAND_FACT_CHARS: usize = 500;
const MAX_GENERIC_STATUS_CHARS: usize = 300;
const P3_RESERVE_NUMERATOR: usize = 1;
const P3_RESERVE_DENOMINATOR: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextHandoffMode {
    Full,
    Delta,
}

impl ContextHandoffMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Delta => "delta",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextHandoffDecision {
    None,
    Full,
    Delta { after_history_id: i64 },
}

#[derive(Debug, Clone)]
pub struct ContextHandoffBuildInput<'a> {
    pub decision: ContextHandoffDecision,
    pub entries: &'a [IndexedHistoryEntry],
    pub current_client_message_id: &'a str,
    pub current_user_text: &'a str,
    pub current_image_count: usize,
    pub target_runtime_id: &'a str,
    pub token_cap: usize,
    pub target_context_window: Option<u64>,
    pub omitted_snapshot_path: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextHandoffPlan {
    pub mode: ContextHandoffMode,
    pub rendered: String,
    pub included_entries: usize,
    pub omitted_entries: usize,
    pub estimated_tokens: usize,
    pub highest_history_id: Option<i64>,
}

pub fn resolve_handoff_token_cap() -> usize {
    std::env::var(CONTEXT_HANDOFF_TOKEN_CAP_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .map(|value| value.clamp(MIN_HANDOFF_TOKEN_CAP, MAX_HANDOFF_TOKEN_CAP))
        .unwrap_or(DEFAULT_HANDOFF_TOKEN_CAP)
}

/// Estimates token count conservatively (~4 UTF-8 bytes per token).
pub fn estimate_handoff_tokens(text: &str) -> usize {
    text.len().div_ceil(BYTES_PER_TOKEN_ESTIMATE)
}

/// Decides whether the upcoming turn requires no handoff, a full budgeted handoff, or an
/// incremental delta handoff since the runtime session's last consumed `history_entries.id`.
pub fn decide_handoff_mode(
    is_fresh_session: bool,
    active_session_id: Option<&str>,
    watermark: Option<&ContextHandoffWatermark>,
    prior_entries: &[IndexedHistoryEntry],
    current_client_message_id: &str,
    target_agent_id: &str,
) -> ContextHandoffDecision {
    let candidates: Vec<&IndexedHistoryEntry> = prior_entries
        .iter()
        .filter(|item| !belongs_to_current_turn(item, current_client_message_id))
        .collect();
    let Some(latest_prior_id) = candidates.last().map(|item| item.id) else {
        return ContextHandoffDecision::None;
    };

    if is_fresh_session {
        return ContextHandoffDecision::Full;
    }

    if let Some(wm) = watermark
        && active_session_id.is_some_and(|sid| {
            let trimmed = sid.trim();
            !trimmed.is_empty() && trimmed == wm.session_id.trim()
        })
    {
        if wm.last_seen_history_id >= latest_prior_id {
            return ContextHandoffDecision::None;
        }
        return ContextHandoffDecision::Delta {
            after_history_id: wm.last_seen_history_id,
        };
    }

    // Pre-upgrade resumed session without a watermark yet: inspect attributed user turns so
    // existing single-runtime sessions do not receive redundant full dumps, while still
    // injecting a Delta if a different runtime executed turns after `target_agent_id`'s last turn.
    let target_norm = normalize_agent_id(target_agent_id);
    if target_norm.is_empty() {
        return ContextHandoffDecision::None;
    }

    let mut last_own_user_idx: Option<usize> = None;
    let mut saw_other_after_own = false;
    for (idx, item) in candidates.iter().enumerate() {
        if item.entry.role != "user" {
            continue;
        }
        let turn_agent = attributed_agent_id(item.entry.kind.as_deref());
        if let Some(agent) = turn_agent {
            if agent == target_norm {
                last_own_user_idx = Some(idx);
                saw_other_after_own = false;
            } else if last_own_user_idx.is_some() {
                saw_other_after_own = true;
            }
        }
    }

    if let Some(own_idx) = last_own_user_idx
        && saw_other_after_own
    {
        // End of `target_agent_id`'s last turn is the entry immediately preceding the next user row.
        let mut own_turn_end_id = candidates[own_idx].id;
        for item in &candidates[(own_idx + 1)..] {
            if item.entry.role == "user" {
                break;
            }
            own_turn_end_id = item.id;
        }
        if own_turn_end_id < latest_prior_id {
            return ContextHandoffDecision::Delta {
                after_history_id: own_turn_end_id,
            };
        }
    }

    ContextHandoffDecision::None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HandoffTier {
    P1Goal,
    P2Prose,
    P3Fact,
}

#[derive(Debug, Clone)]
struct RenderedCandidate {
    id: i64,
    tier: HandoffTier,
    text: String,
}

/// Builds a priority-tiered, token-budgeted handoff envelope for ACP and Native runtimes.
///
/// Priority order:
/// - **P0**: Current user prompt & attachments (protected; never truncated by handoff).
/// - **P1**: Initial user goal of the lane (on `Full` handoffs, capped individually).
/// - **P2**: Recent user/assistant prose (including partial interrupted phases and error notices).
/// - **P3**: Compact execution facts (subagent verdicts/summaries and command outcomes).
pub fn build_context_handoff(input: &ContextHandoffBuildInput<'_>) -> Option<ContextHandoffPlan> {
    let (mode, min_id_exclusive) = match input.decision {
        ContextHandoffDecision::None => return None,
        ContextHandoffDecision::Full => (ContextHandoffMode::Full, None),
        ContextHandoffDecision::Delta { after_history_id } => {
            (ContextHandoffMode::Delta, Some(after_history_id))
        }
    };

    let raw_candidates = collect_rendered_candidates(
        input.entries,
        input.current_client_message_id,
        min_id_exclusive,
        mode == ContextHandoffMode::Full,
    );
    if raw_candidates.is_empty() {
        return None;
    }
    let highest_history_id = raw_candidates.last().map(|c| c.id);

    let effective_body_budget = compute_body_byte_budget(
        input.token_cap,
        input.target_context_window,
        input.current_user_text,
        input.current_image_count,
        input.omitted_snapshot_path,
    );
    if effective_body_budget < 128 {
        return None;
    }

    let mut selected_ids: HashSet<i64> = HashSet::new();
    let mut overrides: Vec<(i64, String)> = Vec::new();
    let mut used_bytes = 0usize;

    // 1. Pack P1 (initial lane goal on Full handoffs), capped so it cannot crowd out recent turns.
    if let Some(p1) = raw_candidates
        .iter()
        .find(|c| c.tier == HandoffTier::P1Goal)
    {
        let p1_cap = (effective_body_budget / 2)
            .min(MAX_P1_GOAL_BYTES)
            .min(effective_body_budget.saturating_sub(1));
        let fitted = truncate_bytes_with_marker(&p1.text, p1_cap);
        let cost = fitted.len() + 1;
        if cost <= effective_body_budget {
            used_bytes += cost;
            selected_ids.insert(p1.id);
            if fitted != p1.text {
                overrides.push((p1.id, fitted));
            }
        }
    }

    let p2_candidates: Vec<&RenderedCandidate> = raw_candidates
        .iter()
        .filter(|c| c.tier == HandoffTier::P2Prose)
        .collect();
    let p3_candidates: Vec<&RenderedCandidate> = raw_candidates
        .iter()
        .filter(|c| c.tier == HandoffTier::P3Fact)
        .collect();

    let remaining_after_p1 = effective_body_budget.saturating_sub(used_bytes);
    let total_p3_bytes: usize = p3_candidates.iter().map(|c| c.text.len() + 1).sum();
    let p3_reserve = if p3_candidates.is_empty() {
        0
    } else {
        (remaining_after_p1 * P3_RESERVE_NUMERATOR / P3_RESERVE_DENOMINATOR).min(total_p3_bytes)
    };
    let p2_initial_limit = effective_body_budget.saturating_sub(p3_reserve);

    // 2. Pack P2 from newest to oldest within initial budget (ensuring at least the newest P2
    //    entry fits via clean truncation if it alone exceeds the budget).
    let mut picked_any_p2 = false;
    for candidate in p2_candidates.iter().rev() {
        let cost = candidate.text.len() + 1;
        if used_bytes + cost <= p2_initial_limit {
            used_bytes += cost;
            selected_ids.insert(candidate.id);
            picked_any_p2 = true;
        } else if !picked_any_p2 {
            let avail = p2_initial_limit.saturating_sub(used_bytes);
            if avail >= 64 {
                let fitted = truncate_bytes_with_marker(&candidate.text, avail.saturating_sub(1));
                used_bytes += fitted.len() + 1;
                selected_ids.insert(candidate.id);
                overrides.push((candidate.id, fitted));
            }
            break;
        } else {
            break;
        }
    }

    // 3. Pack P3 (subagent outcomes and command facts) from newest to oldest.
    for candidate in p3_candidates.iter().rev() {
        let cost = candidate.text.len() + 1;
        if used_bytes + cost <= effective_body_budget {
            used_bytes += cost;
            selected_ids.insert(candidate.id);
        }
    }

    // 4. Reclaim any unused P3 reserve for older unselected P2 entries (newest to oldest).
    for candidate in p2_candidates.iter().rev() {
        if selected_ids.contains(&candidate.id) {
            continue;
        }
        let cost = candidate.text.len() + 1;
        if used_bytes + cost <= effective_body_budget {
            used_bytes += cost;
            selected_ids.insert(candidate.id);
        } else {
            break;
        }
    }

    if selected_ids.is_empty() {
        return None;
    }

    // Restore chronological order (`id ASC`) and emit accurate per-gap omission markers.
    let mut lines: Vec<String> = Vec::with_capacity(selected_ids.len() + 2);
    let mut total_omitted = 0usize;
    let mut gap_omitted = 0usize;

    for candidate in &raw_candidates {
        if !selected_ids.contains(&candidate.id) {
            total_omitted += 1;
            gap_omitted += 1;
            continue;
        }
        if gap_omitted > 0 {
            lines.push(format!(
                "... [{gap_omitted} earlier entries omitted for budget] ..."
            ));
            gap_omitted = 0;
        }
        let text = overrides
            .iter()
            .find(|(id, _)| *id == candidate.id)
            .map(|(_, text)| text.clone())
            .unwrap_or_else(|| candidate.text.clone());
        lines.push(text);
    }
    if gap_omitted > 0 {
        lines.push(format!(
            "... [{gap_omitted} entries omitted for budget] ..."
        ));
    }
    let omitted_entries = total_omitted;

    let header = match mode {
        ContextHandoffMode::Full => format!(
            "{HANDOFF_ENVELOPE_OPEN_PREFIX} mode=\"full\" target=\"{}\">\n[Context Handoff: prior conversation in this project lane]",
            sanitize_attr(input.target_runtime_id)
        ),
        ContextHandoffMode::Delta => format!(
            "{HANDOFF_ENVELOPE_OPEN_PREFIX} mode=\"delta\" target=\"{}\">\n[Context Delta: updates in this project lane since your last turn]",
            sanitize_attr(input.target_runtime_id)
        ),
    };

    let mut body = lines.join("\n");
    if omitted_entries > 0
        && let Some(snapshot_path) = input
            .omitted_snapshot_path
            .map(str::trim)
            .filter(|p| !p.is_empty())
    {
        body.push_str(&format!(
            "\n[Note: {omitted_entries} earlier entries were omitted for budget. Read {snapshot_path} if earlier details are needed.]"
        ));
    }

    let rendered = format!("{header}\n{body}\n{HANDOFF_ENVELOPE_CLOSE}");
    let estimated_tokens = estimate_handoff_tokens(&rendered);

    Some(ContextHandoffPlan {
        mode,
        rendered,
        included_entries: selected_ids.len(),
        omitted_entries,
        estimated_tokens,
        highest_history_id,
    })
}

/// Builds a budgeted handoff envelope and, when entries are omitted and `state_dir` is provided,
/// atomically writes a sanitized read-only snapshot file on disk and references its path in the
/// envelope footer. Degrades gracefully without referencing a broken path if writing fails.
pub fn build_context_handoff_with_snapshot(
    input: &ContextHandoffBuildInput<'_>,
    state_dir: Option<&Path>,
    history_key: &str,
) -> (Option<ContextHandoffPlan>, Option<PathBuf>) {
    let initial = build_context_handoff(input);
    let Some(plan) = initial else {
        return (None, None);
    };
    if plan.omitted_entries == 0 {
        return (Some(plan), None);
    }
    let Some(dir) = state_dir else {
        return (Some(plan), None);
    };
    let Ok(snapshot_path) = write_omitted_history_snapshot(
        dir,
        history_key,
        input.entries,
        input.current_client_message_id,
    ) else {
        return (Some(plan), None);
    };
    let snapshot_display = snapshot_path.to_string_lossy().to_string();
    let mut with_snapshot = input.clone();
    with_snapshot.omitted_snapshot_path = Some(snapshot_display.as_str());
    match build_context_handoff(&with_snapshot) {
        Some(updated_plan) => (Some(updated_plan), Some(snapshot_path)),
        None => {
            let _ = fs::remove_file(&snapshot_path);
            (Some(plan), None)
        }
    }
}

/// Deterministic per-lane snapshot file path under `<state_dir>/handoff-snapshots/`.
pub fn handoff_snapshot_path(state_dir: &Path, history_key: &str) -> PathBuf {
    let mut hasher = Sha1::new();
    hasher.update(history_key.as_bytes());
    let digest = format!("{:x}", hasher.finalize());
    state_dir
        .join(HANDOFF_SNAPSHOTS_DIR_NAME)
        .join(format!("lane-{digest}.md"))
}

/// Removes persisted omitted-history snapshot files for any cleared lane history keys.
pub fn cleanup_lane_handoff_snapshots(state_dir: &Path, history_keys: &[String]) {
    for key in history_keys {
        if key.trim().is_empty() {
            continue;
        }
        let path = handoff_snapshot_path(state_dir, key);
        let _ = fs::remove_file(path);
    }
}

/// Writes a sanitized, bounded Markdown transcript snapshot for prior lane entries using an
/// atomic temp-file + rename and restrictive Unix permissions (`0o700` dir, `0o600` file).
pub fn write_omitted_history_snapshot(
    state_dir: &Path,
    history_key: &str,
    entries: &[IndexedHistoryEntry],
    current_client_message_id: &str,
) -> std::io::Result<PathBuf> {
    let target_path = handoff_snapshot_path(state_dir, history_key);
    let snapshots_dir = target_path
        .parent()
        .ok_or_else(|| std::io::Error::other("snapshot path missing parent directory"))?;
    fs::create_dir_all(snapshots_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(snapshots_dir, fs::Permissions::from_mode(0o700));
    }

    let markdown = render_omitted_history_snapshot(entries, current_client_message_id);

    let file_name = target_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("lane.md");
    let tmp_path = snapshots_dir.join(format!(".{file_name}.tmp.{}", Uuid::new_v4()));

    let write_res = (|| -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(markdown.as_bytes())?;
        file.flush()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }
        fs::rename(&tmp_path, &target_path)?;
        Ok(())
    })();

    if let Err(error) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(error);
    }

    Ok(fs::canonicalize(&target_path).unwrap_or(target_path))
}

fn render_omitted_history_snapshot(
    entries: &[IndexedHistoryEntry],
    current_client_message_id: &str,
) -> String {
    let candidates = collect_rendered_candidates(entries, current_client_message_id, None, true);
    let header = "# ADS Context Handoff Snapshot (Read-Only)\n\n\
This file contains sanitized prior conversation entries for the current project lane.\n\n";
    let body_budget = HANDOFF_SNAPSHOT_MAX_BYTES.saturating_sub(header.len() + 128);

    let sanitized: Vec<(i64, HandoffTier, String)> = candidates
        .into_iter()
        .map(|c| (c.id, c.tier, sanitize_snapshot_text(&c.text)))
        .collect();

    let mut selected_ids: HashSet<i64> = HashSet::new();
    let mut used = 0usize;

    // Preserve initial user goal first when available (individually capped so a giant paste
    // cannot starve recent entries in the snapshot).
    let mut p1_override: Option<(i64, String)> = None;
    if let Some((id, _, text)) = sanitized
        .iter()
        .find(|(_, tier, _)| *tier == HandoffTier::P1Goal)
    {
        let p1_cap = (body_budget / 4).min(16 * 1024);
        let fitted = truncate_bytes_with_marker(text, p1_cap);
        let cost = fitted.len() + 2;
        if cost <= body_budget {
            used += cost;
            selected_ids.insert(*id);
            if fitted != *text {
                p1_override = Some((*id, fitted));
            }
        }
    }

    // Pack newest-to-oldest within the snapshot byte cap.
    for (id, _, text) in sanitized.iter().rev() {
        if selected_ids.contains(id) {
            continue;
        }
        let cost = text.len() + 2;
        if used + cost <= body_budget {
            used += cost;
            selected_ids.insert(*id);
        } else if selected_ids.is_empty() && body_budget >= 128 {
            selected_ids.insert(*id);
            break;
        } else {
            break;
        }
    }

    let mut out = String::with_capacity(header.len() + used + 64);
    out.push_str(header);
    let mut gap = 0usize;
    for (id, _, text) in &sanitized {
        if !selected_ids.contains(id) {
            gap += 1;
            continue;
        }
        if gap > 0 {
            out.push_str(&format!(
                "... [{gap} earlier entries omitted from snapshot cap] ...\n\n"
            ));
            gap = 0;
        }
        let source_text = p1_override
            .as_ref()
            .filter(|(oid, _)| oid == id)
            .map(|(_, fitted)| fitted.as_str())
            .unwrap_or(text.as_str());
        let entry_text = if source_text.len() > body_budget {
            truncate_bytes_with_marker(source_text, body_budget)
        } else {
            source_text.to_string()
        };
        out.push_str(&entry_text);
        out.push_str("\n\n");
    }
    if gap > 0 {
        out.push_str(&format!(
            "... [{gap} entries omitted from snapshot cap] ...\n"
        ));
    }
    out
}

fn sanitize_snapshot_text(raw: &str) -> String {
    let step1 = redact_pem_private_keys(raw);
    let step2 = ads_contract::text_sanitize::strip_inline_image_data_urls(&step1);
    let step3 = redact_bearer_tokens(&step2);
    redact_known_secret_prefixes(&step3)
}

fn redact_pem_private_keys(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(begin) = rest.find("-----BEGIN ") {
        let after_begin = &rest[begin..];
        let header_line_end = after_begin.find('\n').unwrap_or(after_begin.len());
        let header_line = &after_begin[..header_line_end];
        let Some(begin_line_end) = header_line.find("PRIVATE KEY-----") else {
            out.push_str(&rest[..(begin + "-----BEGIN ".len())]);
            rest = &rest[(begin + "-----BEGIN ".len())..];
            continue;
        };
        out.push_str(&rest[..begin]);
        let search_end_from = begin_line_end + "PRIVATE KEY-----".len();
        if let Some(end_rel) = after_begin[search_end_from..].find("-----END ")
            && let Some(final_dashes) = after_begin[(search_end_from + end_rel + 5)..].find("-----")
        {
            out.push_str("[REDACTED PRIVATE KEY]");
            let skip = search_end_from + end_rel + 5 + final_dashes + 5;
            rest = &after_begin[skip..];
        } else {
            out.push_str("[REDACTED PRIVATE KEY]");
            rest = "";
        }
    }
    out.push_str(rest);
    out
}

fn redact_bearer_tokens(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find("bearer ") {
        let start = cursor + rel;
        let token_start = start + "bearer ".len();
        let bytes = input.as_bytes();
        let mut end = token_start;
        while end < bytes.len()
            && !bytes[end].is_ascii_whitespace()
            && !matches!(bytes[end], b'"' | b'\'' | b',' | b';' | b')' | b']' | b'}')
        {
            end += 1;
        }
        if end.saturating_sub(token_start) >= 12 {
            out.push_str(&input[cursor..token_start]);
            out.push_str("[REDACTED]");
            cursor = end;
        } else {
            out.push_str(&input[cursor..token_start]);
            cursor = token_start;
        }
    }
    out.push_str(&input[cursor..]);
    out
}

fn redact_known_secret_prefixes(input: &str) -> String {
    const PREFIXES: &[&str] = &[
        "sk-ant-",
        "sk-proj-",
        "sk-",
        "github_pat_",
        "ghp_",
        "gho_",
        "AIza",
        "xoxb-",
        "xoxp-",
        "AKIA",
    ];
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        let mut matched: Option<usize> = None;
        let prev_is_token_char =
            cursor > 0 && (bytes[cursor - 1].is_ascii_alphanumeric() || bytes[cursor - 1] == b'_');
        if !prev_is_token_char {
            for prefix in PREFIXES {
                if input[cursor..].starts_with(prefix) {
                    let mut end = cursor + prefix.len();
                    while end < bytes.len()
                        && (bytes[end].is_ascii_alphanumeric()
                            || matches!(bytes[end], b'-' | b'_' | b'.'))
                    {
                        end += 1;
                    }
                    if end.saturating_sub(cursor + prefix.len()) >= 16 {
                        matched = Some(end);
                        break;
                    }
                }
            }
        }
        if let Some(end) = matched {
            out.push_str("[REDACTED_SECRET]");
            cursor = end;
        } else {
            let ch = input[cursor..].chars().next().unwrap();
            out.push(ch);
            cursor += ch.len_utf8();
        }
    }
    out
}

pub fn compose_prompt_with_handoff(
    user_text: &str,
    handoff: Option<&ContextHandoffPlan>,
) -> String {
    let Some(plan) = handoff else {
        return user_text.to_string();
    };
    if user_text.is_empty() {
        plan.rendered.clone()
    } else {
        format!("{user_text}\n\n{}", plan.rendered)
    }
}

/// Strips one or more leading or trailing `<ads_context_handoff ...>...</ads_context_handoff>`
/// envelopes so titles, previews, and backfilled UI transcripts contain only the actual user
/// message. Unclosed user-authored tags, non-delimiter prefixes, and inline prose mentioning the
/// tags are preserved unchanged.
pub fn strip_context_handoff_prefix(raw: &str) -> String {
    let mut text = raw.trim();
    loop {
        if let Some(after_leading) = strip_leading_handoff_envelope(text) {
            text = after_leading;
            continue;
        }
        if let Some(before_trailing) = strip_trailing_handoff_envelope(text) {
            text = before_trailing;
            continue;
        }
        break;
    }
    text.to_string()
}

fn strip_leading_handoff_envelope(text: &str) -> Option<&str> {
    if !starts_with_handoff_open_tag(text) {
        return None;
    }
    let open_end = text[HANDOFF_ENVELOPE_OPEN_PREFIX.len()..].find('>')?;
    let after_open = HANDOFF_ENVELOPE_OPEN_PREFIX.len() + open_end + 1;
    let close_rel = text[after_open..].find(HANDOFF_ENVELOPE_CLOSE)?;
    let after_close = after_open + close_rel + HANDOFF_ENVELOPE_CLOSE.len();
    Some(text[after_close..].trim())
}

fn strip_trailing_handoff_envelope(text: &str) -> Option<&str> {
    let before_close = text.strip_suffix(HANDOFF_ENVELOPE_CLOSE)?;
    let mut search_end = before_close.len();
    while let Some(open_idx) = before_close[..search_end].rfind(HANDOFF_ENVELOPE_OPEN_PREFIX) {
        let candidate = &before_close[open_idx..];
        if starts_with_handoff_open_tag(candidate)
            && (open_idx == 0 || before_close[..open_idx].ends_with('\n'))
            && let Some(open_end) = candidate[HANDOFF_ENVELOPE_OPEN_PREFIX.len()..].find('>')
        {
            let body = &candidate[(HANDOFF_ENVELOPE_OPEN_PREFIX.len() + open_end + 1)..];
            if body.contains(HANDOFF_ENVELOPE_CLOSE) {
                return None;
            }
            return Some(before_close[..open_idx].trim());
        }
        search_end = open_idx;
    }
    None
}

fn starts_with_handoff_open_tag(text: &str) -> bool {
    let Some(rest) = text.strip_prefix(HANDOFF_ENVELOPE_OPEN_PREFIX) else {
        return false;
    };
    rest.as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_whitespace() || *byte == b'>')
}

/// Neutralizes literal `<ads_context_handoff` / `</ads_context_handoff>` tags inside historical
/// message text so embedded snippets or discussions cannot prematurely close the outer envelope.
fn neutralize_handoff_tags(raw: &str) -> String {
    // `to_ascii_lowercase` maps ASCII bytes 1-to-1 and preserves all UTF-8 byte offsets identically.
    let lower = raw.to_ascii_lowercase();
    let mut out = String::with_capacity(raw.len());
    let mut cursor = 0usize;
    while cursor < raw.len() {
        let slice = &lower[cursor..];
        let next_open = slice.find("<ads_context_handoff");
        let next_close = slice.find("</ads_context_handoff>");
        let next = match (next_open, next_close) {
            (Some(a), Some(b)) if a <= b => Some((a, false)),
            (Some(_), Some(b)) => Some((b, true)),
            (Some(a), None) => Some((a, false)),
            (None, Some(b)) => Some((b, true)),
            (None, None) => None,
        };
        let Some((rel_idx, is_close)) = next else {
            out.push_str(&raw[cursor..]);
            break;
        };
        let idx = cursor + rel_idx;
        out.push_str(&raw[cursor..idx]);
        if is_close {
            out.push_str("&lt;/ads_context_handoff&gt;");
            cursor = idx + "</ads_context_handoff>".len();
        } else {
            out.push_str("&lt;ads_context_handoff");
            cursor = idx + "<ads_context_handoff".len();
        }
    }
    out
}

fn compute_body_byte_budget(
    token_cap: usize,
    target_context_window: Option<u64>,
    current_user_text: &str,
    current_image_count: usize,
    omitted_snapshot_path: Option<&str>,
) -> usize {
    let clamped_cap = token_cap.clamp(MIN_HANDOFF_TOKEN_CAP, MAX_HANDOFF_TOKEN_CAP);
    let mut allowed_tokens = clamped_cap;

    if let Some(window) = target_context_window.filter(|w| *w > 0) {
        let window_usize = usize::try_from(window).unwrap_or(usize::MAX);
        let headroom = (window_usize / 4).max(MIN_WINDOW_HEADROOM_TOKENS.min(window_usize / 2));
        let current_tokens = estimate_handoff_tokens(current_user_text)
            .saturating_add(current_image_count.saturating_mul(IMAGE_TOKEN_ALLOWANCE));
        let available_for_handoff = window_usize
            .saturating_sub(headroom)
            .saturating_sub(current_tokens);
        allowed_tokens = allowed_tokens.min(available_for_handoff);
    }

    let total_bytes = allowed_tokens
        .saturating_mul(BYTES_PER_TOKEN_ESTIMATE)
        .min(HANDOFF_MAX_BYTES);
    let snapshot_note_reserve = omitted_snapshot_path
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map_or(0, |p| p.len().saturating_add(140));
    total_bytes.saturating_sub(ENVELOPE_OVERHEAD_BYTES.saturating_add(snapshot_note_reserve))
}

fn collect_rendered_candidates(
    entries: &[IndexedHistoryEntry],
    current_client_message_id: &str,
    min_id_exclusive: Option<i64>,
    mark_first_user_as_p1: bool,
) -> Vec<RenderedCandidate> {
    let mut out = Vec::new();
    let mut current_agent: Option<String> = None;
    let mut saw_p1_user = false;

    for item in entries {
        if belongs_to_current_turn(item, current_client_message_id) {
            continue;
        }
        // Track runtime attribution across the entire slice even before `min_id_exclusive`
        // so delta entries inherit the active turn's runtime attribution accurately.
        if item.entry.role == "user" {
            current_agent = attributed_agent_id(item.entry.kind.as_deref());
        }
        if min_id_exclusive.is_some_and(|cutoff| item.id <= cutoff) {
            continue;
        }

        match item.entry.role.as_str() {
            "user" => {
                let cleaned = strip_context_handoff_prefix(&item.entry.text);
                let text = cleaned.trim();
                if text.is_empty() {
                    continue;
                }
                let meta = parse_prompt_execution_metadata(item.entry.kind.as_deref());
                let mut tags = Vec::new();
                if let Some(agent) = current_agent.as_deref() {
                    tags.push(format!("via {agent}"));
                }
                if let Some(outcome) = meta
                    .turn_outcome
                    .as_deref()
                    .filter(|v| *v == "failed" || *v == "stopped")
                {
                    tags.push(format!("outcome={outcome}"));
                }
                let prefix = if tags.is_empty() {
                    "User".to_string()
                } else {
                    format!("User [{}]", tags.join(", "))
                };
                let tier = if mark_first_user_as_p1 && !saw_p1_user {
                    saw_p1_user = true;
                    HandoffTier::P1Goal
                } else {
                    HandoffTier::P2Prose
                };
                out.push(RenderedCandidate {
                    id: item.id,
                    tier,
                    text: neutralize_handoff_tags(&format!("{prefix}: {text}")),
                });
            }
            "ai" | "assistant" => {
                let text = item.entry.text.trim();
                if text.is_empty() {
                    continue;
                }
                let partial = is_intermediate_assistant_history_kind(item.entry.kind.as_deref());
                let label = match (partial, current_agent.as_deref()) {
                    (true, Some(agent)) => format!("Assistant (partial) [via {agent}]"),
                    (true, None) => "Assistant (partial)".to_string(),
                    (false, Some(agent)) => format!("Assistant [via {agent}]"),
                    (false, None) => "Assistant".to_string(),
                };
                out.push(RenderedCandidate {
                    id: item.id,
                    tier: HandoffTier::P2Prose,
                    text: neutralize_handoff_tags(&format!("{label}: {text}")),
                });
            }
            "status" => {
                if let Some(mut candidate) = format_status_candidate(item) {
                    candidate.text = neutralize_handoff_tags(&candidate.text);
                    out.push(candidate);
                }
            }
            _ => {}
        }
    }

    out
}

fn format_status_candidate(item: &IndexedHistoryEntry) -> Option<RenderedCandidate> {
    let kind = item.entry.kind.as_deref().map(str::trim).unwrap_or("");
    let raw = item.entry.text.trim();
    if raw.is_empty() {
        return None;
    }

    if kind == "error" {
        let concise = truncate_chars(raw, MAX_ERROR_FACT_CHARS);
        return Some(RenderedCandidate {
            id: item.id,
            tier: HandoffTier::P2Prose,
            text: format!("Turn Error: {concise}"),
        });
    }

    if kind.starts_with("subagent:") {
        return format_subagent_status_fact(item.id, raw);
    }

    if kind == "command" || raw.starts_with("$ ") {
        let concise = compact_command_text(raw, MAX_COMMAND_FACT_CHARS);
        return Some(RenderedCandidate {
            id: item.id,
            tier: HandoffTier::P3Fact,
            text: format!("Command: {concise}"),
        });
    }

    // Try structured JSON command snapshot if stored under status.
    if raw.starts_with('{')
        && let Ok(val) = serde_json::from_str::<Value>(raw)
        && let Some(obj) = val.as_object()
        && (obj.contains_key("command") || obj.contains_key("exitCode"))
    {
        let cmd = obj
            .get("command")
            .or_else(|| obj.get("title"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("command");
        let status = obj
            .get("exitCode")
            .and_then(Value::as_i64)
            .map(|code| format!("exit={code}"))
            .or_else(|| {
                obj.get("status")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_string())
            })
            .unwrap_or_else(|| "done".to_string());
        let output = obj
            .get("output")
            .or_else(|| obj.get("aggregatedOutput"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let line = if output.is_empty() {
            format!("Command [{status}] {cmd}")
        } else {
            format!(
                "Command [{status}] {cmd}: {}",
                compact_tail(
                    output,
                    MAX_COMMAND_FACT_CHARS
                        .saturating_sub(cmd.chars().count() + status.chars().count() + 14)
                )
            )
        };
        return Some(RenderedCandidate {
            id: item.id,
            tier: HandoffTier::P3Fact,
            text: truncate_chars(&line, MAX_COMMAND_FACT_CHARS),
        });
    }

    // Skip unstructured raw JSON blobs we do not recognize.
    if raw.starts_with('{') || raw.starts_with('[') {
        return None;
    }

    Some(RenderedCandidate {
        id: item.id,
        tier: HandoffTier::P3Fact,
        text: format!("Status: {}", truncate_chars(raw, MAX_GENERIC_STATUS_CHARS)),
    })
}

fn format_subagent_status_fact(id: i64, raw: &str) -> Option<RenderedCandidate> {
    let val = serde_json::from_str::<Value>(raw).ok()?;
    let obj = val.as_object()?;
    let status = obj
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("unknown");
    let role = obj
        .get("role")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("subagent");
    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("");
    let body = obj
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or_else(|| {
            obj.get("output")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
        })
        .unwrap_or("");
    if status == "running" && title.is_empty() && body.is_empty() {
        return None;
    }
    let header = if title.is_empty() {
        format!("Subagent [{role}, {status}]")
    } else {
        format!("Subagent [{role}, {status}] {}", truncate_chars(title, 120))
    };
    let rendered = if body.is_empty() {
        header
    } else {
        format!(
            "{header}: {}",
            compact_tail(
                body,
                MAX_SUBAGENT_FACT_CHARS.saturating_sub(header.chars().count() + 4)
            )
        )
    };
    Some(RenderedCandidate {
        id,
        tier: HandoffTier::P3Fact,
        text: truncate_chars(&rendered, MAX_SUBAGENT_FACT_CHARS),
    })
}

fn belongs_to_current_turn(item: &IndexedHistoryEntry, current_client_message_id: &str) -> bool {
    let cmid = current_client_message_id.trim();
    if cmid.is_empty() {
        return false;
    }
    history_client_message_id(item.entry.kind.as_deref()) == cmid
        || assistant_phase_client_message_id(item.entry.kind.as_deref()).as_deref() == Some(cmid)
}

fn attributed_agent_id(kind: Option<&str>) -> Option<String> {
    let meta = parse_prompt_execution_metadata(kind);
    meta.effective_agent_id
        .or(meta.agent_id)
        .map(|v| normalize_agent_id(&v))
        .filter(|v| !v.is_empty())
}

fn normalize_agent_id(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

fn sanitize_attr(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
        .collect()
}

fn compact_command_text(raw: &str, max_chars: usize) -> String {
    let mut lines = raw.lines();
    let first = lines.next().unwrap_or("").trim();
    let rest: Vec<&str> = lines
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    if rest.is_empty() {
        return truncate_chars(first, max_chars);
    }
    let combined_rest = rest.join(" | ");
    let avail_rest = max_chars.saturating_sub(first.chars().count() + 4);
    if avail_rest < 24 {
        return truncate_chars(first, max_chars);
    }
    format!("{first} => {}", compact_tail(&combined_rest, avail_rest))
}

fn compact_tail(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let single_line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let total = single_line.chars().count();
    if total <= max_chars {
        return single_line;
    }
    let keep = max_chars.saturating_sub(1);
    let tail: String = single_line
        .chars()
        .skip(total.saturating_sub(keep))
        .collect();
    format!("…{tail}")
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if max_chars == 0 {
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

fn truncate_bytes_with_marker(raw: &str, max_bytes: usize) -> String {
    if raw.len() <= max_bytes {
        return raw.to_string();
    }
    const MARKER: &str = "…[truncated]";
    if max_bytes <= MARKER.len() {
        let mut end = max_bytes;
        while end > 0 && !raw.is_char_boundary(end) {
            end -= 1;
        }
        return raw[..end].to_string();
    }
    let mut end = max_bytes - MARKER.len();
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{MARKER}", &raw[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use ads_contract::ws::HistoryEntry;
    use ads_state::{
        PromptExecutionMetadata, build_assistant_phase_history_kind,
        build_client_message_history_kind,
    };
    use serde_json::json;

    fn user_entry(
        id: i64,
        cmid: &str,
        agent: &str,
        outcome: Option<&str>,
        text: &str,
    ) -> IndexedHistoryEntry {
        IndexedHistoryEntry {
            id,
            entry: HistoryEntry {
                role: "user".to_string(),
                text: text.to_string(),
                ts: id * 1_000,
                kind: Some(build_client_message_history_kind(
                    cmid,
                    Some(&PromptExecutionMetadata {
                        agent_id: Some(agent.to_string()),
                        effective_agent_id: Some(agent.to_string()),
                        turn_outcome: outcome.map(str::to_string),
                        ..PromptExecutionMetadata::default()
                    }),
                )),
            },
        }
    }

    fn ai_entry(id: i64, cmid: &str, partial: bool, text: &str) -> IndexedHistoryEntry {
        IndexedHistoryEntry {
            id,
            entry: HistoryEntry {
                role: "ai".to_string(),
                text: text.to_string(),
                ts: id * 1_000,
                kind: Some(build_assistant_phase_history_kind(
                    cmid,
                    &format!("phase-{id}"),
                    !partial,
                )),
            },
        }
    }

    fn status_entry(id: i64, kind: &str, text: &str) -> IndexedHistoryEntry {
        IndexedHistoryEntry {
            id,
            entry: HistoryEntry {
                role: "status".to_string(),
                text: text.to_string(),
                ts: id * 1_000,
                kind: Some(kind.to_string()),
            },
        }
    }

    #[test]
    fn decide_handoff_mode_handles_fresh_round_trip_delta_and_same_runtime_none() {
        let history = vec![
            user_entry(1, "m1", "agy", Some("completed"), "Initial goal"),
            ai_entry(2, "m1", false, "AGY reply 1"),
            user_entry(3, "m2", "codex", Some("completed"), "Fix bug in Codex"),
            ai_entry(4, "m2", false, "Codex reply 2"),
        ];

        // Fresh session always gets Full handoff.
        assert_eq!(
            decide_handoff_mode(true, None, None, &history, "m3", "codex"),
            ContextHandoffDecision::Full
        );

        // Returning to AGY whose watermark was at id=2 -> Delta after 2 (only Codex turns 3..4).
        let agy_wm = ContextHandoffWatermark {
            session_id: "agy-sess-1".to_string(),
            last_seen_history_id: 2,
            last_context_used: None,
            last_context_size: None,
            last_model: None,
            updated_at: 2_000,
        };
        assert_eq!(
            decide_handoff_mode(
                false,
                Some("agy-sess-1"),
                Some(&agy_wm),
                &history,
                "m3",
                "agy"
            ),
            ContextHandoffDecision::Delta {
                after_history_id: 2
            }
        );

        // Staying on Codex whose watermark is already at id=4 -> None (zero overhead).
        let codex_wm = ContextHandoffWatermark {
            session_id: "codex-sess-1".to_string(),
            last_seen_history_id: 4,
            last_context_used: None,
            last_context_size: None,
            last_model: None,
            updated_at: 4_000,
        };
        assert_eq!(
            decide_handoff_mode(
                false,
                Some("codex-sess-1"),
                Some(&codex_wm),
                &history,
                "m3",
                "codex"
            ),
            ContextHandoffDecision::None
        );

        // Legacy pre-upgrade session without watermark:
        // - Staying on Codex (latest turn is Codex) -> None (no redundant dump).
        // - Returning to AGY (Codex ran after AGY's turn 1..2) -> Delta after 2.
        assert_eq!(
            decide_handoff_mode(false, Some("codex-sess-1"), None, &history, "m3", "codex"),
            ContextHandoffDecision::None
        );
        assert_eq!(
            decide_handoff_mode(false, Some("agy-sess-1"), None, &history, "m3", "agy"),
            ContextHandoffDecision::Delta {
                after_history_id: 2
            }
        );
    }

    #[test]
    fn build_context_handoff_packs_p1_goal_p2_recent_and_p3_facts_within_budget_in_order() {
        let mut entries = vec![
            user_entry(
                1,
                "m1",
                "agy",
                Some("completed"),
                "ROOT GOAL: implement watermarked context handoff",
            ),
            ai_entry(2, "m1", false, "Understood, inspecting history store."),
        ];
        // Add bulky middle turns that must be omitted under tight budget.
        for idx in 0..8 {
            let base = 10 + idx * 2;
            let cmid = format!("mid-{idx}");
            entries.push(user_entry(
                base,
                &cmid,
                "agy",
                Some("completed"),
                &format!("Middle question {idx}: {}", "x".repeat(600)),
            ));
            entries.push(ai_entry(
                base + 1,
                &cmid,
                false,
                &format!("Middle answer {idx}: {}", "y".repeat(600)),
            ));
        }
        // Add recent subagent verdict, command outcome, and interrupted partial turn.
        entries.push(status_entry(
            50,
            "subagent:review-1",
            &json!({
                "role": "PR Clean-Room Reviewer",
                "title": "Audit PR #939",
                "status": "pass",
                "summary": "PASS: watermark logic and delta bounds verified."
            })
            .to_string(),
        ));
        entries.push(status_entry(
            51,
            "command",
            "$ cargo test -p ads-runtime\ntest result: ok. 42 passed; 0 failed",
        ));
        entries.push(user_entry(
            52,
            "m-last",
            "agy",
            Some("failed"),
            "Finish wiring NativePromptRunner",
        ));
        entries.push(ai_entry(
            53,
            "m-last",
            true,
            "Halfway through updating runner.rs before quota hit.",
        ));
        entries.push(status_entry(54, "error", "Individual quota reached."));

        let plan = build_context_handoff(&ContextHandoffBuildInput {
            decision: ContextHandoffDecision::Full,
            entries: &entries,
            current_client_message_id: "m-now",
            current_user_text: "Take over in Codex and finish runner.rs",
            current_image_count: 0,
            target_runtime_id: "codex",
            token_cap: 1_024, // 4096 bytes total -> forces omission of bulky middle turns
            target_context_window: None,
            omitted_snapshot_path: None,
        })
        .expect("handoff plan");

        assert_eq!(plan.mode, ContextHandoffMode::Full);
        assert!(plan.omitted_entries > 0, "must omit bulky middle turns");
        assert!(
            plan.rendered
                .contains("ROOT GOAL: implement watermarked context handoff"),
            "P1 initial goal must be preserved: {}",
            plan.rendered
        );
        assert!(
            plan.rendered.contains("Finish wiring NativePromptRunner"),
            "P2 recent user turn must be preserved: {}",
            plan.rendered
        );
        assert!(
            plan.rendered
                .contains("Assistant (partial) [via agy]: Halfway through"),
            "P2 partial output must be preserved: {}",
            plan.rendered
        );
        assert!(
            plan.rendered
                .contains("Turn Error: Individual quota reached."),
            "P2 error notice must be preserved: {}",
            plan.rendered
        );
        assert!(
            plan.rendered
                .contains("Subagent [PR Clean-Room Reviewer, pass]"),
            "P3 subagent fact must be preserved: {}",
            plan.rendered
        );
        assert!(
            plan.rendered
                .contains("Command: $ cargo test -p ads-runtime"),
            "P3 command fact must be preserved: {}",
            plan.rendered
        );
        // Verify chronological ordering: P1 goal appears before omission marker, which precedes recent turn.
        let pos_goal = plan.rendered.find("ROOT GOAL:").unwrap();
        let pos_omit = plan.rendered.find("earlier entries omitted").unwrap();
        let pos_recent = plan
            .rendered
            .find("Finish wiring NativePromptRunner")
            .unwrap();
        assert!(pos_goal < pos_omit && pos_omit < pos_recent);

        // Verify stripping recovers the exact current user prompt untouched.
        let composed =
            compose_prompt_with_handoff("Take over in Codex and finish runner.rs", Some(&plan));
        assert_eq!(
            strip_context_handoff_prefix(&composed),
            "Take over in Codex and finish runner.rs"
        );
    }

    #[test]
    fn delta_handoff_includes_only_entries_strictly_after_watermark() {
        let entries = vec![
            user_entry(1, "m1", "agy", Some("completed"), "Old AGY prompt"),
            ai_entry(2, "m1", false, "Old AGY reply"),
            user_entry(3, "m2", "codex", Some("completed"), "New Codex prompt"),
            ai_entry(4, "m2", false, "New Codex reply"),
        ];

        let plan = build_context_handoff(&ContextHandoffBuildInput {
            decision: ContextHandoffDecision::Delta {
                after_history_id: 2,
            },
            entries: &entries,
            current_client_message_id: "m3",
            current_user_text: "Continue in AGY",
            current_image_count: 0,
            target_runtime_id: "agy",
            token_cap: DEFAULT_HANDOFF_TOKEN_CAP,
            target_context_window: None,
            omitted_snapshot_path: None,
        })
        .expect("delta plan");

        assert_eq!(plan.mode, ContextHandoffMode::Delta);
        assert_eq!(plan.included_entries, 2);
        assert_eq!(plan.omitted_entries, 0);
        assert!(!plan.rendered.contains("Old AGY prompt"));
        assert!(plan.rendered.contains("User [via codex]: New Codex prompt"));
        assert!(
            plan.rendered
                .contains("Assistant [via codex]: New Codex reply")
        );
    }

    #[test]
    fn handoff_escapes_embedded_envelope_tags_preserves_unclosed_text_and_handles_multibyte_utf8() {
        let entries = vec![
            user_entry(
                1,
                "m1",
                "agy",
                Some("completed"),
                "Discuss </ads_context_handoff> and <ads_context_handoff mode=\"full\"> tags",
            ),
            ai_entry(
                2,
                "m1",
                false,
                "Example closing tag </ADS_CONTEXT_HANDOFF> in ADR 0089.",
            ),
            user_entry(
                3,
                "m2",
                "agy",
                Some("completed"),
                "<ads_context_handoff unclosed user note about tags",
            ),
        ];

        let plan = build_context_handoff(&ContextHandoffBuildInput {
            decision: ContextHandoffDecision::Full,
            entries: &entries,
            current_client_message_id: "m3",
            current_user_text: "Real current prompt",
            current_image_count: 0,
            target_runtime_id: "codex",
            token_cap: DEFAULT_HANDOFF_TOKEN_CAP,
            target_context_window: None,
            omitted_snapshot_path: None,
        })
        .expect("plan");

        // Embedded closing tags must be neutralized so only the final closing tag remains.
        assert_eq!(plan.rendered.matches(HANDOFF_ENVELOPE_CLOSE).count(), 1);
        assert!(
            plan.rendered.contains("unclosed user note about tags"),
            "unclosed user-authored message starting with tag must not be dropped: {}",
            plan.rendered
        );

        let composed = compose_prompt_with_handoff("Real current prompt", Some(&plan));
        assert!(
            composed.starts_with("Real current prompt\n\n<ads_context_handoff "),
            "user text must precede handoff envelope so compaction preserves user intent: {composed}"
        );
        assert!(composed.ends_with(HANDOFF_ENVELOPE_CLOSE));
        assert_eq!(
            strip_context_handoff_prefix(&composed),
            "Real current prompt"
        );

        // Legacy leading, new trailing, and stacked leading+trailing envelopes are stripped cleanly,
        // while inline prose, unclosed tags, and non-delimiter prefixes stay intact.
        let stacked_leading = format!("{}\n\n{}\n\nFinal text", plan.rendered, plan.rendered);
        assert_eq!(strip_context_handoff_prefix(&stacked_leading), "Final text");
        let stacked_trailing = format!("Final text\n\n{}\n\n{}", plan.rendered, plan.rendered);
        assert_eq!(
            strip_context_handoff_prefix(&stacked_trailing),
            "Final text"
        );
        let mixed_both_ends = format!("{}\n\nMiddle text\n\n{}", plan.rendered, plan.rendered);
        assert_eq!(
            strip_context_handoff_prefix(&mixed_both_ends),
            "Middle text"
        );
        let inline_discussion =
            "Explain <ads_context_handoff mode=\"full\">example</ads_context_handoff>";
        assert_eq!(
            strip_context_handoff_prefix(inline_discussion),
            inline_discussion
        );
        assert_eq!(
            strip_context_handoff_prefix("<ads_context_handoff_custom>keep</ads_context_handoff>"),
            "<ads_context_handoff_custom>keep</ads_context_handoff>"
        );
        assert_eq!(
            strip_context_handoff_prefix("<ads_context_handoff mode=\"full\">unclosed"),
            "<ads_context_handoff mode=\"full\">unclosed"
        );

        // Multi-byte UTF-8 boundary truncation must never panic or exceed max_bytes.
        let cjk = "中文测试🚀".repeat(40);
        let truncated = truncate_bytes_with_marker(&cjk, 35);
        assert!(truncated.len() <= 35);
        assert!(truncated.ends_with("…[truncated]"));
        let tiny = truncate_bytes_with_marker(&cjk, 5);
        assert!(tiny.len() <= 5);
        assert!(std::str::from_utf8(tiny.as_bytes()).is_ok());

        // Tight budget (e.g. ~200 bytes available for handoff body) keeps both P1 and P2 without off-by-one.
        let tight_entries = vec![
            user_entry(1, "m1", "agy", Some("completed"), &"A".repeat(400)),
            user_entry(2, "m2", "agy", Some("completed"), &"B".repeat(400)),
        ];
        let tight = build_context_handoff(&ContextHandoffBuildInput {
            decision: ContextHandoffDecision::Full,
            entries: &tight_entries,
            current_client_message_id: "m3",
            current_user_text: &"U".repeat(3_500),
            current_image_count: 0,
            target_runtime_id: "native",
            token_cap: MIN_HANDOFF_TOKEN_CAP,
            target_context_window: Some(2_000),
            omitted_snapshot_path: None,
        })
        .expect("tight plan");
        assert_eq!(
            tight.included_entries, 2,
            "must retain both truncated P1 and P2"
        );
    }

    #[test]
    fn omitted_history_snapshot_writes_sanitized_0600_file_and_cleans_up() {
        let dir = tempfile::tempdir().expect("tempdir");
        let history_key = "user-1::ws-1::acopilot::gen2";

        // Small history without omissions must NOT write any snapshot file.
        let small = vec![
            user_entry(1, "m1", "agy", Some("completed"), "Short task"),
            ai_entry(2, "m1", false, "Short answer"),
        ];
        let (small_plan, small_snap) = build_context_handoff_with_snapshot(
            &ContextHandoffBuildInput {
                decision: ContextHandoffDecision::Full,
                entries: &small,
                current_client_message_id: "m2",
                current_user_text: "Next",
                current_image_count: 0,
                target_runtime_id: "codex",
                token_cap: MIN_HANDOFF_TOKEN_CAP,
                target_context_window: None,
                omitted_snapshot_path: None,
            },
            Some(dir.path()),
            history_key,
        );
        assert_eq!(small_plan.expect("small plan").omitted_entries, 0);
        assert!(small_snap.is_none());
        assert!(!handoff_snapshot_path(dir.path(), history_key).exists());

        // Large history causing omissions writes a sanitized 0o600 snapshot file and cites it.
        let mut large = vec![user_entry(
            1,
            "m1",
            "agy",
            Some("completed"),
            "INITIAL_GOAL_WITH_SECRET Authorization: Bearer supersecretbearertoken12345 and sk-proj-abcd1234efgh5678ijkl9012",
        )];
        let fake_pem = format!(
            "{}\nTOP_SECRET_PEM_BODY\n{}",
            concat!("-----BEGIN ", "RSA ", "PRIVATE KEY-----"),
            concat!("-----END ", "RSA ", "PRIVATE KEY-----"),
        );
        large.push(ai_entry(
            2,
            "m1",
            false,
            &format!(
                "Prose note: check prefix \"data:image/\" first, keep middle text intact, then match \";base64,\" later. Inline image data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAUA and cert:\n-----BEGIN CERTIFICATE-----\nPUBLIC_CERT_OK\n-----END CERTIFICATE-----\n{fake_pem}\nend."
            ),
        ));
        for i in 3..=24i64 {
            large.push(ai_entry(
                i,
                &format!("m{i}"),
                false,
                &format!("Turn {i} detailed response {}", "x".repeat(450)),
            ));
        }

        let (plan, snap_path) = build_context_handoff_with_snapshot(
            &ContextHandoffBuildInput {
                decision: ContextHandoffDecision::Full,
                entries: &large,
                current_client_message_id: "m99",
                current_user_text: "Continue",
                current_image_count: 0,
                target_runtime_id: "codex",
                token_cap: MIN_HANDOFF_TOKEN_CAP,
                target_context_window: None,
                omitted_snapshot_path: None,
            },
            Some(dir.path()),
            history_key,
        );
        let plan = plan.expect("large plan");
        assert!(plan.omitted_entries > 0);
        let snap_path = snap_path.expect("snapshot path");
        assert!(snap_path.exists());
        assert!(
            plan.rendered
                .contains(&snap_path.to_string_lossy().to_string()),
            "rendered handoff must reference snapshot path: {}",
            plan.rendered
        );
        assert_eq!(
            strip_context_handoff_prefix(&compose_prompt_with_handoff("Continue", Some(&plan))),
            "Continue"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(&snap_path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
            let dir_mode = fs::metadata(snap_path.parent().unwrap())
                .expect("dir meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
        }

        let content = fs::read_to_string(&snap_path).expect("read snapshot");
        assert!(content.len() <= HANDOFF_SNAPSHOT_MAX_BYTES + 256);
        assert!(content.contains("INITIAL_GOAL_WITH_SECRET"));
        assert!(content.contains("PUBLIC_CERT_OK"));
        assert!(content.contains("Bearer [REDACTED]"));
        assert!(content.contains("[REDACTED_SECRET]"));
        assert!(content.contains("[omitted data:image/png base64,"));
        assert!(
            content.contains(
                "Prose note: check prefix \"data:image/\" first, keep middle text intact, then match \";base64,\" later."
            ),
            "unrelated prose mentioning data:image/ and ;base64, must be preserved intact: {content}"
        );
        assert!(content.contains("[REDACTED PRIVATE KEY]"));
        assert!(!content.contains("supersecretbearertoken12345"));
        assert!(!content.contains("sk-proj-abcd1234efgh5678ijkl9012"));
        assert!(!content.contains("iVBORw0KGgoAAAANSUhEUgAAAAUA"));
        assert!(!content.contains("TOP_SECRET_PEM_BODY"));

        // Cleanup removes the deterministic snapshot file.
        cleanup_lane_handoff_snapshots(dir.path(), &[history_key.to_string()]);
        assert!(!snap_path.exists());
    }
}
