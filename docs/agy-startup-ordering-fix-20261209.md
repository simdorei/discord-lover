# AGY startup completion ordering

An enabled AGY integration could remain in `SetupRequired` with generation 0
and the message that previous AGY work had not finished cleanup. A local
`recheck` restored readiness without restarting the Discord bot or external MCP.
The incident did not capture the precise thread scheduling interleaving.

Two reproducible startup races explain how the false cleanup check can occur:

1. `BlockingWorker` sent its result before dropping the outstanding-work
   ticket. An immediately awakened caller could still count its own completed
   configuration read or save when checking whether activation was safe.
2. Windows control-server startup queued its marker-file write on the same
   storage worker while the manager was making its first activation decision.
   This bootstrap I/O could be mistaken for unfinished previous AGY work.

Both regressions failed against the unchanged production code at base
`fa449563d961b66ef97fb5943e09977796885a3b`. The first test observes the outstanding
count synchronously inside the actual result waker; the second uses a FIFO
storage fence to observe early marker publication. Neither relies on winning a
timing race by repeating startup.

## Changes

- Retire the completed storage ticket before sending the operation result.
  Timeout, panic, and abandoned-response uncertainty handling remain intact.
- Let Windows control startup await the manager's first published status before
  queuing its marker write. This publication happens after the initial
  activation decision, including a failed initialization. It does not wait for
  authentication or provisioning to finish, and shutdown cancels the wait.
- Keep execution, process, handler, and genuinely outstanding storage cleanup
  checks in place. No automatic retry, forced termination, or request replay is
  introduced.

The production changes are in `agy/blocking.rs`, `agy/manager.rs`, and
`agy/control.rs`. Tests cover completion ordering, control publication,
shutdown before initialization completes, and enabled startup reaching Ready
through the real Windows local control endpoint with a fake authenticated ACP
probe and fake Discord transport.

## Verification scope

On Windows with Rust 1.97.1, both new deterministic regressions failed before
the production patch. After the patch, the full AGY library suite passed 83
tests, with one intentionally ignored child-process fixture:

```text
cargo test -p cdr-runtime --lib --locked --offline agy:: -- --test-threads=2
cargo clippy -p cdr-runtime --all-targets --locked --offline -- -D warnings
```

`scripts/Test-RustFormatting.ps1` also passed all 11 workspace packages,
578 target roots, and 77 argument-size-safe batches. Runtime Clippy passed for
all targets with warnings denied. Residual source review found no additional
blocking findings in the changed paths. The original 155 passing
prompt-expiration tests are reused after verifying the six covered source
files against their deployment manifest. No prompt-expiration implementation
or test changed during the AGY repair.

The focused AGY suite also exercises failed cleanup, stale Off/recheck intents,
late storage commits, real named-pipe identity checks, ACP process shutdown,
and Codex startup remaining responsive during slow AGY storage. The tests use
isolated roots and owned fixture processes, not operational Discord rooms.

The AGY source patch is prepared for review; it has not been installed into the
running bot. The earlier operational recheck is recovery evidence, not evidence
that the new code is deployed. Windows is the tested platform. The shared
storage fix is portable, while the control-startup wait is Windows-only.
Full workspace tests, macOS execution, and GitHub-hosted CI were not run in
this repair. Existing GitHub workflows remain manual (`workflow_dispatch`).

The separate stopped-turn prompt fix and its original focused verification are
documented in [the prompt expiration report](taxlab-kakao-terminal-prompt-fix-20261209.md).
