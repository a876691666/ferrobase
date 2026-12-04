// id: js-008
// source: secanis/stjorna
//         https://github.com/secanis/stjorna/blob/c26cab0dc681fe82e912d1b3d875128806bde58d/pocketbase/pb_hooks/superusers.pb.js#L181-L189
//         (AGPL-3.0-only, c26cab0dc681fe82e912d1b3d875128806bde58d)
// go: behaviour summary only (AGPL source: no code text). The hook file installs
//     a process-wide request middleware (`routerUse`) that runs before every
//     route: when the request is a superuser request whose account is marked
//     inactive, the middleware answers 403 and never calls `next()`, so no
//     handler runs. Active superusers and anonymous requests continue.
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: `routerUse(fn)` has no direct counterpart — Ferrobase has no app-wide
// router middleware registration (the per-route `Route::layer` builder needs the
// tower types, which this package does not depend on). The equivalent is a
// route policy: `RouteAuth::Optional` loads the token, then the same guard runs
// as the first statement of every handler it protects. The observable contract
// is identical — inactive superuser 403 before the handler, anonymous 401,
// active superuser served — which is what the assertions pin.
//
// Deviation: the guard is bound per route instead of process-wide; a Ferrobase
// embedder that needs the global form wraps the `RouteTable` it builds.

use std::sync::Arc;

use ferrobase_core::App;

use super::*;

/// Collection holding the ids of deactivated superusers.
const DISABLED: &str = "disabled_superusers";

/// The JS middleware's `inactive` lookup (`$app.findFirstRecordByData(...)`).
async fn is_deactivated(app: Arc<App>, superuser_id: String) -> bool {
    app.db()
        .with_conn(move |connection| {
            let mut statement = connection
                .prepare("SELECT `id` FROM `disabled_superusers` WHERE `user` = ?1 LIMIT 1")?;
            let mut rows = statement.query([superuser_id.as_str()])?;
            Ok(rows.next()?.is_some())
        })
        .await
        .unwrap_or(false)
}

/// One guarded handler (the middleware + handler pair).
async fn guarded(context: RouteContext) -> Result<Response, ApiError> {
    // `if (!e.Auth) return e.Json(401, ...)`.
    let auth = context.require_auth()?;
    if !auth.record.is_superuser() {
        return Err(ApiError::forbidden(
            "You are not allowed to perform this request.",
        ));
    }
    let superuser_id = auth.record.id.clone();
    if is_deactivated(Arc::clone(context.app()), superuser_id).await {
        return Err(ApiError::forbidden("This account has been disabled."));
    }
    Ok(Response::json(json!({ "ok": true })))
}

#[tokio::test]
async fn js_008_disabled_superuser_is_refused_before_the_handler() {
    let mut test = RouteTest::boot().await;
    seed_superuser(test.test_app()).await;
    create_base(test.test_app(), DISABLED, vec![Field::text("user")]).await;

    test.start(|table| {
        table
            .get("/api/guarded", guarded)
            .with_auth(RouteAuth::Optional);
    })
    .await;

    // Anonymous: the guard's own 401 message.
    let reply = test.get("/api/guarded").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        reply.json()["message"],
        json!("The request requires valid record authorization token.")
    );

    // Active superuser: served.
    let token = test
        .login("_superusers", SUPERUSER_EMAIL, CORPUS_PASSWORD)
        .await;
    let reply = test.get_as("/api/guarded", &token).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["ok"], json!(true));

    // Deactivate the account: the very next request is refused by the guard.
    test.test_app()
        .app()
        .db()
        .with_write(|connection| {
            connection.execute(
                "INSERT INTO `disabled_superusers` (`id`, `user`) VALUES ('dis_js008', ?1)",
                [SUPERUSER_ID],
            )?;
            Ok(())
        })
        .await
        .expect("mark the corpus superuser inactive");

    let reply = test.get_as("/api/guarded", &token).await;
    assert_eq!(
        reply.status,
        StatusCode::FORBIDDEN,
        "body: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["message"],
        json!("This account has been disabled.")
    );

    test.shutdown().await;
}
