// id: spec-settings-004
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/settings.go#L61-L61
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/settings.go:61
// go: `OnSettingsUpdateRequest`'s default `e.Next()` runs `App.Save(newSettings)`;
//     a validation failure is a `400` whose `data` is the nested
//     `validation.Errors` tree and the stored snapshot is unchanged. So
//     "reject invalid settings" works either by returning an error from the
//     hook or by letting the model validator reject the save.
//
// Design intent: the settings model validator is the last line of defence —
// even an extension that forgot to validate a submitted port cannot persist an
// impossible value. The scenario submits `smtp.port = -1`, asserts the nested
// `data.smtp.port` error and that the live snapshot still has the default port,
// then submits a valid port and asserts it is stored.

use serde_json::json;

use super::Corpus;

#[tokio::test]
async fn spec_settings_base_004() {
    let corpus = Corpus::boot(|_| {}).await;
    assert_eq!(
        corpus.app.app().settings().smtp.port,
        587,
        "fresh settings carry PocketBase's default SMTP port"
    );

    // Invalid: Go keeps the port as a plain int and validates `min = 0`.
    let reply = corpus
        .patch("/api/settings", json!({"smtp": {"port": -1}}))
        .await;
    assert_eq!(reply.status, 400, "invalid port: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["message"], "An error occurred while saving the new settings.",
        "{body}"
    );
    assert_eq!(
        body["data"]["smtp"]["port"]["code"], "validation_min_greater_equal_than_required",
        "the error is nested under the submitted field: {body}"
    );
    assert_eq!(
        body["data"]["smtp"]["port"]["message"],
        "Must be no less than 0."
    );
    assert_eq!(
        body["data"]["smtp"]["port"]["params"]["threshold"], 0,
        "{body}"
    );
    assert_eq!(
        corpus.app.app().settings().smtp.port,
        587,
        "a rejected save must leave the live snapshot untouched"
    );

    // Valid: the stored snapshot follows the patch.
    let reply = corpus
        .patch("/api/settings", json!({"smtp": {"port": 2525}}))
        .await;
    assert_eq!(reply.status, 200, "valid port: {}", reply.text());
    assert_eq!(reply.json()["smtp"]["port"], 2525);
    assert_eq!(corpus.app.app().settings().smtp.port, 2525);
}
