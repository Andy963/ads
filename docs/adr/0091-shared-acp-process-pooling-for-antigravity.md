# ADR 0091: Shared ACP Process Pooling for Antigravity

- Status: Accepted
- Date: 2027-01-02
- Issue: #955
- Relates to: ADR 0072, ADR 0073, ADR 0077, ADR 0082, ADR 0084

## Context

ADR 0072 established a strict 1:1 mapping between active ADS chat lanes and ACP subprocesses inside `AcpSessionSupervisor`. That model keeps isolation simple for agents that do not safely multiplex sessions, such as `codex-acp` and arbitrary generic ACP binaries.

However, under ADS's single host-default Google OAuth Antigravity architecture (ADR 0084), every Antigravity (`agy`) lane across projects, Acopilot threads, and Actions runs shares the same host `agy` binary, sanitized environment, and Google account. Spawning a separate `agy acp --stdio` process per active lane multiplies resident memory usage and cold-start overhead whenever multiple projects or lanes stay warm simultaneously.

Recent `agy acp` releases natively support multiple concurrent sessions inside a single front process (including per-session `cwd` in `session/new`, `session/resume`, and `session/load`, as well as `sessionCapabilities.close` for per-session cleanup; `--process-per-session` exists as an explicit opt-in flag).

To share a single `agy acp` process safely without regressing isolation or teardown guarantees, ADS must solve several transport and driver constraints:

1. `AcpTransport` previously forwarded `session/request_permission` only to the first registered handler and exposed a single process-wide `last_io_activity_ms` timestamp.
2. `AcpSession` previously treated any `session/update` with a different `sessionId` as a native subagent child of the lone session on that transport, which would cross-contaminate sibling lanes on a shared process.
3. Closing, discarding, timing out, or idle-reaping one lane must not kill healthy sibling lanes unless the agent refuses or times out on `session/close`.
4. `AgyDriver` previously consulted process-wide `acp-server-*-<pid>.log` files for 429 quota detection on every completed turn and RPC error, which could misattribute one model family's quota error to a concurrent sibling session sharing the same PID.

## Decision

Introduce an opt-in shared ACP process pool (`shared_process` in `ads-acp`) managed by `AcpSessionSupervisor` and enabled by default for `AgyDriver`:

1. **Driver Eligibility & Opt-Out Controls**
   - `AcpDriver` adds `supports_shared_process` (default `false`) and `shared_launch_spec` (default clearing `cwd` so pooled processes do not pin an individual workspace directory).
   - `GenericAcpDriver` (by default) and `CodexDriver` remain on 1:1 per-session processes.
   - `AgyDriver` enables shared-process pooling by default via `AgyDriverConfig.shared_process` (`ADS_AGY_SHARED_PROCESS` env toggle; setting `0`, `false`, `no`, or `off` disables pooling). Pooling is also automatically skipped when `process_per_session` (`--process-per-session`, including via `extra_args`) is enabled or when any stdio command MCP server (`"command"` entry in `mcp_servers`) is requested, because `agy` keeps stdio MCP servers running until process exit.
   - During cold startup under a per-key spawn lock, the pool runs `initialize` once and checks `agent_capabilities.supports_close()`. If the agent does not advertise `session/close`, the already-initialized `AcpTransport` is handed directly to a dedicated 1:1 `AcpSession` (`is_shared() == false`) and never enters the pool.

2. **Strict Pool Keying & Neutral Process CWD**
   - Shared processes are keyed by canonicalized `SharedProcessKey`: `driver_id`, `binary`, `args`, sorted `env`, `clear_env`, canonicalized effective `clientCapabilities` and `clientInfo`, and sorted canonicalized HTTP `mcp_servers`.
   - Shared `agy` processes launch with a neutral `cwd` (resolved host `.gemini` directory when it exists, otherwise inherited/unset) rather than any single project's `workspace_root`, while every `session/new`, `session/resume`, and `session/load` passes the lane's own `cwd`.

3. **Per-Session Multiplexing & Strict Isolation**
   - `SharedAcpProcess` wraps one real `AcpTransport`, caches the single `initialize` response (and coalesces `authenticate` per `method_id`, invalidating on `AuthenticationRequired`), and issues one `SharedConnection` per `AcpSession`.
   - `session/update` and `session/request_permission` frames are routed strictly by owning `sessionId`. Native subagent child session IDs discovered from parent updates (`subagent_spawned`, `subagent_update`, `subagent_state_update`, `session_message`, and `invoke_subagent` `tool_call`/`tool_call_update` outputs) are mapped dynamically to their owning parent session (including nested descendants) and cleaned up when the parent session releases ownership.
   - Bounded unclaimed frame buffering handles early frames that arrive before an in-flight `session/new` response returns its `sessionId` (or briefly before a parent's child-spawn frame); unowned `session/request_permission` requests when no open is in flight are rejected immediately with JSON-RPC `-32602` (`"No client has this session open"`).
   - Each `SharedConnection` tracks its own `last_io_activity_ms` updated exclusively by frames routed to that connection, preventing sibling traffic from masking an inactivity watchdog stall.

4. **Safe Teardown, Serialization, Poisoning & Recycle**
   - Disconnecting one session while siblings remain attached sends `session/close` with a bounded 5-second timeout (accepting `Ok` or `-32002` Resource Not Found). If `session/close` fails or times out, the shared process is forcibly terminated via `AcpTransport::close_ungraceful` (`graceful: false`) so stopped work cannot linger and collateral in-flight sibling turns remain retryable.
   - When the last connection detaches, the shared process atomically stops accepting new connections, evicts itself from the pool, and closes the underlying `AcpTransport` gracefully.
   - Reopening (`session/resume` / `session/load`) a `sessionId` whose previous connection is still closing or completing an abandoned open waits up to 20 seconds for release before forwarding the request. If an abandoned open does not settle within 20 seconds, the shared process is poisoned (evicted from the active pool so retries spawn a fresh process while healthy siblings stay alive).
   - `AcpSessionSupervisor::active_process_count` counts distinct live processes (and adds `active_session_count`). `begin_recycle_all` / `recycle_all` and `shutdown_all` atomically advance the pool generation, drain all active and draining shared processes, terminate them directly, and reject racing cold spawns.

5. **Per-Session Quota Attribution on Shared Processes**
   - On shared `agy` processes, `AgyDriver` does not fall back to process-wide `acp-server-*-<pid>.log` or shared `stderr_tail` 429 scans for completed turns, generic RPC errors, or ungraceful process crashes. Instead, quota detection uses the turn's in-band banner, RPC payload, and read-only per-session `conversations/<session_id>.db` step rows written after `turn_baseline`. Host-account-wide `VALIDATION_REQUIRED` verification enrichment remains active when gated by the session's own verification cue.

## Consequences

### Positive
- Multiple concurrent Antigravity workspaces and lanes share a single `agy acp` process, cutting memory overhead and eliminating repeated cold-start latency for warm follow-up lanes.
- Per-session streaming, native subagent routing, permissions, and inactivity liveness remain strictly isolated.
- Operators retain an instant escape hatch via `ADS_AGY_SHARED_PROCESS=0` (or `AgyDriverConfig::with_process_per_session(true)`).

### Trade-offs & Risks
- **Shared crash blast radius**: An unexpected crash, OOM kill, or forced termination after an unresponsive `session/close` affects all sessions currently attached to that shared process. In-flight turns fail cleanly and subsequent turns automatically respawn a fresh shared process and re-attach via `session/resume`.
- **Detached background commands**: Any detached subprocess left behind by one session inside the shared process group persists until the last attached session on that shared process closes and the process group is reaped.
- **Process-level launch homogeneity**: Lanes that request differing custom environments, differing HTTP MCP servers, or stdio command MCP servers do not share a process with default lanes.
