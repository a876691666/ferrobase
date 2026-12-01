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

- `crates/ferrobase-cli/src/tls.rs` now implements a `GoCompatibleDirCache`
  that wraps the native `rustls-acme::caches::DirCache` and speaks both formats
  in `<dataDir>/.autocert_cache`:
  - native: `cached_account_<sha256>` (raw PKCS#8 DER) and `cached_cert_<sha256>`
    (PEM PKCS#8 key + chain);
  - Go: `acme_account+key` (legacy `acme_account.key` read) and `<domain>` /
    `<domain>+rsa` (read), where the file name is Go's cache key and the content
    is the PEM key followed by the chain.
- Every native store is mirrored into the Go names, so PocketBase reads a
  Ferrobase-written cache directly. On startup a Go account key is converted to
  PKCS#8 (SEC1 re-wrapped) and imported; a Go certificate is imported when it
  covers every configured host and its key matches.
- Go stores one certificate per SNI host, so a PocketBase cache with separate
  `<domain>` and `www.<domain>` certificates cannot be merged into Ferrobase's
  single multi-host certificate. Startup logs a warning with the file names and
  reason and requests one new certificate instead of silently ignoring the
  cache; the account key is still imported.
- Files are written `0600` via a hidden `.<name>.tmp<pid>` + rename, so Go never
  reads a partial blob. DNS SAN matching is case-insensitive, tolerates a
  trailing dot, supports `*.<one-label>` and IP SANs, matching Go `x509`
  verification.
- Local IP/localhost TLS is unchanged: still a cached self-signed certificate
  under the same directory (PocketBase v0.42.3 fails those handshakes).

## Validation

- `cargo fmt --all -- --check` — clean.
- `cargo test -p ferrobase-cli --bin ferrobase` — 49 passed, including
  `tls::tests::acme_cache_round_trip_through_go_dir_cache_does_not_reissue`,
  `imports_go_style_sec1_certificate_and_reports_incompatible_cache` and
  `go_cache_file_names_and_san_matching_are_safe`.
- `cargo test -p ferrobase-cli --test tls_serve_cli` — 5 passed (self-signed
  reuse/redirect plus the live mock-CA HTTP-01 ACME flow).
- `cargo clippy -p ferrobase-cli --all-targets` — no diagnostics for
  `ferrobase-cli`; pre-existing warnings in dependency crates are unchanged.
- Full workspace tests were not run, per the ticket instructions.
