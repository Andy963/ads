# ADR 0060: Reviewer-Owned Verification Selection

## Status

Accepted

## Context

Actions previously ran one command selected by the queue before the Reviewer started. The choice was derived from process configuration or package-presence heuristics. In mixed repositories this could report a successful but unrelated suite as evidence for the reviewed diff.

## Decision

- The Reviewer selects verification commands after inspecting the pinned diff and repository snapshot. ADS does not infer a command from language markers, package manifests, or a process-wide command override.
- Verification is requested through a dedicated argv-based Reviewer tool. Each command runs in a disposable writable copy materialized from the exact reviewed Git blobs, not in the mutable project checkout.
- Commands run as the ADS service user with a cleared environment, offline package-manager hints, 30-minute timeout, and per-process CPU-time (1,800 seconds), address-space (4 GiB), process-count (512), and file-size (1 GiB) limits. The runner is not an OS sandbox: commands can access files and network available to the service user. The Reviewer must choose relevant non-destructive checks and return INCOMPLETE if they cannot be run safely.
- Verification commands have bounded count, 512 MiB tracked-source size, 1,024-character command size, and 6,000-character captured output. The report records each selected command, whether its executable started, exit code, summary, and output, and persists the evidence with the Actions review job.
- A PASS requires at least one trustworthy verification command to exit successfully. Non-zero checks remain available for review but cannot be the sole basis of PASS. If no relevant command can be selected or safely executed, the Reviewer returns INCOMPLETE rather than substituting unrelated results.

## Consequences

- Rust, TypeScript, Go, Python, and mixed repositories can select checks based on their actual changes without server configuration.
- The Reviewer has more responsibility: it must explain command relevance and judge failing checks against the diff.
- Commands that need network access, submodules, unsupported repository paths, or unavailable toolchains/dependencies cannot provide verification evidence; the safe outcome is INCOMPLETE. A dependency cache can accelerate a run but cannot replace the lockfile or source in the pinned snapshot.
- The mutable project checkout is not used as the command working tree. Generated files remain confined to the disposable reviewed snapshot.

### 2026-11-29 Amendment: Workspace Dependency Linking and Virtual Address-Space Headroom (Issue #771)

- Exact-commit tracked blobs and symlinks remain materialized strictly from `git ls-tree` into the disposable snapshot; dirty working-tree edits to tracked files are never copied or shadowed.
- For untracked workspace dependency directories (`node_modules`, `.venv`, `venv`) whose parent directory exists in the reviewed commit and whose path has no tracked entries in the reviewed commit, the Native Reviewer links those workspace directories into the disposable snapshot only after verifying every path component is a genuine non-symlink directory within the canonical workspace root and recursively validating nested symlinks across every linked subtree.
- `node_modules` is materialized as a shallow directory inside the disposable snapshot so ephemeral tool caches (`.vite`, `.cache`, `.tmp`, `.eslintcache`, `.turbo`) remain isolated inside the disposable snapshot without mutating the live workspace. Any directory inside `node_modules` or `.venv`/`venv` that contains nested symlinks pointing outside validated dependency roots (or transitively targeting a directory with such symlinks) is recursively materialized in sanitized form: workspace-source symlinks are redirected strictly to their committed snapshot targets (never dirty working-tree files), symlinks escaping the workspace or exceeding scan depth/entry budgets are omitted fail-closed, and `.venv/bin/python*` interpreter symlinks are permitted only for regular executable files outside the workspace.
- Verification commands prepend snapshot-local binary directories (`node_modules/.bin`, `.venv/bin`, `venv/bin` walking upward from `working_directory` to the snapshot root) ahead of `$CARGO_HOME/bin` and host `PATH`, isolating `HOME`/`TMPDIR` to sibling disposable directories outside `workspace` so project-local executables win over incompatible host-global binaries without polluting the snapshot tree.
- Per-process `RLIMIT_AS` (`prlimit --as`) target is raised from 4 GiB to 64 GiB so runtimes that reserve large `PROT_NONE` virtual guard cages (such as Node.js/V8 WebAssembly for Vite and Vitest, Rust/LLVM, and Go) do not fail with spurious virtual-memory OOM errors despite low physical RSS. All requested `prlimit` limits (`RLIMIT_CPU`, `RLIMIT_AS`, `RLIMIT_NPROC`, `RLIMIT_FSIZE`) are clamped to the process's inherited hard `rlimit` (`rlim_max`) so verification commands never fail with `EPERM` under tighter service-runner or nested limits.
