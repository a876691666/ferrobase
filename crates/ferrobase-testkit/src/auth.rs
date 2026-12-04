//! Real-HTTP auth helpers: record signup, password login and superuser seeding.
//!
//! Every function here drives the **real** HTTP surface (`POST
//! /api/collections/{collection}/records` and `.../auth-with-password`) through
//! the in-process router, so the record pipeline hashes the password and the
//! auth handler signs the token; nothing is mocked.
//!
//! # Why a superuser needs a signup
//!
//! PocketBase's superusers are `_superusers` auth records, and creating one
//! normally requires an authenticated superuser (or the CLI). This crate has no
//! bcrypt implementation, so [`seed_superuser`] cannot hash the password
//! itself. It therefore runs one throwaway `users` signup with the requested
//! password, copies the bcrypt hash that the real record pipeline stored into
//! the `_superusers` row, and then logs in through the real password-auth
//! endpoint. The throwaway row is deleted again, so the fixture does not leak
//! records into `users`.

use ferrobase_core::DEFAULT_INSTALLER_EMAIL;
use http::{HeaderMap, HeaderValue, Method, header};
use serde_json::{Value, json};

use crate::Reply;
use crate::TestApp;
use crate::TestServer;
use crate::error::{FixtureError, FixtureResult, require_ok};
use crate::random;

/// Email of the superuser [`crate::Fixture::run`] seeds when the test did not
/// declare one with [`crate::Fixture::superuser`].
pub const DEFAULT_SUPERUSER_EMAIL: &str = "fixture-admin@ferrobase.test";
/// Password of the default fixture superuser.
pub const DEFAULT_SUPERUSER_PASSWORD: &str = "fixture-admin-secret";

/// Timestamp written into seeded rows (PocketBase's SQLite layout).
const SEED_TIMESTAMP: &str = "2026-01-01 00:00:00.000Z";

/// Builds the `Authorization: <token>` header PocketBase expects.
///
/// PocketBase accepts the raw JWT without the `Bearer ` prefix.
///
/// # Errors
///
/// Returns [`FixtureError::Header`] when the token is not a valid header value.
pub fn auth_headers(token: &str) -> FixtureResult<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(token).map_err(|error| FixtureError::Header(error.to_string()))?,
    );
    Ok(headers)
}

/// Registers an auth record through `POST /api/collections/{collection}/records`.
///
/// This is PocketBase's public signup: the real record pipeline hashes the
/// password, so the returned record can log in afterwards.
///
/// # Errors
///
/// Returns [`FixtureError::Http`] when the signup is rejected (for example a
/// duplicate email or a closed `createRule`) and [`FixtureError::Missing`] when
/// the response carries no record id.
pub async fn register_user(
    app: &TestApp,
    collection: &str,
    email: &str,
    password: &str,
) -> FixtureResult<Value> {
    let path = format!("/api/collections/{collection}/records");
    let reply = app
        .oneshot(
            Method::POST,
            &path,
            Some(json!({
                "email": email,
                "password": password,
                "passwordConfirm": password,
            })),
            HeaderMap::new(),
        )
        .await;
    let reply = require_ok(reply, "POST", &path)?;
    let record = reply.json();
    if record.get("id").and_then(Value::as_str).is_none() {
        return Err(FixtureError::Missing {
            what: "record id",
            body: record.to_string(),
        });
    }
    Ok(record)
}

/// Sends `POST /api/collections/{collection}/auth-with-password` in-process.
///
/// # Panics
///
/// Panics only if the router panics; an HTTP failure is returned as a normal
/// [`Reply`] so callers can assert the envelope.
pub async fn login(
    app: &TestApp,
    collection: &str,
    identity: &str,
    password: &str,
) -> FixtureResult<Reply> {
    let path = format!("/api/collections/{collection}/auth-with-password");
    Ok(app
        .oneshot(
            Method::POST,
            &path,
            Some(json!({ "identity": identity, "password": password })),
            HeaderMap::new(),
        )
        .await)
}

/// Logs in through the loopback server (a real socket, not the in-process
/// router) and returns the response.
///
/// # Panics
///
/// Panics if the loopback request fails at the transport layer.
pub async fn login_over_http(
    server: &TestServer,
    collection: &str,
    identity: &str,
    password: &str,
) -> FixtureResult<Reply> {
    let path = format!("/api/collections/{collection}/auth-with-password");
    Ok(server
        .request(
            Method::POST,
            &path,
            Some(json!({ "identity": identity, "password": password })),
            HeaderMap::new(),
        )
        .await)
}

/// Logs in through the in-process router and returns the issued auth token.
///
/// # Errors
///
/// Returns [`FixtureError::Http`] for a rejected login (wrong password, missing
/// collection) and [`FixtureError::Missing`] when the response has no token.
pub async fn login_token(
    app: &TestApp,
    collection: &str,
    identity: &str,
    password: &str,
) -> FixtureResult<String> {
    let path = format!("/api/collections/{collection}/auth-with-password");
    let reply = login(app, collection, identity, password).await?;
    let reply = require_ok(reply, "POST", &path)?;
    token_from(reply)
}

/// [`login_token`] against the loopback server instead of the in-process
/// router.
///
/// # Errors
///
/// Same conditions as [`login_token`].
pub async fn login_token_over_http(
    server: &TestServer,
    collection: &str,
    identity: &str,
    password: &str,
) -> FixtureResult<String> {
    let path = format!("/api/collections/{collection}/auth-with-password");
    let reply = login_over_http(server, collection, identity, password).await?;
    let reply = require_ok(reply, "POST", &path)?;
    token_from(reply)
}

/// Seeds a `_superusers` row and returns a token from the real auth endpoint.
///
/// Equivalent to [`seed_superuser`] followed by [`login_token`] on
/// `_superusers`.
///
/// # Errors
///
/// Propagates the signup, database and login errors described on
/// [`seed_superuser`].
pub async fn superuser_token(app: &TestApp, email: &str, password: &str) -> FixtureResult<String> {
    seed_superuser(app, email, password).await?;
    login_token(app, "_superusers", email, password).await
}

/// Seeds a superuser whose password the real `/auth-with-password` accepts.
///
/// The bcrypt hash is produced by the real record pipeline: one throwaway
/// `users` signup stores the hash for `password`, that exact hash is copied into
/// the `_superusers` row (same column format), and the throwaway row is removed
/// again. The superuser row is inserted with `verified = 1` and PocketBase's
/// timestamp layout, so the auth endpoint issues a token exactly as it would for
/// a CLI-created account.
///
/// # Errors
///
/// * [`FixtureError::Http`] when the `users` signup is rejected. The users
///   collection's `createRule` must allow guests (it does by default), and its
///   password rules apply to `password`.
/// * [`FixtureError::Database`] when the hash cannot be read or the
///   `_superusers` row cannot be written.
/// * [`FixtureError::Missing`] when the hash-sourced users record is absent.
pub async fn seed_superuser(app: &TestApp, email: &str, password: &str) -> FixtureResult<()> {
    let source_email = format!("hash-source-{}@ferrobase.test", random::alnum(10));
    register_user(app, "users", &source_email, password)
        .await
        .map_err(|error| {
            // PocketBase's superuser password policy is the same as the users
            // collection's (`minPasswordLength` default 8), so a too-short or
            // otherwise rejected password is a caller configuration error, not
            // a broken fixture. The CLI rejects it the same way
            // (`validate_superuser_password`).
            FixtureError::Configuration(format!(
                "cannot seed a superuser: the throwaway `users` signup that produces the \
                 bcrypt hash was rejected. PocketBase's default password policy is 8..=71 \
                 characters (the users collection also has to allow guest signups): {error}"
            ))
        })?;
    let hash = read_password_hash(app, &source_email).await?;

    let id = random::alnum(15);
    let token_key = random::alnum(50);
    let email = email.to_owned();
    let drop_installer = !ferrobase_core::is_installer_email(&email);
    let timestamp = SEED_TIMESTAMP.to_owned();
    app.app()
        .db()
        .with_write(move |connection| {
            connection.execute(
                "INSERT INTO `_superusers`
                    (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                rusqlite::params![id, hash, token_key, email, 0, 1, timestamp],
            )?;
            // PocketBase deletes the installer placeholder as soon as a real
            // superuser exists (`core/record_model_superusers.go`).
            if drop_installer {
                connection.execute(
                    "DELETE FROM `_superusers` WHERE email = ?1",
                    [DEFAULT_INSTALLER_EMAIL],
                )?;
            }
            Ok(())
        })
        .await
        .map_err(|error| FixtureError::Database(format!("seed the superuser row: {error}")))?;

    // Keep the observable `users` collection clean: the throwaway record only
    // existed to let the pipeline produce the hash.
    delete_user_row(app, &source_email).await
}

/// Reads the stored bcrypt hash of one `users` record.
async fn read_password_hash(app: &TestApp, email: &str) -> FixtureResult<String> {
    let lookup = email.to_owned();
    let label = email.to_owned();
    app.app()
        .db()
        .with_conn(move |connection| {
            connection.query_row(
                "SELECT password FROM users WHERE email = ?1",
                [lookup.as_str()],
                |row| row.get::<_, String>(0),
            )
        })
        .await
        .map_err(|error| {
            FixtureError::Database(format!(
                "read the signup password hash for {label:?}: {error}"
            ))
        })
}

/// Deletes the throwaway signup row used to obtain a bcrypt hash.
async fn delete_user_row(app: &TestApp, email: &str) -> FixtureResult<()> {
    let email = email.to_owned();
    app.app()
        .db()
        .with_write(move |connection| {
            connection.execute("DELETE FROM users WHERE email = ?1", [email.as_str()])?;
            Ok(())
        })
        .await
        .map_err(|error| FixtureError::Database(format!("delete the hash-source record: {error}")))
}

/// Extracts the `token` field of an auth response.
fn token_from(reply: Reply) -> FixtureResult<String> {
    let body = reply.json();
    body.get("token")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| FixtureError::Missing {
            what: "auth token",
            body: body.to_string(),
        })
}
