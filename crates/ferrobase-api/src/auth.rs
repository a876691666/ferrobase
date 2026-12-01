//! Request authentication middleware.
//!
//! Mirrors PocketBase's global `loadAuthToken` + `rejectUnknownToken` pair:
//! - an empty `Authorization` header leaves the request as a guest;
//! - a valid auth token is loaded into request extensions;
//! - a non-empty invalid/expired token is *marked* and left for
//!   [`reject_unknown_token`], which runs after the rate limiter exactly like
//!   Go's priority ordering (`loadAuthToken` -1020, `rateLimit` -1000,
//!   `rejectUnknownToken` 9999).
//!
//! The split matters for parity: upstream treats an invalid/expired token as a
//! guest while the rate limiter runs, so the request still consumes a guest
//! bucket before the 401 is produced. Rejecting from `load_auth` (before the
//! limiter) skipped that consumption for every non-GET request.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use ferrobase_auth::jwt::{self, TokenType};
use ferrobase_core::App;
use ferrobase_schema::{Collection, quote_identifier};

use crate::error::ApiError;

/// Minimal authenticated record loaded from an auth collection.
#[derive(Debug, Clone)]
pub struct AuthRecord {
    /// Record id.
    pub id: String,
    /// Owning collection id.
    pub collection_id: String,
    /// Owning collection name.
    pub collection_name: String,
}

impl AuthRecord {
    /// Returns `true` for `_superusers` records.
    #[must_use]
    pub fn is_superuser(&self) -> bool {
        self.collection_name == "_superusers"
    }
}

/// Authentication context attached to a request.
#[derive(Debug, Clone)]
pub struct AuthContext {
    /// Loaded record.
    pub record: AuthRecord,
    /// Raw token (without the optional `Bearer ` prefix).
    pub token: String,
}

/// Extracts PocketBase's raw token, accepting an optional `Bearer ` prefix.
#[must_use]
pub fn token_from_headers(headers: &axum::http::HeaderMap) -> String {
    let raw = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();

    if raw.len() > 7 && raw[..7].eq_ignore_ascii_case("Bearer ") {
        raw[7..].to_owned()
    } else {
        raw.to_owned()
    }
}

/// Marker inserted by [`load_auth`] when the request carried a non-empty token
/// that could not be resolved to an auth record (invalid, expired or revoked).
///
/// Go's `loadAuthToken` keeps `e.Auth = nil` in that case and lets the request
/// continue as a guest; the rejection happens later in `rejectUnknownToken`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UnknownAuthToken;

/// Global auth middleware.
pub async fn load_auth(State(app): State<Arc<App>>, mut request: Request, next: Next) -> Response {
    let token = token_from_headers(request.headers());
    if token.is_empty() {
        return next.run(request).await;
    }

    match load_record(&app, &token).await {
        Ok(Some(context)) => {
            if context.record.is_superuser() && !superuser_ip_allowed(&app, &request) {
                return ApiError::forbidden("")
                    .with_raw_data(serde_json::json!("superuser IP is not whitelisted"))
                    .into_response();
            }
            request.extensions_mut().insert(context);
            next.run(request).await
        }
        // PocketBase's `loadAuthToken` never errors on an unknown token: it
        // logs and continues with `e.Auth = nil`, so the rate limiter still
        // evaluates the request against the guest audience. The 401 is emitted
        // later by `rejectUnknownToken` (priority 9999), which runs after the
        // rate limiter but before the route action.
        Ok(None) | Err(_) => {
            request.extensions_mut().insert(UnknownAuthToken);
            next.run(request).await
        }
    }
}

/// Go's `rejectUnknownToken` global middleware.
///
/// Runs after the rate limiter (see [`crate::router::router`]) but before the
/// route handlers, so an invalid/expired token consumes a guest bucket first.
/// Routes that Go guards with a priority-0 auth middleware (`RequireAuth`,
/// `RequireSuperuserAuth`, `RequireSameCollectionContextAuth`) are delegated to
/// their handler: that middleware runs *before* `rejectUnknownToken` upstream,
/// so the route-specific 401/403/404 must win.
pub async fn reject_unknown_token(request: Request, next: Next) -> Response {
    if request.extensions().get::<UnknownAuthToken>().is_none() {
        return next.run(request).await;
    }

    if route_has_auth_middleware(request.method().as_str(), request.uri().path()) {
        return next.run(request).await;
    }

    unauthorized_unknown_token()
}

/// Go's `rejectUnknownToken` 401 envelope.
///
/// The security headers are added by the surrounding `security_headers` layer,
/// exactly like Go's middleware chain (this layer sits inside it).
fn unauthorized_unknown_token() -> Response {
    ApiError::unauthorized("Missing or invalid authentication.").into_response()
}

/// Whether Go binds an auth middleware (priority 0) to this route.
///
/// `bindSettingsApi`/`bindCollectionApi`/`bindLogsApi`/`bindCronApi`/
/// `bindSQLApi` bind `RequireSuperuserAuth`; `bindFileApi` binds `RequireAuth`
/// on `POST /api/files/token`; the record auth routes bind
/// `RequireSameCollectionContextAuth` (auth-refresh, request-email-change) and
/// `RequireSuperuserAuth` (impersonate). Record CRUD and the remaining record
/// auth routes have no route auth middleware, so `rejectUnknownToken` wins
/// there.
fn route_has_auth_middleware(method: &str, path: &str) -> bool {
    let segments = split_path(path);

    match segments.as_slice() {
        ["api", "settings", ..] => true,
        ["api", "collections", rest @ ..] => collection_route_has_auth_middleware(rest),
        ["api", "logs", ..] => true,
        ["api", "crons", ..] => true,
        ["api", "sql"] => true,
        ["api", "files", "token"] => method == "POST",
        ["api", "backups", rest @ ..] => backup_route_has_auth_middleware(method, rest),
        _ => false,
    }
}

/// `/api/collections` and its superuser-guarded sub-routes.
fn collection_route_has_auth_middleware(rest: &[&str]) -> bool {
    match rest {
        // `GET/POST /api/collections`.
        [] => true,
        // `PUT /api/collections/import` + `GET /api/collections/meta/*`.
        ["import"] | ["meta", ..] => true,
        // `GET/PATCH/DELETE /api/collections/{collection}`.
        [_collection] => true,
        // `DELETE /api/collections/{collection}/truncate`.
        [_collection, "truncate"] => true,
        // `POST /api/collections/{collection}/auth-refresh`,
        // `.../request-email-change` and `.../impersonate/{id}`.
        [_collection, "auth-refresh" | "request-email-change"] => true,
        [_collection, "impersonate", _id] => true,
        // Everything else (`.../records*`, the other auth routes) is handled by
        // a route without a priority-0 auth middleware.
        _ => false,
    }
}

/// The backup routes that bind `RequireSuperuserAuth` (the download route
/// relies on a superuser file token instead).
fn backup_route_has_auth_middleware(method: &str, rest: &[&str]) -> bool {
    matches!(
        (method, rest),
        ("GET" | "POST", []) | ("POST", ["upload"]) | ("DELETE", [_]) | ("POST", [_, "restore"])
    )
}

/// Splits a request path into non-empty segments.
fn split_path(path: &str) -> Vec<&str> {
    path.split('/')
        .filter(|segment| !segment.is_empty())
        .collect()
}

async fn load_record(app: &App, token: &str) -> Result<Option<AuthContext>, String> {
    let now = ferrobase_auth::now_unix();
    let claims = jwt::verify_unverified(token, now).map_err(|err| err.to_string())?;
    claims
        .validate_record_claims()
        .map_err(|err| err.to_string())?;

    let collection_id = claims
        .collection_id
        .clone()
        .ok_or_else(|| "missing collection id".to_owned())?;
    let collection = app
        .collection(&collection_id)
        .ok_or_else(|| "unknown collection".to_owned())?;

    if !matches!(
        collection.collection_type,
        ferrobase_schema::CollectionType::Auth
    ) {
        return Err("not an auth collection".to_owned());
    }

    let secret = collection
        .options
        .as_auth()
        .map_err(|err| err.to_string())?
        .auth_token
        .secret
        .clone();
    let token_key = load_token_key(app, &collection, &claims.id).await?;

    jwt::verify_record_token_at(token, &token_key, &secret, &[TokenType::Auth], now)
        .map_err(|err| err.to_string())?;

    Ok(Some(AuthContext {
        record: AuthRecord {
            id: claims.id,
            collection_id: collection.id.clone(),
            collection_name: collection.name.clone(),
        },
        token: token.to_owned(),
    }))
}

pub(crate) async fn load_token_key(
    app: &App,
    collection: &Collection,
    record_id: &str,
) -> Result<String, String> {
    let table = quote_identifier(&collection.name);
    let sql = format!("SELECT tokenKey FROM {table} WHERE id = ?1");
    let id = record_id.to_owned();

    app.db()
        .with_conn_retry(move |conn| {
            conn.query_row(&sql, rusqlite::params![id], |row| row.get::<_, String>(0))
                .map_err(|err| match err {
                    rusqlite::Error::QueryReturnedNoRows => rusqlite::Error::QueryReturnedNoRows,
                    other => other,
                })
        })
        .await
        .map_err(|err| err.to_string())
}

/// Checks `settings.superuserIPs` against the request's real IP.
///
/// An empty whitelist allows every IP; a non-empty list requires an exact IP or
/// CIDR match. Mirrors Go's `superuserIPsWhitelist` middleware and the check in
/// `recordAuthResponse`.
#[must_use]
pub fn superuser_ip_allowed(app: &App, request: &Request) -> bool {
    let allowed = &app.settings().superuser_ips;
    if allowed.is_empty() {
        return true;
    }
    crate::request_log::client_ip(app, request)
        .is_some_and(|ip| crate::rate_limit::is_ip_in_list(allowed, &ip))
}

/// Requires the request to carry a superuser token.
pub fn require_superuser(request: &Request) -> Result<&AuthContext, ApiError> {
    let Some(context) = request.extensions().get::<AuthContext>() else {
        return Err(ApiError::unauthorized(
            "The request requires valid record authorization token.",
        ));
    };

    if !context.record.is_superuser() {
        return Err(ApiError::forbidden(
            "The authorized record is not allowed to perform this action.",
        ));
    }

    Ok(context)
}

/// Lifetime used by tests when fabricating tokens.
pub const TEST_TOKEN_LIFETIME: Duration = Duration::from_secs(3600);
