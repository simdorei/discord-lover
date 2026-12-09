# Expire unanswered prompts when their turn ends

A confirmed `!stop` could interrupt a turn successfully while its unanswered
approval or input request remained pending in the bot. Subsequent plain text
was routed to that expired request and rejected because the original turn was
no longer active. This prevented the user from starting a new conversation turn.

## Behavior

- A well-formed `turn/completed` event with `completed`, `interrupted`, or
  `failed` status expires unanswered requests for that exact thread and turn.
- Pending and deferred requests expire without sending any RPC response.
  Claimed or indeterminate writes retain their existing settlement path.
- Other threads, newer turns, unknown turn identities, and reused request IDs
  remain isolated. Missing, unknown, or nonterminal status is insufficient.
- Fresh unbound text reaches normal prompt processing. An explicit stale
  `[codex-reply:...]` token or approval button remains rejected without a send.

Production changes are confined to `cdr-app-server/src/state.rs` and
`state/server_requests.rs`. Regression coverage lives in
`state/terminal_requests_tests.rs`, `control/request_occurrence_tests.rs`,
and the runtime approval text and actor contracts. Saved requests and
cancellation history are preserved; this change never replays stopped work.

## Validation

The original tested base was `fa449563d961b66ef97fb5943e09977796885a3b`.
The six Rust files were compared against the deployment manifest before PR
preparation; all hashes matched the previously tested source.

```text
cargo test -p cdr-app-server --lib --locked --offline -- --test-threads=2
cargo test -p cdr-app-server --lib --locked --offline control::request_occurrence_tests:: -- --test-threads=2
cargo test -p cdr-runtime --test approval_text_contract --test approval_actor_contract --test approval_redisplay_contract --test server_response_stop_order_contract --locked --offline --no-fail-fast -- --test-threads=2
cargo clippy -p cdr-app-server --all-targets --locked --offline -- -D warnings
cargo clippy -p cdr-runtime --test approval_text_contract --test approval_actor_contract --locked --offline -- -D warnings
cargo build --release -p cdr-runtime --bin cdr-runtime --locked --offline
```

The initial app-server library run passed 140 tests with five intentionally
ignored subprocess helpers. The subsequently added writer-race regression
passed with all seven occurrence tests, covering 141 distinct app-server tests.
The four selected runtime suites passed 14 tests: 155 distinct tests in total.
Clippy, changed-file rustfmt, diff whitespace checks, and the release build
passed. The final actor fixture retains both rejection and zero-response checks.

A bot-only operational rollout of this source completed with external MCP
identity and connection generation preserved. The executable was built from
uncommitted source and is identified by SHA-256
`7eab7023000a26eeb90e5c965eccbf93c268a88bec3756eeedf7dacaf36784ff`.
That rollout does not include the later AGY startup patch in this PR. A fresh
end-to-end Discord conversation in the affected room was not verified during
the rollout; startup health is a separate check. Full workspace and macOS CI
were not run as part of the original focused validation.
