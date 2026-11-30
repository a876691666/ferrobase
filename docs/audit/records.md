# Ferrobase ↔ PocketBase v0.42.3 — differential audit: records, collections, query

**Worktree:** `/tmp/fb-audit-records` (branch `lane/audit-records`, HEAD `f3155c8`)
**Oracle:** Go binary `/Users/zhangjingshi/Documents/projects/ferrobase/target/oracle/pocketbase-go` (`pocketbase-go version (untracked)`), built 2026-11-30 20:22 from the Go source tree at `/Users/zhangjingshi/Documents/projects/pocketbase`.
**Candidate:** Rust binary `/Users/zhangjingshi/Documents/projects/ferrobase/target/debug/ferrobase` (`ferrobase 0.1.0`).
**Date:** 2026-11-30 (Asia/Shanghai)
**Product code:** untouched. Only this report is added.

> Provenance note: the Rust source tree that produced the candidate binary is at commit `f3155c8`
> (main repo `master` is `e65e9fa`, which differs from `f3155c8` only in `docs/generated/routes.md`;
> no `.rs` file changed between them). The candidate is the stock debug build; it was not rebuilt
> because no Rust source changed after the build.

---

## 1. Scope and method

**Scope:** records + collections + query surface of PocketBase v0.42.3:
records list/view/create/update/delete, batch API, collection import (with/without `dryRun`),
view collections and `dry-run-view`, scaffolds, auth-methods; the whole filter DSL (operators,
`&&`/`||`/parentheses, relation and back-relation joins, `@collection.*`, `@request.*`, time
macros, hidden/null/empty/unicode/escaping/malformed input); sort (multi, dotted, JSON,
`@random`, `@rowid`); pagination (`page`, `perPage`, `skipTotal`); `fields`; `expand`
(nested, back-relations, cycles); collection rules for guest/user/superuser; multipart
modifiers (`field+`/`field-`, files, select/number/relation); schema/field options/indexes/
validation errors; error envelopes and status codes.

**Method (self-contained differential probing, not the repo's compat suite):**

1. Two *fresh* isolated data dirs per run (`/tmp/fb-harness/{go-data,rust-data}`), superuser
   created with each binary's own CLI (`superuser upsert`), both servers started with
   `serve --dir … --http 127.0.0.1:<dynamic port>`. Ports are allocated dynamically and each
   process is health-checked and liveness-checked before probing (several other audit lanes
   were running PocketBase/Ferrobase servers concurrently; fixed ports were unusable).
2. Go auto-migrations are redirected to a throw-away `--migrationsDir` (Ferrobase rejects this
   flag); this prevents Go's API-generated migrations from poisoning the next fresh run.
   Rust never generates migrations.
3. A single ordered script of **311 probes** is executed against the Go server, then again
   against the Rust server, from fresh data dirs. Every probe records raw status, all response
   headers, and the raw body. Probes are stateful in the same order on both sides, and capture
   per-server ids (collection ids, record ids, tokens) so later requests use that server's own
   ids.
4. Comparison is exact on **status**, **all response headers except** `date`,
   `content-length`, `connection`, `keep-alive`, `transfer-encoding`, `x-powered-by`, and on
   **parsed JSON bodies**. Only per-run random values are canonicalised: captured ids/tokens,
   ISO timestamps, JWT tokens, uploaded-file random suffixes, and Go's random `_clone_<4>`
   view-field ids. Collection ids and normal field ids are deterministic in both
   implementations and are **not** normalised (verified equal: `pbc_1125843985` for `posts`,
   `text724990059` for `title`, etc.).
5. Key findings were re-verified with a separate focused script (`/tmp/fb-harness/verify.py`,
   `/tmp/fb-harness/verify_tags.py`) on a second fresh server pair, printing raw JSON for both
   sides. The verification output is quoted below.
6. The repository's compat cases, goldens, docs and status matrix were **not** consulted for
   expectations and were **not** used as evidence.

**Harness (local, not committed — kept under the prescribed path):**
`/tmp/fb-audit-records/audit-tools/probe.py` (probe definitions + runner),
`/tmp/fb-audit-records/audit-tools/compare.py` (normaliser + differ),
raw artifacts `/tmp/fb-harness/{transcripts.json,compare.json,run6.log,verify.py}`.

### Headline numbers

| Metric | Value |
|---|---|
| Probes executed against each server | **311** |
| Probes PASS (status + headers + JSON identical) | **221** (71.1 %) |
| Probes DIFF | **90** (28.9 %) |
| DIFF probes that are direct cascades of another finding | 23 |
| **Independent mismatching probes** | **67** |
| Distinct findings | **18** (3 blockers, 7 major, 8 minor) |
| Flaky probe excluded from conclusions | 1 (`S09`, see §4) |

---

## 2. Probe matrix

Legend: **Go** / **Rust** columns show the observed result (status + compact body summary);
`DIFF` rows carry the first structural divergence. Every DIFF row is explained in §3 and
classified there (direct finding vs cascade). Full raw transcript: `/tmp/fb-harness/transcripts.json`.

| # | Probe | Area | Request | Go | Rust | Verdict |
|---|-------|------|---------|----|------|---------|
| 1 | H01 | health | GET /api/health | keys=code,data,message | keys=code,data,message | PASS |
| 2 | C01 | collections | GET /api/collections | items=6 total=6 perPage=30 | items=6 total=6 perPage=30 | PASS |
| 3 | C02 | collections | GET /api/collections/users | auth users fields=10 | auth users fields=10 | PASS |
| 4 | C03 | collections | POST /api/collections | base posts fields=12 | base posts fields=12 | DIFF — .fields[8].mimeTypes: type list != NoneType |
| 5 | C04 | collections | POST /api/collections | base comments fields=4 | base comments fields=4 | PASS |
| 6 | C05 | collections | POST /api/collections | 400: Failed to create collection. | 400: Failed to create collection. | DIFF — .data.name: missing in rust |
| 7 | C06 | collections | POST /api/collections | 400: Failed to load the submitted data due to invalid formatting. | 400: Failed to load the submitted data due to invalid formatting. | PASS |
| 8 | C07 | collections | POST /api/collections | base nofields fields=1 | base nofields fields=1 | PASS |
| 9 | C08 | collections | POST /api/collections | 400: Failed to create collection. | 400: Failed to create collection. | DIFF — .data.fields: missing in rust |
| 10 | C09 | collections | GET /api/collections/posts | base posts fields=12 | base posts fields=12 | DIFF — .fields[8].mimeTypes: type list != NoneType |
| 11 | C10 | collections | PATCH /api/collections/posts | base posts fields=13 | base posts fields=13 | DIFF — .fields[8].mimeTypes: type list != NoneType |
| 12 | C11 | collections | PATCH /api/collections/doesnotexist123 | 404: The requested resource wasn't found. | 404: The requested resource wasn't found. | PASS |
| 13 | C12 | collections | GET /api/collections/meta/scaffolds | keys=auth,base,view | keys=auth,base,view | PASS |
| 14 | C13 | collections | GET /api/collections/users/auth-methods | keys=authProviders,emailPassword,mfa,oauth2,otp,password,usernamePassword | keys=authProviders,emailPassword,mfa,oauth2,otp,password,usernamePassword | PASS |
| 15 | C13b | collections | GET /api/collections/posts/auth-methods | 404: Missing or invalid auth collection context. | 404: Missing or invalid auth collection context. | PASS |
| 16 | C13c | collections | GET /api/collections/missingcoll/auth-methods | 404: Missing or invalid collection context. | 404: Missing or invalid auth collection context. | DIFF — .message: 'Missing or invalid collection context.' != 'Missing or invalid auth collection  |
| 17 | C14 | collections | PUT /api/collections/import?dryRun=true | <empty> | <empty> | PASS |
| 18 | C15 | collections | PUT /api/collections/import | <empty> | <empty> | PASS |
| 19 | C16 | collections | DELETE /api/collections/tmpimport000001 | <empty> | <empty> | PASS |
| 20 | C17 | collections | POST /api/collections | view posttitles2 fields=2 | view posttitles2 fields=2 | DIFF — .fields[1].id: '_clone_<id>' != 'text724990059' |
| 21 | C17b | collections | POST /api/collections | view posttitles fields=2 | view posttitles fields=2 | DIFF — .fields[1].id: '_clone_<id>' != 'text724990059' |
| 22 | C18 | collections | GET /api/collections/unknowncoll99 | 404: The requested resource wasn't found. | 404: The requested resource wasn't found. | PASS |
| 23 | C19 | collections | POST /api/collections | 400: Failed to create collection. | base badrule fields=2 | DIFF — status 400 != 200 |
| 24 | C20 | collections | POST /api/collections | 400: Failed to create collection. | base badrulefield fields=2 | DIFF — status 400 != 200 |
| 25 | C21 | collections | POST /api/collections | base truncme fields=2 | base truncme fields=2 | PASS |
| 26 | C22 | collections | POST /api/collections/truncme/records | record None | record None | PASS |
| 27 | C22b | collections | DELETE /api/collections/truncme/truncate | <empty> | <empty> | PASS |
| 28 | C23 | collections | GET /api/collections/truncme/records?perPage=10 | items=0 total=0 perPage=10 | items=0 total=0 perPage=10 | PASS |
| 29 | C24 | collections | DELETE /api/collections/truncme | <empty> | <empty> | PASS |
| 30 | C25 | collections | POST /api/collections | base uniqtest fields=2 | base uniqtest fields=2 | PASS |
| 31 | C26 | collections | PATCH /api/collections/uniqtest | base uniqtest fields=2 | base uniqtest fields=2 | PASS |
| 32 | C27 | collections | POST /api/collections/uniqtest/records | record None | record None | PASS |
| 33 | C28 | collections | POST /api/collections/uniqtest/records | record None | record None | PASS |
| 34 | C29 | collections | POST /api/collections/uniqtest/records | record None | record None | PASS |
| 35 | C30 | collections | POST /api/collections/uniqtest/records | 400: Failed to create record. | 400: Failed to create record. | PASS |
| 36 | C31 | collections | GET /api/collections/meta/oauth2-providers | list[32] | list[32] | PASS |
| 37 | C32 | collections | POST /api/collections/meta/dry-run-view | dryrun fields=2 sample=0 | dryrun fields=2 sample=0 | PASS |
| 38 | C33 | collections | POST /api/collections/meta/dry-run-view | 400: Invalid view query. Raw error:  SQL logic error: no such table: main.no_such_table (1). | 400: Invalid view query. Raw error:  SQL logic error: no such table: main.no_such_table (1). | PASS |
| 39 | C34 | collections | POST /api/collections | 400: Failed to create collection. | 400: Failed to create collection. | DIFF — .data.name: missing in rust |
| 40 | C35 | collections | POST /api/collections | 400: Failed to create collection. | 400: Failed to create collection. | DIFF — .data.name: missing in rust |
| 41 | C36a | collections | PATCH /api/collections/posts | base posts fields=13 | base posts fields=13 | DIFF — .fields[8].mimeTypes: type list != NoneType |
| 42 | C36b | collections | GET /api/collections/posttitles2 | view posttitles2 fields=2 | view posttitles2 fields=2 | DIFF — .fields[1].id: '_clone_<id>' != 'text724990059' |
| 43 | C37 | collections | POST /api/collections | base renameme fields=2 | base renameme fields=2 | PASS |
| 44 | C38 | collections | PATCH /api/collections/renameme | base renamedtmp fields=2 | base renamedtmp fields=2 | PASS |
| 45 | C39 | collections | GET /api/collections/renamedtmp | base renamedtmp fields=2 | base renamedtmp fields=2 | PASS |
| 46 | C40 | collections | DELETE /api/collections/renamedtmp | <empty> | <empty> | PASS |
| 47 | C41 | collections | PUT /api/collections/import | 400: An error occurred while loading the submitted data. | 400: An error occurred while loading the submitted data. | PASS |
| 48 | R01 | records | POST /api/collections/users/records | record None | record None | PASS |
| 49 | R02 | records | POST /api/collections/users/auth-with-password | auth token+record | auth token+record | PASS |
| 50 | R03 | records | POST /api/collections/posts/records | record Alpha | record Alpha | PASS |
| 51 | R04 | records | POST /api/collections/posts/records | record Beta | record Beta | PASS |
| 52 | R05 | records | POST /api/collections/posts/records | record 日本語タイトル | record 日本語タイトル | PASS |
| 53 | R06 | records | POST /api/collections/posts/records | record Delta | record Delta | PASS |
| 54 | R06b | records | POST /api/collections/posts/records | record Unpub | record Unpub | PASS |
| 55 | R07 | records | POST /api/collections/posts/records | record O'Brien | record O'Brien | PASS |
| 56 | R08 | records | POST /api/collections/posts/records | record Zeta | record Zeta | PASS |
| 57 | R09 | records | POST /api/collections/posts/records | record Back\slash | record Back\slash | PASS |
| 58 | R10 | records | POST /api/collections/comments/records | record None | record None | PASS |
| 59 | R11 | records | POST /api/collections/posts/records | 400: Failed to create record. | 400: Failed to create record. | PASS |
| 60 | R12 | records | POST /api/collections/posts/records | record UnknownField | record UnknownField | PASS |
| 61 | R13 | records | POST /api/collections/posts/records | 400: Failed to create record. | 400: Failed to create record. | DIFF — .data.author.code: 'validation_missing_rel_records' != 'validation_invalid_relation' |
| 62 | R14 | records | POST /api/collections/posts/records | record Epsilon | record Epsilon | PASS |
| 63 | R15 | records | GET /api/collections/posts/records?perPage=50&sort=%2Btitle | items=10 total=10 perPage=50 | items=10 total=10 perPage=50 | PASS |
| 64 | R16 | records | GET /api/collections/posts/records?perPage=50&sort=%2Btitle | items=10 total=10 perPage=50 | items=10 total=10 perPage=50 | PASS |
| 65 | R17 | records | GET /api/collections/posts/records/te1zb3illxnw6d4 | record Alpha | record Alpha | PASS |
| 66 | R18 | records | GET /api/collections/posts/records/doesnotexist123 | 404: The requested resource wasn't found. | 404: The requested resource wasn't found. | PASS |
| 67 | R19 | records | PATCH /api/collections/posts/records/te1zb3illxnw6d4 | record Alpha2 | record Alpha2 | PASS |
| 68 | R20 | records | PATCH /api/collections/posts/records/te1zb3illxnw6d4 | record Alpha2 | record Alpha2 | PASS |
| 69 | R21 | records | DELETE /api/collections/posts/records/gs1uiconucuqf8a | <empty> | <empty> | PASS |
| 70 | R22 | records | DELETE /api/collections/posts/records/doesnotexist123 | 404: The requested resource wasn't found. | 404: The requested resource wasn't found. | PASS |
| 71 | R23 | records | POST /api/collections/posts/records | record ExplicitId | record ExplicitId | PASS |
| 72 | R24 | records | GET /api/collections/posts/records/explicitid00001 | record ExplicitId | record ExplicitId | PASS |
| 73 | R25 | records | POST /api/collections/posts/records | 400: Failed to create record. | 400: Failed to create record. | DIFF — .data.id.params: missing in rust |
| 74 | R26 | records | POST /api/collections/posts/records | record ExplicitDate | record ExplicitDate | PASS |
| 75 | R27 | records | GET /api/collections/posts/records?perPage=3&sort=%2Btitle&fields=id,title | items=3 total=11 perPage=3 | items=3 total=11 perPage=3 | PASS |
| 76 | R28 | records | POST /api/collections/users/records | record None | record None | PASS |
| 77 | R29 | records | POST /api/collections/posts/records | record GammaOwned | record GammaOwned | PASS |
| 78 | R30 | records | POST /api/batch | 403: Batch requests are not allowed. | 403: Batch requests are not allowed. | PASS |
| 79 | B00 | records | PATCH /api/settings | keys=backups,batch,logs,meta,rateLimits,s3,smtp,superuserIPs,trustedProxy | keys=backups,batch,logs,meta,rateLimits,s3,smtp,superuserIPs,trustedProxy | PASS |
| 80 | R31 | records | POST /api/batch | list[2] | list[2] | PASS |
| 81 | R32 | records | POST /api/batch | 400: Batch transaction failed. | 400: Batch transaction failed. | PASS |
| 82 | R33 | records | POST /api/batch | 400: Batch transaction failed. | 400: Batch transaction failed. | PASS |
| 83 | R34 | records | POST /api/batch | 400: Failed to read the submitted batch data. | 400: Failed to read the submitted batch data. | PASS |
| 84 | R35 | records | POST /api/batch | 400: Invalid batch request data. | 400: Invalid batch request data. | PASS |
| 85 | R36 | records | POST /api/batch | 400: Invalid batch request data. | 400: Invalid batch request data. | PASS |
| 86 | R37-pre | records | POST /api/collections/posts/records | record BatchDelete | record BatchDelete | PASS |
| 87 | R37 | records | POST /api/batch | list[1] | list[1] | PASS |
| 88 | R38-pre | records | POST /api/collections/posts/records | record BatchGuest | record BatchGuest | PASS |
| 89 | R38 | records | POST /api/batch | list[1] | list[1] | PASS |
| 90 | F01 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=title%3D%22Alpha2%22 | items=1 total=1 perPage=50 | items=1 total=1 perPage=50 | PASS |
| 91 | F02 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=title%21%3D%22Alpha2%22 | items=12 total=12 perPage=50 | items=12 total=12 perPage=50 | PASS |
| 92 | F03 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=views%3E%3D10 | items=2 total=2 perPage=50 | items=2 total=2 perPage=50 | PASS |
| 93 | F04 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=views%3E10%20%26%26%20published%3 | items=2 total=2 perPage=50 | items=2 total=2 perPage=50 | PASS |
| 94 | F05 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=%28views%3C5%20%7C%7C%20views%3E2 | items=9 total=9 perPage=50 | items=9 total=9 perPage=50 | PASS |
| 95 | F06 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=title~%22alpha%22 | items=1 total=1 perPage=50 | items=1 total=1 perPage=50 | PASS |
| 96 | F07 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=title%21~%22alpha%22 | items=12 total=12 perPage=50 | items=12 total=12 perPage=50 | PASS |
| 97 | F08 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=tags%3D%22a%22 | items=0 total=0 perPage=50 | items=0 total=0 perPage=50 | PASS |
| 98 | F09 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=tags%3F%3D%22a%22 | items=0 total=0 perPage=50 | items=0 total=0 perPage=50 | PASS |
| 99 | F10 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=author.email%3D%22user%40test.loc | items=2 total=2 perPage=50 | items=2 total=2 perPage=50 | PASS |
| 100 | F11 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=comments_via_post.body~%22nice%22 | items=1 total=1 perPage=50 | items=1 total=1 perPage=50 | PASS |
| 101 | F12 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=%40collection.comments.body~%22ni | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 102 | F13 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=%40request.auth.id%20%21%3D%20%22 | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 103 | F14 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=%40request.method%3D%22GET%22 | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 104 | F15 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=%40request.headers.x_probe%3D%22a | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 105 | F16 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=%40request.query.q%3D%22zz%22&q=z | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 106 | F17 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=%40request.body.title%3D%22x%22 | items=0 total=0 perPage=50 | items=0 total=0 perPage=50 | PASS |
| 107 | F18 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=%40request.context%3D%22test%22 | items=0 total=0 perPage=50 | items=0 total=0 perPage=50 | PASS |
| 108 | F19 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=created%20%3E%3D%20%40todayStart | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 109 | F20 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=created%20%3C%3D%20%40now%20%26%2 | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 110 | F21 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=content%3Dnull | items=11 total=11 perPage=50 | items=11 total=11 perPage=50 | PASS |
| 111 | F22 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=content%21%3Dnull | items=2 total=2 perPage=50 | items=2 total=2 perPage=50 | PASS |
| 112 | F23 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=title%3D%22%E6%97%A5%E6%9C%AC%E8% | items=1 total=1 perPage=50 | items=1 total=1 perPage=50 | PASS |
| 113 | F24a | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=title%3D%27O%5C%27Brien%27 | items=1 total=1 perPage=50 | items=1 total=1 perPage=50 | PASS |
| 114 | F24b | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=title%3D%22O%5C%22Brien%22 | items=0 total=0 perPage=50 | items=0 total=0 perPage=50 | PASS |
| 115 | F25 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=title%3D | 400: Something went wrong while processing your request. | 400: Something went wrong while processing your request. | PASS |
| 116 | F26 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=%28title%3D%22Alpha2%22 | 400: Something went wrong while processing your request. | 400: Something went wrong while processing your request. | PASS |
| 117 | F27 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=nosuchfield%3D1 | 400: Something went wrong while processing your request. | 400: Something went wrong while processing your request. | PASS |
| 118 | F28 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=secret%3D%22hidden1%22 | items=1 total=1 perPage=50 | items=1 total=1 perPage=50 | PASS |
| 119 | F29 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter= | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 120 | F30 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=title%3D%22Alpha2%22%20%7C%7C%20t | items=1 total=1 perPage=50 | items=1 total=1 perPage=50 | PASS |
| 121 | F31 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=views%3D%2210%22 | items=0 total=0 perPage=50 | items=0 total=0 perPage=50 | PASS |
| 122 | F32 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=published%3Dfalse | items=5 total=5 perPage=50 | items=5 total=5 perPage=50 | PASS |
| 123 | F33 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=title%3D%22x%22%20OR%201%3D1 | 400: Something went wrong while processing your request. | 400: Something went wrong while processing your request. | PASS |
| 124 | F34 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=created%3E%3D%222000-01-01%2000%3 | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 125 | F35 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=meta.k%3D%22v%22 | items=1 total=1 perPage=50 | items=1 total=1 perPage=50 | PASS |
| 126 | F36 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=%40collection.nope.x%3D1 | 400: Something went wrong while processing your request. | 400: Something went wrong while processing your request. | PASS |
| 127 | F37 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=id%3D%22te1zb3illxnw6d4%22 | items=1 total=1 perPage=50 | items=1 total=1 perPage=50 | PASS |
| 128 | F38 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=views%3F%3E%3D10 | items=2 total=2 perPage=50 | items=2 total=2 perPage=50 | PASS |
| 129 | F39 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=views%3F%21%3D10 | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 130 | F40 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=title%3F~%22alpha%22 | items=1 total=1 perPage=50 | items=1 total=1 perPage=50 | PASS |
| 131 | F41 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=tags%3F~%22a%22 | items=2 total=2 perPage=50 | items=2 total=2 perPage=50 | PASS |
| 132 | F42 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=title%3D%27Alpha2%27 | items=1 total=1 perPage=50 | items=1 total=1 perPage=50 | PASS |
| 133 | F43 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=title%3D%22Back%5C%5Cslash%22 | items=1 total=1 perPage=50 | items=1 total=1 perPage=50 | PASS |
| 134 | F44 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=%40request.auth.email%3D%22user%4 | items=0 total=0 perPage=50 | items=0 total=0 perPage=50 | PASS |
| 135 | F45 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=%40request.auth.collectionName%3D | items=0 total=0 perPage=50 | items=0 total=0 perPage=50 | PASS |
| 136 | F46 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=%40collection.comments.post.title | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 137 | F47 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=title%3D%3D%22Alpha2%22 | 400: Something went wrong while processing your request. | 400: Something went wrong while processing your request. | PASS |
| 138 | F48 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=published%3D1 | items=8 total=8 perPage=50 | items=8 total=8 perPage=50 | PASS |
| 139 | F49 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=id%3D%22%22 | items=0 total=0 perPage=50 | items=0 total=0 perPage=50 | PASS |
| 140 | F50 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=author.email%3D%22user%40test.loc | items=1 total=1 perPage=50 | items=1 total=1 perPage=50 | PASS |
| 141 | S01 | sort | GET /api/collections/posts/records?perPage=50&sort=-views | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 142 | S02 | sort | GET /api/collections/posts/records?perPage=50&sort=views%2C-title | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 143 | S03 | sort | GET /api/collections/posts/records?perPage=50&sort=author.email | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 144 | S04 | sort | GET /api/collections/posts/records?perPage=50&sort=meta.k | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 145 | S05 | sort | GET /api/collections/posts/records?perPage=50&sort=@random | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 146 | S06 | sort | GET /api/collections/posts/records?perPage=50&sort=@rowid | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 147 | S07 | sort | GET /api/collections/posts/records?perPage=50&sort=unknownfield | 400: Something went wrong while processing your request. | 400: Something went wrong while processing your request. | PASS |
| 148 | S08 | sort | GET /api/collections/posts/records?perPage=50&sort=%2Btitle | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 149 | S09 | sort | GET /api/collections/posts/records?perPage=50&sort=-created | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 150 | S10 | sort | GET /api/collections/posts/records?perPage=50&sort=-%40rowid | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 151 | S11 | sort | GET /api/collections/posts/records?perPage=50&sort=title%2Cviews%2C-created | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 152 | P01 | pagination | GET /api/collections/posts/records?page=2&perPage=2&sort=%2Btitle | items=2 total=13 perPage=2 | items=2 total=13 perPage=2 | PASS |
| 153 | P02 | pagination | GET /api/collections/posts/records?perPage=1&skipTotal=true&sort=%2Btitle | items=1 total=-1 perPage=1 | items=1 total=-1 perPage=1 | PASS |
| 154 | P03 | pagination | GET /api/collections/posts/records?perPage=0&sort=%2Btitle | items=13 total=13 perPage=30 | items=1 total=13 perPage=1 | DIFF — .items: list len 13 != 1 |
| 155 | P04 | pagination | GET /api/collections/posts/records?perPage=1000&sort=%2Btitle | items=13 total=13 perPage=1000 | items=13 total=13 perPage=500 | DIFF — .perPage: 1000 != 500 |
| 156 | P05 | pagination | GET /api/collections/posts/records?page=0&perPage=2&sort=%2Btitle | items=2 total=13 perPage=2 | items=2 total=13 perPage=2 | PASS |
| 157 | P06 | pagination | GET /api/collections/posts/records?page=100&perPage=2&sort=%2Btitle | items=0 total=13 perPage=2 | items=0 total=13 perPage=2 | PASS |
| 158 | P07 | pagination | GET /api/collections/posts/records?perPage=2&skipTotal=false&sort=%2Btitle | items=2 total=13 perPage=2 | items=2 total=13 perPage=2 | PASS |
| 159 | P08 | pagination | GET /api/collections/posts/records?perPage=500&sort=%2Btitle | items=13 total=13 perPage=500 | items=13 total=13 perPage=500 | PASS |
| 160 | P09 | pagination | GET /api/collections/posts/records?perPage=1001&sort=%2Btitle | items=13 total=13 perPage=1000 | items=13 total=13 perPage=500 | DIFF — .perPage: 1000 != 500 |
| 161 | P10 | pagination | GET /api/collections/posts/records?page=-1&perPage=2&sort=%2Btitle | items=2 total=13 perPage=2 | items=2 total=13 perPage=2 | PASS |
| 162 | Q01 | fields | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&fields=id,title | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 163 | Q02 | fields | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&expand=author&fields=expand.author.email | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | DIFF — .items[1].expand: missing in rust |
| 164 | Q03 | fields | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&fields=* | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 165 | Q04 | fields | GET /api/collections/posts/records?perPage=3&sort=%2Btitle&fields=title,nosuchfield | items=3 total=13 perPage=3 | items=3 total=13 perPage=3 | PASS |
| 166 | Q05 | fields | GET /api/collections/posts/records?perPage=3&sort=%2Btitle&fields= | items=3 total=13 perPage=3 | items=3 total=13 perPage=3 | PASS |
| 167 | Q06 | fields | GET /api/collections/posts/records?perPage=3&sort=%2Btitle&expand=author&fields=id,expand.author | items=3 total=13 perPage=3 | items=3 total=13 perPage=3 | DIFF — .items[1].expand: missing in rust |
| 168 | E01 | expand | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&expand=author | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | DIFF — .items[1].expand: missing in rust |
| 169 | E02 | expand | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&expand=comments_via_post | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | DIFF — .items[0].expand: missing in rust |
| 170 | E03 | expand | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&expand=comments_via_post.post | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | DIFF — .items[0].expand: missing in rust |
| 171 | E04 | expand | GET /api/collections/posts/records?perPage=10&expand=unknownfield | items=10 total=13 perPage=10 | items=10 total=13 perPage=10 | DIFF — .items[0].author: '<user1>' != '' |
| 172 | E05 | expand | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&expand=author&fields=id,expand | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | DIFF — .items[1].expand: missing in rust |
| 173 | E06 | expand | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&expand=author,comments_via_post.post.aut | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | DIFF — .items[0].expand.comments_via_post: missing in rust |
| 174 | E07 | expand | GET /api/collections/posts/records?perPage=10&expand=author.email | items=10 total=13 perPage=10 | items=10 total=13 perPage=10 | DIFF — .items[0].author: '<user1>' != '' |
| 175 | E08 | expand | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&expand=comments_via_post.post.author | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | DIFF — .items[0].expand: missing in rust |
| 176 | E09 | expand | GET /api/collections/posts/records?perPage=3&sort=%2Btitle&expand= | items=3 total=13 perPage=3 | items=3 total=13 perPage=3 | PASS |
| 177 | L01 | rules | PATCH /api/collections/posts | base posts fields=13 | base posts fields=13 | DIFF — .fields[8].mimeTypes: type list != NoneType |
| 178 | L02 | rules | GET /api/collections/posts/records?perPage=50&sort=%2Btitle | items=5 total=5 perPage=50 | items=5 total=5 perPage=50 | PASS |
| 179 | L03 | rules | GET /api/collections/posts/records/te1zb3illxnw6d4 | record Alpha2 | record Alpha2 | PASS |
| 180 | L04 | rules | GET /api/collections/posts/records/zebx5uppen70gu7 | 404: The requested resource wasn't found. | 404: The requested resource wasn't found. | PASS |
| 181 | L05 | rules | POST /api/collections/posts/records | record GuestCreated | record GuestCreated | PASS |
| 182 | L06 | rules | PATCH /api/collections/posts/records/te1zb3illxnw6d4 | 404: The requested resource wasn't found. | 404: The requested resource wasn't found. | PASS |
| 183 | L07 | rules | DELETE /api/collections/posts/records/ccxz4v7c06xs5hz | 404: The requested resource wasn't found. | 404: The requested resource wasn't found. | PASS |
| 184 | L08 | rules | PATCH /api/collections/posts/records/ccxz4v7c06xs5hz | record Epsilon | record Epsilon | PASS |
| 185 | L09 | rules | DELETE /api/collections/posts/records/dj8v2my7p7dubls | <empty> | <empty> | PASS |
| 186 | L10 | rules | GET /api/collections/posts/records?perPage=50&sort=%2Btitle | items=13 total=13 perPage=50 | items=13 total=13 perPage=50 | PASS |
| 187 | L11 | rules | PATCH /api/collections/posts | 400: Failed to update collection. | base posts fields=13 | DIFF — status 400 != 200 |
| 188 | L12 | rules | POST /api/collections/posts/records | record DeniedCreate | 400: Failed to create record. | DIFF — status 200 != 400 |
| 189 | L13 | rules | PATCH /api/collections/posts | base posts fields=13 | base posts fields=13 | DIFF — .fields[8].mimeTypes: type list != NoneType |
| 190 | L14 | rules | POST /api/collections/posts/records | record BodyRuleOk | record BodyRuleOk | PASS |
| 191 | L15 | rules | POST /api/collections/posts/records | 400: Failed to create record. | 400: Failed to create record. | PASS |
| 192 | L16 | rules | PATCH /api/collections/posts | 400: Failed to update collection. | base posts fields=13 | DIFF — status 400 != 200 |
| 193 | L17 | rules | PATCH /api/collections/posts | 400: Failed to update collection. | base posts fields=13 | DIFF — status 400 != 200 |
| 194 | L18 | rules | PATCH /api/collections/posts | base posts fields=13 | base posts fields=13 | DIFF — .fields[8].mimeTypes: type list != NoneType |
| 195 | L19 | rules | PATCH /api/collections/posts | base posts fields=13 | base posts fields=13 | DIFF — .fields[8].mimeTypes: type list != NoneType |
| 196 | L20 | rules | GET /api/collections/posts/records?perPage=50&sort=%2Btitle | items=12 total=12 perPage=50 | items=11 total=11 perPage=50 | DIFF — .items: list len 12 != 11 |
| 197 | L21 | rules | GET /api/collections/posts/records?perPage=50&sort=%2Btitle | items=2 total=2 perPage=50 | items=2 total=2 perPage=50 | PASS |
| 198 | L22 | rules | GET /api/collections/posts/records?perPage=50&sort=%2Btitle | items=15 total=15 perPage=50 | items=14 total=14 perPage=50 | DIFF — .items: list len 15 != 14 |
| 199 | L23 | rules | PATCH /api/collections/posts | base posts fields=13 | base posts fields=13 | DIFF — .fields[8].mimeTypes: type list != NoneType |
| 200 | L24 | rules | GET /api/collections/posts/records/te1zb3illxnw6d4 | record Alpha2 | record Alpha2 | PASS |
| 201 | L25 | rules | GET /api/collections/posts/records/ksob8cwp5gofa7b | 404: The requested resource wasn't found. | 404: The requested resource wasn't found. | PASS |
| 202 | L26 | rules | PATCH /api/collections/posts | base posts fields=13 | base posts fields=13 | DIFF — .fields[8].mimeTypes: type list != NoneType |
| 203 | L27 | rules | GET /api/collections/posts/records/te1zb3illxnw6d4 | 403: Only superusers can perform this action. | 403: Only superusers can perform this action. | PASS |
| 204 | L28 | rules | PATCH /api/collections/posts | base posts fields=13 | base posts fields=13 | DIFF — .fields[8].mimeTypes: type list != NoneType |
| 205 | L29 | rules | PATCH /api/collections/posts | base posts fields=13 | base posts fields=13 | DIFF — .fields[8].mimeTypes: type list != NoneType |
| 206 | L30 | rules | POST /api/collections/posts/records | 400: Failed to create record. | 400: Failed to create record. | PASS |
| 207 | L31 | rules | POST /api/collections/posts/records | record UserOwned | record UserOwned | PASS |
| 208 | L32 | rules | PATCH /api/collections/posts | base posts fields=13 | base posts fields=13 | DIFF — .fields[8].mimeTypes: type list != NoneType |
| 209 | M01 | multipart | POST /api/collections/posts/records | record MultiOne | record MultiOne | PASS |
| 210 | M02 | multipart | PATCH /api/collections/posts/records/07vpr8eoi1b9a3u | record MultiOne | record MultiOne | PASS |
| 211 | M03 | multipart | PATCH /api/collections/posts/records/07vpr8eoi1b9a3u | record MultiOne | record MultiOne | PASS |
| 212 | M04 | multipart | PATCH /api/collections/posts/records/07vpr8eoi1b9a3u | record MultiOne | record MultiOne | PASS |
| 213 | M05 | multipart | PATCH /api/collections/posts/records/07vpr8eoi1b9a3u | record MultiOne | record MultiOne | PASS |
| 214 | M06 | multipart | POST /api/collections/posts/records | record WithFile | record WithFile | PASS |
| 215 | M07 | multipart | PATCH /api/collections/posts/records/q5l3tughdae9cvo | record WithFile | record WithFile | PASS |
| 216 | M11 | multipart | PATCH /api/collections/posts/records/q5l3tughdae9cvo | record WithFile | record WithFile | PASS |
| 217 | M13 | multipart | GET /api/files/posts/q5l3tughdae9cvo/note2_y1x7r13jvs.txt | 404: The requested resource wasn't found. | 404: The requested resource wasn't found. | PASS |
| 218 | M08 | multipart | PATCH /api/collections/posts/records/q5l3tughdae9cvo | record WithFile | record WithFile | PASS |
| 219 | M09 | multipart | PATCH /api/collections/posts/records/07vpr8eoi1b9a3u | record MultiOne | record MultiOne | PASS |
| 220 | M10 | multipart | PATCH /api/collections/posts/records/07vpr8eoi1b9a3u | 400: Failed to update record. | 400: Failed to update record. | DIFF — .data.tags.message: 'Invalid value zzz.' != 'Invalid value zzz' |
| 221 | M12 | multipart | POST /api/collections/posts/records | record PlusOnly | record PlusOnly | PASS |
| 222 | M14 | multipart | PATCH /api/collections/posts/records/07vpr8eoi1b9a3u | record MultiOne | record MultiOne | PASS |
| 223 | M15 | multipart | PATCH /api/collections/posts/records/07vpr8eoi1b9a3u | record MultiOne | 400: Failed to update record. | DIFF — status 200 != 400 |
| 224 | M16 | multipart | PATCH /api/collections/posts/records/07vpr8eoi1b9a3u | record MultiOne | record MultiOne | DIFF — .views: 0 != 7 |
| 225 | X01 | errors | GET /api/doesnotexist | 404: File not found. | 404: File not found. | PASS |
| 226 | X02 | errors | GET /api/collections/posts/records | 401: Missing or invalid authentication. | 401: Missing or invalid authentication. | DIFF — headers: {"cross-origin-opener-policy": ["same-origin", null], "x-content-type-options": [ |
| 227 | X03 | errors | GET /api/collections/posts/records | 401: Missing or invalid authentication. | 401: Missing or invalid authentication. | DIFF — headers: {"cross-origin-opener-policy": ["same-origin", null], "x-content-type-options": [ |
| 228 | X04 | errors | PATCH /api/collections | 404: The requested resource wasn't found. | 404: The requested resource wasn't found. | PASS |
| 229 | X05 | errors | GET /api/collections/abc | 404: The requested resource wasn't found. | 404: The requested resource wasn't found. | PASS |
| 230 | X06 | errors | GET /api/collections/posts/records/a1b2c3d4e5f6g7h | 404: The requested resource wasn't found. | 404: The requested resource wasn't found. | PASS |
| 231 | X07 | errors | GET /api/collections/posts/records?page=abc&perPage=2 | 400: Something went wrong while processing your request. | items=2 total=18 perPage=2 | DIFF — status 400 != 200 |
| 232 | X08 | errors | GET /api/collections/posts/records?perPage=-5 | items=19 total=19 perPage=30 | items=18 total=18 perPage=30 | DIFF — .items: list len 19 != 18 |
| 233 | X09 | errors | GET /api/collections/nope/records | 404: Missing collection context. | 404: Missing collection context. | PASS |
| 234 | X10 | errors | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=title%3D%22x%22%20OR%20views%3D1 | 400: Something went wrong while processing your request. | 400: Something went wrong while processing your request. | PASS |
| 235 | X11 | errors | PUT /api/collections/posts/records | 404: The requested resource wasn't found. | 404: The requested resource wasn't found. | PASS |
| 236 | X12 | errors | GET /api/collections/posts/records?perPage=abc | 400: Something went wrong while processing your request. | items=18 total=18 perPage=30 | DIFF — status 400 != 200 |
| 237 | X13 | errors | GET /api/collections/posts/records?page=-1&perPage=2 | items=2 total=19 perPage=2 | items=2 total=18 perPage=2 | DIFF — .items[0].author: '<user1>' != '' |
| 238 | X14 | errors | GET /api/collections/posts/records?sort=%2B%2Btitle | 400: Something went wrong while processing your request. | 400: Something went wrong while processing your request. | PASS |
| 239 | X15 | errors | POST /api/collections/_superusers/auth-with-password | 400: Failed to authenticate. | 400: Failed to authenticate. | PASS |
| 240 | X16 | errors | POST /api/collections/users/auth-with-password | 400: Failed to authenticate. | 400: Failed to authenticate. | PASS |
| 241 | X17 | errors | POST /api/collections/users/auth-with-password | 400: An error occurred while validating the submitted data. | 400: An error occurred while validating the submitted data. | PASS |
| 242 | X18 | errors | GET /api/collections/posts/records | 401: Missing or invalid authentication. | 401: Missing or invalid authentication. | DIFF — headers: {"cross-origin-opener-policy": ["same-origin", null], "x-content-type-options": [ |
| 243 | X19 | errors | POST /api/collections/posts/records | 400: Unsupported Content-Type. | record PlainCtype | DIFF — status 400 != 200 |
| 244 | X20 | errors | GET /api/collections/posts/records/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa | 404: The requested resource wasn't found. | 404: The requested resource wasn't found. | PASS |
| 245 | X21 | errors | DELETE /api/collections/nosuchcoll | 404: The requested resource wasn't found. | 404: The requested resource wasn't found. | PASS |
| 246 | X22 | errors | PATCH /api/collections/posts/records/doesnotexist123 | 404: The requested resource wasn't found. | 404: The requested resource wasn't found. | PASS |
| 247 | X23 | errors | DELETE /api/collections/posts/records | 404: The requested resource wasn't found. | 404: The requested resource wasn't found. | PASS |
| 248 | C44 | collections | POST /api/collections | base dupfields fields=2 | base dupfields fields=2 | PASS |
| 249 | C45 | collections | POST /api/collections | 400: Failed to create collection. | 400: Failed to create collection. | DIFF — .data.indexes: missing in rust |
| 250 | C46 | collections | POST /api/collections | 400: Failed to create collection. | 400: Failed to create collection. | DIFF — .data.indexes: missing in rust |
| 251 | C47 | collections | GET /api/collections/posttitles2/records?perPage=5&sort=%2Btitle | items=5 total=19 perPage=5 | items=5 total=19 perPage=5 | PASS |
| 252 | C48 | collections | PATCH /api/collections/posttitles2/records/explicitid00001 | 400: Unsupported collection type. | 400: Failed to update record. | DIFF — .message: 'Unsupported collection type.' != 'Failed to update record.' |
| 253 | C49 | collections | DELETE /api/collections/posttitles2/truncate | 400: View collections cannot be truncated since they don't store their own records. | 400: View collections cannot be truncated since they don't store their own records. | PASS |
| 254 | R39 | records | POST /api/collections/posts/records | 400: Failed to create record. | 400: Failed to create record. | DIFF — .data.tags.message: 'Invalid value zzz.' != 'Invalid value zzz' |
| 255 | R40 | records | POST /api/collections/posts/records | record NumStr | record NumStr | PASS |
| 256 | R41 | records | POST /api/collections/posts/records | record BoolStr | 400: Failed to create record. | DIFF — status 200 != 400 |
| 257 | R42 | records | POST /api/collections/posts/records | 400: Failed to create record. | record JsonFile | DIFF — status 400 != 200 |
| 258 | M17 | multipart | PATCH /api/collections/posts/records/07vpr8eoi1b9a3u | record MultiOne | record MultiOne | DIFF — .views: 0 != 7 |
| 259 | M18 | multipart | POST /api/collections/posts/records | record FileNeg | record FileNeg | PASS |
| 260 | M18b | multipart | PATCH /api/collections/posts/records/nhbajeju5trszc1 | record FileNeg | record FileNeg | PASS |
| 261 | M19 | multipart | POST /api/collections/posts/records | 400: Failed to create record. | record EmptyFileName | DIFF — status 400 != 200 |
| 262 | F51 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=author%3F%3D%227c2y1ebxp41vlfl%22 | items=3 total=3 perPage=50 | items=3 total=3 perPage=50 | PASS |
| 263 | F52 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=%40request.headers.x_probe%3D%22a | items=22 total=22 perPage=50 | items=23 total=23 perPage=50 | DIFF — .items: list len 22 != 23 |
| 264 | F53 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=created%20%3E%3D%20%40monthStart | items=22 total=22 perPage=50 | items=23 total=23 perPage=50 | DIFF — .items: list len 22 != 23 |
| 265 | E10 | expand | GET /api/collections/posts/records?perPage=50 | items=22 total=22 perPage=50 | items=23 total=23 perPage=50 | DIFF — .order: list len 22 != 23 |
| 266 | E10b | expand | GET /api/collections/posts/records?perPage=50&sort= | items=22 total=22 perPage=50 | items=23 total=23 perPage=50 | DIFF — .order: list len 22 != 23 |
| 267 | P11 | pagination | GET /api/collections/posts/records?perPage=501&sort=%2Btitle | items=22 total=22 perPage=501 | items=23 total=23 perPage=500 | DIFF — .items: list len 22 != 23 |
| 268 | P12 | pagination | GET /api/collections/posts/records?page=2&perPage=3&skipTotal=true&sort=%2Btitle | items=3 total=-1 perPage=3 | items=3 total=-1 perPage=3 | DIFF — .items[1].id: 'uto6bonirborp7f' != '<pDelta>' |
| 269 | Q07 | fields | GET /api/collections/posts/records?perPage=3&sort=%2Btitle&fields=expand | items=3 total=22 perPage=3 | items=3 total=23 perPage=3 | DIFF — .totalItems: 22 != 23 |
| 270 | E11 | expand | GET /api/collections/posts/records?perPage=3&sort=%2Btitle&expand=nosuchrelation | items=3 total=22 perPage=3 | items=3 total=23 perPage=3 | DIFF — .totalItems: 22 != 23 |
| 271 | X24 | errors | OPTIONS /api/collections/posts/records | <empty> | <empty> | PASS |
| 272 | X25 | errors | POST /api/collections/posts | 404: The requested resource wasn't found. | 404: The requested resource wasn't found. | PASS |
| 273 | X26 | errors | PATCH /api/collections/posts/records/te1zb3illxnw6d4 | 400: Something went wrong while processing your request. | 400: Failed to load the submitted data due to invalid formatting. | DIFF — .message: 'Something went wrong while processing your request.' != 'Failed to load the sub |
| 274 | X27 | errors | GET /api/collections/posttitles2/records?perPage=3&filter=title~%22a%22 | items=3 total=8 perPage=3 | items=3 total=9 perPage=3 | DIFF — .items[0].id: '<pAlpha>' != '<pZeta>' |
| 275 | E12 | expand | GET /api/collections/posts/records/te1zb3illxnw6d4?expand=comments_via_post | record Alpha2 | record Alpha2 | DIFF — .expand: missing in rust |
| 276 | X28 | errors | GET /api/collections/posttitles2/records?perPage=5&sort=%2Btitle&filter=title~%22a%22 | items=5 total=8 perPage=5 | items=5 total=9 perPage=5 | DIFF — .items[4].id: 'd2692ee3butnuix' != 'q670mc2oj6cj9mz' |
| 277 | L33 | rules | PATCH /api/collections/posts | base posts fields=13 | base posts fields=13 | DIFF — .fields[8].mimeTypes: type list != NoneType |
| 278 | L34 | rules | GET /api/collections/posts/records?perPage=5 | 403: Only superusers can perform this action. | 403: Only superusers can perform this action. | PASS |
| 279 | L35 | rules | PATCH /api/collections/posts | base posts fields=13 | base posts fields=13 | DIFF — .fields[8].mimeTypes: type list != NoneType |
| 280 | L36 | rules | POST /api/collections/posts/records | 403: Only superusers can perform this action. | 403: Only superusers can perform this action. | PASS |
| 281 | L37 | rules | PATCH /api/collections/posts | base posts fields=13 | base posts fields=13 | DIFF — .fields[8].mimeTypes: type list != NoneType |
| 282 | L38 | rules | PATCH /api/collections/posts/records/te1zb3illxnw6d4 | 403: Only superusers can perform this action. | 403: Only superusers can perform this action. | PASS |
| 283 | L39 | rules | PATCH /api/collections/posts | base posts fields=13 | base posts fields=13 | DIFF — .fields[8].mimeTypes: type list != NoneType |
| 284 | E13 | expand | GET /api/collections/posts/records/te1zb3illxnw6d4?expand=author | record Alpha2 | record Alpha2 | PASS |
| 285 | F54 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=views%3F%3E10 | items=3 total=3 perPage=50 | items=3 total=3 perPage=50 | PASS |
| 286 | F55 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=views%3F%3C%3D11 | items=21 total=21 perPage=50 | items=22 total=22 perPage=50 | DIFF — .items: list len 21 != 22 |
| 287 | F56 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=views%3F%3C10 | items=19 total=19 perPage=50 | items=20 total=20 perPage=50 | DIFF — .items: list len 19 != 20 |
| 288 | F57 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=title%3F%21~%22alpha%22 | items=21 total=21 perPage=50 | items=22 total=22 perPage=50 | DIFF — .items: list len 21 != 22 |
| 289 | F58 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=created%20%3E%3D%20%40yearStart | items=22 total=22 perPage=50 | items=23 total=23 perPage=50 | DIFF — .items: list len 22 != 23 |
| 290 | F59 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=created%20%3C%3D%20%40tomorrow | items=22 total=22 perPage=50 | items=23 total=23 perPage=50 | DIFF — .items: list len 22 != 23 |
| 291 | C50 | collections | POST /api/collections | base nodes fields=2 | base nodes fields=2 | PASS |
| 292 | C51 | collections | PATCH /api/collections/nodes | base nodes fields=3 | base nodes fields=3 | PASS |
| 293 | C52 | collections | POST /api/collections/nodes/records | record None | record None | PASS |
| 294 | C53 | collections | POST /api/collections/nodes/records | record None | record None | PASS |
| 295 | C54 | collections | POST /api/collections/nodes/records | record None | record None | PASS |
| 296 | C55 | collections | PATCH /api/collections/nodes/records/no9dthboai476cv | record None | record None | PASS |
| 297 | E14 | expand | GET /api/collections/nodes/records?perPage=5&sort=%2Blabel&expand=parent,parent.parent,parent.parent | items=3 total=3 perPage=5 | items=3 total=3 perPage=5 | PASS |
| 298 | E15 | expand | GET /api/collections/nodes/records/i7xusuwyn3tlrg5?expand=parent.parent.parent.parent | record None | record None | PASS |
| 299 | C56 | collections | POST /api/collections | 400: Failed to create collection. | 400: Failed to create collection. | DIFF — .data.fields: missing in rust |
| 300 | C57 | collections | POST /api/collections | 400: Failed to create collection. | 400: Failed to create collection. | DIFF — .data.fields: missing in rust |
| 301 | C58 | collections | POST /api/collections | 400: Failed to create collection. | 400: Failed to create collection. | DIFF — .data.fields: missing in rust |
| 302 | C59 | collections | POST /api/collections | 400: Failed to create collection. | 400: Failed to create collection. | DIFF — .data.fields: missing in rust |
| 303 | R43 | records | POST /api/collections | base patterns fields=2 | base patterns fields=2 | PASS |
| 304 | R43b | records | POST /api/collections/patterns/records | 400: Failed to create record. | 400: Failed to create record. | PASS |
| 305 | F60 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=%40request.auth.email%3D%22user%4 | 403: Only superusers can filter by @request. | 403: Only superusers can filter by @request. | PASS |
| 306 | F61 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=%40request.auth.collectionName%3D | 403: Only superusers can filter by @request. | 403: Only superusers can filter by @request. | PASS |
| 307 | F62 | filter | GET /api/collections/posts/records?perPage=50&sort=%2Btitle&filter=secret%3D%22hidden1%22 | 400: Something went wrong while processing your request. | 400: Something went wrong while processing your request. | PASS |
| 308 | C60 | collections | GET /api/collections | items=16 total=16 perPage=30 | items=18 total=18 perPage=30 | DIFF — .order: list len 16 != 18 |
| 309 | C61 | collections | GET /api/collections?sort=name | items=16 total=16 perPage=30 | items=18 total=18 perPage=30 | DIFF — .items: list len 16 != 18 |
| 310 | C42 | collections | PUT /api/collections/import | <empty> | <empty> | PASS |
| 311 | C43 | collections | GET /api/collections | items=6 total=6 perPage=30 | items=6 total=6 perPage=30 | PASS |

---

## 3. Findings

Severity: **blocker** = a documented core behaviour is absent or incompatible; **major** = a
behavioural divergence likely to break clients or data integrity; **minor** = envelope wording,
auxiliary field or edge-case divergence.

Shared repro preamble (both servers, fresh dirs; requires `jq`):

```sh
GO=/Users/zhangjingshi/Documents/projects/ferrobase/target/oracle/pocketbase-go
RUST=/Users/zhangjingshi/Documents/projects/ferrobase/target/debug/ferrobase
BASE=/tmp/fb-repro; rm -rf $BASE; mkdir -p $BASE
$GO   superuser upsert audit@t.local 'AuditPass123!' --dir $BASE/go
$RUST superuser upsert audit@t.local 'AuditPass123!' --dir $BASE/rust
$GO   serve --dir $BASE/go   --http 127.0.0.1:28190 --migrationsDir $BASE/go-mig >$BASE/go.log 2>&1 &
$RUST serve --dir $BASE/rust --http 127.0.0.1:28191                          >$BASE/rust.log 2>&1 &
sleep 1
tok() { curl -s -X POST http://127.0.0.1:$1/api/collections/_superusers/auth-with-password \
  -H 'Content-Type: application/json' \
  -d '{"identity":"audit@t.local","password":"AuditPass123!"}' | jq -r .token; }
TG=$(tok 28190); TR=$(tok 28191)
api() { # api <port> <method> <path> [json-body]
  local T=$TG; [ "$1" = 28191 ] && T=$TR
  curl -s -X "$2" "http://127.0.0.1:$1$3" -H "Authorization: $T" \
       -H 'Content-Type: application/json' ${4:+-d "$4"}; }
# make an identical baseline on both servers
for P in 28190 28191; do
  U=$(api $P GET /api/collections/users | jq -r .id)
  api $P POST /api/collections '{"name":"posts","type":"base","fields":[
    {"name":"title","type":"text","required":true,"max":200},
    {"name":"views","type":"number"},
    {"name":"published","type":"bool"},
    {"name":"tags","type":"select","maxSelect":3,"values":["a","b","c"]},
    {"name":"note","type":"file","maxSelect":1},
    {"name":"author","type":"relation","collectionId":"'"$U"'","maxSelect":1}],
    "listRule":"","viewRule":"","createRule":"","updateRule":"","deleteRule":""}' >/dev/null
  PID=$(api $P GET /api/collections/posts | jq -r .id)
  api $P POST /api/collections '{"name":"comments","type":"base","fields":[
    {"name":"post","type":"relation","collectionId":"'"$PID"'","maxSelect":1},
    {"name":"body","type":"text"}],
    "listRule":"","viewRule":"","createRule":"","updateRule":"","deleteRule":""}' >/dev/null
  eval "POSTS_$P=$PID"
done
P_GO=$(api 28190 POST /api/collections/posts/records '{"title":"Alpha","views":10}');
P_RUST=$(api 28191 POST /api/collections/posts/records '{"title":"Alpha","views":10}');
P_GO=$(echo "$P_GO" | jq -r .id); P_RUST=$(echo "$P_RUST" | jq -r .id)
api 28190 POST /api/collections/comments/records '{"post":"'"$P_GO"'","body":"nice post"}' >/dev/null
api 28191 POST /api/collections/comments/records '{"post":"'"$P_RUST"'","body":"nice post"}' >/dev/null
```

### BLOCKERS

#### B1 — Back-relation `expand` is not implemented (all back-relation expansions silently empty)

* Go returns the related records under the `expand` key; Ferrobase returns **no `expand` key at all**
  (not even `null`/`{}`), for both list and single-record requests, while still returning HTTP 200.
* Probes: **E02, E03, E06, E08, E12** (back relation `comments_via_post`, nested
  `comments_via_post.post`, 3-level `comments_via_post.post.author`).

```sh
# Alpha has one comment; Go expands it, Ferrobase does not
api 28190 GET /api/collections/posts/records/$P_GO?expand=comments_via_post
api 28191 GET /api/collections/posts/records/$P_RUST?expand=comments_via_post
```

Go (`200`):
```json
{"id":"te1zb3illxnw6d4", …,
 "expand":{"comments_via_post":[{"body":"nice post","collectionName":"comments",
   "id":"50k4zddg9u27io6","post":"te1zb3illxnw6d4"}]}}
```
Ferrobase (`200`) — there is no `expand` member:
```json
{"author":"7ihq811wg9d5w2t","collectionId":"pbc_1125843985","collectionName":"posts",
 "content":"edited by user","created":"2026-11-30 12:41:20.431Z","id":"bedkekvxsy9u18l",
 "meta":{"k":"v"},"note":"","published":true,"secret":"hidden1","slug":"","tags":["a","b"],
 "title":"Alpha2","updated":"2026-11-30 12:41:20.466Z","views":11}
```
Independent re-verification (`verify.py`, fresh servers): `backrel_expand_present` → Go `true`,
Ferrobase `false`; Go body contained `"expand":{"vcomments_via_post":[…]}`, Ferrobase body had no
`expand` member. Forward-relation expansion (`expand=author`, and cyclic self-relations) does work
in Ferrobase (E01, E13, E14, E15), so this is specifically the back-relation resolver.

**Impact:** any client using `expand=` on a relation field that is resolved through a reverse
relation (the standard PocketBase pattern for one-to-many) receives no data and no error.

#### B2 — Rule expressions are never validated when a collection is created/updated

Go validates every rule (`listRule/viewRule/createRule/updateRule/deleteRule`) at save time and
returns `400` with `data.<rule>.code = validation_invalid_rule`; Ferrobase accepts and persists
the invalid rule (`200`). Probes: **C19, C20, L11, L16, L17** (cascades: L12, L20, L22).

```sh
api 28190 POST /api/collections '{"name":"badrule","type":"base","fields":[{"name":"x","type":"text"}],"listRule":"title = "}'
api 28191 POST /api/collections '{"name":"badrule","type":"base","fields":[{"name":"x","type":"text"}],"listRule":"title = "}'
api 28190 PATCH /api/collections/posts '{"createRule":"nosuchfield = 1"}'
api 28191 PATCH /api/collections/posts '{"createRule":"nosuchfield = 1"}'
api 28190 PATCH /api/collections/posts '{"createRule":"false"}'
api 28191 PATCH /api/collections/posts '{"createRule":"false"}'
```

Go (`400` for all four):
```json
{"data":{"listRule":{"code":"validation_invalid_rule",
  "message":"Invalid rule. Raw error: invalid or incomplete filter expression."}},
 "message":"Failed to create collection.","status":400}
```
Ferrobase (`200`, rule persisted verbatim): `"listRule":"title = "` / `"createRule":"nosuchfield = 1"`
/ `"createRule":"false"`.

Consequence (cascade): with Go the previous valid `createRule` stays in force, with Ferrobase the
newly accepted rule changes request semantics — e.g. after setting `createRule="false"`, a guest
`POST /api/collections/posts/records` returns `200` and creates the record on Go (rule had been
rejected) but `400` on Ferrobase (rule was stored and denies). Probes L12/L20/L22 are downstream
of this and are not counted as independent findings.

**Impact:** the API accepts configurations that the reference server rejects; invalid rules later
produce runtime 400/404s or silently widen/narrow access, and collection configs round-trip
between implementations differently.

#### B3 — View collections do not derive/clone fields from `viewQuery`, and do not resync on base-field changes

Go replaces the submitted field list with fields derived from the view query (cloning the source
field's options: here `title` → id `_clone_XXXX`, `max:200`, `min:1`, `required:true`). Ferrobase
keeps the submitted/default field definition (`max:0`, `min:0`, `required:false`). When the base
collection's field changes (title `max` 200 → 120), Go re-saves dependent views and the cloned
field follows (`max:120`); Ferrobase leaves the view unchanged. Probes: **C17, C17b, C36b**.

```sh
# create a view WITHOUT fields
api 28190 POST /api/collections '{"name":"v1","type":"view","viewQuery":"SELECT id, title FROM posts"}'
api 28191 POST /api/collections '{"name":"v1","type":"view","viewQuery":"SELECT id, title FROM posts"}'
# change the base field, then re-read the view
api 28190 PATCH /api/collections/posts '{"fields":[{"name":"title","type":"text","required":true,"max":120}]}'
api 28191 PATCH /api/collections/posts '{"fields":[{"name":"title","type":"text","required":true,"max":120}]}'
api 28190 GET /api/collections/v1
api 28191 GET /api/collections/v1
```

Go: `"fields":[{"name":"id",…},{"name":"title","id":"_clone_WigD","max":120,"min":1,"required":true}]`
Ferrobase: `"fields":[{"name":"id",…},{"name":"title","id":"text724990059","max":0,"min":0,"required":false}]`

Note: Ferrobase's `POST /api/collections/meta/dry-run-view` *does* derive the same fields as Go
(including the cloned `max:200, min:1, required:true` and a random `_clone_*` id, C32), so the gap
is specifically the collection create/update persistence path, not the derivation algorithm.

**Impact:** view collections expose a different schema, lose source constraints/metadata and do
not reflect later schema changes; admin/UI and typed clients see wrong field types/options.

### MAJOR

#### M1 — Records list default ordering differs when `sort` is absent

`GET /api/collections/posts/records?perPage=50` (no `sort`):
* Go: **insertion / created-ascending** order (`Alpha2`, `日本語タイトル`, `Delta`, `Unpub`, …).
* Ferrobase: **`-created` descending** order (`EmptyFileName`, `FileNeg`, `JsonFile`, …, `Alpha2`).

Probes **E10, E10b** (and cascades E04, E07, X08, X13, X27, which issue no `sort`). Independent
re-verification: `order_no_sort` → Go `["one","two","three"]`, Ferrobase `["three","two","one"]`.

```sh
api 28190 GET '/api/collections/posts/records?perPage=50'
api 28191 GET '/api/collections/posts/records?perPage=50'
```

**Impact:** default page contents and pagination boundaries differ; consumers that do not pass an
explicit `sort` get different records per page.

#### M2 — `perPage` normalisation differs (default and cap)

| request | Go | Ferrobase |
|---|---|---|
| `perPage=0` | `perPage:30`, 13 items | `perPage:1`, 1 item |
| `perPage=0` (empty DB default) | 30 | 1 |
| `perPage=1000` | `perPage:1000` | `perPage:500` |
| `perPage=1001` | `perPage:1000` (cap) | `perPage:500` |

Probes: **P03, P04, P09**. Go constants: `DefaultPerPage = 30`, `MaxPerPage = 1000`
(`tools/search/provider.go`).

```sh
api 28190 GET '/api/collections/posts/records?perPage=0'
api 28191 GET '/api/collections/posts/records?perPage=0'
api 28190 GET '/api/collections/posts/records?perPage=1001'
api 28191 GET '/api/collections/posts/records?perPage=1001'
```

**Impact:** `perPage=0` silently returns 1 row instead of 30 and reports wrong `totalPages`;
pages of 501–1000 rows are truncated to 500.

#### M3 — `expand` requested but nothing to expand: Go emits `"expand":{}`, Ferrobase omits the key

For `?expand=author` (or `?fields=expand…`), Go adds `"expand": {}` to every record with no
expansion; Ferrobase omits `expand` entirely on those records. Counts over 13 records:
Go `10 × "expand":{}` + 3 populated; Ferrobase `0 × {}` + 3 populated. Probes **Q02, Q06, E01,
E05** (same omission also affects E03/E06/E08 for records with no back-relations).

```sh
api 28190 GET '/api/collections/posts/records?perPage=2&expand=author'
api 28191 GET '/api/collections/posts/records?perPage=2&expand=author'
```

**Impact:** clients that read `record.expand` after requesting expansion must handle a missing
key; the documented v0.42.3 response shape always contains it.

#### M4 — Collection validation errors carry no per-field `data` details in Ferrobase

Go returns structured `data.<field>` errors; Ferrobase returns `"data": {}` while keeping the same
400 status. Probes **C05, C08, C34, C35, C45, C46, C56, C57, C58, C59**.

| trigger | Go `data` | Ferrobase `data` |
|---|---|---|
| duplicate name | `name: validation_collection_name_exists` | `{}` |
| unknown collection type | `type: validation_in_invalid`, `fields: validation_required` | `{}` |
| missing name / invalid name | `name: …` | `{}` |
| malformed index SQL | `indexes.0.validation_invalid_index_expression` | `{}` |
| index on unknown column | same, with SQL error | `{}` |
| text min>max, select maxSelect>values, relation without collectionId, file maxSize<0 | `fields: …` | `{}` |

```sh
api 28190 POST /api/collections '{"name":"posts","type":"base","fields":[{"name":"t","type":"text"}]}'
api 28191 POST /api/collections '{"name":"posts","type":"base","fields":[{"name":"t","type":"text"}]}'
api 28190 POST /api/collections '{"name":"badidx","type":"base","fields":[{"name":"x","type":"text"}],"indexes":["CREATE INDEX idx_bad ON badidx (nope)"]}'
api 28191 POST /api/collections '{"name":"badidx","type":"base","fields":[{"name":"x","type":"text"}],"indexes":["CREATE INDEX idx_bad ON badidx (nope)"]}'
```

Go: `{"data":{"indexes":{"0":{"code":"validation_invalid_index_expression","message":"Failed to create index idx_bad - SQL logic error: no such column: nope (1)."}}},"message":"Failed to create collection.","status":400}`
Ferrobase: `{"data":{},"message":"Failed to create collection.","status":400}`

**Impact:** form-level error rendering and programmatic validation handling cannot work against
Ferrobase; only the top-level message is available.

#### M5 — Request-body strictness diverges on several inputs (Go rejects, Ferrobase accepts and vice versa)

| probe | request | Go | Ferrobase |
|---|---|---|---|
| R41 | record JSON `{"published":"true"}` | `200`, field coerced to `true` | `400 validation_unsupported_value_type` |
| R42 | record JSON `{"note":"abc.txt"}` (file field) | `400 validation_invalid_file` (`invalidFiles`) | `200`, stores `"note":"abc.txt"` |
| X19 | `POST` JSON body with `Content-Type: text/plain` | `400 "Unsupported Content-Type."` | `200`, body parsed and record created |
| M19 | multipart file part with empty filename | `400 validation_invalid_file` | `200`, auto-generated filename stored |
| M15 | multipart `views=abc` (number) | `200`, `views` coerced to `0` | `400`, update rejected |
| X07 | `page=abc` | `400` | `200` (param ignored) |
| X12 | `perPage=abc` | `400` | `200` (param ignored) |

Examples:
```sh
api 28190 POST /api/collections/posts/records '{"title":"boolean","published":"true"}'
api 28191 POST /api/collections/posts/records '{"title":"boolean","published":"true"}'
api 28190 POST /api/collections/posts/records '{"title":"file","note":"abc.txt"}'
api 28191 POST /api/collections/posts/records '{"title":"file","note":"abc.txt"}'
curl -s -X POST http://127.0.0.1:28190/api/collections/posts/records -H "Authorization: $TG" \
  -H 'Content-Type: text/plain' -d '{"title":"plain"}'
curl -s -X POST http://127.0.0.1:28191/api/collections/posts/records -H "Authorization: $TR" \
  -H 'Content-Type: text/plain' -d '{"title":"plain"}'
# multipart: views=abc
curl -s -X PATCH http://127.0.0.1:28190/api/collections/posts/records/$P_GO \
  -H "Authorization: $TG" -F 'views=abc'
curl -s -X PATCH http://127.0.0.1:28191/api/collections/posts/records/$P_RUST \
  -H "Authorization: $TR" -F 'views=abc'
```

Verified raw outputs (`verify.py`):
`mp_number_abc` → Go `[200, 0]`, Ferrobase `[400, null]`;
`file_via_json` → Go `[400, null]`, Ferrobase `[200, "abc.txt"]`;
`textplain_json` → Go `[400, "Unsupported Content-Type."]`, Ferrobase `[200, null]`;
`empty_filename` → Go `[400, null]`, Ferrobase `[200, "…_….txt"]`.

**Impact:** silent acceptance of data the reference rejects (file names via JSON, text/plain
bodies, empty file names) and stricter rejection of inputs the reference coerces (bool strings,
multipart numeric coercion). Cross-implementation clients see 400s where the reference returns
200 and vice versa.

#### M6 — 401 responses from Ferrobase omit the security headers Go sends

Bad/empty bearer token (`GET /api/collections/posts/records` with `Authorization: Bearer …`):
Go 401 includes `X-Frame-Options: SAMEORIGIN`, `X-Content-Type-Options: nosniff`,
`X-XSS-Protection: 1; mode=block`, `Cross-Origin-Opener-Policy: same-origin`; Ferrobase 401 has
only `content-type`, `vary`, `date` (and `content-length`) — the four headers are absent.
Probes **X02, X03, X18**. (All non-401 responses compared equal on headers.)

```sh
curl -si http://127.0.0.1:28190/api/collections/posts/records -H 'Authorization: Bearer not.a.token'
curl -si http://127.0.0.1:28191/api/collections/posts/records -H 'Authorization: Bearer not.a.token'
```

Impact: header parity / security-scan expectations break on the authentication-failure path.

#### M7 — File-field options serialise as arrays in Go, `null` in Ferrobase

For any collection response containing a `file` field, Go returns `"mimeTypes":[],"thumbs":[]`;
Ferrobase returns `null` for both. Probes **C03, C09, C10, C36a** plus every collection
create/update response in L01/L13/L18/L19/L23/L26/L28/L29/L32/L33/L35/L37/L39.

```sh
api 28190 GET /api/collections/posts | jq '.fields[] | select(.name=="note") | {mimeTypes,thumbs}'
api 28191 GET /api/collections/posts | jq '.fields[] | select(.name=="note") | {mimeTypes,thumbs}'
```
Go: `{"mimeTypes":[],"thumbs":[]}` — Ferrobase: `{"mimeTypes":null,"thumbs":null}`

### MINOR

#### m1 — Relation validation error code/message differs

`POST /api/collections/posts/records {"author":"nonexistentid123"}` → both `400`, but Go:
`data.author.code = validation_missing_rel_records`, message “Failed to find all relation records
with the provided ids.”; Ferrobase: `validation_invalid_relation`, “Invalid relation value.”
Probe **R13**.

#### m2 — `id` validation error lacks `params`

Invalid record id `"ABC"` (R25): both `400 validation_invalid_id`, but Go adds
`data.id.params = {"value":"ABC"}`, Ferrobase has no `params`.

#### m3 — Select-option validation message differs

Invalid select value `["zzz"]` (R39, M10): Go message `Invalid value zzz.` with
`params.value="zzz"`; Ferrobase `Invalid value zzz` (missing trailing period) and no `params`.

#### m4 — Updating a record of a view collection: different message

`PATCH /api/collections/posttitles2/records/{id}` (C48): both `400`; Go “Unsupported collection
type.”, Ferrobase “Failed to update record.”

#### m5 — Malformed request body message differs

`POST /api/collections/posts/records` with body `{"title": ` (X26): both `400`; Go
“Something went wrong while processing your request.”, Ferrobase “Failed to load the submitted
data due to invalid formatting.” (also seen for a JSON array body).

#### m6 — `auth-methods` on a missing collection: different message

`GET /api/collections/missingcoll/auth-methods` (C13c): both `404`; Go “Missing or invalid
collection context.”, Ferrobase “Missing or invalid auth collection context.”

#### m7 — Scaffold index names differ

`GET /api/collections/meta/scaffolds` (C12): after canonicalising random index names, the bodies
are equal, but the raw index identifiers differ, e.g. Go
``CREATE UNIQUE INDEX `idx_tokenKey_putrallv9f` ON `` (`tokenKey`)`` vs Ferrobase
``CREATE UNIQUE INDEX `idx_tokenKey_pbc_4175343705` …``. Cosmetic, but it is a raw response
difference and was the only reason C12 had to be normalised.

#### m8 — Default collection list ordering differs

`GET /api/collections` with no `sort` (C01, C43, C60): Go returns collections in bootstrap /
insertion order (`_mfas`, `_otps`, `_externalAuths`, `_authOrigins`, `_superusers`, `users`,
`posts`, `comments`, …); Ferrobase returns them **sorted by name** (`_authOrigins`,
`_externalAuths`, `_mfas`, `_otps`, `_superusers`, `badrule`, `badrulefield`, `comments`, …).
With an explicit `sort=name` both agree (C61 modulo the extra collections caused by B2).

### Cascade / non-findings (explained, counted separately)

The following 23 DIFF probes are direct consequences of the findings above, not independent
divergences: **L12, L20, L22** (B2 changes which records exist / which rule is in force);
**M16, M17** (M15 coerced `views` to 0 on Go); **E04, E07, X08, X13, X27** (no `sort` → M1 ordering);
**F52, F53, P11, P12, Q07, E11, X28, F55, F56, F57, F58, F59** (record/collection counts differ
because B2/M5 create or reject different records); **C61** (collection count differs because B2
persisted `badrule`/`badrulefield` only on Ferrobase).

Two probes need a caveat rather than a verdict: **C14** (`PUT /api/collections/import?dryRun=true`)
— v0.42.3 has **no `dryRun` parameter** on collection import (checked in `apis/collection_import.go`);
the query param is ignored by both servers and the collection is actually created (`204` on both,
verified: `vdry` present afterwards on both). Both implementations therefore agree, but an audit
that treats `?dryRun=true` as exercising a dry run would be asserting nothing. Actual dry-run
behaviour is only exposed by `POST /api/collections/meta/dry-run-view`, which was probed
separately (C32/C33) and matches. One probe was nondeterministic and is excluded: **S09** (`sort=-created`). Records created within
the same millisecond make the tie-break observable; one run differed, the next matched. The
tie-break order for identical `created` values is therefore **unverified** rather than a finding.

---

## 4. Test-integrity observations

1. **No self-confirming evidence.** The repo’s compat cases, goldens, `docs/generated` status
   matrix and README claims were not read as expectations and not used as evidence; all
   conclusions come from byte-level responses of the two live binaries on fresh databases.
2. **Fresh state + dynamic ports.** Every run deletes both data dirs and both migration dirs,
   bootstraps a superuser with each binary’s own CLI, and allocates free ports at runtime.
   During the audit several other PocketBase/Ferrobase servers were listening on the obvious
   fixed ports (18090/18091, 29090/29091, …); a naive harness would have probed another lane’s
   server and reported fabricated parity. This is why ports are dynamic and each child process
   is liveness-checked after `/api/health`.
3. **Go auto-migration poisoning (observed once, fixed).** With `--automigrate` enabled and a
   shared migrations directory, Go wrote `.js` migrations from API-created collections and then
   re-applied them on the *next* fresh data dir, failing on the missing relation target. The
   harness now gives Go its own throw-away `--migrationsDir`; Ferrobase rejects that flag
   (documented difference, not counted as a finding because auto-migration is out of this
   module’s scope). Any audit that reuses data dirs/migration dirs will see phantom failures.
4. **Normalisation could hide id/timestamp fidelity — checked.** Record/token/timestamp/file-name
   randomness is canonicalised; collection ids and field ids are *not* canonicalised and were
   verified identical between the two implementations (`posts` = `pbc_1125843985`,
   `title` = `text724990059`, `_pb_users_auth_`), except Go’s `_clone_<4>` view field ids which
   are random per save (canonicalised here; the real difference is the cloned field options, B3).
   A test returning the *wrong record id* would still be caught because each record’s own
   id/token is substituted with a distinct placeholder.
5. **Cascade accounting.** 90 raw DIFFs − 23 cascades = 67 independent mismatches. (S09, the
   same-millisecond `sort=-created` tie case, differed in one earlier run and matched in the
   final run; it is treated as inconclusive, not counted either way.) Without this decomposition the headline (29 %) overstates the defect surface; the
   17 distinct findings are the actionable unit.
6. **Zero-result probes.** Some filter probes legitimately return `0` on both sides
   (`tags="a"`, `tags?="a"`, `views="10"`, `@request.body.*` on GET, `@request.context`,
   `@request.auth.email` for a superuser token). They are real parity evidence but
   low-information; they were supplemented with non-empty probes
   (`@request.query`, headers, unicode, joins, ownership rules, user tokens).
7. **Multi-value operator quirk is shared.** On both servers, `tags?="a"` and `rel?="<id>"`
   return no rows for multi-value select/relation fields while `~`/`?~` match; this is recorded
   as parity, not a defect.
8. **Rules were mutated mid-suite and explicitly restored.** L01–L39 change `list/view/create/
   update/delete` rules (including `null`), and every mutation is followed by a restore before
   the multipart/file section; guest/user/superuser tokens are exercised explicitly. A harness
   that relies on the superuser token for everything (as the default client does) would miss the
   entire rule surface — this is a common way parity suites hide differences.
9. **Batch API is disabled by default** in v0.42.3 (`settings.batch.enabled=false`); the harness
   enables it with `PATCH /api/settings` (both accept) and then probes batch. Without enabling,
   every batch probe returns the same `403 “Batch requests are not allowed.”` and looks like
   parity (this is what a naive suite would assert).
10. **Candidate is a debug build**, Go oracle is a release binary; no performance/timing claims
    are made. `--dev=true` was not used (it changes logging, and would interleave logs with
    responses).
11. **Independent re-verification** of 18 representative behaviours was done on a *second* fresh
    server pair (`verify.py`) and reproduced every quoted blocker/major finding, so results are
    not an artefact of a single run or of probe ordering.
12. **Not covered by this module:** hooks/extensions, realtime, files storage backends, settings
    beyond `batch.enabled`, auth flows/OTP/OAuth2/MFA, rate limits, backups, S3, logs — they are
    out of the assigned scope and were only touched where needed to construct record tests.

---

## 5. Score

Harsh score, this module only (records + collections + query). Scoring penalises divergence
from the Go v0.42.3 oracle whether or not the behaviour is documented upstream; missing
back-relation expansion and missing rule validation are treated as blockers.

**Overall: 58 / 100.**

| Subarea | Score | Confidence | Rationale |
|---|---|---|---|
| Records CRUD (list/view/create/update/delete, explicit id, ownership) | 86 | high | Core paths, partial updates, explicit ids and 404/403 semantics match; strictness divergences (M5) and default order (M1) pull it down. |
| Batch API | 92 | medium | Disabled-by-default message, mixed/atomic/malformed/over-limit requests all match; only 8 probes, no per-request auth/multipart batch bodies. |
| Import / dry-run / scaffolds / auth-methods | 82 | medium | Import `PUT`, invalid payload, `deleteMissing` (verified: user collections removed on both) match; note v0.42.3 import has no `dryRun` flag;  `dry-run-view` and auth-methods match except wording; scaffold index names differ (m7); view-field derivation (B3) affects view collections created this way. |
| Filter DSL | 93 | high | All operators (`= != > >= < <= ~ !~ ?= ?!= ?> ?>= ?< ?<= ?~ ?!~`), `&&`/`||`/parentheses, relation joins, `@collection.*`, `@request.auth/body/method/headers/query/context`, time macros, hidden/null/empty/unicode/quoting/malformed inputs match; cascaded count diffs only. |
| Sort | 70 | high | Multi-field, dotted relation/JSON, `@random`, `@rowid`, `-@rowid`, unknown-field 400 all match; default order with no `sort` diverges (M1). |
| Pagination | 55 | high | `page`, `skipTotal`, page=0/-1/beyond-range match; `perPage` default/cap diverge (M2); non-numeric `page`/`perPage` accepted instead of 400 (M5). |
| `fields` | 86 | high | Field selection, `*`, unknown fields, nested `expand.…` selection match; empty-expand shape differs (M3). |
| `expand` | 30 | high | Forward relations and cyclic self-relations work; **back-relations are entirely absent** (B1) and the empty `expand` member is missing (M3) — the single largest functional gap. |
| Rules | 55 | high | Runtime evaluation for guest/user/superuser (list/view/create/update/delete, `null` rules, 403/404/400 branches) matches; save-time rule validation is absent (B2), which also changes createRule/create-rule semantics on the wire. |
| Multipart / file modifiers | 68 | high | `field+`/`field-` for select/number/relation, file upload/replace/delete-by-name, duplicate/invalid values match; invalid number accepted as 0 (M5), empty filename accepted (M5), JSON file name accepted (M5), 401 headers (M6) and file option arrays (M7). |
| Collections schema & validation | 45 | high | Create/update/delete/rename/truncate/import/view collections, indexes, partial unique indexes, field types and required/min/max work; view field derivation absent (B3), validation `data` details absent (M4), file option arrays null (M7), collection order differs (m8). |
| Error envelopes / status / headers | 62 | high | Status codes mostly match; several `code`/`message`/`params` divergences (m1–m6) and missing security headers on 401 (M6). |

Weighted subarea mean ≈ 65.6 (weights: records CRUD 20 %, filter DSL 15 %, expand 12 %,
rules 12 %, collections schema 12 %, pagination 8 %, error envelopes 8 %, sort 5 %,
multipart 5 %, fields 3 %; batch/import folded into records/collections). A −8 penalty for the
three blockers (B1–B3) gives 57.6 ≈ **58/100**. Confidence is high for everything in this table except batch/import breadth (medium:
fewer probes, no per-request auth bodies). Unsupported or undocumented divergences count against
parity, as required.

