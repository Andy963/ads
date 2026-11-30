# ADR 0080: Single-Lane Workspace with Inline Read-Only Reviewer Subagent and 2-Level Collapsible Cards

- **Status**: Accepted
- **Date**: 2026-11-30
- **Issue**: #787
- **Supersedes**: [ADR 0048](0048-two-role-architecture-with-actions-review-queue.md), [ADR 0049](0049-actions-lane-human-log-boundary.md), [ADR 0050](0050-review-verdicts-published-through-issue.md), [ADR 0051](0051-review-jobs-are-superseded-by-new-heads.md), [ADR 0052](0052-review-queue-execution-is-leased-per-project.md), [ADR 0054](0054-review-verdicts-hand-off-through-durable-agent-messages.md), [ADR 0059](0059-complete-review-rework-declarations.md), [ADR 0061](0061-rust-agent-handoff-boundary.md), [ADR 0063](0063-mobile-three-view-workspace-swipe.md), [ADR 0078](0078-host-owned-review-action-handoff-for-acp.md)
- **Related**: [ADR 0040](0040-developer-supervised-reviewer.md), [ADR 0060](0060-reviewer-owned-verification-selection.md), [ADR 0065](0065-semantic-feature-branches-and-pr-linked-issues.md), [ADR 0066](0066-runtime-unified-actions-reviewer.md), [ADR 0077](0077-activity-aware-liveness-and-resilient-timeouts.md)

## Context

Under ADR 0048–0054 and ADR 0078, a single PR review spanned six disconnected state surfaces: `action_jobs`, `review_queue_leases`, `agent_messages`, `prompt_queue`, GitHub Issue comments, and in-memory `active` sets. Every cross-lane handoff introduced failure modes—ignored lease renewal errors, leaked active markers on panic, head-SHA-blind dispatch deduplication, zombie job acknowledgements after restarts, dropped or failed handoff wakes, and brittle cross-job rework declaration matching.

For a single-user local-first service, the four properties that actually matter for independent code review are:
1. Clean, isolated context (no Developer conversation leakage),
2. Strict read-only inspection and verification boundaries,
3. Exact commit pinning (`base..head` + single backing Issue + PR verification) with auditable Issue comment publication,
4. Independent Reviewer model/runtime profile (`role_profiles` where `role = 'reviewer'`).

All four properties are satisfied directly by an in-turn read-only **Reviewer subagent** (returning to the spirit of ADR 0040) without maintaining a second chat lane, background review queue, project lease, or cross-lane message state machine.

## Decision

1. **Single-Lane Chat Workspace (`Acopilot` + `PRs`)**:
   - Remove the independent `Actions` chat lane from the web workspace, along with `ActionsReviewQueue.vue`, dual-lane WebSocket connections, `AgentHandoff` cards, and `retry_agent_message`.
   - Keep `WEB_ACOPILOT_NAMESPACE` (`chat_session_id = "acopilot"`) as the single canonical conversation lane so existing user transcripts, session preferences, and resumable threads remain intact.
   - Remove the editable **Role instructions** tab (`RoleSettings.vue`) from desktop Settings and the mobile navigation drawer, and stop injecting legacy database `role_profiles.system_prompt` into Acopilot chat turns; the inline Reviewer subagent uses its built-in read-only review system prompt (`ads_reviewer::DEFAULT_REVIEWER_SYSTEM_PROMPT`) while exposing independent Reviewer runtime, model, and reasoning-effort settings under `Settings -> Models -> Reviewer` (`ReviewerModelSettings.vue`).
   - Mobile horizontal workspace swipe and top-level workspace tabs simplify from three views (`Acopilot` / `Actions` / `PRs`) to an equal two-column layout (`Acopilot` / `PRs`).
   - Remove the unused standalone Telegram Connector crate (`ads-telegram`) along with connector bearer-token authentication and connector WebSocket exemptions.

2. **Retire Background Review Queue and Cross-Lane Handoff Services**:
   - Remove `ReviewQueue`, project-level review leases, head-supersede machinery, `AgentMessageService`, and `publish_actions_lane_message` from `ads-server` and `ads-http`.
   - Retire `/api/actions/jobs` (`410 Gone`) alongside the previously retired `/api/actions/*` endpoints.
   - Preserve legacy SQLite tables (`action_jobs`, `agent_messages`, `review_queue_leases`) non-destructively so existing state databases open cleanly; update the default Acopilot role prompt via migration to describe inline subagent `review_action`.

3. **Inline Read-Only Reviewer Subagent (`ads-actions::subagent`)**:
   - `review_action` executes the read-only Reviewer subagent synchronously inside the calling turn across both Native (`NativePromptRunner`) and ACP (`AcpPromptRunner` via host-owned ```` ```ads-review-action ```` envelopes).
   - The subagent pins the exact branch, PR, backing Issue, `base_commit`, `head_commit`, diff, related contexts, and ADRs via `default_target_resolver`, invokes the configured Reviewer role profile via `build_deferred_reviewer_runner` (Native `run_reviewer_inspection` or ACP `run_acp_review`), revalidates that `HEAD` has not drifted before accepting `PASS`, publishes the structured `<!-- ads:review-verdict -->` comment to the GitHub Issue, and returns the structured verdict directly to the calling Developer turn.
   - Parent turn cancellation propagates immediately to the subagent via `Cancellation`.
   - Optional `rework` / notes context may still be passed to the Reviewer as informational context, but cross-job `prior_job_id` hard conflicts are removed because the Developer retains full turn context.

4. **Live `subagent` Event Stream, Persistence, and 2-Level Collapsible UI Cards**:
   - During execution, the subagent emits coalesced `type: "subagent"` events (`event_id = "subagent:<id>"`) through `PromptRunContext` into `SyncEventStore` and WebSocket frames, capturing subagent metadata, status, timing, target links, live execution/verification steps, and verdict/defects.
   - On terminal completion (`pass`, `reject`, `incomplete`, `failed`, `cancelled`), the server persists the final subagent snapshot into `HistoryStore` (`role: "status"`, `kind: "subagent:<id>"`) so cards restore faithfully on reconnect and reload.
   - The client renders `kind: "subagent"` items via `SubagentCard.vue` as T3 Code-style **2-level collapsible cards**:
     - **Level 1**: Compact collapsible outer card displaying subagent role, PR/Issue target, runtime/model badge, live/terminal status badge, elapsed duration, and 1-line summary.
     - **Level 2**: Nested collapsible execution/verification step rows (each revealing tool/command details and monospace output) and a collapsible Verdict & Findings section (summary + structured defect list).

## Consequences

- Eliminates the entire class of cross-lane handoff, lease-renewal, supersede, and stuck-active-queue failure modes while preserving clean-room read-only review isolation and independent Reviewer model selection.
- Reduces per-project WebSocket connections and frontend runtime state in half (one chat lane instead of two).
- Keeps all review activity, verification steps, and verdicts visible inline inside the turn that triggered them without switching tabs or losing context.
