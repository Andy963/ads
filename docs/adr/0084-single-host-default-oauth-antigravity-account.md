# ADR 0084: Single Host-Default Google OAuth Antigravity Account

- **Status**: Accepted
- **Date**: 2026-12-03
- **Issue**: #822
- **Supersedes**: [ADR 0083](0083-uniform-isolated-antigravity-accounts-and-switchable-default.md)
- **Related**: [ADR 0073](0073-agy-driver-and-acp-prompt-runner.md), [ADR 0074](0074-dynamic-runtime-autoprobing-and-multi-account-switcher.md), [ADR 0075](0075-unify-codex-and-antigravity-on-acp-and-scope-providers-to-native.md)

## Context

[ADR 0083](0083-uniform-isolated-antigravity-accounts-and-switchable-default.md) managed multiple isolated Antigravity (`agy`) profiles under `<state_dir>/providers/agy/<sha256>/`, persisted account records and default pointers in `kv_state`, supported four authentication methods (personal OAuth, GCP Enterprise OAuth, Gemini API key, and Agent Platform), and bidirectionally synced credentials with host `~/.gemini/antigravity-cli/`.

In practice, ADS deployments only need a single Antigravity account authenticated via personal Google OAuth (`oauth-personal`). Maintaining isolated profile directories, credential mirroring, switchable default pointers, ephemeral `/usage` staging directories, multi-account CRUD endpoints, and multi-account UI pickers added significant state, failure modes, and UI clutter with no practical benefit compared to reusing the host `~/.gemini/antigravity-cli/` session directly (just as `Codex` reuses `CODEX_HOME`).

## Decision

1. **Single Host-Default Google OAuth Runtime (`ads-acp`)**:
   - Remove `AgyIsolatedProfile`, `AgyProfileMode`, `AgyAuthMethod` non-OAuth variants, `AgyAuthConfig`, isolated profile preparation/symlinking, one-time host import, host credential sync, and ephemeral `/usage` home staging.
   - Run `agy acp` and `agy -p "/usage" --output-format json` directly against the host default `~/.gemini/antigravity-cli/` directory, setting `AGY_ACP_FORCE_FILE_STORAGE=1` and a fallback `SSH_CONNECTION` so headless daemon sign-in and probing consistently use file-backed OAuth tokens without requiring a desktop keyring, while stripping ambient `GEMINI_API_KEY` / `GOOGLE_API_KEY` overrides.
   - Provide an explicit `AgyDriverConfig::host_gemini_dir` override exclusively for test isolation.
   - Sign-out (`clear_host_agy_oauth_credentials`) removes OAuth token files from `antigravity-cli/` (and legacy `antigravity-acp/`) while preserving `settings.json`, `brain/`, `conversations/`, and logs.

2. **Simplified Single-Account HTTP Registry & Legacy State Cleanup (`ads-http`)**:
   - Replace the multi-account `BTreeMap` in `RuntimeRegistry` with a single host-default `agy` runtime (`agent_id = "agy"`, `account_id = "default"`, `auth_method = "oauth-personal"`).
   - Remove multi-account HTTP routes (`POST /api/runtimes/agy/accounts`, `DELETE /api/runtimes/agy/accounts/{account_id}`, `POST /api/runtimes/agy/accounts/{account_id}/default`) and simplify `RuntimeAgentDescriptor` / `AgyAccountView`.
   - Retain single-account lifecycle routes (`GET /api/runtimes/agy/accounts`, `POST /api/runtimes/agy/usage`, and `login/start`, `login/complete`, `login/cancel`, `logout`, `refresh`, `usage` on `default`).
   - Normalize legacy `"agy:*"` runtime IDs to `"agy"` at routing/session boundaries so historical lanes and subagent transcripts continue working cleanly.
   - On `RuntimeRegistry::new` startup, clean up legacy multi-account state in SQLite (`web_agy_accounts`, `web_agy_default_account`, non-default `web_agy_usage_quota`, `runtime:agy` rows in `web_upstream_credentials`), normalize `web_lane_agent` values matching `agy:*` to `agy`, and delete `<state_dir>/providers/agy/` on disk without touching host `~/.gemini/antigravity-cli/`.

3. **Streamlined Settings & Model Picker UI (`client`)**:
   - Render a single **Antigravity account** card in **Settings -> Runtimes** supporting Google OAuth sign-in (with **Open sign-in page**, **Copy sign-in link**, code paste, **Connect**, **Cancel**), **Query usage**, **Refresh models**, **Re-authenticate**, and **Sign out**.
   - Remove Add/Delete account dialogs, Set as default, Default/Active badges, API-key/GCP auth forms, and the secondary Antigravity account picker in `MainChatModelSelectors.vue` so `Antigravity` appears as one flat runtime option alongside `Native` and `Codex`.

## Consequences

- **Simpler architecture**: Eliminates ~2,000+ lines of multi-account isolation, credential mirroring, and non-OAuth code across Rust and Vue.
- **Direct CLI parity**: Web UI sign-in, sign-out, ACP sessions, subagent transcript discovery, and `/usage` queries all share the exact same host `~/.gemini/antigravity-cli/` state with zero drift.
- **Breaking API/state change**: Multi-account CRUD routes and non-OAuth Antigravity configurations are removed; legacy multi-account DB rows and `<state_dir>/providers/agy/` directories are deleted automatically on startup.
