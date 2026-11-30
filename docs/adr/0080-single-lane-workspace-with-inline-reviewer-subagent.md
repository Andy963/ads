# ADR 0080: Single-Lane Workspace with Generic Subagents and 2-Level Collapsible Cards

- **Status**: Accepted
- **Date**: 2026-11-30
- **Issue**: #787
- **Supersedes**: [ADR 0048](0048-two-role-architecture-with-actions-review-queue.md), [ADR 0049](0049-actions-lane-human-log-boundary.md), [ADR 0050](0050-review-verdicts-published-through-issue.md), [ADR 0051](0051-review-jobs-are-superseded-by-new-heads.md), [ADR 0052](0052-review-queue-execution-is-leased-per-project.md), [ADR 0054](0054-review-verdicts-hand-off-through-durable-agent-messages.md), [ADR 0059](0059-complete-review-rework-declarations.md), [ADR 0060](0060-reviewer-owned-verification-selection.md), [ADR 0061](0061-rust-agent-handoff-boundary.md), [ADR 0063](0063-mobile-three-view-workspace-swipe.md), [ADR 0066](0066-runtime-unified-actions-reviewer.md), [ADR 0078](0078-host-owned-review-action-handoff-for-acp.md)
- **Related**: [ADR 0077](0077-activity-aware-liveness-and-resilient-timeouts.md)

## Context

Under ADR 0048–0054, ADR 0066, and ADR 0078, ADS maintained a bespoke two-role architecture (`Acopilot` + `Reviewer`) spanning disconnected state surfaces (`action_jobs`, `review_queue_leases`, `agent_messages`, `role_profiles`, `ads-actions`, `ads-reviewer`, and host-owned ACP review handoff loops). For a single-user local-first coding workspace, maintaining a dedicated Reviewer role, separate Reviewer model settings, and custom PR-verdict machinery adds substantial complexity without providing benefits over standard generic subagents (as in T3 Code / Codex / Claude Code).

## Decision

1. **Single-Lane Chat Workspace (`Acopilot` + `PRs`)**:
   - Remove the `Actions` chat lane from the web workspace, along with `ActionsReviewQueue.vue`, dual-lane WebSocket connections, `AgentHandoff` cards, and cross-lane handoff retry hooks.
   - Keep `WEB_ACOPILOT_NAMESPACE` (`chat_session_id = "acopilot"`) as the single canonical conversation lane so existing user transcripts, session preferences, and resumable threads remain intact.
   - Simplify top-level workspace tabs and mobile swipe from three views to an equal two-column layout (`Acopilot` / `PRs`).
   - Remove all **Role instructions** and **Reviewer** settings UI (`RoleSettings.vue`, `ReviewerModelSettings.vue`), leaving Settings focused strictly on `Models` (`Providers`, `Runtimes`, `Chat`, `Speech`, `Correction`) and `Notifications`.
   - Remove the unused standalone Telegram Connector crate (`ads-telegram`) along with connector bearer-token authentication.

2. **Completely Remove Reviewer Role, Actions Crates, and `/api/role-profiles`**:
   - Delete `ads-actions`, `ads-reviewer`, `ads-native::reviewer`, `ads-acp::reviewer`, `ads-acp::review_handoff`, `ads-http::agent_messages`, `ads-http::routes::role_profiles`, and `ads-http::routes::actions`.
   - Stop injecting or querying `role_profiles` during prompt execution or lane routing; each lane resolves its runtime from per-lane preference (`web_lane_agent`) and the default ready runtime.
   - Preserve legacy SQLite tables non-destructively in `ads-state` so existing `state.db` files open cleanly without migration loss.

3. **Generic Subagent Support Across Native and ACP Runtimes**:
   - **Native runtime (`ads-native`)**: Expose a built-in generic `invoke_subagent` tool (`prompt`, optional `role`, optional `title`, optional `read_only`) that runs an isolated child completion loop using the parent turn's active resolved model and workspace, respects parent `Cancellation`, excludes recursive `invoke_subagent`, restricts to read-only tools (`read_file`, `search`) when `read_only: true`, and streams live coalesced `type: "subagent"` events with nested execution steps.
   - **ACP runtimes (`ads-acp`, `codex-acp`, `agy acp`)**: Bridge native ACP subagent tool calls (`ToolCall` / `ToolCallUpdate`) directly in `AcpEventBridge` into coalesced `type: "subagent"` frames (`event_id = "subagent:<tool_call_id>"`) so any subagent spawned by an ACP agent renders with the same rich collapsible card.

4. **Live `subagent` Event Stream, Persistence, and 2-Level Collapsible UI Cards**:
   - Coalesced `type: "subagent"` events persist in `SyncEventStore` and, upon terminal completion (`completed`, `failed`, `cancelled`), persist into `HistoryStore` (`role: "status"`, `kind: "subagent:<id>"`) for reconnect and page reload hydration.
   - `SubagentCard.vue` renders inline 2-level collapsible cards:
     - **Level 1**: Compact collapsible outer card displaying role badge, title, optional runtime/model badge, live/terminal status pill (`Running` / `Done` / `Failed` / `Cancelled`), elapsed duration, and 1-line summary + step count.
     - **Level 2**: Independent collapsible sections for Task Instructions (`prompt`), nested tool/execution step rows (each toggling details and monospace output), and final Markdown Result (`output`).

## Consequences

- Eliminates the entire `ads-actions` / `ads-reviewer` / `role_profiles` / `agent_messages` maintenance surface.
- Unifies delegation around generic, model-agnostic subagents across Native and ACP runtimes with a single consistent inline card experience.
- Cuts per-project WebSocket connections and frontend runtime state in half while keeping existing user conversations intact.
