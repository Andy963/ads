# ADR 0086: Delayed Prompt Queue Scheduling and Antigravity Quota Auto-Resume

- **Status**: Accepted
- **Date**: 2026-12-14
- **Related Issue**: #872
- **Related ADRs**: [ADR 0073](0073-agy-driver-and-acp-prompt-runner.md), [ADR 0076](0076-unified-bounded-transient-retry-for-native-and-acp.md), [ADR 0084](0084-single-host-default-oauth-antigravity-account.md)

## Context

Long-running Antigravity ACP (`agy`) turns can hit the single personal OAuth account's quota ceiling mid-task. When this happens, `agy acp` logs `RESOURCE_EXHAUSTED (code 429): Individual quota reached... Resets in <duration>.`, emits an in-band warning banner (`⚠ Individual quota reached... Resets in <duration>.`), and terminates `session/prompt` with `StopReason::EndTurn`.

Previously:
1. `AgyDriver` did not structurally detect personal quota exhaustion or parse the official reset time, so exhausted turns ended permanently as ordinary completions.
2. In-turn transient retry loops (ADR 0076) are short-lived and in-process; sleeping for hours inside `AcpPromptRunner` would pin the ACP subprocess, starve the lane, hit inactivity watchdogs, and lose state across `ads-server` restarts.
3. Per ADR 0084 and upstream Terms of Service, ADS must strictly use the single host-default personal OAuth account without multi-account rotation or silent cross-model downgrade.
4. `prompt_queue` lacked delayed execution (`not_before_ms`), so recovery could not be persisted on the same conversation lane with its existing `lane_generation` and `acp_session_id` invariants.

## Decision

### 1. Durable Delayed Scheduling in `prompt_queue` (`ads-state`, `ads-runtime`)
- Add a nullable `not_before_ms INTEGER` column and `idx_prompt_queue_due` index to `prompt_queue` via idempotent `ensure_prompt_queue_tables` migration (`NULL` = immediately eligible).
- Gate `PromptQueueStore::list_recoverable(now)` and `PromptQueueStore::mark_running` on `not_before_ms IS NULL OR not_before_ms <= now`.
- Add `PromptQueueStore::complete_and_enqueue_deferred` so settling a quota-paused turn and persisting its delayed `quota-resume:<uuid>` follow-up happen atomically in one SQLite write transaction.
- Add an event-driven delayed wake-up loop in `PromptQueueService` (`next_delayed_wakeup_ms(now)` bounded by 60s sleep intervals and woken via `tokio::sync::Notify`) so delayed items survive `ads-server` restarts and fire promptly once due without busy-waiting.
- Extend `PromptQueueStore::promote` to clear `not_before_ms = NULL` and stamp `"manualPromote": true` on `quota_reset` entries; add `PromptQueueService::abort_lane_except` so promoting a delayed entry in an idle lane never self-aborts the newly started run.
- Add `PromptQueueStore::cancel_pending_quota_resumes_for_lane` to atomically cancel pending `quota_reset` entries across the logical lane without affecting ordinary user prompts.

### 2. Structured Quota Detection and Bounded Auto-Resume (`ads-acp`)
- Add `QuotaExhaustedDetails` and non-retryable `AcpError::QuotaExhausted` in `ads-acp/src/error.rs` plus `AcpDriver::detect_quota_exhausted` feeding `AcpTurnResult.quota_exhausted` so streamed prose and persisted `acp_session_id` remain intact.
- Implement strict banner detection (with anti-false-positive guards against quoted or bulleted prose), offset-scoped per-PID `acp-server-*-<pid>.log` extraction, relative duration parsing (`XdXhYmZs`), and official `agy /usage` ISO-8601 `reset_time` fallback.
- On quota exhaustion in `AcpPromptRunner`:
  - Persist `acp_session_id` in `kv_state` and shut down the idle subprocess via `supervisor.shutdown_session` without clearing session state.
  - Classify pre-side-effect exhaustion (no tool calls, no subagents, no prior assistant prose before the banner) as `resumeMode = "retry_original"` (re-enqueuing the original prompt payload verbatim) versus mid-turn exhaustion as `resumeMode = "continue_session"` (enqueuing a bounded continuation prompt on the same `acp_session_id` that inspects workspace, git, PR, and subagent state before acting).
  - Bound auto-resume with a configurable safety buffer (default `+30s`), max attempts per chain (default `2`, `ADS_AGY_QUOTA_MAX_AUTO_RESUMES`), and 24-hour delay cap (declining multi-day weekly resets cleanly with `errorInfo.code = "agy_quota_exhausted"`).
  - Perform an optional fail-open `/usage` pre-check before firing automatic resumes (bypassed on `manualPromote: true`): if the matching model group still reports `0%` with a future `reset_time`, reschedule once without burning `resumeAttempt` or writing duplicate user history.
  - Exclude `LaneTurnKind::Scheduler` turns from `prompt_queue` deferred resumes so cron runs surface quota exhaustion accurately.

### 3. Preemption, WebSocket Protocol, and UI Controls (`ads-http`, `client`)
- Expose `notBeforeMs`, `resumeOrigin`, `resumeMode`, `resumeAttempt`, `maxResumeAttempts`, and `quotaResetNotice` on `prompt_queue` and `prompt_queue_snapshot` frames, and split `prompt_queue_event_revision` between delayed `Queued` (`1`) and ready `Queued` (`2`) so promotion updates are never deduplicated by `sync_events`.
- Automatically cancel pending `quota_reset` entries on any explicit user intervention during the wait window: sending a new prompt, switching runtime agent (`set_agent` to a different agent after refreshing persisted lane state), explicitly switching model/effort (`model_override` without `source: "sync"`), `/reset` / `clear_history` (including shared resets across sibling non-Acopilot lanes while preserving independent Acopilot auto-resumes), session switch to another chat session, or explicit `cancel_prompt` / `interrupt`; passive client selector normalization syncs (`source: "sync"`) preserve pending auto-resumes.
- Render scheduled quota-resume items in the composer queue with the local target time (`HH:MM`), live countdown, attempt progress, and explicit **Retry now** (`promote_prompt`) and **Cancel** (`cancel_prompt`) actions.

## Consequences

- **Positive**: Long-running Antigravity tasks recover automatically after official 5-hour quota resets across process restarts while preserving conversation state and respecting ADR 0084 and upstream ToS.
- **Trade-offs**: Mid-turn resumes rely on the continuation prompt instructing the agent to verify workspace and git state before continuing rather than replaying tool invocations; multi-day weekly quota limits intentionally fail fast instead of queueing multi-day waits.
