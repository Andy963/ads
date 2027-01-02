# ADR 0092: Asynchronous Background Context Pre-Compaction for Native Runtime

## Status

Accepted

## Context

`ads-native` currently runs two separate context-management mechanisms:

1. **Per-request projection (`context::project_messages_with_options`, ADR 0023)**: derives a bounded message window from the full durable transcript (`native_transcript_turns`) and drops older complete turns without a semantic summary when history exceeds `ContextBudget::input_budget`.
2. **Intra-turn tool compaction (`compact::compact_execution`)**: synchronously summarizes closed tool batches inside the currently executing turn (`&turn_messages`) when a single tool-heavy turn crosses 65% of `input_budget`.

Across long multi-turn conversations, neither mechanism compacts older completed turns proactively:

- Dropping old turns silently loses prior task constraints, architecture decisions, modified paths, and verified evidence.
- Running a synchronous LLM compaction pass at the beginning of the next turn would block streaming for seconds on every compacted turn.

## Decision

1. **Keep Durable Transcripts Immutable (ADR 0023 Compliance)**
   - Background pre-compaction never mutates or deletes `native_transcript_turns` or `native_transcript_chunks`.
   - The synthesized summary is persisted as a derived cache artifact (`NativeBackgroundCompaction`) in `kv_state` under namespace `web_native_bg_compaction`, keyed by `transcript_id`, requiring no SQLite schema migration.
   - Session resume history backfill and execution audit trails continue reading the unmodified durable transcript.

2. **Post-Turn Non-Blocking Scheduling**
   - After an interactive Native turn reaches `Completed` and emits its terminal `result` event, `NativePromptRunner` checks in memory whether the effective conversation context (`max(estimated_request_tokens, last_context_used)`) meets or exceeds the configured trigger ratio (default `0.65` of `input_budget`) and whether compactable completed turns exist beyond the verbatim tail (`keep_recent_turns`, default `2`).
   - Eligible transcripts spawn at most one deduplicated, cancellable, bounded-timeout (default 90s) background task per `transcript_id`. Scheduler turns (`LaneTurnKind::Scheduler`) and short or under-threshold conversations spawn no background task.
   - Background summarization uses a single non-retried completion request with no tools, strips `native_responses` sidecars and `ImageUrl` parts into text placeholders, appends an explicit trailing `role: "user"` summarization request (ensuring compatibility with `WireApi::Responses` and strict assistant-final-rejecting gateways), reserves tokens for that trailing prompt, and shrinks the `Completed` cut boundary backward if needed so zero turns or prior summaries are silently dropped before advancing `covered_turn_count`. It caps `max_tokens` to `min(4096, budget.reserved_tokens)` and validates completeness and strict token reduction (`summary_estimated_tokens < source_estimated_tokens`) before persisting. Failures are logged and discarded without affecting the completed turn.

3. **Lease Fencing, Active Cancellation, and Prefix CAS**
   - Starting a new turn on `transcript_id` or explicitly clearing a Native lane immediately cancels any in-flight background pre-compaction task for that transcript before claiming/clearing state. Dropping `NativePromptRunner` cancels all active background tasks.
   - `NativeTranscriptStore::load_turns_for_background_compaction` reads turns and any existing compaction artifact in a read-only snapshot transaction only while `native_transcript_leases.writer_id == expected_writer_id` and no `running` turn exists.
   - `NativeTranscriptStore::save_background_compaction_if_current` commits inside a `BEGIN IMMEDIATE` write transaction only when:
     1. The transcript lease still matches `expected_writer_id`.
     2. No turn for `transcript_id` is currently `running`.
     3. The durable turn prefix still matches `covered_through_turn_id` at index `covered_turn_count - 1`, ends on a `Completed` turn, and contains no `running` turns.
     4. Any existing valid compaction covers strictly fewer turns (`existing.covered_turn_count < candidate.covered_turn_count`).
   - Stored summaries pass through `redact_native_transcript_text` with explicit API-key redactions so secrets cannot persist into `kv_state`.
   - `NativeTranscriptStore::clear` and `claim_transcript_and_clear` atomically remove the transcript's derived compaction entry alongside `native_transcript_turns`, whereas archiving a session (`mode: "new_session"`) preserves it for later session resume.

4. **Continuation Projection and ADR 0036 Preservation**
   - Split selection always walks backward from `turns.len() - keep_recent_turns` to a `Completed` turn boundary so an incomplete turn chain (`failed`, `cancelled`, `interrupted`) is never split across the summary boundary.
   - When a subsequent turn loads continuation (`project_native_continuation_with_compaction`), a valid compaction prefix is projected as a synthetic `(user, assistant)` summary turn followed by the uncovered tail turns verbatim. If the prefix no longer matches, projection falls back cleanly to the full durable transcript.
   - Chained compactions summarize `[existing_summary_turn, newly_eligible_delta_turns]` so summarization cost remains bounded across very long sessions.
   - When a turn applies a pre-compacted summary, `NativePromptRunner` emits a `type: "context"` diagnostic event once before the first model round.

## Consequences

- Long multi-turn Native conversations preserve key earlier facts without adding turn-start compaction latency or breaking durable transcript auditability.
- Derived compaction artifacts are safe under concurrent next-turn arrival, explicit lane resets, process restarts, and upstream summarization errors.
- Summarization runs opportunistically in the background using the turn's resolved model; if the user immediately sends another message before the background call finishes, the live turn is unaffected and pre-compaction retries after the next completed turn.
