// id: js-015
// source: secanis/stjorna
//         https://github.com/secanis/stjorna/blob/c26cab0dc681fe82e912d1b3d875128806bde58d/pocketbase/pb_hooks/api_keys.pb.js#L63-L82
//         (AGPL-3.0-only, c26cab0dc681fe82e912d1b3d875128806bde58d)
// go: behaviour summary only (AGPL source: no code text). The module mounts a
//     read and a write endpoint for API keys, both behind
//     `$apis.requireSuperuserAuth()`, and answers with `e.json`.
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: `routerAdd(method, path, handler, $apis.requireSuperuserAuth())` →
// `RouteTable` route + `RouteAuth::Superuser`; `e.json(status, body)` →
// `Response::json` / `ApiError` for the non-200 case. Both handlers are compiled
// `async fn`s instead of JS closures.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

/// Values handed out by the write endpoint (the JS `$security.randomString`).
static NEXT_KEY: AtomicUsize = AtomicUsize::new(1);

/// `GET /api/api-keys`: the key list.
async fn list_keys(context: RouteContext) -> Result<Response, ApiError> {
    let keys = context
        .app()
        .db()
        .with_conn(|connection| {
            let mut statement =
                connection.prepare("SELECT `id`, `label`, `key` FROM `api_keys` ORDER BY `id`")?;
            let rows = statement.query_map([], |row| {
                Ok(json!({
                    "id": row.get::<_, String>(0)?,
                    "label": row.get::<_, String>(1)?,
                    "key": row.get::<_, String>(2)?,
                }))
            })?;
            Ok(rows.filter_map(Result::ok).collect::<Vec<_>>())
        })
        .await
        .map_err(|error| ApiError::internal(format!("list api keys: {error}")))?;
    Ok(Response::json(json!({ "items": keys })))
}

/// `POST /api/api-keys`: mint one key.
async fn create_key(mut context: RouteContext) -> Result<Response, ApiError> {
    let body: Value = context.json().await?;
    let label = body
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_owned();
    let sequence = NEXT_KEY.fetch_add(1, Ordering::SeqCst);
    let key = format!("sk_corpus_{sequence:04}");
    let id = format!("key_js015_{sequence:04}");
    let sql = "INSERT INTO `api_keys` (`id`, `label`, `key`) VALUES (?1, ?2, ?3)";
    let (row_id, row_label, row_key) = (id.clone(), label.clone(), key.clone());
    context
        .app()
        .db()
        .with_write(move |connection| {
            connection.execute(sql, [row_id.as_str(), row_label.as_str(), row_key.as_str()])?;
            Ok(())
        })
        .await
        .map_err(|error| ApiError::internal(format!("insert api key: {error}")))?;
    Ok(Response::json(
        json!({ "id": id, "label": label, "key": key }),
    ))
}

#[tokio::test]
async fn js_015_api_key_routes_require_superuser() {
    let mut test = RouteTest::boot().await;
    seed_superuser(test.test_app()).await;
    create_base(
        test.test_app(),
        "api_keys",
        vec![Field::text("label"), Field::text("key")],
    )
    .await;

    test.start(|table| {
        table
            .get("/api/api-keys", list_keys)
            .with_auth(RouteAuth::Superuser);
        table
            .post("/api/api-keys", create_key)
            .with_auth(RouteAuth::Superuser);
    })
    .await;

    // Both verbs are guarded (`RequireSuperuserAuth` on each `routerAdd`).
    for reply in [
        test.get("/api/api-keys").await,
        test.post_json("/api/api-keys", json!({ "label": "ci" }))
            .await,
    ] {
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            reply.json()["message"],
            json!("The request requires valid record authorization token.")
        );
    }

    let token = test
        .login("_superusers", SUPERUSER_EMAIL, CORPUS_PASSWORD)
        .await;

    let reply = test
        .post_json_as("/api/api-keys", json!({ "label": "ci" }), &token)
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    let created = reply.json();
    assert_eq!(created["label"], json!("ci"));
    let key = created["key"].as_str().expect("minted key").to_owned();
    assert!(key.starts_with("sk_corpus_"), "{key}");

    let reply = test.get_as("/api/api-keys", &token).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    let items = reply.json()["items"]
        .as_array()
        .expect("the list payload")
        .clone();
    assert_eq!(items.len(), 1, "the minted key is listed");
    assert_eq!(items[0]["key"], json!(key));

    test.shutdown().await;
}
