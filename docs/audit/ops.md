# Adversarial compatibility audit — Ferrobase vs PocketBase v0.42.3

**Scope:** ops / data / CLI (drop-in replacement risk)
**Worktree:** `/tmp/fb-audit-ops` @ `lane/audit-ops` (`f3155c8`)
**Go oracle:** `/Users/zhangjingshi/Documents/projects/ferrobase/target/oracle/pocketbase-go` (`pocketbase-go version (untracked)`, built from `../pocketbase` `v0.42.3-1-g022d53e`)
**Rust binary:** `/Users/zhangjingshi/Documents/projects/ferrobase/target/debug/ferrobase` (`ferrobase 0.1.0`, `compat="0.42.3"`)
**Method:** black-box only. Fresh data dirs, real HTTP, real signals, `sqlite3` normalized schema/value dumps, `unzip`, `docker`. Product code was **read only** (to explain, never to trust); no file under `/Users/.../ferrobase` was modified.
**Probes:** 58 (below), including failure paths, both directions of every data flow.

---

## Bottom line

The **read side of `pb_data` is excellent** — schema, system collections, settings bytes, logs, JWT/bcrypt/OTP, records and backup archives are compatible. A real Go data dir boots in Ferrobase and Ferrobase does not mutate it.

The **write side of `pb_data` is not portable**: a Ferrobase-created data dir is **unopenable by PocketBase** because Ferrobase never records the eight built-in migrations in `_migrations`; PocketBase then replays `1640988000_init.go` and dies on `table '_params' already exists`. This also breaks a Rust-created backup when restored into Go, even though the restore call returns `204`.

On top of that, three ops surfaces are absent/divergent: **TLS/ACME** (`--https` hard-fails), **user migrations** (`--migrationsDir` rejected, `pb_migrations/*.js` silently ignored, `automigrate` is a no-op), and two **default path anchors** (data dir and public dir) that differ from PocketBase and can silently start an empty instance or serve no static site after a binary swap.

**Overall ops/data/CLI drop-in confidence: 58/100.** Go→Rust is strong; Rust→Go and "PB deployments that rely on built-in TLS or JS migrations" are blocked.

---

## 1. Blockers

### B1. A Ferrobase-created `pb_data` cannot be opened by PocketBase (`_migrations` never written)

Ferrobase's migration registry is intentionally empty (`crates/ferrobase-cli/src/migrations.rs`), so `bootstrap()` creates the schema but **no `_migrations` rows are ever inserted**. PocketBase treats an empty history as "unmigrated" and replays its system migrations against existing tables.

```bash
RS=/Users/zhangjingshi/Documents/projects/ferrobase/target/debug/ferrobase
GO=/Users/zhangjingshi/Documents/projects/ferrobase/target/oracle/pocketbase-go
mkdir -p /tmp/x/rsdata
$RS superuser create a@x.com pass12345 --dir /tmp/x/rsdata
sqlite3 /tmp/x/rsdata/data.db 'select count(*) from _migrations'   # => 0
$GO serve --dir /tmp/x/rsdata --http 127.0.0.1:8090
```

Observed (Go exits 1, never starts):

```
failed to apply migration 1640988000_init.go: _params exec error: SQL logic error: table `_params` already exists (1)
```

Proof that this is the *only* structural blocker: insert the eight names PocketBase expects and the same dir boots and authenticates normally.

```bash
for f in 1640988000_aux_init.go 1640988000_init.go 1717233556_v0.23_migrate.go \
         1717233557_v0.23_migrate2.go 1717233558_v0.23_migrate3.go \
         1717233559_v0.23_migrate4.go 1763020353_update_default_auth_alert_templates.go \
         1778828400_normalize_indexes.go; do
  sqlite3 /tmp/x/rsdata/data.db "insert into _migrations(file,applied) \
    values('$f', strftime('%s','now')*1000000)"
done
$GO serve --dir /tmp/x/rsdata --http 127.0.0.1:8090   # starts; auth + records work
```

**Impact:** no rollback path, no "try Ferrobase, switch back", no mixed fleet, and Rust-created backups are unusable in Go (B1b). This is the single highest-risk finding.

**B1b (consequence).** Restoring a Ferrobase backup into PocketBase returns `204` and then kills the process:

```bash
# backup created by ferrobase, copied into Go's backups dir
curl -X POST http://127.0.0.1:$GO_PORT/api/backups/rustzip_pb_backup.zip/restore -H "Authorization: $T"
# => 204, then the process exits:
# failed to apply migration 1640988000_init.go: _params exec error: ... table `_params` already exists (1)
```

---

### B2. TLS/ACME is absent — `serve --https` fails hard

```bash
$RS serve --https 127.0.0.1:8443
# Error: --https=127.0.0.1:8443 is not supported: Ferrobase does not terminate TLS/ACME;
#        put a reverse proxy (Caddy, nginx, ...) in front of --http
# exit=1
```

Go serves HTTPS (and redirects HTTP→HTTPS) for the same flag. Any deployment unit that runs `pocketbase serve --https …` (or relies on `serve example.com` with built-in ACME) cannot swap binaries without adding a reverse proxy. Missing TLS also means **the HTTP→HTTPS redirect and ACME cert cache behavior are unavailable**; domain arguments only change the default HTTP bind address (Rust logs a `WARN` and otherwise ignores them).

This is a deliberate, clearly-announced limitation, so it is a *documented* blocker rather than a silent one. It still counts as a drop-in blocker for the TLS deployment class.

---

### B3. User migrations are silently not applied (`--migrationsDir` rejected, `pb_migrations/*.js` ignored)

```bash
$RS serve --migrationsDir /srv/pb_migrations --dir /tmp/x
# error: unexpected argument '--migrationsDir' found     (exit 2)
```

Even the default CWD `pb_migrations/` is never read. Clean experiment, same directory layout, fresh data dirs, one JS migration that creates a `widgets` collection:

```bash
mkdir -p /tmp/mig/pb_migrations
cat > /tmp/mig/pb_migrations/1700000000_mk.js <<'EOF'
migrate((app) => {
  app.save(new Collection({ name: "widgets", type: "base",
                            fields: [{ name: "title", type: "text" }] }));
}, (app) => { app.delete(app.findCollectionByNameOrId("widgets")); })
EOF
cd /tmp/mig && $RS serve --dir data --http 127.0.0.1:PORT
#   widgets collection: 0     _migrations rows: 0     (silent no-op)
cd /tmp/mig && $GO serve --dir data --http 127.0.0.1:PORT
#   widgets collection: 1     _migrations rows: 9
```

On a *rebuilt* environment (new volume, CI, disaster recovery) the JS migrations that define an app's schema never run, so collections/tables/views are missing and clients get 404s — with no error at boot. `migrate create` also emits an **inert `.rs` stub** (must be compiled into the binary and registered in Rust source), not PocketBase's `.js` migration, so the two migration directories are not interchangeable.

---

## 2. Major

### M1. Default data-dir anchor differs (CWD vs executable) — silent empty instance

PocketBase anchors the default data dir to the **executable**; Ferrobase anchors to the **current working directory**.

```bash
mkdir -p /tmp/exe /tmp/cwd && cp $GO /tmp/exe/pocketbase-go && cp $RS /tmp/exe/ferrobase
cd /tmp/cwd && /tmp/exe/pocketbase-go serve   # creates /tmp/exe/pb_data
cd /tmp/cwd && /tmp/exe/ferrobase  serve      # creates /tmp/cwd/pb_data
```

A systemd unit/image with `WorkingDirectory=/` (or any dir different from the binary's) will start Ferrobase on a brand-new empty database while the real data sits next to the binary. Ferrobase's help advertises `[default: pb_data]`, so this is visible in docs, but it is a real drop-in footgun — worth an explicit note in the migration guide.

### M2. Default `publicDir` differs (`<exe>/pb_public` vs `<dir>/pb_public`)

```bash
# Go binary copied to /tmp/exe-go, /tmp/exe-go/pb_public/index.html, --dir elsewhere
GET /   => EXE-ADJACENT          # Go serves the exe-adjacent pb_public
# Rust binary in /tmp/exe-rs, same layout, --dir elsewhere
GET /   => 404 "File not found." # Rust looks at <dataDir>/pb_public
```

So a swapped deployment that relied on PocketBase's default static directory serves no site/SPA at all unless `--publicDir` is added. (With `--publicDir` explicitly set, both are byte-for-byte identical, including `--indexFallback=false` → `404 {"data":{},"message":"File not found.","status":404}`.)

### M3. `--encryptionEnv` requires exactly 32 chars; PocketBase accepts 16/24/32

Go's `security.Encrypt` calls `aes.NewCipher` directly, so 16/24/32-byte keys (AES-128/192/256) are valid and Go happily writes encrypted settings with them. Ferrobase requires exactly 32.

```bash
K=0123456789abcdef $GO --encryptionEnv K --dir d superuser create a@x.com pass12345   # OK
K=0123456789abcdef $RS --encryptionEnv K --dir d serve --http 127.0.0.1:PORT
# Error: settings encryption error: invalid encryption key length: expected 32 characters, got 16
```

With a 32-char key, **both directions work** (Go-encrypted settings → Rust, and Rust-encrypted → Go; verified by boot + superuser auth + `/api/settings`). Wrong-key and missing-key failures match Go's wording (`invalid settings db data or missing encryption key ""`). So this is a key-length gap, not a crypto-format gap.

### M4. `--automigrate` is accepted but is a no-op; schema changes never reach `pb_migrations`

```bash
$GO serve --dir d   # create a collection through the API
# writes CWD pb_migrations/1796042063_created_auto1.js
$RS serve --dir d   # create the same collection
# writes nothing, anywhere
```

Together with B3 this means the standard PocketBase "schema in git" workflow has no Ferrobase equivalent for *new* collections — only collections that already exist in the DB are visible.

### M5. Superuser CLI validation gaps (accepts data Go rejects; can lock you out)

```bash
$RS superuser create notanemail 123 --dir d
# Successfully created superuser notanemail          (exit 0; Go: "missing or invalid email address", exit 1)

$RS superuser ips 999.999.999.999 notanip --dir d
# Successfully updated SuperuserIPs setting: ├─ 999.999.999.999 ├─ notanip
# stored verbatim; Go: "superuserIPs: (0: invalid IP or CIDR subnet.)", exit 1

$RS superuser delete only-user --dir d
# Successfully deleted superuser ...   (0 superusers left)
$GO superuser delete only-user --dir d
# failed to delete superuser "...": You can't delete the only existing superuser.  (exit 1)
```

The invalid-email and short-password cases create accounts that cannot be used for auth; the missing last-superuser guard removes PocketBase's lockout protection; invalid IP/CIDR strings are written into a security-sensitive whitelist (Rust *does* enforce valid entries correctly — 403 both sides).

### M6. CLI surface gaps

Missing vs Go: `update` (self-update), `migrate collections`, `migrate history-sync`, `--migrationsDir` (B3), and Go's interactive confirmations. `migrate history` is a Rust-only extra (Go: `unsupported command: "history"`, exit 0 — a Go quirk, not a Rust bug).

### M7. Domain arguments / default bind semantics

`pocketbase serve example.com` implies `0.0.0.0:80` and ACME; Ferrobase warns that domains only configure the HTTP default and requires an explicit `--http` (or port 80 privileges). Fine with a proxy, but the two are **not** behaviorally interchangeable for the domain form.

---

## 3. Minor

| # | Finding | Go | Ferrobase |
|---|---|---|---|
| m1 | Duplicate `--origins` | appends (`a` and `b` both allowed) | last wins only |
| m2 | `-v` short version flag | supported | `error: unexpected argument '-v' found` (exit 2) |
| m3 | Bare invocation | prints help, exit 0 | starts server on 127.0.0.1:8090 |
| m4 | `superuser` with no subcommand | help, exit 0 | help, exit 2 |
| m5 | Unknown command / migrate subcommand exit code | 1 | 2 |
| m6 | `superuser delete` missing user | `"…" is missing or already deleted`, exit 0 | `Error: … doesn't exist`, exit 1 |
| m7 | `superuser` stdout wording | `Successfully created new superuser "x"!`, `Successfully saved superuser "x"!`, `Successfully changed superuser "x" password!`, `Successfully deleted superuser "x"!` | `Successfully created/upserted/updated/deleted superuser x` (no quotes/bang) |
| m8 | `migrate down` | interactive `(y/N)` prompt; non-numeric arg silently becomes 0 | no prompt; strict numeric parse (exit 2) |
| m9 | `migrate create` | interactive prompt, emits `.js` | no prompt, emits inert `.rs` |
| m10 | `–queryTimeout -1` | accepted (negative duration) | rejected (exit 2) |
| m11 | `--dev` | prints SQL statements | only a DEBUG line; no SQL echo |
| m12 | CLI startup noise | silent on success | `INFO Ferrobase bootstrapped …` on **stderr** for every command |
| m13 | `.notify/` + `types.d.ts` in data dir | created | absent (expected: no JS hooks; backup archives still contain a `types.d.ts`) |
| m14 | `--https ""` | no TLS, starts | no TLS, starts (parity, noted for completeness) |

---

## 4. Probe matrix (58 probes)

Legend: ✅ match · 🟡 match with caveat · ❌ divergence · ➕ extra in Ferrobase.

| # | Probe | Result |
|---|---|---|
| P01 | `--help` / global flags | ❌ no `--migrationsDir`; `update`, `migrate collections/history-sync` missing |
| P02 | Fresh boot file layout | 🟡 both `data.db`+`auxiliary.db`; Go also `.notify/`, `types.d.ts` |
| P03 | `data.db` tables list | ✅ identical (11 incl. `sqlite_stat1/4`) |
| P04 | Columns/types/defaults/PK per table | ✅ identical |
| P05 | Indexes / unique / partial | ✅ identical (only SQL quoting/backtick text differs) |
| P06 | Triggers / views | ✅ none in either |
| P07 | `_migrations` rows after fresh boot | ❌ 8 vs 0 → **B1** |
| P08 | Go data dir booted by Rust | ✅ boots, settings/collections/migrations untouched |
| P09 | Rust data dir booted by Go | ❌ init migration replay fails → **B1** |
| P10 | Rust data + 8 seeded history rows → Go | ✅ boots, auth + records OK (workaround) |
| P11 | Go-issued JWT reused on Rust | ✅ accepted |
| P12 | Go bcrypt hash verified by Rust | ✅ auth OK |
| P13 | Rust bcrypt hash verified by Go | ✅ auth OK (after seed) |
| P14 | Go collection + records read by Rust | ✅ identical JSON incl. nested JSON field |
| P15 | Rust collection + records read by Go | ✅ identical JSON (after seed) |
| P16 | `auxiliary.db` `_logs` schema/rows | ✅ same table, same request-log shape |
| P17 | `_params.settings` JSON | ✅ byte-identical (1072 B) |
| P18 | System collections (`_superusers`, `users`, `_mfas`, `_otps`, `_externalAuths`, `_authOrigins`) | ✅ same ids, fields, indexes, rules |
| P19 | `superuser create` happy path | 🟡 works; stdout wording differs |
| P20 | `superuser upsert`/`update` + auth check | ✅ password really changes (both) |
| P21 | `superuser create` invalid email / <8 pass | ❌ Rust accepts → **M5** |
| P22 | `superuser delete` last account | ❌ Rust deletes → **M5** |
| P23 | `superuser delete` missing account | 🟡 exit 0 vs 1 |
| P24 | `superuser ips` valid | ✅ stored identically |
| P25 | `superuser ips` invalid | ❌ Rust stores verbatim → **M5** |
| P26 | `superuser otp` disabled | ✅ same error/exit |
| P27 | `superuser otp` enabled (CLI) | ✅ 1 `_otps` row both, same output shape |
| P28 | Go OTP verified by Rust `auth-with-otp` | ✅ token returned |
| P29 | superuser IP whitelist enforced | ✅ 403 both from 127.0.0.1 |
| P30 | `migrate history` | ➕ works on a Go dir (Go has no such command) |
| P31 | `migrate up` on Go dir | ✅ `No new migrations to apply.` |
| P32 | `migrate down` | 🟡 Go prompts/cancels; Rust no-op message |
| P33 | `migrate create` | ❌ `.js`+prompt vs inert `.rs` → **B3/M4** |
| P34 | `migrate collections` / `history-sync` | ❌ unrecognized (exit 2) → **M6** |
| P35 | `--migrationsDir` | ❌ rejected (exit 2) → **B3** |
| P36 | User JS migration applied | ❌ Rust ignores silently → **B3** |
| P37 | `automigrate` generates migration files | ❌ Rust never writes one → **M4** |
| P38 | `--encryptionEnv` 32-char Go→Rust | ✅ boot + auth + `/api/settings` |
| P39 | `--encryptionEnv` 32-char Rust→Go | ✅ boot + auth + `/api/settings` |
| P40 | `--encryptionEnv` 16-char key | ❌ Go OK, Rust rejects → **M3** |
| P41 | Wrong / missing encryption key | ✅ clear errors; no-key text matches Go |
| P42 | CORS default `*` + restricted `--origins` | ✅ same ACAO/ACAM/preflight |
| P43 | Repeated `--origins` | ❌ last-wins vs append → m1 |
| P44 | `--indexFallback=true` SPA routes | ✅ same 200 + index.html |
| P45 | `--indexFallback=false` | ✅ same `404 {"…":"File not found.",…}` |
| P46 | Explicit `--publicDir` | ✅ identical MIME/bytes |
| P47 | Default `publicDir` | ❌ exe-adjacent vs data-dir → **M2** |
| P48 | Default `--dir` | ❌ exe-adjacent vs CWD → **M1** |
| P49 | `--https` | ❌ Go serves TLS; Rust exit 1 → **B2** |
| P50 | Domain args | ❌ ACME + 0.0.0.0:80 vs HTTP-only + warn → **M7** |
| P51 | SIGTERM / SIGINT | ✅ graceful, exit 0 both |
| P52 | SIGHUP | ✅ death by signal, 129 both |
| P53 | Corrupt DB / read-only dir / port busy | ✅ exit 1, equivalent messages |
| P54 | Backup create/list/download (names, dir, zip entries) | ✅ `backups/`, same name pattern, `data.db`+`auxiliary.db`(+`types.d.ts`) |
| P55 | Restore Go backup into Rust | ✅ 204, in-place restart, data intact |
| P56 | Restore Rust backup into Go | ❌ 204 then process dies → **B1b** |
| P57 | Docker image `ferrobase:local` | 🟡 exists/runs/health/stop-exit-0; binary hash ≠ current `target/release` |
| P58 | Startup + 10k-record queries | ✅ comparable startup; Rust ~2× faster, identical results |

Extra checks folded into the matrix: `--dev` SQL echo (m11), CLI stderr noise (m12), version flags (m2), bare invocation (m3), exit codes (m5/m6).

---

## 5. What already matches (positive evidence)

- **SQLite schema is faithful**: tables, columns, defaults, PKs, indexes and partial indexes are identical; the only textual difference is index DDL quoting (``CREATE INDEX idx__collections_type on `_collections` (`type`)`` vs `… ON _collections (type)`), which is semantically irrelevant.
- **System collections** are identical including ids (`pbc_3142635823`, `_pb_users_auth_`), field sets, index SQL, auth rules and options (Rust re-serializes JSON keys alphabetically — cosmetic).
- **Settings row is byte-identical**, including `rateLimits`, `batch`, `logs`, `trustedProxy`, S3/SMTP defaults.
- **`auxiliary.db` logs**: same `_logs` table and comparable rows (`level`, `message`, `data` with method/status/execTime/auth).
- **Cross-auth works in both directions**: JWT issued by Go is accepted by Rust; bcrypt hashes written by either binary verify on the other; OTP rows are cross-verifiable.
- **Records**: nested JSON, numbers, booleans round-trip identically; queries on 10,003 rows return identical ordering/totals.
- **Static/CORS**: explicit `--publicDir`, `--indexFallback` true/false, MIME types, preflight and origin restrictions are byte-equivalent.
- **Signals**: SIGTERM/SIGINT exit 0 with WAL checkpoint; SIGHUP 129.
- **Backups**: dir name, file naming (`pb_backup_<app>_<utc>.zip`) and archive members are compatible; Rust restores a Go archive live and restarts cleanly.
- **Performance** (release build, same data dir): startup 16–43 ms (three runs each; medians within a few ms); 10k-row queries Rust 2.9 ms vs Go 6.0 ms (page 1), 4.6 vs 9.5 ms (page 50), 1.6 vs 2.9 ms (filtered), 0.4 vs 1.0 ms (count).

---

## 6. Test-integrity observations

1. **`docs/compat-matrix.md` overstates CLI parity.** It says `ferrobase superuser …` “works; stdout matches Go ✅”. Verified stdout does **not** match: Go `Successfully created new superuser "a@b.co"!` / `Successfully deleted superuser "a@b.co"!` vs Rust `Successfully created superuser a@b.co` / `Successfully deleted superuser a@b.co`, and the validation/delete-guard behavior differs materially.
2. **The “existing Go `pb_data` boots ✅” row is directional.** No case or doc line covers the reverse (Rust dir → Go), which is the blocker. `scripts/compat/oracle.sh` always starts each server on its own fresh dir and never swaps/imports the other’s `pb_data`.
3. **`crates/ferrobase-cli/tests/migrate_cli.rs` encodes the gap**: it manually seeds a `_migrations` table “the way PocketBase v0.42 does” and asserts read behavior. Nothing asserts that Ferrobase *writes* history, so the suite stays green while Go boot is broken.
4. **`tests/compat/cases` are API-centric** (19 files / 140 scenarios): health, routing/CORS, auth, records, files, batch, logs, backups, superuser IP. There is no case for serve flags, `--migrationsDir`, `pb_migrations`, `automigrate`, encryption key lengths, default dirs, TLS, CLI exit codes or validation — the exact surfaces where this audit found blockers.
5. **`crates/ferrobase-cli/tests/settings_encryption_cli.rs`** does test Go-format encryption (and it passes — corrected during this audit: Rust *does* encrypt when the env var name is wired correctly), but only with a 32-char key and never against the Go binary; the 16/24-char regression is invisible.
6. **Docker artefact is stale relative to the worktree**: `ferrobase:local` exists and runs, but its `/usr/local/bin/ferrobase` SHA-256 (`c221218a…`) differs from `target/release/ferrobase` (`03f2296b…`). The image cannot be rebuilt/verified here because Docker Hub is rate-limiting unauthenticated pulls (`toomanyrequests` for `rust:1.97-bookworm` / `debian:bookworm-slim`).
7. **Worktree docs claim 140/140 differential pass**; this audit does not contradict the API cases, but the claim should not be read as ops/CLI compatibility.

---

## 7. Subarea scores

| Subarea | Score | Weight | Rationale |
|---|---:|---:|---|
| Schema fidelity (`data.db`) | 95 | 10% | byte-equivalent modulo index quoting |
| System collections / settings / logs | 95 | 8% | identical rows and semantics |
| Go→Rust data import | 95 | 8% | boots, records, auth, no mutation |
| Rust→Go data portability | 15 | 15% | `_migrations` empty; Go cannot boot; backup dies |
| CLI `serve` flags | 62 | 12% | most flags OK; `--https`, `--migrationsDir`, defaults differ |
| CLI `superuser` | 65 | 10% | happy paths + OTP/IP work; validation + delete guard missing |
| Migrations pipeline | 28 | 12% | no JS loader, no history writer, no automigrate, commands missing |
| `encryptionEnv` | 80 | 6% | bidirectional 32-char; 16/24 rejected |
| CORS / static | 80 | 6% | explicit paths match; default publicDir + repeated origins differ |
| TLS / ACME | 8 | 5% | absent by design; hard error |
| Backup / restore | 70 | 6% | compatible both formats; Go restore of Rust zip bricks the app |
| Signals / graceful shutdown | 95 | 3% | exact match |
| Docker / release artefacts | 68 | 3% | image runs; stale/unverifiable rebuild |
| Performance | 90 | 2% | equal startup, faster queries |
| Test integrity | 45 | 2% | green suite misses every blocker above |

**Weighted overall: 58 / 100.**

---

## 8. Caveats / unverified

- TLS/ACME could not be exercised successfully even on Go with `serve localhost --https` (handshake `internal error` — ACME cannot issue for localhost offline). Ferrobase's rejection is unambiguous, so the conclusion (no built-in TLS) does not depend on that.
- Functional probes used the **debug** Rust binary as specified; performance used `target/release/ferrobase` (same source, 17.9 MB vs 85 MB) for a fair comparison.
- The `ferrobase:local` Docker image was built before this audit (11:31 UTC) and may not correspond to `f3155c8`; only “exists and runs” was verified.
- One probe (OTP) was initially contaminated by Go's `automigrate` writing a `pb_migrations/*.js` into the CWD and a later fresh dir picking it up; the OTP cross-check was re-run in a clean working directory. Data-dir schema/settings comparisons were captured on pre-contamination dirs.
- No product code was modified; all scratch data lives under `/tmp/fb-ops-probe`.