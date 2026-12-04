// id: js-004
// source: pocketbase/pocketbase
//         https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/plugins/jsvm/binds.go#L150-L167
//         (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// go:
//   func routerBinds(app core.App, loader *goja.Runtime, executors *vmsPool) {
//       loader.Set("routerAdd", func(method string, path string, handler goja.Value, middlewares ...goja.Value) {
//           wrappedMiddlewares, err := wrapMiddlewares(executors, middlewares...)
//           if err != nil {
//               panic("[routerAdd] failed to wrap middlewares: " + err.Error())
//           }
//
//           wrappedHandler, err := wrapHandlerFunc(executors, handler)
//           if err != nil {
//               panic("[routerAdd] failed to wrap handler: " + err.Error())
//           }
//
//           app.OnServe().BindFunc(func(e *core.ServeEvent) error {
//               e.Router.Route(strings.ToUpper(method), path, wrappedHandler).Bind(wrappedMiddlewares...)
//
//               return e.Next()
//           })
//       })
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: `routerAdd(method, path, handler, middlewares...)` →
// `RouteTable::get/post/...`; the wrapped JS middlewares become the route's
// `RouteAuth` policy (here `$apis.requireSuperuserAuth()` →
// `RouteAuth::Superuser`, which runs before the handler exactly like a wrapped
// middleware). The handler is a plain Rust `async fn`.
//
// Deviation: `RouteTable` has no extension-level `Layer` builder in this
// package (the tower `Route::layer` API needs the tower types, which the corpus
// package does not depend on), so a *custom* JS middleware is expressed as a
// check inside the handler when it is not one of the built-in auth policies.

use super::*;

/// The public handler `routerAdd("GET", "/api/hello", ...)` binds.
async fn hello(_context: RouteContext) -> Result<Response, ApiError> {
    Ok(Response::json(
        json!({ "message": "hello from a compiled handler" }),
    ))
}

/// The admin handler binding `$apis.requireSuperuserAuth()`.
async fn admin_echo(mut context: RouteContext) -> Result<Response, ApiError> {
    let body: Value = context.json().await?;
    Ok(Response::json(json!({ "echo": body })))
}

#[tokio::test]
async fn js_004_router_add_mounts_method_and_auth_policy() {
    let mut test = RouteTest::boot().await;
    seed_superuser(test.test_app()).await;

    test.start(|table| {
        table.get("/api/hello", hello);
        table
            .post("/api/admin/echo", admin_echo)
            .with_auth(RouteAuth::Superuser);
    })
    .await;

    // Public GET, no middleware: the handler runs.
    let reply = test.get("/api/hello").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("hello from a compiled handler")
    );

    // The wrapped `$apis.requireSuperuserAuth()` middleware refuses before the
    // handler.
    let reply = test
        .post_json("/api/admin/echo", json!({ "probe": true }))
        .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        reply.json()["message"],
        json!("The request requires valid record authorization token.")
    );

    // The real superuser login (same endpoint the JS session used) passes it.
    let token = test
        .login("_superusers", SUPERUSER_EMAIL, CORPUS_PASSWORD)
        .await;
    let reply = test
        .post_json_as("/api/admin/echo", json!({ "probe": true }), &token)
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["echo"], json!({ "probe": true }));

    test.shutdown().await;
}
