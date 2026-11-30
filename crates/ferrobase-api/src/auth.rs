//! Request authentication middleware.
//!
//! Mirrors PocketBase's global `loadAuthToken` + `rejectUnknownToken` pair:
//! - an empty `Authorization` header leaves the request as a guest;
//! - a valid auth token is loaded into request extensions;
//! - a non-empty invalid/expired token is rejected with a 401 envelope.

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
        // PocketBase's route auth middleware (priority 0) runs before the
        // global `rejectUnknownToken` (priority 9999), so routes like
        // `/api/settings` or `/auth-refresh` produce their own 401 message.
        // Other routes fall back to the generic 401.
        //
        // Both classes run after `securityHeaders`, so the 401s produced here
        // (outside the security-headers layer) must carry the headers
        // explicitly; the superuser-IP 403 above intentionally does not
        // (Go's `loadAuthToken` returns it before `securityHeaders`).
        Ok(None) | Err(_) => {
            // `POST /auth-refresh` is bound with `RequireSameCollectionContextAuth`
            // (priority 0): an invalid/expired token on an existing collection
            // yields the route-specific 401. An unknown collection is rejected
            // earlier by `collectionPathRateLimit` (404), so it falls through
            // to the handler.
            if is_auth_refresh_route(&request)
                && auth_refresh_collection(&app, request.uri().path()).is_some()
            {
                return crate::router::with_security_headers(
                    ApiError::unauthorized(
                        "The request requires valid record authorization token.",
                    )
                    .into_response(),
                );
            }
            // Reject before handlers that may write: running the handler first
            // can persist a record and only then replace the response with 401.
            if !matches!(
                *request.method(),
                axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
            ) {
                return crate::router::with_security_headers(
                    ApiError::unauthorized("Missing or invalid authentication.").into_response(),
                );
            }
            let response = next.run(request).await;
            if response.status() == axum::http::StatusCode::UNAUTHORIZED {
                response
            } else {
                crate::router::with_security_headers(
                    ApiError::unauthorized("Missing or invalid authentication.").into_response(),
                )
            }
        }
    }
}

/// Returns `true` for `POST /api/collections/{collection}/auth-refresh`.
fn is_auth_refresh_route(request: &Request) -> bool {
    request.method() == axum::http::Method::POST
        && auth_refresh_collection_name(request.uri().path()).is_some()
}

/// Returns the existing collection (auth or not) addressed by an auth-refresh
/// path, matching Go's middleware order (unknown collection -> 404 first).
fn auth_refresh_collection(app: &App, path: &str) -> Option<Arc<Collection>> {
    let name = auth_refresh_collection_name(path)?;
    app.collection(name)
}

/// Extracts the collection name from an `/api/collections/{name}/auth-refresh`
/// path (the percent-decoded form is unnecessary: collection names are
/// restricted to word characters).
fn auth_refresh_collection_name(path: &str) -> Option<&str> {
    path.strip_prefix("/api/collections/")?
        .strip_suffix("/auth-refresh")
        .filter(|name| !name.is_empty() && !name.contains('/'))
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
        .with_conn(move |conn| {
            conn.query_row(&sql, [id], |row| row.get::<_, String>(0))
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
