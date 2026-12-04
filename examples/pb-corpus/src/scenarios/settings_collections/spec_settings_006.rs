// id: spec-platform-settings-006
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/settings.go#L78-L78
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/settings.go:78
// go: `POST /api/settings/test/s3` validates `filesystem` (`storage` or
//     `backups`), loads that S3 config, and runs PocketBase's real probe: a
//     SigV4-signed `PUT Object` of `test.txt` under a random
//     `pb_settings_test_<5>` prefix followed by a prefix delete. Success is
//     `204`; a disabled config or a backend failure is `400` with
//     `Failed to test the S3 filesystem. Raw error: \n...`; an unknown
//     `filesystem` value is a validation error under `data.filesystem`.
//
// Design intent: the settings screen offers a "test S3 connection" button for
// both the storage and the backups bucket. The scenario asserts the probe
// really exercises put + list + delete against the configured bucket, and that
// the disabled and failing paths return the error text an operator sees.

use serde_json::json;

use super::Corpus;
use super::spec_settings_support::MockS3;

#[tokio::test]
async fn spec_platform_settings_006() {
    let corpus = Corpus::boot(|_| {}).await;

    // The endpoint is superuser-only.
    let reply = crate::post_json(
        &corpus.app,
        "/api/settings/test/s3",
        json!({"filesystem": "storage"}),
    )
    .await;
    assert_eq!(reply.status, 401, "guest S3 test: {}", reply.text());

    let s3 = MockS3::start().await;
    let reply = corpus
        .patch(
            "/api/settings",
            json!({
                "s3": {
                    "enabled": true,
                    "bucket": "corpus-bucket",
                    "region": "us-east-1",
                    "endpoint": s3.endpoint(),
                    "accessKey": "corpus-access",
                    "secret": "corpus-secret",
                    "forcePathStyle": true,
                }
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "S3 settings PATCH: {}", reply.text());

    // A reachable bucket answers 204 after a real put/list/delete probe.
    let reply = corpus
        .post("/api/settings/test/s3", json!({"filesystem": "storage"}))
        .await;
    assert_eq!(reply.status, 204, "S3 probe: {}", reply.text());
    assert!(reply.body.is_empty(), "204 carries no body");
    let requests = s3.requests();
    assert!(
        requests.iter().any(|(method, target)| {
            method == "PUT" && target.contains("/corpus-bucket/pb_settings_test_")
        }),
        "the probe uploaded test.txt under the random prefix: {requests:?}"
    );
    assert!(
        requests
            .iter()
            .any(|(method, target)| method == "GET" && target.contains("list-type=2")),
        "the probe listed the prefix before deleting it: {requests:?}"
    );
    assert!(
        requests
            .iter()
            .any(|(method, target)| method == "DELETE" && target.contains("test.txt")),
        "the probe deleted the uploaded object: {requests:?}"
    );

    // `backups` resolves `settings.backups.s3`, which is still disabled.
    let reply = corpus
        .post("/api/settings/test/s3", json!({"filesystem": "backups"}))
        .await;
    assert_eq!(reply.status, 400, "disabled backups S3: {}", reply.text());
    let body = reply.json();
    let message = body["message"].as_str().expect("the error message");
    assert!(
        message.starts_with("Failed to test the S3 filesystem. Raw error:"),
        "{body}"
    );
    assert!(
        message.contains("not enabled"),
        "a disabled config keeps the raw driver text: {body}"
    );
    assert_eq!(body["data"], json!({}), "{body}");

    // An unknown filesystem is a form validation error, not a probe failure.
    let reply = corpus
        .post("/api/settings/test/s3", json!({"filesystem": "nope"}))
        .await;
    assert_eq!(reply.status, 400, "unknown filesystem: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["data"]["filesystem"],
        json!({"code": "validation_in_invalid", "message": "Must be a valid value."}),
        "{body}"
    );

    // A failing bucket (denied credentials) keeps Go's raw-error suffix.
    s3.deny_requests();
    let reply = corpus
        .post("/api/settings/test/s3", json!({"filesystem": "storage"}))
        .await;
    assert_eq!(reply.status, 400, "denied S3 probe: {}", reply.text());
    let body = reply.json();
    let message = body["message"].as_str().expect("the error message");
    assert!(
        message.starts_with("Failed to test the S3 filesystem. Raw error:"),
        "{body}"
    );
}
