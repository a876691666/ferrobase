// id: spec-platform-auth-012
// pb_ref: POST /api/collections/{collection}/confirm-verification — apis/record_auth_verification_confirm.go:12
// design intent: consumes a `verification` JWT, flips `verified=true`, rotates
// `tokenKey` when the password-auth policy requires it, and answers `204`.
// The token is validated before the hook: a tampered/invalid token is `400`,
// a token minted for another auth collection is `400` with
// `validation_token_collection_mismatch`, and confirming an already-verified
// record is idempotent.
//
// 场景摘要：Token from the mail → 204 and DB verified=1; confirm again → 204
// (idempotent); tampered token → 400; token of another collection → 400.

use std::sync::{Arc, Mutex};

use ferrobase_core::ChainEvent;
use serde_json::json;

use crate::{boot_with, post_json};

use super::{create_auth_collection, db_text, register_user};

/// One captured verification mail: the record's collection and its token.
#[derive(Clone, Debug)]
struct VerificationMail {
    collection: String,
    token: String,
}

#[tokio::test]
async fn spec_auth_034_confirm_verification_validates_the_token_and_is_idempotent() {
    let requests: Arc<Mutex<Vec<VerificationMail>>> = Arc::default();
    let request_sink = Arc::clone(&requests);
    let app = boot_with(move |hooks| {
        hooks.on_mailer_record_verification_send.bind(move |event| {
            let sink = Arc::clone(&request_sink);
            if let Some(token) = event.meta.get("token").and_then(serde_json::Value::as_str) {
                sink.lock()
                    .expect("verification mail log")
                    .push(VerificationMail {
                        collection: event.record.collection().name.clone(),
                        token: token.to_owned(),
                    });
            }
            event.skip_send = true;
            Box::pin(async move { event.next().await })
        });
    })
    .await;
    let user = register_user(&app, "users", "confirm@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();
    let reply = post_json(
        &app,
        "/api/collections/users/request-verification",
        json!({ "email": "confirm@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 204, "request verification: {}", reply.text());
    let users_token = {
        let captured = requests.lock().expect("verification mail log");
        captured
            .iter()
            .find(|mail| mail.collection == "users")
            .expect("the users verification mail")
            .token
            .clone()
    };

    let reply = post_json(
        &app,
        "/api/collections/users/confirm-verification",
        json!({ "token": users_token }),
    )
    .await;
    assert_eq!(reply.status, 204, "confirm: {}", reply.text());
    assert_eq!(
        db_text(&app, "SELECT verified FROM users WHERE id = ?1", &user_id).await,
        "1"
    );

    // Idempotent second confirm.
    let reply = post_json(
        &app,
        "/api/collections/users/confirm-verification",
        json!({ "token": users_token }),
    )
    .await;
    assert_eq!(reply.status, 204, "second confirm: {}", reply.text());

    // A tampered token fails signature verification.
    let mut tampered = users_token.clone();
    let last = tampered.pop().expect("token has a signature segment");
    tampered.push(if last == 'A' { 'B' } else { 'A' });
    let reply = post_json(
        &app,
        "/api/collections/users/confirm-verification",
        json!({ "token": tampered }),
    )
    .await;
    assert_eq!(reply.status, 400, "tampered token: {}", reply.text());
    assert_eq!(
        reply.json()["data"]["token"]["code"],
        json!("validation_invalid_token")
    );

    // A token minted for another auth collection is rejected with the
    // collection-mismatch field error.
    create_auth_collection(&app, "members").await;
    register_user(&app, "members", "member@corpus.local", "secret123").await;
    let reply = post_json(
        &app,
        "/api/collections/members/request-verification",
        json!({ "email": "member@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 204, "members request: {}", reply.text());
    let members_token = {
        let captured = requests.lock().expect("verification mail log");
        captured
            .iter()
            .find(|mail| mail.collection == "members")
            .expect("the members verification mail")
            .token
            .clone()
    };
    let reply = post_json(
        &app,
        "/api/collections/users/confirm-verification",
        json!({ "token": members_token }),
    )
    .await;
    assert_eq!(
        reply.status,
        400,
        "cross-collection token: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["data"]["token"]["code"],
        json!("validation_token_collection_mismatch")
    );
    assert_eq!(requests.lock().expect("verification mail log").len(), 2);
}
