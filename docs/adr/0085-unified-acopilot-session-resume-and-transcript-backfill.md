# ADR 0085: Unified Acopilot Session Resume Picker and Transcript Backfill Across Antigravity, Codex, and Native Runtimes

## Status

Accepted

## Context

After migrating to the Rust server (`rust-server`) and consolidating chat into the single `acopilot` lane (ADR 0080), reconnect and cross-tab message synchronization are handled automatically by `SyncEventStore` (`afterSeq` and `laneGeneration`). However, the top-right "Resume session" action (`lane-resume-thread`) remained broken due to three architectural gaps:

1. The frontend `useLaneRuntimeBridge` gated `SessionResumePicker.vue` behind `activeChatLane === "actions"`, causing clicks on `acopilot` to bypass the picker and emit a blind `task_resume` frame with no `threadId`, while `App.vue` still passed retired `actions` runtime bindings to the picker.
2. The Rust WebSocket dispatcher (`ads-http/src/ws.rs`) did not handle `"session_list"` or `"task_resume"` frames, silently ignoring both and leaving the UI cleared and locked on `"正在恢复上下文…"`.
3. `clear_history` treated both "New session" (`mode: "new_session"`) and explicit "Clear session" identically via `reset_lane_state` / `clear_logical_lane`, and `ads-native` stored turns in `native_transcript_turns` under a SHA-256 `transcript_id` without a queryable session index or per-lane transcript override.

## Decision

1. **Single-Lane Acopilot Session Picker**:
   - Remove retired `actions`-lane gating from `useLaneRuntimeBridge.ts` and `App.vue` so the top-right "Resume session" action always opens `SessionResumePicker.vue` bound to `acopilotActiveAgentId` and `resumeAcopilotThread`.
   - Remove the obsolete blind auto-pick latest row (`session-picker-latest`) so users explicitly choose a target session.

2. **Read-Only Multi-Runtime Session Catalog (`session_list` -> `session_list_result`)**:
   - Implement zero-model-call, locally backed session enumeration in `ads-http/src/session_resume.rs` and `ads-acp` scoped to the lane's active runtime (`agy`, `codex`, or `native`), workspace `cwd` (with optional `includeAllCwds`), search query, and offset cursor pagination:
     - `agy`: read-only SQLite query against `<acp_dir>/conversation_summaries.db`, filtering `parent_conversation_id = ''` and `killed = 0` to exclude subagent child conversations.
     - `codex`: scan `$CODEX_HOME/sessions/**/rollout-*.jsonl` for `session_meta` (excluding child subagent rollouts where `source` carries `subagent` and skipping non-matching workspaces after header parsing) and user/assistant messages within a bounded scan budget while filtering synthetic instruction/environment wrappers; exact `session_meta` ID verification is enforced on resume.
     - `native`: query a new SQLite `native_sessions` index table (state schema v56) scoped strictly to `auth_user_id`, with opportunistic legacy discovery of existing `native_transcript_turns` belonging to the authenticated user's projects.

3. **Native Runtime Rebinding and Authoritative Transcript Backfill (`task_resume`)**:
   - Reject `task_resume` with `errorInfo.code = "resume_busy"` when a turn is currently running on the lane (and keep frontend running-turn state intact on `resume_busy`).
   - Otherwise, acquire the lane reset barrier and locks, validate target session existence and ownership, discard any live ACP subprocess for the old generation, advance `lane_generation`, and perform two synchronized updates:
     - **Runtime rebinding**: for `agy` and `codex`, persist the target session ID into `kv_state` (`web_acp_thread`) under the new generation's storage key so the next turn attaches via native `session/resume` or `session/load` without lossy history text injection; for `native`, persist the target `transcript_id` into `kv_state` (`web_native_transcript`) read by `NativePromptRunner::resolve_transcript_id`.
     - **UI history backfill**: extract clean readable user/assistant messages from the runtime's local transcript (`agy` `transcript.jsonl` hydrated with `transcript_full.jsonl`, `codex` `rollout-*.jsonl`, or `native` `native_transcript_turns`, stripping synthetic wrappers such as `<USER_REQUEST>`, `[Recent Conversation History]`, and `<recalled_memory>`), persist them into the new generation's `history_entries`, broadcast `session_reset` (`source: "task_resume"`), and emit authoritative `welcome` (`contextMode: "thread_resumed"`, `threadId`) and `history` frames to both the initiating client and peer tabs.

4. **Distinct Archival vs. Deletion Semantics for `clear_history`**:
   - `clear_history` with `mode: "new_session"` archives the active Native session (`archived_at`) while keeping `native_transcript_turns` intact and discards any live ACP subprocess so prior sessions remain selectable in `SessionResumePicker`.
   - Explicit `clear_history` without `mode: "new_session"` deletes the active Native session's `native_transcript_turns`, `native_sessions` row, and override key, and clears the active ACP lane's persisted session binding.

## Consequences

- Users on desktop and mobile can browse and resume prior `agy`, `codex`, or `native` sessions for the active workspace (or across workspaces) with both native model context continuity and immediate visual transcript backfill across all open tabs.
- State database schema advances from v55 to v56 (`native_sessions` table and `idx_native_sessions_user_updated` index).
- Backfilled chat history intentionally focuses on readable user and assistant prose rather than replaying historical raw tool execution blocks, keeping bootstrap payloads compact and predictable.
