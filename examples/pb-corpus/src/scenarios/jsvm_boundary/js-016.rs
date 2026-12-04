// id: js-016
// source: secanis/stjorna
//         https://github.com/secanis/stjorna/blob/c26cab0dc681fe82e912d1b3d875128806bde58d/pocketbase/pb_hooks/oidc_config.pb.js#L8-L27
//         (AGPL-3.0-only, c26cab0dc681fe82e912d1b3d875128806bde58d)
// go: behaviour summary only (AGPL source: no code text). A public route reads
//     the OIDC settings row with `$app.findRecordsByFilter(...)`, projects a
//     subset of it and answers with `e.json(200, ...)`.
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: `$app.findRecordsByFilter("oidc_settings", "provider = {:p}")` → a
// bound SQL query on `App::db()` (the record service exposes point reads; the
// filter form is the DB handle, which is what the manifest names); `e.json(200,
// payload)` → `Response::json`. The projection happens in Rust, so the response
// body is the assertion.

use super::*;

/// `GET /api/oidc/config`: project the configured provider row.
async fn oidc_config(context: RouteContext) -> Result<Response, ApiError> {
    let provider = "default".to_owned();
    let row = context
        .app()
        .db()
        .with_conn(move |connection| {
            let mut statement = connection.prepare(
                "SELECT `issuer`, `clientId`, `scopes` FROM `oidc_settings`
                 WHERE `provider` = ?1 LIMIT 1",
            )?;
            let mut rows = statement.query([provider.as_str()])?;
            match rows.next()? {
                Some(row) => Ok(Some((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))),
                None => Ok(None),
            }
        })
        .await
        .map_err(|error| ApiError::internal(format!("read the oidc settings: {error}")))?;

    match row {
        Some((issuer, client_id, scopes)) => Ok(Response::json(json!({
            "enabled": true,
            "issuer": issuer,
            "clientId": client_id,
            "scopes": scopes.split(' ').filter(|scope| !scope.is_empty()).collect::<Vec<_>>(),
        }))),
        // The JS route answers an `enabled: false` body when no row exists.
        None => Ok(Response::json(json!({ "enabled": false }))),
    }
}

#[tokio::test]
async fn js_016_oidc_config_route_projects_a_queried_row() {
    let mut test = RouteTest::boot().await;
    create_base(
        test.test_app(),
        "oidc_settings",
        vec![
            Field::text("provider"),
            Field::text("issuer"),
            Field::text("clientId"),
            Field::text("scopes"),
        ],
    )
    .await;

    test.start(|table| {
        table.get("/api/oidc/config", oidc_config);
    })
    .await;

    // No configured provider yet: the route's own `enabled: false` body.
    let reply = test.get("/api/oidc/config").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json(), json!({ "enabled": false }));

    // Store the provider row the hook reads (the admin UI's save path).
    let reply = test
        .post_json(
            "/api/collections/oidc_settings/records",
            json!({
                "provider": "default",
                "issuer": "https://idp.corpus.local",
                "clientId": "stjorna-client",
                "scopes": "openid email profile",
            }),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());

    let reply = test.get("/api/oidc/config").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.json(),
        json!({
            "enabled": true,
            "issuer": "https://idp.corpus.local",
            "clientId": "stjorna-client",
            "scopes": ["openid", "email", "profile"],
        })
    );

    test.shutdown().await;
}
