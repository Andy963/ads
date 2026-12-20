# ADR 0088: Windowed History Bootstrap and On-Demand Older History Pagination

- **Status**: Accepted
- **Date**: 2026-12-20
- **Issue**: #909

## Context

ADS persists up to `DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION` (200) entries per lane session in SQLite `history_entries` (each up to 64 KiB). While `MainChatMessageList.vue` already slices the rendered DOM to the newest 30 rows (`INITIAL_MESSAGE_WINDOW = 30`) and `transcriptCache.ts` supports warm `afterSeq` resumes via `SyncEventStore`, cold opens (new device, evicted or missing `localStorage`, truncated replay fallback, or `task_resume`) still read every row from `history_entries` and shipped the full sanitized transcript in one WebSocket `history` frame—reaching ~800 KB in production sessions. Additionally, `load_bootstrap_for_lane` in `ads-http` called `HistoryStore::get` unconditionally even when a warm `afterSeq` resume succeeded and discarded the full history payload.

Shipping full histories eagerly degraded initial open latency, inflated browser memory, and pushed `localStorage` records past `MAX_RECORD_CHARS` (1,000,000 chars), causing cache drops that forced repeated full bootstraps.

## Decision

1. **Indexed Cursor Queries and Lightweight Bootstrap Probes (`ads-state`)**:
   - Add `IndexedHistoryEntry { id, entry }` and `HistoryWindow { entries, has_more, oldest_id }` to `HistoryStore`, backed by the existing composite index `idx_history_entries_session(namespace, session_id, id)`.
   - Add `HistoryStore::has_entries` (`LIMIT 1`), `HistoryStore::list_completed_client_message_ids` (reading only `role` and `kind` columns without loading `text` blobs), `HistoryStore::get_window(before_id, limit)` (descending cursor query reversed to ascending order), and `HistoryStore::latest_cd_entry_id`. All methods preserve `retired_lane_history_keys` fallback consistently with `get`.

2. **Windowed Snapshot Bootstrap and Fast `afterSeq` Resume (`ads-http`)**:
   - Add `bootstrap_limit` to `HistoryConfig` (`DEFAULT_HISTORY_BOOTSTRAP_LIMIT = 40`, configurable via `ADS_HISTORY_BOOTSTRAP_LIMIT`).
   - In `load_bootstrap_for_lane`, probe `has_entries`, check `SyncEventStore::read_after` first, and compute `completed_client_message_ids` from metadata only so warm `afterSeq` resumes never read `history_entries.text` blobs.
   - For non-subagent snapshot bootstraps (`!resumed && has_history`), load only the newest sanitized window (looping backwards in bounded batches when filtered rows like legacy `thought`/`plan` exist) and align the oldest edge to the owning `user` turn boundary within a bounded lookback (10 sanitized rows) so a turn is not split between a user prompt and its reply or failure card.
   - Serialize each item in windowed `history` frames with its monotonic SQLite row `id`, alongside `hasMore` (`bool`) and `beforeId` (`Option<i64>`). Keep `welcome.latestSeq`, `afterSeq`, `laneGeneration`, and `SUBAGENT_NAMESPACE` behavior unchanged.

3. **Lane-Scoped On-Demand Pagination RPC (`ads-http`, `client/`)**:
   - Add WebSocket request/response frames `history_page` -> `history_page_result` on the existing lane socket (matching `session_list` -> `session_list_result`):
     - Request: `{ type: "history_page", payload: { beforeId, limit?, requestId? } }` (`beforeId >= 1`, `limit` clamped to `1..=100`, default `40`).
     - Response (unsequenced, orthogonal to `afterSeq` / `SyncEventStore`): `{ type: "history_page_result", requestId, laneGeneration, items, hasMore, beforeId, error? }`.
   - Offload SQLite reads to `tokio::task::spawn_blocking`. Older pages omit tail-only fresh-status trimming while reusing the same sanitization and `/cd` deduplication rules.

4. **Stable Client Message IDs, `transcriptCache` Continuity, and Scroll-Anchored Prepending (`client/`)**:
   - Share `convertHistoryItemsToChatItems` between `history` and `history_page_result` in `wsMessage.ts`. When wire items carry a positive integer SQLite `id`, derive fallback message IDs using `r<id>` (`h-u-r<id>`, `h-a-r<id>`, etc.) so prepended pages never collide with newer pages; preserve explicit IDs (`clientMessageId`, assistant item identity, subagent cards) and keep index fallbacks when `id` is absent for fixture backwards compatibility.
   - Track `hasOlderHistory`, `loadingOlderHistory`, `olderHistoryBeforeId`, and `olderHistoryRequestId` on `ProjectRuntime`, guard `history_page_result` against stale `requestId` or mismatched `laneGeneration`, deduplicate by ID on prepend, and reset pagination state on `session_reset`, `clear_history`, session switch, or disconnect.
   - Persist optional backwards-compatible `hasOlderHistory` and `olderHistoryBeforeId` in `transcriptCache.ts` so warm `afterSeq` resumes across page reloads retain older-history pagination state without re-downloading full snapshots.
   - Extend `MainChatMessageList.vue` so reaching the top sentinel expands local hidden messages first (`loadedStart > 0`), then triggers `@load-older-history` when `hasOlderHistory` is true, revealing newly prepended rows while preserving the visible scroll anchor.

## Consequences

- Cold opens and cache misses transfer only the newest ~40 sanitized entries instead of up to 200 entries (~800 KB), substantially reducing initial WS payload size, parse time, and browser memory.
- Warm `afterSeq` resumes avoid scanning `history_entries.text` blobs completely while preserving exact replay cursors and pagination metadata across reloads.
- Scrolling up lazily loads older pages in bounded chunks with stable message keys and scroll position, without changing the `SyncEventStore` / `afterSeq` protocol or introducing a duplicate HTTP lane-authorization surface.
