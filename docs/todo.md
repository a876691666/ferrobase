# Ferrobase — open work and release checklist

**As of:** 2026-12-02
**HEAD at this pass:** merged **`c5be33f`** (the `feat/p3w` worktree was reset
to it; documentation changes only)
**Status:** core non-JS functionality is complete and the release-engineering
work is mostly done: the `r5j` archive set verified 4/4 at `20370af`, but it is
**stale** — it predates the plugin facade (`8096261`), CSS `url()` (`c8fb860`),
record-service transaction (`caa4437`), `OnServe` priority (`e7b1a06`),
JS/HTML hardening (`5707442`), URL/CSS escaping (`187dbef`), W23 read-path
hydration (`3c92f9b`), the W23-T1..T6 Record-aware create/update work and the
PARSER-P3E/P3W template engine. The `r5k` rebuild is **partial (2/4)**: both
macOS targets were rebuilt from `3c92f9b` and verified in
`/tmp/fb-release-r5k` with clean-dir smoke (`/api/health` and `/_/` `200`),
while the two Linux targets are **not built** because the Docker daemon is
unavailable. Neither set is a complete current release, and P0.2 upload
has not run. The
Rust dependency license bundle and SDK name are closed (P0.5/P0.6), and the P1
residuals are fixed or accepted with evidence. **GA is still blocked by real
vendor certification (P0.3) and the 72-hour soak (P0.4).** The Docker image is
locally verified, but its official clean-CI build has not run (P0.1). The
JS-migration path is **decided, not open**: no runner, new projects only
([ADR 0005](adr/0005-no-js-migrations.md)).

The in-scope core alignment (P2) has landed in part: the host `ServerBuilder`
lifecycle (plain HTTP and HTTPS), the expanded route/request API, the
declarative host `RouteSpec`, the API-level compile-time `RoutePlugin` trait
(`routes()` + priority-ordered `on_serve()`, installed with
`ServerBuilder::route_plugin`; core `Plugin` stays registration-only), the
public
record service/model, **all 88 PocketBase runtime hooks** (`HookKind` grew
36 → 89 additively in ABI v3; 88 `AppHooks` slots + `OnServe`): the record
pipeline including validate/execute/enrich/query, the five request-level record
hooks, the full collection lifecycle (validate/execute/after-success/after-error)
and the six collection request hooks, the twelve auth hooks, the five record
mailer flows, settings list/update, the batch request, plus the generic
mailer/file/realtime/auto-backup hooks, the template-rendered mail
layout, HTML/JS/CSS contextual escaping (including CSS `url(...)`), startup
migrations, delete/truncate
semantics, the model hooks (`OnModel*`, covering records, collection
writes, `_logs` request-activity rows and arbitrary tables through
`App::write_other_model`; `_logs` is one consumer), and the record-service
closed pieces (`ferrobase_api::plugin_api` re-export, `RecordService::transaction`).
It is **not finished**: the W23 **storage/validation/SQL boundary** is still
`Map<String, Value>` and post-hydration read processing
(expand/visibility/fields) still runs on maps — an **architectural boundary
residual, not a behavioral parity gap**; the create/update hook/validation
payloads and auth password/tokenKey merge are Record-aware (W23-T1..T6), and
the read path hydrates through `Record` (`3c92f9b`), with no byte-level
`Record` purity claimed. The template engine is now Go's load-time rewrite
(P3E/P3W), with only **P4 named-template specialization** (3 strict-corpus
rows), the documented entity/HTML approximations and Go error text/columns
remaining (RFC 0005 Appendix D). Also open:
caller-supplied TLS configuration, P0.3, P0.4
and the manual P0.2 `/tmp/fb-release-r5k` rebuild/upload. Event-hook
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

Current verified headline (**2026-12-02, merged `c5be33f`**, the final combined
gate; historical merged-tree gates are kept as the baseline of record and
labeled):

| Check | Result |
|---|---:|
| Curated differential (exact) | **537 / 537 on both final-gate runs** (run1 and run2 identical; 0 failed, 0 xfail, 0 skipped) |
| Workspace tests | **2,186 passed / 0 failed / 10 ignored** |
| Template package | **154 passed / 0 failed / 0 ignored** (84 lib + 66 integration + 2 vectors + 2 doctests) |
| Strict Go context corpus | **196 cases = 193 pass + 3 P4 gaps, 0 fail** |
| Clippy / fmt | **PASS** — clippy exit 0 with 0 warnings; fmt exit 0 with no diff |
| Query fuzz (semantic) | 10,900 / 10,900 (historical) |
| Schema fuzz (semantic) | 19,947 / 19,947 (historical) |
| Playwright | 23 / 23 (historical) |
| Static site build | 40 HTML pages checked, PASS |

**TLS flake caveat:** the standalone test
`tls_listener_matches_plain_abort_and_keep_alive_rules`
(`crates/ferrobase-api/tests/realtime_transport.rs:746`, the 12 MiB JSON step)
hung in 1 of 7 standalone executions (future never woken); workspace runs
passed, and after killing the hung process the standalone test passed 3/3.
This is a **test-level flake, not a gate failure**.

Historical workspace counts (baseline of record): 1,790; integration report
2,016 / 0 / 8; docs5 re-run 2,026 / 0 / 8; staged uploads `10f64bc`
2,047 / 0 / 9; TLS `OnServe` `be6fcc9` 2,048 / 0 / 9; HTML autoescaping
`7ed76f4` 2,051 / 0 / 9; model hooks for `_logs` `98b14c4` 2,052 / 0 / 9; host
`RouteSpec` `75e102e` 2,053 / 0 / 9; HTML attribute/script contexts `b014b00`
2,055 / 0 / 9; API `RoutePlugin` `61430e4` 2,056 / 0 / 9; CSS contexts/URL
schemes `45b7aad` 2,057 / 0 / 9; generic other-model pipeline `20370af`
2,059 / 0 / 9; previous docs baselines `034215a` 2,075 / 0 / 10,
`3c92f9b` 2,083 / 0 / 10, the `2a16bfe` docs pass 2,186 / 0 / 10 (historical),
and the last pre-P3W count `1dc43e5`/`3bda5b4` 2,092 / 0 / 10. Current merged
tree `c5be33f` at the final combined gate: **2,186 / 0 / 10**; template package
154 tests and strict corpus 196 = 193 + 3 P4.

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

**Status:** the `r5j` set verified **4/4 PASS at `20370af`** (four targets
packaged, checksummed and verified after the generic other-model pipeline), but
it is now **stale**: it predates `8096261`/`c8fb860`/`caa4437`/`e7b1a06`/
`5707442` plus `187dbef`/`3c92f9b`. The `r5k` rebuild is **2/4**: both macOS
targets were rebuilt from `3c92f9b` and verified in `/tmp/fb-release-r5k` with
clean-dir smoke, while the two Linux targets are **not built** (Docker daemon
unavailable). GitHub release upload remains manual

**Owner:** release

- [x] Added `tools/release/package.mjs`, which resolves the version from
      `cargo metadata`, builds `ferrobase-cli` for a target (natively or in a
      Docker image), stages the six payload files, writes the `.tar.gz` plus
      `.sha256`, and verifies gzip magic, checksum, exact tar members, no
      absolute/`..` paths or symlinks, file bytes, `0755` mode and
      `ferrobase --version`.
- [x] All four targets build and pass `--version` from the extracted archive
      (stale `r5j` set, built at `20370af`):

| Target | Bytes | SHA-256 |
|---|---:|---|
| `x86_64-unknown-linux-gnu` | 11,248,453 | `36884e88473c9a53a33b9d37ef673d04b3a2aa0b7e807c10b8f97e8498deda3a` |
| `aarch64-unknown-linux-gnu` | 10,762,055 | `c647885850f2308d9432b415bff4259dca2009d1d9c6cc51dbe6f2e5ca7c48ba` |
| `aarch64-apple-darwin` | 10,036,543 | `19e50af5fa820142e80367080aa03ae471974bf05eac5ccd4b2f691ca8ededab` |
| `x86_64-apple-darwin` | 10,717,638 | `891a9c0b3e66543211ce24d7a8507bd8e1ddc472ea0517ae0a18718be72e44a1` |

- [x] Each archive contains `ferrobase`, `README.md`, `LICENSE`,
      `THIRD_PARTY_NOTICES.md`, `production.md` and `docs/RUST_DEPENDENCIES.md`.
- [x] Historical four-target clean-dir smoke passed (see
      [release-archives.md](release-archives.md)). For the stale `r5j` set,
      clean-dir smoke is **2/4**: `aarch64-apple-darwin` natively and
      `x86_64-unknown-linux-gnu` in a `linux/amd64` container were extracted
      into an empty data/migrations directory and served, with `/api/health` and
      `/_/` both returning `200`; the other two targets pass extracted
      `--version`.
- [x] Built the four-target set at `20370af` (`r5j`).
- [ ] Rebuild the four targets as `r5k` at the current tree. **Current 2/4:**

| Target | Bytes | SHA-256 | Status |
|---|---:|---|---|
| `aarch64-apple-darwin` | 10,057,468 | `53eeb8f16beb6e57aabf293153b0e59fa78c081392609350edadd7030e9d865f` | rebuilt from `3c92f9b`; `--version` PASS, clean-dir smoke `/api/health` + `/_/` `200` |
| `x86_64-apple-darwin` | 10,737,476 | `2b7430e1920e17d5a28b11ae72037693fdfc784ec4ec9fa4b6b321d8e70fd3c5` | rebuilt from `3c92f9b`; `--version` PASS, clean-dir smoke `/api/health` + `/_/` `200` |
| `x86_64-unknown-linux-gnu` | — | — | **NOT BUILT** — Docker daemon unavailable |
| `aarch64-unknown-linux-gnu` | — | — | **NOT BUILT** — Docker daemon unavailable |

The two macOS rows are the final `3c92f9b` rebuild; the `r5j` hashes above remain historical. Record the two Linux checksums
here and in [release-archives.md](release-archives.md) once their build
host has a working Docker daemon.

- [ ] Attach the complete four-target `r5k` archives to a GitHub release
      (manual; requires a `v0.1.0` tag). The partial `r5k` (2/4) is not
      publishable, and the `r5j` set in `/tmp/fb-release-r5j` was built at
      `20370af` and must not be published as current. Archives live outside the
      repository and are **not** committed.

**Done when:** all four current-tree archives exist, checksums match, and each
passes the smoke test — `r5k` has the two macOS targets; the Linux targets and
publishing remain.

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

**Status:** security review and restore drill pass; the 300 s trend-gate run
**PASSED** (`/tmp/fb-soak-p04e`) and the 20-backup / 4-reader probes are
bounded, but that is pre-flight evidence only — **the 72-hour soak has NOT been
run**, so P0.4 is incomplete; **hard blocker for GA** ([soak.md](audit/soak.md))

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
  The HTTP read path hydrates through `Record` (`3c92f9b`: `row_to_record`
  → `Record::from_data`, `to_api_map` at the HTTP boundary), and W23-T1..T6
  (`177bd26`, `f702d9c`, `01e0955`, `c353a41`, `03b2124`, `2a16bfe`/`2a16bfe`)
  made the create/update hook/validation payloads and the auth password/
  tokenKey merge Record-aware, with hook payloads carrying the bcrypt hash like
  PB. Remaining: the **storage/validation/SQL boundary** still assembles/merges
  `Map<String, Value>`, and post-hydration read processing
  (expand/visibility/fields) still runs on maps — an **architectural boundary
  residual, not a behavioral parity gap**; no byte-level purity is claimed.
- **W22 / [RFC 0003](rfc/0003-record-service-and-proxy.md)** — **closed**:
  public `RecordService` over the shared pipeline plus record hooks fired from
  that pipeline for both HTTP and the service, the five request-level
  `OnRecord*Request` hooks on the HTTP path, the model hooks (records,
  collection writes, `_logs` request-activity rows and arbitrary tables
  through `App::write_other_model`; `_logs` is one consumer), and the
  mailer/file/realtime/
  auto-backup hooks. `ferrobase_api::plugin_api` re-exports
  `Record`/`RecordService`/`RecordAppExt` (`8096261`) and
  `RecordService::transaction` (`caa4437`, `BEGIN IMMEDIATE` + task-local
  scope) closes the transaction handle; a batch handle is not needed because
  one transaction is the unit. The frozen `ferrobase-plugin-api` crate cannot
  depend on core/api without a cycle, so `ferrobase_api` is the facade; no new
  plugin ABI version is claimed.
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
  `name`/`routes`/`on_serve`/`on_serve_priority`; `ServerBuilder::route_plugin`
  installs routes through `route_specs` and appends `on_serve` after bind,
  before freeze; `on_serve_with_priority` sorts by ascending priority with
  stable ties, matching PocketBase `-99`/`999`; test
  `route_plugin_installs_routes_and_runs_on_serve` and
  `on_serve_hooks_run_by_priority_then_registration_order`). Core
  `ferrobase_core::Plugin` stays registration-only by design; a plugin may
  implement both. Remaining: a caller-supplied TLS configuration (mTLS,
  custom certificate sources).
  Event-hook `Hook`/`AsyncHook` priority ordering is implemented.
- **[RFC 0004](rfc/0004-extension-surfaces.md)** — implemented: the fixed mail
  layout rendered through `ferrobase-template` with byte-identical fixtures,
  and `TemplateKind::Html` is now Go's **load-time escape engine**
  (PARSER-P3E/P3W, RFC 0005): `context.rs`/`transition.rs`/`escapers.rs`/
  `escape.rs` rewrite literal text (comment removal, `<` escaping, JS/CSS
  comment handling, JS-literal defanging) and attach Go's ordered escaper chain
  to every action (`attrTypeMap` dispatch, `attrEscaper`/no-space tables,
  `cssEscaper`/`cssValueFilter`, RCDATA, `srcset`, meta-content/name/comment
  filters, `urlFilter`→`urlNormalizer`→`urlEscaper` by URL part). The old
  runtime `HtmlState`/`JsState`/`CssState` tracker is **deleted**;
  `Value::Html` follows Go content types (**H2**; H1 rejected because it keeps
  G19 open); `Text` output stays byte-identical. Strict Go corpus **196 = 193
  pass + 3 P4 gaps**; template package **154 tests**. Remaining: **P4
  named-template specialization** (a reachable `{{template}}` returns
  `ErrOutputContext`), the **documented entity/HTML approximations**
  (`unescape_html` numeric + XML named set only; `srcset` comma split; no HTML5
  tree construction; `on*` node-rest entity decoding; regexp heuristic) and
  **Go error text/columns** (`EscapeCode` + line + template, not
  `file:line:col`). Also implemented: startup-applied compiled Rust
  migrations (per-migration `transaction_immediate`, JS still rejected),
  collection-delete reference pre-scan and truncate-via-cascade. The CLI-command registry is
  **N/A / not a PocketBase contract**.
- **Not landed anywhere:** the W23 **storage/validation/SQL map boundary**
  (still assembling/merging `Map<String, Value>`, including the auth
  password/tokenKey merge) and post-hydration read processing
  (expand/visibility/fields on maps) — an **architectural boundary residual,
  not a behavioral gap**, no byte-level purity claimed; the read-path hydration
  and create/update hook/auth-merge Record-awareness are closed (`3c92f9b` plus
  W23-T1..T6). Caller-supplied TLS configuration, P0.3, P0.4
  and the manual P0.2 `r5k` completeness/upload also remain (`r5j` at
  `20370af` is stale; the macOS `r5k` pair is rebuilt, Linux still blocked).
  The generic other-model write pipeline landed at `20370af`:
  `App::write_other_model(table, value, action, write)` wraps a caller-owned
  SQL write with the model-hook phase order, and
  `trigger_other_model_create`/`_update`/`_delete` remain for custom write
  boundaries (only create has success/error wrappers).

The historical 1,790 workspace tests / 537 differential output remains the gate
of record. **Current merged tree `c5be33f` (final combined gate):** `cargo test
--workspace` **2,186 / 0 / 10 ignored**; `cargo test -p ferrobase-template`
**154 passed**; strict Go context corpus **196 = 193 + 3 P4**; curated oracle
**537/537 on both runs** (run1 and run2 identical; 0 failed, 0 xfail, 0
skipped); clippy **exit 0, 0 warnings**; `cargo fmt --all -- --check` **exit 0,
no diff**; `npm run site:build` **40 HTML pages OK**. The TLS flake caveat in
the headline table applies (test-level only, not a gate failure). The earlier
figures are historical: the `2a16bfe` docs pass also reported **2,186 / 0 /
10**, the last pre-P3W count was **2,092 / 0 / 10** at `1dc43e5`/`3bda5b4`, the
previous docs baseline was **2,083 / 0 / 10** at `3c92f9b` and **2,075 / 0 / 10**
at `034215a`; the integration branch
reported 2,016 / 0 / 8, the request-hooks commit adds 9 tests, and the docs5
re-run passed **2,026 / 0 / 8**. The
staged-upload commit `10f64bc` passed **2,047 / 0 / 9 ignored**; the TLS/HTTPS
`OnServe` commit `be6fcc9` passed **2,048 / 0 / 9 ignored**; the HTML
text-context autoescaping commit `7ed76f4` passed **2,051 / 0 / 9 ignored**;
the model-hooks-for-`_logs` commit `98b14c4` passed **2,052 / 0 / 9 ignored**;
the declarative host `RouteSpec` commit `75e102e` passed **2,053 / 0 / 9
ignored**; the HTML attribute/script context commit `b014b00` passed **2,055 /
0 / 9 ignored**; the API-level `RoutePlugin` commit `61430e4` passed **2,056 / 0
/ 9 ignored**; the CSS-context/URL-scheme commit `45b7aad` passed **2,057 /
0 / 9 ignored**; and the generic other-model write pipeline commit `20370af`
passed **2,059 / 0 / 9 ignored**. The curated oracle's first run at `20370af`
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
4. **P0.2** finish the `r5k` rebuild — the two macOS archives are rebuilt from
   `3c92f9b` and verified (2/4), the two Linux targets are blocked by the
   unavailable Docker daemon — then attach all four once a `v0.1.0` tag exists
   (manual; the `r5j` set at `20370af` is stale).
5. P1 items need no action: P1.1/P1.3/P1.4/P1.6/P1.7/P1.8 are accepted residuals
   and P1.2/P1.5 are fixed. **P2 is in scope** (it overrides the earlier
   exclusion); finish the remaining W23 storage/validation/SQL map boundary and
   post-hydration map processing (architectural residual), RFC 0002 TLS
   configuration and RFC 0004 P4 named-template specialization (plus the
   documented entity/HTML + error-text limits) rather than treating them as
   boundaries. W22 is closed, the W23 read path and create/update
   Record-awareness are landed, and PARSER-P0/P1/P2/P3E/P3W are done.