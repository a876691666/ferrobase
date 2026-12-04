// id: spec-platform-settings-008
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/settings_model.go#L521-L521
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/settings_model.go:521
// go: `settings.meta` carries appName, appURL, accentColor, senderName,
//     senderAddress and hideControls. `MetaConfig.Validate` requires a non-empty
//     appName/senderName, a valid URL for appURL and a valid email for
//     senderAddress (`accentColor` is blank-tolerant, but a non-blank value
//     must be a 7-character hex color). The dashboard and the mail templates
//     read these values; hideControls only hides UI controls.
//
// Design intent: rebranding an instance is a settings-only operation. The
// scenario pins the nested validation envelope for a bad URL, that a valid
// branding PATCH persists and is returned, that outgoing mail uses the
// configured default sender, and that hideControls does not gate the API.

use std::sync::Arc;

use ferrobase_jobs::mailer::MemoryMailer;
use ferrobase_schema::Field;
use serde_json::json;

use super::Corpus;
use crate::create_base;

#[tokio::test]
async fn spec_platform_settings_008() {
    let corpus = Corpus::boot(|_| {}).await;

    // A malformed app URL is rejected under `data.meta.appURL`.
    let reply = corpus
        .patch("/api/settings", json!({"meta": {"appURL": "not-a-url"}}))
        .await;
    assert_eq!(reply.status, 400, "invalid appURL: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["data"]["meta"]["appURL"],
        json!({"code": "validation_is_url", "message": "Must be a valid URL."}),
        "{body}"
    );

    // A valid branding PATCH persists and is returned verbatim.
    let reply = corpus
        .patch(
            "/api/settings",
            json!({
                "meta": {
                    "appName": "Corpus",
                    "appURL": "https://corpus.example",
                    "accentColor": "#ff0000",
                    "senderName": "Corpus Support",
                    "senderAddress": "hello@corpus.example",
                    "hideControls": true,
                }
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "branding PATCH: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["meta"]["appName"], "Corpus");
    assert_eq!(body["meta"]["appURL"], "https://corpus.example");
    assert_eq!(body["meta"]["accentColor"], "#ff0000");
    assert_eq!(body["meta"]["senderName"], "Corpus Support");
    assert_eq!(body["meta"]["senderAddress"], "hello@corpus.example");
    assert_eq!(body["meta"]["hideControls"], true);

    let body = corpus.get("/api/settings").await.json();
    assert_eq!(body["meta"]["appName"], "Corpus");
    assert_eq!(body["meta"]["senderAddress"], "hello@corpus.example");

    // A test email uses `meta.senderName`/`meta.senderAddress` as the From.
    let memory = Arc::new(MemoryMailer::new());
    corpus.app.app().set_mailer_override(memory.clone());
    let reply = corpus
        .post(
            "/api/settings/test/email",
            json!({"email": "user@example.com", "template": "verification"}),
        )
        .await;
    assert_eq!(reply.status, 204, "test email: {}", reply.text());
    let message = memory.last().expect("the captured message");
    assert_eq!(
        message.from.name, "Corpus Support",
        "meta.senderName is the display name: {message:?}"
    );
    assert_eq!(
        message.from.address, "hello@corpus.example",
        "meta.senderAddress is the envelope sender: {message:?}"
    );

    // hideControls only affects the admin UI; public API routes keep working.
    create_base(&corpus.app, "branded_posts", vec![Field::text("title")]).await;
    let reply = corpus
        .app
        .oneshot(
            http::Method::GET,
            "/api/collections/branded_posts/records",
            None,
            http::HeaderMap::new(),
        )
        .await;
    assert_eq!(
        reply.status,
        200,
        "hideControls must not gate record APIs: {}",
        reply.text()
    );
    assert!(corpus.app.app().settings().meta.hide_controls);
}
