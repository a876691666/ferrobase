# Release readiness

**As of:** 2026-12-02
**Base:** `feat/docs16` (from `master` `3bdcfaa`)
**Target:** PocketBase v0.42.3 (`022d53e`)

## Verdict

| Milestone | Verdict | Why |
|---|---|---|
| **Release candidate (RC)** | **YES** | All code gates pass on the current tree (2,059 tests, oracle rerun 537/537, clippy/fmt); the four release archives in `/tmp/fb-release-r5i` are 4/4 PASS at `0df86e2`, but they predate `3bdcfaa`, so a rebuild is pending. The license bundle is complete, and the security/restore evidence has no open high/critical finding. |
| **General availability (GA)** | **NO** | Two hard blockers remain: **P0.3** (no real vendor certification for ACME/OAuth2/SMTP/S3) and **P0.4** (the 72-hour soak has not run). The clean-CI Docker build (**P0.1**) is only verified locally with cached `rust:1.97-bookworm`/`debian:bookworm-slim` and no BuildKit frontend fetch (the official `docker.io/docker/dockerfile:1.7` fetch still returns EOF), and the GitHub release artifact upload remains manual. |

The RC can be built, installed and exercised. It must not be advertised as
production-ready until P0.3 and P0.4 close. Do not describe the archives as
“published”: they live in `/tmp/fb-release-r5i` and the upload step was not
run.

The gate rows below are the **recorded RC baseline** (1,790 workspace tests,
537/537 differential). After the record/mailer/file/realtime/auto-backup hook
merges, the `integration/pb-core-alignment` branch reported **2,016 workspace
tests passed / 0 failed / 8 ignored**; the request-hooks commit adds **9**
tests and the oracle was reported **537/537 exact** at that commit. That report
is evidence about the
branch, not a re-certification of the release artifacts, which were built from
the earlier tree. A `cargo test --workspace` re-run in the docs5 worktree passed
**2,026 / 0 failed / 8 ignored**; after the request hooks, model hooks, typed
`RecordProxy` derive and collection model hooks, a fresh `master` run passed
**2,045 / 0 failed / 9 ignored**, at the staged-upload commit `6e6c39c` the
workspace passed **2,047 / 0 failed / 9 ignored**, the TLS/HTTPS `OnServe`
commit `ace4964` passed **2,048 / 0 failed / 9 ignored**, the HTML
text-context autoescaping commit `a121979` passed **2,051 / 0 failed / 9
ignored**, the model-hooks-for-`_logs` commit `122f1f8` passed **2,052 / 0
failed / 9 ignored**; the declarative host `RouteSpec` commit `dd2b313` passed
**2,053 / 0 failed / 9 ignored**, the HTML attribute/script context commit
`efa77ed` passed **2,055 / 0 failed / 9 ignored**, the API-level `RoutePlugin`
commit `2221f4d` passed **2,056 / 0 failed / 9 ignored**, the
CSS-context/URL-scheme commit `0df86e2` passed **2,057 / 0 failed / 9 ignored**,
and the generic other-model write pipeline commit `3bdcfaa` passes **2,059 / 0
failed / 9 ignored** (the two `other_model_pipeline.rs` tests). The oracle at
`3bdcfaa` reported **536/537** on its first run — the only diff was
`import.unknown_field_type` with a body length of 341 vs 338, the known
nondeterministic map-error text — and an immediate rerun reported **537/537
exact**.
Those are current-tree evidence, not a re-certification of the older release
archives.

## Pass / fail checklist

| # | Gate | Evidence | Result |
|---:|---|---|---|
| 1 | Workspace tests | `cargo test --workspace` | **PASS** — **2,059 passed / 0 failed / 9 ignored** at `3bdcfaa` (adds the two `other_model_pipeline.rs` tests; targeted re-run in this docs worktree: 2 passed); historical RC baseline was 1,790 passed / 0 failed (3 ignored slow runs: two zip64 archives + one store microbenchmark) |
| 2 | Differential oracle | `SKIP_BUILD=1 npm run compat:oracle` | **PASS** — first run at `3bdcfaa`: 536/537, only `import.unknown_field_type` body length 341 vs 338 (known nondeterministic map-error text); immediate rerun **537/537 exact**, 0 failed, 0 tracked xfail |
| 3 | Clippy | `cargo clippy --workspace --all-targets -- -D warnings` | **PASS** — clean at `3bdcfaa` |
| 4 | Formatting | `cargo fmt --all -- --check` | **PASS** — clean at `3bdcfaa` |
| 5 | Static site/link check | `npm run site:build` | **PASS** — 37 content pages / 40 HTML pages, links/anchors OK (re-run for this docs pass) |
| 6 | Release archives (P0.2) | `node tools/release/package.mjs --verify-only --dist /tmp/fb-release-r5i` | **PASS at `0df86e2`; rebuild pending** — 4/4 targets verified after CSS-context/URL-scheme escaping: checksum, exact members, payload, extracted `--version` (`x86_64-unknown-linux-gnu` `93b4d902…`, `aarch64-unknown-linux-gnu` `2b479789…`, `aarch64-apple-darwin` `2509d209…`, `x86_64-apple-darwin` `1b885ed8…`). The `r5i` set predates `3bdcfaa`; no newer build exists. |
| 7 | Archive clean-dir smoke | Extracted archive + `serve` | **PASS (current, 2/4)** — the `r5i` `aarch64-apple-darwin` archive ran natively and the `x86_64-unknown-linux-gnu` archive ran in `debian:bookworm-slim` (`linux/amd64`); both `/api/health` and `/_/` returned `200` from a clean data/migrations dir. The other two targets pass extracted `--version`; historical four-target smoke remains in [release-archives.md](release-archives.md) |
| 8 | Docker image, local | `docker build -t ferrobase:local .` + container smoke | **PASS (local)** — uid 1000, license files, health/dashboard, create/read/restart |
| 9 | Docker image, clean CI | Official `.github/workflows/release.yml` | **PARTIAL** — a local offline build using the cached base images and the Dockerfile without its BuildKit frontend directive passed (`--version`, `/api/health`, graceful stop); the official frontend fetch still fails with `docker.io ... EOF` |
| 10 | GitHub release artifacts | `gh release create …` / workflow artifact upload | **NOT DONE** — manual step, no tag/push from this pass |
| 11 | Security review (P0.4) | [audit/security-review.md](audit/security-review.md) | **PASS** — 0 open high/critical |
| 12 | Restore drill (P0.4) | [audit/backup-restore.md](audit/backup-restore.md) | **PASS** — 72/72 checks + API restore |
| 13 | Failure/DR drills (P0.4) | [audit/backup-restore.md](audit/backup-restore.md) | **PASS** — crash, lock, interrupted restore, S3/SMTP outage, cron backup (disk-full/power-loss documented, not physically simulated) |
| 14 | **72-hour soak (P0.4)** | [audit/soak.md](audit/soak.md) | **FAIL / NOT RUN** — only 95 s and 300 s smoke runs |
| 15 | **Real vendor certification (P0.3)** | [production.md](production.md) | **FAIL / NOT DONE** — mock/private-CA/MinIO only; no real ACME, Google/GitHub OAuth, SMTP relay or S3 vendor |
| 16 | Rust license bundle (P0.5) | [RUST_DEPENDENCIES.md](RUST_DEPENDENCIES.md) | **PASS** — 406 crates, 262 texts, policy PASS, shipped in archives/image |
| 17 | SDK package name (P0.6) | `tools/check-sdk-package.mjs` | **PASS** — examples use upstream `pocketbase`; CI-enforced |
| 18 | Official JS SDK | `pocketbase@0.29.0`, two rounds | **PASS** — 46/46, 0 diffs |
| 19 | Data-dir interop | Go ↔ Ferrobase both directions | **PASS** — 0 deterministic diffs |
| 20 | Admin UI browser suite | Playwright on the branded build | **PASS** — 23/23 |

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
   growth, WAL growth and disk headroom. The 95 s/300 s smoke runs prove the
   harness, not 72-hour stability.

## Non-GA items still worth closing

- **P0.1 — clean-CI Docker build.** Re-run the official workflow (or an
  equivalent clean checkout) and record the image digest and exact build
  command in [production.md](production.md).
- **P0.2 — publish.** The four archives in `/tmp/fb-release-r5i` are **4/4 PASS
  at `0df86e2`** (checksum, exact members, payload, extracted `--version`); the
  current-set clean-dir smoke is **2/4** (macOS arm native and Linux x64
  container, health/dashboard `200`). The set predates `3bdcfaa`, and no newer
  build exists, so **rebuild after `3bdcfaa` is pending**.
  Attach them and their `.sha256` files to a `v0.1.0` GitHub release once a tag
  exists. Until then they are build artifacts, not a release.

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
    trait (`name`/`routes`/`on_serve`, installed with
    `ServerBuilder::route_plugin`; routes go through the same validation,
    global middleware and manifest; core `Plugin` stays registration-only)
    landed at `2221f4d`. A caller-supplied TLS configuration (mTLS, custom
    certificate sources) remains, and OnServe callbacks run in registration
    order rather than PocketBase's priority tiers. Event-hook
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
    The plugin-ABI re-export and a transaction/batch handle remain.
  - RFC 0004 — the fixed mail layout rendered through `ferrobase-template`
    (byte-identical fixtures), `TemplateKind::Html` basic contextual escaping
    (text/attribute values HTML-escaped with the Go-compatible `& < > " '` set;
    `on*` and `<script>` bodies JS-escaped; `<style>` bodies and `style`
    attributes CSS-escaped by a minimal `escape_css` (ASCII alphanumerics,
    space/tab, `-`, `_`, `.`, `#`, `%` pass through; every other character
    becomes a CSS hex escape `\XX `); URL attributes use a scheme allowlist —
    relative (`""`, `/`, `./`, `../`, `#`, `?`) and
    `http`/`https`/`mailto`/`tel`/`ftp` are HTML-escaped, any other scheme
    becomes `#ZgotmplZ`; `Value::Html` verbatim and `html` escaped once),
    startup-applied compiled Rust migrations, collection-delete reference
    pre-scan and truncate-via-cascade are implemented. **Full** Go
    `html/template` contextual analysis (no CSS/JS parser; conservative URL
    normalization; no CSS URL context) remains; this is a deliberate
    limit. The CLI-command registry is **N/A / not a PocketBase
    contract**.

  These do not change the RC verdict for the shipped surface, and no new
  release certification is claimed.

## To reach GA

1. Complete **P0.3** with dated vendor evidence and at least one failure path per
   integration.
2. Complete **P0.4** 72-hour soak and attach its report.
3. Run the clean-CI Docker build (**P0.1**) and record the digest.
4. Rebuild the four archives at the final tree (**P0.2**, currently `r5i` at
   `0df86e2`, predating `3bdcfaa`) and publish them after tagging.
5. Re-run gates 1–5 on the final tree and update this page plus
   [todo.md](todo.md), [PARITY_STATUS.md](PARITY_STATUS.md),
   [compat-matrix.md](compat-matrix.md) and [audit/after.md](audit/after.md).
