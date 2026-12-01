# T13 — Make realtime slow-client behavior strict PB by default

- **Status:** done (2026-12-01); superseded by the W19 fire-and-forget outbox
- **Blocked by:** none
- **Blocks:** T15

## Context

PB's channel is unbuffered/blocking, but `apis/realtime.go` sends every
broadcast through `routine.FireAndForget(func() { client.Send(message) })`, so a
record mutation never waits for a slow consumer and each client's blocked
`Send` only parks its own goroutine. Ferrobase originally used a bounded 64-slot
channel with drop-by-default, so messages could be lost under backpressure; T13
made the default lossless but kept a bounded buffer whose full state blocked the
publisher. W19 finished the port by removing the buffer and the publisher wait.

## Scope

- Match PB's fire-and-forget per-client delivery.
- Never lose or reorder a message for a connected client.
- Add a slow-client test that proves the mutation completes while the consumer
  is stalled, then receives every frame in order.

## Behavior (W19, 2026-12-01)

- **Outbox:** each `Client` owns an unbounded `tokio::sync::mpsc` outbox.
  `Client::send` appends the message and returns immediately; it never waits
  for the consumer and never drops a message for a connected client.
- **Single writer:** the connection task is the only consumer
  (`Client::take_receiver`), so frames are written in strict FIFO order.
  Deliveries for one client are appended in input order. This is stronger than
  Go, whose one-goroutine-per-message sends do not guarantee ordering.
- **Broker:** `Broker::broadcast` / `broadcast_topic` /
  `broadcast_message` / `deliver_many` are synchronous and enqueue-only. A
  stalled client accumulates only its own queue and cannot delay the publisher
  or the other clients, so the previous concurrent `join_all` fan-out and the
  `SlowClientPolicy` (`Wait`/`Drop`/`Disconnect`), 64-slot
  `DEFAULT_CLIENT_BUFFER`, `Client::with_capacity`/`send_async` and
  `Broker::with_wait_timeout` were removed as no longer needed.
- **API paths:** record broadcasts (`send_record_events`) and the OAuth2
  redirect relay are fire-and-forget too; the mutation returns after enqueueing,
  exactly like PocketBase's `routine.FireAndForget`.
- **Tradeoff:** a consumer that never reads again grows its own outbox until the
  connection ends (idle/max-lifetime expiry, disconnect or unregister) - the
  same pending work a blocked Go `Send` goroutine would hold. No message is
  silently dropped while the client is connected; a discarded client or a
  dropped receiver is reported as `BroadcastReport::failed` (the Go
  closed-channel race).

## Validation

- `cargo test -p ferrobase-realtime`: 74 unit + 6 contract + 5 slow-client
  + 3 doctests pass.
- `tests/slow_client_backpressure.rs` proves: 256 broadcast messages queue while
  the consumer never polls and drain in publish order; `deliver_many` (API path)
  behaves the same; a 200-frame SSE burst keeps the exact
  `id:`/`event:`/`data:` envelope with `PB_CONNECT` first; a stalled client does
  not delay another client; a discarded client is reported without blocking.
- `records::realtime_tests::stalled_realtime_consumer_does_not_block_record_mutations`:
  80 sequential HTTP creates with an unpolled receiver all return, then all 80
  create events drain in order.
- Previously hanging with a small buffer, now green:
  `batch::tests::rolled_back_batches_emit_no_realtime_events` and
  `records::cascade_tests::cascade_emits_post_order_delete_events_and_update_events`.
- `cargo test -p ferrobase-api --lib`; `cargo clippy` on the touched crates;
  `cargo fmt --all`.

## Acceptance

- Default test shows every message delivered in order to a stalled consumer.
- The record mutation completes while the consumer is stalled.
- Realtime compat cases green.

## Tests

- Backpressure/fire-and-forget integration tests.

## Files

- `crates/ferrobase-realtime/src/broker.rs`
- `crates/ferrobase-realtime/src/client.rs`
- `crates/ferrobase-realtime/src/error.rs`
- `crates/ferrobase-realtime/src/lib.rs`
- `crates/ferrobase-realtime/src/sse.rs`
- `crates/ferrobase-realtime/Cargo.toml`
- `crates/ferrobase-realtime/tests/realtime_contract.rs`
- `crates/ferrobase-realtime/tests/slow_client_backpressure.rs`
- `crates/ferrobase-api/src/records.rs`
- `crates/ferrobase-api/src/oauth2_api.rs`
- `crates/ferrobase-api/src/batch.rs`
- `docs/audit/low-level-alignment.md`
- `docs/audit/realtime.md`
- `docs/REMAINING_ALIGNMENT.md`
- `docs/progress.md`