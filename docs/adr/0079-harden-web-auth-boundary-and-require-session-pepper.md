# ADR 0079: Harden Web Authentication Boundary and Require Non-Empty Session Pepper

- **Status**: Accepted
- **Date**: 2026-11-29
- **Linked Issue**: #719

## Context

The Web authentication boundary in `ads-auth`, `ads-http`, and `ads-server` had four security and availability weaknesses:

1. **Username / account-status timing oracle**: `AuthService::login_at` short-circuited `verify_password_scrypt` whenever a username did not exist or the user account had `disabled_at` set, creating a measurable latency discrepancy against wrong-password attempts for active accounts.
2. **Non-constant-time connector token comparison**: `AuthService::authenticate_connector` compared the bearer token string directly using `!=`, exposing length and prefix timing side channels.
3. **Unbounded concurrent `scrypt` verification**: Each login verification executes `scrypt` with `N=16384, r=8, p=1` (~16 MiB working set). `ads-http` delegated each login directly to `tokio::task::spawn_blocking` without a login-specific concurrency bound, and `LoginRateLimiter` did not reserve in-flight attempt slots prior to password verification. A burst of concurrent login requests could therefore saturate the Tokio blocking pool, create large simultaneous memory spikes, and bypass the intended per-key lockout threshold.
4. **Optional empty `ADS_WEB_SESSION_PEPPER` and inaccurate documentation**: Starting `ads-server` without `ADS_WEB_SESSION_PEPPER` silently fell back to plain unsalted SHA-256 for session token hashes, while `docs/configuration.md` inaccurately described the pepper as covering both passwords and session tokens with an empty default.

## Decision

1. **Constant-work login verification**:
   - Missing users and disabled users execute one equivalent `scrypt` verification against a deterministic fixed-parameter dummy hash (`DUMMY_SCRYPT_HASH`, `N=16384, r=8, p=1`) before returning `LoginOutcome::Unauthorized`.
   - Missing user, disabled user, and wrong-password attempts all return the same HTTP `401 Unauthorized` status and response body (`{"error": "Unauthorized"}`).
2. **Constant-time connector bearer token verification**:
   - Connector token checks compute fixed 32-byte keyed SHA-256 digests (keyed by a random per-process 256-bit key with explicit length prefixing) and compare the digests via `subtle::ConstantTimeEq::ct_eq`. Raw `!=` string comparisons on connector tokens are forbidden.
3. **Bounded login `scrypt` concurrency and rate-limit reservation**:
   - `AuthConfig::login_max_concurrency` (configured via `ADS_WEB_LOGIN_MAX_CONCURRENCY`, conservative default `4`, minimum `1`) bounds simultaneous password verifications to ~64 MiB active scrypt memory by default.
   - `AuthService` enforces the cap around password verification via a synchronous semaphore, and `ads-http` enforces the same cap via an async `tokio::sync::Semaphore` before calling `tokio::task::spawn_blocking`, preventing bursts from exhausting unrelated blocking tasks.
   - `LoginRateLimiter::try_reserve` reserves an in-flight attempt slot before expensive verification (released automatically on drop/completion), preventing simultaneous bursts for the same user or IP from exceeding `ADS_WEB_LOGIN_MAX_ATTEMPTS`.
4. **Mandatory non-empty `ADS_WEB_SESSION_PEPPER` for Web server startup**:
   - `AuthConfig::from_env_for_server()` rejects unset or whitespace-only `ADS_WEB_SESSION_PEPPER` with a clear configuration error, and `ads-server` calls it at startup before opening state or binding sockets.
   - Offline admin CLI subcommands (`ads-server init-admin` and `ads-server reset-admin`) continue to use `AuthConfig::from_env()` and do **not** require `ADS_WEB_SESSION_PEPPER`, because they only hash passwords with per-user random salts via `scrypt` and revoke sessions without issuing new sessions.
   - **Scope boundary**: `ADS_WEB_SESSION_PEPPER` applies to **session-token hashes** (`hash_session_token`) — it does **not** participate in user password `scrypt` hashes. (Note: `UpstreamCredentialStore::for_state_db` separately reads `ADS_WEB_SESSION_PEPPER` if present when deriving encryption keys for stored upstream provider credentials.)
   - **Operational consequence**: Enabling `ADS_WEB_SESSION_PEPPER` for the first time or rotating its value changes all computed session-token hashes, immediately invalidating existing Web sessions and requiring all signed-in users to log in again.

## Consequences

### Positive
- Eliminates username existence and disabled-account timing side channels during login.
- Eliminates variable-length timing leaks on connector bearer token checks.
- Protects Web server memory (~64 MiB default scrypt ceiling) and Tokio blocking threads during concurrent login bursts while keeping lockout thresholds effective under concurrency.
- Ensures Web deployments cannot silently run with unpeppered session-token hashes.

### Trade-offs & Migration Impact
- Existing deployments that previously left `ADS_WEB_SESSION_PEPPER` unset or blank must set a non-empty secret before upgrading and starting `ads-server`.
- Setting or rotating `ADS_WEB_SESSION_PEPPER` invalidates all active browser session cookies (`ads_session`), requiring users to sign in again; stored password hashes remain valid without resetting passwords.
- `init-admin` and `reset-admin` remain usable in bootstrap/recovery workflows without requiring `ADS_WEB_SESSION_PEPPER`.
