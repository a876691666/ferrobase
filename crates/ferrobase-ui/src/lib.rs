//! Embedded PocketBase admin UI for Ferrobase.
//!
//! This crate ships PocketBase v0.42.3's built dashboard (`ui/dist`, copied
//! verbatim into `assets/ui/`) inside the binary and serves it over axum. It
//! contains no JavaScript runtime: the dashboard is a static browser
//! application that talks to Ferrobase's REST API over `fetch`.
//!
//! ```
//! // Merge the dashboard into the application router.
//! let app = axum::Router::new().merge(ferrobase_ui::router());
//! ```
//!
//! # Routes
//!
//! | Request | Response |
//! |---|---|
//! | `GET /_` | `307` → `/_/` (Go's `ServeMux` redirect shape) |
//! | `GET /_/` | `index.html`, `200`, `Cache-Control: no-cache` |
//! | `GET /_/<asset>` | exact file, MIME from its extension, hashed `assets/*` are `immutable` |
//! | `GET /_/index.html` | `301` → `/_/` |
//! | `GET /_/assets` | `301` → `/_/assets/` (directory canonicalization) |
//! | `GET /_/images/` | `404` (directory without `index.html`) |
//! | `GET /_/<spa-route>` | `index.html` (SPA fallback, extension-less paths only) |
//! | `GET /_/<missing-file.ext>` | `404` + PocketBase JSON envelope |
//! | `GET /_/extensions.js` | `200`, empty `text/javascript` (no JSVM, no UI extensions) |
//! | `GET /_/extensions/<name>/*` | `404` (JS extensions are not implemented) |
//!
//! Headers set by this crate: `Content-Type`, `Content-Length`,
//! `Cache-Control`, `Content-Security-Policy`, `Accept-Ranges`, the
//! `ETag`/`Last-Modified` validators (see below) and, with compression enabled,
//! `Vary: Accept-Encoding` + `Content-Encoding`. CORS and the generic security
//! headers (`X-Frame-Options`, `X-Content-Type-Options`, ...) belong to the
//! outer API middleware and are deliberately not duplicated here.
//!
//! # Caching
//!
//! [`UiOptions::default`] is tuned for a hashed Vite build: files under
//! `/_/assets/` are `Cache-Control: public, max-age=31536000, immutable`, the
//! `index.html` shell is `no-cache`, and fonts/images keep PocketBase's
//! `max-age=1209600, stale-while-revalidate=86400`.
//!
//! Every embedded file also carries a strong `ETag` derived from its SHA-256
//! content hash and a `Last-Modified` derived from the build metadata (never
//! from the process start time). `If-None-Match`, `If-Modified-Since` and
//! `If-Range` are honored: a matching conditional request returns a bodyless
//! `304`, and a stale `If-Range` falls back to the full `200` representation.
//! `Range`/`206` support is available for all assets.
//!
//! Use [`UiOptions::pocketbase`] to reproduce upstream headers exactly (all
//! assets 14 days, no `Cache-Control` on `/_/`, and no validators) when running
//! the Go-vs-Rust differential harness, and [`CachePolicy::Development`] for
//! PocketBase's `--dev` behavior (no `Cache-Control` at all).
//!
//! # Deliberate differences from PocketBase
//!
//! * **SPA fallback.** Upstream registers `Static(dist, false)`; Ferrobase's
//!   default answers unknown extension-less `/_/<route>` paths with
//!   `index.html`. Set `spa_fallback = false` for exact parity.
//! * **Immutable asset caching.** See above; `CachePolicy::PocketBase` restores
//!   the upstream header.
//! * **Cache validators.** PocketBase serves the dashboard from a Go `embed.FS`,
//!   whose files report a zero modification time, so `http.ServeContent` emits
//!   neither `ETag` nor `Last-Modified` and cannot answer `If-Modified-Since`.
//!   Ferrobase adds both (plus `If-Range`) as standard, backwards-compatible
//!   improvements; set `cache_validators = false` (as `UiOptions::pocketbase`
//!   does) for byte-identical differential runs.
//! * **Extensions.** `/_/extensions.js` is a valid empty script and
//!   `/_/extensions/*` is 404, which is what PocketBase returns when no UI
//!   extension is registered. There is no JS runtime to execute them.
//! * **Methods.** Only `GET`/`HEAD` are routed; other methods get `405` from
//!   axum where PocketBase would return `404`.
//!
//! # Provenance
//!
//! Assets are unmodified PocketBase MIT-licensed files; see `NOTICE.md` in the
//! crate root for the license text and bundled browser library licenses.

mod assets;
mod router;

pub use assets::{Asset, Assets};
pub use router::{
    CachePolicy, DEFAULT_CSP, INDEX_FILE, MOUNT_PATH, Ui, UiOptions, router, router_with,
};
