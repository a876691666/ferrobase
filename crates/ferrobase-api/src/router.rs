//! Router and M0 endpoints.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::{Json, Router};
use ferrobase_core::App;
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};

use crate::error::ApiError;

/// Builds the application router.
///
/// M0 exposes `/api/health`; the fallback, CORS and security headers match
/// PocketBase's defaults so the later route groups can be mounted unchanged.
pub fn router(app: Arc<App>) -> Router {
    router_with_request_log(app, crate::request_log::LOG_FLUSH_INTERVAL).0
}

/// Builds the application router and hands back the request-log writer.
///
/// The returned [`crate::request_log::RequestLogState`] must be kept alive and
/// [`crate::request_log::RequestLogState::shutdown`]ed by a long-running server
/// so the last batch of activity logs is flushed before the process exits —
/// PocketBase's `OnBootstrapClear` does the same with `handler.WriteAll`.
/// `flush_interval` replaces the 3s ticker and exists for tests.
pub fn router_with_request_log(
    app: Arc<App>,
    flush_interval: Duration,
) -> (Router, crate::request_log::RequestLogState) {
    router_with_request_log_custom(app, flush_interval, None)
        .expect("the built-in router configuration is valid")
}

/// Builds the router with an optional embedder route table.
///
/// Custom routes are merged **before** the global layers are applied, so they
/// receive the same CORS, security-header, auth-token, rate-limit and
/// body-limit behavior as the built-in endpoints. Without a custom fallback the
/// original PocketBase catch-all is preserved; a custom fallback replaces it.
pub(crate) fn router_with_request_log_custom(
    app: Arc<App>,
    flush_interval: Duration,
    custom_routes: Option<crate::server::RouteTable>,
) -> Result<(Router, crate::request_log::RequestLogState), crate::server::BuildError> {
    let (router, middlewares) = build_router(&app, custom_routes)?;
    Ok(freeze_router(app, router, middlewares, flush_interval))
}

/// Builds the routed application before the global middleware is installed.
///
/// This is the first half of [`router_with_request_log_custom`]: built-in
/// routes, embedder routes, the fallback and the dashboard are merged and the
/// application state is applied, but no global layer is installed yet. The
/// serve lifecycle uses this split to run `OnServe` hooks after the listener is
/// bound and **before** [`freeze_router`], so every route registered by a hook
/// still inherits CORS, security headers, auth, rate limiting and body limits.
pub(crate) fn build_router(
    app: &Arc<App>,
    custom_routes: Option<crate::server::RouteTable>,
) -> Result<(Router, Vec<crate::server::Middleware>), crate::server::BuildError> {
    // PocketBase's `e.App`: install the weak self handle **before** any route is
    // built so every hook event fired by a served app carries `Some(AppHandle)`.
    // This is the single funnel for `router()`, `router_with_request_log()`,
    // `ServerBuilder` (including its `OnServe` additions, which run before this
    // call and are covered by the early install in `ServerBuilder::new`) and
    // `router_with_custom()`. Installation is idempotent, so repeated builds for
    // the same app are no-ops.
    app.install_self_handle(app);

    let (custom_router, custom_fallback, middlewares) = match custom_routes {
        Some(table) => table.into_router_parts(Arc::clone(app))?,
        None => (Router::<Arc<App>>::new(), None, Vec::new()),
    };

    // PocketBase serves the built dashboard at `/_/`. In dev it omits cache
    // headers; otherwise reproduce the upstream 14-day policy exactly.
    let mut ui_options = ferrobase_ui::UiOptions::pocketbase();
    if app.config().dev {
        ui_options.cache = ferrobase_ui::CachePolicy::Development;
    }
    // Upstream's `embed.FS` has zero modtimes, so Go's `http.ServeContent`
    // emits neither `ETag` nor `Last-Modified` for the dashboard. Always
    // emitting our content-hash/build-time validators is a deliberate,
    // backwards-compatible improvement: browsers can revalidate the
    // `no-cache` shell and the 14-day assets with a bodyless `304`.
    ui_options.cache_validators = true;
    let ui = ferrobase_ui::router_with(ui_options);

    // Keep this list in sync with `server::manifest::BUILTIN_ROUTES`; the
    // manifest is used to reserve built-in paths before embedder routes merge.
    let router = Router::new()
        .route("/api/health", any(health_dispatch))
        .route("/api/realtime", any(crate::realtime::dispatch))
        .route("/api/oauth2-redirect", any(crate::oauth2_api::redirect))
        .route("/api/settings", any(crate::settings_api::dispatch))
        .route(
            "/api/settings/test/email",
            any(crate::settings_test::test_email),
        )
        .route("/api/settings/test/s3", any(crate::settings_test::test_s3))
        .route(
            "/api/settings/apple/generate-client-secret",
            any(crate::apple_secret::generate_client_secret),
        )
        .route("/api/collections", any(crate::collections::root))
        .route("/api/collections/import", any(crate::collections::import))
        .route(
            "/api/collections/meta/dry-run-view",
            any(crate::collections::dry_run_view),
        )
        .route(
            "/api/collections/{collection}/truncate",
            any(crate::collections::truncate),
        )
        .route(
            "/api/collections/meta/oauth2-providers",
            any(crate::collections::oauth2_providers),
        )
        .route(
            "/api/collections/meta/scaffolds",
            any(crate::collections::scaffolds),
        )
        .route(
            "/api/collections/{collection}",
            any(crate::collections::item),
        )
        .route("/api/crons", any(crate::ops_api::crons))
        .route("/api/crons/{id}", any(crate::ops_api::cron_run))
        .route("/api/backups", any(crate::ops_api::backups))
        .route("/api/backups/upload", any(crate::ops_api::backup_upload))
        .route("/api/backups/{key}", any(crate::ops_api::backup_item))
        .route(
            "/api/backups/{key}/restore",
            any(crate::ops_api::backup_restore),
        )
        .route("/api/logs", any(crate::logs_api::root))
        .route("/api/logs/stats", any(crate::logs_api::root))
        .route("/api/logs/{id}", any(crate::logs_api::item))
        .route("/api/sql", any(crate::sql_api::dispatch))
        .route("/api/files/token", any(crate::files::token))
        .route(
            "/api/files/{collection}/{record}/{filename}",
            any(crate::files::serve),
        )
        .route(
            "/api/collections/{collection}/impersonate/{id}",
            any(crate::auth_api::impersonate),
        )
        .route(
            "/api/collections/{collection}/auth-methods",
            any(crate::auth_api::methods),
        )
        .route(
            "/api/collections/{collection}/auth-with-password",
            any(crate::auth_api::with_password),
        )
        .route(
            "/api/collections/{collection}/auth-with-oauth2",
            any(crate::oauth2_api::with_oauth2),
        )
        .route(
            "/api/collections/{collection}/request-otp",
            any(crate::otp_api::request_otp),
        )
        .route(
            "/api/collections/{collection}/auth-with-otp",
            any(crate::otp_api::with_otp),
        )
        .route(
            "/api/collections/{collection}/auth-refresh",
            any(crate::auth_api::refresh),
        )
        .route(
            "/api/collections/{collection}/request-verification",
            any(crate::email_api::request_verification),
        )
        .route(
            "/api/collections/{collection}/confirm-verification",
            any(crate::email_api::confirm_verification),
        )
        .route(
            "/api/collections/{collection}/request-password-reset",
            any(crate::email_api::request_password_reset),
        )
        .route(
            "/api/collections/{collection}/confirm-password-reset",
            any(crate::email_api::confirm_password_reset),
        )
        .route(
            "/api/collections/{collection}/request-email-change",
            any(crate::email_api::request_email_change),
        )
        .route(
            "/api/collections/{collection}/confirm-email-change",
            any(crate::email_api::confirm_email_change),
        )
        .route(
            "/api/collections/{collection}/records",
            any(crate::records::root),
        )
        .route(
            "/api/collections/{collection}/records/{id}",
            any(crate::records::item),
        )
        .route("/api/batch", any(crate::batch::dispatch));

    // Merge embedder routes before the global layers are installed. A custom
    // fallback replaces the built-in static fallback; without one the original
    // PocketBase catch-all is kept.
    let router = router.merge(custom_router);
    let router = match custom_fallback {
        Some(fallback) => router.merge(fallback),
        None => router.fallback(public_or_not_found),
    };

    Ok((router.with_state(Arc::clone(app)).merge(ui), middlewares))
}

/// Applies the global middleware stack and starts the request-log writer.
///
/// This is the second half of [`router_with_request_log_custom`], called only
/// after every route (including `OnServe` additions) has been registered, so
/// the frozen layer set can never miss a late route.
pub(crate) fn freeze_router(
    app: Arc<App>,
    router: Router,
    middlewares: Vec<crate::server::Middleware>,
    flush_interval: Duration,
) -> (Router, crate::request_log::RequestLogState) {
    let cors_policy = CorsPolicy::new(&app.config().allowed_origins);
    // PocketBase's `activityLogger` runs after CORS (preflights are not
    // counted) and before the auth token loader.
    let request_log =
        crate::request_log::RequestLogState::start_with_interval(Arc::clone(&app), flush_interval);
    let request_log_handle = request_log.clone();
    let rate_limit = crate::rate_limit::RateLimitState::new(Arc::clone(&app));
    let middleware_chain = crate::server::middleware::ChainState {
        layers: Arc::new(middlewares),
        app: Arc::clone(&app),
    };

    let router = router
        // PocketBase's `rejectUnknownToken` (priority 9999): after the rate
        // limiter and the body limit, before the route handlers. Keeping it
        // innermost reproduces Go's ordering, so an invalid/expired token still
        // consumes a guest rate-limit token (and is subject to the body limit)
        // before the 401 is emitted.
        .layer(middleware::from_fn(crate::auth::reject_unknown_token))
        // Embedder middleware (`Router.BindFunc`, priority 0): after the body
        // limit and before `rejectUnknownToken`, matching PocketBase's band.
        .layer(middleware::from_fn_with_state(
            middleware_chain,
            crate::server::middleware::apply,
        ))
        // PocketBase's `pbBodyLimit` (-990): after the security, log, auth and
        // rate-limit layers, before every route handler. It owns the 32 MiB
        // global limit (with the batch/backup/record exceptions).
        .layer(middleware::from_fn_with_state(
            app.clone(),
            crate::body_limit::middleware,
        ))
        // axum's `Multipart`/`Bytes` extractors fall back to a 2 MiB body limit
        // when no `DefaultBodyLimit` extension is present, which would reject
        // legitimate file uploads before `body_limit`'s (larger, route-aware)
        // limit applies. Disable the extractor limit; `body_limit` enforces the
        // real one on the raw request body.
        .layer(DefaultBodyLimit::disable())
        .layer(middleware::from_fn_with_state(
            rate_limit,
            crate::rate_limit::middleware,
        ))
        // Go's middleware priorities (ascending execution) are
        // activityLogger -1040, loadAuthToken -1020, securityHeaders -1010,
        // rateLimit -1000, bodyLimit -990, route middlewares 0,
        // rejectUnknownToken 9999. `securityHeaders` therefore runs after
        // `loadAuthToken` (so its superuser-IP 403 has no security headers)
        // but before the rate limiter and every route/handler 401 (which do
        // carry them).
        .layer(middleware::from_fn(security_headers))
        // `request_log` captures the auth id before `next` runs, so it must sit
        // inside `load_auth` (Go's activityLogger reads `e.Auth` after the
        // handler; the captured id is the same).
        .layer(middleware::from_fn_with_state(
            request_log,
            crate::request_log::middleware,
        ))
        .layer(middleware::from_fn_with_state(app, crate::auth::load_auth))
        // PocketBase's `middleware.LoadAuthContextFromCookie` analog: when no
        // Authorization header is present, lift the `pb_auth` cookie into it so
        // the token loader sees it.
        .layer(middleware::from_fn(auth_token_from_cookie))
        .layer(middleware::from_fn_with_state(cors_policy, cors))
        // Go's `net/http.ServeMux` canonicalizes the request path *before* any
        // PocketBase middleware runs, so its `307` carries none of the default
        // headers and is never CORS-processed. Staying outermost (added last)
        // reproduces that.
        .layer(middleware::from_fn(
            crate::public_static::canonical_path_redirect,
        ));

    (router, request_log_handle)
}

/// Cookie PocketBase's `LoadAuthContextFromCookie` helper reads.
///
/// The helper dates from the echo-based server (`middleware.LoadAuthContextFromCookie`);
/// PocketBase v0.42 no longer binds it globally, but the cookie name is part of
/// the public SSR contract.
pub const AUTH_COOKIE_NAME: &str = "pb_auth";

/// Lifts the `pb_auth` cookie into `Authorization` when the header is absent.
///
/// This is the observer-side equivalent of `middleware.LoadAuthContextFromCookie`:
/// the token loader then runs unchanged, so a cookie token is validated with
/// the same JWT rules and an expired/invalid value is treated as a guest token
/// (the later `rejectUnknownToken` answers 401, never 500). A malformed cookie
/// value is ignored rather than failing the request.
async fn auth_token_from_cookie(mut request: Request, next: Next) -> Response {
    if !request.headers().contains_key(header::AUTHORIZATION)
        && let Some(token) = cookie_value(request.headers(), AUTH_COOKIE_NAME)
        && let Ok(value) = HeaderValue::from_str(&format!("Bearer {token}"))
    {
        request.headers_mut().insert(header::AUTHORIZATION, value);
    }
    next.run(request).await
}

/// Value of a request cookie by name, without percent-decoding (Go returns the
/// raw cookie value).
fn cookie_value<'a>(headers: &'a axum::http::HeaderMap, name: &str) -> Option<&'a str> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    raw.split(';')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| key.trim() == name)
        .map(|(_, value)| value.trim())
        .filter(|value| !value.is_empty())
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    message: &'static str,
    code: u16,
    data: Value,
}

/// Dispatches `/api/health` manually so unsupported methods produce
/// PocketBase's 404 instead of Axum's 405 + `Allow` header.
async fn health_dispatch(State(app): State<Arc<App>>, request: Request) -> Response {
    match *request.method() {
        Method::GET => health(State(app), request).await,
        Method::HEAD => health_head(),
        Method::OPTIONS => preflight().await.into_response(),
        _ => method_not_found().await,
    }
}

/// `GET /api/health`
///
/// For guests/superusers without a valid token PocketBase returns
/// `{"code":200,"message":"API is healthy.","data":{}}`. The superuser-only
/// `canBackup`/`realIP` fields are implemented with auth in M3.
async fn health(State(app): State<Arc<App>>, request: Request) -> Response {
    let mut data = Value::Object(serde_json::Map::new());
    if request
        .extensions()
        .get::<crate::auth::AuthContext>()
        .is_some_and(|auth| auth.record.is_superuser())
    {
        let peer = request
            .extensions()
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .map(|info| info.0.ip().to_string())
            .unwrap_or_default();
        let settings = app.settings();
        let trusted = &settings.trusted_proxy.headers;
        let real_ip = trusted
            .iter()
            .find_map(|name| header_string(&request, name))
            .or_else(|| header_string(&request, "X-Forwarded-For"))
            .or_else(|| header_string(&request, "X-Real-IP"))
            .unwrap_or(peer);

        let mut headers = trusted.clone();
        headers.extend([
            "CF-Connecting-IP".to_owned(),
            "Fly-Client-IP".to_owned(),
            "X-Forwarded-For".to_owned(),
        ]);
        let possible_proxy_header = headers
            .iter()
            .find(|name| header_string(&request, name).is_some())
            .cloned()
            .unwrap_or_default();

        data = json!({
            "canBackup": true,
            "realIP": real_ip,
            "possibleProxyHeader": possible_proxy_header,
        });
    }
    (
        StatusCode::OK,
        Json(HealthResponse {
            message: "API is healthy.",
            code: 200,
            data,
        }),
    )
        .into_response()
}

fn header_string(request: &Request, name: &str) -> Option<String> {
    request
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// HEAD mirrors GET's status/headers/content-length without a body.
fn health_head() -> Response {
    let bytes = serde_json::to_vec(&HealthResponse {
        message: "API is healthy.",
        code: 200,
        data: json!({}),
    })
    .expect("health JSON is infallible");

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, crate::JSON_CONTENT_TYPE)
        .header(header::CONTENT_LENGTH, bytes.len())
        .body(Body::empty())
        .expect("static response")
}

/// Explicit OPTIONS response; PocketBase returns a bare 204 for CORS preflight.
async fn preflight() -> StatusCode {
    StatusCode::NO_CONTENT
}

/// PocketBase's router falls through to a generic 404 for unsupported methods
/// (e.g. `POST /api/health`), not a 405 with an `Allow` header.
async fn method_not_found() -> Response {
    ApiError::not_found().into_response()
}

/// PocketBase's catch-all for unmatched routes.
///
/// `GET`/`HEAD` first get a chance to be served from `--publicDir`, exactly
/// like the last-registered `GET /{path...}` static route in `examples/base`.
/// Everything else (including unsupported methods) keeps the generic
/// "requested resource wasn't found" envelope.
async fn public_or_not_found(State(app): State<Arc<App>>, request: Request) -> Response {
    if matches!(*request.method(), Method::GET | Method::HEAD) {
        crate::public_static::dispatch(app.as_ref(), request).await
    } else {
        ApiError::not_found().into_response()
    }
}

/// Compiled CORS allow-list (`apis.CORS`).
///
/// Entries are exact origins, `*`, or host wildcard patterns (`*` and `?`
/// segments). A wildcard entry echoes the request origin rather than `*`; an
/// unmatched origin gets no `Access-Control-Allow-Origin` header at all.
#[derive(Debug, Clone)]
struct CorsPolicy {
    origins: Vec<String>,
    patterns: Vec<Regex>,
}

impl CorsPolicy {
    fn new(origins: &[String]) -> Self {
        let mut patterns = Vec::new();
        for origin in origins {
            if origin == "*" {
                continue;
            }
            // Go's middleware QuoteMeta's the entry and then turns the escaped
            // `\*`/`\?` back into regex wildcards.
            let escaped = regex::escape(origin)
                .replace(r"\*", ".*")
                .replace(r"\?", ".");
            if let Ok(pattern) = Regex::new(&format!("^{escaped}$")) {
                patterns.push(pattern);
            }
        }
        Self {
            origins: origins.to_vec(),
            patterns,
        }
    }

    /// Returns the value for `Access-Control-Allow-Origin`, if allowed.
    fn allow_origin(&self, origin: &str) -> Option<String> {
        for allowed in &self.origins {
            if allowed == "*" {
                return Some("*".to_owned());
            }
            if allowed == origin || exact_wildcard_match(origin, allowed) {
                return Some(origin.to_owned());
            }
        }
        self.patterns
            .iter()
            .find(|pattern| pattern.is_match(origin))
            .map(|_| origin.to_owned())
    }
}

/// Go's `exactWildcardMatch`: compares scheme and equal-length host segments,
/// where a pattern segment of `*` matches any one segment.
fn exact_wildcard_match(domain: &str, pattern: &str) -> bool {
    let Some((domain_scheme, domain_host)) = domain.split_once("://") else {
        return false;
    };
    let Some((pattern_scheme, pattern_host)) = pattern.split_once("://") else {
        return false;
    };
    if domain_scheme != pattern_scheme || domain_host.len() > 253 {
        return false;
    }

    let domain_segments: Vec<&str> = domain_host.split('.').collect();
    let pattern_segments: Vec<&str> = pattern_host.split('.').collect();
    domain_segments.len() == pattern_segments.len()
        && domain_segments
            .iter()
            .zip(&pattern_segments)
            .all(|(domain, pattern)| *pattern == "*" || domain == pattern)
}

/// PocketBase's default CORS middleware (`apis/middlewares_cors.go`).
///
/// Methods are `GET,HEAD,PUT,PATCH,POST,DELETE`, no credentials/exposed headers
/// and no `Max-Age`. `Vary: Origin` is added to every response, and preflights
/// terminate with `204 No Content` without running the inner chain.
async fn cors(State(policy): State<CorsPolicy>, request: Request, next: Next) -> Response {
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let requested_headers = request
        .headers()
        .get(header::ACCESS_CONTROL_REQUEST_HEADERS)
        .cloned();
    let preflight = request.method() == Method::OPTIONS;

    let mut response = if preflight {
        Response::builder()
            .status(StatusCode::NO_CONTENT)
            .body(Body::empty())
            .expect("static response")
    } else {
        next.run(request).await
    };

    let headers = response.headers_mut();
    headers.append(header::VARY, HeaderValue::from_static("Origin"));

    let Some(origin) = origin else {
        return response;
    };
    let Some(allow_origin) = policy.allow_origin(&origin) else {
        return response;
    };
    let Ok(allow_origin) = HeaderValue::from_str(&allow_origin) else {
        return response;
    };
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, allow_origin);

    if preflight {
        // Axum's method router adds `Allow` to OPTIONS responses; PocketBase
        // returns a bare 204 for CORS preflight, so drop it.
        headers.remove(header::ALLOW);
        headers.append(
            header::VARY,
            HeaderValue::from_static("Access-Control-Request-Method"),
        );
        headers.append(
            header::VARY,
            HeaderValue::from_static("Access-Control-Request-Headers"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET,HEAD,PUT,PATCH,POST,DELETE"),
        );
        if let Some(value) = requested_headers {
            headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, value);
        }
    }

    response
}

/// Response marker set by the file handler once PocketBase's
/// `X-Frame-Options` deletion point is reached (it deletes the header only for
/// files that are actually served, not for early 403/404 rejections).
#[derive(Debug, Clone, Copy)]
pub(crate) struct ServedFileHeaders;

/// PocketBase's default security headers (`apis/middlewares.go`).
async fn security_headers(request: Request, next: Next) -> Response {
    let is_served_file = request.uri().path().starts_with("/api/files/")
        && request.uri().path() != "/api/files/token";
    let mut response = next.run(request).await;
    let served_file = is_served_file && response.extensions().get::<ServedFileHeaders>().is_some();
    apply_default_security_headers(&mut response, !served_file);
    response
}

/// Adds PocketBase's default security headers to `response`.
///
/// `with_frame_options` is `false` for raw served files (Go skips
/// `X-Frame-Options` for them).
pub(crate) fn apply_default_security_headers(response: &mut Response, with_frame_options: bool) {
    let headers = response.headers_mut();
    headers.insert(
        "x-xss-protection",
        HeaderValue::from_static("1; mode=block"),
    );
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    if with_frame_options {
        headers.insert("x-frame-options", HeaderValue::from_static("SAMEORIGIN"));
    }
    headers.insert(
        "cross-origin-opener-policy",
        HeaderValue::from_static("same-origin"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, header};
    use http_body::Body as _;
    use http_body_util::BodyExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tower::ServiceExt;

    static NEXT_DB_ID: AtomicU64 = AtomicU64::new(0);

    fn test_dir() -> std::path::PathBuf {
        let id = NEXT_DB_ID.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "ferrobase-api-test-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            id
        ))
    }

    async fn test_router() -> Router {
        let dir = test_dir();
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        test_router_with_config(config).await
    }

    async fn test_router_with_config(config: ferrobase_core::Config) -> Router {
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");
        router(Arc::new(app))
    }

    /// A router whose public directory contains `index.html`, `app.txt`, an
    /// empty `empty.txt` and a `docs/index.html` sub-page, plus decoy files
    /// under `/api` and `/_`.
    async fn static_router(index_fallback: bool) -> (Router, std::path::PathBuf) {
        let dir = test_dir();
        let public = dir.join("pb_public");
        std::fs::create_dir_all(public.join("docs")).expect("create public dir");
        std::fs::create_dir_all(public.join("api")).expect("create api dir");
        std::fs::create_dir_all(public.join("_")).expect("create dashboard dir");
        std::fs::write(
            public.join("index.html"),
            "<!doctype html><title>spa</title>",
        )
        .expect("write index");
        std::fs::write(public.join("app.txt"), "hello static").expect("write asset");
        std::fs::write(public.join("empty.txt"), "").expect("write empty asset");
        std::fs::write(
            public.join("docs/index.html"),
            "<!doctype html><title>docs</title>",
        )
        .expect("write docs index");
        std::fs::write(public.join("api/secret.txt"), "api decoy").expect("write api decoy");
        std::fs::write(public.join("_/secret.txt"), "dashboard decoy").expect("write ui decoy");

        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true)
            .with_public_dir(&public)
            .with_index_fallback(index_fallback);
        (test_router_with_config(config).await, public)
    }

    async fn body_text(response: Response) -> String {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    async fn body_json(response: Response) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).expect("json body")
    }

    #[tokio::test]
    async fn health_contract() {
        let response = test_router()
            .await
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
        assert_eq!(
            response.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
        assert_eq!(
            body_json(response).await,
            json!({"code": 200, "message": "API is healthy.", "data": {}})
        );
    }

    #[tokio::test]
    async fn unknown_route_matches_pocketbase_404() {
        let response = test_router()
            .await
            .oneshot(
                Request::builder()
                    .uri("/api/does-not-exist")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            body_json(response).await,
            json!({
                "status": 404,
                "message": "File not found.",
                "data": {},
            })
        );
    }

    #[tokio::test]
    async fn unknown_post_route_uses_the_generic_404() {
        let response = test_router()
            .await
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/does-not-exist")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            body_json(response).await,
            json!({
                "status": 404,
                "message": "The requested resource wasn't found.",
                "data": {},
            })
        );
    }

    #[tokio::test]
    async fn unsupported_method_falls_through_to_404() {
        let response = test_router()
            .await
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(response.headers().get(header::ALLOW).is_none());
        assert_eq!(
            body_json(response).await,
            json!({
                "status": 404,
                "message": "The requested resource wasn't found.",
                "data": {},
            })
        );
    }

    #[tokio::test]
    async fn admin_ui_is_served_at_mount_root() {
        let response = test_router()
            .await
            .oneshot(Request::builder().uri("/_/").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8_lossy(&bytes);
        assert!(html.contains("<!doctype html>"));
        assert!(html.contains("<title>Ferrobase</title>"));
    }

    #[tokio::test]
    async fn admin_ui_bare_mount_redirects() {
        let response = test_router()
            .await
            .oneshot(Request::builder().uri("/_").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(response.headers().get(header::LOCATION).unwrap(), "/_/");
    }

    #[tokio::test]
    async fn cors_adds_vary_and_wildcard_origin() {
        let response = test_router()
            .await
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .header(header::ORIGIN, "http://example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "*"
        );
        assert_eq!(response.headers().get(header::VARY).unwrap(), "Origin");
    }

    #[tokio::test]
    async fn cors_preflight_returns_204_without_inner_chain() {
        let response = test_router()
            .await
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .uri("/api/health")
                    .header(header::ORIGIN, "http://example.com")
                    .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_METHODS)
                .unwrap(),
            "GET,HEAD,PUT,PATCH,POST,DELETE"
        );
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
                .unwrap(),
            "authorization"
        );
        assert!(response.headers().get(header::ALLOW).is_none());
    }

    async fn cors_router(origins: &[&str]) -> Router {
        let dir = test_dir();
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true)
            .with_allowed_origins(origins.iter().copied());
        test_router_with_config(config).await
    }

    #[tokio::test]
    async fn cors_echoes_configured_origin_and_rejects_others() {
        let router = cors_router(&["https://app.example.com"]).await;

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .header(header::ORIGIN, "https://app.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "https://app.example.com"
        );
        assert!(response.headers().get(header::VARY).unwrap() == "Origin");
        // PocketBase's CORS config never enables credentials.
        assert!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
                .is_none()
        );

        let response = router
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .header(header::ORIGIN, "https://evil.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none()
        );
    }

    #[tokio::test]
    async fn cors_preflight_honors_configured_origins() {
        let router = cors_router(&["https://app.example.com"]).await;

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .uri("/api/health")
                    .header(header::ORIGIN, "https://app.example.com")
                    .header(
                        header::ACCESS_CONTROL_REQUEST_HEADERS,
                        "authorization,content-type",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "https://app.example.com"
        );
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_METHODS)
                .unwrap(),
            "GET,HEAD,PUT,PATCH,POST,DELETE"
        );
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
                .unwrap(),
            "authorization,content-type"
        );
        assert!(response.headers().get(header::ALLOW).is_none());

        let response = router
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .uri("/api/health")
                    .header(header::ORIGIN, "https://evil.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none()
        );
        assert!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_METHODS)
                .is_none()
        );
    }

    #[tokio::test]
    async fn cors_treats_an_empty_origin_as_no_origin() {
        let response = test_router()
            .await
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .uri("/api/health")
                    .header(header::ORIGIN, "")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(response.headers().get(header::VARY).unwrap(), "Origin");
        assert!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none()
        );
        assert!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_METHODS)
                .is_none()
        );
    }

    #[tokio::test]
    async fn cors_wildcard_patterns_echo_the_request_origin() {
        let router = cors_router(&["https://*.example.com"]).await;
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .header(header::ORIGIN, "https://api.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "https://api.example.com"
        );
    }

    #[test]
    fn exact_wildcard_match_requires_equal_scheme_and_segments() {
        assert!(exact_wildcard_match(
            "https://api.example.com",
            "https://*.example.com"
        ));
        assert!(!exact_wildcard_match(
            "http://api.example.com",
            "https://*.example.com"
        ));
        assert!(!exact_wildcard_match(
            "https://example.com",
            "https://*.example.com"
        ));
    }

    #[tokio::test]
    async fn default_public_dir_is_the_executable_sibling() {
        // PocketBase's default static dir is `<executable dir>/pb_public`
        // (`examples/base/main.go:defaultPublicDir`); a deployment that copies
        // `pb_public` next to the binary must keep working.
        let dir = test_dir();
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let expected = ferrobase_core::default_public_dir().expect("executable dir");
        assert_eq!(config.public_dir, expected);

        std::fs::create_dir_all(&expected).expect("create default public dir");
        let name = format!(
            "ferrobase-default-public-{}-{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        );
        let path = expected.join(&name);
        std::fs::write(&path, "served from the executable directory").expect("write asset");

        let router = test_router_with_config(config).await;
        let response = router
            .oneshot(
                Request::builder()
                    .uri(format!("/{name}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = body_text(response).await;
        let _ = std::fs::remove_file(&path);

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "served from the executable directory");
    }

    #[tokio::test]
    async fn public_dir_serves_index_and_static_files() {
        let (router, _) = static_router(true).await;

        let response = router
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        assert!(body_text(response).await.contains("<title>spa</title>"));

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/app.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            response.headers().get(header::ACCEPT_RANGES).unwrap(),
            "bytes"
        );
        assert!(response.headers().contains_key(header::LAST_MODIFIED));
        assert_eq!(body_text(response).await, "hello static");

        // `.../index.html` is canonicalized to its directory form.
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/index.html")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(response.headers().get(header::LOCATION).unwrap(), "/");
    }

    #[tokio::test]
    async fn public_static_honors_if_match_and_if_unmodified_since() {
        let (router, _) = static_router(true).await;
        let baseline = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/app.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(baseline.status(), StatusCode::OK);
        let last_modified = baseline
            .headers()
            .get(header::LAST_MODIFIED)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();

        // Go sets no ETag for static files, so any `If-Match` (except `*`)
        // can never match: `http.ServeContent` answers `412` with the
        // `Last-Modified` header, `Content-Length: 0` and no `Accept-Ranges`.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/app.txt")
                    .header(header::IF_MATCH, "\"does-not-match\"")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
        assert_eq!(response.headers().get(header::CONTENT_LENGTH).unwrap(), "0");
        assert_eq!(
            response.headers().get(header::LAST_MODIFIED).unwrap(),
            last_modified.as_str()
        );
        assert!(!response.headers().contains_key(header::ACCEPT_RANGES));
        assert_eq!(body_text(response).await, "");

        // The same precondition over HEAD has no body and, like every HEAD
        // response where nothing was written, no `Content-Length`.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::HEAD)
                    .uri("/app.txt")
                    .header(header::IF_MATCH, "\"does-not-match\"")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
        assert!(!response.headers().contains_key(header::CONTENT_LENGTH));
        assert_eq!(
            response.headers().get(header::LAST_MODIFIED).unwrap(),
            last_modified.as_str()
        );
        assert!(body_text(response).await.is_empty());

        // `If-Match: *` always proceeds.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/app.txt")
                    .header(header::IF_MATCH, "*")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_text(response).await, "hello static");

        // An `If-Unmodified-Since` older than the file mtime fails with 412.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/app.txt")
                    .header(header::IF_UNMODIFIED_SINCE, "Thu, 01 Jan 1970 00:00:00 GMT")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
        assert_eq!(response.headers().get(header::CONTENT_LENGTH).unwrap(), "0");

        // The file's own (second-truncated) Last-Modified is not "modified
        // since", so it proceeds.
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/app.txt")
                    .header(header::IF_UNMODIFIED_SINCE, last_modified.as_str())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn public_static_304_has_no_content_length_or_accept_ranges() {
        let (router, _) = static_router(true).await;

        for method in [Method::GET, Method::HEAD] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method.clone())
                        .uri("/app.txt")
                        .header(header::IF_NONE_MATCH, "*")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_MODIFIED, "{method}");
            // Go's `writeNotModified` deletes Content-Type and Content-Length
            // and leaves `Accept-Ranges` unset; Last-Modified survives.
            assert!(!response.headers().contains_key(header::CONTENT_LENGTH));
            assert!(!response.headers().contains_key(header::CONTENT_TYPE));
            assert!(!response.headers().contains_key(header::ACCEPT_RANGES));
            assert!(response.headers().contains_key(header::LAST_MODIFIED));
        }
    }

    #[tokio::test]
    async fn public_dir_index_fallback_serves_spa_routes() {
        let (router, _) = static_router(true).await;

        for path in ["/collections/abc", "/assets/missing.js"] {
            let response = router
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert!(
                body_text(response).await.contains("<title>spa</title>"),
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn public_dir_without_index_fallback_returns_404_for_missing_paths() {
        let (router, _) = static_router(false).await;

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/collections/abc")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
        assert!(response.headers().get(header::LAST_MODIFIED).is_none());
        assert_eq!(
            body_json(response).await,
            json!({"status": 404, "message": "File not found.", "data": {}})
        );

        // Existing files are still served, and `/` still renders index.html.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/app.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = router
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(body_text(response).await.contains("<title>spa</title>"));
    }

    #[tokio::test]
    async fn public_dir_serves_unmatched_api_paths_but_never_the_dashboard() {
        let (router, _) = static_router(true).await;

        // Go's catch-all `GET /{path...}` runs after every API route, so an
        // unregistered `/api/...` path is resolved against `pb_public` (even
        // when that means serving a file that happens to live under
        // `<publicDir>/api/`). API routes themselves match first.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/secret.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_text(response).await, "api decoy");

        // A missing `/api/...` path falls back to the SPA index, not to the
        // `File not found.` envelope.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/nope")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(body_text(response).await.contains("<title>spa</title>"));

        // The embedded dashboard keeps its own route: `/_` is never answered
        // from `pb_public`, even for a path that does not exist in the UI.
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/_/secret.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let text = body_text(response).await;
        assert!(!text.contains("dashboard decoy"));
        assert!(text.contains("File not found."));
    }

    #[tokio::test]
    async fn unmatched_file_routes_fall_through_to_the_spa() {
        let (router, _) = static_router(true).await;

        // D29: Go binds only `POST /api/files/token`; GET/HEAD reach the
        // static catch-all and serve the SPA index when one exists.
        for method in [Method::GET, Method::HEAD] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method.clone())
                        .uri("/api/files/token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{method}");
            assert_eq!(
                response.headers().get(header::CONTENT_TYPE).unwrap(),
                "text/html; charset=utf-8",
                "{method}"
            );
            let body = body_text(response).await;
            if method == Method::HEAD {
                assert!(body.is_empty(), "HEAD must not send a body");
            } else {
                assert!(body.contains("<title>spa</title>"), "{method}");
            }
        }

        // D30: an empty trailing `filename` segment does not match the
        // three-parameter file route, so it also falls through to the SPA.
        for path in [
            "/api/files/posts/rec1234567890/",
            "/api/files/posts/rec1234567890/pic.png/",
            "/api/files/posts/rec1234567890",
        ] {
            let response = router
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert!(
                body_text(response).await.contains("<title>spa</title>"),
                "{path}"
            );
        }

        // The matched three-parameter route must keep its own 404 instead of
        // serving the SPA for missing records/collections.
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/api/files/compat/nope/missing.png")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = body_text(response).await;
        assert!(!body.contains("<title>spa</title>"));
        assert!(body.contains("Missing or invalid collection context."));
    }

    #[tokio::test]
    async fn public_dir_handles_methods_directories_and_head() {
        let (router, _) = static_router(false).await;

        // Non-GET/HEAD methods never serve files.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/app.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            body_json(response).await,
            json!({
                "status": 404,
                "message": "The requested resource wasn't found.",
                "data": {},
            })
        );

        // Directories are canonical with a trailing slash.
        let response = router
            .clone()
            .oneshot(Request::builder().uri("/docs").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(response.headers().get(header::LOCATION).unwrap(), "/docs/");

        // A HEAD redirect carries `Location` but no `Content-Length`, because
        // PocketBase's `Event.Redirect` writes no body.
        for path in ["/docs", "/index.html", "/app.txt/"] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::HEAD)
                        .uri(path)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY, "{path}");
            assert!(response.headers().contains_key(header::LOCATION), "{path}");
            assert!(
                !response.headers().contains_key(header::CONTENT_LENGTH),
                "{path}"
            );
            assert!(body_text(response).await.is_empty(), "{path}");
        }

        // GET keeps the server-computed `Content-Length: 0` for the same
        // redirects.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/index.html")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(response.headers().get(header::CONTENT_LENGTH).unwrap(), "0");

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/docs/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(body_text(response).await.contains("<title>docs</title>"));

        // HEAD keeps the GET headers/content length but no body.
        let response = router
            .oneshot(
                Request::builder()
                    .method(Method::HEAD)
                    .uri("/app.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_LENGTH).unwrap(),
            "12"
        );
        assert!(body_text(response).await.is_empty());
    }

    #[tokio::test]
    async fn public_dir_supports_conditional_and_range_requests() {
        let (router, _) = static_router(false).await;

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/app.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let last_modified = response
            .headers()
            .get(header::LAST_MODIFIED)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/app.txt")
                    .header(header::IF_MODIFIED_SINCE, last_modified)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert!(body_text(response).await.is_empty());

        let response = router
            .oneshot(
                Request::builder()
                    .uri("/app.txt")
                    .header(header::RANGE, "bytes=0-4")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 0-4/12"
        );
        assert_eq!(body_text(response).await, "hello");
    }

    #[tokio::test]
    async fn static_dot_segments_get_307_like_the_serve_mux() {
        let (router, _) = static_router(true).await;

        // Go's ServeMux cleans the escaped path before routing and answers
        // `307` with an HTML body. The redirect bypasses every PocketBase
        // middleware, so none of the default headers are present.
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/assets/../api/secret.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            response.headers().get(header::LOCATION).unwrap(),
            "/api/secret.txt"
        );
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            response.headers().get(header::CONTENT_LENGTH).unwrap(),
            "51"
        );
        assert!(!response.headers().contains_key("vary"));
        assert!(!response.headers().contains_key("x-frame-options"));
        assert!(!response.headers().contains_key("x-content-type-options"));
        assert_eq!(
            body_text(response).await,
            "<a href=\"/api/secret.txt\">Temporary Redirect</a>.\n\n"
        );
    }

    #[tokio::test]
    async fn static_dot_segments_head_and_post_match_redirect_shapes() {
        let (router, _) = static_router(true).await;

        // HEAD: same headers as GET but Go wrote no body, so no
        // `Content-Length` and no body bytes.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::HEAD)
                    .uri("/assets/../api/secret.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            response.headers().get(header::LOCATION).unwrap(),
            "/api/secret.txt"
        );
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        assert!(!response.headers().contains_key(header::CONTENT_LENGTH));
        assert!(body_text(response).await.is_empty());

        // Non-GET/HEAD: `Location` plus an empty body (`Content-Length: 0`),
        // no `Content-Type`.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/assets/../api/secret.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            response.headers().get(header::LOCATION).unwrap(),
            "/api/secret.txt"
        );
        assert!(!response.headers().contains_key(header::CONTENT_TYPE));
        assert_eq!(response.headers().get(header::CONTENT_LENGTH).unwrap(), "0");
        assert!(body_text(response).await.is_empty());

        // Canonicalization also runs before API routing, so a path that only
        // matches a registered route after cleaning is redirected first.
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/api/../api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            response.headers().get(header::LOCATION).unwrap(),
            "/api/health"
        );
    }

    #[tokio::test]
    async fn static_files_stream_and_range_seek() {
        let (router, public) = static_router(true).await;
        // 4 MiB is large enough that a buffered body is an obvious size hint
        // change; the assertion below is the direct streaming check.
        let payload: Vec<u8> = (0..4 * 1024 * 1024)
            .map(|index| (index % 251) as u8)
            .collect();
        std::fs::write(public.join("big.bin"), &payload).expect("write big asset");

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/big.bin")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_LENGTH).unwrap(),
            payload.len().to_string().as_str()
        );
        assert!(
            response.body().size_hint().exact().is_none(),
            "static files must stream from disk instead of being read into memory"
        );
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.as_ref(), payload.as_slice());

        let response = router
            .oneshot(
                Request::builder()
                    .uri("/big.bin")
                    .header(header::RANGE, "bytes=1048570-1048599")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response.headers().get(header::CONTENT_LENGTH).unwrap(),
            "30"
        );
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.as_ref(), &payload[1_048_570..1_048_600]);
    }

    #[tokio::test]
    async fn static_dot_segments_preserve_query_and_encoded_dots() {
        let (router, _) = static_router(true).await;

        // The query string is carried into `Location` and HTML-escaped in the
        // body (`&` -> `&amp;`), like Go's `http.Redirect`.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/../app.txt?a=1&b=2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            response.headers().get(header::LOCATION).unwrap(),
            "/app.txt?a=1&b=2"
        );
        assert_eq!(
            body_text(response).await,
            "<a href=\"/app.txt?a=1&amp;b=2\">Temporary Redirect</a>.\n\n"
        );

        // Repeated slashes and `.` segments are cleaned; a trailing slash is
        // preserved.
        for (path, location) in [
            ("/docs//", "/docs/"),
            ("/docs/./", "/docs/"),
            ("/docs/..", "/"),
            ("/./app.txt", "/app.txt"),
        ] {
            let response = router
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT, "{path}");
            assert_eq!(
                response.headers().get(header::LOCATION).unwrap(),
                location,
                "{path}"
            );
        }

        // Percent-encoded dot segments are *not* canonicalized by the mux:
        // they decode inside the static handler and serve the cleaned target.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/%2E%2E/api/secret.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key(header::LOCATION));
        assert_eq!(body_text(response).await, "api decoy");

        // An encoded traversal that escapes the root falls back to the SPA
        // index, exactly like Go's `filepath.Clean` + traversal check.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/%2E%2E/app.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(body_text(response).await.contains("<title>spa</title>"));

        // Normal paths are untouched.
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/app.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_text(response).await, "hello static");
    }

    #[tokio::test]
    async fn static_unsatisfiable_range_matches_serve_content_errors() {
        let (router, _) = static_router(false).await;

        // `bytes=1000-` on a 12-byte file: Go's `errNoOverlap` path.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/app.txt")
                    .header(header::RANGE, "bytes=1000-")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            response.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes */12"
        );
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            response.headers().get(header::CONTENT_LENGTH).unwrap(),
            "33"
        );
        assert!(!response.headers().contains_key(header::ACCEPT_RANGES));
        assert!(!response.headers().contains_key(header::LAST_MODIFIED));
        assert_eq!(
            body_text(response).await,
            "invalid range: failed to overlap\n"
        );

        // HEAD keeps the error headers and the body-derived length, but sends
        // no bytes.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::HEAD)
                    .uri("/app.txt")
                    .header(header::RANGE, "bytes=1000-")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            response.headers().get(header::CONTENT_LENGTH).unwrap(),
            "33"
        );
        assert_eq!(
            response.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes */12"
        );
        assert!(body_text(response).await.is_empty());

        // Malformed/mis-ordered ranges use the plain `invalid range` text and
        // omit `Content-Range`.
        for value in ["items=0-5", "bytes=abc", "bytes=5-2", "bytes=0-1,xyz"] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/app.txt")
                        .header(header::RANGE, value)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::RANGE_NOT_SATISFIABLE,
                "{value}"
            );
            assert!(
                !response.headers().contains_key(header::CONTENT_RANGE),
                "{value}"
            );
            assert_eq!(
                response.headers().get(header::CONTENT_LENGTH).unwrap(),
                "14",
                "{value}"
            );
            assert_eq!(body_text(response).await, "invalid range\n", "{value}");
        }

        // Multiple ranges that all miss the representation are unsatisfiable
        // too (Go only errors when no range overlaps).
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/app.txt")
                    .header(header::RANGE, "bytes=200-300,400-500")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            response.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes */12"
        );
        assert_eq!(
            body_text(response).await,
            "invalid range: failed to overlap\n"
        );
    }

    #[tokio::test]
    async fn static_range_edge_cases_match_serve_content() {
        let (router, _) = static_router(false).await;

        // Go 1.22+ ignores a Range header on an empty file and returns 200.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/empty.txt")
                    .header(header::RANGE, "bytes=0-")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers().get(header::CONTENT_LENGTH).unwrap(), "0");
        assert!(response.headers().contains_key(header::ACCEPT_RANGES));
        assert!(body_text(response).await.is_empty());

        // A malformed range is still an error for an empty file.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/empty.txt")
                    .header(header::RANGE, "bytes=abc")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(body_text(response).await, "invalid range\n");

        // `bytes=-0` is a legal zero-length suffix range: 206 with Go's
        // (deliberately odd) `bytes 12-11/12` Content-Range.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/app.txt")
                    .header(header::RANGE, "bytes=-0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 12-11/12"
        );
        assert_eq!(response.headers().get(header::CONTENT_LENGTH).unwrap(), "0");
        assert!(body_text(response).await.is_empty());

        // Two satisfiable ranges produce Go's multipart/byteranges response.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/app.txt")
                    .header(header::RANGE, "bytes=0-0,1-1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert!(
            content_type.starts_with("multipart/byteranges; boundary="),
            "{content_type}"
        );
        let content_length: usize = response
            .headers()
            .get(header::CONTENT_LENGTH)
            .unwrap()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let body = body_text(response).await;
        assert_eq!(body.len(), content_length);
        assert!(body.contains("Content-Range: bytes 0-0/12\r\n"));
        assert!(body.contains("Content-Range: bytes 1-1/12\r\n"));

        // Range flood protection: combined range size above the file size is
        // ignored and the whole representation is served.
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/app.txt")
                    .header(header::RANGE, "bytes=0-11,0-11")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_LENGTH).unwrap(),
            "12"
        );
        assert_eq!(body_text(response).await, "hello static");
    }

    #[tokio::test]
    async fn static_if_range_requires_the_exact_mtime_second() {
        let (router, _) = static_router(false).await;

        let last_modified = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/app.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .headers()
            .get(header::LAST_MODIFIED)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let modified = httpdate::parse_http_date(&last_modified).unwrap();

        // Matching `If-Range` date -> partial content.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/app.txt")
                    .header(header::RANGE, "bytes=0-4")
                    .header(header::IF_RANGE, last_modified.as_str())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(body_text(response).await, "hello");

        // Go compares whole seconds for equality, so a date one second newer
        // (or older) fails the If-Range check and the full body is served.
        for offset in [
            std::time::Duration::from_secs(1),
            std::time::Duration::from_secs(3600),
        ] {
            let future = ModifiedFuture(modified + offset);
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/app.txt")
                        .header(header::RANGE, "bytes=0-4")
                        .header(header::IF_RANGE, future.to_string())
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(body_text(response).await, "hello static");
        }

        let past = ModifiedFuture(modified - std::time::Duration::from_secs(1));
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/app.txt")
                    .header(header::RANGE, "bytes=0-4")
                    .header(header::IF_RANGE, past.to_string())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_text(response).await, "hello static");
    }

    /// Formats an `If-Range` date the way `http.TimeFormat` does.
    struct ModifiedFuture(std::time::SystemTime);

    impl std::fmt::Display for ModifiedFuture {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str(&httpdate::fmt_http_date(self.0))
        }
    }
}
