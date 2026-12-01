# T13 — Make realtime slow-client behavior strict PB by default

- **Status:** todo
- **Blocked by:** none
- **Blocks:** T15

## Context

PB's channel is unbuffered/blocking; Ferrobase uses bounded 64 with drop-by-default. Messages can be lost under backpressure.

## Scope

- Default to the PB blocking/backpressure behavior.
- Keep the drop policy as an opt-in setting; document the tradeoff.
- Add a backpressure test that proves no message is silently lost by default.

## Acceptance

- Default test shows all messages delivered under a slow consumer.
- Opt-in drop mode still works and is documented.
- Realtime compat cases green.

## Tests

- Backpressure integration test.

## Files

- `crates/ferrobase-realtime/src/broker.rs`
- `crates/ferrobase-realtime/src/client.rs`
- `crates/ferrobase-api/src/realtime.rs`
