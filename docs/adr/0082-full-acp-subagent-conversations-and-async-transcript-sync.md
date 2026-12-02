# ADR 0082: Full ACP Subagent Conversations and Asynchronous Transcript Synchronization

- **Status**: Accepted
- **Date**: 2026-12-02
- **Issue**: #809
- **Amends**: [ADR 0081](0081-first-class-clickable-subagent-child-threads.md)

## Context

[ADR 0081](0081-first-class-clickable-subagent-child-threads.md) established first-class persistent child sessions (`subagent_sessions`, `WEB_SUBAGENT_NAMESPACE`) and clickable child thread navigation, but full conversation streaming was only wired end-to-end for `ads-native`. In production usage on ADS's primary ACP runtimes (`agy acp` and `codex-acp`), clicking a subagent card still opened a near-empty thread showing only the initial prompt, inaccurate spawn-only duration, duplicate role/title labels, and a yellow `upstream_snapshot` disclaimer banner:

1. **Antigravity ACP (`agy`) asynchronous subagent lifecycle**: `invoke_subagent` returns `status: "completed"` within a few seconds as soon as the background child conversation is spawned, while the child executes independently for minutes and reports back via `send_message`. `AcpEventBridge` treated the spawn tool completion as subagent termination, parent-turn finalization prematurely failed background children, and ADS never read `<acp_dir>/conversation_summaries.db` or `brain/<conversationId>/.system_generated/logs/transcript.jsonl` (`transcript_full.jsonl`).
2. **Codex ACP (`codex-acp`) capability negotiation and native protocol**: `@agentclientprotocol/codex-acp` only activates `StandardSubagentEventRouter` when the client advertises `clientCapabilities.subagents: {}` during `initialize`. Without it, `codex-acp` stayed in hidden mode (`spawnAgent` with `rawOutput: null`), and `ads-acp` lacked parsers for `subagent_update`, `session_message`, `session_message_chunk`, `session_info_update`, and child `config_option_update`.
3. **Preview card and child thread UX defects**: `SubagentCard.vue` fell back to echoing the user prompt when `summary`/`output` were empty, repeated identical `role` and `title` strings, omitted `reasoningEffort`, and `MainChatMessageList.vue` expanded every completed reasoning (`thought`) block by default in `subagentView`.

## Decision

1. **SQLite State Schema v55 (`ads-state`)**:
   - Extend `subagent_sessions` with `reasoning_effort`, `upstream_session_id`, `parent_upstream_session_id` (omitted from JSON serialization), `transcript_path` (omitted from all JSON serialization to prevent host filesystem path disclosure), `background_async`, and `ingested_step_count`.
   - Add `advance_subagent_ingested_steps` for monotonic incremental cursor persistence, update-only `update_synced_subagent_session` (preventing TOCTOU resurrection of concurrently cleared/deleted rows and keeping explicit `cancelled` status sticky), and `HistoryStore::upsert_status_by_kind` so parent `subagent:<childSessionId>` cards update in place at `history_key_for_generation(parent_logical_history_key, parent_lane_generation)` without duplicating rows or losing chronological position.
   - Update `finalize_running_subagent_sessions_for_parent_turn(..., include_background_async)` so clean parent turn completion preserves `background_async = 1` children while explicit user cancellation still terminates them.
   - Allow higher-revision `upsert_subagent_session_checked` calls to reopen a child for follow-up turns (`completed -> running`) or repair post-restart interrupted rows (`failed -> completed`, cleaning up stale restart error rows), while rejecting stale revisions before parent history/WS updates.

2. **Codex ACP Native Subagent Protocol (`ads-acp`)**:
   - Advertise `clientCapabilities.subagents = {}` in `CodexDriver::client_capabilities`.
   - Parse `subagent_update` (plus v1 `subagent_spawned` / `subagent_state_update`), `session_message`, `session_message_chunk`, `session_info_update`, `state_update`, and child `config_option_update` in `ads-acp::protocol` and bridge them in `AcpEventBridge` directly into first-class child sessions (`transcriptMode: "acp_bridged"`), including child model/reasoning effort metadata, unified file diffs persisted on completion, outbound direction guards, and multi-turn follow-up prompts with unique per-turn `client_message_id`s.

3. **Antigravity ACP Live Transcript Watcher and On-Demand HTTP Backfill (`ads-acp`, `ads-http`, `ads-server`)**:
   - Keep `agy` and isolated multi-account `agy:<account_id>` `invoke_subagent` calls marked `background_async = true` in `running` state past spawn tool completion, separate `TypeName` (`role`) from `Role` (`title`), ignore `"inherit"` as an unresolved model name, and strip internal bridge fields (`transcriptPath`, `parentUpstreamSessionId`, `agyDataDirs`, `backgroundAsync`) unconditionally before WebSocket broadcast.
   - Implement `ads_acp::agy_transcript` to discover child transcripts strictly confined within canonicalized per-account AGY data directories (excluding globally claimed upstream IDs, rejecting traversal/out-of-root paths, requiring strict `invoke_subagent` pairing, and enforcing workspace/length guards on fallback discovery), query `conversation_summaries.db` in non-blocking read-only mode, hydrate `truncated_fields` from sibling `transcript_full.jsonl`, and incrementally map `SYSTEM_MESSAGE`, `USER_INPUT`, `PLANNER_RESPONSE`, and bounded `GENERIC` tool outputs/diffs into valid JSON child history entries.
   - Run a deduplicated per-child `SubagentSyncRegistry` watcher in `ads-http` (500ms poll, 90s discovery timeout, 60m ceiling, canceled on session clear/project delete/server shutdown, offloading all disk and SQLite work onto `spawn_blocking`) serialized by per-child async locks with idempotent on-demand backfill in `GET /api/subagents/{childSessionId}` so historical and post-restart cards recover complete transcripts automatically.

4. **Card Preview Density and Default-Collapsed Completed Thoughts (`client/`)**:
   - Redesign `SubagentCard.vue` and `SubagentThreadView.vue` to deduplicate identical `role` and `title` strings, display `runtimeId · modelId · reasoningEffort`, remove the `上游快照` pill and yellow disclaimer banner, and render either the active running step or a 2–3 line cleaned conclusion preview without ever echoing the user prompt.
   - Default completed `thought` blocks in `MainChatMessageList.vue` (`subagentView`) to collapsed with a one-line preview while keeping active streaming thoughts visible until completion.

## Consequences

- All three ADS runtimes (`ads-native`, `codex-acp`, and `agy acp`) now produce durable, full-fidelity subagent conversations with accurate models, reasoning traces, tool outputs, file diffs, and real elapsed durations.
- Asynchronous `agy` subagents continue streaming live updates across parent turns and automatically recover full transcripts on detail fetch after server restarts without leaking host file paths over HTTP or WebSocket.
- Parent cards stay scannable and free of duplicate titles or echoed prompts, while child conversations foreground conclusions alongside expandable reasoning and tool details.
