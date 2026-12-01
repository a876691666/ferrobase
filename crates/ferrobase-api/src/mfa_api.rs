//! MFA session checks shared by the auth endpoints (`apis/record_helpers.go`).
//!
//! PocketBase v0.42.3 MFA is *not* an authenticator-app challenge. When a
//! collection enables `mfa`, a successful first-factor authentication creates a
//! short-lived `_mfas` record and answers:
//!
//! ```text
//! 401 {"mfaId":"..."}
//! ```
//!
//! The client then repeats an auth call with a **different** enabled method
//! (`password`, `oauth2` or `otp`) plus the same `mfaId`; the second success
//! consumes the session and issues the regular `{token, record}` response.
//!
//! The state machine mirrors Go's `checkMFA`:
//!
//! 1. no `mfaId` and the MFA rule matches → create an `_mfas` row, return its id;
//! 2. unknown or expired id → `400 Invalid or expired MFA session.` (expired
//!    rows are deleted);
//! 3. id for another record/collection → `400 Invalid MFA session.`;
//! 4. same auth method reused → `400 A different authentication method is
//!    required.`;
//! 5. otherwise delete the session and let the auth response continue.

use std::time::Duration;

use ferrobase_auth::mfa::MfaSession;
use ferrobase_core::App;
use ferrobase_schema::{Collection, quote_identifier};
use rusqlite::params_from_iter;
use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value};

use crate::auth::AuthContext;
use crate::error::ApiError;
use crate::records::{RequestInfo, generate_id, now_timestamp, record_satisfies_rule};

const MFA_SESSION_COLLECTION: &str = ferrobase_auth::COLLECTION_NAME_MFAS;

/// Extracts the optional `mfaId` field from an already parsed JSON body.
///
/// Mirrors Go's `e.BindBody` into a string field: absent/`null`/empty means
/// "no second factor supplied", a non-string value is a body binding error.
pub(crate) fn mfa_id_from_body(body: &Map<String, Value>) -> Result<Option<String>, ApiError> {
    match body.get("mfaId") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if value.is_empty() => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(ApiError::bad_request("Failed to read MFA Id.")),
    }
}

/// Resolves the `mfaId` exactly like Go's `checkMFA`: a non-empty query string
/// value wins, otherwise the JSON body is inspected.
pub(crate) fn resolve_mfa_id(
    query_mfa_id: Option<String>,
    body: &Map<String, Value>,
) -> Result<Option<String>, ApiError> {
    if let Some(mfa_id) = query_mfa_id.filter(|id| !id.is_empty()) {
        return Ok(Some(mfa_id));
    }
    mfa_id_from_body(body)
}

/// Runs PocketBase's MFA check for one auth attempt.
///
/// Returns `Some(mfaId)` when the caller must answer
/// `401 {"mfaId": mfaId}`, or `None` when the auth attempt may proceed.
///
/// `request` is the real [`RequestInfo`] of the auth request (method, headers,
/// query, body and the auth context: `password`/`otp`/`oauth2`), exactly like
/// Go's `checkMFA` -> `e.RequestInfo()`. Without it, `@request.*` macros in the
/// MFA rule would resolve to NULL and a rule such as
/// `@request.context = "oauth2"` would silently skip the second factor.
pub(crate) async fn check_mfa(
    app: &App,
    collection: &Collection,
    record_id: &str,
    current_method: &str,
    mfa_id: Option<&str>,
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
) -> Result<Option<String>, ApiError> {
    let Ok(options) = collection.options.as_auth() else {
        return Ok(None);
    };
    if !options.mfa.enabled || current_method.is_empty() {
        return Ok(None);
    }

    if !wants_mfa(app, collection, record_id, &options.mfa.rule, auth, request).await? {
        return Ok(None);
    }

    // First factor: issue a new short-lived session.
    let Some(mfa_id) = mfa_id.filter(|id| !id.is_empty()) else {
        let id = create_mfa(app, collection, record_id, current_method).await?;
        return Ok(Some(id));
    };

    // Second factor: validate and consume the session.
    let Some(row) = load_mfa(app, mfa_id).await? else {
        return Err(invalid_or_expired());
    };

    let max_elapsed = Duration::from_secs(u64::try_from(options.mfa.duration.max(0)).unwrap_or(0));
    let session = MfaSession::new(
        row.collection_ref.clone(),
        row.record_ref.clone(),
        row.method.clone(),
        row.created.unwrap_or_default(),
    );
    let expired =
        row.created.is_none() || session.has_expired(max_elapsed, ferrobase_auth::now_unix());
    if expired {
        delete_mfa(app, mfa_id).await;
        return Err(invalid_or_expired());
    }

    if row.collection_ref != collection.id || row.record_ref != record_id {
        return Err(ApiError::bad_request("Invalid MFA session."));
    }

    if row.method == current_method {
        return Err(ApiError::bad_request(
            "A different authentication method is required.",
        ));
    }

    delete_mfa(app, mfa_id).await;
    Ok(None)
}

/// Evaluates the `mfa.rule` filter against the authenticating record.
///
/// An empty rule means "always require MFA". A rule evaluation error is a
/// generic auth failure, matching Go's safer default of requiring MFA and
/// surfacing `400 Failed to authenticate.`.
async fn wants_mfa(
    app: &App,
    collection: &Collection,
    record_id: &str,
    rule: &str,
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
) -> Result<bool, ApiError> {
    if rule.is_empty() {
        return Ok(true);
    }

    record_satisfies_rule(app, collection, record_id, rule, auth, request)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "MFA rule evaluation failed");
            ApiError::bad_request("Failed to authenticate.")
        })
}

struct MfaRow {
    collection_ref: String,
    record_ref: String,
    method: String,
    /// `created` as UNIX seconds, `None` when the stored timestamp is invalid.
    created: Option<i64>,
}

async fn create_mfa(
    app: &App,
    collection: &Collection,
    record_id: &str,
    method: &str,
) -> Result<String, ApiError> {
    let Some(mfa_collection) = app.collection(MFA_SESSION_COLLECTION) else {
        return Err(ApiError::internal("Failed to create MFA record"));
    };

    let id = generate_id(&mfa_collection);
    let sql = format!(
        "INSERT INTO {} (`id`, `collectionRef`, `recordRef`, `method`, `created`, `updated`)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
        quote_identifier(&mfa_collection.name)
    );
    let now = now_timestamp();
    let values = [
        SqlValue::Text(id.clone()),
        SqlValue::Text(collection.id.clone()),
        SqlValue::Text(record_id.to_owned()),
        SqlValue::Text(method.to_owned()),
        SqlValue::Text(now),
    ];

    app.db()
        .with_write_retry(move |conn| conn.execute(&sql, params_from_iter(values.iter())))
        .await
        .map_err(|error| {
            tracing::warn!(%error, "create MFA session failed");
            ApiError::internal("Failed to create MFA record")
        })?;

    Ok(id)
}

async fn load_mfa(app: &App, id: &str) -> Result<Option<MfaRow>, ApiError> {
    let sql = format!(
        "SELECT `collectionRef`, `recordRef`, `method`, `created` FROM {} WHERE `id` = ?1 LIMIT 1",
        quote_identifier(MFA_SESSION_COLLECTION)
    );
    let id = id.to_owned();

    app.db()
        .with_conn_retry(move |conn| {
            let row = conn
                .query_row(&sql, [&id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })
                .map(Some)
                .or_else(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    other => Err(other),
                })?;
            Ok(row)
        })
        .await
        .map(|row| {
            row.map(|(collection_ref, record_ref, method, created)| MfaRow {
                collection_ref,
                record_ref,
                method,
                created: parse_timestamp(&created),
            })
        })
        .map_err(|error| {
            tracing::warn!(%error, "load MFA session failed");
            ApiError::internal("Something went wrong while processing your request.")
        })
}

async fn delete_mfa(app: &App, id: &str) {
    let sql = format!(
        "DELETE FROM {} WHERE `id` = ?1",
        quote_identifier(MFA_SESSION_COLLECTION)
    );
    let id = id.to_owned();

    let result = app
        .db()
        .with_write_retry(move |conn| conn.execute(&sql, [SqlValue::Text(id.clone())]))
        .await;
    if let Err(error) = result {
        tracing::warn!(%error, "failed to delete MFA session");
    }
}

fn invalid_or_expired() -> ApiError {
    ApiError::bad_request("Invalid or expired MFA session.")
}

fn parse_timestamp(value: &str) -> Option<i64> {
    chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.3fZ")
        .ok()
        .or_else(|| chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%SZ").ok())
        .map(|date_time| date_time.and_utc().timestamp())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use axum::body::Body;
    use axum::http::{Method, Request as HttpRequest, StatusCode};
    use ferrobase_auth::otp::hash_otp;
    use ferrobase_auth::password::hash_password;
    use http_body_util::BodyExt;
    use rusqlite::params_from_iter;
    use rusqlite::types::Value as SqlValue;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::*;
    use crate::records::now_timestamp;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn next_id() -> u64 {
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    }

    async fn test_app(
        mfa_enabled: bool,
        mfa_rule: &str,
        otp_enabled: bool,
    ) -> (Arc<App>, axum::Router) {
        let id = next_id();
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-mfa-test-{}-{}-{id}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");
        let app = Arc::new(app);

        let mut collection = (*app.collection("users").expect("users")).clone();
        let old = collection.clone();
        {
            let options = collection.options.as_auth_mut().expect("auth options");
            options.mfa.enabled = mfa_enabled;
            options.mfa.rule = mfa_rule.to_owned();
            options.otp.enabled = otp_enabled;
        }
        app.save_collection(&mut collection, Some(&old))
            .await
            .expect("save collection options");

        let router = crate::router::router(Arc::clone(&app));
        (app, router)
    }

    async fn send(
        router: &axum::Router,
        method: Method,
        uri: &str,
        body: &str,
    ) -> (StatusCode, Value) {
        let request = HttpRequest::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_owned()))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, value)
    }

    async fn seed_user(app: &App, email: &str) -> String {
        let id = format!("u{:014}", next_id());
        let hash = hash_password("user-password").unwrap();
        let token_key = ferrobase_auth::random::random_string(50);
        let now = now_timestamp();
        let sql = "INSERT INTO users (`id`, `password`, `tokenKey`, `email`, `emailVisibility`, `verified`, `created`, `updated`)
                   VALUES (?1, ?2, ?3, ?4, 0, 0, ?5, ?5)";
        let values = [
            SqlValue::Text(id.clone()),
            SqlValue::Text(hash),
            SqlValue::Text(token_key),
            SqlValue::Text(email.to_owned()),
            SqlValue::Text(now),
        ];
        app.db()
            .with_write(move |conn| conn.execute(sql, params_from_iter(values.iter())))
            .await
            .expect("seed user");
        id
    }

    async fn seed_otp(app: &App, collection_ref: &str, record_ref: &str, code: &str) -> String {
        let id = format!("o{:014}", next_id());
        let hash = hash_otp(code).unwrap();
        let now = now_timestamp();
        let sql = "INSERT INTO `_otps` (`id`, `collectionRef`, `recordRef`, `password`, `sentTo`, `created`, `updated`)
                   VALUES (?1, ?2, ?3, ?4, '', ?5, ?5)";
        let values = [
            SqlValue::Text(id.clone()),
            SqlValue::Text(collection_ref.to_owned()),
            SqlValue::Text(record_ref.to_owned()),
            SqlValue::Text(hash),
            SqlValue::Text(now),
        ];
        app.db()
            .with_write(move |conn| conn.execute(sql, params_from_iter(values.iter())))
            .await
            .expect("seed otp");
        id
    }

    async fn seed_mfa(
        app: &App,
        id: &str,
        collection_ref: &str,
        record_ref: &str,
        method: &str,
        created: &str,
    ) {
        let sql = "INSERT INTO `_mfas` (`id`, `collectionRef`, `recordRef`, `method`, `created`, `updated`)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?5)";
        let values = [
            SqlValue::Text(id.to_owned()),
            SqlValue::Text(collection_ref.to_owned()),
            SqlValue::Text(record_ref.to_owned()),
            SqlValue::Text(method.to_owned()),
            SqlValue::Text(created.to_owned()),
        ];
        app.db()
            .with_write(move |conn| conn.execute(sql, params_from_iter(values.iter())))
            .await
            .expect("seed mfa");
    }

    async fn mfa_count(app: &App) -> i64 {
        app.db()
            .with_conn(|conn| conn.query_row("SELECT COUNT(*) FROM `_mfas`", [], |row| row.get(0)))
            .await
            .unwrap()
    }

    async fn otp_count(app: &App) -> i64 {
        app.db()
            .with_conn(|conn| conn.query_row("SELECT COUNT(*) FROM `_otps`", [], |row| row.get(0)))
            .await
            .unwrap()
    }

    fn password_body(identity: &str) -> String {
        format!(r#"{{"identity":"{identity}","password":"user-password"}}"#)
    }

    #[tokio::test]
    async fn disabled_mfa_issues_a_normal_token() {
        let (app, router) = test_app(false, "", false).await;
        seed_user(&app, "test@example.com").await;

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-password",
            &password_body("test@example.com"),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert!(
            body["token"]
                .as_str()
                .is_some_and(|token| !token.is_empty())
        );
        assert_eq!(body["record"]["email"], "test@example.com");
        assert_eq!(mfa_count(&app).await, 0);
    }

    #[tokio::test]
    async fn enabled_mfa_returns_only_the_mfa_id() {
        let (app, router) = test_app(true, "", true).await;
        let user_id = seed_user(&app, "test@example.com").await;

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-password",
            &password_body("test@example.com"),
        )
        .await;

        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // Exact PocketBase body: no status/message/data envelope.
        assert_eq!(body.as_object().unwrap().len(), 1);
        let mfa_id = body["mfaId"].as_str().expect("mfaId").to_owned();
        assert_eq!(mfa_id.len(), 15);
        assert_eq!(body, json!({ "mfaId": mfa_id.clone() }));

        assert_eq!(mfa_count(&app).await, 1);
        let row = app
            .db()
            .with_conn({
                let id = mfa_id.clone();
                move |conn| {
                    conn.query_row(
                        "SELECT `collectionRef`, `recordRef`, `method` FROM `_mfas` WHERE `id` = ?1",
                        [id],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                            ))
                        },
                    )
                }
            })
            .await
            .expect("mfa row");
        let collection = app.collection("users").unwrap();
        assert_eq!(row.0, collection.id);
        assert_eq!(row.1, user_id);
        assert_eq!(row.2, "password");
    }

    #[tokio::test]
    async fn valid_second_factor_completes_and_consumes_the_session() {
        let (app, router) = test_app(true, "", true).await;
        let user_id = seed_user(&app, "test@example.com").await;
        let collection = app.collection("users").unwrap();

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-password",
            &password_body("test@example.com"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let mfa_id = body["mfaId"].as_str().expect("mfaId").to_owned();

        let otp_id = seed_otp(&app, &collection.id, &user_id, "12345678").await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-otp",
            &format!(r#"{{"otpId":"{otp_id}","password":"12345678","mfaId":"{mfa_id}"}}"#),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["record"]["email"], "test@example.com");
        assert!(
            body["token"]
                .as_str()
                .is_some_and(|token| !token.is_empty())
        );
        assert_eq!(mfa_count(&app).await, 0);
        assert_eq!(otp_count(&app).await, 0);

        // The consumed session cannot be replayed.
        let second_otp = seed_otp(&app, &collection.id, &user_id, "12345678").await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-otp",
            &format!(r#"{{"otpId":"{second_otp}","password":"12345678","mfaId":"{mfa_id}"}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Invalid or expired MFA session.");
    }

    #[tokio::test]
    async fn wrong_second_factor_code_does_not_consume_the_mfa_session() {
        let (app, router) = test_app(true, "", true).await;
        let user_id = seed_user(&app, "test@example.com").await;
        let collection = app.collection("users").unwrap();

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-password",
            &password_body("test@example.com"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let mfa_id = body["mfaId"].as_str().expect("mfaId").to_owned();

        let otp_id = seed_otp(&app, &collection.id, &user_id, "12345678").await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-otp",
            &format!(r#"{{"otpId":"{otp_id}","password":"87654321","mfaId":"{mfa_id}"}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Invalid or expired OTP.");
        assert_eq!(mfa_count(&app).await, 1);
        assert_eq!(otp_count(&app).await, 1);

        // The same session and OTP still work with the right code.
        let (status, _body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-otp",
            &format!(r#"{{"otpId":"{otp_id}","password":"12345678","mfaId":"{mfa_id}"}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(mfa_count(&app).await, 0);
        assert_eq!(otp_count(&app).await, 0);
    }

    #[tokio::test]
    async fn mfa_id_may_be_supplied_in_the_query_string() {
        let (app, router) = test_app(true, "", true).await;
        let user_id = seed_user(&app, "test@example.com").await;
        let collection = app.collection("users").unwrap();

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-password",
            &password_body("test@example.com"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let mfa_id = body["mfaId"].as_str().expect("mfaId").to_owned();

        let otp_id = seed_otp(&app, &collection.id, &user_id, "12345678").await;
        let (status, body) = send(
            &router,
            Method::POST,
            &format!("/api/collections/users/auth-with-otp?mfaId={mfa_id}"),
            &format!(r#"{{"otpId":"{otp_id}","password":"12345678"}}"#),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["record"]["id"], user_id);
        assert_eq!(mfa_count(&app).await, 0);
    }

    #[tokio::test]
    async fn unknown_expired_mismatched_and_reused_methods_are_rejected() {
        let (app, router) = test_app(true, "", true).await;
        let user_id = seed_user(&app, "test@example.com").await;
        let collection = app.collection("users").unwrap();

        // Unknown id.
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-password",
            r#"{"identity":"test@example.com","password":"user-password","mfaId":"aaaaaaaaaaaaaaa"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Invalid or expired MFA session.");

        // Expired id is rejected and cleaned up.
        seed_mfa(
            &app,
            "expiredmfa00001",
            &collection.id,
            &user_id,
            "otp",
            "2000-01-01 00:00:00.000Z",
        )
        .await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-password",
            r#"{"identity":"test@example.com","password":"user-password","mfaId":"expiredmfa00001"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Invalid or expired MFA session.");
        assert_eq!(mfa_count(&app).await, 0);

        // Session bound to another record.
        seed_mfa(
            &app,
            "othermfa0000001",
            &collection.id,
            "someoneelse0001",
            "otp",
            &now_timestamp(),
        )
        .await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-password",
            r#"{"identity":"test@example.com","password":"user-password","mfaId":"othermfa0000001"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Invalid MFA session.");
        // A mismatched session is not consumed.
        assert_eq!(mfa_count(&app).await, 1);

        // Same method cannot complete the second factor.
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-password",
            &password_body("test@example.com"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let mfa_id = body["mfaId"].as_str().expect("mfaId").to_owned();
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-password",
            &format!(
                r#"{{"identity":"test@example.com","password":"user-password","mfaId":"{mfa_id}"}}"#
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["message"],
            "A different authentication method is required."
        );
        // The session is kept so the user can still complete it with OTP.
        assert_eq!(mfa_count(&app).await, 2);

        let otp_id = seed_otp(&app, &collection.id, &user_id, "12345678").await;
        let (status, _body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-otp",
            &format!(r#"{{"otpId":"{otp_id}","password":"12345678","mfaId":"{mfa_id}"}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // Only the bound session was consumed.
        assert_eq!(mfa_count(&app).await, 1);
    }

    #[tokio::test]
    async fn mfa_rule_limits_who_must_use_a_second_factor() {
        let (filtered_app, filtered_router) =
            test_app(true, r#"email = "mfa@example.com""#, true).await;
        seed_user(&filtered_app, "test@example.com").await;

        let (status, body) = send(
            &filtered_router,
            Method::POST,
            "/api/collections/users/auth-with-password",
            &password_body("test@example.com"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["token"].as_str().is_some());
        assert_eq!(mfa_count(&filtered_app).await, 0);

        let (matching_app, matching_router) =
            test_app(true, r#"email = "test@example.com""#, true).await;
        seed_user(&matching_app, "test@example.com").await;

        let (status, body) = send(
            &matching_router,
            Method::POST,
            "/api/collections/users/auth-with-password",
            &password_body("test@example.com"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(body["mfaId"].as_str().is_some());
        assert_eq!(mfa_count(&matching_app).await, 1);
    }

    #[tokio::test]
    async fn invalid_mfa_rule_fails_closed() {
        let (app, router) = test_app(true, "email =", true).await;
        seed_user(&app, "test@example.com").await;

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-password",
            &password_body("test@example.com"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Failed to authenticate.");
        assert_eq!(mfa_count(&app).await, 0);
    }

    #[tokio::test]
    async fn non_string_mfa_id_is_a_binding_error() {
        let (app, router) = test_app(true, "", true).await;
        seed_user(&app, "test@example.com").await;

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-password",
            r#"{"identity":"test@example.com","password":"user-password","mfaId":123}"#,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Failed to read MFA Id.");
        assert_eq!(mfa_count(&app).await, 0);
    }

    #[tokio::test]
    async fn auth_methods_reports_the_mfa_configuration() {
        let (app, router) = test_app(true, "", true).await;
        let (status, body) = send(
            &router,
            Method::GET,
            "/api/collections/users/auth-methods",
            "",
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["mfa"], json!({ "enabled": true, "duration": 600 }));
        assert_eq!(body["otp"]["enabled"], true);
        assert_eq!(body["password"]["enabled"], true);
        assert_eq!(
            app.collection("users")
                .unwrap()
                .options
                .as_auth()
                .unwrap()
                .mfa
                .duration,
            600
        );
    }
}
