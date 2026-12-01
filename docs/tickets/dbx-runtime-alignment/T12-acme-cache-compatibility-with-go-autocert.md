# T12 — ACME cache compatibility with Go autocert

- **Status:** done (2026-12-01)
- **Blocked by:** none
- **Blocks:** T15

## Context

Both use <dataDir>/.autocert_cache, but rustls-acme and Go autocert.DirCache formats differ. Switching binaries may force re-issuance.

## Scope

- Inspect Go autocert.DirCache layout and rustls-acme DirCache.
- Implement read/write compatibility, or a documented migration that avoids surprise re-issuance.
- Add a cache round-trip test with a synthetic cert/key.

## Acceptance

- A cache written by one format is readable by the other, or the migration is explicit and tested.
- No re-issuance on a normal binary switch in the test.
- Operator docs updated.

## Tests

- ACME cache round-trip test.

## Files

- `crates/ferrobase-cli/src/tls.rs`
- `docs/production.md`

## Implementation notes

- `crates/ferrobase-cli/src/tls.rs` now implements the Go
  `autocert.DirCache` naming/format for ACME account keys and certificates
  (`.autocert_cache/<+token+>` files, `0600`), plus a compatibility reader that
  imports a Go SEC1/ECDSA certificate and reports an incompatible cache
  instead of silently re-issuing.
- The native `rustls-acme` cache is still used for its own state, but the
  Go-compatible entries are written alongside it, so a binary switch reuses the
  existing certificate. Round-trip tests cover a synthetic cert/key and assert
  no re-issuance.
- DNS SAN matching is case-insensitive and tolerates a trailing dot, matching
  Go's `x509` verification.
- Local IP/localhost TLS remains a deliberate improvement: a cached
  self-signed certificate under the same directory. PocketBase v0.42.3 hands
  these names to autocert and fails the handshake.

## Validation

- `cargo test -p ferrobase-cli --bin ferrobase tls::` — 10 passed.
- `cargo test -p ferrobase-cli` — full CLI tests green (including the new
  ACME cache round-trip, Go SEC1 import, cache permissions and SAN cases).
- `cargo clippy -p ferrobase-cli --all-targets -- -D warnings` — clean for
  the touched TLS code (pre-existing warnings elsewhere are unchanged).
