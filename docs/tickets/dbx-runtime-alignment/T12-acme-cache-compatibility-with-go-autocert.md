# T12 — ACME cache compatibility with Go autocert

- **Status:** todo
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
