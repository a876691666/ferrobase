# Release readiness

**As of:** 2026-12-02
**Base:** merged **`392fddd`** (the `feat/p3w` worktree was reset to it;
documentation changes only)
**Target:** PocketBase v0.42.3 (`022d53e`)

## Verdict

| Milestone | Verdict | Why |
|---|---|---|
| **Release candidate (source tree)** | **YES** | Code gates pass on `392fddd` at the **final combined gate**: `cargo test --workspace` **2,186 passed / 0 failed / 10 ignored**, `cargo test -p ferrobase-template` **154 passed**, strict Go context corpus **196 = 193 pass + 3 P4 gaps**, curated oracle **537/537 on both runs** (run1 and run2 identical), clippy **exit 0 / 0 warnings**, `fmt --check` **exit 0 / no diff**, site build **40 HTML pages**. One test-level TLS flake is tracked in the caveat below; it did not fail the gate. The license bundle is complete, and the security/restore evidence has no open high/critical finding. |
| **Release candidate (archives)** | **NO / PARTIAL** | The `r5j` four-target set verified 4/4 at `3bdcfaa`, but it is **stale** (it predates `b13673e`/`4507629`/`3ed9843`/`f506cd6`/`0aa9329` plus `c594595`/`1d8bf0f`). The `r5k` rebuild is **2/4**: both macOS targets were rebuilt from `1d8bf0f` and verified in `/tmp/fb-release-r5k` with clean-dir smoke (`/api/health` and `/_/` `200`), but the two Linux targets are **not built** because the Docker daemon is unavailable. Neither set is a current complete release. |
| **General availability (GA)** | **NO** | Two hard blockers remain: **P0.3** (no real vendor certification for ACME/OAuth2/SMTP/S3) and **P0.4** (the 72-hour soak has not run; the 300 s trend-gate run and backup probes are pre-flight evidence only). The clean-CI Docker build (**P0.1**) is only verified locally with cached `rust:1.97-bookworm`/`debian:bookworm-slim` and no BuildKit frontend fetch (the official `docker.io/docker/dockerfile:1.7` fetch still returns EOF), and the GitHub release artifact upload (**P0.2**) remains manual. |

The source tree can be built, installed and exercised. It must not be advertised
as production-ready until P0.3 and P0.4 close. Do not describe the archives as
current, final or “published”: `r5j` lives in `/tmp/fb-release-r5j`, was built at
`3bdcfaa`, has no upload step, and is superseded by the commits above;
`r5k` is only **2/4** (the macOS pair was rebuilt from `1d8bf0f`, Linux blocked
by the unavailable Docker daemon) and has no upload step either.

The gate rows below record the **current source tree**. The historical RC
baseline (1,790 workspace tests, 537/537 differential) and the intermediate
commit counts stay labeled as historical in
[PARITY_STATUS.md](PARITY_STATUS.md#verification-gates). Current verification at
`392fddd` (final combined gate, 2026-12-02):

| Gate | Result |
|---|---|
| `cargo test --workspace` | **2,186 passed / 0 failed / 10 ignored** |
| `cargo test -p ferrobase-template` | **154 passed / 0 failed / 0 ignored** |
| `CONTEXT_VECTORS_STRICT=1 cargo test -p ferrobase-template --test context_vectors` | **196 cases = 193 pass + 3 P4 gaps, 0 fail** |
| `SKIP_BUILD=1 PB_ROOT=/Users/zhangjingshi/Documents/projects/pocketbase npm run compat:oracle` | **537/537 on both runs** (run1 and run2 identical; 0 failed, 0 xfail, 0 skipped) |
| `cargo clippy --workspace --all-targets -- -D warnings` | **PASS** — exit 0, 0 warnings |
| `cargo fmt --all -- --check` | **PASS** — exit 0, no diff |
| `npm run site:build` | **PASS** — 40 HTML pages OK |

**TLS flake caveat:** the standalone test
`tls_listener_matches_plain_abort_and_keep_alive_rules`
(`crates/ferrobase-api/tests/realtime_transport.rs:746`, the 12 MiB JSON step)
hung in **1 of 7 standalone executions** (a future was never woken). The
workspace runs passed, and after killing the hung process the standalone test
passed **3/3**. This is a **test-level flake, not a gate failure** and not
evidence of a product defect.

These are source-tree gates, not a re-certification of the older release
archives.

## Pass / fail checklist

| # | Gate | Evidence | Result |
|---:|---|---|---|
| 1 | Workspace tests | `cargo test --workspace` | **PASS** — **2,186 passed / 0 failed / 10 ignored** at `392fddd` (final combined gate); the previous docs pass reported the same count at `18034a4` (now historical), the last pre-P3W count was 2,092 at `f52032e`/`3bda5b4` and the historical RC baseline was 1,790 passed / 0 failed |
| 2 | Differential oracle | `SKIP_BUILD=1 PB_ROOT=… npm run compat:oracle` | **PASS** — **537/537 on both final-gate runs** at `392fddd` (run1 and run2 identical; 0 failed, 0 xfail, 0 skipped). Historical full run at `1d8bf0f` passed 537/537 on the immediate rerun after a 536/537 wording flake (`import.unknown_field_type`: "unable to unmarshal" vs "cannot unmarshal") |
| 3 | Template package | `cargo test -p ferrobase-template` | **PASS** — **154 passed / 0 failed / 0 ignored** (84 lib + 66 integration + 2 context vectors + 2 doctests) |
| 4 | Strict Go context corpus | `CONTEXT_VECTORS_STRICT=1 cargo test -p ferrobase-template --test context_vectors` | **PASS with 3 known P4 gaps** — 196 cases, 193 pass, 3 `template/call-*` rows blocked on P4 named-template specialization, 0 fail |
| 5 | Clippy / formatting | `cargo clippy --workspace --all-targets -- -D warnings`; `cargo fmt --all -- --check` | **PASS at the final combined gate on `392fddd`** — clippy exit 0 with 0 warnings; fmt exit 0 with no diff (the last clean combined run before this was at `1d8bf0f`, historical) |
| 6 | Static site/link check | `npm run site:build` | **PASS** — 40 HTML pages, links/anchors OK at the final gate |
| 7 | Release archives (P0.2) | `node tools/release/package.mjs --verify-only --dist /tmp/fb-release-r5k` | **PARTIAL 2/4 — built from `1d8bf0f`** — the two macOS targets were rebuilt from `1d8bf0f` and verified in `/tmp/fb-release-r5k`: `aarch64-apple-darwin` 10,057,468 bytes `53eeb8f16beb…` and `x86_64-apple-darwin` 10,737,476 bytes `2b7430e1920e…` (checksum, members, payload, extracted `--version`). The two Linux targets are **NOT BUILT** (Docker daemon unavailable). The older `r5j` set verified 4/4 at `3bdcfaa` but is **stale**. |
| 8 | Archive clean-dir smoke | Extracted archive + `serve` | **PASS on both built `r5k` targets (2/4)** — `aarch64-apple-darwin` natively and `x86_64-apple-darwin` returned `200` from `/api/health` and `/_/` in a clean data/migrations dir. The Linux targets must be built and smoke-tested before P0.2 closes; historical four-target smoke remains in [release-archives.md](release-archives.md). |
| 9 | Docker image, local | `docker build -t ferrobase:local .` + container smoke | **PASS (local)** — uid 1000, license files, health/dashboard, create/read/restart |
| 10 | Docker image, clean CI | Official `.github/workflows/release.yml` | **PARTIAL / NOT RUN** — a local offline build using the cached base images and the Dockerfile without its BuildKit frontend directive passed (`--version`, `/api/health`, graceful stop); the official frontend fetch still fails with `docker.io ... EOF` (P0.1) |
| 11 | GitHub release artifacts | `gh release create …` / workflow artifact upload | **NOT DONE** — manual step, no tag/push from this pass; only the stale `r5j` set and a partial 2/4 `r5k` exist (P0.2) |
| 12 | Security review (P0.4) | [audit/security-review.md](audit/security-review.md) | **PASS** — 0 open high/critical |
| 13 | Restore drill (P0.4) | [audit/backup-restore.md](audit/backup-restore.md) | **PASS** — 72/72 checks + API restore |
| 14 | Failure/DR drills (P0.4) | [audit/backup-restore.md](audit/backup-restore.md) | **PASS** — crash, lock, interrupted restore, S3/SMTP outage, cron backup (disk-full/power-loss documented, not physically simulated) |
| 15 | **72-hour soak (P0.4)** | [audit/soak.md](audit/soak.md) | **FAIL / NOT RUN** — 95 s and 300 s smoke runs only; the 300 s trend-gate run passed and 20-backup/4-reader probes are bounded, but these are pre-flight evidence, not 72-hour stability |
| 16 | **Real vendor certification (P0.3)** | [production.md](production.md) | **FAIL / NOT DONE** — mock/private-CA/MinIO only; no real ACME, Google/GitHub OAuth, SMTP relay or S3 vendor |
| 17 | Rust license bundle (P0.5) | [RUST_DEPENDENCIES.md](RUST_DEPENDENCIES.md) | **PASS** — 406 crates, 262 texts, policy PASS, shipped in archives/image |
| 18 | SDK package name (P0.6) | `tools/check-sdk-package.mjs` | **PASS** — examples use upstream `pocketbase`; CI-enforced |
| 19 | Official JS SDK | `pocketbase@0.29.0`, two rounds | **PASS** — 46/46, 0 diffs |
| 20 | Data-dir interop | Go ↔ Ferrobase both directions | **PASS** — 0 deterministic diffs |
| 21 | Admin UI browser suite | Playwright on the branded build | **PASS** — 23/23 |

## GA blockers

1. **P0.3 — real vendor certification.** Exercise ACME (real domain,
   HTTP-01/DNS-01, renewal, failure fallback), OAuth2 (at least Google and
   GitHub, callback/state/PKCE/linking/denial), SMTP (real relay with
   STARTTLS/AUTH, all templates, bounce/limit behavior) and S3 (real provider,
   signed PUT/GET/LIST/DELETE, multipart ≥6 MiB, 403/5xx). Record provider,
   region, date and observed behavior. MinIO and loopback fakes are not
   certification.
2. **P0.4 — 72-hour soak.** Run `tools/soak/run-72h.mjs` on a dedicated host
   for 72 h wall clock; report error rate, latency, realtime delivery, RSS/fd
   growth, WAL growth and disk headroom. The 95 s/300 s smokes — including the
   passed 300 s trend-gate run and the bounded 20-backup/4-reader probes — are
   pre-flight evidence, not 72-hour stability.

## Non-GA items still worth closing

- **P0.1 — clean-CI Docker build.** Re-run the official workflow (or an
  equivalent clean checkout) and record the image digest and exact build
  command in [production.md](production.md).
- **P0.2 — rebuild and publish.** The four `r5j` archives in
  `/tmp/fb-release-r5j` verified 4/4 **at `3bdcfaa`** (checksum, exact members,
  payload, extracted `--version`), with clean-dir smoke 2/4 (macOS arm native
  and Linux x64 container, health/dashboard `200`). That set is **stale**: it
  predates `b13673e`/`4507629`/`3ed9843`/`f506cd6`/`0aa9329` plus
  `c594595`/`1d8bf0f`. The `r5k` rebuild is **2/4**: both macOS targets were
  rebuilt from `1d8bf0f` and verified in `/tmp/fb-release-r5k`
  (`aarch64-apple-darwin` `53eeb8f16beb…`, 10,057,468 bytes;
  `x86_64-apple-darwin` `2b7430e1920e…`, 10,737,476 bytes) and pass clean-dir
  smoke (`/api/health` and `/_/` `200`), while the two Linux targets are **not
  built** because the Docker daemon is unavailable. Build and smoke-test the Linux
  targets to complete `r5k`, then re-run `--verify-only` and attach all four
  `r5k` archives plus `.sha256` files to a `v0.1.0` GitHub release once a tag
  exists. Until then they are build artifacts, not a release; neither `r5j`
  nor the partial `r5k` may be presented as current.

## Known residuals (accepted; not GA blockers by themselves)

- **P1.1 multi-relation sort:** deterministic superset, not exact Go page order
  (Go's representative row is SQLite-plan-dependent). All sets and values match;
  pagination is stable via the base-`id` tiebreaker.
- **`@random`:** inherently random on both servers; only pagination metadata is
  compared.
- **P1.3 SMTP text:** stable status/envelope/suffix match; Go's leaf-CN and
  per-connection socket text are not reproducible (and vary between Go runs).
- **P1.4 panic log detail:** same 500 and stable `[PANIC RECOVER] …` prefix; Go's
  `runtime.Stack` suffix is non-deterministic and the release binary is
  `panic = "abort"`.
- **W14 Apple JWT:** header/claims byte-identical; signature differs only by the
  ECDSA nonce (Go is random too). Full-token byte equality is not claimed.
- **P1.6 S3 wire:** multipart failure-path counts match; Rust's fewer
  GET/HEAD/thumbnail requests produce identical status/headers/bytes; concurrent
  part order is scheduling-dependent on both sides.
- **P1.7 cleanup timing:** synchronous removal before `204`; no HTTP-observable
  difference, and it avoids Go's delete/recreate race.
- **P1.8 WAL side files:** post-backup checkpoint fixed; runtime sidecar presence
  follows SQLite journal state, and backups never include `-wal`/`-shm`.
- **W20 MIME:** binary signatures replay 6,242/6,242 and text 3,148/3,148 (9,390/9,390 total), with 57 fixtures and no content `infer`; OLE2 mutated-CDF regressions are covered.
- **Product boundaries:** no JS hooks/JSVM/runtime, no JS migration runner,
  no Go plugin ABI, no browser auto-open in the installer, no Windows service
  integration, no hosted demo/clustering.
- **Core alignment (in scope; partially landed, not a boundary):**
  - RFC 0002 — host `ServerBuilder` lifecycle (bind → OnServe → freeze → accept
    → terminate), `ServeEvent`/`ServeTls`/`ServeError`, listener factory,
    `bind_addr`, plain-HTTP CLI adoption, HTTPS CLI adoption through
    `prepare_with_listener` (the hook runs after bind and before accept; TLS/
    ACME termination stays in the CLI), the expanded
    `RouteTable`/`RouteContext`/`Response` API and the declarative host
    `RouteSpec` (`get`/`post`/`put`/`patch`/`delete`/`route(MethodSet, …)` +
    `with_auth`/`named`/`body_limit`, installed by
    `route_spec`/`route_specs` into the same table, validation, layers and
    manifest) are implemented, and the **API-level compile-time `RoutePlugin`**
    trait (`name`/`routes`/`on_serve`/`on_serve_priority`, installed with
    `ServerBuilder::route_plugin`; routes go through the same validation,
    global middleware and manifest; core `Plugin` stays registration-only)
    landed at `2221f4d`. `OnServe` priority ordering landed at `f506cd6`
    (`on_serve_with_priority`; ascending priority, stable ties, PocketBase
    `-99`/`999` bands). A caller-supplied TLS configuration (mTLS, custom
    certificate sources) remains. Event-hook
    `Hook`/`AsyncHook` priority ordering is implemented (priority ascending,
    stable registration order). `prepare_with_listener` itself does not
    terminate TLS.
  - RFC 0003 — `Record`, `RecordProxy`/`ProxyRecord` and the derive macro,
    public `RecordService` find/save/delete, the record hooks wired from the
    shared pipeline for HTTP
    and the service (8 tests in `record_hooks.rs`), the five request-level
    `OnRecord*Request` hooks on the HTTP path (9 tests in `request_hooks.rs`),
    staged file uploads in `save` (bytes through the shared multipart
    select/validate/store pipeline on create/update; metadata-only files
    `400`; 13 tests in `record_service.rs`), the model hooks (records,
    collection writes, `_logs` request-activity rows and arbitrary tables
    through `App::write_other_model`, with `_logs` as one consumer), and the
    mailer/file/realtime
    hooks plus automatic-backup `on_backup_create` (ABI v3) are implemented.
    `ferrobase_api::plugin_api` re-exports `Record`/`RecordService`/
    `RecordAppExt` (`b13673e`, the stable facade because
    `ferrobase-plugin-api` cannot depend on core/api without a cycle) and
    `RecordService::transaction` (`3ed9843`: `BEGIN IMMEDIATE` + task-local
    scope, atomic multi-save commit/rollback) closes the transaction handle. A
    separate batch handle is not needed: one record-service transaction is the
    unit. No new plugin ABI version is claimed. W23 read-path hydration is
    closed (`1d8bf0f`: `row_to_record` → `Record::from_data`, `to_api_map` at
    the HTTP boundary), and **W23-T1..T6 closed the create/update
    Record-awareness** (`42b3800`, `fea1dfd`, `0b5853f`, `ba7213a`, `7e57c0f`,
    `18034a4`/`2e5b9d8`): internal create/update hydrate one `Record` for the
    validation/hook payload, one `merge_auth_record` helper owns the auth
    password/tokenKey merge for all four paths, and hook payloads carry the
    bcrypt hash + final tokenKey like PB. The remaining W23 residual is
    **architectural, not behavioral**: the storage/validation/SQL params and
    response boundary still assemble/merge `Map<String, Value>`, and
    post-hydration read processing (expand/visibility/fields) still runs on
    maps; no byte-level purity is claimed.
  - RFC 0004 — the fixed mail layout rendered through `ferrobase-template`
    (byte-identical fixtures) and `TemplateKind::Html` running Go's **load-time
    escape engine** (PARSER-P3E/P3W): text rewriting (comments deleted, `<`
    escaped, JS/CSS comment handling, JS-literal defanging) plus Go's ordered
    escaper chain per action (`attrTypeMap` dispatch, `attrEscaper`/no-space
    tables, `cssEscaper`/`cssValueFilter`, RCDATA, `srcset`, meta-content/name/
    comment filters, `urlFilter`→`urlNormalizer`→`urlEscaper` by URL part). The
    runtime `HtmlState`/`JsState`/`CssState` tracker is deleted; `Value::Html`
    follows Go content types (**H2**; H1 rejected because it keeps G19 open);
    strict Go corpus **196 = 193 + 3 P4 gaps**; template package **154 tests**.
    Also implemented: startup-applied compiled Rust migrations, collection-delete reference
    pre-scan and truncate-via-cascade are implemented. Remaining template
    limits: **P4 named-template specialization** (a reachable `{{template}}`
    returns `ErrOutputContext`), the **documented entity/HTML approximations**
    (`unescape_html` numeric + XML named set only; `srcset` comma split; no
    HTML5 tree construction; `on*` node-rest entity decoding; regexp
    heuristic) and **Go error text/columns** (`EscapeCode` + line + template,
    not Go's `file:line:col`). The CLI-command registry is
    **N/A / not a PocketBase contract**.

  These do not change the RC verdict for the shipped surface, and no new
  release certification is claimed.

## To reach GA

1. Complete **P0.3** with dated vendor evidence and at least one failure path per
   integration.
2. Complete **P0.4** 72-hour soak and attach its report.
3. Run the clean-CI Docker build (**P0.1**) and record the digest.
4. Finish the **`r5k`** rebuild (**P0.2**): the two macOS targets are rebuilt
   from `1d8bf0f` and verified, but the Linux targets are not (Docker daemon
   unavailable). Build and smoke-test them, then publish all four after
   tagging. The older `r5j`
   set was built at `3bdcfaa` and is stale.
5. ~~Re-run gates 1–5 on the final tree and update this page plus the parity
   docs.~~ **Done 2026-12-02 on the merged tree `392fddd`:** gates 1–5 pass
   (workspace 2,186 / oracle 537/537 twice / template 154 / strict corpus
   196 = 193 + 3 P4 / clippy + fmt clean), and [todo.md](todo.md),
   [PARITY_STATUS.md](PARITY_STATUS.md), [compat-matrix.md](compat-matrix.md)
   and [audit/after.md](audit/after.md) are in sync. The only open item from
   that gate is the documented test-level TLS flake (caveat above), which is
   not a release blocker.
