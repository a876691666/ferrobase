# T13 — Make realtime slow-client behavior strict PB by default

- **Status:** done (2026-12-01)
- **Blocked by:** none
- **Blocks:** T15

## Context

PB's channel is unbuffered/blocking; Ferrobase used to use bounded 64 with
drop-by-default, so messages could be lost under backpressure. The default now
matches PocketBase; the bounded/drop policy is an explicit opt-in.

## Scope

- Default to the PB blocking/backpressure behavior.
- Keep the drop policy as an opt-in setting; document the tradeoff.
- Add a backpressure test that proves no message is silently lost by default.

## Behavior

- **Default** (`Broker::new()`): `SlowClientPolicy::Wait` with no deadline. When
  a client's channel is full the publisher waits for capacity, exactly like
  PocketBase's blocking send on its unbuffered channel. No message is dropped
  and send errors are no longer discarded on the API record path.
- **Buffer:** the channel is a 64-slot bounded `tokio::sync::mpsc` channel
  (`DEFAULT_CLIENT_BUFFER`) because Tokio has no zero-capacity channel. The
  buffer absorbs bursts; it does not change the lossless policy once full.
- **Fan-out:** clients are served concurrently (`join_all`). A stalled client
  delays only its own messages and the publish future, never the other clients;
  PocketBase gets the same isolation from one goroutine per message.
- **Opt-in deadlock guard:** `Broker::with_wait_timeout(Some(timeout))` (for
  example `Some(SUGGESTED_WAIT_TIMEOUT)`) bounds one blocking send. On expiry the
  wait is abandoned, the client is unregistered/discarded, and the event is
  reported through `BroadcastReport::timed_out` and
  `BrokerMetricsSnapshot::clients_timed_out`. This is a deliberate Ferrobase
  extension: PocketBase blocks indefinitely and leaks the goroutine when the
  peer never reads.
- **Opt-in drop:** `Broker::with_policy(SlowClientPolicy::Drop)` keeps the
  connection and reports `dropped`; `SlowClientPolicy::Disconnect` unregisters
  the slow client. A one-call override is available through
  `broadcast_with_policy` / `broadcast_message_with_policy`.
- **API paths:** record broadcasts (`send_record_events`) and the OAuth2 redirect
  relay use the blocking broker delivery, so a full channel applies backpressure
  instead of silently losing the event. The mutation request awaits that
  delivery (PocketBase returns after spawning `routine.FireAndForget`); the
  opt-in deadline bounds this wait.

## Validation

- `cargo test -p ferrobase-realtime`: 74 unit + 6 contract + 5 backpressure +
  3 doctests pass.
- New `tests/slow_client_backpressure.rs` proves: default delivers all 40
  messages to a slow consumer in order; `deliver_many` (API path) is lossless;
  a stalled client does not block another client; opt-in `Drop` still drops and
  keeps the client; the opt-in deadline disconnects and reports.
- `cargo test -p ferrobase-api --lib`: 563 passed; `--lib
  records::realtime_tests`: 69 passed; `--test realtime_transport`: 11 passed.
- `cargo clippy -p ferrobase-realtime --all-targets -- -D warnings` passes.
  `cargo clippy -p ferrobase-api --all-targets --no-deps` reports only
  pre-existing warnings outside this ticket's changes (`collections.rs`
  `result_large_err`, `view_query.rs` `map_identity`, `request_log.rs`
  `field_reassign_with_default`, and the pre-existing `RealtimeEffect`
  `large_enum_variant` lint); the T13 change adds none.
- `cargo fmt --all` applied; `cargo metadata --locked` succeeds.

## Acceptance

- Default test shows all messages delivered under a slow consumer.
- Opt-in drop mode still works and is documented.
- Realtime compat cases green.

## Tests

- Backpressure integration test.

## Files

- `crates/ferrobase-realtime/src/broker.rs`
- `crates/ferrobase-realtime/src/client.rs`
- `crates/ferrobase-realtime/src/error.rs`
- `crates/ferrobase-realtime/src/lib.rs`
- `crates/ferrobase-realtime/src/sse.rs`
- `crates/ferrobase-realtime/Cargo.toml`
- `crates/ferrobase-realtime/tests/realtime_contract.rs`
- `crates/ferrobase-realtime/tests/slow_client_backpressure.rs`
- `crates/ferrobase-api/src/realtime.rs`
- `crates/ferrobase-api/src/records.rs`
- `crates/ferrobase-api/src/oauth2_api.rs`
- `docs/audit/low-level-alignment.md`
- `docs/tickets/dbx-runtime-alignment/README.md`