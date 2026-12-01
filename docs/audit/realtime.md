# Realtime compatibility audit — Ferrobase vs PocketBase v0.42.3

**Worktree:** `/tmp/fb-audit-realtime`, branch `lane/audit-realtime` (read-only for product code; `ferrobase` itself untouched).
**Date:** 2026-11-30.
**Subject:** `GET/POST /api/realtime` SSE contract, subscription topics/options, record fan-out,
rule visibility, auth identity lifecycle, transaction visibility, framing/timing.

| Artifact | Value |
|---|---|
| Oracle (Go) | `pocketbase-go`, sha256 `d4ed028013de3d5890f481762488c3552c436ecfc2587e67b7adbcd60ff1da29` |
| Subject (Rust) | `ferrobase` debug build, sha256 `936367c275f8714498b6d85545510145522cf840e2a82268246b3cb3419ece81` |
| Go source of truth | `/Users/zhangjingshi/Documents/projects/pocketbase` @ `v0.42.3-1-g022d53e` |
| Data dirs | fresh, separate: `/tmp/fb-audit-rt/{go,rust}` (SQLite) |
| Ports | Go `127.0.0.1:58090`, Rust `127.0.0.1:58190` (18xxx were occupied by other sessions) |
| Probes | 76 differential scenarios, raw wire captures in `docs/audit/realtime/raw/` |

## 0. Method (and what is deliberately *not* evidence)

No repository test, golden, fixture or doc claim was used as evidence. A raw-socket client
(`docs/audit/realtime/probe.py`) opens TCP connections, writes the request bytes itself, decodes
HTTP/1.1 chunked framing by hand, parses SSE frames (`id:`/`event:`/`data:`) and records arrival
timestamps. `POST` probes are raw-socket too, so status, header order/case and byte bodies are
captured verbatim. The same fixture (collections `posts`, `private`, `macro`, `open`, `qmacro`,
`plangated`, `members`, seeded `users` records) is built on both servers through the admin API
(`setup.py`), then every scenario is executed against both and stored as
`raw/<scenario>.json` with the Go and Rust observations side by side.

Byte-level equality was checked independently of JSON parsing: `raw/wire-go.bin` and
`raw/wire-rust.bin` are full chunked SSE captures (headers + 51 chunks). After normalising only
volatile ids (`clientId`, record ids), the de-chunked streams are **byte-identical, 7 203 bytes**,
and the chunk-size sequence is identical (`123` then 50 × `188`). That is the strongest possible
framing result: no SSE field spacing, ordering, trailing-newline, chunking or flush difference.

All probes were run with `--dev` off, one server per data dir, no hooks/plugins, no TLS and no proxy.

## 1. Verdict

**Overall: 78 / 100.** The SSE wire protocol, topic grammar, rule evaluation and payload fidelity are
essentially Go-exact. One **blocker** and three **major** divergences are concentrated in *auth
revocation* and *transaction visibility*; both are security/consistency classes, not cosmetic.

| # | Severity | Finding |
|---|---|---|
| B1 | **Blocker** | JWT revocation is not implemented: password/email change does not rotate `tokenKey`, so a revoked token is still accepted by REST, by `GET /api/realtime` and by `POST /api/realtime`, and the old realtime identity keeps receiving gated events. |
| M1 | Major | Realtime client auth is never unset when the authenticated record is updated (token-key/secret change) or deleted: Ferrobase has broker helpers but no call sites, so the live connection keeps `@request.auth` privileges. |
| M2 | Major | `PATCH /api/collections/<auth>` with `authToken.secret` returns `200` but does not persist the new secret (Go rotates and thereby revokes every client of that collection). Silent no-op + lie in the response. |
| M3 | Major | A rolled-back `POST /api/batch` still broadcasts the aborted `create`/`update`/`delete` events. Go defers `OnModelAfter*Success` to tx completion and drops them. |
| m1 | Minor | Realtime subscribe validation errors use different `code`/`message`/`params` (`validation_length_out_of_range` vs `validation_length_too_long` + `params`). |
| m2 | Minor | With `?options={"query":{"expand":…}}` and nothing expandable, Go emits `"expand":{}`; Ferrobase omits the `expand` key. |
| m3 | Minor | Response header casing (`content-type` vs `Content-Type`) and ordering differ; HTTP-legal, but differs from Go on the wire. |
| m4 | Info | Per-event fan-out latency: Go median 0.4–0.6 ms, Ferrobase 1.5–2.7 ms; p95 ≈ 13 ms for both. No heartbeat/`retry:` in either. Multi-topic message order is non-deterministic in Go (map iteration) and therefore not a contract. |

## 2. PB_CONNECT, framing and transport

Exact captured frame (Rust; Go identical modulo the id):

```
id:PjQs5ViYm3g8BlTuExVBcldGscEScFozxUMfIh0I
event:PB_CONNECT
data:{"clientId":"PjQs5ViYm3g8BlTuExVBcldGscEScFozxUMfIh0I"}

```

* status `200`, `Content-Type: text/event-stream`, `Cache-Control: no-store`,
  `X-Accel-Buffering: no`, `Vary: Origin`, `Transfer-Encoding: chunked`; both add the four
  PocketBase security headers (`X-XSS-Protection`, `X-Content-Type-Options`, `X-Frame-Options`,
  `Cross-Origin-Opener-Policy`).
* `clientId`: 40 alphanumeric characters, a fresh one per connection, re-used as the SSE `id:` on
  every message and **never rotated** during the connection (matches Go).
* No `retry:` directive and no `:` comment keep-alive in either implementation; a 6 s idle capture
  produced zero additional bytes on both sides (`S36`: 444 bytes head+frame on both).
* `Accept: application/json` does not change behaviour; extra query params are ignored;
  `Last-Event-ID` is ignored (no replay) on both; `Authorization: Bearer <jwt>` is accepted, as is
  the bare token.
* Missing/blank `clientId` → `400` with `{"clientId":{"code":"validation_required",…}}` (identical
  bytes); unknown `clientId` → `404 {"message":"Missing or invalid client id."}`; blank/absent body
  behaves like an empty object; `GET /api/realtime/xyz` → `404 File not found.`; invalid token on
  connect → `401`. All byte-identical.
* Header casing/order is the only transport-level difference (`m3`): Go emits canonical
  `Content-Type`/`Cache-Control` and a fixed order; Ferrobase emits lower-case names in a different
  order. No client or proxy should care, but a byte-diff of headers will show it.

## 3. Probe matrix

Every row ran against both live servers with its own copy of the same fixture.
`MATCH` = semantically identical (status, headers that matter, decoded event sequence and payloads).
Raw captures for every row: `docs/audit/realtime/raw/<ID>.json`.

### 3.1 Transport, connection lifecycle, subscribe plumbing

| ID | Probe | Go | Ferrobase | Verdict |
|---|---|---|---|---|
| S01 | `GET /api/realtime` framing/clientId | 200 SSE, 40-char id, `id:/event:/data:` frame | identical | MATCH |
| S02 | connect with `Accept: application/json` | 200, PB_CONNECT | identical | MATCH |
| S03 | connect with extra query params | 200, PB_CONNECT | identical | MATCH |
| S04 | `POST /api/realtime` empty body | 400 `clientId` required | byte-identical body; header case differs | MATCH (m3) |
| S05 | `GET /api/realtime/xyz` | 404 `File not found.` | identical | MATCH |
| S06 | subscribe, malformed JSON | 400 generic envelope | identical | MATCH |
| S07 | subscribe, `application/x-www-form-urlencoded` | 204 | identical | MATCH |
| S08 | subscribe `open` then create | 204, `event:open` + `{"record":…,"action":"create"}` | identical payload/frame | MATCH |
| S09 | re-subscribe replaces old set | 204; old topic silent, new topic live | identical | MATCH |
| S10 | unsubscribe via `[]` | 204; no further events | identical | MATCH |
| S11 | clientId missing/blank/unknown/256-chars | 400/400/404/400 | same statuses; 256-char body text differs (`m1`) | MATCH (m1) |
| S12 | 1001 topics / 2501-char topic / exactly 1000 | 400 / 400 / 204 | same statuses; error code+message+`params` differ (`m1`) | MATCH (m1) |
| S13 | 1 MiB and 12 MiB body | 400 (topic too long) | 400 same semantics | MATCH (see note) |
| S14 | unknown/`open/`/`open/a/b`/empty topics | 204, no events | identical | MATCH |
| S15 | topic = collection **id** | event name is the id | identical | MATCH |
| S16 | deprecated bare collection topic | gated by `listRule` (published only) | identical | MATCH |
| S32 | malformed/edge `options` (`{bad`, `{}`, `null`, non-object, numeric filter, unknown param) | 204; numeric filter drops events; malformed silently empty | identical in all six | MATCH |
| S33 | URL-encoded options + `&` inside filter | 204, event name = encoded topic, filtered correctly | identical | MATCH |
| S34 | resubscribe with a closed connection's id | 404; new connect = new id | identical | MATCH |
| S35 | `@oauth2` topic | 204 | identical | MATCH |
| S37 | invalid `Authorization` on connect + subscribe | 401 both, no events | identical | MATCH |
| S39 | duplicate topics `["open","open"]` | one event | identical | MATCH |
| S41 | custom topics (`my/custom/topic`, `single`, `with space`) | 204, no events | identical | MATCH |
| S55 | unknown JSON fields in subscribe body | 204, subscribed | identical | MATCH |
| S60 | `subscriptions` as string/number/null/object/array-of-num; `clientId` number | 400/400/204/400/400/400 | identical | MATCH |
| S68 | 999 junk + `open` in one subscribe | 204, `open` delivered | identical | MATCH |
| S71 | `Last-Event-ID` on connect | ignored, fresh PB_CONNECT | identical | MATCH |
| S72 | `Authorization: Bearer <jwt>` | 200 REST, 200 SSE, 204 subscribe | identical | MATCH |

### 3.2 Rules, visibility, payload fidelity

| ID | Probe | Go | Ferrobase | Verdict |
|---|---|---|---|---|
| S17 | `listRule=status='published'`: create draft/published, draft→published, published→draft | only visible states broadcast; event carries post-update state | identical | MATCH |
| S18 | record topic `posts/<id>` gated by `viewRule`; draft record silent | only published record ids deliver | identical | MATCH |
| S19 | hidden field: guest vs superuser | guest without `secret`, superuser with `secret` | identical | MATCH |
| S20 | `emailVisibility=false` owner/guest/admin | guest no `email`; owner + superuser have it | identical | MATCH |
| S21 | no-op (identical) update | still broadcasts `update` | identical | MATCH |
| S22 | create→update→delete order and delete payload (pre-delete state) | ordered, payload pre-delete | identical | MATCH |
| S23 | delete after record became invisible to `listRule` | delete event suppressed | identical | MATCH |
| S25 | 3 concurrent clients, create+3 updates+delete | all 3 clients same order, no loss | identical | MATCH |
| S26 | guest→auth upgrade allowed; auth→other-user and auth→guest | 204 / 403 `The current and the previous request authorization don't match.` | identical | MATCH |
| S27 | `?options={"query":{"filter":"title='keep'"}}` | only matching record; event name is the raw topic string | identical frame bytes | MATCH |
| S28 | `fields=id,title` | record limited to those keys | identical | MATCH |
| S29 | `expand=author` | expanded relation incl. hidden-field filtering | identical | MATCH |
| S30 | `headers` option feeding `@request.headers.x_tenant` rule | matching header → event; absent → none | identical | MATCH |
| S31 | `@request.*` in client `filter` for non-superuser vs superuser | non-superuser silently dropped; superuser allowed | identical | MATCH |
| S42 | superuser record topic + wildcard on a draft record | full record incl. hidden fields | identical | MATCH |
| S43 | `posts/*` wildcard | published only | identical | MATCH |
| S44 | three matching topics for one record | 3 messages (one per topic); **order varies run-to-run in Go (map iteration)** | 3 messages, same set, different order | MATCH (m4) |
| S45 | `listRule` changed while subscribed | new rule applies to subsequent events | identical | MATCH |
| S47 | `@request.query.k='v'` collection rule + `options.query.k` | event only when query supplied | identical | MATCH |
| S48 | invalid filter syntax in options | 204, no events (silently dropped) | identical | MATCH |
| S49 | `fields=nope` | record becomes `{}` | identical | MATCH |
| S50 | `expand=nope` | event sent, no `expand` | identical | MATCH |
| S57 | `@collection.*` in client filter | non-superuser dropped, superuser allowed | identical | MATCH |
| S58 | record topic + filter option | filter applied to post-update record | identical | MATCH |
| S59 | delete event hidden fields, guest vs superuser | guest without, superuser with `secret` | identical | MATCH |
| S61 | numeric header value / array query value | cast to string (`123`, `v`) as Go | identical | MATCH |
| S62 | `fields=id,title,expand.author.name` + expand | `{"id","title","expand":{"author":{"name"}}}` | identical | MATCH |
| S66 | record topic using **collection id** | delivered, name = raw topic | identical | MATCH |
| S67 | upper-case record id in topic | no match (case-sensitive) | identical | MATCH |
| S69 | auth-field rule `@request.auth.plan='pro'` | only the pro user gets events | identical | MATCH |
| S70 | filter with relation join `author.name='u1'` | both implementations behave the same (join filter admitted records on both) | identical | MATCH |
| S73 | header key case/`-`/`_` variants | all normalise to `x_tenant` | identical | MATCH |
| S74 | `expand` requested but denied by target `viewRule`, and empty relation | Go always includes `"expand":{}`; expansion itself is rule-checked (no leak) | Ferrobase omits `expand` entirely (`m2`); also rule-checked | DIFF (m2) |

### 3.3 Auth identity, transactions, ordering, timing

| ID | Probe | Go | Ferrobase | Verdict |
|---|---|---|---|---|
| S46 | subscriber authenticated as u1, then password changed by admin | old client loses auth (`@request.auth` events stop) | old client keeps receiving (`B1`) | **DIFF** |
| S56 | delete the authenticated user while it is subscribed | auth unset; later events not delivered | keeps receiving (`M1`) | **DIFF** |
| S64 | password change / email change / secret rotation / record delete, measured on a dedicated auth collection | `tokenKey` rotates, old token 401 on REST+SSE+subscribe; live client stops on update/secret/delete | `tokenKey` never rotates, old token 200/204, live client keeps receiving on update/secret/delete | **DIFF** |
| S64b | `PATCH` collection `authToken.secret`, then check DB + old token + live client | secret persisted, old token 401, live client cleared | `200` but secret **not** persisted, old token 200, live client receives (`M2`) | **DIFF** |
| S64c | delete the authenticated record, then another record is created | only the `delete` event arrives | `delete` **and** the next `create` arrive (`M1`) | **DIFF** |
| S24 | `POST /api/batch` (2 creates, then a failing batch with 1 create) | failed tx emits nothing | failed tx emits the aborted create (`M3`) | **DIFF** |
| S24b | batch rollback of an update and of a delete | no `update`/`delete` events | `update s24b-updated` and `delete` events for rolled-back changes (`M3`) | **DIFF** |
| S38 | 50 sequential creates | 50 events, in order | identical | MATCH |
| S36 | idle 6 s | no bytes, no heartbeat | identical (444 B total each) | MATCH |
| S54/S63 | connect + 50-event latency | median 0.43–0.63 ms, p95 ≈ 12.9 ms | median 1.5–2.7 ms, p95 ≈ 13.9 ms | DIFF (m4, informational) |
| S53 | `Origin` on SSE | `Access-Control-Allow-Origin: *`, `Vary: Origin` | same values, different header order | MATCH (m3) |
| S52 | `Accept-Encoding: gzip` on SSE | no compression, events still flow | identical | MATCH |

## 4. Findings in detail

### B1 (blocker) — revoked tokens are still accepted; realtime identity survives a password reset

PocketBase signs auth tokens with `tokenKey + collection.authToken.secret` and **rotates
`tokenKey` on password or email change** (`core/record_model.go:1451-1456`). Rotating it invalidates
every previously issued JWT. Ferrobase keeps `tokenKey` as-is on update
(`crates/ferrobase-api/src/records.rs:2013 prepare_auth_values` only fills it on create), so the
signing key never changes.

Measured on a dedicated auth collection (`members`, `S64`, reproduced with fresh tokens):

| Vector | Go `tokenKey` | Go old token REST / SSE / subscribe | Ferrobase `tokenKey` | Ferrobase old token REST / SSE / subscribe |
|---|---|---|---|---|
| password change (`PATCH …/records/<id>` with `password`+`passwordConfirm`) | rotated | 401 / 401 / 401 | unchanged | **200 / 200 / 204** |
| email change | rotated | 401 / 401 / 401 | unchanged | **200 / 200 / 204** |

Consequences (all observed live):

* A client that lost its session (password reset, admin change, email change) still streams
  `@request.auth.*`-gated collections: `S46` shows the subscriber receiving `private` records after
  the password change (Go: none).
* An attacker holding an old JWT can open a **new** SSE connection and subscribe after the password
  reset (`S64`: `GET /api/realtime` → 200, `POST /api/realtime` → 204), i.e. revocation is not just a
  live-connection leak; it does not exist.
* The same hole is visible on REST (`GET /api/collections/members/records` → 200 with the revoked
  token), so this is broader than realtime — but it is exactly the mechanism the realtime contract
  relies on to evict clients.

Repro: rotate the password of an authenticated record, then reuse the pre-rotation token against
`/api/collections/private/records`, `GET /api/realtime`, `POST /api/realtime`.
Evidence: `raw/S46.json`, `raw/S64.json`, plus a direct DB probe (`select tokenKey …`).

### M1 (major) — live realtime auth is not unset on auth-record update/delete

Go binds `OnModelAfterUpdateSuccess`, `OnModelAfterDeleteSuccess`,
`OnCollectionAfterDeleteSuccess` and `OnCollectionUpdate` to
`realtimeUpdateClientsAuth` / `realtimeUnsetClientsAuthByRecordModelOrProxy` /
`realtimeUnsetClientsAuthByCollection` (`apis/realtime.go:270-500`), so a connection whose auth record
was deleted (or whose token key changed) immediately becomes unauthenticated even if it stays open.

Ferrobase's broker exposes `unset_auth_where` / `unset_auth_by_id` / `unset_auth_by_record` /
`unset_auth_all` (`crates/ferrobase-realtime/src/broker.rs:430-465`) but **there are no call sites
outside the broker's own unit tests** (`grep -rn unset_auth crates` → only `broker.rs`). The live
connection therefore keeps its `AuthContext`.

Observed (`S64c`, `S56`): after the authenticated record is deleted, Ferrobase delivers the `delete`
event *and* the next auth-gated `create` event; Go delivers only the `delete` event. Deleting a user
account does not deprovision its open realtime stream until the client reconnects/re-subscribes.

### M2 (major) — `authToken.secret` is accepted but ignored by collection PATCH

`PATCH /api/collections/members {"authToken":{"secret":"…"}}`:

* Go: `200`, new secret persisted in `_collections.options.authToken.secret`, every existing token
  for that collection becomes invalid (`GET` 401), and connected clients are cleared
  (no further events) — `S64b`.
* Ferrobase: `200` with an unchanged secret in the DB, old tokens stay valid (200), and the live
  client keeps receiving events.

Beyond realtime this is a silent settings-no-op/response mismatch; within realtime scope it removes
the documented "rotate the auth secret to evict everyone" mechanism. `raw/S64b.json`.

### M3 (major) — rolled-back batch transactions broadcast phantom events

Go executes model hooks inside a transaction and defers `OnModelAfterCreateSuccess` /
`OnModelAfterUpdateSuccess` / `OnModelAfterDeleteSuccess` through
`txInfo.OnComplete` (`core/db.go:343-365` (create) and `:427-450` (update)), triggering the `*Error` hooks instead on rollback. It
also dry-caches delete messages until delete success. A failed batch therefore emits **nothing**.

Ferrobase broadcasts immediately. Measured (`S24`, `S24b`):

```
batch: [PATCH open/<id> {title:"s24b-updated"}, GET /api/collections/doesnotexist/records]  -> 400
  Go     events: create s24b
  Ferrobase:     create s24b, update s24b-updated     <- update never committed

batch: [DELETE open/<id>, GET /api/collections/doesnotexist/records]                        -> 400
  Go     events: create s24b
  Ferrobase:     create s24b, update s24b-updated, delete s24b   <- row still exists
```

Consumers that mirror the stream into a cache now hold a phantom update and a phantom deletion
(the record is still in the DB). Note the docs already list this as pending
(`docs/compat-matrix.md:126`, "deferring realtime broadcasts until commit remain pending"), while the
realtime row of the same file is marked ✅.

### m1 (minor) — validation error envelope text for subscribe limits

```
Go:      {"code":"validation_length_too_long","message":"The length must be no more than 1000.","params":{"max":1000,"min":0}}
Ferrobase:{"code":"validation_length_out_of_range","message":"Must be between 0 and 1000 in length."}
```

Same for per-topic 2500 and `clientId` 255 limits. Status codes match; SDKs that surface messages are
unaffected, clients asserting `code` are. `raw/S11.json`, `raw/S12.json`.

### m2 (minor) — `expand` presence

When `?options={"query":{"expand":"author"}}` is requested and nothing can be expanded (denied by the
target `viewRule`, or empty relation), Go always includes `"expand":{}`; Ferrobase omits the key.
Notably Ferrobase *does* enforce the target collection's `viewRule` for realtime expand (no data
leak — a doc claim to the contrary is stale). `raw/S74.json`.

### m3 (minor) — response header casing/order

Go emits canonical-case headers in a fixed order; Ferrobase lower-cases them and orders differently
(e.g. `access-control-allow-origin` before `vary`). Values are identical. Byte-comparing header
blocks will differ; HTTP clients will not. `raw/S01.json`, `raw/S04.json`, `raw/S53.json`.

### m4 (informational) — timing and ordering

* Per-event fan-out latency (submit → frame parsed), 50 sequential creates: Go median 0.43–0.63 ms,
  p95 ≈ 12.9 ms; Ferrobase median 1.5–2.7 ms, p95 ≈ 13.9 ms. Same order of magnitude; the ~13 ms
  tail exists on both (scheduler/flush), so no user-visible regression.
* No `retry:` and no heartbeat in either; idle sessions are silent.
* When several topics match one record, Go iterates a map and the message order changes between
  runs; Ferrobase produces a stable permutation. Neither is a contract — do not test for order.

## 5. Test-integrity observations

1. **The realtime tests are broker-level only.** `crates/ferrobase-realtime/tests/realtime_contract.rs`
   has 3 tests that drive `Broker`/`Client` directly (PB_CONNECT name, SSE frame string, prefix
   matching, `AuthIdentity` transitions). They assert framing well, but they never start the HTTP
   server or the API layer, so they cannot observe B1/M1/M2/M3 — all four live in wiring between
   `ferrobase-api` and `ferrobase-realtime`.
2. **The differential suite explicitly excludes streaming.** `tests/compat/diff_api.py:28-31` and
   `tests/compat/README.md:309` state that realtime parity is "covered by the
   `crates/ferrobase-realtime` tests instead" and that the harness "never holds a streaming
   connection open". The "140/140 cases pass" claim therefore says nothing about SSE.
3. **Docs overstate the status.** `docs/compat-matrix.md:15` marks the realtime SSE row ✅
   ("connect, subscribe options, rules, filters, visibility") although the same file notes at line
   126 that realtime broadcasts are not deferred until commit (M3). `docs/progress.md:48` claims
   "Go-exact SSE framing, 5m/30m sessions" — framing is confirmed here; the 5 min idle / 30 min max
   timers were *not* runtime-verified in this audit (see limitations).
4. **One documented gap is actually fixed, one is not.** `docs/compat-matrix.md:132` says
   subscription `expand` does not enforce the target `viewRule`; live probe shows Ferrobase does
   enforce it (S74). Conversely the auth-revocation behaviour is undocumented and unfixed (B1/M1).
5. **No differential test exists for auth revocation, secret rotation or rollback SSE events.**
   `tests/compat/cases/98_batch_rollback.json` exercises the REST response of a rollback but never a
   live subscriber, which is why M3 survived to this audit.
6. Captures here are independent of repo fixtures: collections, users and records were created from
   scratch over the admin API and every scenario re-ran against both binaries.

## 6. Subarea scores

| Area | Weight | Score | Notes |
|---|---:|---:|---|
| SSE transport, headers, PB_CONNECT framing | 15 | 98 | byte-identical after id normalisation; header casing only |
| Connection lifecycle (reconnect, invalid auth, idle, CORS) | 5 | 95 | 404 on stale id, 401 on bad token, no heartbeat both |
| Subscribe endpoint contract & validation | 8 | 88 | statuses/limits match; error envelope text differs (m1) |
| Topic grammar & matching | 10 | 98 | name/id/wildcard/record/custom/`@oauth2`, case-sensitive, options-in-topic |
| Fan-out & payload fidelity | 15 | 93 | hidden fields, emailVisibility, superuser, fields/expand; `expand:{}` shape (m2) |
| Rules & `@request.*` macros | 8 | 97 | list/view rules, auth fields, headers, query, superuser-only gate |
| Auth identity & revocation | 25 | 40 | **B1**, **M1**, **M2** |
| Transaction visibility | 8 | 55 | **M3** |
| Ordering / multi-client | 4 | 92 | no loss with 3 clients/50 events; multi-topic order nondeterministic in Go too |
| Timing / heartbeat | 1 | 88 | no heartbeat either; Ferrobase median ~3× Go, p95 equal |
| Error handling / malformed input | 1 | 85 | types/bodies parity; validation text (m1) |
| **Overall** | 100 | **78** | confidence: **high** for protocol findings, **medium** for the full security envelope |

The score is dominated by the auth-revocation class. Wire-format work is essentially complete; if
B1/M1/M2/M3 were fixed the same probe set would score ≈ 92–94. Until B1 is fixed the
"drop-in realtime-compatible" claim cannot be made.

## 7. Coverage gaps / limitations

* Idle timeout (5 min) and max connection lifetime (30 min) were **not** waited out. Both
  implementations claim PocketBase's values; only the absence of heartbeats/`retry:` and the 6 s
  silence were measured.
* Localhost, plain HTTP, single process, SQLite, no reverse proxy, no HTTP/2, no TLS; gzip was
  offered by the client and correctly not negotiated, but no intermediary buffering behaviour was
  tested.
* No browser `EventSource` or official JS/Go SDK was driven (raw sockets only, intentionally).
* Load was limited to 3 concurrent clients and 50 sequential creates; no reconnect storm and no
  fan-out to hundreds of clients. Slow-consumer delivery is now Go-style fire-and-forget (W19,
  2026-12-01): each client has an unbounded outbox, so a stalled SSE consumer cannot block a record
  mutation or reorder/lose its own frames. The unit/integration evidence is in
  `crates/ferrobase-realtime/tests/slow_client_backpressure.rs` and the API test
  `stalled_realtime_consumer_does_not_block_record_mutations`; this socket-level harness was not
  re-run for the change.
* Hooks/plugins were a removed feature when this harness ran. The realtime
  lifecycle hooks (`on_realtime_connect`, `on_realtime_subscribe`,
  `on_realtime_message`, `HookKind::Realtime*`) landed after it, so the
  corresponding Go extension paths (`OnRealtimeConnectRequest`,
  `OnRealtimeMessageSend`, etc.) were not re-compared here; their Rust unit
  tests are in `crates/ferrobase-api/src/realtime.rs`.
* Collection-level auth options other than `authToken.secret` (MFA/OAuth2/OTP) were not probed.
* Fixture drift: scenarios mutate state (rule patches, password rotations) and were run
  sequentially; each row's JSON is self-consistent, and every auth-sensitive scenario mints fresh
  tokens to avoid cross-talk.
* S13's raw-socket 12 MiB row shows a client-side reset on Go (server rejects while the client is
  still writing). Re-run through `curl` shows both servers return `400` for 1 MiB and 12 MiB bodies;
  recorded in `raw/bigresp-*.txt` / `raw/big1resp-*.txt`. Treated as harness artifact, not a finding.

## 8. Reproduction

```bash
# terminals/dirs used by this audit (fresh, separate data dirs)
pocketbase-go superuser create audit@example.com 'AuditPass123!' --dir /tmp/fb-audit-rt/go
ferrobase     superuser create audit@example.com 'AuditPass123!' --dir /tmp/fb-audit-rt/rust
pocketbase-go serve --dir /tmp/fb-audit-rt/go   --http 127.0.0.1:58090
ferrobase     serve --dir /tmp/fb-audit-rt/rust --http 127.0.0.1:58190

python3 docs/audit/realtime/setup.py          # identical fixtures on both
python3 docs/audit/realtime/batch1.py        # transport/subscribe (S01-S16)
python3 docs/audit/realtime/batch2.py        # rules/fan-out (S17-S30)
python3 docs/audit/realtime/batch3.py        # options/rollback/reconnect (S24b-S41)
python3 docs/audit/realtime/batch4.py        # superuser/revocation/latency (S42-S56)
python3 docs/audit/realtime/batch5.py        # superuser filters/expand/wire (S57-S63)
python3 docs/audit/realtime/batch6.py        # revocation vectors (S64-S68)
python3 docs/audit/realtime/batch7.py        # rule/filter/header edges (S69-S73)
python3 docs/audit/realtime/batch8.py        # expand shape (S74)
python3 docs/audit/realtime/summarize.py     # Go-vs-Rust semantic digest
```

Harness entry points are parameterised (`GO`/`RS` at the top of `probe.py`); `batchN.py <ID> …`
re-runs individual scenarios. Raw captures and machine-readable digest:
`docs/audit/realtime/raw/*.json` (one file per scenario, `go`/`rust` observations),
`docs/audit/realtime/raw/wire-{go,rust}.bin` (full chunked wire), `docs/audit/realtime/summary.json`.