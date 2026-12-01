# Ferrobase — open work and release checklist

**As of:** 2026-12-01  
**HEAD:** `b55bafc` (plus the uncommitted Node tooling/`website` migration)  
**Status:** core non-JS functionality complete; remaining work is release
engineering, public vendor certification and the 72-hour soak. The JS-migration
path is **decided, not open**: no runner, new projects only
([ADR 0005](adr/0005-no-js-migrations.md)).

Related evidence:

- [Audit scoreboard](audit/after.md)
- [ADR 0005 — no JS migrations, no runner](adr/0005-no-js-migrations.md)
- [Security review](audit/security-review.md)
- [Backup/restore and DR drill](audit/backup-restore.md)
- [Soak harness and 72-hour runbook](audit/soak.md)
- [Rust dependency licenses](RUST_DEPENDENCIES.md)
- [Query fuzz semantic report](audit/query-fuzz-semantic.md)
- [Schema fuzz semantic report](audit/schema-fuzz-semantic.md)
- [Licensing guide](licensing.md)

Current verified headline:

| Check | Result |
|---|---:|
| Curated differential | 272 / 272 |
| Query fuzz (semantic) | 10,900 / 10,900 |
| Schema fuzz (semantic) | 19,947 / 19,947 |
| Workspace tests | 55 groups / 1,502 passing |
| Playwright | 23 / 23 |
| Static site | https://a876691666.github.io/ferrobase/ (200) |

---

## P0 — required before calling production-ready

### P0.1 Rebuild and verify the Docker image

**Status:** blocked by registry network at the last attempt  
**Owner:** release

- [ ] Retry `docker build -t ferrobase:local .` after network recovery.
- [ ] Confirm `/usr/share/licenses/ferrobase/LICENSE` and
      `THIRD_PARTY_NOTICES.md` exist in the runtime image.
- [ ] Run the container as uid 1000 with a fresh `/pb_data` volume.
- [ ] Check `/api/health`, `/_/`, and a create/read/restart cycle.
- [ ] Record the image digest and the exact build command in
      [production.md](production.md).

**Done when:** image builds from a clean context and the above smoke checks pass.

### P0.2 Produce and verify release archives

**Status:** workflow exists; not exercised after the license/branding changes  
**Owner:** release

- [ ] Run `.github/workflows/release.yml` for all four targets
      (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`,
      `aarch64-apple-darwin`, `x86_64-apple-darwin`).
- [ ] Confirm each tarball contains `ferrobase`, `README.md`, `LICENSE`,
      `THIRD_PARTY_NOTICES.md`, `production.md` and the `.sha256` file.
- [ ] Install each archive on a clean machine/container and run
      `serve --http 127.0.0.1:8090`; verify health and dashboard.
- [ ] Attach the archives to a GitHub release or document the manual publish
      step.

**Done when:** all four archives exist, checksums match, and each passes the
smoke test.

### P0.3 Certify public external integrations

**Status:** mock/private-CA/MinIO only  
**Owner:** integrations

- [ ] **ACME**: real domain, HTTP-01 and/or DNS-01, issuance, renewal and
      failure fallback.
- [ ] **OAuth2**: at least Google and GitHub; callback, state/PKCE, account
      linking, denial and provider-error paths.
- [ ] **SMTP**: real relay with STARTTLS/AUTH; verification, reset, email-change,
      auth-alert and OTP templates; bounce/limit behavior.
- [ ] **S3**: real provider (AWS or compatible); signed PUT/GET/LIST/DELETE,
      multipart ≥6 MiB, 403/5xx, timeout and cleanup.
- [ ] Record provider, region, date and observed behavior in
      [production.md](production.md) or a new certification note.

**Done when:** each integration has a dated, reproducible test against a real
vendor, including at least one failure path.

### P0.4 Security review, soak and disaster recovery

**Status:** security review and restore drill complete (no open high/critical);
72-hour soak harness ready and smoke-passing, full 72-hour run still pending  
**Owner:** security / ops

- [x] Independent review of authentication, authorization/rules, file uploads,
      S3 signing, SSRF surface, CORS, rate limits and secret storage —
      [security-review.md](audit/security-review.md); 1 high fixed with tests,
      3 low and 6 info documented, 0 open high/critical.
- [ ] 72-hour soak with concurrent reads/writes, realtime clients, file uploads
      and cron — harness, smoke runs and runbook in
      [soak.md](audit/soak.md); requires a dedicated host and 72 h wall clock.
- [x] Failure drills: process crash (kill -9), SQLite lock contention,
      interrupted restore, S3 outage, SMTP outage, 1-minute cron backup.
      Disk-full and power-loss were not physically simulated (documented).
- [x] Restore a backup into a clean directory and verify
      records/files/settings — 72/72 checks, plus API restore on a fresh
      instance ([backup-restore.md](audit/backup-restore.md)).
- [x] Document RPO/RTO and the recovery commands —
      [backup-restore.md](audit/backup-restore.md) and
      [production.md](production.md) §4.

**Done when:** findings are triaged, no open high/critical issue remains, and a
restore drill has a dated record — met; only the 72-hour soak remains.

### P0.5 Complete the Rust dependency license bundle

**Status:** complete — generated from `Cargo.lock`, policy-gated and shipped  
**Owner:** release / legal

- [x] Generate a third-party license report from `Cargo.lock`
      (`node tools/gen-rust-licenses.mjs`) —
      [RUST_DEPENDENCIES.md](RUST_DEPENDENCIES.md): 406 crates, 262 license
      texts, policy PASS.
- [x] Include it in release archives and the Docker image — release staging
      copies `docs/RUST_DEPENDENCIES.md`; the image installs it under
      `/usr/share/licenses/ferrobase/`.
- [x] Confirm all licenses are compatible with the chosen distribution model —
      permissive families only; the LGPL-2.1 branch of `r-efi` is unused
      (MIT branch taken), documented in the report.
- [x] Keep [THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md) and
      [licensing.md](licensing.md) in sync, with
      `node tools/gen-rust-licenses.mjs --check` in the release workflow.

**Done when:** a formal distribution contains the complete Rust dependency
notice bundle — met.

### P0.6 Resolve the SDK package name

**Status:** resolved — examples use the upstream `pocketbase` package; CI
enforces it  
**Owner:** SDK / docs

- [x] Decision: do **not** publish; the examples use the upstream
      `pocketbase` package (option B).
- [x] change dashboard SDK examples back to the upstream `pocketbase` package
      until `ferrobase` exists.
- [x] Make the static site, README and dashboard examples agree — dashboard
      JS/Dart samples, `website/`, README and docs all use `pocketbase`;
      `tools/check-sdk-package.mjs` guards the rule.
- [x] Add a CI check that forbids importing an unpublished package name in
      examples — `sdk-package-name` job in `.github/workflows/ci.yml`.

**Done when:** every documented import resolves from a public registry, or the
examples clearly use the upstream package — met.

---

## P1 — compatibility and operational edges

| # | Item | Action |
|---:|---|---|
| P1.1 | 5 multi-relation sort cases | **Closed as a deterministic superset.** Semantic results match, but page order cannot: Go's `DISTINCT … ORDER BY joined.col` representative row is SQLite-plan-dependent (adding an index + `ANALYZE` changed Go's own order on all five), so there is no stable Go page order to copy. Ferrobase now appends the base `id` as the final `ORDER BY` key for every multiple/back-relation sort without a unique key: every page walk returns each record exactly once, in the same order for every page size. `sort=<field>,id` remains a valid explicit recipe. |
| P1.2 | Phantom cache audit text | `docs/audit/after.md` still describes two deliberately different statuses, while current code/tests expect Go's 400/404 parity. Reconcile the doc with the test. |
| P1.3 | SMTP text-only errors | TLS “not trusted” and connection-reset messages differ in wording; status/envelope already match. Decide whether to match Go's exact strings. |
| P1.4 | Panic stack | Both return 500 with the same stable message; Rust omits Go's goroutine stack. Optional: capture a Rust backtrace at `panic=abort` build time. |
| P1.5 | ZIP64 layout | Valid and restorable but not byte-identical to Go. Only pursue if byte-level backup parity is a requirement. |
| P1.6 | S3 wire shape | Request count/part order differs; bytes, status and cleanup match. Document or align if billing/request-count parity matters. |
| P1.7 | Record-dir cleanup timing | Rust removes synchronously, Go after ~25–30 ms; final state identical. No action unless a client depends on the window. |
| P1.8 | WAL/SHM side files | Logical data identical; file presence depends on SQLite state. Document for backup tooling. |

---

## P2 — intentionally out of scope

These are either explicitly excluded by the product decision or not required for
the current single-node BaaS target:

- JavaScript hooks, JSVM and `pb_hooks/*.js`.
- JavaScript migration execution **and any JS→Rust migration runner or port
  tool**. Decided 2026-12-01: new projects only, no tool
  ([ADR 0005](adr/0005-no-js-migrations.md)). Existing JS-migration projects
  run PocketBase once and port the schema to compiled Rust migrations.
- `--automigrate`, `migrate collections`, `history-sync` and Go migration rollback.
- `update` online self-update (replace the binary instead).
- Installer auto-opening a browser URL (installer row and `.notify/` are implemented).
- Go plugin ABI (Rust `Plugin` is the extension model).
- Windows build/service integration (not tested; add only if Windows is a target).
- Hosted demo and custom domain (the project publishes a static GitHub Pages site only).
- Multi-node clustering (PocketBase is single-node SQLite; Ferrobase matches that architecture).

---

## Open product decisions

1. **Windows**: in scope or not?
2. **Exact backup parity**: is ZIP64 byte layout a requirement, or is
   “valid/restorable and normal ZIP byte-identical” sufficient?

*(The JS-migration policy is no longer open: new projects only, no runner — see
[ADR 0005](adr/0005-no-js-migrations.md). The SDK identity is resolved: the
examples use the upstream `pocketbase` package and CI enforces it — see P0.6.)*

---

## Suggested order

1. Docker + release archives (P0.1, P0.2).
2. Real ACME/OAuth/SMTP/S3 certification (P0.3).
3. 72-hour soak on a dedicated host (P0.4 remaining item).
4. P1 items as needed; leave P2 excluded unless the product scope changes.
