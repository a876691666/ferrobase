//! rt-012 — verify a Stripe webhook from the raw body (pocketbase-stripe).
//!
//! source: mrwyndham/pocketbase-stripe
//!         https://github.com/mrwyndham/pocketbase-stripe/blob/e16b57b148b58f9da1f8e212ab3307f5e8075a0d/main.go#L353-L380
//!         (MIT, e16b57b148b58f9da1f8e212ab3307f5e8075a0d)
//! go: the handler reads the body with `io.ReadAll(e.Request.Body)`, takes the
//!     `Stripe-Signature` header, runs `webhook.ConstructEvent(payload, sig,
//!     WHSEC)` and answers 400 `{"failure": "webhook verification failed"}` when
//!     verification fails. The verified event type then selects the collection
//!     to write.
//!
//! Mapping: raw body → `RouteContext::bytes`; header → `RouteContext::header`.
//! The signature is a real HMAC-SHA256 (`hmac` + `sha2` + `hex`) over Stripe's
//! signed payload `"{timestamp}.{raw_body}"`, verified in constant time, so the
//! scenario pins both halves of the extension's contract: the header format
//! (`t=...,v1=<hex>`) and the fact that the HMAC covers the *raw* body — any
//! body byte change invalidates an otherwise valid signature.

use super::*;

async fn stripe_webhook(mut context: RouteContext) -> Result<Response, ApiError> {
    // `payload, err := io.ReadAll(e.Request.Body)` — the exact bytes.
    let payload = context.bytes().await?;
    // `signatureHeader := e.Request.Header.Get("Stripe-Signature")`
    let signature = context.header("stripe-signature");

    let verified = signature
        .is_some_and(|header| verify_stripe_signature(STRIPE_WEBHOOK_SECRET, header, &payload));
    if !verified {
        return Ok(Response::json_status(
            StatusCode::BAD_REQUEST,
            json!({ "failure": "webhook verification failed" }),
        ));
    }

    let event: Value = serde_json::from_slice(&payload).unwrap_or(Value::Null);
    Ok(Response::json(json!({
        "received": event.get("type").cloned().unwrap_or(Value::Null),
    })))
}

// id: rt-012
#[tokio::test]
async fn rt_012_webhook_signature_is_verified_over_the_raw_body() {
    let mut test = RouteTest::boot().await;
    test.start(|table| {
        table.post("/api/stripe/webhook", stripe_webhook);
    })
    .await;

    let payload = br#"{"type":"product.updated","data":{"id":"prod_1"}}"#.to_vec();
    // A fixed timestamp + payload with the real HMAC-SHA256 digest value.
    let signature = stripe_signature(STRIPE_WEBHOOK_SECRET, "1700000000", &payload);
    assert_eq!(
        signature,
        "t=1700000000,v1=02bb3388fe17e6f1181fc0363c5a1dc614e6b8661adc2f3c1e65112764d5dbee"
    );

    // Missing header: verification fails with the extension's JSON body.
    let reply = test
        .send_raw(
            Method::POST,
            "/api/stripe/webhook",
            payload.clone(),
            &[("content-type", "application/json")],
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.json(),
        json!({ "failure": "webhook verification failed" })
    );

    // Wrong signature: same failure.
    let reply = test
        .send_raw(
            Method::POST,
            "/api/stripe/webhook",
            payload.clone(),
            &[
                ("content-type", "application/json"),
                ("stripe-signature", "v1=deadbeefdeadbeef"),
            ],
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.json(),
        json!({ "failure": "webhook verification failed" })
    );

    // The signature is over the raw bytes: the same header with one changed
    // body byte must not verify.
    let mut tampered = payload.clone();
    tampered[0] = b'[';
    let reply = test
        .send_raw(
            Method::POST,
            "/api/stripe/webhook",
            tampered,
            &[
                ("content-type", "application/json"),
                ("stripe-signature", signature.as_str()),
            ],
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);

    // A valid signature reaches the event handler.
    let reply = test
        .send_raw(
            Method::POST,
            "/api/stripe/webhook",
            payload,
            &[
                ("content-type", "application/json"),
                ("stripe-signature", signature.as_str()),
            ],
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["received"], "product.updated");

    test.shutdown().await;
}
