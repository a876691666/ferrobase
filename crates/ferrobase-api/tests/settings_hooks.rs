//! `OnSettingsListRequest` / `OnSettingsUpdateRequest` integration tests.
//!
//! PocketBase triggers both hooks from the `/api/settings` handlers: the list
//! hook after the settings snapshot was cloned and before the response is
//! serialized, the update hook after the PATCH body was bound/merged and before
//! `Settings.Validate`/`Save`. These tests pin the contract: exactly one event
//! per request, the old/new snapshots, mutation of the update snapshot is
//! persisted, and a handler error aborts with PocketBase's generic `400`
//! envelope (not the handlers' own `400` messages).

mod common;

use common::unique_dir;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::router;
use ferrobase_auth::jwt;
use ferrobase_core::{App, ChainEvent, Config, Error, Settings, hooks::hook_error};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

/// Bootstraps an app with a seeded superuser and returns its auth token.
async fn test_app() -> (App, String) {
    let config = Config::new(unique_dir("app"), "127.0.0.1:0".parse().unwrap(), true);
    let mut app = App::new(config);
    app.bootstrap().await.expect("bootstrap app");

    app.db()
        .with_write(|conn| {
            conn.execute(
                "INSERT INTO `_superusers`
                    (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                 VALUES ('su_settings_hooks', '', 'settings_token_key', 'su@example.com', 0, 1,
                         '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                [],
            )?;
            Ok(())
        })
        .await
        .expect("seed superuser");

    let collection = app
        .collection("_superusers")
        .expect("superusers collection");
    let secret = collection
        .options
        .as_auth()
        .expect("auth options")
        .auth_token
        .secret
        .clone();
    let claims = jwt::auth_claims("su_settings_hooks", collection.id.clone());
    let token = jwt::sign_for(
        claims,
        &format!("settings_token_key{secret}"),
        Duration::from_secs(3600),
        ferrobase_auth::now_unix(),
    )
    .expect("sign superuser token");
    (app, token)
}

async fn send(
    app: &Arc<App>,
    method: Method,
    body: Option<&str>,
    token: &str,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri("/api/settings")
        .header(header::AUTHORIZATION, token);
    if body.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    let response = router(Arc::clone(app))
        .oneshot(
            builder
                .body(body.map_or_else(Body::empty, |body| Body::from(body.to_owned())))
                .expect("build request"),
        )
        .await
        .expect("router response");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("read response body")
        .to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("json response")
    };
    (status, value)
}

fn assert_generic_400(status: StatusCode, body: &Value) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body,
        &json!({
            "status": 400,
            "message": "Something went wrong while processing your request.",
            "data": {},
        }),
        "a settings hook error must keep PocketBase's generic 400 envelope"
    );
}

#[tokio::test]
async fn list_hook_fires_once_and_can_replace_the_response_settings() {
    let (mut app, token) = test_app().await;

    #[derive(Clone, Debug)]
    struct Seen {
        actor_id: String,
        actor_collection: String,
        method: String,
        context: String,
        app_name: String,
    }
    let log: Arc<Mutex<Vec<Seen>>> = Arc::new(Mutex::new(Vec::new()));
    let hooked = Arc::clone(&log);
    app.hooks_mut().on_settings_list_request.bind(move |event| {
        hooked.lock().unwrap().push(Seen {
            actor_id: event
                .actor
                .as_ref()
                .map(|a| a.id.clone())
                .unwrap_or_default(),
            actor_collection: event
                .actor
                .as_ref()
                .map(|a| a.collection.clone())
                .unwrap_or_default(),
            method: event.context.method.clone(),
            context: event.context.context.clone(),
            app_name: event.settings.meta.app_name.clone(),
        });
        // A handler may replace the snapshot; the replacement is what the
        // handler serializes into the response.
        let mut replacement = (*event.settings).clone();
        replacement.meta.app_name = "FromListHook".to_owned();
        event.settings = Arc::new(replacement);
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });
    let app = Arc::new(app);

    let (status, body) = send(&app, Method::GET, None, &token).await;
    assert_eq!(status, StatusCode::OK, "response: {body}");
    assert_eq!(body["meta"]["appName"], "FromListHook");

    let seen = log.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "the list hook must fire exactly once");
    assert_eq!(seen[0].actor_id, "su_settings_hooks");
    assert_eq!(seen[0].actor_collection, "_superusers");
    assert_eq!(seen[0].method, "GET");
    assert_eq!(seen[0].context, "default");
    assert_eq!(
        seen[0].app_name, "Acme",
        "the hook sees the current snapshot"
    );

    // The replacement is response-only: it must not mutate the app settings.
    assert_eq!(app.settings().meta.app_name, "Acme");
}

#[tokio::test]
async fn list_hook_error_aborts_with_generic_400() {
    let (mut app, token) = test_app().await;
    app.hooks_mut()
        .on_settings_list_request
        .bind(|_| Box::pin(async { Err(hook_error("list boom")) }));
    let app = Arc::new(app);

    let (status, body) = send(&app, Method::GET, None, &token).await;
    assert_generic_400(status, &body);
}

#[tokio::test]
async fn update_hook_sees_old_and_new_and_its_replacement_is_saved() {
    let (mut app, token) = test_app().await;

    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let hooked = Arc::clone(&seen);
    app.hooks_mut()
        .on_settings_update_request
        .bind(move |event| {
            hooked.lock().unwrap().push((
                event.old.meta.app_name.clone(),
                event.new.meta.app_name.clone(),
            ));
            // Replace the merged snapshot: the handler's version is the one
            // validated and persisted.
            let mut replacement = (*event.new).clone();
            replacement.meta.app_name = "FromUpdateHook".to_owned();
            event.new = Arc::new(replacement);
            Box::pin(async move {
                event.next().await?;
                Ok(())
            })
        });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PATCH,
        Some(r#"{"meta":{"appName":"Patched"}}"#),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");
    assert_eq!(body["meta"]["appName"], "FromUpdateHook");

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "the update hook must fire exactly once");
    assert_eq!(seen[0].0, "Acme", "old is the pre-PATCH snapshot");
    assert_eq!(seen[0].1, "Patched", "new is the merged snapshot");

    // The hook's snapshot is what got stored, in memory and in `_params`.
    assert_eq!(app.settings().meta.app_name, "FromUpdateHook");
    let loaded = Settings::load(app.db(), &ferrobase_core::SettingsEncryption::default())
        .await
        .expect("load settings")
        .expect("stored settings");
    assert_eq!(loaded.meta.app_name, "FromUpdateHook");
}

#[tokio::test]
async fn update_hook_error_aborts_with_generic_400_and_persists_nothing() {
    let (mut app, token) = test_app().await;
    app.hooks_mut()
        .on_settings_update_request
        .bind(|_| Box::pin(async { Err(hook_error("update boom")) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PATCH,
        Some(r#"{"meta":{"appName":"Rejected"}}"#),
        &token,
    )
    .await;
    assert_generic_400(status, &body);

    assert_eq!(app.settings().meta.app_name, "Acme");
    let loaded = Settings::load(app.db(), &ferrobase_core::SettingsEncryption::default())
        .await
        .expect("load settings")
        .expect("stored settings");
    assert_eq!(loaded.meta.app_name, "Acme");
}

#[tokio::test]
async fn update_hook_replacement_is_validated_before_it_is_saved() {
    let (mut app, token) = test_app().await;
    app.hooks_mut().on_settings_update_request.bind(|event| {
        // A replacement that violates `Settings.Validate` still follows the
        // normal validation path (400 with the nested field errors).
        let mut replacement = (*event.new).clone();
        replacement.meta.app_name = String::new();
        event.new = Arc::new(replacement);
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });
    let app = Arc::new(app);

    let (status, body) = send(&app, Method::PATCH, Some("{}"), &token).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"],
        "An error occurred while saving the new settings."
    );
    assert_eq!(
        body["data"]["meta"]["appName"]["code"],
        "validation_required"
    );
    assert_eq!(app.settings().meta.app_name, "Acme");
}

/// A typed `Error::Api` from the update hook keeps its status/message/data
/// instead of the handler's generic `400`.
#[tokio::test]
async fn update_hook_typed_error_is_verbatim() {
    let (mut app, token) = test_app().await;
    app.hooks_mut()
        .on_settings_update_request
        .bind(|_| Box::pin(async { Err(Error::api(403, "nope", json!({"reason": "settings"}))) }));
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PATCH,
        Some(r#"{"meta":{"appName":"Hooked"}}"#),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "response: {body}");
    assert_eq!(body["status"], 403);
    assert_eq!(body["message"], "Nope.");
    assert_eq!(body["data"], json!({"reason": "settings"}));
    assert_eq!(
        app.settings().meta.app_name,
        "Acme",
        "the aborted update must not persist the submitted snapshot"
    );
}

/// A handler that replaces the snapshot and calls `next()` runs the default
/// work: the event's configuration is validated, persisted and returned.
#[tokio::test]
async fn update_hook_next_persists_the_event_snapshot() {
    let (mut app, token) = test_app().await;
    app.hooks_mut().on_settings_update_request.bind(|event| {
        let mut replacement = (*event.new).clone();
        replacement.meta.app_name = "FromNextHook".to_owned();
        event.new = Arc::new(replacement);
        Box::pin(async move {
            event.next().await?;
            Ok(())
        })
    });
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PATCH,
        Some(r#"{"meta":{"appName":"Patched"}}"#),
        &token,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "response: {body}");
    assert_eq!(body["meta"]["appName"], "FromNextHook");
    assert_eq!(
        app.settings().meta.app_name,
        "FromNextHook",
        "next() must run the default save with the handler's snapshot"
    );
    let loaded = Settings::load(app.db(), &ferrobase_core::SettingsEncryption::default())
        .await
        .expect("load settings")
        .expect("stored settings");
    assert_eq!(
        loaded.meta.app_name, "FromNextHook",
        "the handler's snapshot is what got persisted"
    );
}
