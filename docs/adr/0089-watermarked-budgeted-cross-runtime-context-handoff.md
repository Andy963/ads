# ADR 0089: Watermarked, Budgeted Cross-Runtime Context Handoff

## Status

Accepted (Evolves ADR 0028)

## Context

[ADR 0028](0028-cross-runtime-session-continuation-via-history-injection.md) established history injection as the degraded continuation path when switching between runtimes in a project lane. However, as ADS unified Antigravity (`agy`), Codex (`codex`), and Native (`native`) behind a single Acopilot lane ([ADR 0075](0075-unify-codex-and-antigravity-on-acp-and-scope-providers-to-native.md), [ADR 0080](0080-single-lane-workspace-with-inline-reviewer-subagent.md), [ADR 0085](0085-unified-acopilot-session-resume-and-transcript-backfill.md)), three structural gaps emerged in the original single-pass `[Recent Conversation History]` injection:

1. **Round-trip context loss (`A -> B -> A`)**: `AcpPromptRunner` only injected history when `saved_acp_session_id` was absent or fell back to a fresh session. Returning to a runtime that already held a persisted upstream session ID skipped injection entirely, silently dropping every turn executed on another runtime in between.
2. **Naive reverse truncation**: Hardcoded limits (`16` entries / `12,000` chars) dropped the initial lane goal on longer tasks and ignored persisted `status` records carrying subagent outcomes, command outputs, and error/cancellation context.
3. **Native isolation**: `NativePromptRunner` loaded continuation exclusively from `NativeTranscriptStore`, leaving it blind to turns previously executed on ACP runtimes in the same lane.

## Decision

1. **Per-runtime durable watermarks (`web_context_handoff_watermark`)**:
   - Store a JSON watermark record (`session_id`, `last_seen_history_id`, optional `last_context_used`, `last_context_size`, `last_model`, `updated_at`) in `kv_state` under a dedicated namespace `web_context_handoff_watermark`, leaving `web_acp_thread` plain-string session ID bindings backward compatible.
   - Advance `last_seen_history_id` only after a turn completes (or is explicitly seeded after `task_resume` backfills lane history). Never advance the watermark on failed or cancelled turns so retries still carry pending context.
   - Clear watermarks alongside session discards, clears, and runner recycles.
2. **Deterministic three-mode handoff decision (`None` / `Delta` / `Full`)**:
   - **`None`**: Reusing or resuming a matching runtime session whose `last_seen_history_id` is already at or ahead of the lane's latest prior `history_entries.id` (zero prompt overhead).
   - **`Delta`**: Reusing or resuming a matching runtime session whose `last_seen_history_id` lags behind the lane's latest prior `history_entries.id`; inject only entries strictly newer than `last_seen_history_id`.
   - **`Full`**: Starting a fresh runtime session (first turn on a runtime, resume fallback, or context-overflow rollover); pack prior lane history across the whole generation.
   - For pre-upgrade existing sessions without a watermark row yet, inspect attributed `user` turns to avoid redundant full dumps when no other runtime intervened, while still emitting `Delta` if another runtime ran after the target runtime's last turn.
3. **Shared priority-tiered, budgeted handoff builder (`ads-runtime`)**:
   - Provide a deterministic `ContextHandoffBuilder` shared by `ads-acp` and `ads-native` with a configurable token cap (`ADS_CONTEXT_HANDOFF_TOKEN_CAP`, default `16,000` tokens / `64 KiB`, bounded to `1,024..=64,000` tokens / up to `256 KiB`) further bounded by the target model's context window when known.
   - Priority tiers:
     - **P0 (Protected)**: Current user message and attachments are never truncated.
     - **P1 (Goal Anchor)**: Initial user request of the lane generation on `Full` handoffs (individually capped so large pastes cannot starve recent turns).
     - **P2 (Recent Prose & Interruptions)**: Newest-first user/assistant turns (including partial intermediate `assistant_phase` outputs and `status/error` records) with runtime attribution.
     - **P3 (Compact Execution Facts)**: Compact summaries of subagent outcomes (`subagent:*`) and command execution results within a bounded reserve.
   - Restore selected entries in chronological order, report omitted entry counts, and wrap the payload in `<ads_context_handoff mode="full|delta">...</ads_context_handoff>`.
4. **Clean transcript stripping and Native integration**:
   - Extend `strip_ads_bootstrap_history_prefix` (and Native transcript backfill extraction) to strip `<ads_context_handoff>...</ads_context_handoff>` envelopes alongside legacy `[Recent Conversation History]` blocks so session titles, previews, and UI history backfills stay clean.
   - In `NativePromptRunner`, prepend the handoff envelope to the current turn's LLM `user` message (preserving provider role-alternation rules and keeping `turn_messages` self-contained for continuation) while storing the unprefixed user message in `turn_entries` for clean UI backfill.
5. **Follow-up Phase 2 extension**:
   - Context-overflow automatic rollover on ACP sessions and read-only omitted-history snapshot files build directly on the watermark usage fields and `omitted_snapshot_path` hook defined here.

## Consequences

- Switching freely across Antigravity, Codex, and Native (including `A -> B -> A` round-trips) preserves task goals, recent dialogue, interrupted partial output, subagent verdicts, and command outcomes without manual re-briefing.
- Consecutive turns on the same runtime incur zero extra prompt tokens.
- Existing `web_acp_thread` database rows, session resume pickers, and AGY quota auto-resume remain backward compatible.
