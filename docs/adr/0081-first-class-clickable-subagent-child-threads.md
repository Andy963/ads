# ADR 0081: First-Class Clickable Subagent Child Threads

- **Status**: Accepted
- **Date**: 2026-12-01
- **Issue**: #799
- **Amends**: [ADR 0080](0080-single-lane-workspace-with-inline-reviewer-subagent.md)

## Context

[ADR 0080](0080-single-lane-workspace-with-inline-reviewer-subagent.md) simplified ADS into a single-lane workspace (`Acopilot` + `PRs`) with generic subagents across Native and ACP runtimes, rendering subagent activity as an inline 2-level collapsible `SubagentCard`. While subagent inference ran in an isolated context window, treating subagent transcripts as ephemeral summary cards caused two major usability and auditability regressions compared to T3 Code:

1. Users could not click into a subagent conversation to inspect its full prompt, reasoning chain (`thought`), streaming assistant turns, tool outputs, file patches, and errors.
2. Subagent execution details were not persisted as first-class child threads in `ads-state`, making full child transcripts disappear on page reload, WebSocket reconnect, or server restart.

## Decision

1. **First-Class Persistent Child Sessions (`ads-state` SQLite v54, `WEB_SUBAGENT_NAMESPACE`)**:
   - Add a `subagent_sessions` table in SQLite schema v54 keyed by a deterministic, collision-free, WebSocket-subprotocol-safe `child_session_id` (`subagent-<20-hex-sha256(parent_client_message_id || \0 || subagent_id)>`).
   - Record explicit lineage (`auth_user_id`, `session_id`, `parent_namespace`, `parent_chat_session_id`, `parent_logical_history_key`, `parent_lane_generation`, `parent_client_message_id`, `child_history_key`) alongside `role`, `title`, `prompt`, `runtime_id`, `model_id`, `read_only`, `transcript_mode`, `status`, `summary`, `output`, timestamps, and monotonic `revision`.
   - Persist child transcripts independently in `HistoryStore` and `SyncEventStore` under `WEB_SUBAGENT_NAMESPACE` (`"web-subagent"`), completely isolated from the parent lane's `seq` cursor, `prompt_queue`, and history.
   - Cascade-delete child `subagent_sessions`, child `history_entries`, `history_session_links`, `sync_events`, and `sync_lane_state` when the parent session is cleared or its project is deleted.

2. **Authenticated Child Thread API & Read-Only Secondary WebSocket (`ads-http`)**:
   - Expose authenticated `GET /api/subagents?sessionId=...&parentChatSessionId=...` and `GET /api/subagents/{childSessionId}?sessionId=...&afterSeq=...`, strictly scoped by `(auth_user_id, session_id)`.
   - Route WebSocket connections whose `chatSessionId` carries the `subagent-` prefix to `WEB_SUBAGENT_NAMESPACE` after verifying `(auth_user_id, session_id, child_session_id)` ownership.
   - Preserve full `thought`, `command` (including tool output), and `file_change` entries on child thread bootstrap and sync replay without stripping, while rejecting mutating client frames (`prompt`, `command`, `interrupt`, `clear_history`, etc.) with `errorInfo.code = "subagent_read_only"`.
   - Never register child sessions as shared workspace tabs or broadcast parent session switches/resets from them.

3. **Full Streaming Child Events for Native & Honest Bridging for ACP**:
   - **Native (`ads-native`)**: Keep strict isolated message history and `read_only` tool constraints in `execute_subagent_loop`, enable token streaming (`streaming: true`), capture real model reasoning (`reasoning_content` / Responses reasoning summaries), and emit `user`, `in_flight`, `thought`, `command`, `patch`/`file_change`, `delta`, `assistant_item`, `phase_complete`, `result`, and `error` events into `childSessionId` with `transcriptMode: "full_stream"`.
   - **ACP (`ads-acp`)**: Route non-primary `session/update` notifications to `AcpEventBridge::handle_child_session_update` so upstream ACP runtimes that expose child session streams upgrade cleanly to `transcriptMode: "acp_bridged"` with real child thoughts, messages, and nested tool calls. For opaque ACP tool calls that only expose a single `ToolCall` / `ToolCallUpdate`, record only genuinely captured prompt, steps, and output under `transcriptMode: "upstream_snapshot"` without fabricating synthetic reasoning or token streams.

4. **T3-Code-Style Click-Through Navigation (`client/`)**:
   - Transform `SubagentCard.vue` into a compact preview and click-through entry point showing role, title, model, status, duration, `只读` / `上游快照` badges, step count, and `查看子会话 →` CTA.
   - Add `SubagentThreadView.vue` and `useSubagentThread.ts` inside `#lane-panel-acopilot`, keeping the parent `<MainChatView>` mounted via `v-show` so parent scroll, reading lock, `rt.busy`, `rt.turnInFlight`, and `syncSequencer` invariants remain untouched.
   - Directly reuse `MainChat.vue` and `MainChatMessageList.vue` (`:read-only="true" :subagent-view="true"`) to render full child conversations (user prompt, collapsible reasoning blocks, all tool call cards with outputs, file patches, streaming assistant replies, and errors), accompanied by a breadcrumb bar (`← 返回 Acopilot`) and explicit `上游快照` notice when applicable.

## Consequences

- Restores first-class auditability for delegated subagents (including independent PR reviews) while keeping ADS's single-lane workspace architecture from ADR 0080 intact (no `Actions` lane or `ads-actions` comeback).
- Full child transcripts survive page reload, WebSocket reconnect, and server restart.
- Secondary child WebSocket connections are strictly read-only and decoupled from parent lane synchronization.
