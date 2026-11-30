# ferrobase-ui

Embedded PocketBase admin UI (dashboard) for Ferrobase, served at `/_/`.

The crate bundles PocketBase v0.42.3's browser build (`ui/dist`, copied verbatim
into [`assets/ui/`](assets/ui)) inside the binary and serves it from axum. There
is **no JavaScript runtime**: the dashboard is a static browser application that
talks to the REST API over `fetch`.

```rust
// main integration point — merge (do not nest), the routes are absolute
let app = axum::Router::new()
    .merge(ferrobase_api::router())
    .merge(ferrobase_ui::router());
```

## Contents

| Path | Purpose |
|---|---|
| `src/lib.rs` | crate docs, re-exports |
| `src/assets.rs` | `rust-embed` store, MIME table, path normalization, inventory |
| `src/router.rs` | `Ui`/`UiOptions`/`CachePolicy`, routes, cache + CSP headers, redirects, SPA fallback |
| `assets/ui/` | verbatim PocketBase v0.42.3 `ui/dist` (97 files, 3,038,676 bytes) |
| `tests/router.rs` | 17 contract tests over `tower::ServiceExt` |
| `NOTICE.md` | upstream provenance + MIT / third-party licenses |

## Route behavior

| Request | Response |
|---|---|
| `GET /_` | `307` → `/_/`, body `<a href="/_/">Temporary Redirect</a>.` (Go `ServeMux` shape) |
| `GET /_/` | `index.html` `200`, `Cache-Control: no-cache` |
| `GET /_/<asset>` | exact bytes, `Content-Type` from the extension |
| `GET /_/index.html` | `301` → `/_/` (empty body, like `http.FileServer`) |
| `GET /_/assets` | `301` → `/_/assets/` |
| `GET /_/images/` | `404` (directory without `index.html`) |
| `GET /_/<spa-route>` | `index.html` (`200`, SPA fallback; extension-less paths only) |
| `GET /_/<missing.ext>` | `404` + PocketBase envelope `{"data":{},"message":"File not found.","status":404}` |
| `GET /_/extensions.js` | `200`, empty `text/javascript` (no JSVM ⇒ no UI extensions) |
| `GET /_/extensions/<name>/*` | `404` (JS extensions are not implemented) |
| `POST /_/...` | `405` (upstream: `404`; browsers only use `GET`/`HEAD`) |

`HEAD` is served by axum from the `GET` handlers (headers, no body).

### Headers set by this crate

* `Content-Type` — deterministic table matching Go's `mime` for the shipped
  extensions (`text/javascript; charset=utf-8`, `text/css; charset=utf-8`,
  `text/html; charset=utf-8`, `image/svg+xml`, `font/woff2`, `image/png`, ...),
  `mime_guess` fallback for anything else.
* `Content-Length`.
* `Cache-Control` — see below.
* `Content-Security-Policy` — PocketBase's exact `defaultCSP`
  (`DEFAULT_CSP`), required by the map field / OAuth2 / installer pages.
* `Content-Encoding` + `Vary: Accept-Encoding` when the client accepts gzip
  (tower-http `CompressionLayer`, mirroring PocketBase's `Gzip()` binding).

CORS (`Access-Control-*`, `Vary: Origin`), `X-Frame-Options`,
`X-Content-Type-Options`, `X-XSS-Protection` and the other generic security
headers belong to the outer API middleware and are **not** duplicated here.

## Cache policies

`CachePolicy` (via `UiOptions`) selects the header set:

| Variant | `/_/` (index) | `/_/assets/*` | other files | 404 |
|---|---|---|---|---|
| `Immutable` (default) | `no-cache` | `public, max-age=31536000, immutable` | `max-age=1209600, stale-while-revalidate=86400` | none |
| `PocketBase` | *(no header)* | `max-age=1209600, stale-while-revalidate=86400` | same | `max-age=1209600, ...` (upstream caches misses) |
| `Development` | *(no header)* | *(no header)* | *(no header)* | none |

`Immutable` is safe because Vite content-hashes everything under `assets/`.
Use `UiOptions::pocketbase()` for byte-exact upstream behavior when diffing
against the Go oracle:

```rust
let app = axum::Router::new().merge(ferrobase_ui::router_with(
    ferrobase_ui::UiOptions::pocketbase(),
));
```

## Verified against the Go oracle

`GET` responses were compared against PocketBase v0.42.3 (`/tmp/pb-oracle`) for
20 paths (`/_`, `/_/`, `/_/index.html`, directories, assets, fonts, images,
libs, `extensions.js`, `extensions/*`, missing files, traversal). With
`UiOptions::pocketbase()` **18/20 are identical** (status, body bytes,
`Content-Type`, `Cache-Control`, `Location`, gzip decompression); only these
differences remain, all deliberate or transport-level:

| Difference | Reason |
|---|---|
| SPA fallback for extension-less routes | requested Ferrobase behavior; upstream is `Static(dist, false)`. Disable with `spa_fallback: false` |
| Immutable index/assets caching in the default policy | see above; opt out with `CachePolicy::PocketBase` |
| `Vary: accept-encoding` value casing / presence on empty bodies | tower-http detail; header values are case-insensitive |
| `/_/../x` → `404` (Go: `307` to `/x` after `path.Clean`) | Ferrobase rejects traversal instead of normalizing it; browsers never send it |
| `.md` → `text/markdown` (Go: `text/plain` on macOS) | Go resolves `.md` through the host's `mime.types`, so its value is OS-dependent; ours is deterministic. No dashboard page requests `.md` |
| No `Range` / `ETag` / `Last-Modified` / `206` | embedded bytes carry no mtime; the dashboard never range-requests assets |
| `405` instead of `404` for non-GET/HEAD | axum method routing |

## Asset inventory

| | |
|---|---|
| Files | **97** |
| Total size | **3,038,676 bytes** (2.90 MiB) |
| Largest | `assets/index-C2y6DcSI.js` — 636,343 bytes |
| By type | 45 `.js`, 32 `.svg`, 7 `.woff2`, 7 `.css`, 3 `.md`, 2 `.png`, 1 `.html` |
| Source | PocketBase v0.42.3 (`022d53e`) `ui/dist` |

`Assets::count()`, `Assets::total_bytes()`, `Assets::paths()`,
`Assets::get(path)`, `Assets::is_dir(path)` and `Assets::contains(path)` expose
the inventory at runtime; `index.html`, CSS and JS are served byte-for-byte.

Do not edit `assets/ui/` by hand — re-copy it from the matching upstream release
and update `NOTICE.md`.

## Integration notes

* **Mounting.** `router()` returns routes `/_` and `/_/{*path}`; `merge()` it at
  the application root. Do not `nest("/_", ...)`. The router installs no
  fallback, so it composes with API routes; merge it *before* any application
  `/{*path}` catch-all (e.g. a future `pb_public` mount).
* **Custom prefix / non-axum hosting.** `Ui::response(path)` (path relative to
  `/_`) returns a fully built response; `Ui::index_response`,
  `Ui::not_found_response`, `Ui::extensions_response`,
  `Ui::mount_redirect_response` and `Ui::asset` are the individual primitives.
* **Compression.** gzip is on by default to match PocketBase. If the outer
  middleware already compresses, set `compression: false` to avoid a redundant
  layer (double compression is impossible — tower-http skips responses that
  already carry `Content-Encoding`).
* **Dev mode.** PocketBase omits `Cache-Control` when `--dev` is set; pass
  `CachePolicy::Development` from the CLI flag so the dashboard picks up
  rebuilds.
* **Sessions/auth.** The dashboard is a pure client of `/api/*`; this crate
  never authenticates anything itself.
* **UI extensions.** `core.UIExtension`/`jsvm` are intentionally absent, so
  `/_/extensions.js` is a valid empty script and `/_/extensions/*` is 404 —
  which is exactly what PocketBase returns with zero registered extensions.

## Tests

```sh
cargo test -p ferrobase-ui
cargo clippy -p ferrobase-ui --all-targets -- -D warnings
cargo fmt -p ferrobase-ui
```

17 integration tests (`tests/router.rs`) plus 11 unit tests cover index
serving, exact asset bytes, MIME types, all three cache policies, directory and
`index.html` redirects, SPA fallback, JSON 404, traversal rejection, the
extension endpoints, gzip, `HEAD`, the manual-mount primitives and the asset
inventory (97 files / 3,038,676 bytes).