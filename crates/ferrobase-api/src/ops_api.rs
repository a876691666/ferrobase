//! Superuser operations endpoints: cron list and backups.

use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{FromRequest, Multipart, Path, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ferrobase_core::App;
use ferrobase_jobs::JobsError;
use ferrobase_jobs::backup::BackupManager;

use crate::error::ApiError;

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
    let manager =
        BackupManager::new(&app.config().data_dir).with_app_name(&app.settings().meta.app_name);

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
    let manager =
        BackupManager::new(&app.config().data_dir).with_app_name(&app.settings().meta.app_name);

    match *request.method() {
        Method::DELETE => match manager.delete(&key) {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(error) => {
                tracing::warn!(%error, "delete backup failed");
                ApiError::not_found().into_response()
            }
        },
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
}
