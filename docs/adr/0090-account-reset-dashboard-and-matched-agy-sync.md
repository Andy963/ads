# ADR 0090: Manual-First Account Reset Dashboard with Matched Antigravity Quota Sync

- **Status**: Accepted
- **Date**: 2026-12-29
- **Issue**: #949
- **Related**: [ADR 0084](0084-single-host-default-oauth-antigravity-account.md), [ADR 0086](0086-delayed-prompt-queue-and-agy-quota-auto-resume.md)

## Context

Under [ADR 0084](0084-single-host-default-oauth-antigravity-account.md), ADS intentionally runs a single host-default Antigravity OAuth session (`~/.gemini/antigravity-cli/`) without storing multiple OAuth credential profiles or switching accounts programmatically. In addition, users frequently rotate manually across multiple accounts (Antigravity, Codex, Claude, or other providers) across ADS and external CLI tools.

Previously, ADS only stored a single active-session cache entry (`web_agy_usage_quota["default"]` in `kv_state`), which is intentionally deleted upon sign-out, account switch, or startup legacy cleanup. As a result, once a user signed out of an exhausted account, ADS retained no record of when that account's 5-hour or weekly cooldown window would reset, forcing manual sign-in checks or external spreadsheets.

## Decision

1. **Pure Credential-Free Reset Dashboard (`ads-state`, schema version `56 -> 57`)**:
   - Add a host-global SQLite table `account_reset_records` in `state.db` (`ensure_account_reset_tables` and `migrate_state_57`) storing only non-secret observability metadata: `id`, `name`, `provider`, `account_email`, `note`, `five_hour_reset_at`, `five_hour_exhausted`, `weekly_reset_at`, `weekly_exhausted`, optional `agy_quota_json`, `last_synced_at`, `created_at`, and `updated_at`.
   - Keep `account_reset_records` strictly decoupled from `web_agy_usage_quota["default"]`: signing out of Antigravity continues clearing the active runtime cache and host OAuth credentials per ADR 0084 while preserving all dashboard records.
   - Store zero OAuth tokens, API keys, or isolated profile paths, and expose no account-switching actions.

2. **Manual-First CRUD API (`ads-http`)**:
   - Expose authenticated REST routes under `/api/account-resets` (`GET`, `POST`) and `/api/account-resets/{record_id}` (`PATCH`, `DELETE`).
   - Support partial updates with explicit nullable timestamp semantics (`Option<Option<i64>>`).
   - Clear stale `agy_quota_json` and `last_synced_at` whenever a user manually updates reset timestamps/exhaustion flags, changes `provider` away from `agy`, or changes the effective match email, while preserving synced AGY quota detail when editing only `note` or display alias with an unchanged match email.
   - Hydrate newly created `provider = 'agy'` records matching the race-verified active host Antigravity account from the cached `/usage` snapshot when no manual window fields are provided or when `syncFromActiveAgy: true` is sent (and support `syncFromActiveAgy: true` on `PATCH` when filling from the active AGY session).

3. **Matched-Only Antigravity `/usage` Auto-Sync (`ads-http`)**:
   - Hook `RuntimeRegistry`'s verified, race-checked `/usage` persistence paths (`query_agy_account_usage` and `store_agy_usage_snapshot_if_current`) to call `sync_matched_agy_account_reset_records`.
   - Match only pre-existing `provider = 'agy'` records whose normalized lowercase `account_email` (or `name` when `account_email` is empty) matches the confirmed host Antigravity email after `disk_email_before == disk_email_after` race validation.
   - Ignore `<= 0` (`1970-01-01T00:00:00Z`) sentinel reset timestamps returned by Antigravity for untouched model-group buckets.
   - Update summary 5-hour/weekly exhaustion and reset timestamps plus structured per-group `agy_quota_json` and `last_synced_at`, preserving user-authored `name` and `note`.
   - Never auto-create records for unregistered accounts and never run sync when an on-disk email race is detected.

4. **Frontend Reset Dashboard (`client`)**:
   - Mount `AccountResetBoard.vue` inside **Settings -> Runtimes** (`AntigravityAccountsPanel.vue`) with a pure state/parser helper (`client/src/lib/accountResetBoard.ts`).
   - Compute live status client-side on a 30-second interval with weekly-blocks-5h precedence (a cooling weekly exhaustion keeps an account blocked even after its 5-hour window elapses), priority sorting (ready/reset first, then soonest 5-hour recovery, then weekly cooldown), date-time-first editing (with visible iOS Safari picker chrome, live auto-calculated remaining duration preview, and auto-cooling on future date selection), quick `+5h` / `+7d` / `Mark ready` actions, full one-click current Antigravity fill (email, tier, and 5h/weekly quota windows with on-demand `/usage` fetch when uncached), and live reload after Antigravity `Query usage` refreshes.

## Consequences

- **Positive**: Users gain a durable, mobile- and desktop-friendly reset dashboard across multiple manual accounts without violating ADR 0084's single-account OAuth boundary, while pre-registered Antigravity accounts automatically stay accurate whenever `/usage` refreshes.
- **Trade-offs**: Because offline accounts are never polled, elapsed reset windows are shown as reset-elapsed estimates rather than verified live percentages until the user signs back into that account and refreshes quota.
