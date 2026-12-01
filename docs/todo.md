# Ferrobase — open work and release checklist

**As of:** 2026-12-02
**HEAD at this pass:** `feat/docs16` (from `master` `3bdcfaa`)
**Status:** core non-JS functionality is complete and the release-engineering
work is mostly done: release archives are 4/4 PASS at `0df86e2` (`r5i`, P0.2),
but they predate `3bdcfaa`, so a rebuild is pending. The
Rust dependency license bundle and SDK name are closed (P0.5/P0.6), and the P1
residuals are fixed or accepted with evidence. **GA is still blocked by real
vendor certification (P0.3) and the 72-hour soak (P0.4).** The Docker image is
locally verified, but its official clean-CI build has not run (P0.1). The
JS-migration path is **decided, not open**: no runner, new projects only
([ADR 0005](adr/0005-no-js-migrations.md)).

The in-scope core alignment (P2) has landed in part: the host `ServerBuilder`
lifecycle (plain HTTP and HTTPS), the expanded route/request API, the
declarative host `RouteSpec`, the API-level compile-time `RoutePlugin` trait
(`routes()` + `on_serve()`, installed with `ServerBuilder::route_plugin`; core
`Plugin` stays registration-only), the public
record service/model, the
record hooks wired from the shared pipeline for HTTP and `RecordService`, the
request-level `OnRecord*Request` hooks on the HTTP path, the
mailer/file/realtime/auto-backup hooks (ABI v3), the template-rendered mail
layout, basic HTML contextual escaping, startup migrations, delete/truncate
semantics and the model hooks (`OnModel*`, covering records, collection
writes, `_logs` request-activity rows and arbitrary tables through
`App::write_other_model`; `_logs` is one consumer). It is
**not finished**: **full** Go `html/template` contextual analysis (no CSS/JS
parser; conservative URL normalization; no CSS URL context), the plugin-ABI
`Record`/`RecordService` re-export
plus a transaction/batch handle, caller-supplied TLS configuration, P0.3, P0.4
and the manual P0.2 upload/rebuild remain. OnServe callbacks run in registration order.
Event-hook
`Hook`/`AsyncHook` priority ordering is implemented; the CLI-command registry is
**N/A / not a PocketBase contract**
(v0.42.3 has no `OnConsole`, and the fixed clap CLI covers the supported
commands). See the P2 section; do not read this page as a completion claim.

Related evidence:

- [Audit scoreboard](audit/after.md)
- [ADR 0005 — no JS migrations, no runner](adr/0005-no-js-migrations.md)
- [Security review](audit/security-review.md)
- [Backup/restore and DR drill](audit/backup-restore.md)
- [Soak harness and 72-hour runbook](audit/soak.md)
- [Release archives (P0.2)](release-archives.md)
- [Release readiness](release-readiness.md)
- [Rust dependency licenses](RUST_DEPENDENCIES.md)
- [Query fuzz semantic report](audit/query-fuzz-semantic.md)
- [Schema fuzz semantic report](audit/schema-fuzz-semantic.md)
- [Licensing guide](licensing.md)

Current verified headline (historical merged-tree gates are kept as the baseline
of record; after the record/mailer/file/realtime/auto-backup hook merges the
integration branch reported 2,016 workspace tests passed / 0 failed / 8 ignored,
the request-hooks commit adds 9 tests, a docs5 re-run passed 2,026 / 0 / 8
ignored, a master run before the staged-upload commit passed 2,045 / 0 / 9, and
the staged-upload commit `6e6c39c` passed 2,047 / 0 / 9; the TLS/HTTPS `OnServe`
commit `ace4964` passed 2,048 / 0 / 9, the HTML text-context autoescaping
commit `a121979` passed **2,051 / 0 / 9**, the model-hooks-for-`_logs` commit
`122f1f8` passed **2,052 / 0 / 9**, the declarative host `RouteSpec` commit
`dd2b313` passed **2,053 / 0 / 9**, the HTML attribute/script context commit
`efa77ed` passed **2,055 / 0 / 9**, the API-level `RoutePlugin` commit
`2221f4d` passed **2,056 / 0 / 9**, the CSS-context/URL-scheme commit
`0df86e2` passed **2,057 / 0 / 9**, and the generic other-model write pipeline
commit `3bdcfaa` passes **2,059 / 0 / 9**. At `3bdcfaa` the oracle's first run
reported 536/537 — only `import.unknown_field_type` body length 341 vs 338, the
known nondeterministic map-error text — and the immediate rerun reported
**537/537 exact**):

| Check | Result |
|---|---:|
| Curated differential (exact) | 537 / 537 on the immediate `3bdcfaa` rerun (first run 536/537, known `import.unknown_field_type` map-text length); 0 failed, 0 xfail |
| Query fuzz (semantic) | 10,900 / 10,900 |
| Schema fuzz (semantic) | 19,947 / 19,947 |
| Workspace tests | **2,059 passing / 0 failed / 9 ignored** at `3bdcfaa` (adds the two `other_model_pipeline.rs` tests); historical: 1,790 (3 ignored slow runs), integration report 2,016, docs5 re-run 2,026 / 0 / 8, staged uploads 2,047, TLS `OnServe` 2,048, HTML autoescaping 2,051, model hooks for `_logs` 2,052, host `RouteSpec` 2,053, HTML attribute/script contexts 2,055, API `RoutePlugin` 2,056, CSS contexts/URL schemes 2,057 |
| Playwright | 23 / 23 |
| Static site build | 37 content pages (40 HTML pages incl. landing/404); links/anchors OK |

---

## P0 — required before calling production-ready

### P0.1 Rebuild and verify the Docker image

**Status:** local build and smoke PASS; official release workflow / clean-CI
build **unverified** — not fully closed

**Owner:** release

- [x] `docker build -t ferrobase:local .` on a local machine. The first attempt
      failed while fetching the `docker.io` build frontend; the retry built.
- [x] Runtime image contains `/usr/share/licenses/ferrobase/LICENSE` and
      `THIRD_PARTY_NOTICES.md`.
- [x] Run as uid 1000 with a fresh `/pb_data`: `/api/health`, `/_/`, and a
      create/read/restart cycle pass.
- [ ] Run `.github/workflows/release.yml` (or an equivalent clean CI checkout)
      and record the image digest and exact build command in
      [production.md](production.md).

**Done when:** the image builds from a clean CI context and the above smoke
checks pass — the local half is done, the clean-CI half is not.

### P0.2 Produce and verify release archives

**Status:** **4/4 PASS at `0df86e2`** — four targets packaged, checksummed and
verified after CSS-context/URL-scheme escaping (`r5i`). The set predates
`3bdcfaa`; rebuild after that commit is pending, and the GitHub release upload
remains manual

**Owner:** release

- [x] Added `tools/release/package.mjs`, which resolves the version from
      `cargo metadata`, builds `ferrobase-cli` for a target (natively or in a
      Docker image), stages the six payload files, writes the `.tar.gz` plus
      `.sha256`, and verifies gzip magic, checksum, exact tar members, no
      absolute/`..` paths or symlinks, file bytes, `0755` mode and
      `ferrobase --version`.
- [x] All four targets build and pass `--version` from the extracted archive
      (current `r5i` set built at `0df86e2`):

| Target | Bytes | SHA-256 |
|---|---:|---|
| `x86_64-unknown-linux-gnu` | 11,247,646 | `93b4d90216f8a1a4b322de15da244ace19addd8246bbf0c3b3ddc4619b4d3f56` |
| `aarch64-unknown-linux-gnu` | 10,761,722 | `2b47978926a67b2a44a4fcb0ee1bbca39954b095ac1a619a2fbb218a221c7b26` |
| `aarch64-apple-darwin` | 10,036,418 | `2509d2098c3e97fb2da3788aa9d29bf137c076158de3703e0930ca0289ba5eb7` |
| `x86_64-apple-darwin` | 10,717,063 | `1b885ed8d2b07b89b414a85980de18d97f7083bb2872bb5b46434ecac06437d4` |

- [x] Each archive contains `ferrobase`, `README.md`, `LICENSE`,
      `THIRD_PARTY_NOTICES.md`, `production.md` and `docs/RUST_DEPENDENCIES.md`.
- [x] Historical four-target clean-dir smoke passed (see
      [release-archives.md](release-archives.md)). For the current `r5i` set,
      clean-dir smoke is **2/4**: `aarch64-apple-darwin` natively and
      `x86_64-unknown-linux-gnu` in a `linux/amd64` container were extracted
      into an empty data/migrations directory and served, with `/api/health` and
      `/_/` both returning `200`; the other two targets pass extracted
      `--version`.
- [ ] Rebuild the four-target set after `3bdcfaa` (the current `r5i` set was cut
      at `0df86e2`; no newer build exists).
- [ ] Attach the archives to a GitHub release (manual; requires a `v0.1.0` tag).
      The `r5i` set in `/tmp/fb-release-r5i` was built at `0df86e2`. Archives live outside the repository
      and are **not** committed.

**Done when:** all four archives exist, checksums match, and each passes the
smoke test — met for `0df86e2`, pending rebuild at `3bdcfaa`.
Publishing is the remaining manual step.

### P0.3 Certify public external integrations

**Status:** mock/private-CA/MinIO only; **hard blocker for GA**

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
vendor, including at least one failure path. The local loopback fakes and
MinIO are not a substitute.

### P0.4 Security review, soak and disaster recovery

**Status:** security review and restore drill pass; **72-hour soak not run** —
only 95 s and 300 s smoke runs; **hard blocker for GA**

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
restore drill has a dated record — met; **only the 72-hour soak remains**.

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
- [x] Change dashboard SDK examples back to the upstream `pocketbase` package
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

| # | Item | Final status |
| ---: | --- | --- |
| P1.1 | 5 multi-relation sort cases | **Closed as a deterministic superset.** Same status, `totalItems`, id set and item bodies; Go's `DISTINCT … ORDER BY joined.col` representative row is SQLite-plan-dependent (adding indexes + `ANALYZE` changed Go's own order on all five). Ferrobase appends the base `id` as the final `ORDER BY` key for every multiple/back-relation sort without a unique key, so every page walk returns each record exactly once in a stable order. `sort=<field>,id` remains a valid explicit recipe. Not exact Go page parity. |
| P1.2 | Phantom-cache statuses | **Fixed and now matches Go.** After a failed first import save, `GET .../records` is Go's generic `400`; record view/PATCH/DELETE and collection PATCH/DELETE are generic `404` (the collection cache is kept); truncate/create are `400` with Go's messages. `audit/after.md` was corrected to the test. |
| P1.3 | SMTP text-only errors | **Accepted with evidence.** TLS “not trusted” names the leaf CN or reports “certificate signed by unknown authority” in Go; rustls reports `UnknownIssuer` without exposing the peer certificate, and Go's reset text carries a per-connection socket pair that two Go runs print differently. Stable status/envelope/prefix match; MIME for the 5 templates + 3 real flows is byte-identical after normalising volatile values. |
| P1.4 | Panic stack | **Accepted with evidence.** Both return `500` with the same stable `[PANIC RECOVER] …` message; Go appends a non-deterministic `runtime.Stack` snapshot (goroutine ids, PCs, build paths), and the release profile is `panic = "abort"` with no Rust backtrace on this path. Stable status/envelope/prefix match. |
| P1.5 | ZIP64 layout | **Fixed, byte-identical to Go 1.27.** The Go `archive/zip` writer is ported exactly (zip64 extra field ordering, sentinel/`version needed` rules, 64-bit descriptors, end record + locator). Verified against 4 GiB sparse and 65,535-entry archives; normal archives are unchanged. |
| P1.6 | S3 wire shape | **Accepted with evidence.** Multipart failure-path request counts now match Go (at most `MaxConcurrency` failed part uploads before abort); remaining GET/HEAD/thumbnail differences are deliberate — Rust issues fewer requests with identical status, headers and bytes. Concurrent `UploadPart` wire order is scheduling-dependent on both sides; the complete XML is sorted. |
| P1.7 | Record-dir cleanup timing | **Accepted with evidence.** Go defers the empty-directory removal through `FireAndForget` (local window measured 0.03–0.4 ms, not 25–30 ms); the record row is already gone, so no HTTP client can observe the window. Ferrobase keeps the cleanup awaited before `204`, which avoids Go's delete/recreate race. |
| P1.8 | WAL/SHM side files | **Fixed/accepted.** Go's post-backup `PRAGMA wal_checkpoint(TRUNCATE)` now runs on the live and auxiliary connections after the `VACUUM INTO` snapshots, so `data.db-wal` matches the oracle. Runtime sidecar presence still depends on SQLite journal state (accepted); backups never include `-wal`/`-shm` and are byte-equivalent. |

---

## P2 — core alignment (in scope; partially landed, remainder open)

Designs accepted 2026-12-02. Much of the implementation has landed and the rest
is tracked work, not a product boundary:

- **W23 / [RFC 0003](rfc/0003-record-service-and-proxy.md)** — implemented:
  `ferrobase-record` authoritative `Record`, Rust-native projection (no Go
  reflection), `ProxyRecord`, the `RecordProxy` derive, and through
  `RecordService`: find/save/delete, record hooks (before/success/error,
  `ABI_VERSION = 3`, wired for HTTP and the service via `record_hooks.rs`),
  staged file uploads in `save` (bytes through the shared multipart
  select/validate/store pipeline on create and update; metadata-only files
  `400`), custom data not persisted and `find_by_id` bypassing `viewRule`.
  Remaining: HTTP read-path migration to `Record`.
- **W22 / [RFC 0003](rfc/0003-record-service-and-proxy.md)** — implemented:
  public `RecordService` over the shared pipeline plus record hooks fired from
  that pipeline for both HTTP and the service, the five request-level
  `OnRecord*Request` hooks on the HTTP path, the model hooks (records,
  collection writes, `_logs` request-activity rows and arbitrary tables
  through `App::write_other_model`; `_logs` is one consumer), and the
  mailer/file/realtime/
  auto-backup hooks. Remaining: the
  `ferrobase-plugin-api` re-export of
  `Record`/`RecordProxy`/`RecordService`, and a transaction/batch handle.
- **[RFC 0002](rfc/0002-core-server-lifecycle.md)** — implemented:
  `ServerBuilder` host lifecycle (bind → OnServe → freeze → accept →
  terminate), `ServeEvent`/`ServeTls`/`ServeError`, `on_serve`, listener factory,
  `bind_addr`, plain-HTTP CLI adoption, HTTPS CLI adoption through
  `prepare_with_listener` (the hook runs after the TLS listener is bound and
  before accept; the CLI still owns TLS/ACME termination), the expanded
  `RouteTable`/`RouteContext`/`Response` API and the declarative **host**
  `RouteSpec` (`get`/`post`/`put`/`patch`/`delete`/`route(MethodSet, …)` with
  `with_auth`/`named`/`body_limit`, installed by `route_spec`/`route_specs`
  into the same table, validation, layers and manifest; test
  `route_spec_installs_handler_auth_and_manifest_name`), and the **API-level**
  `RoutePlugin` trait (`ferrobase_api::server::RoutePlugin` with
  `name`/`routes`/`on_serve`; `ServerBuilder::route_plugin` installs routes
  through `route_specs` and appends `on_serve` after bind, before freeze; test
  `route_plugin_installs_routes_and_runs_on_serve`). Core
  `ferrobase_core::Plugin` stays registration-only by design; a plugin may
  implement both. Remaining: a caller-supplied TLS configuration (mTLS,
  custom certificate sources). OnServe callbacks run in registration order.
  Event-hook `Hook`/`AsyncHook` priority ordering is implemented.
- **[RFC 0004](rfc/0004-extension-surfaces.md)** — implemented: the fixed mail
  layout rendered through `ferrobase-template` with byte-identical fixtures,
  `TemplateKind::Html` basic contextual escaping (text/attribute values use the
  Go-compatible `& < > " '` set; `on*` event attributes and `<script>` bodies
  use the JS escaper; `<style>` bodies and `style` attributes use a minimal
  `escape_css` — ASCII alphanumerics, space/tab, `-`, `_`, `.`, `#`, `%` pass
  through and every other character becomes a CSS hex escape `\XX `; URL
  attributes use a scheme allowlist — relative (`""`, `/`, `./`, `../`, `#`,
  `?`) and `http`/`https`/`mailto`/`tel`/`ftp` are HTML-escaped, any other
  scheme including `javascript:`, `vbscript:`, `data:` becomes `#ZgotmplZ`;
  `Value::Html` verbatim and `html` escaped once), startup-applied compiled Rust
  migrations (per-migration `transaction_immediate`, JS still rejected),
  collection-delete reference pre-scan and truncate-via-cascade. Remaining:
  **full** Go `html/template` contextual analysis (no CSS/JS parser;
  conservative URL normalization; no CSS URL context), which stays a
  deliberate limit. The CLI-command registry is **N/A / not a PocketBase
  contract**.
- **Not landed anywhere:** the plugin-ABI `Record`/`RecordService`
  re-export plus a transaction/batch handle. Caller-supplied TLS
  configuration, P0.3, P0.4 and the manual P0.2 upload/rebuild also remain.
  The generic other-model write pipeline landed at `3bdcfaa`:
  `App::write_other_model(table, value, action, write)` wraps a caller-owned
  SQL write with the model-hook phase order, and
  `trigger_other_model_create`/`_update`/`_delete` remain for custom write
  boundaries (only create has success/error wrappers).

The historical 1,790 workspace tests / 537 differential output remains the gate
of record; the integration branch reported 2,016 / 0 / 8, the request-hooks
commit adds 9 tests, and the docs5 re-run passed **2,026 / 0 / 8**. The
staged-upload commit `6e6c39c` passed **2,047 / 0 / 9 ignored**; the TLS/HTTPS
`OnServe` commit `ace4964` passed **2,048 / 0 / 9 ignored**; the HTML
text-context autoescaping commit `a121979` passed **2,051 / 0 / 9 ignored**;
the model-hooks-for-`_logs` commit `122f1f8` passed **2,052 / 0 / 9 ignored**;
the declarative host `RouteSpec` commit `dd2b313` passed **2,053 / 0 / 9
ignored**; the HTML attribute/script context commit `efa77ed` passed **2,055 /
0 / 9 ignored**; the API-level `RoutePlugin` commit `2221f4d` passed **2,056 / 0
/ 9 ignored**; the API-level `RoutePlugin` commit `2221f4d` passed **2,056 / 0
/ 9 ignored**; the CSS-context/URL-scheme commit `0df86e2` passed **2,057 /
0 / 9 ignored**; and the generic other-model write pipeline commit `3bdcfaa`
passes **2,059 / 0 / 9 ignored**. The curated oracle's first run at `3bdcfaa`
reported 536/537 (only `import.unknown_field_type` body length 341 vs 338, the
known nondeterministic map-error text); the immediate rerun reported
**537/537 exact**.

---

## Product boundaries (intentionally out of scope)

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
2. **Public vendor certification depth**: which providers must be certified
   for GA (P0.3 names ACME, Google, GitHub, a real SMTP relay and a real S3
   provider), and whether any can be acceptably marked “operator-tested at
   deployment” instead of vendor-certified by the project.

The ZIP64 byte-layout question is no longer open: P1.5 made normal and zip64
archives byte-identical to Go.

---

## Suggested order

1. **P0.3** real ACME/OAuth/SMTP/S3 certification — GA blocker.
2. **P0.4** 72-hour soak on a dedicated host — GA blocker.
3. **P0.1** clean-CI Docker build and image-digest record — closes the local/CI
   verification gap.
4. **P0.2** GitHub release upload once a `v0.1.0` tag exists (manual; archives
   are already verified).
5. P1 items need no action: P1.1/P1.3/P1.4/P1.6/P1.7/P1.8 are accepted residuals
   and P1.2/P1.5 are fixed. **P2 is in scope** (it overrides the earlier
   exclusion); finish the remaining W22/W23, RFC 0002 and RFC 0004 stages listed
   above rather than treating them as boundaries.