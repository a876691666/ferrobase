// id: js-019
// source: mrwyndham/pocketbase-stripe
//         https://github.com/mrwyndham/pocketbase-stripe/blob/e16b57b148b58f9da1f8e212ab3307f5e8075a0d/hooks/main.pb.js#L52-L72
//         (MIT, e16b57b148b58f9da1f8e212ab3307f5e8075a0d)
// go:
//   routerAdd("POST", "/stripe", (e) => {
//       const secret = "your_stripe_signing_secret_here";
//
//       const info = e.requestInfo();
//       let signature = info.headers["stripe_signature"] || '';
//       const rawBody = readerToString(e.request.body)
//       signature = signature.split(',').reduce((accum, x) => {
//           const [k, v] = x.split('=');
//           return { ...accum, [k]: v };
//       }, {});
//
//       const hash = $security.hs256(`${signature.t}.${rawBody}`, secret);
//
//       const isValid = $security.equal(hash, signature.v1);
//       if (!isValid) {
//           throw new BadRequestError(`Invalid webhook signature.`);
//       }
//       const data = info.body;
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: `e.requestInfo()` headers → `RouteContext::header`;
// `readerToString(e.request.body)` → `RouteContext::bytes` (the handler owns the
// raw body, so JS's "stringify the body" copy is unnecessary);
// `$security.hs256` → HMAC-SHA256 (`hmac` + `sha2`, hex);
// `$security.equal` → [`security_equal`]; `throw new BadRequestError` →
// `ApiError::bad_request`, which renders the same `400` envelope.

use super::*;

/// Stripe signing secret used by the scenario.
const WEBHOOK_SECRET: &str = "whsec_js019_corpus";

/// `POST /stripe`: verify the signature over the raw body, then accept it.
async fn stripe_webhook(mut context: RouteContext) -> Result<Response, ApiError> {
    let header = context
        .header("stripe-signature")
        .unwrap_or_default()
        .to_owned();
    let raw_body = context.bytes().await?;

    // `signature.split(',').reduce(...)` → `{t, v1}`.
    let mut timestamp = None;
    let mut signature = None;
    for part in header.split(',') {
        let Some((name, value)) = part.trim().split_once('=') else {
            continue;
        };
        match name {
            "t" => timestamp = Some(value.to_owned()),
            "v1" => signature = Some(value.to_owned()),
            _ => {}
        }
    }
    let (Some(timestamp), Some(signature)) = (timestamp, signature) else {
        return Err(ApiError::bad_request("Invalid webhook signature."));
    };

    // `$security.hs256(`${signature.t}.${rawBody}`, secret)`
    let signed = format!("{timestamp}.{}", String::from_utf8_lossy(&raw_body));
    let expected = hmac_sha256_hex(WEBHOOK_SECRET.as_bytes(), signed.as_bytes());
    if !security_equal(&expected, &signature) {
        return Err(ApiError::bad_request("Invalid webhook signature."));
    }

    let data: Value =
        serde_json::from_slice(&raw_body).map_err(|_| ApiError::bad_request("Invalid payload."))?;
    Ok(Response::json(json!({
        "received": data.get("type").cloned().unwrap_or(Value::Null),
    })))
}

/// Signs one body the way Stripe does (`t=<unix>,v1=<hex>`).
fn stripe_signature(timestamp: &str, body: &[u8]) -> String {
    let signed = format!("{timestamp}.{}", String::from_utf8_lossy(body));
    let digest = hmac_sha256_hex(WEBHOOK_SECRET.as_bytes(), signed.as_bytes());
    format!("t={timestamp},v1={digest}")
}

#[tokio::test]
async fn js_019_stripe_webhook_verifies_the_raw_body_signature() {
    let mut test = RouteTest::boot().await;
    test.start(|table| {
        table.post("/stripe", stripe_webhook);
    })
    .await;

    let body = json!({ "type": "checkout.session.completed", "id": "evt_1" })
        .to_string()
        .into_bytes();

    // A valid signature over `{t}.{raw body}` is accepted.
    let signature = stripe_signature("1700000000", &body);
    let reply = test
        .send_raw(
            http::Method::POST,
            "/stripe",
            body.clone(),
            &[
                ("content-type", "application/json"),
                ("stripe-signature", signature.as_str()),
            ],
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.json()["received"],
        json!("checkout.session.completed")
    );

    // A tampered body keeps the signature but changes the digest.
    let reply = test
        .send_raw(
            http::Method::POST,
            "/stripe",
            br#"{"type":"checkout.session.completed","id":"evt_2"}"#.to_vec(),
            &[
                ("content-type", "application/json"),
                ("stripe-signature", signature.as_str()),
            ],
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()["message"], json!("Invalid webhook signature."));

    // A missing header is the same rejection (the JS `|| ''` path).
    let reply = test
        .send_raw(
            http::Method::POST,
            "/stripe",
            body,
            &[("content-type", "application/json")],
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()["message"], json!("Invalid webhook signature."));

    test.shutdown().await;
}
