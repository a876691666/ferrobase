//! rt-040 — instance CRUD REST routes (pockethost).
//!
//! source: pockethost/pockethost
//!         https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/cmd/pockethost/mothership_instance_routes.go#L17-L26
//!         (MIT, f23384696449805a966f1d8c9761d131934c296a)
//! go: `registerInstanceRoutes` mounts `POST /api/instance` (create),
//!     `PUT /api/instance/{id}` (update), `POST /api/instance/{id}/duplicate`
//!     and `DELETE /api/instance/{id}`; each handler reads the path value and
//!     the JSON body and saves/deletes through the instance record service.
//!
//! Mapping: one `RouteTable` registration per method/path, `RouteContext::param`
//! for the path values and `RouteContext::json` for the bodies. The instance
//! store here is an in-memory map (the extension's record service is a
//! pockethost concern); the scenario pins the REST contract: method/path
//! routing, path parameters, JSON bodies, 404 for unknown ids and 204 on delete.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

type InstanceStore = Arc<Mutex<BTreeMap<String, Value>>>;

// id: rt-040
#[tokio::test]
async fn rt_040_instance_crud_rest_routes() {
    let mut test = RouteTest::boot().await;
    let instances: InstanceStore = Arc::default();
    let next_id = Arc::new(AtomicUsize::new(1));

    let create = {
        let instances = Arc::clone(&instances);
        let next_id = Arc::clone(&next_id);
        move |mut context: RouteContext| {
            let instances = Arc::clone(&instances);
            let next_id = Arc::clone(&next_id);
            async move {
                let body: Value = context.json().await?;
                let id = format!("ins_{}", next_id.fetch_add(1, Ordering::SeqCst));
                let instance = json!({
                    "id": id,
                    "name": body.get("name").and_then(Value::as_str).unwrap_or_default(),
                    "region": body.get("region").and_then(Value::as_str).unwrap_or_default(),
                });
                instances
                    .lock()
                    .expect("instance store")
                    .insert(id, instance.clone());
                Ok::<_, ApiError>(Response::json_status(StatusCode::CREATED, instance))
            }
        }
    };
    let update = {
        let instances = Arc::clone(&instances);
        move |mut context: RouteContext| {
            let instances = Arc::clone(&instances);
            async move {
                let id = context.param("id")?.to_owned();
                let body: Value = context.json().await?;
                let mut store = instances.lock().expect("instance store");
                let Some(instance) = store.get_mut(&id) else {
                    return Err(ApiError::not_found());
                };
                if let Some(name) = body.get("name").and_then(Value::as_str) {
                    instance["name"] = json!(name);
                }
                Ok(Response::json(instance.clone()))
            }
        }
    };
    let duplicate = {
        let instances = Arc::clone(&instances);
        let next_id = Arc::clone(&next_id);
        move |context: RouteContext| {
            let instances = Arc::clone(&instances);
            let next_id = Arc::clone(&next_id);
            async move {
                let id = context.param("id")?.to_owned();
                let mut store = instances.lock().expect("instance store");
                let Some(source) = store.get(&id).cloned() else {
                    return Err(ApiError::not_found());
                };
                let new_id = format!("ins_{}", next_id.fetch_add(1, Ordering::SeqCst));
                let mut copy = source;
                copy["id"] = json!(new_id);
                store.insert(new_id, copy.clone());
                Ok::<_, ApiError>(Response::json_status(StatusCode::CREATED, copy))
            }
        }
    };
    let delete = {
        let instances = Arc::clone(&instances);
        move |context: RouteContext| {
            let instances = Arc::clone(&instances);
            async move {
                let id = context.param("id")?.to_owned();
                let removed = instances.lock().expect("instance store").remove(&id);
                match removed {
                    Some(_) => Ok::<_, ApiError>(Response::no_content()),
                    None => Err(ApiError::not_found()),
                }
            }
        }
    };

    test.start(|table| {
        table.post("/api/instance", create);
        table.put("/api/instance/{id}", update);
        table.post("/api/instance/{id}/duplicate", duplicate);
        table.delete("/api/instance/{id}", delete);
    })
    .await;

    // Create.
    let reply = test
        .post_json("/api/instance", json!({ "name": "alpha", "region": "sfo" }))
        .await;
    reply.assert_status(201);
    assert_eq!(reply.json()["id"], "ins_1");
    assert_eq!(reply.json()["name"], "alpha");
    assert_eq!(reply.json()["region"], "sfo");

    // Update by path id.
    let reply = test
        .send(
            Method::PUT,
            "/api/instance/ins_1",
            Some(json!({ "name": "beta" })),
            &[],
        )
        .await;
    reply.assert_ok();
    assert_eq!(reply.json()["id"], "ins_1");
    assert_eq!(reply.json()["name"], "beta");
    assert_eq!(reply.json()["region"], "sfo");

    // Duplicate the instance under a fresh id.
    let reply = test
        .post_json("/api/instance/ins_1/duplicate", json!({}))
        .await;
    reply.assert_status(201);
    assert_eq!(reply.json()["id"], "ins_2");
    assert_eq!(reply.json()["name"], "beta");

    // Unknown ids are the PocketBase 404 envelope.
    let reply = test
        .send(
            Method::PUT,
            "/api/instance/missing",
            Some(json!({ "name": "nope" })),
            &[],
        )
        .await;
    reply.assert_envelope(404, "The requested resource wasn't found.");

    // Delete returns 204 without a body, and a second delete is a 404.
    let reply = test
        .send(Method::DELETE, "/api/instance/ins_1", None, &[])
        .await;
    reply.assert_status(204);
    assert!(reply.body.is_empty(), "204 must not carry a body");

    let reply = test
        .send(Method::DELETE, "/api/instance/ins_1", None, &[])
        .await;
    reply.assert_status(404);

    test.shutdown().await;
}
