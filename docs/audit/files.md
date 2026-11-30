# Adversarial compatibility audit — `files`/`storage`

**Ferrobase vs PocketBase v0.42.3**

- Worktree: `/tmp/fb-audit-files`, branch `lane/audit-files` (read-only for product code; this report is the only committed artifact).
- Go oracle: `/Users/zhangjingshi/Documents/projects/pocketbase` @ `022d53e` ("feat(core): add record query hooks"); binary `/Users/zhangjingshi/Documents/projects/ferrobase/target/oracle/pocketbase-go` (reports `pocketbase-go version (untracked)`).
- Rust binary: `/Users/zhangjingshi/Documents/projects/ferrobase/target/debug/ferrobase` (`ferrobase 0.1.0`, boots with `compat="0.42.3"`).
- Method: fresh `/tmp/fba/{go,rust}` data dirs per binary, superuser `audit@test.local` / `auditpass123`, servers on `127.0.0.1:28110` (Go) and `127.0.0.1:28111` (Rust). Probes were made with raw `curl`/Python `requests` against the live binaries; responses, headers, bytes, on-disk storage trees, `.attrs` sidecars and S3 wire requests were compared directly; database state was only inspected indirectly through API responses and storage paths. Repo tests/goldens/docs were **not** used as evidence of behavior; where relevant they are critiqued separately in §6.
- S3 evidence is **partial**: both binaries were pointed at an independently written local mock S3 (`/tmp/fba/mock_s3.py`) that verifies SigV4 signatures with HMAC-SHA256, implements path-style `PUT/GET/HEAD/DELETE`, `ListObjectsV2`, and the multipart initiate/upload/complete/abort flow. No MinIO was used; no real AWS was used. That validates request construction and the upload state machine, not AWS-specific headers/retry semantics.

Probe checks: **106** (grouped as rows below; well above the 25-probe target) covering file lifecycle, delivery semantics, storage layout, view-file resolution, S3 and static/CORS. Percentages below are compatibility scores, not test coverage.

---

## 1. Executive summary

| ID | Severity | Finding |
|---|---|---|
| B1 | **Blocker** | View-collection file downloads always return `404` in Ferrobase: `FindRecordByViewFile` is not implemented end-to-end. PocketBase serves the original base-collection bytes. |
| M1 | **Major** | Ferrobase rejects `application/x-www-form-urlencoded` bodies on record create/update and auth endpoints. PocketBase accepts them (documented SDK/HTML-form path). |
| M2 | **Major** | Zero-byte uploads are rejected (`400 Failed to upload file.`); PocketBase accepts them. |
| M3 | **Major** | Ferrobase accepts arbitrary non-existent file names submitted as JSON (`{"gallery":["ghost.png"]}`) and stores a dangling reference; PocketBase rejects with `validation_invalid_file`. |
| M4 | **Major** | Upload validation errors collapse to `{"data":{},"message":"Failed to upload file."}` for MIME/size failures; PocketBase returns per-field `code`/`message`/`params`. |
| M5 | **Major** | Multiple new files submitted to a single-value file field (two plain `doc` parts or two `doc+` parts, on create or update) leave the discarded upload on disk/S3 in Ferrobase. PocketBase deletes it. Unbounded storage leak. |
| M6 | **Major** | Default static `pb_public` location differs: PocketBase serves the directory next to the executable; Ferrobase serves `<data-dir>/pb_public` unless `--publicDir` is supplied. A stock PocketBase deployment returns 404 for its static site under Ferrobase. |
| m1 | Minor | `.attrs` sidecars omit PocketBase's `md5` and empty `user.*` keys; text files record `text/plain` instead of `text/plain; charset=utf-8`. |
| m2 | Minor | Record deletion leaves the empty `storage/<collection>/<record>/` directory in PocketBase; Ferrobase removes it. |
| m3 | Minor | S3 has no retry in PocketBase's custom client; Ferrobase retries transient 5xx 4 times. Ferrobase succeeds in cases where the oracle fails (divergence, arguably an improvement). |
| m4 | Minor | S3 object `Content-Type` for text is `text/plain` in Ferrobase vs `text/plain; charset=utf-8` in PocketBase; served HTTP header is identical. |
| m5 | Minor | S3 wire differences: Rust sends `?uploads=`, Go `?uploads`; Rust issues an extra `HEAD` before uploads; Go deletes a directory-marker key that Rust skips; Go's S3 upload error text includes `[key: …]`. |
| m6 | Minor | Static files: Ferrobase ignores `If-Match` and `If-Unmodified-Since` (200 instead of 412) and adds `Content-Length: 0` on static `304` HEAD. `/api/files` handles both preconditions correctly. |
| m7 | Minor | Thumbnail bytes differ (Go 440 B vs Rust 695 B for the same 100×100 PNG; 707 vs 1189 for 150×150), but pixels are visually equivalent (mean abs diff 0.32/255, max 93 on 0.7% of pixels). |
| m8 | Minor | View-collection creation from `SELECT *` is accepted by Ferrobase but rejected by PocketBase, which requires explicit field inference. Adjacent to B1. |

Also observed, **out of scope / escalate to DB lane**: PocketBase cannot boot on a Ferrobase-created data dir (`failed to apply migration 1640988000_init.go: _params exec error: SQL logic error: table _params already exists`), while Ferrobase opens a PocketBase data dir and serves its files correctly. That is a data-dir/migrations incompatibility, not a files/storage bug, but it blocks rollback.

---

## 2. Subarea scores

| Subarea | Score | Basis |
|---|---:|---|
| Multipart create/update, `field+`/`field-`, `maxSelect`, cleanup | **68** | Core flows and modifiers work incl. repeated multipart keys; empty files, dangling names, error contract and one orphan path fail. |
| `/api/files` delivery: GET/HEAD/Range/`If-*`, content type/disposition, thumbs, protected files/tokens | **94** | Byte/header parity on all 30+ delivery probes except thumbnail encoder differences; 304/412/206/416 all match. |
| On-disk storage layout + `.attrs` sidecars | **82** | Paths/names/modes exact; `.attrs` content and record-dir deletion differ. |
| View-collection file resolution (`FindRecordByViewFile`) | **0** | All view-file downloads 404. |
| S3: SigV4, settings test, multipart >6 MiB, retries (mock) | **86** | Valid signatures and identical multipart thresholds/abort/cleanup; retry and metadata differences; mock-only evidence. |
| CORS + static public files overlap | **82** | CORS exact; static semantics match except default dir and two preconditions. |

**Overall compatibility confidence: 73/100** (files/storage as a drop-in PocketBase surface). **Audit evidence confidence: 95/100** — every finding was reproduced live against both binaries except the explicitly marked S3 mock items; the 5-point deduction is for the mock-S3-only portion and for not testing real AWS/MinIO.

---

## 3. Environment and minimal setup

```bash
GO=/Users/zhangjingshi/Documents/projects/ferrobase/target/oracle/pocketbase-go
RS=/Users/zhangjingshi/Documents/projects/ferrobase/target/debug/ferrobase
rm -rf /tmp/fba-repro && mkdir -p /tmp/fba-repro/{go,rs}
$GO superuser upsert audit@test.local auditpass123 --dir /tmp/fba-repro/go
$RS superuser upsert audit@test.local auditpass123 --dir /tmp/fba-repro/rs
$GO serve --http=127.0.0.1:28110 --dir=/tmp/fba-repro/go &
$RS serve --http=127.0.0.1:28111 --dir=/tmp/fba-repro/rs &
```

Collections used throughout (identical JSON to both `/api/collections` endpoints, superuser bearer token):

```json
{"name":"posts","type":"base",
 "fields":[
   {"name":"title","type":"text"},
   {"name":"doc","type":"file","maxSelect":1,"maxSize":5242880,"mimeTypes":["image/png","image/jpeg"]},
   {"name":"gallery","type":"file","maxSelect":3,"maxSize":5242880,"thumbs":["100x100","150x150"]},
   {"name":"secret","type":"file","maxSelect":1,"protected":true},
   {"name":"any","type":"file","maxSelect":1}],
 "listRule":"","viewRule":"","createRule":"","updateRule":"","deleteRule":""}

{"name":"viewposts","type":"view",
 "viewQuery":"SELECT id, title, doc, gallery, any FROM posts","listRule":"","viewRule":""}

{"name":"protpub","type":"base","fields":[{"name":"title","type":"text"},{"name":"secret","type":"file","maxSelect":1,"protected":true}],
 "listRule":"","viewRule":"","createRule":"","updateRule":"","deleteRule":""}

{"name":"protpriv","type":"base","fields":[{"name":"title","type":"text"},{"name":"secret","type":"file","maxSelect":1,"protected":true}],
 "listRule":null,"viewRule":null,"createRule":null,"updateRule":null,"deleteRule":null}
```

Auth helper:

```bash
TOK_GO=$(curl -s -X POST http://127.0.0.1:28110/api/collections/_superusers/auth-with-password \
  -H 'Content-Type: application/json' -d '{"identity":"audit@test.local","password":"auditpass123"}' | jq -r .token)
TOK_RS=$(curl -s -X POST http://127.0.0.1:28111/api/collections/_superusers/auth-with-password \
  -H 'Content-Type: application/json' -d '{"identity":"audit@test.local","password":"auditpass123"}' | jq -r .token)
```

Baseline multipart create (both 200, same shape):

```bash
curl -s -X POST http://127.0.0.1:28110/api/collections/posts/records \
  -H "Authorization: Bearer $TOK_GO" \
  -F title=first -F 'doc=@test.png;type=image/png' \
  -F 'gallery=@test.png;type=image/png' -F 'gallery=@test.jpg;type=image/jpeg' \
  -F 'secret=@test.png;type=image/png' -F 'any=@test.txt;type=text/plain'
```

Both return generated names of the form `<base>_<10 chars>.<ext>` and write the same tree (see §4.4).

---

## 4. Probe matrix

Legend: `Go` / `Rust` are observed live results. “match” means status, relevant headers and body bytes (or normalized JSON) matched. File names/record IDs are server-generated and were compared structurally, not literally.

### 4.1 Multipart lifecycle, validation, modifiers

| # | Probe | Go | Rust | Verdict |
|---|---|---|---|---|
| F1 | Multipart create with single+multi+gallery+protected+unrestricted fields | 200, all names assigned | 200, same | match |
| F2 | Storage tree after F1 | `storage/<cid>/<rid>/<name>` + `.attrs` | same | match |
| F3 | `.attrs` bytes | `{"user.cache_control":"",...,"user.content_type":"image/png","user.metadata":{"original-filename":"pic.png"},"md5":"…"}` | `{"user.content_type":"image/png","user.metadata":{"original-filename":"pic.png"}}` | **diff m1** |
| F4 | 4 files to `gallery` (`maxSelect:3`) | 400 `validation_too_many_files` + `params.maxSelect` | 400 same code/message, no `params` | minor |
| F5 | Wrong MIME for `doc` | 400 `data.doc.code=validation_invalid_mime_type`, message includes generated name/type list | 400 `data:{}` `"Failed to upload file."` | **M4** |
| F6 | 6 MiB file into 5 MiB field | 400 `validation_file_size_limit` + params | 400 `data:{}` `"Failed to upload file."` | **M4** |
| F7 | Zero-byte file into `any` | 200, later GET 200 `text/plain`, 0 bytes | 400 `"Failed to upload file."` | **M2** |
| F8 | Two parts under `doc` (`maxSelect:1`) | 200; one file kept, first deleted | 200; last kept, **first orphaned on disk** | **M5** |
| F9 | Filename sanitization (`weird "name"`, unicode, `+&`, `..%2f`, 240 chars) | same sanitized base/extension, 10-char random suffix | same pattern, suffix differs | match |
| F10 | Replace single file via update | old file+attrs removed, new present | same | match |
| F11 | `gallery+` append one | 200, 3 entries, file stored | 200, 3 entries | match |
| F12 | `gallery+` append two (over max) | 400, no new files stored | 400, no new files stored | match |
| F13 | `gallery-` repeated multipart keys remove 2 | 200, both removed from disk | 200, both removed | match |
| F14 | `gallery-` with JSON-array string | 200, both removed | 200, both removed | match |
| F15 | `gallery-` via urlencoded body | 200 | 400 `"Failed to load the submitted data due to invalid formatting."` | **M1** |
| F16 | JSON subset replace `{"gallery":[one]}` | 200, dropped file deleted | 200, dropped file deleted | match |
| F17 | JSON empty `{"gallery":[]}` | 200, all deleted | 200, all deleted | match |
| F18 | JSON ghost name `{"gallery":["ghost.png"]}` | 400 `validation_invalid_file` + `params.invalidFiles` | 200, stores `ghost.png` | **M3** |
| F19 | `+gallery` prepend | 200, new first | 200, new first | match |
| F20 | Two `doc+` parts on empty single field | 200, only last file kept; first deleted | 200, last in record, **both files on disk** | **M5** |
| F21 | Record delete | 204; files/attrs/thumbs removed; **empty record dir remains** | 204; record dir removed | **m2** |
| F22 | Thumb then replace file | old file + `thumbs_<name>/` removed | same | match |
| F23 | Validate failure after upload (over-max append) | no new files/orphans | no new files/orphans | match |

### 4.2 `/api/files` delivery semantics

| # | Probe | Go | Rust | Verdict |
|---|---|---|---|---|
| D1 | GET image | 200, `image/png`, `inline; filename="…"`, CSP, 30-day cache, no ETag, `Accept-Ranges: bytes` | identical | match |
| D2 | HEAD | full metadata, empty body | identical | match |
| D3 | `Range: bytes=0-99` | 206, `bytes 0-99/2839` | identical | match |
| D4 | `Range: bytes=-50` | 206, `bytes 2789-2838/2839` | identical | match |
| D5 | Unsatisfiable range | 416, `bytes */2839`, body `invalid range: failed to overlap\n` | identical | match |
| D6 | Multi-range | 206 `multipart/byteranges`, same length | 206, boundary differs | match (boundary volatile) |
| D7 | `If-Modified-Since` = Last-Modified | 304, keeps Last-Modified/Cache-Control/Vary, no CT/CL | identical | match |
| D8 | `If-None-Match: "x"` / `*` | 200 / 304 | identical | match |
| D9 | `If-Match: "x"` | 412, empty body | identical | match |
| D10 | `If-Unmodified-Since` old | 412 | identical | match |
| D11 | `If-Range` old / current | 200 full / 206 | identical | match |
| D12 | `?download=1` / `true` / `0` | attachment / attachment / inline | identical | match |
| D13 | Text file | `text/plain; charset=utf-8`, `attachment` | identical | match |
| D14 | PNG bytes named `.txt` | `image/png`, `inline` (content sniffing) | identical | match |
| D15 | SVG / HTML / fake PNG | `image/svg+xml` attachment / `text/html` attachment / `text/plain` | identical | match |
| D16 | `?thumb=100x100` | 200, 440 B, `100x100_<name>`, path `thumbs_<name>/100x100_<name>` | 200, 695 B, same path/disposition | **m7** |
| D17 | `?thumb=150x150` | 200, 707 B | 200, 1189 B | **m7** |
| D18 | `?thumb=999x999` / `?thumb=abc` | 200 original bytes | 200 original bytes | match |
| D19 | `?thumb=100x100` on text | 200 original, attachment | identical | match |
| D20 | `?thumb=100x100` on field with no `thumbs` | 200 generated default thumb | identical | match |
| D21 | Thumb + unsatisfiable range | 416 `bytes */440` | 416 `bytes */695` | match (sizes differ) |
| D22 | Protected file, public `viewRule`, no token | 200 | 200 | match |
| D23 | Protected file, private `viewRule`, no token | 404 generic JSON | identical | match |
| D24 | Protected file, private `viewRule`, file token | 200 | 200 | match |
| D25 | Protected file, rule `title='pub'`, user file token | pub 200 / priv 404 | pub 200 / priv 404 | match |
| D26 | Auth token (not file token) in `?token=` | 404 | 404 | match |
| D27 | `POST /api/files/token` | 200 `{"token":"…"}`; claims `{id,type:"file",collectionId,exp}`; TTL 180 s | same claims/TTL (JSON key order differs) | match |
| D28 | File token unauthorized | 401 identical envelope | identical | match |
| D29 | GET/HEAD `/api/files/token` (with `pb_public` present) | 200 static index (catch-all) | 404 `"File not found."` | minor routing diff |
| D30 | `/api/files/posts/<id>/` (empty filename, with `pb_public` present) | static catch-all 200 | 404 | minor routing diff |
| D31 | collection id instead of name in path | 200 | 200 | match |
| D32 | POST/PUT on file route | 404 generic | 404 generic | match |
| D33 | OPTIONS on file route | 204 | 204 | match |

### 4.3 View-collection file resolution (scope-critical)

| # | Probe | Go | Rust | Verdict |
|---|---|---|---|---|
| V1 | `GET /api/files/viewposts/<view record id>/<doc>` | **200, original bytes (sha 914635…), Last-Modified of base file** | **404** `{"data":{},"message":"The requested resource wasn't found.","status":404}` | **B1** |
| V2 | Same for multi-value `gallery` file | 200 original bytes | 404 | **B1** |
| V3 | Same for text file (`any`) | 200 `text/plain`, attachment | 404 | **B1** |
| V4 | Same with `?thumb=100x100` | 200 thumb (base `thumbs_…` path) | 404 | **B1** |
| V5 | HEAD on view file | 200 with base `Content-Length` | 404 (CL 73) | **B1** |
| V6 | Missing filename / bad record / bad collection | 404 generic | 404 generic | match |
| V7 | Create view with `SELECT *` | 400 `fields`/`viewQuery` validation | 200 (auto fields) | **m8** |

Repro for B1 (after the setup above and one `posts` record containing `doc`):

```bash
for P in 28110 28111; do
  T=$([ $P = 28110 ] && echo "$TOK_GO" || echo "$TOK_RS")
  VID=$(curl -s "http://127.0.0.1:$P/api/collections/viewposts/records" -H "Authorization: Bearer $T" | jq -r '.items[0].id')
  FN=$(curl -s "http://127.0.0.1:$P/api/collections/viewposts/records" -H "Authorization: Bearer $T" | jq -r '.items[0].doc')
  curl -s -o /tmp/v.$$ -w "$P view GET -> %{http_code} %{size_download}\n" "http://127.0.0.1:$P/api/files/viewposts/$VID/$FN"
done
# Go:   28110 view GET -> 200 2839
# Rust: 28111 view GET -> 404 73
```

The Ferrobase source states the gap explicitly: `crates/ferrobase-files/src/lib.rs:104` — “View-collection file fallback (`FindRecordByViewFile`) is not part of this crate because it needs collection metadata”; `crates/ferrobase-api/src/files.rs` has no view branch, while Go does so at `apis/file.go:138-146` + `core/view.go:202-254`. This is a functional hole, not a header-byte nuance.

### 4.4 Storage layout / metadata

| # | Probe | Go | Rust | Verdict |
|---|---|---|---|---|
| S1 | Record file path | `storage/<collectionId>/<recordId>/<filename>` | identical | match |
| S2 | Thumb path | `storage/<cid>/<rid>/thumbs_<filename>/<WxH>_<filename>` | identical | match |
| S3 | File/dir mode | `-rw-r--r--` | same | match |
| S4 | `.attrs` naming | `<file>.attrs` | same | match |
| S5 | `.attrs` image bytes | 220–222 B incl. `md5` + empty `user.*` | 79–81 B, content-type + original-filename only | **m1** |
| S6 | `.attrs` text content type | `text/plain; charset=utf-8` | `text/plain` | **m1** |
| S7 | Thumb `.attrs` | full attrs with `md5` | `{"user.content_type":"image/png"}` | **m1** |
| S8 | Delete record | empty record dir remains | dir removed | **m2** |
| S9 | Deleting/replacing file | removes file + `.attrs` + thumbs dir | same | match |
| S10 | Files still served after S3 enabled→disabled | yes | yes | match |
| S11 | Local `types.d.ts` / `auxiliary.db` data-dir files | `types.d.ts` at boot, `auxiliary.db` | no `types.d.ts`; `auxiliary.db` created lazily | info |

### 4.5 S3 (local mock — partial evidence)

All requests were path-style against `http://127.0.0.1:29000`, region `us-east-1`, access key `auditkey`, secret `auditsecret`, buckets `audit-go` / `audit-rs`. The mock independently recomputed the SigV4 canonical request/signature and **both binaries produced valid signatures on every request** (including query strings, `UNSIGNED-PAYLOAD`, `x-amz-meta-original-filename`).

| # | Probe | Go | Rust | Verdict |
|---|---|---|---|---|
| A1 | PATCH `/api/settings` with S3 config | 200, secret redacted on GET | 200, same | match |
| A2 | `POST /api/settings/test/s3` (`storage`) | 204; PUT `pb_settings_test_x/test.txt` (`test`, `text/plain; charset=utf-8`), list prefix, DELETE | 204; same sequence | match |
| A3 | SigV4 validity | valid | valid | match |
| A4 | Small upload | one `PUT <cid>/<rid>/<file>`, `Content-Type`, `x-amz-meta-original-filename` | same (extra HEAD first) | match |
| A5 | GET/HEAD/Range/download of S3 object | 200/206, full-object GET (no Range header to S3), identical headers/bytes | same | match |
| A6 | S3 thumbnail | HEAD/GET original, PUT thumb under `thumbs_<file>/<size>_<file>`, GET thumb | same; thumb bytes differ | match (m7) |
| A7 | 5 MiB upload | single PUT | single PUT | match |
| A8 | 6/7/13 MiB upload | multipart: initiate, 6 MiB parts (+ last), complete | identical thresholds/part sizes | match |
| A9 | 7 MiB round-trip | GET sha `b33e9b00…` == input | same | match |
| A10 | Part failure (5 injected 500s) | no retry; abort `DELETE ?uploadId`; list+delete cleanup; 400 | 4 part attempts (3 retries); abort; 400 | **m3** |
| A11 | Single PUT transient 500 (2 failures queued) | 1 PUT → rollback list/delete → 400 | 2 PUTs → 200 (succeeds) | **m3** |
| A12 | Record delete | list prefix, DELETE object, DELETE directory marker | list prefix, DELETE object only | **m5** |
| A13 | Text object `Content-Type` | `text/plain; charset=utf-8` | `text/plain` (served header still adds charset) | **m4** |
| A14 | Bad secret (`403 SignatureDoesNotMatch`) | message includes `[key: pb_settings_test_…/test.txt]` + raw XML | same without key prefix | minor |
| A15 | Disabled S3 test | 400 `S3 storage filesystem is not enabled.` | identical | match |
| A16 | Invalid S3 config / invalid `filesystem` | per-field `validation_required` / `validation_in_invalid` | identical | match |
| A17 | `?uploads` vs `?uploads=` | `?uploads` | `?uploads=` | **m5** |
| A18 | S3 records leave local `storage/` empty | yes | yes | match |

Caveat: A1–A18 are **partial evidence**. The mock does not implement AWS ACLs, region redirects, checksums, real multipart XML ordering constraints, or real network failure modes; it does validate the signature and the request sequence. No MinIO/AWS live comparison was possible in this environment.

### 4.6 CORS and static public files

| # | Probe | Go | Rust | Verdict |
|---|---|---|---|---|
| C1 | Default CORS (`*`) on file GET/preflight | `ACAO: *`, `Vary: Origin`, methods/headers echo | identical | match |
| C2 | `--origins https://allowed.example` file GET | echo allowed origin | identical | match |
| C3 | Same with evil origin | no `ACAO` | identical | match |
| C4 | Configured preflight allowed/evil | 204 + ACAO / 204 no ACAO | identical | match |
| C5 | Static file GET/HEAD/JSON/CSS/JS/noext/dotfile | correct MIME, `Accept-Ranges`, Last-Modified, `X-Frame-Options: SAMEORIGIN` | identical | match |
| C6 | `/` index, `/sub/`, `/sub` 301, `/sub/index.html` 301, `/index.html` 301 | match | match | match |
| C7 | SPA fallback for missing path/asset | 200 root `index.html` | 200 root `index.html` | match |
| C8 | Static Range / If-None-Match / If-Modified-Since | 206 / 304 / 304 | 206 / 304 / 304 | match |
| C9 | Static `If-Match` mismatch | **412** | **200 full body** | **m6** |
| C10 | Static `If-Unmodified-Since` old | **412** | **200 full body** | **m6** |
| C11 | Static `304` HEAD | no `Content-Length` | `Content-Length: 0` | minor |
| C12 | Static CORS with configured origin | echo | identical | match |
| C13 | Default `pb_public` location (no `--publicDir`) | serves next to executable; data-dir copy → **404** | serves `<data-dir>/pb_public` → **200** | **M6** |
| C14 | Encoded traversal `/%2e%2e/...` | SPA fallback (safe) | SPA fallback (safe) | match |

---

## 5. Detailed repros for the top findings

### B1 — view-collection files 404

See §4.3. Ferrobase’s view record JSON even advertises the file names, so clients construct the same `/api/files/<viewCollection>/<id>/<name>` URL PocketBase uses and get a 404. Any app that uses view collections to expose storage-backed records (the documented PocketBase pattern) loses all file access on Ferrobase.

### M1 — urlencoded record bodies rejected

```bash
# create
curl -s -o /tmp/r1 -w '%{http_code}\n' -X POST \
  http://127.0.0.1:28110/api/collections/posts/records \
  -H "Authorization: Bearer $TOK_GO" -H 'Content-Type: application/x-www-form-urlencoded' \
  --data 'title=formcreate'
curl -s -o /tmp/r2 -w '%{http_code}\n' -X POST \
  http://127.0.0.1:28111/api/collections/posts/records \
  -H "Authorization: Bearer $TOK_RS" -H 'Content-Type: application/x-www-form-urlencoded' \
  --data 'title=formcreate'
# Go 200 {"any":"",...,"title":"formcreate"}
# Rust 400 {"data":{},"message":"Failed to load the submitted data due to invalid formatting.","status":400}

# update with file removal (documented `gallery-` form path)
curl -s -X PATCH http://127.0.0.1:28111/api/collections/posts/records/$RID \
  -H "Authorization: Bearer $TOK_RS" \
  --data-urlencode 'title=x' --data-urlencode 'gallery-='"$GALLERY_FILE"
# Rust 400, file unchanged

# auth
curl -s -X POST http://127.0.0.1:28111/api/collections/members/auth-with-password \
  --data-urlencode 'identity=u1@example.com' --data-urlencode 'password=password123'
# Rust 400 {"data":{},"message":"An error occurred while loading the submitted data.","status":400}
```

PocketBase accepts `application/x-www-form-urlencoded` for record create/update and auth; Ferrobase’s `read_record_body` (`crates/ferrobase-api/src/records.rs:2765-2790`) treats every non-multipart body as JSON. Any HTML form or SDK/transport that defaults to urlencoded breaks. Multipart and JSON remain fine.

### M2 — zero-byte uploads rejected

```bash
: > empty.bin
curl -s -X POST http://127.0.0.1:28110/api/collections/posts/records \
  -H "Authorization: Bearer $TOK_GO" -F title=empty -F 'any=@empty.bin;type=application/octet-stream'
# Go 200, any=empty_<rand>.bin; GET → 200 text/plain 0 bytes
curl -s -X POST http://127.0.0.1:28111/api/collections/posts/records \
  -H "Authorization: Bearer $TOK_RS" -F title=empty -F 'any=@empty.bin;type=application/octet-stream'
# Rust 400 {"data":{},"message":"Failed to upload file.","status":400}
```

Ferrobase rejects by design at `crates/ferrobase-files/src/storage.rs:318-320` (`EmptyFile`). PocketBase stores zero-byte blobs. This is a real API difference for placeholder/empty attachments.

### M3 — ghost filenames accepted

```bash
RID=$(curl -s .../posts/records ... | jq -r .id)
curl -s -X PATCH http://127.0.0.1:28110/api/collections/posts/records/$RID \
  -H "Authorization: Bearer $TOK_GO" -H 'Content-Type: application/json' \
  -d '{"gallery":["ghost_does_not_exist.png"]}'
# Go 400 {"data":{"gallery":{"code":"validation_invalid_file","message":"Invalid new files: [ghost_does_not_exist.png].","params":{"invalidFiles":["ghost_does_not_exist.png"]}}},"message":"Failed to update record."}

curl -s -X PATCH http://127.0.0.1:28111/api/collections/posts/records/$RID \
  -H "Authorization: Bearer $TOK_RS" -H 'Content-Type: application/json' \
  -d '{"gallery":["ghost_does_not_exist.png"]}'
# Rust 200, gallery:["ghost_does_not_exist.png"], GET of that file later 404
```

Ferrobase’s `validate_file` (`crates/ferrobase-schema/src/value.rs:619-664`) only checks path shape; it never verifies that a submitted name is a stored upload or an existing record file. PocketBase’s `FileField` validation rejects “invalid new files” unless they were uploaded in the same request. This allows persistent dangling references and defeats cleanup assumptions.

### M4 — validation error contract collapsed

```bash
printf 'hello' > hello.txt
curl -s -X POST http://127.0.0.1:28110/api/collections/posts/records \
  -H "Authorization: Bearer $TOK_GO" -F title=x -F 'doc=@hello.txt;type=text/plain'
# Go 400:
# {"data":{"doc":{"code":"validation_invalid_mime_type",
#   "message":"\"<name>\" mime type must be one of: image/png, image/jpeg."}},
#  "message":"Failed to create record.","status":400}
curl -s -X POST http://127.0.0.1:28111/api/collections/posts/records \
  -H "Authorization: Bearer $TOK_RS" -F title=x -F 'doc=@hello.txt;type=text/plain'
# Rust 400: {"data":{},"message":"Failed to upload file.","status":400}
```

Same for oversize. `crates/ferrobase-api/src/records.rs:3201` throws a single generic `ApiError::bad_request("Failed to upload file.")` and discards the `StorageError::{MimeRejected,TooLarge}` details. The JS SDK and PocketBase admin UI surface `data.<field>.code/message`, so clients cannot show field-level errors or distinguish size vs MIME failures.

### M5 — orphan on single-value field with multiple new files

```bash
# fresh record with no doc; then (POST create or PATCH update, same result):
curl -s -X PATCH .../posts/records/$RID -H "Authorization: Bearer $TOK_RS" \
  -F 'doc+=@a.png;type=image/png' -F 'doc+=@b.png;type=image/png'
# equivalent: two plain `doc=` parts, or two `doc+=` parts on POST
# record.doc = b.png
ls storage/<cid>/$RID
# Rust: b_*.png, b_*.png.attrs, a_*.png, a_*.png.attrs   ← a.png orphaned
# Go:   b_*.png, b_*.png.attrs                           ← a.png deleted
```

`normalize_multi_value` keeps only the last value for `maxSelect:1`; the discarded new upload is only cleaned on error paths (`cleanup_uploads`) or against pre-existing files (`cleanup_replaced_files`, `crates/ferrobase-api/src/records.rs:1992-2011`), never against the current upload batch on success. Repeated updates can grow storage/S3 usage without bound.

### M6 — default static directory differs

PocketBase (oracle binary built from `examples/base`) resolves the default `--publicDir` to `../pb_public` relative to the executable (`examples/base/main.go:129-135`); Ferrobase’s `serve --help` documents and implements `<dir>/pb_public`.

```bash
mkdir -p /tmp/fba/go/pb_public /tmp/fba/rust/pb_public
echo public > /tmp/fba/go/pb_public/test.txt
echo public > /tmp/fba/rust/pb_public/test.txt
$GO serve --http=127.0.0.1:28110 --dir=/tmp/fba/go &
$RS serve --http=127.0.0.1:28111 --dir=/tmp/fba/rust &
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:28110/test.txt   # 404
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:28111/test.txt   # 200
```

Passing `--publicDir` makes both serve identically (C5–C8, C12). Still, a deployment that copies `pb_public` next to the binary will silently lose its static site when swapping in Ferrobase. This also has a security dimension: Ferrobase serves a directory inside the data dir that PocketBase does not serve by default.

### m1 — `.attrs` sidecar differences

Go image attrs (222 B):
```json
{"user.cache_control":"","user.content_disposition":"","user.content_encoding":"","user.content_language":"","user.content_type":"image/png","user.metadata":{"original-filename":"pic.png"},"md5":"67cX/HLm4VfkZ/jf0vfxpg=="}
```
Rust (81 B):
```json
{"user.content_type":"image/png","user.metadata":{"original-filename":"pic.png"}}
```
Go text attrs use `"text/plain; charset=utf-8"`; Rust uses `"text/plain"` (the served HTTP header is normalized to include charset by both). Thumb attrs: Go includes `md5`, Rust only `user.content_type`. The missing `md5` and empty `user.*` keys are tolerated by both readers; the content-type difference becomes observable if a Go instance serves a Ferrobase-written data dir (no charset in header) or through direct S3 reads (m4).

### m2 — empty record dirs

After `DELETE /api/collections/posts/records/<id>`: Go returns 204 and leaves `storage/<collection>/<record>/` as an empty directory; Ferrobase returns 204 and removes it. Both remove all files/attrs/thumbs. Low impact, but “storage layout on disk” is not byte-identical and scripts that count/inspect record dirs will differ.

### m3–m5 — S3 differences (partial evidence)

- Retries: PocketBase’s custom S3 client has no retry loop; Ferrobase retries idempotent calls up to 4 attempts. With a mock returning two 500s for the next PUT, Go failed (after rollback) while Ferrobase succeeded. With a 5xx on a multipart part, Go aborted immediately; Ferrobase uploaded part 1 four times, then aborted. Good reliability, but materially different failure/observability behavior.
- Wire: Rust `CreateMultipartUpload` uses `?uploads=`, Go `?uploads`; Rust HEADs objects before putting; Go issues an extra `DELETE` of the collection/record prefix marker; Rust’s S3 error text omits Go’s `[key: …]` prefix. All are S3-compatible, none break the API contract.
- Content type: Rust stores text objects as `text/plain` vs Go `text/plain; charset=utf-8`; the API still serves `text/plain; charset=utf-8`.

---

## 6. Test-integrity observations

These are observations about how the repo validates itself, not audit evidence.

1. **The committed compat suite does not cover the blocker or most major findings.** `tests/compat/cases/90_file_serving.json` covers full body, HEAD, range, conditional requests and protected files, but has no `?thumb=`, no view-collection file download, no zero-byte file, no ghost name, and no multi-upload-on-single-field case. `60_records_multipart.json` is one file create + one GET. `94_record_modifiers.json` covers multipart `files+`/`files-` but not urlencoded forms, not multiple new files on a single-value field, and not cleanup assertions. A green run of the suite therefore coexists with B1/M1–M5.
2. **Docs overstate parity for this surface.** `docs/compat-matrix.md:16` marks “File storage layout + thumbnails + tokens” as ✅ “local/S3, conditional responses, protected viewRule”, while `docs/generated/app-methods.md:52` still lists `FindRecordByViewFile` as `☐ TODO`. `docs/compat-matrix.md:185`/`docs/progress.md:609` do acknowledge urlencoded batch bodies as pending, but the same limitation on ordinary record/auth endpoints is not called out.
3. **Stale documentation.** `crates/ferrobase-files/src/lib.rs` says “Multipart uploads for >5MB objects are not implemented (single `PUT Object` only)”, and the `docs/progress.md` known-gaps bullet says protected files still require a file token even when the collection’s viewRule would grant access. Both are false in the live binary: >6 MiB multipart works (A8–A9), and a protected file in a public-viewRule collection is served without a token (D22) exactly like Go. Docs lag behavior in both directions, which makes the “known gaps” list an unreliable audit input.
4. **Unit tests encode deviations rather than differential parity.** `crates/ferrobase-files/src/storage.rs` has a deliberate `EmptyFile` rejection (M2) and `ferrobase-api` has no urlencoded record decoder (M1); no test cross-checks these against the Go oracle. The S3 tests (`s3_wire_test.rs`, `s3_mock.rs`) validate Ferrobase against its own mock, which is useful but cannot detect M4/A13-style metadata drift from PocketBase.
5. **Goldens normalize the right volatile fields** (`id`, `file`, `token`) and compare bodies/headers; that part is sound. The weakness is case selection, not normalization.
6. **A “37/37 live differential” claim** (`docs/progress.md:154`) refers to a hand-picked conditional/range/thumbnail set; it is accurate for those cases but was not a statement about view files, empty files, modifiers or urlencoded bodies.

---

## 7. What matched (so the report is not read as uniformly negative)

- File delivery is the strongest area: status/headers/bytes for GET/HEAD, all Range forms, `If-Match`/`If-Unmodified-Since`/`If-None-Match`/`If-Modified-Since`/`If-Range`, 304/412/416, `download=`, content sniffing, disposition, CSP/cache headers, no ETag, and thumb fallbacks all matched on `/api/files`.
- File tokens: claims, `type:"file"`, `collectionId`, 180-second TTL, signing/verification, protected-file semantics (public/private/formula `viewRule`, auth-token rejection, superuser file token) matched.
- Multipart create/update, `field+`/`field-` (including repeated multipart keys, JSON-array removal), `maxSelect`, replacement cleanup, thumbnail cleanup on replace, and failed-validation cleanup matched in the normal cases.
- S3 settings validation/test and SigV4 construction matched, including multipart thresholds (5 MiB single PUT, 6 MiB parts), abort on failure, and 7 MiB round-trip bytes (mock).
- CORS (default and configured) and almost all static behavior (MIME, SPA fallback, redirects, Range, 304) matched when the same `--publicDir` was used.
- Ferrobase can open a PocketBase data dir and serve its local files, including reading Go’s richer `.attrs` sidecars.

---

## 8. Suggested fix order (not implemented; read-only audit)

1. B1: implement view-collection file resolution (`FindRecordByViewFile` equivalent) for single- and multi-value file fields, including thumbs; add end-to-end compat cases.
2. M1: accept `application/x-www-form-urlencoded` in record/auth body decoding (multipart + JSON already work).
3. M3 + M5: validate submitted file names against uploads/current record and delete discarded uploads on success paths.
4. M2 + M4: allow zero-byte uploads and return PocketBase’s per-field validation codes (`validation_invalid_mime_type`, `validation_file_size_limit`, `validation_too_many_files` + `params`).
5. M6: align the default `--publicDir` with PocketBase (executable-relative) or document the difference loudly.
6. m6: implement `If-Match`/`If-Unmodified-Since` in the static handler (the file handler already does).
7. m1/m2/m3–m5: metadata and wire parity cleanup; decide explicitly whether retries are an intentional Ferrobase extension.

---

## 9. Artifacts and reproducibility notes

- Live data dirs: `/tmp/fba/go`, `/tmp/fba/rust`; cross-open copies: `/tmp/fba/cross-go`, `/tmp/fba/cross-rs`.
- Probe drivers used interactively (not committed): `/tmp/fba/probe_dl.py`, `probe_cond.py`, `probe_upval.py`, `probe_update.py`, `/tmp/fba/mock_s3.py`, plus ad-hoc Python/`curl` snippets reproduced above.
- Go server was restarted several times with `--publicDir /tmp/fba/public` and `--origins https://allowed.example` for the CORS/static probes; data dirs persisted. Rust was restarted the same way.
- The S3 mock could not test real AWS behavior; findings A1–A18 are explicitly partial evidence.
- No product source was modified. `git status` in the audited repo was clean before this report; this worktree contains only `audit-report.md`.