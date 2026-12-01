# TLS / HTTPS serving

`ferrobase serve` terminates TLS in-process, matching PocketBase's `serve`
flags and listener split. This document records what was measured on the Go
oracle (v0.42.3, `022d53e`) and how Ferrobase maps it.

## Flags and listeners

| Invocation | HTTP listener | HTTPS listener | Certificate |
|---|---|---|---|
| `serve` | `127.0.0.1:8090` | — | — |
| `serve --https 127.0.0.1:8443` | `127.0.0.1:8090` (redirect) | `127.0.0.1:8443` | self-signed |
| `serve --https 127.0.0.1:8443 --http 127.0.0.1:8080` | `127.0.0.1:8080` (redirect) | `127.0.0.1:8443` | self-signed |
| `serve example.com` | `0.0.0.0:80` (ACME challenge + redirect) | `0.0.0.0:443` | ACME |
| `serve example.com --https 127.0.0.1:8443 --http 127.0.0.1:8080` | `127.0.0.1:8080` | `127.0.0.1:8443` | ACME for `example.com` |
| `serve --https ""` (no domains) | default HTTP, no TLS | — | — |
| `serve example.com --https ""` | `0.0.0.0:80` | `0.0.0.0:443` | ACME (Go fills in the default) |

Go's `cmd/serve.go` applies the domain defaults when at least one positional
argument is present; Ferrobase's `resolve_https_addr` mirrors that, including
the `--https ""` edge case.

Both listeners behave like Go:

* plain HTTP answers `/.well-known/acme-challenge/<token>` and 302-redirects
  everything else to HTTPS;
* the redirect target is Go `autocert.handleHTTPRedirect`'s exact shape:
  `https://<host>:443<path?query>` when the `Host` header carried a port, and
  `https://<host><path?query>` when it did not;
* non-GET/HEAD requests get `400 Use HTTPS`;
* challenge lookups use the raw `Host` against the certificate host allow-list
  (a `Host` with a non-default port gets `403`, like `autocert.HostWhitelist`);
* an unknown challenge token gets `404 acme/autocert: certificate cache miss`;
* if the redirect listener cannot bind, the HTTPS listener keeps serving (Go
  ignores the `go http.ListenAndServe` error too);
* if the HTTPS listener cannot bind, startup fails with a non-zero exit code.

`www.<domain>` is added implicitly for every non-`www` certificate host and
307-redirects to the bare domain on the HTTPS listener, matching
`apis/wwwRedirect`.

## Certificate cache

Everything lives in `<dataDir>/.autocert_cache`, PocketBase's
`core.LocalAutocertCacheDirName`:

| Mode | Files | Notes |
|---|---|---|
| Self-signed | `ferrobase-local-<hosts>.crt`, `.key`, `.json` | reused across restarts; regenerated when the host set changes or after 365 days; directory `0700`, files `0600` |
| ACME native | `cached_account_<hash>`, `cached_cert_<hash>` | `rustls-acme::caches::DirCache`; files are chmodded to `0600` after each store |
| ACME Go-compatible | `acme_account+key`, `<domain>` (and `<domain>+rsa` when read) | Go `autocert.DirCache` names, written as a mirror on every ACME store |

Go's `autocert.DirCache` has no hashing: the cache key *is* the file name, and
the file content is the raw cache blob. The two formats are:

| Purpose | Go file | Go content | Native rustls-acme file | Native content |
|---|---|---|---|---|
| Account key | `acme_account+key` (legacy `acme_account.key`) | PEM `EC PRIVATE KEY` (SEC1) or `PRIVATE KEY` | `cached_account_<sha256>` | raw PKCS#8 DER |
| Certificate | `<domain>` | PEM private key, then the chain | `cached_cert_<sha256>` | PEM PKCS#8 key, then the chain |

Ferrobase writes both representations, so PocketBase can read a cache that
Ferrobase produced. On startup it also reads Go-format entries:

- **Account key** — imported and converted to PKCS#8 (SEC1 keys are re-wrapped),
  so switching from PocketBase does not register a second ACME account.
- **Certificate** — imported when one Go file covers *every* configured host
  (the bare domain plus the implicit `www.` host). Ferrobase requests one
  certificate for all hosts, so it can use such a file directly without
  re-issuance.

### Migrating between PocketBase and Ferrobase

Go's `autocert` obtains one certificate per SNI host, so a PocketBase cache
normally contains separate `<domain>` and `www.<domain>` certificates. Two
single-host certificates with different keys cannot be merged into the one
multi-host certificate Ferrobase orders (`rustls` has one `CertifiedKey` per
entry, Go has one key per file), so merging is impossible by construction. The
decision is made explicit rather than implicit:

- `GoCompatibleDirCache::migration_report()` returns a
  `GoCacheMigrationReport` with `GoCertAction` (`None`, `Reuse(path)` or
  `Reissue { files, reason }`) and `GoAccountAction` (`None`, `Reuse(path)` or
  `RegisterNew { files, reason }`). Startup logs are derived from the same
  decision, and a re-issue is logged with `reissue = true`.
- A per-host cache therefore imports the host-independent account key
  (`acme_account+key`) and orders exactly one new multi-host certificate. The
  reason includes `GO_PER_HOST_REISSUE_REASON`; nothing is silently ignored.
  After that one issuance the cache is compatible in both directions,
  including Ferrobase → PocketBase → Ferrobase switches (the mirror is
  re-imported). If PocketBase renews afterwards it writes per-host files again,
  so the next Ferrobase start may request one new certificate; the running
  server keeps serving its native certificate until the renewal window.

Go creates `.autocert_cache` lazily on the first successful put; Ferrobase
creates it on startup, which is harmless. Temporary files are written as
`.<name>.tmp<pid>` and published by rename, so Go never observes a partial
blob.

## Self-signed mode (IP / localhost)

Go v0.42.3 does **not** generate a self-signed certificate. For
`serve --https 127.0.0.1:PORT` it configures `autocert.Manager` with the IP as
the host policy and serves; because ACME cannot issue for an IP, `GetCertificate`
fails and every handshake gets a TLS `internal error` (`tls: no certificates
configured`, observable as curl error 35). No `.autocert_cache` file is written.

Ferrobase deliberately improves this dead end: any certificate host that is an
IP literal or a local name (`localhost`, `*.localhost`) gets a generated
self-signed certificate covering the requested host plus `localhost`,
`127.0.0.1` and `::1`. `curl -k https://127.0.0.1:PORT/api/health` therefore
returns the normal API response. This is the one intentional behavioural
divergence in this area; it turns an unusable local-TLS mode into a usable one
and is reported in the final implementation summary.

## ACME mode (DNS domains)

* Challenge type: **HTTP-01** on the plain HTTP listener (`:80` by default).
  Go's autocert also supports TLS-ALPN-01; Ferrobase implements HTTP-01, which
  is what the task required and what works behind most setups.
* Directory: Let's Encrypt **production**
  (`https://acme-v02.api.letsencrypt.org/directory`), matching Go's autocert.
* Cache/account reuse: `rustls-acme` stores the account key and issued
  certificate in `.autocert_cache`, so restarts do not re-register or re-issue.
* `www.<domain>` is included in the order and redirects to the bare domain.

### Live-ACME limitations

* Ferrobase starts the ACME order **at server startup**, whereas Go's autocert
  only contacts the CA from `GetCertificate` (on the first TLS handshake for
  that host). Startup therefore needs outbound HTTPS to the ACME directory; on
  an offline host the order fails, logs `ACME error`, backs off, and the server
  keeps running (HTTP redirects still work, TLS handshakes fail until a
  certificate exists). This is documented rather than faked.
* No live public-ACME issuance is exercised by the test suite. The real ACME
  code path is covered against a local mock CA over plain HTTP: it implements
  the RFC 8555 directory/nonce/account/order/authz/challenge/finalize/cert
  endpoints, validates HTTP-01 by checking the challenge token was requested,
  signs the client CSR with a mock CA, and the test then completes a rustls
  handshake trusting that CA
  (`crates/ferrobase-cli/tests/tls_serve_cli.rs`). The public Let's Encrypt
  endpoint is never contacted.
* `FERROBASE_ACME_DIRECTORY` overrides the directory URL. It exists so the mock
  CA (and private/step-ca deployments) can drive the same code path; it is not
  a PocketBase CLI flag.

## Tests

* `cargo test -p ferrobase-cli --bin ferrobase` — flag/default resolution,
  redirect target, self-signed generation/reuse/permissions, rustls config,
  and the Go `autocert.DirCache` round trip: write a cache, delete the native
  entries, reload from the Go-format files (PKCS#8 and SEC1 key material) and
  assert the certificate/account load without re-issuance. The per-host
  fixture-directory test asserts the explicit re-issue decision (both files,
  account key reused, `GO_PER_HOST_REISSUE_REASON` present), that the entries
  are not served as the multi-host certificate, and that after the new
  issuance a restart reports `GoCertAction::Reuse`. (The crate has no lib
  target; `--bin ferrobase` is the equivalent of the task's `--lib`.)
* `cargo test -p ferrobase-cli --test tls_serve_cli` — real binary + real TCP:
  TLS handshake with the generated cert, API request, certificate reuse across
  restarts, 0600 key/0700 dir, HTTP redirect quirks, challenge 404/403,
  `Use HTTPS`, `--https ""` staying plain HTTP, and the full mock-CA ACME
  HTTP-01 flow including `www` redirect.