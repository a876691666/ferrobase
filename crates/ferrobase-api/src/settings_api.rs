//! `/api/settings` endpoints (superuser only).

use std::sync::Arc;

use axum::Json;
use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use ferrobase_core::{App, Settings};
use serde_json::{Value, json};

use crate::auth::require_superuser;
use crate::error::ApiError;

const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Dispatches GET/PATCH/OPTIONS.
pub(crate) async fn dispatch(State(app): State<Arc<App>>, request: Request) -> Response {
    match *request.method() {
        Method::GET => get(State(app), request).await,
        Method::PATCH => patch(State(app), request).await,
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        _ => ApiError::not_found().into_response(),
    }
}

async fn get(State(app): State<Arc<App>>, request: Request) -> Response {
    if let Err(error) = require_superuser(&request) {
        return error.into_response();
    }

    Json(redacted(&app.settings())).into_response()
}

async fn patch(State(app): State<Arc<App>>, request: Request) -> Response {
    if let Err(error) = require_superuser(&request) {
        return error.into_response();
    }

    let body = match to_bytes(request.into_body(), MAX_BODY_BYTES).await {
        Ok(body) => body,
        Err(_) => {
            return ApiError::bad_request("An error occurred while loading the submitted data.")
                .into_response();
        }
    };

    let patch: Value = match serde_json::from_slice(&body) {
        Ok(Value::Object(map)) => Value::Object(map),
        _ => {
            return ApiError::bad_request("An error occurred while loading the submitted data.")
                .into_response();
        }
    };

    let mut base = match serde_json::to_value(app.settings().as_ref()) {
        Ok(value) => value,
        Err(_) => {
            return ApiError::internal("Failed to clone app settings.").into_response();
        }
    };
    merge_json(&mut base, patch);

    let settings: Settings = match serde_json::from_value(base) {
        Ok(settings) => settings,
        Err(_) => {
            return ApiError::bad_request("An error occurred while loading the submitted data.")
                .into_response();
        }
    };

    // PocketBase's `Settings.Validate` runs inside `App.Save`; surface every
    // nested field error in `data` (`{"backups":{"s3":{"bucket":{...}}}}`).
    if let Err(invalid) = settings.validate() {
        return ApiError::new(
            StatusCode::BAD_REQUEST,
            "An error occurred while saving the new settings.",
            nested_validation_data(&invalid),
        )
        .into_response();
    }

    if app.save_settings(settings).await.is_err() {
        return ApiError::bad_request("An error occurred while saving the new settings.")
            .into_response();
    }

    Json(redacted(&app.settings())).into_response()
}

/// Folds PocketBase's flat validation field paths into its nested `data`
/// envelope (`["backups", "s3", "bucket"]` →
/// `{"backups":{"s3":{"bucket":{"code":...,"message":...}}}}`).
fn nested_validation_data(errors: &[ferrobase_core::SettingsValidationError]) -> Value {
    let mut root = serde_json::Map::new();
    for error in errors {
        let leaf = json!({
            "code": error.code,
            "message": error.message,
        });
        let mut node = &mut root;
        let (last, parents) = error
            .path
            .split_last()
            .expect("validation path is never empty");
        for segment in parents {
            let entry = node
                .entry((*segment).to_owned())
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
            if !entry.is_object() {
                *entry = Value::Object(serde_json::Map::new());
            }
            node = entry.as_object_mut().expect("object was just ensured");
        }
        node.insert((*last).to_owned(), leaf);
    }
    Value::Object(root)
}

/// Serializes settings the way PocketBase's `Settings.MarshalJSON` does:
/// sensitive values are omitted.
fn redacted(settings: &Settings) -> Value {
    let mut value = serde_json::to_value(settings).unwrap_or_else(|_| json!({}));

    if let Some(smtp) = value.get_mut("smtp").and_then(Value::as_object_mut) {
        smtp.remove("password");
    }
    for path in [("s3", "secret"), ("backups", "secret")] {
        let (parent, key) = path;
        if let Some(object) = value.get_mut(parent).and_then(Value::as_object_mut) {
            if let Some(s3) = object.get_mut("s3").and_then(Value::as_object_mut) {
                s3.remove(key);
            } else if parent == "s3" {
                object.remove(key);
            }
        }
    }

    value
}

fn merge_json(base: &mut Value, patch: Value) {
    match (base, patch) {
        (Value::Object(base_map), Value::Object(patch_map)) => {
            for (key, value) in patch_map {
                if let Some(existing) = base_map.get_mut(&key) {
                    merge_json(existing, value);
                } else {
                    base_map.insert(key, value);
                }
            }
        }
        (base, patch) => *base = patch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router;
    use axum::body::Body;
    use axum::http::{Request as HttpRequest, header};
    use ferrobase_auth::jwt;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    async fn test_router() -> (axum::Router, Arc<App>, String) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-api-settings-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            id
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.unwrap();

        app.db()
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO `_superusers`
                        (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                     VALUES ('su_test', '', 'tokenkey_test', 'su@example.com', 0, 1,
                             '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let collection = app.collection("_superusers").expect("superusers");
        let secret = collection
            .options
            .as_auth()
            .unwrap()
            .auth_token
            .secret
            .clone();
        let claims = jwt::auth_claims("su_test", collection.id.clone());
        let token = jwt::sign_for(
            claims,
            &format!("tokenkey_test{secret}"),
            std::time::Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .unwrap();

        let app = Arc::new(app);
        (router(Arc::clone(&app)), app, token)
    }

    #[tokio::test]
    async fn guest_settings_get_is_401() {
        let (router, _app, _token) = test_router().await;
        let response = router
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/settings")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            String::from_utf8_lossy(&bytes),
            r#"{"data":{},"message":"The request requires valid record authorization token.","status":401}"#
        );
    }

    #[tokio::test]
    async fn superuser_can_get_redacted_settings() {
        let (router, _app, token) = test_router().await;
        let response = router
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/settings")
                    .header(header::AUTHORIZATION, &token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["meta"]["appName"], "Acme");
        assert!(value["smtp"].get("password").is_none());
        assert!(value["s3"].get("secret").is_none());
    }

    #[tokio::test]
    async fn patch_updates_and_persists_settings() {
        let (router, app, token) = test_router().await;
        let response = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("PATCH")
                    .uri("/api/settings")
                    .header(header::AUTHORIZATION, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"meta":{"appName":"Ferrobase"}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(app.settings().meta.app_name, "Ferrobase");

        let loaded = Settings::load(app.db(), &app.config().settings_encryption())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.meta.app_name, "Ferrobase");
    }

    #[tokio::test]
    async fn invalid_token_is_401() {
        let (router, _app, _token) = test_router().await;
        let response = router
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/settings")
                    .header(header::AUTHORIZATION, "not-a-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert!(
            String::from_utf8_lossy(&bytes)
                .contains("The request requires valid record authorization token.")
        );
    }

    // ---------------------------------------------------------------
    // `settings.backups.cron` validation
    // ---------------------------------------------------------------

    async fn patch_settings(router: &axum::Router, token: &str, body: &str) -> (StatusCode, Value) {
        let response = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("PATCH")
                    .uri("/api/settings")
                    .header(header::AUTHORIZATION, token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap();

        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, value)
    }

    #[tokio::test]
    async fn invalid_backup_cron_matches_go_validation_envelope() {
        let (router, app, token) = test_router().await;

        let (status, body) =
            patch_settings(&router, &token, r#"{"backups":{"cron":"invalid"}}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            serde_json::json!({
                "status": 400,
                "message": "An error occurred while saving the new settings.",
                "data": {
                    "backups": {
                        "cron": {
                            "code": "validation_invalid_cron",
                            "message": "Invalid cron expression - must be a valid macro or to have exactly 5 space separated segments."
                        }
                    }
                }
            })
        );

        // The failed PATCH must not change the in-memory or persisted settings.
        assert_eq!(app.settings().backups.cron, "");
        let loaded = Settings::load(app.db(), &ferrobase_core::SettingsEncryption::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.backups.cron, "");
        assert!(app.cron().get("__pbAutoBackup__").is_none());
    }

    #[tokio::test]
    async fn invalid_cron_segment_message_matches_go() {
        let (router, app, token) = test_router().await;

        // A parseable segment count but an out-of-range value uses Go's
        // segment error text (sentenized by the envelope).
        let (status, body) =
            patch_settings(&router, &token, r#"{"backups":{"cron":"99 * * * *"}}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["data"]["backups"]["cron"],
            serde_json::json!({
                "code": "validation_invalid_cron",
                "message": "Invalid segment value - must be between the min and max of the segment.",
            })
        );
        assert_eq!(app.settings().backups.cron, "");
    }

    #[tokio::test]
    async fn invalid_cron_keeps_the_existing_schedule_and_valid_cron_reactivates_it() {
        let (router, app, token) = test_router().await;

        // A valid expression registers `__pbAutoBackup__`.
        let (status, _) =
            patch_settings(&router, &token, r#"{"backups":{"cron":"*/10 * * * *"}}"#).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(app.settings().backups.cron, "*/10 * * * *");
        let job = app.cron().get("__pbAutoBackup__").expect("autobackup job");
        assert_eq!(job.expression(), "*/10 * * * *");

        // The rejected PATCH leaves both the scheduler and the snapshot alone.
        let (status, _) = patch_settings(&router, &token, r#"{"backups":{"cron":"nope"}}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(app.settings().backups.cron, "*/10 * * * *");
        let job = app.cron().get("__pbAutoBackup__").expect("autobackup job");
        assert_eq!(job.expression(), "*/10 * * * *");

        let loaded = Settings::load(app.db(), &ferrobase_core::SettingsEncryption::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.backups.cron, "*/10 * * * *");
    }
}
