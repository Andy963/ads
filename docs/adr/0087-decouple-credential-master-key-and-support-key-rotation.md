# ADR 0087: Decouple Upstream Credential Encryption Key from Session Pepper and Support Key Rotation

- **Status**: Accepted
- **Date**: 2026-12-15
- **Linked Issue**: #877
- **Related**: [ADR 0079](0079-harden-web-auth-boundary-and-require-session-pepper.md)

## Context

Under ADR 0079, `ADS_WEB_SESSION_PEPPER` became mandatory for starting `ads-server` to pepper Web session-token hashes (`ads-auth`). However, `UpstreamCredentialStore::for_state_db` in `ads-state` also derived the AES-256-GCM encryption key for persisted upstream provider API keys from the same `ADS_WEB_SESSION_PEPPER` secret via HKDF (`ads:upstream-credentials:v1`), and persisted `CredentialEnvelope` records hardcoded `version: 1` with no `keyId` or multi-key fallback mechanism.

This coupling created an operational hazard: rotating `ADS_WEB_SESSION_PEPPER` (for session invalidation or routine secret hygiene) immediately broke decryption of every saved provider API key in `kv_state`, requiring manual re-entry of all provider secrets.

## Decision

1. **Dedicated Credential Master Key & Keyring Configuration**:
   - Introduce `ADS_CREDENTIAL_MASTER_KEY` as the dedicated master secret for upstream provider API key encryption, separate from `ADS_WEB_SESSION_PEPPER`.
   - Introduce optional `ADS_CREDENTIAL_KEY_ID` (1..=64 ASCII `[A-Za-z0-9._-]`, starting with an alphanumeric character; requires `ADS_CREDENTIAL_MASTER_KEY`) for explicit operator-chosen key identifiers. When omitted, `ads-state` derives a deterministic, domain-separated identifier `k-<16-hex>` from `SHA-256("ads:upstream-credentials:kid:v2\0" || derived_aes_key)` so key IDs remain stable across restarts without exposing secret material.
   - Introduce optional `ADS_CREDENTIAL_PREVIOUS_KEYS` (comma- or newline-separated previous secrets) for zero-downtime decryption fallback during key rotation.
   - Retain backward compatibility when `ADS_CREDENTIAL_MASTER_KEY` is unset: `UpstreamCredentialStore::for_state_db` continues falling back to `ADS_WEB_SESSION_PEPPER` (v1) or `<state_dir>/upstream-credentials.key` so existing deployments upgrade without downtime.

2. **Version 2 Credential Envelope with AAD-Bound `keyId`**:
   - When `ADS_CREDENTIAL_MASTER_KEY` is configured, new writes derive a 256-bit key via HKDF-SHA256 using domain info `ads:upstream-credentials:v2` and emit a `version: 2` envelope carrying `"keyId"`.
   - Version 2 envelopes bind both the version tag (`"v2"`) and `keyId` into the AES-256-GCM Additional Authenticated Data alongside namespace, owner, profile, base URL, and provider, preventing envelope downgrade or `keyId` tampering.
   - Version 1 envelopes (`version: 1`, `keyId` absent) remain readable using `ads:upstream-credentials:v1` derivation across configured `ADS_WEB_SESSION_PEPPER`, `ADS_CREDENTIAL_PREVIOUS_KEYS`, `ADS_CREDENTIAL_MASTER_KEY`, or an existing `upstream-credentials.key` file (without creating a key file on read).

3. **Atomic Key Rotation Workflow**:
   - Add `UpstreamCredentialStore::rotate_all` / `rotate_all_in_db` and the `ads-server rotate-credential-key [--dry-run]` CLI subcommand.
   - Rotation decrypts every stored envelope in `web_upstream_credentials`, skips rows already sealed with the active key and `keyId`, and re-encrypts stale v1/v2 records with fresh random IVs inside a single `BEGIN IMMEDIATE` SQLite transaction (or read-only `DEFERRED` snapshot under `--dry-run`). Any decryption or validation error aborts and rolls back the entire transaction so no records are partially migrated or lost.
   - `ads-server rotate-credential-key` requires a non-empty `ADS_CREDENTIAL_MASTER_KEY` and does not require `ADS_WEB_SESSION_PEPPER` (operators migrating from pepper-encrypted v1 records may supply either the old `ADS_WEB_SESSION_PEPPER` or place it in `ADS_CREDENTIAL_PREVIOUS_KEYS`).

## Consequences

### Positive
- Operators can rotate `ADS_WEB_SESSION_PEPPER` to revoke Web sessions without breaking encrypted provider API keys.
- Operators can rotate `ADS_CREDENTIAL_MASTER_KEY` with zero downtime using `ADS_CREDENTIAL_PREVIOUS_KEYS` and `ads-server rotate-credential-key [--dry-run]`.
- Tampering with `keyId` or downgrading envelope version fails AES-256-GCM authentication.
- Existing deployments using v1 envelopes continue working with zero breaking changes on upgrade.

### Trade-offs
- Existing deployments remain in legacy pepper-coupled v1 mode until `ADS_CREDENTIAL_MASTER_KEY` is configured and `ads-server rotate-credential-key` is executed.
- `ADS_CREDENTIAL_PREVIOUS_KEYS` treats commas and newlines as delimiters, so rotated secrets should avoid embedded commas (hex or URL-safe base64 tokens are recommended).
