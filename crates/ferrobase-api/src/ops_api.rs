//! Superuser operations endpoints: cron list, backups and live restore.
//!
//! `POST /api/backups/{key}/restore` follows PocketBase's `apis/backup.go`
//! contract (superuser only, `400` for a missing key or a busy backup slot,
//! `204` then a background restore). Because Ferrobase owns open SQLite pools,
//! the background path quiesces the process and re-executes it instead of
//! serving from a swapped data directory; see [`backup_restore`].

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::extract::{FromRequest, Multipart, Path, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ferrobase_core::{App, RestoreOutcome};
use ferrobase_jobs::JobsError;

use crate::error::ApiError;

/// Grace period between the `204` and the destructive part of a restore.
///
/// PocketBase sleeps one second in its fire-and-forget goroutine so the HTTP
/// response is flushed before the process restarts; the same delay keeps the
/// reply reliable here.
const RESTORE_RESPONSE_GRACE: Duration = Duration::from_secs(1);

/// `POST /api/backups/{key}/restore` — `400` when another operation is active.
const BUSY_MESSAGE: &str =
    "Try again later - another backup/restore process has already been started.";

/// `POST /api/backups/{key}/restore` — `400` for an unknown/invalid key.
const MISSING_BACKUP_MESSAGE: &str = "Missing or invalid backup file.";

/// `GET /api/crons`
///
/// Returns the scheduler's live job registry in PocketBase's `/api/crons`
/// order (user jobs sorted by id first, internal `__pb*` jobs last).
pub(crate) async fn crons(State(app): State<Arc<App>>, request: Request) -> Response {
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::GET {
        return ApiError::not_found().into_response();
    }
    Json(app.cron().job_summaries()).into_response()
}

/// `POST /api/crons/{id}` — fires a registered job and returns `204`.
///
/// Matches `apis/cron.go`'s `cronRun`: the job runs fire-and-forget and an
/// unknown id produces PocketBase's 404 with
/// `"Missing or invalid cron job"`.
pub(crate) async fn cron_run(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::POST {
        return ApiError::not_found().into_response();
    }

    match app.cron().spawn_now(&id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(JobsError::JobNotFound(_)) => {
            ApiError::not_found_with("Missing or invalid cron job").into_response()
        }
        Err(error) => {
            tracing::warn!(%error, job = %id, "failed to run cron job");
            ApiError::internal("Failed to run the cron job.").into_response()
        }
    }
}

/// `GET/POST /api/backups`
pub(crate) async fn backups(State(app): State<Arc<App>>, request: Request) -> Response {
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }
    let manager = app
        .backups()
        .clone()
        .with_app_name(app.settings().meta.app_name.clone());

    match *request.method() {
        Method::GET => match manager.list() {
            Ok(items) => Json(items).into_response(),
            Err(error) => {
                tracing::warn!(%error, "list backups failed");
                ApiError::internal("Failed to list backups.").into_response()
            }
        },
        Method::POST => {
            let result = app
                .db()
                .with_conn(move |conn| {
                    manager
                        .create_with_snapshot(None, conn, None)
                        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
                })
                .await;
            match result {
                Ok(info) => Json(info).into_response(),
                // Go's `backupCreate` refuses while another backup/restore
                // owns the slot. The manager reports it through the VACUUM
                // closure's error.
                Err(error) if is_busy_error(&error) => {
                    ApiError::bad_request(BUSY_MESSAGE).into_response()
                }
                Err(error) => {
                    tracing::warn!(%error, "create backup failed");
                    ApiError::internal("Failed to create backup.").into_response()
                }
            }
        }
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        _ => ApiError::not_found().into_response(),
    }
}

/// `POST /api/backups/upload` — stores an uploaded zip backup.
pub(crate) async fn backup_upload(State(app): State<Arc<App>>, request: Request) -> Response {
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }
    let mut multipart = match Multipart::from_request(request, &()).await {
        Ok(multipart) => multipart,
        Err(_) => return ApiError::bad_request("Invalid multipart data.").into_response(),
    };
    while let Ok(Some(field)) = multipart.next_field().await {
        if field.name() != Some("backup") && field.name() != Some("file") {
            continue;
        }
        let Some(filename) = field.file_name().map(str::to_owned) else {
            return ApiError::bad_request("Missing backup file.").into_response();
        };
        if !filename.to_ascii_lowercase().ends_with(".zip") {
            return ApiError::bad_request("Invalid backup file.").into_response();
        }
        let key = std::path::Path::new(&filename)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("backup.zip")
            .to_owned();
        let data = match field.bytes().await {
            Ok(data) => data,
            Err(_) => {
                return ApiError::bad_request("Failed to load the backup file.").into_response();
            }
        };
        let dir = app.config().data_dir.join("backups");
        if let Err(error) = tokio::fs::create_dir_all(&dir).await {
            tracing::warn!(%error, "create backups dir failed");
            return ApiError::internal("Failed to upload backup.").into_response();
        }
        if let Err(error) = tokio::fs::write(dir.join(&key), &data).await {
            tracing::warn!(%error, "write backup failed");
            return ApiError::internal("Failed to upload backup.").into_response();
        }
        return StatusCode::NO_CONTENT.into_response();
    }
    ApiError::bad_request("Missing backup file.").into_response()
}

/// `GET/DELETE /api/backups/{key}`
pub(crate) async fn backup_item(
    State(app): State<Arc<App>>,
    Path(key): Path<String>,
    request: Request,
) -> Response {
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }
    let manager = app
        .backups()
        .clone()
        .with_app_name(app.settings().meta.app_name.clone());

    match *request.method() {
        Method::DELETE => {
            // PocketBase refuses to delete the archive a restore is currently
            // reading (`backupDelete`'s active-key guard).
            if manager.active_operation().as_deref() == Some(key.as_str()) {
                return ApiError::bad_request(
                    "The backup is currently being used and cannot be deleted.",
                )
                .into_response();
            }
            match manager.delete(&key) {
                Ok(()) => StatusCode::NO_CONTENT.into_response(),
                Err(error) => {
                    tracing::warn!(%error, "delete backup failed");
                    ApiError::not_found().into_response()
                }
            }
        }
        Method::GET | Method::HEAD => {
            let path = app.config().data_dir.join("backups").join(&key);
            let data = match tokio::fs::read(&path).await {
                Ok(data) => data,
                Err(_) => return ApiError::file_not_found().into_response(),
            };
            let body = if request.method() == Method::HEAD {
                Body::empty()
            } else {
                Body::from(data.clone())
            };
            let mut response = Response::new(body);
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/zip"),
            );
            response.headers_mut().insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_str(&format!("attachment; filename=\"{key}\"")).unwrap(),
            );
            response.headers_mut().insert(
                header::CONTENT_LENGTH,
                HeaderValue::from_str(&data.len().to_string()).unwrap(),
            );
            response
        }
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        _ => ApiError::not_found().into_response(),
    }
}

/// Returns whether a database call failed because the backup manager was busy.
///
/// `BackupManager::create_with_snapshot` runs inside a `rusqlite` closure, so
/// its [`JobsError`] is wrapped in a `ToSqlConversionFailure`.
fn is_busy_error(error: &ferrobase_db::Error) -> bool {
    match error {
        ferrobase_db::Error::Sqlite(rusqlite::Error::ToSqlConversionFailure(inner)) => {
            matches!(inner.downcast_ref::<JobsError>(), Some(JobsError::Busy(_)))
        }
        _ => false,
    }
}

/// `POST /api/backups/{key}/restore` — restores a backup and restarts the app.
///
/// # Semantics
///
/// Mirrors `apis/backup.go` (`backupRestore`):
///
/// - superuser only; a guest gets `401` and a non-superuser token `403`;
/// - a non-`POST` method is PocketBase's `404`: `GET`/`HEAD` use the
///   `"File not found."` static-file envelope, other methods the generic
///   `"The requested resource wasn't found."`;
/// - `400 {"message":"Try again later - another backup/restore process has
///   already been started."}` when the shared backup/restore slot is taken (the
///   busy check comes first, exactly like Go);
/// - `400 {"message":"Missing or invalid backup file."}` when the key does not
///   name a file in the backups directory (this also rejects path traversal);
/// - otherwise `204` and the restore runs in the background.
///
/// # Safety
///
/// The running process owns open SQLite pools, so the background task
/// **quiesces** before touching the data directory:
///
/// 1. reserve the operation slot synchronously (so concurrent restores and
///    backups answer `400` immediately instead of racing);
/// 2. wait [`RESTORE_RESPONSE_GRACE`] so the `204` reaches the client;
/// 3. stop the cron ticker and close the SQLite writer/read pool
///    ([`App::quiesce_for_restore`]);
/// 4. run the two-phase `pb_data` swap from `ferrobase-jobs` (extract to
///    `.pb_temp_to_delete`, move the old content aside, move the extracted
///    content in, revert on failure);
/// 5. re-execute the server binary with the same arguments and environment
///    (`core/backup_restore.go`'s `App.Restart`). The new process bootstraps
///    from the restored directory and removes the temporary old-data folder.
///
/// Between steps 3 and 5 the app cannot serve database-backed requests; that
/// window is a few milliseconds. A request that was already inside the
/// database layer keeps using the old inode (on Unix), so it cannot corrupt the
/// restored files. Windows is refused with a documented `400` before any file
/// is moved because its filesystem cannot rename an open database.
///
/// Tests replace the restart step with [`App::set_restart_handler`] so the test
/// process survives; the default handler re-execs or exits.
pub(crate) async fn backup_restore(
    State(app): State<Arc<App>>,
    Path(key): Path<String>,
    request: Request,
) -> Response {
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }
    match *request.method() {
        Method::POST => {}
        // CORS preflight is normally answered by the middleware before the
        // handler; keep the branch for direct dispatches.
        Method::OPTIONS => return StatusCode::NO_CONTENT.into_response(),
        // PocketBase's missing-route fallback: GET/HEAD look like a static
        // file lookup and answer `File not found.`, everything else the
        // generic "requested resource wasn't found" envelope.
        Method::GET | Method::HEAD => return ApiError::file_not_found().into_response(),
        _ => return ApiError::not_found().into_response(),
    }

    // `core/backup_restore.go` refuses on Windows *inside* the restore; doing
    // it in the handler is safer: a doomed restore never touches `pb_data`.
    if cfg!(windows) {
        return ApiError::bad_request("Restore is not supported on Windows.").into_response();
    }

    let manager = app
        .backups()
        .clone()
        .with_app_name(app.settings().meta.app_name.clone());

    // Go checks the active operation before the file existence, so a busy
    // instance answers `400` even for a missing key.
    if manager.active_operation().is_some() {
        return ApiError::bad_request(BUSY_MESSAGE).into_response();
    }

    // Reserve the slot before replying so two concurrent restores cannot both
    // receive `204` (Go has a race there: both pass the `Store().Has` check and
    // the loser only logs a background error).
    let guard = match manager.begin_operation(&key) {
        Ok(guard) => guard,
        Err(JobsError::Busy(_)) => return ApiError::bad_request(BUSY_MESSAGE).into_response(),
        Err(error) => {
            tracing::warn!(%error, backup = %key, "failed to reserve the backup restore slot");
            return ApiError::internal("Failed to start the backup restore.").into_response();
        }
    };

    // `exists` validates the key as well, so `../x` and absolute paths are a
    // missing backup rather than a filesystem access.
    if !manager.exists(&key) {
        drop(guard);
        return ApiError::bad_request(MISSING_BACKUP_MESSAGE).into_response();
    }

    let restore_app = Arc::clone(&app);
    tokio::spawn(async move {
        // Hold the reservation for the whole background operation: a second
        // restore/create request answers `400` while this task runs.
        let _guard = guard;

        tokio::time::sleep(RESTORE_RESPONSE_GRACE).await;
        tracing::info!(backup = %key, "live backup restore started; quiescing the process");
        restore_app.quiesce_for_restore().await;

        let outcome = match manager.restore_reserved(&key) {
            Ok(report) => RestoreOutcome::Restored(report),
            Err(error) => {
                tracing::error!(backup = %key, %error, "live backup restore failed");
                RestoreOutcome::Failed {
                    backup: key.clone(),
                    error: error.to_string(),
                }
            }
        };

        restore_app.restart_after_restore(&outcome);
    });

    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request as HttpRequest, header};
    use chrono::Utc;
    use ferrobase_auth::jwt;
    use ferrobase_jobs::datetime::format_datetime;
    use http_body_util::BodyExt;
    use rusqlite::params;
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn next_id() -> u64 {
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    }

    fn temp_dir(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "ferrobase-api-crons-{label}-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            next_id()
        ))
    }

    async fn test_app() -> (Arc<App>, Router) {
        let dir = temp_dir("app");
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");
        let app = Arc::new(app);
        let router = crate::router::router(Arc::clone(&app));
        (app, router)
    }

    async fn superuser_token(app: &App) -> String {
        const TOKEN_KEY: &str = "cronstokenkey";
        app.db()
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO `_superusers`
                        (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                     VALUES ('su_crons', '', ?1, 'su_crons@example.com', 0, 1,
                             '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                    [TOKEN_KEY],
                )?;
                Ok(())
            })
            .await
            .expect("seed superuser");

        let collection = app.collection("_superusers").expect("superusers");
        let secret = collection
            .options
            .as_auth()
            .expect("auth options")
            .auth_token
            .secret
            .clone();
        let claims = jwt::auth_claims("su_crons", collection.id.clone());
        jwt::sign_for(
            claims,
            &format!("{TOKEN_KEY}{secret}"),
            Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .expect("sign superuser token")
    }

    async fn send(
        router: &Router,
        method: Method,
        uri: &str,
        token: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut builder = HttpRequest::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, token);
        }
        let request = builder.body(Body::empty()).unwrap();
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

    async fn seed_expired_otp(app: &App) {
        let users = app.collection("users").expect("users").id.clone();
        let created = format_datetime(&(Utc::now() - chrono::Duration::hours(1)));
        app.db()
            .with_write(move |conn| {
                conn.execute(
                    "INSERT INTO `_otps`
                        (id, collectionRef, recordRef, password, sentTo, created, updated)
                     VALUES ('expired_otp', ?1, 'r1', '', '', ?2, ?2)",
                    params![users, created],
                )?;
                Ok(())
            })
            .await
            .expect("seed otp");
    }

    async fn otp_count(app: &App) -> i64 {
        app.db()
            .with_conn(|conn| conn.query_row("SELECT COUNT(*) FROM `_otps`", [], |row| row.get(0)))
            .await
            .expect("count otps")
    }

    #[tokio::test]
    async fn crons_list_is_dynamic_and_in_pocketbase_order() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;

        let (status, body) = send(&router, Method::GET, "/api/crons", Some(&token)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            serde_json::json!([
                {"id": "__pbDBOptimize__", "expression": "0 0 * * *"},
                {"id": "__pbMFACleanup__", "expression": "0 * * * *"},
                {"id": "__pbOTPCleanup__", "expression": "0 * * * *"},
                {"id": "__pbLogsCleanup__", "expression": "0 */6 * * *"},
            ])
        );

        // The endpoint reflects the live registry, not a hard-coded list.
        app.cron().remove_all();
        let (status, body) = send(&router, Method::GET, "/api/crons", Some(&token)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!([]));
    }

    #[tokio::test]
    async fn cron_run_executes_the_job_and_returns_204() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;
        seed_expired_otp(&app).await;

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/crons/__pbOTPCleanup__",
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);

        for _ in 0..200 {
            if otp_count(&app).await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(otp_count(&app).await, 0);
    }

    #[tokio::test]
    async fn cron_run_unknown_id_matches_go_404() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;

        let (status, body) = send(&router, Method::POST, "/api/crons/missing", Some(&token)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            serde_json::json!({
                "status": 404,
                "message": "Missing or invalid cron job",
                "data": {},
            })
        );
    }

    #[tokio::test]
    async fn settings_patch_updates_the_autobackup_schedule() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;

        // `PATCH /api/settings` goes through App::save_settings, which
        // re-synchronizes the conditional `__pbAutoBackup__` job.
        let request = HttpRequest::builder()
            .method(Method::PATCH)
            .uri("/api/settings")
            .header(header::AUTHORIZATION, &token)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"backups":{"cron":"*/10 * * * *"}}"#))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let (status, body) = send(&router, Method::GET, "/api/crons", Some(&token)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body.as_array().and_then(|jobs| jobs.last()).cloned(),
            Some(serde_json::json!({
                "id": "__pbAutoBackup__",
                "expression": "*/10 * * * *",
            }))
        );

        // Clearing the expression removes the job again.
        let request = HttpRequest::builder()
            .method(Method::PATCH)
            .uri("/api/settings")
            .header(header::AUTHORIZATION, &token)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"backups":{"cron":""}}"#))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let (status, body) = send(&router, Method::GET, "/api/crons", Some(&token)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !body
                .as_array()
                .expect("cron list")
                .iter()
                .any(|job| job["id"] == "__pbAutoBackup__")
        );

        let _ = app;
    }

    #[tokio::test]
    async fn crons_require_superuser_auth() {
        let (_app, router) = test_app().await;

        let (status, body) = send(&router, Method::GET, "/api/crons", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            body,
            serde_json::json!({
                "status": 401,
                "message": "The request requires valid record authorization token.",
                "data": {},
            })
        );

        let (status, _) = send(&router, Method::POST, "/api/crons/__pbOTPCleanup__", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    // ---------------------------------------------------------------
    // Backup restore
    // ---------------------------------------------------------------

    /// Seeds one `users` record and returns a valid non-superuser auth token.
    async fn user_token(app: &App) -> String {
        const TOKEN_KEY: &str = "userrestoretokenkey";
        app.db()
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO `users`
                        (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                     VALUES ('user_restore', '', ?1, 'user_restore@example.com', 0, 0,
                             '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                    [TOKEN_KEY],
                )?;
                Ok(())
            })
            .await
            .expect("seed user");

        let collection = app.collection("users").expect("users");
        let secret = collection
            .options
            .as_auth()
            .expect("auth options")
            .auth_token
            .secret
            .clone();
        let claims = jwt::auth_claims("user_restore", collection.id.clone());
        jwt::sign_for(
            claims,
            &format!("{TOKEN_KEY}{secret}"),
            Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .expect("sign user token")
    }

    async fn create_backup(router: &Router, token: &str) -> String {
        let (status, body) = send(router, Method::POST, "/api/backups", Some(token)).await;
        assert_eq!(status, StatusCode::OK);
        body["key"].as_str().expect("backup key").to_owned()
    }

    #[tokio::test]
    async fn backup_restore_missing_key_matches_go_400() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/backups/missing.zip/restore",
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            serde_json::json!({
                "status": 400,
                "message": "Missing or invalid backup file.",
                "data": {},
            })
        );

        // A traversal-looking key is a missing backup, never a filesystem read.
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/backups/..%2Fdata.db/restore",
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Missing or invalid backup file.");
    }

    #[tokio::test]
    async fn backup_restore_busy_slot_matches_go_400() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;

        // Go checks the active operation before the file existence, so a busy
        // instance reports "try again later" even for a missing key.
        let guard = app
            .backups()
            .begin_operation("other.zip")
            .expect("reserve the operation slot");
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/backups/missing.zip/restore",
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            serde_json::json!({
                "status": 400,
                "message": "Try again later - another backup/restore process has already been started.",
                "data": {},
            })
        );

        drop(guard);

        // Once released the same request reports the missing file again.
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/backups/missing.zip/restore",
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Missing or invalid backup file.");
    }

    #[tokio::test]
    async fn backup_restore_requires_superuser() {
        let (app, router) = test_app().await;
        let user = user_token(&app).await;

        let (status, _) = send(&router, Method::POST, "/api/backups/x.zip/restore", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, _) = send(
            &router,
            Method::POST,
            "/api/backups/x.zip/restore",
            Some("not-a-token"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // A valid record token that is not a superuser gets PocketBase's 403.
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/backups/x.zip/restore",
            Some(&user),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body,
            serde_json::json!({
                "status": 403,
                "message": "The authorized record is not allowed to perform this action.",
                "data": {},
            })
        );
    }

    #[tokio::test]
    async fn backup_restore_methods_and_unknown_routes_match_pocketbase() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;

        // PocketBase's GET/HEAD fallback is the static-file envelope. HEAD
        // carries the status only (the HTTP server strips its body).
        let (status, body) = send(
            &router,
            Method::GET,
            "/api/backups/x.zip/restore",
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["message"], "File not found.");
        let (status, body) = send(
            &router,
            Method::HEAD,
            "/api/backups/x.zip/restore",
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, Value::Null);

        // Other methods hit the generic missing-route envelope.
        for method in [Method::PUT, Method::PATCH, Method::DELETE] {
            let (status, body) =
                send(&router, method, "/api/backups/x.zip/restore", Some(&token)).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(body["message"], "The requested resource wasn't found.");
        }

        // CORS preflight is answered before auth, with and without a token.
        for token in [Some(token.as_str()), None] {
            let (status, _) = send(
                &router,
                Method::OPTIONS,
                "/api/backups/x.zip/restore",
                token,
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT);
        }

        // One extra path segment is not a registered POST route.
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/backups/x.zip/restore/extra",
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["message"], "The requested resource wasn't found.");
    }

    #[tokio::test]
    async fn backup_create_busy_slot_matches_go_400() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;

        let guard = app
            .backups()
            .begin_operation("restore-in-progress.zip")
            .expect("reserve the operation slot");
        let (status, body) = send(&router, Method::POST, "/api/backups", Some(&token)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            serde_json::json!({
                "status": 400,
                "message": "Try again later - another backup/restore process has already been started.",
                "data": {},
            })
        );

        drop(guard);
    }

    #[tokio::test]
    async fn live_restore_swaps_the_data_directory_and_restarts() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;
        let data_dir = app.config().data_dir.clone();

        // Snapshot the fresh state (`meta.appName` is "Acme").
        let key = create_backup(&router, &token).await;

        // Mutate the live database after the snapshot.
        let request = HttpRequest::builder()
            .method(Method::PATCH)
            .uri("/api/settings")
            .header(header::AUTHORIZATION, &token)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"meta":{"appName":"Mutated"}}"#))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(app.settings().meta.app_name, "Mutated");

        // Replace the re-exec with an observer so the test process survives.
        let (outcome_tx, mut outcome_rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_restart_handler(Arc::new(move |outcome: &RestoreOutcome| {
            let _ = outcome_tx.send(outcome.clone());
        }));

        let (status, body) = send(
            &router,
            Method::POST,
            &format!("/api/backups/{key}/restore"),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);

        let outcome = tokio::time::timeout(Duration::from_secs(15), outcome_rx.recv())
            .await
            .expect("restore background task finished")
            .expect("restart outcome");
        let report = match outcome {
            RestoreOutcome::Restored(report) => report,
            RestoreOutcome::Failed { error, .. } => panic!("restore failed: {error}"),
        };
        assert_eq!(report.backup, key);
        assert!(report.files_restored >= 1);

        // The process is quiesced: no further DB access is possible.
        assert!(app.db().is_closed().await);

        // The previous data directory is kept until the next bootstrap.
        let temp = data_dir.join(".pb_temp_to_delete");
        let old_data: Vec<String> = std::fs::read_dir(&temp)
            .expect("restore scratch dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with("old_pb_data_"))
            .collect();
        assert!(
            !old_data.is_empty(),
            "expected the old pb_data in {temp:?}, found {old_data:?}"
        );

        // Reopening the same directory proves the restored database is valid
        // and holds the pre-mutation snapshot again.
        let mut reopened = App::new(ferrobase_core::Config::new(
            &data_dir,
            "127.0.0.1:0".parse().unwrap(),
            true,
        ));
        reopened.bootstrap().await.expect("bootstrap restored dir");
        assert_eq!(reopened.settings().meta.app_name, "Acme");
        assert!(
            !temp.exists(),
            "bootstrap removes the restore scratch directory"
        );

        let _ = std::fs::remove_dir_all(&data_dir);
    }
}
