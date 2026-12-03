# ADR 0083: Uniform Isolated Antigravity Accounts, Switchable Default Account, Host Credential Sync, and Per-Account Usage Quota

- **Status**: Superseded by [ADR 0084](0084-single-host-default-oauth-antigravity-account.md)
- **Date**: 2026-12-02
- **Issue**: #815
- **Related**: [ADR 0073](0073-agy-driver-and-acp-prompt-runner.md), [ADR 0074](0074-dynamic-runtime-autoprobing-and-multi-account-switcher.md), [ADR 0075](0075-unify-codex-and-antigravity-on-acp-and-scope-providers-to-native.md)

## Context

[ADR 0074](0074-dynamic-runtime-autoprobing-and-multi-account-switcher.md) split Antigravity (`agy`) management into two asymmetrical kinds of accounts:

1. A fixed, hardcoded virtual `HostDefault` slot (`account_id = "default"`, `agent_id = "agy"`) pointing directly at the host user's `~/.gemini/antigravity-cli/` directory, which could not be signed out or deleted from the Web UI and could not be replaced by another saved account.
2. User-created isolated accounts (`agy:<account_id>`) stored under `<state_dir>/providers/agy/<sha256>/`, which could not be promoted to default and were blocked from running `agy -p "/usage"` because the root `agy` CLI reads `$HOME/.gemini/antigravity-cli/`.

In addition, PR #812 removed the **Copy sign-in link** action from the Antigravity OAuth sign-in panel, leaving mobile PWA and cross-browser users without a one-tap way to copy the Google OAuth URL.

## Decision

1. **Uniform Isolated Storage for Every Antigravity Account (`ads-acp`, `ads-http`)**:
   - Store every managed Antigravity account uniformly as an isolated profile under `<state_dir>/providers/agy/<sha256(account_id)>/` persisted in `kv_state` (`web_agy_accounts`), removing the hardcoded unmanageable `HostDefault` entry from `RuntimeRegistry`.
   - Run a one-time, non-destructive startup migration tracked by a persistent `kv_state` sentinel (`web_agy_default_account` / `host_import_v1`): if host `~/.gemini/antigravity-cli/` (or legacy `~/.gemini/antigravity-acp/`) already holds OAuth credential files, copy only those token files (`0600`) into a newly created isolated managed account and mark it as the default account without modifying host settings, transcripts, or history. Because the sentinel persists across deletions, manually deleting the imported account never recreates it on restart.
   - Every managed account supports the full lifecycle uniformly: Sign in / Re-authenticate, Sign out, Refresh models, Set as default, Query usage (for OAuth accounts), and Delete account.

2. **Switchable Default Account & Dynamic `"agy"` Compatibility (`ads-http`, `ads-acp`)**:
   - Persist `default_account_id` in `kv_state` (`web_agy_default_account` / `account_id`) while maintaining the invariant that at most one managed account has `isDefault: true` (creating the first account automatically marks it default; deleting the current default account automatically promotes the next ready/available managed account or clears the pointer if none remain).
   - Expose authenticated `POST /api/runtimes/agy/accounts/{account_id}/default` to switch the default account.
   - Keep each managed account's independent runtime ID (`agy:<account_id>`) stable so multiple accounts remain independently selectable across chat lanes, while dynamically resolving legacy/default `"agy"` references (existing lane preferences, default model resolution, WebSocket `set_agent`, and `/api/runtimes/agy/usage` fallback) to the current `default_account_id`.
   - Expose `isDefault` on `RuntimeAgentDescriptor` (HTTP and WebSocket `agents` frames) so clients badge and prioritize the default Antigravity account by `isDefault` rather than hardcoding `agent.id === "agy"`.

3. **Atomic Host Credential Sync for the Default OAuth Account (`ads-acp`, `ads-http`)**:
   - When switching an OAuth account to Default, completing OAuth sign-in on the current Default account, or promoting an OAuth account after deleting the previous Default, atomically write (`0600` temp file + rename) that account's OAuth token files into host `~/.gemini/antigravity-cli/` and remove stale token filenames while preserving `settings.json`, `brain/`, `conversations/`, `log/`, and all other host CLI data.
   - When signing out the current Default OAuth account (or deleting it with no OAuth replacement), remove synced token files from host `~/.gemini/antigravity-cli/` so the host `agy` CLI does not silently retain stale credentials.
   - All host credential sync and clear operations serialize behind `RuntimeRegistry::mutation_lock` and resolve the host `.gemini` root from `$HOME` (or an explicit config override in tests) rather than `GEMINI_HOME`, preventing isolated subprocesses from redirecting host sync.

4. **Per-Account Isolated `/usage` Queries (`ads-acp`, `ads-http`)**:
   - Support official `agy -p "/usage" --output-format json` on every isolated OAuth account (`oauth-personal` and `oauth-business`) by staging only that account's token files (`0600`) and `settings.json` inside an ephemeral `0700` home directory under the profile's `tmp/` directory, running `agy` with isolated `HOME` / `GEMINI_HOME` / `AGY_ACP_FORCE_FILE_STORAGE=1`, and deleting the ephemeral directory via an RAII guard upon completion.
   - Keep API-key accounts (`gemini-api-key`, `agent-platform`) explicitly rejected (`400 Bad Request`) without spawning `agy`.

5. **Web UI Restoration & Uniform Controls (`client/`)**:
   - Restore `copyTextToClipboard` and the **Copy sign-in link** action row (`data-testid="agy-login-copy-${account.id}"`) inside `.agyLoginActionList` in `AntigravityAccountsPanel.vue` with transient `Copied` state and accessible status/error feedback.
   - Replace hardcoded `HostDefaultIcon` / `"Host default"` checks with a `Default` badge driven by `isDefault` in `AntigravityAccountsPanel.vue` and `MainChatModelSelectors.vue`, add **Set as default** (`data-testid="agy-set-default-${account.id}"`) for non-default accounts, and enable **Sign out** and **Delete account** uniformly across all accounts.

## Consequences

- Users manage every Antigravity account uniformly (including signing out, switching default, querying per-account 5h/weekly quota, and deleting) while preserving host `agy` CLI alignment for the chosen default OAuth account.
- Existing host OAuth logins upgrade seamlessly with zero SQLite schema changes (`STATE_SCHEMA_VERSION` remains unchanged) and zero disturbance to `~/.gemini/antigravity-cli/` history or settings.
- Legacy `"agy"` lane preferences and API callers continue working without migration by resolving dynamically to the active default account.
- Mobile PWA and remote browser users regain one-tap OAuth URL copying during headless Google sign-in.
