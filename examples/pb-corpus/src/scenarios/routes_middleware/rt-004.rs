//! rt-004 — versioned REST routes with per-method auth (pb-ext).
//!
//! source: magooney-loon/pb-ext
//!         https://github.com/magooney-loon/pb-ext/blob/a70d3f1d0bf95f6a35934f228cfc092e51835b83/cmd/server/routes.go#L77-L85
//!         (MIT, a70d3f1d0bf95f6a35934f228cfc092e51835b83)
//! go: `registerV1Routes` mounts `GET /api/v1/todos` (public) and
//!     `POST /api/v1/todos`, `PATCH|DELETE /api/v1/todos/{id}` each with
//!     `.Bind(apis.RequireAuth())`; `GET /api/v1/todos/{id}` stays public.
//!
//! Mapping: the prefix group is `RouteTable::group("/api/v1")`. Ferrobase's
//! `RouteAuth` is route-wide (one policy per path, shared by its methods), so
//! the per-method `RequireAuth` binding is expressed as `RouteAuth::Optional`
//! plus `RouteContext::require_auth()` inside the mutating handlers. The
//! observable contract is identical: unauthenticated mutations get the 401
//! envelope, reads stay public.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

// id: rt-004
#[tokio::test]
async fn rt_004_versioned_routes_with_per_method_auth() {
    let mut test = RouteTest::boot().await;
    create_auth_collection(test.test_app(), "accounts").await;
    seed_auth_user(
        test.test_app(),
        "accounts",
        "usr_rt004",
        "rt004@corpus.local",
    )
    .await;

    let todos: Arc<Mutex<Vec<Value>>> = Arc::default();
    let next_id = Arc::new(AtomicUsize::new(1));

    let list = {
        let todos = Arc::clone(&todos);
        move |_context: RouteContext| {
            let todos = Arc::clone(&todos);
            async move {
                let items = todos.lock().expect("todo store").clone();
                Ok::<_, ApiError>(Response::json(json!({ "items": items })))
            }
        }
    };
    let create = {
        let todos = Arc::clone(&todos);
        let next_id = Arc::clone(&next_id);
        move |mut context: RouteContext| {
            let todos = Arc::clone(&todos);
            let next_id = Arc::clone(&next_id);
            async move {
                // `apis.RequireAuth()` on this method only.
                let owner = context.require_auth()?.record.id.clone();
                let body: Value = context.json().await?;
                let id = format!("todo_{}", next_id.fetch_add(1, Ordering::SeqCst));
                let todo = json!({
                    "id": id,
                    "title": body.get("title").and_then(Value::as_str).unwrap_or_default(),
                    "owner": owner,
                });
                todos.lock().expect("todo store").push(todo.clone());
                Ok::<_, ApiError>(Response::json(todo))
            }
        }
    };
    let get_one = {
        let todos = Arc::clone(&todos);
        move |context: RouteContext| {
            let todos = Arc::clone(&todos);
            async move {
                let id = context.param("id")?.to_owned();
                let found = todos
                    .lock()
                    .expect("todo store")
                    .iter()
                    .find(|todo| todo.get("id").and_then(Value::as_str) == Some(id.as_str()))
                    .cloned();
                match found {
                    Some(todo) => Ok::<_, ApiError>(Response::json(todo)),
                    None => Err(ApiError::not_found()),
                }
            }
        }
    };
    let update = {
        let todos = Arc::clone(&todos);
        move |mut context: RouteContext| {
            let todos = Arc::clone(&todos);
            async move {
                context.require_auth()?;
                let id = context.param("id")?.to_owned();
                let body: Value = context.json().await?;
                let mut items = todos.lock().expect("todo store");
                let Some(todo) = items
                    .iter_mut()
                    .find(|todo| todo.get("id").and_then(Value::as_str) == Some(id.as_str()))
                else {
                    return Err(ApiError::not_found());
                };
                if let Some(title) = body.get("title").and_then(Value::as_str) {
                    todo["title"] = json!(title);
                }
                Ok(Response::json(todo.clone()))
            }
        }
    };
    let delete = {
        let todos = Arc::clone(&todos);
        move |context: RouteContext| {
            let todos = Arc::clone(&todos);
            async move {
                context.require_auth()?;
                let id = context.param("id")?.to_owned();
                let mut items = todos.lock().expect("todo store");
                let before = items.len();
                items.retain(|todo| todo.get("id").and_then(Value::as_str) != Some(id.as_str()));
                if items.len() == before {
                    return Err(ApiError::not_found());
                }
                Ok::<_, ApiError>(Response::json(json!({ "deleted": id })))
            }
        }
    };

    test.start(|table| {
        table.group("/api/v1").get("/todos", list);
        table.group("/api/v1").post("/todos", create);
        table.group("/api/v1").get("/todos/{id}", get_one);
        table.group("/api/v1").patch("/todos/{id}", update);
        table.group("/api/v1").delete("/todos/{id}", delete);
    })
    .await;

    // The read route is public.
    let reply = test.get("/api/v1/todos").await;
    reply.assert_ok();
    assert_eq!(reply.json(), json!({ "items": [] }));

    // The mutation route requires a record token.
    let reply = test
        .post_json("/api/v1/todos", json!({ "title": "write tests" }))
        .await;
    reply.assert_envelope(
        401,
        "The request requires valid record authorization token.",
    );

    let token = test
        .login("accounts", "rt004@corpus.local", CORPUS_PASSWORD)
        .await;
    let reply = test
        .post_json_as("/api/v1/todos", json!({ "title": "write tests" }), &token)
        .await;
    reply.assert_ok();
    assert_eq!(reply.json()["title"], "write tests");
    assert_eq!(reply.json()["owner"], "usr_rt004");
    let todo_id = reply.json()["id"].as_str().expect("created id").to_owned();

    let reply = test.get(&format!("/api/v1/todos/{todo_id}")).await;
    reply.assert_ok();
    assert_eq!(reply.json()["id"], todo_id);

    let reply = test
        .send(
            Method::PATCH,
            &format!("/api/v1/todos/{todo_id}"),
            Some(json!({ "title": "ship it" })),
            &[],
        )
        .await;
    reply.assert_status(401);

    let auth = format!("Bearer {token}");
    let reply = test
        .send(
            Method::PATCH,
            &format!("/api/v1/todos/{todo_id}"),
            Some(json!({ "title": "ship it" })),
            &[("authorization", auth.as_str())],
        )
        .await;
    reply.assert_ok();
    assert_eq!(reply.json()["title"], "ship it");

    let reply = test
        .send(
            Method::DELETE,
            &format!("/api/v1/todos/{todo_id}"),
            None,
            &[],
        )
        .await;
    reply.assert_status(401);

    let reply = test
        .send(
            Method::DELETE,
            &format!("/api/v1/todos/{todo_id}"),
            None,
            &[("authorization", auth.as_str())],
        )
        .await;
    reply.assert_ok();
    assert_eq!(reply.json()["deleted"], todo_id);

    let reply = test.get(&format!("/api/v1/todos/{todo_id}")).await;
    reply.assert_status(404);

    test.shutdown().await;
}
