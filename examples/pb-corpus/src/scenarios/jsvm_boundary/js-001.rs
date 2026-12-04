// id: js-001
// source: mrwyndham/pocketbase-stripe
//         https://github.com/mrwyndham/pocketbase-stripe/blob/e16b57b148b58f9da1f8e212ab3307f5e8075a0d/main.go#L57-L71
//         (MIT, e16b57b148b58f9da1f8e212ab3307f5e8075a0d)
// go:
//   // register JSVM plugin for JavaScript hooks
//   jsvm.MustRegister(app, jsvm.Config{
//       HooksWatch:    true,
//       HooksPoolSize: 25,
//   })
//
//   // register all routes
//   app.OnServe().BindFunc(func(se *core.ServeEvent) error {
//       se.Router.GET("/goext/{name}", handleHello)
//       se.Router.POST("/create-checkout-session", handleCreateCheckoutSession)
//       se.Router.POST("/create-portal-link", handleCreatePortalLink)
//       se.Router.POST("/stripe", handleStripeWebhook)
//
//       return se.Next()
//   })
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: `jsvm.MustRegister` has **no Rust counterpart** — there is no
// runtime to register and no `pb_hooks` directory to watch. A Ferrobase
// extension is compiled Rust: its hooks are `AppHooks` bindings and its routes
// are mounted on `RouteTable`. `OnServe().BindFunc` + `se.Router.*` is the
// builder's own route table; `se.Next()` is the serve step the builder performs
// after every scenario hook ran. The stripe SDK calls behind the three handlers
// are stubbed with the same response shapes, because the row maps the
// Go+JS coexistence, not the Stripe client.
//
// unsupported:jsvm.plugin_registration — no JS runtime, hooks watch or VM pool.

use super::*;

/// `GET /goext/{name}`.
async fn handle_hello(context: RouteContext) -> Result<Response, ApiError> {
    let name = context.param("name")?.to_owned();
    Ok(Response::json(
        json!({ "message": format!("Hello {name}") }),
    ))
}

/// `POST /create-checkout-session` (the Stripe SDK call is stubbed).
async fn create_checkout_session(mut context: RouteContext) -> Result<Response, ApiError> {
    let body: Value = context.json().await?;
    Ok(Response::json(json!({
        "id": "cs_test_corpus",
        "url": "https://checkout.stripe.test/cs_test_corpus",
        "customer": body.get("customerId").cloned().unwrap_or(Value::Null),
    })))
}

/// `POST /create-portal-link` (the Stripe SDK call is stubbed).
async fn create_portal_link(_context: RouteContext) -> Result<Response, ApiError> {
    Ok(Response::json(json!({
        "url": "https://billing.stripe.test/session",
    })))
}

/// `POST /stripe` (the webhook body is accepted; signature work is js-019).
async fn stripe_webhook(mut context: RouteContext) -> Result<Response, ApiError> {
    let body: Value = context.json().await?;
    Ok(Response::json(
        json!({ "received": body.get("type").cloned() }),
    ))
}

#[tokio::test]
async fn js_001_go_and_hooks_coexist_in_one_compiled_process() {
    let mut test = RouteTest::boot().await;

    // The extension's HTTP surface is the same four routes the Go `main.go`
    // mounts inside `OnServe`.
    test.start(|table| {
        table.get("/goext/{name}", handle_hello);
        table.post("/create-checkout-session", create_checkout_session);
        table.post("/create-portal-link", create_portal_link);
        table.post("/stripe", stripe_webhook);
    })
    .await;

    let reply = test.get("/goext/world").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json(), json!({ "message": "Hello world" }));

    let reply = test
        .post_json(
            "/create-checkout-session",
            json!({ "customerId": "cus_corpus" }),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["customer"], json!("cus_corpus"));

    let reply = test.post_json("/create-portal-link", json!({})).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert!(
        reply.json()["url"]
            .as_str()
            .is_some_and(|url| url.starts_with("https://")),
        "the portal handler answers a redirect URL"
    );

    let reply = test
        .post_json("/stripe", json!({ "type": "checkout.session.completed" }))
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.json()["received"],
        json!("checkout.session.completed")
    );

    // A path outside the mounted table is a plain 404: the table, not a JS
    // router, owns the surface.
    let reply = test.get("/not-mounted").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);

    test.shutdown().await;
}
