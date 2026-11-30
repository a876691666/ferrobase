//! HTTP routing for the embedded PocketBase admin UI.
//!
//! The router reproduces the behavior of PocketBase v0.42.3's
//! `apis/serve.go` + `apis.Base.Static` pair for the `/_` subtree, with one
//! opt-in difference: the default [`UiOptions`] serves unmatched, extension-less
//! SPA routes from `index.html` and treats hashed files under `/_/assets/` as
//! immutable. [`UiOptions::pocketbase`] reproduces the upstream behavior
//! byte-for-byte (no SPA fallback, 14-day `Cache-Control` on every asset).
//!
//! See the crate-level docs for the full route table.

use std::borrow::Cow;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use axum::routing::get;
use tower_http::compression::CompressionLayer;

use crate::assets::{Asset, Assets};

/// Path prefix the admin UI is mounted at (PocketBase's dashboard root).
pub const MOUNT_PATH: &str = "/_";

/// File served for the dashboard shell.
pub const INDEX_FILE: &str = "index.html";

/// Content-Security-Policy PocketBase sends with every `/_` response.
///
/// The `http://127.0.0.1:*` and tile/nominatim entries are required by the
/// map field and the local installer, so this must not be tightened without
/// re-testing the dashboard (geo point, OAuth2 and installer pages).
pub const DEFAULT_CSP: &str = "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' http://127.0.0.1:* https://tile.openstreetmap.org data: blob:; connect-src 'self' http://127.0.0.1:* https://nominatim.openstreetmap.org; script-src 'self' http://127.0.0.1:*; frame-ancestors 'none'";

/// PocketBase's 404 envelope for missing static files (byte-identical).
const NOT_FOUND_BODY: &str = r#"{"data":{},"message":"File not found.","status":404}"#;

/// PocketBase's cache lifetime for UI assets (14 days + 1 day SWR).
const UPSTREAM_CACHE_CONTROL: &str = "max-age=1209600, stale-while-revalidate=86400";

/// Cache lifetime for content-hashed files under `/_/assets/`.
const IMMUTABLE_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";

/// Directories whose contents are always treated as static files: a miss below
/// one of them is a 404 and never falls back to `index.html`.
const STATIC_ROOTS: [&str; 5] = ["assets", "fonts", "images", "libs", "extensions"];

/// How `Cache-Control` is derived for dashboard responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CachePolicy {
    /// Default: hashed `/_/assets/*` files are immutable for a year, the
    /// `index.html` shell is `no-cache`, everything else keeps PocketBase's
    /// 14-day policy.
    ///
    /// This is safe because Vite fingerprints every file under `assets/`
    /// (`index-C2y6DcSI.js`); a new build produces new names.
    #[default]
    Immutable,
    /// Byte-for-byte PocketBase v0.42.3 behavior: `Cache-Control:
    /// max-age=1209600, stale-while-revalidate=86400` on every non-root file and
    /// no `Cache-Control` on the `/_/` shell. Use this for the Go-vs-Rust
    /// differential harness.
    PocketBase,
    /// PocketBase's `--dev` behavior: no `Cache-Control` header at all, so the
    /// browser always revalidates while the dashboard is being developed.
    Development,
}

/// Configuration for the dashboard router.
#[derive(Debug, Clone)]
pub struct UiOptions {
    /// Cache header policy (see [`CachePolicy`]).
    pub cache: CachePolicy,
    /// Serve `index.html` for unknown, extension-less paths below `/_/`
    /// (deep-link friendly). Files with an extension and misses below a static
    /// root still return 404.
    ///
    /// Upstream PocketBase registers `Static(dir, false)`, i.e. no fallback; the
    /// dashboard itself uses hash routing, so this mainly helps users who
    /// bookmark pretty URLs.
    pub spa_fallback: bool,
    /// `Content-Security-Policy` sent with every dashboard response.
    /// `None` disables the header (for deployments that set their own CSP at
    /// the proxy).
    pub content_security_policy: Option<String>,
    /// Apply gzip compression, mirroring PocketBase's `Gzip()` binding on the
    /// UI routes (`Vary: Accept-Encoding` is then emitted for you). Disable it
    /// if an outer middleware already compresses.
    pub compression: bool,
}

impl Default for UiOptions {
    fn default() -> Self {
        Self {
            cache: CachePolicy::default(),
            spa_fallback: true,
            content_security_policy: Some(DEFAULT_CSP.to_owned()),
            compression: true,
        }
    }
}

impl UiOptions {
    /// Options that reproduce PocketBase v0.42.3 exactly: no SPA fallback,
    /// upstream cache lifetimes, the upstream CSP.
    #[must_use]
    pub fn pocketbase() -> Self {
        Self {
            cache: CachePolicy::PocketBase,
            spa_fallback: false,
            ..Self::default()
        }
    }
}

/// A configured dashboard server.
///
/// `Ui` is cheap to clone (it holds the options behind an [`Arc`]) and is used
/// as the router state.
///
/// ```no_run
/// # use ferrobase_ui::Ui;
/// let app = axum::Router::new().merge(Ui::default().router());
/// ```
#[derive(Debug, Clone, Default)]
pub struct Ui {
    options: Arc<UiOptions>,
}

impl Ui {
    /// Create a dashboard server with explicit options.
    #[must_use]
    pub fn new(options: UiOptions) -> Self {
        Self {
            options: Arc::new(options),
        }
    }

    /// The options in use.
    #[must_use]
    pub fn options(&self) -> &UiOptions {
        &self.options
    }

    /// Build the axum router with absolute routes (`/_`, `/_/{*path}`).
    ///
    /// Merge it into the application router (do **not** `nest` it, the routes
    /// are already absolute):
    ///
    /// ```no_run
    /// # use ferrobase_ui::router;
    /// let app = axum::Router::new().merge(router());
    /// ```
    ///
    /// The router installs no fallback, so merging is safe next to API routes;
    /// it must be merged before any application-wide `/{*path}` catch-all.
    pub fn router(&self) -> Router {
        let mut router = Router::new()
            .route(MOUNT_PATH, get(handle_bare_mount))
            .route(&format!("{MOUNT_PATH}/"), get(handle_mount_root))
            .route(&format!("{MOUNT_PATH}/{{*path}}"), get(handle_asset))
            .with_state(self.clone());

        if self.options.compression {
            router = router.layer(CompressionLayer::new());
        }

        router
    }

    /// Resolve a path relative to the mount (`""`, `assets/x.js`, ...) into a
    /// complete response, applying redirects, cache headers, CSP, SPA fallback
    /// and the 404 envelope.
    ///
    /// This is the primitive to use if the application mounts the dashboard at
    /// a custom prefix or through a non-axum router.
    #[must_use]
    pub fn response(&self, path: &str) -> Response {
        self.response_with_headers(path, &HeaderMap::new())
    }

    /// Like [`Ui::response`], but honors a single HTTP `Range` request.
    #[must_use]
    pub fn response_with_headers(&self, path: &str, headers: &HeaderMap) -> Response {
        let raw = path.trim_start_matches('/');
        let trailing_slash = raw.is_empty() || raw.ends_with('/');
        let Some(normalized) = normalize_relative(raw) else {
            return self.not_found_response();
        };

        // `/_/` (and any spelling of the root) serves the shell.
        if normalized.is_empty() {
            return self.index_response();
        }

        // There is no JS runtime, so the extension endpoints are inert. With
        // zero registered UI extensions PocketBase itself returns an empty
        // `extensions.js` and 404 for `/extensions/<name>/*`; we match that.
        if normalized == "extensions.js" {
            return self.extensions_response();
        }
        if normalized.starts_with("extensions/") {
            return self.not_found_response();
        }

        if Assets::is_dir(&normalized) {
            // Directories are canonical with a trailing slash.
            if !trailing_slash {
                return self
                    .redirect_permanent(&format!("{MOUNT_PATH}/{normalized}/"), &normalized);
            }
            // Only directories that actually contain an index.html are
            // servable (PocketBase's dist has one, at the root only).
            if let Some(asset) = Assets::get(&format!("{normalized}/{INDEX_FILE}")) {
                return self.asset_response_range(&asset, header_str(headers, "range"));
            }
            return self.fallback_or_not_found(&normalized);
        }

        if let Some(asset) = Assets::get(&normalized) {
            // Files are canonical without a trailing slash.
            if trailing_slash {
                return self.redirect_permanent(&format!("{MOUNT_PATH}/{normalized}"), &normalized);
            }
            // `/_/index.html` -> `/_/`, like `http.FileServer`.
            if let Some(dir) = normalized.strip_suffix(INDEX_FILE) {
                return self.redirect_permanent(&format!("{MOUNT_PATH}/{dir}"), &normalized);
            }
            return self.asset_response_range(&asset, header_str(headers, "range"));
        }

        self.fallback_or_not_found(&normalized)
    }

    /// Look up a file by its UI-relative path (no redirect or fallback logic).
    ///
    /// Convenience wrapper around [`Assets::get`] for embedders that mount the
    /// assets themselves.
    #[must_use]
    pub fn asset(&self, path: &str) -> Option<Asset> {
        Assets::get(path)
    }

    /// The `index.html` shell response (`Cache-Control: no-cache` by default).
    #[must_use]
    pub fn index_response(&self) -> Response {
        let asset =
            Assets::get(INDEX_FILE).expect("ferrobase-ui: index.html is embedded at build time");
        self.asset_response(&asset)
    }

    /// The 404 response used for unknown dashboard files: PocketBase's JSON
    /// envelope, byte-for-byte.
    #[must_use]
    pub fn not_found_response(&self) -> Response {
        let mut builder = self
            .base(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, NOT_FOUND_BODY.len());

        if let Some(cache) = self.error_cache_control() {
            builder = builder.header(header::CACHE_CONTROL, cache);
        }

        builder
            .body(Body::from(NOT_FOUND_BODY))
            .expect("ferrobase-ui: static 404 response is valid")
    }

    /// Empty `/_/extensions.js` stub.
    ///
    /// PocketBase concatenates the `main.js` of every registered JS UI
    /// extension here. Ferrobase has no JS runtime and therefore no UI
    /// extensions; the script stays a valid, empty module so the dashboard's
    /// `<script src="./extensions.js">` tag cannot fail.
    #[must_use]
    pub fn extensions_response(&self) -> Response {
        let mut builder = self
            .base(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/javascript")
            .header(header::CONTENT_LENGTH, 0);

        if let Some(cache) = self.cache_control("extensions.js", false) {
            builder = builder.header(header::CACHE_CONTROL, cache);
        }

        builder
            .body(Body::empty())
            .expect("ferrobase-ui: static extension stub response is valid")
    }

    /// `307 Temporary Redirect` from `/_` to `/_/`.
    ///
    /// Go's `http.ServeMux` answers `/_` with a 307 before PocketBase's
    /// middleware runs; the body below matches its output.
    #[must_use]
    pub fn mount_redirect_response(&self) -> Response {
        let location = format!("{MOUNT_PATH}/");
        let body = format!("<a href=\"{location}\">Temporary Redirect</a>.\n\n");

        self.base(StatusCode::TEMPORARY_REDIRECT)
            .header(header::LOCATION, location)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::CONTENT_LENGTH, body.len())
            .body(Body::from(body))
            .expect("ferrobase-ui: static redirect response is valid")
    }

    /// Serve one embedded file with its `Content-Type` and cache headers.
    #[must_use]
    pub fn asset_response(&self, asset: &Asset) -> Response {
        self.asset_response_range(asset, None)
    }

    fn asset_response_range(&self, asset: &Asset, range: Option<&str>) -> Response {
        let is_index = asset.path == INDEX_FILE;
        let len = asset.bytes.len();
        let slice = match range.and_then(|value| parse_range(value, len)) {
            Some((start, end)) => {
                let bytes = asset.bytes[start..=end].to_vec();
                Some((
                    StatusCode::PARTIAL_CONTENT,
                    bytes,
                    format!("bytes {start}-{end}/{len}"),
                    start,
                    end,
                ))
            }
            None => None,
        };

        let (status, bytes, start, end) = if let Some((status, bytes, _, start, end)) = slice {
            (status, Cow::Owned(bytes), start, end)
        } else {
            (
                StatusCode::OK,
                asset.bytes.clone(),
                0,
                len.saturating_sub(1),
            )
        };
        let body = match bytes {
            Cow::Borrowed(bytes) => Body::from(Bytes::from_static(bytes)),
            Cow::Owned(bytes) => Body::from(bytes),
        };

        let mut builder = self
            .base(status)
            .header(header::CONTENT_TYPE, asset.content_type.as_str())
            .header(header::CONTENT_LENGTH, end.saturating_sub(start) + 1)
            .header(header::ACCEPT_RANGES, "bytes");

        if status == StatusCode::PARTIAL_CONTENT {
            builder = builder.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"));
        }

        if let Some(cache) = self.cache_control(&asset.path, is_index) {
            builder = builder.header(header::CACHE_CONTROL, cache);
        }

        builder
            .body(body)
            .expect("ferrobase-ui: static asset response is valid")
    }

    /// Response builder pre-populated with the configured security headers.
    fn base(&self, status: StatusCode) -> axum::http::response::Builder {
        let mut builder = Response::builder().status(status);
        if let Some(csp) = &self.options.content_security_policy {
            builder = builder.header("content-security-policy", csp.as_str());
        }
        builder
    }

    /// `Cache-Control` for a successful response.
    fn cache_control(&self, path: &str, is_index: bool) -> Option<&'static str> {
        match self.options.cache {
            CachePolicy::Immutable => {
                if is_index {
                    Some("no-cache")
                } else if path.starts_with("assets/") {
                    Some(IMMUTABLE_CACHE_CONTROL)
                } else {
                    Some(UPSTREAM_CACHE_CONTROL)
                }
            }
            CachePolicy::PocketBase => {
                // Upstream excludes only the root path (empty wildcard), i.e.
                // the `/_/` shell, from the 14-day header.
                if is_index {
                    None
                } else {
                    Some(UPSTREAM_CACHE_CONTROL)
                }
            }
            // `--dev`: PocketBase omits the header entirely.
            CachePolicy::Development => None,
        }
    }

    /// `Cache-Control` for a 404 response.
    fn error_cache_control(&self) -> Option<&'static str> {
        match self.options.cache {
            // Don't cache negative lookups for a year under the immutable
            // policy; a deploy can add the missing file.
            CachePolicy::Immutable => None,
            CachePolicy::PocketBase => Some(UPSTREAM_CACHE_CONTROL),
            CachePolicy::Development => None,
        }
    }

    /// `301 Moved Permanently` with an empty body (PocketBase's redirect shape).
    fn redirect_permanent(&self, location: &str, cache_path: &str) -> Response {
        let mut builder = self
            .base(StatusCode::MOVED_PERMANENTLY)
            .header(header::LOCATION, location)
            .header(header::CONTENT_LENGTH, 0);

        if let Some(cache) = self.cache_control(cache_path, false) {
            builder = builder.header(header::CACHE_CONTROL, cache);
        }

        builder
            .body(Body::empty())
            .expect("ferrobase-ui: static redirect response is valid")
    }

    /// SPA fallback decision for paths that did not resolve to an asset.
    fn fallback_or_not_found(&self, normalized: &str) -> Response {
        if self.options.spa_fallback && is_spa_route(normalized) {
            self.index_response()
        } else {
            self.not_found_response()
        }
    }
}

/// Build the dashboard router with the default [`UiOptions`].
///
/// ```no_run
/// let app = axum::Router::new().merge(ferrobase_ui::router());
/// ```
pub fn router() -> Router {
    Ui::default().router()
}

/// Build the dashboard router with explicit options.
pub fn router_with(options: UiOptions) -> Router {
    Ui::new(options).router()
}

/// Normalize a path relative to `/_` (same rules as
/// [`crate::Assets::get`]), returning `None` for traversal attempts.
fn normalize_relative(path: &str) -> Option<String> {
    if path.contains('\0') || path.contains('\\') {
        return None;
    }
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => return None,
            other => segments.push(other),
        }
    }
    Some(segments.join("/"))
}

/// Whether a miss may be answered with the SPA shell.
///
/// Rejected: paths whose last segment has an extension (`x.js`, `x.png`) and
/// paths inside a static asset directory, so a broken asset reference still
/// returns 404 instead of an HTML page.
fn is_spa_route(normalized: &str) -> bool {
    let last = normalized.rsplit('/').next().unwrap_or(normalized);
    if last.contains('.') {
        return false;
    }
    let first = normalized.split('/').next().unwrap_or(normalized);
    !STATIC_ROOTS.contains(&first)
}

async fn handle_bare_mount(State(ui): State<Ui>) -> Response {
    ui.mount_redirect_response()
}

async fn handle_mount_root(State(ui): State<Ui>) -> Response {
    ui.response("")
}

async fn handle_asset(
    State(ui): State<Ui>,
    Path(path): Path<String>,
    headers: HeaderMap,
) -> Response {
    ui.response_with_headers(&path, &headers)
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// Parses `bytes=start-end` / `bytes=start-` / `bytes=-suffix`.
fn parse_range(value: &str, len: usize) -> Option<(usize, usize)> {
    let spec = value.trim().strip_prefix("bytes=")?;
    let (start, end) = spec.split_once('-')?;
    if len == 0 {
        return None;
    }
    if start.is_empty() {
        let suffix: usize = end.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = len.saturating_sub(suffix);
        return Some((start, len - 1));
    }
    let start: usize = start.parse().ok()?;
    if start >= len {
        return None;
    }
    let end = if end.is_empty() {
        len - 1
    } else {
        end.parse::<usize>().ok()?.min(len - 1)
    };
    (end >= start).then_some((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spa_routes_are_extension_less_and_outside_static_roots() {
        assert!(is_spa_route("collections"));
        assert!(is_spa_route("settings/mail"));
        assert!(is_spa_route("logs"));
        assert!(!is_spa_route("nope.js"));
        assert!(!is_spa_route("assets/missing"));
        assert!(!is_spa_route("fonts/ibm-plex-sans/README"));
        assert!(!is_spa_route("images/oauth2/github"));
    }

    #[test]
    fn range_parser_handles_common_forms() {
        assert_eq!(parse_range("bytes=0-3", 10), Some((0, 3)));
        assert_eq!(parse_range("bytes=4-", 10), Some((4, 9)));
        assert_eq!(parse_range("bytes=-3", 10), Some((7, 9)));
        assert_eq!(parse_range("bytes=40-50", 10), None);
        assert_eq!(parse_range("bytes=3-1", 10), None);
    }

    #[test]
    fn normalize_relative_strips_and_rejects() {
        assert_eq!(normalize_relative("/a//b/").as_deref(), Some("a/b"));
        assert_eq!(normalize_relative("").as_deref(), Some(""));
        assert_eq!(normalize_relative(".").as_deref(), Some(""));
        assert!(normalize_relative("../etc/passwd").is_none());
        assert!(normalize_relative("a/../../b").is_none());
        assert!(normalize_relative("a\\b").is_none());
    }

    #[test]
    fn pocketbase_options_are_upstream() {
        let options = UiOptions::pocketbase();
        assert_eq!(options.cache, CachePolicy::PocketBase);
        assert!(!options.spa_fallback);
        assert_eq!(
            options.content_security_policy.as_deref(),
            Some(DEFAULT_CSP)
        );
    }

    #[test]
    fn development_policy_never_caches() {
        let ui = Ui::new(UiOptions {
            cache: CachePolicy::Development,
            ..UiOptions::default()
        });
        assert_eq!(ui.cache_control("index.html", true), None);
        assert_eq!(ui.cache_control("assets/app.js", false), None);
        assert_eq!(ui.error_cache_control(), None);
    }

    #[test]
    fn default_options_are_immutable_with_fallback() {
        let options = UiOptions::default();
        assert_eq!(options.cache, CachePolicy::Immutable);
        assert!(options.spa_fallback);
        assert!(options.compression);
    }
}
