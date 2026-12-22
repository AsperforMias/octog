# octog troubleshooting

English | [简体中文](TROUBLESHOOTING.zh-CN.md)

This document turns currently implemented failure signals into operator-actionable decision paths.
It introduces no new recovery action: `Executing` in the side-effect ledger always becomes
`Unknown`, and automatic replay is prohibited. Never delete `OCTOG_DATA_DIR` to "fix" state after
any failure.

## Main service startup failures

The main service reports deterministic failures through exit codes; do not parse stderr for control
flow.

| Exit code | Meaning | Check and action |
| --- | --- | --- |
| `0` | Normal exit or graceful shutdown | — |
| `1` | Unclassified error or environment failure | Inspect the `Error:` line on stderr; verify filesystem, permissions, and runtime environment |
| `2` | Configuration loading or validation failed | Check [CONFIGURATION.md](CONFIGURATION.md); errors name only variables, fields, or keys |
| `3` | The pid recorded in `<data_dir>/octog.lock` is still alive | Stop the other octog instance. Delete the lease file only after confirming it does not belong to octog |
| `4` | Listen address is already in use | Release the port on `OCTOG_SERVICE_BIND`, or choose another loopback address |

Lease takeover relies on hard links. FAT/exFAT do not support hard links, so startup is rejected
with exit code `1`; use a filesystem that supports hard links. A lease left behind after a forced
kill is taken over conservatively; when a pid has been reused, the service prefers refusing startup
over mis-taking over the lease.

## Health checks and model Engines

- `/healthz` returns JSON; do not keep matching plain-text `ok`. A `commit` of `unknown` usually
  means the binary was compiled without a valid injected `OCTOG_COMMIT`.
- `/readyz` returning 503 means storage is unavailable; do not forward traffic. Check the disk
  hosting the data directory, permissions, and SQLite files.
- If the service starts but the model is unavailable, first confirm that `OCTOG_LLM_BASE_URL` /
  `OCTOG_LLM_MODEL` appear as a pair, then confirm that the variable named by
  `OCTOG_LLM_API_KEY_ENV` exists. Under the Supervisor, also confirm all of these variables are
  listed in `child_env`.
- The main service has no authentication or TLS. If external access is needed, stop the deployment
  until a real authentication boundary is delivered rather than bypassing the trusted-host 401.

## Supervisor failures

`octog-supervisor` is one bounded run. Child exit codes 2/3/4 map to Supervisor 13/12/11; probe
timeout, redirect, spawn failure, and cancellation map to 17/16/14/10 respectively.

| Exit code | Meaning | Action |
| --- | --- | --- |
| `2` | Supervisor's own configuration or preflight failed | Check `managed_root`, `checkout`, `bind`, `child_env`, and path formats |
| `10` | Operator cancellation | Wait for bounded termination to finish; confirm no `octog` or `cargo` processes remain before retrying |
| `11` / `12` / `13` | Port, data directory lease, or child configuration conflict | Handle as main service exit codes 4/3/2 respectively |
| `14` / `15` | Child failed to spawn, or exited with another code | Check `child_command` and child stderr; do not interpret arbitrary exit codes as healthy |
| `16` / `17` | Probe received a redirect, or no healthy identity within budget | Check proxies, reverse proxies, and `/healthz` probes; the Supervisor forbids redirects |
| `20` | E0–E6 refused rollback | Read the rule name in diagnostics; first repair the working tree, anchor, or commit topology manually |
| `21` | Child process tree not confirmed stopped, or reset/re-check failed | Do not run reset. First confirm processes have disappeared, then inspect the managed checkout manually |
| `22` / `23` | The single rebuild failed, or the service is still unhealthy after rebuild | Preserve diagnostics and the data directory; decide next steps manually; do not retry automatically |
| `24` / `25` | `HEAD` identity cannot be proven, or phase protocol violation | Check the Git repository and build injection; do not hand-forge the anchor |

### Anchor write failures

`anchor` exit codes 30–34 mean respectively: invalid service identity, `HEAD` is already the stable
commit, `HEAD^` is not the running commit, Git failure, and anchor write failure. The anchor should
be written only when the candidate is checked out and the stable version is still running; do not
overwrite `<data_dir>/supervisor/stable.json` when `HEAD` drifts.

### Windows specifics

- A running exe locks the file. Rebuild into a separate `--target-dir` and point `child_command` at
  the binary in that directory.
- `taskkill /T /F` is best effort. If diagnostics report `ChildNotStopped`, do not reset; first
  confirm the process tree has disappeared.
- `.cmd` / `.bat` wrappers are not resolved. Write the full executable path when needed.
- Child stdout/stderr are inherited only when the Supervisor itself is attached to a terminal; they
  are discarded in redirected contexts.

## Data and rollback

- SQLite uses WAL. When backing up or migrating the data directory, do not copy only `octog.db`;
  stop the service and keep a consistent copy of the database and its companion files.
- When rolling back to an older binary, if the data directory contains migrations from a higher
  version, the old version refuses to start with `VersionMissing`; if migration content was
  rewritten, it refuses with `VersionMismatch`. Verify the migration list before rollback.
- Graceful shutdown takes at most roughly 3× `OCTOG_SERVICE_SHUTDOWN_TIMEOUT_MS`; size script wait
  limits accordingly.
- Slow SSE consumers skip missed events without reordering or replay. Call the Task API to
  resynchronize when exact state is needed.
- Evolution Core Worktrees with uncommitted content, ignored files outside `target/`, or requests
  ending in `NeedsHumanCheck` are never cleaned automatically. Inspect them manually before running
  `git worktree remove`.

## Architecture gate failures

When `cargo run --locked --quiet -p octog-archcheck` returns non-zero, its output localizes by
`file:line:reason`. First fix the code according to the specification's dependency direction, Ports
purity, and current Phase dependency allowlist; do not silence failures with comments, macro
bypasses, or by weakening CI. Fixture expectations must be generated by real binaries.
