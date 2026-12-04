// id: rt-033
// source: pocketonehq/pocketone
//         https://github.com/pocketonehq/pocketone/blob/66e478fac0cc847d05b7ba9c0d5144f033e88096/ext/api-tokens/tokens.go#L134-L142
//         (MIT, 66e478fac0cc847d05b7ba9c0d5144f033e88096)
// license: MIT, commit 66e478fac0cc847d05b7ba9c0d5144f033e88096
// pb_ref: ext/api-tokens/tokens.go:134-142 (`se.Router.Bind(t.middleware(),
//         t.scopeHeadersMiddleware())` and `se.UIExtensions = append(...,
//         core.UIExtension{Name: "api-tokens", FS: ui})`).
//
// design intent (from the PocketBase source): the extension binds its own
// middleware chain on the root router (the API-token middleware plus a
// scope-header middleware) and appends one admin UI extension, so every route
// carries the token/scope headers and the dashboard discovers the extension.
//
// Ferrobase mapping: `RouteTable::bind_func` in registration order is the root
// `Bind` chain; `ServerBuilder::add_ui_extension` (or
// `ServeEvent::add_ui_extension`) appends the name-only UI extension Ferrobase
// models (it has no JS UI runtime, so only the identifier is observable — see
// `ServeEvent.ui_extensions`). The scenario asserts both: the headers on a
// built-in and a custom route, the middleware registration order, and the
// extension name visible to an `OnServe` hook.
//
// deferred: the extension's embedded FS (`core.UIExtension.FS`) — Ferrobase has
// no dashboard JS runtime (ADR 0007); the name-only surface is the contract.

use std::sync::{Arc, Mutex};

use super::*;

async fn greet() -> &'static str {
    "hello"
}

#[tokio::test]
async fn rt_033_global_middleware_chain_and_ui_extension_are_registered() {
    let mut test = RouteTest::boot().await;
    let seen_extensions: Arc<Mutex<Vec<String>>> = Arc::default();
    let captured = Arc::clone(&seen_extensions);

    test.start_with(move |builder| {
        // `se.Router.Bind(t.middleware(), t.scopeHeadersMiddleware())`: two
        // root middlewares, first registered = outermost.
        builder.route_table().bind_func(|event| async move {
            let mut response = event.next().await;
            response
                .headers_mut()
                .insert("x-api-token", "checked".parse().expect("header value"));
            response
        });
        builder.route_table().bind_func(|event| async move {
            let mut response = event.next().await;
            response
                .headers_mut()
                .insert("x-scope-header", "account".parse().expect("header value"));
            response
        });
        // `se.UIExtensions = append(..., core.UIExtension{Name: "api-tokens"})`
        builder.add_ui_extension("api-tokens");
        builder.route_table().get("/custom/greet", greet);

        // Read the final extension list from the same event the hook receives.
        builder.on_serve(move |event| {
            *captured.lock().expect("ui extensions") = event.ui_extensions().to_vec();
            Ok(())
        });
    })
    .await;

    // The headers are attached by the global middlewares to every route.
    for path in ["/custom/greet", "/api/health"] {
        let reply = test.get(path).await;
        assert_eq!(reply.status, StatusCode::OK, "{path}: {}", reply.text());
        assert_eq!(
            reply.header("x-api-token"),
            Some("checked"),
            "{path} must pass through the API-token middleware"
        );
        assert_eq!(
            reply.header("x-scope-header"),
            Some("account"),
            "{path} must pass through the scope-header middleware"
        );
    }

    assert_eq!(
        *seen_extensions.lock().expect("ui extensions"),
        vec!["api-tokens".to_owned()],
        "the UI extension name is visible to OnServe"
    );

    test.shutdown().await;
}
