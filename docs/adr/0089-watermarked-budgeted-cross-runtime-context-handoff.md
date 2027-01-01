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
   - Append `<ads_context_handoff>` **after** non-empty user text (`<user_text>\n\n<ads_context_handoff ...>...</ads_context_handoff>`)—and likewise append `<recalled_memory>` after user text in `CfMemMiddleware`—so runtimes such as Antigravity that retain only the leading excerpt of each user message during context compaction preserve the user's actual request instead of the handoff/memory header.
4. **Clean transcript stripping and Native integration**:
   - Extend `strip_context_handoff_prefix`, `strip_recalled_memory_prefix`, `strip_ads_bootstrap_history_prefix`, and Native transcript backfill extraction (`strip_native_user_envelopes`) to strip both legacy leading and new trailing `<ads_context_handoff>...</ads_context_handoff>` and `<recalled_memory>...</recalled_memory>` envelopes alongside legacy `[Recent Conversation History]` blocks while preserving unclosed tags and inline user prose mentioning those tags.
   - In `NativePromptRunner`, append the handoff envelope to the current turn's LLM `user` message (preserving provider role-alternation rules and keeping `turn_messages` self-contained for continuation) while storing the unprefixed user message in `turn_entries` for clean UI backfill.
5. **ACP context-overflow & broken-EOF auto-rollover and read-only omitted history snapshots**:
   - Classify upstream context-window errors via `AcpError::is_context_overflow()` (excluded from ordinary transient retries and guarded against quota/auth/rate-limit/5xx false positives).
   - **Proactive rollover**: When a persisted ACP session's matching watermark reports `last_context_size > 0` and `last_context_used + estimated_next_input >= 92%` of `last_context_size`, discard the full session, clear its session/watermark binding, emit a `type: "context"` notice event, and attach a fresh session receiving a `Full` budgeted handoff.
   - **Reactive rollover**: When an existing non-fresh ACP session fails with `is_context_overflow()` before any side effects (`!unsafe_to_retry`), perform at most one bounded rollover to a fresh session with `Full` budgeted handoff (independent of `upstream_retry_count`); surface unrecoverable overflows as `acp_context_overflow`.
   - **Repeated pre-answer stream EOF recovery**: Classify non-HTTP pre-answer stream reading EOF drops (`stream reading error: ... unexpected EOF` / `generating and executing: unexpected EOF`, including silent Antigravity `end_turn` failures detected from read-only `conversations/<sessionId>.db` `ERROR_MESSAGE` steps without a `DONE` `PLANNER_RESPONSE`). On a second consecutive pre-answer stream EOF for an established session without running lane background subagents or intervening `DONE` `PLANNER_RESPONSE` / `CHECKPOINT` steps, perform at most one bounded fresh-session rollover (`Full` handoff + `type: "context"` notice) when `!unsafe_to_retry`, or clear the broken session binding without in-turn replay when `unsafe_to_retry` on a driver-confirmed pre-answer banner drop. Never roll over brand-new sessions, mid-turn drops after output/tool/subagent side effects, or sessions with active background subagents.
   - **Read-only omitted snapshots**: Only when `omitted_entries > 0`, atomically write a bounded (256 KiB), secret/base64-sanitized Markdown transcript snapshot to `<workspace_state_dir>/handoff-snapshots/lane-<sha1(history_key)>.md` (`0o700` dir / `0o600` file), reference it in the handoff envelope footer, allow-list only that exact canonical file for Native `read_file` without loosening workspace sandboxing for other paths or writes, and delete snapshots on lane/shared resets.

## Consequences

- Switching freely across Antigravity, Codex, and Native (including `A -> B -> A` round-trips) preserves task goals, recent dialogue, interrupted partial output, subagent verdicts, and command outcomes without manual re-briefing.
- Consecutive turns on the same runtime incur zero extra prompt tokens.
- Existing `web_acp_thread` database rows, session resume pickers, and AGY quota auto-resume remain backward compatible.
