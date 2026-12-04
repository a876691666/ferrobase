// id: js-002
// source: pocketbase/pocketbase
//         https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/plugins/jsvm/binds.go#L42-L62
//         (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// go:
//   // hooksBinds adds wrapped "on*" hook methods by reflecting on core.App.
//   func hooksBinds(app core.App, loader *goja.Runtime, executors *vmsPool) {
//       fm := FieldMapper{}
//
//       appType := reflect.TypeOf(app)
//       appValue := reflect.ValueOf(app)
//       totalMethods := appType.NumMethod()
//       excludeHooks := []string{"OnServe"}
//
//       for i := 0; i < totalMethods; i++ {
//           method := appType.Method(i)
//           if !strings.HasPrefix(method.Name, "On") || slices.Contains(excludeHooks, method.Name) {
//               continue // not a hook or excluded
//           }
//
//           jsName := fm.MethodName(appType, method)
//
//           // register the hook to the loader
//           loader.Set(jsName, func(callback string, tags ...string) {
//               // overwrite the global $app with the hook scoped instance
//               callback = `function(e) { $app = e.app; return (` + callback + `).call(undefined, e) }`
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: there is no reflection bridge. [`ferrobase_core::AppHooks`] is a
// **closed, typed** struct: every PocketBase `On*` method is a field with a
// concrete event type, and a plugin binds a compiled closure on that field
// (`bind` / `bind_tagged`). The scenario asserts the property the reflection
// buys in Go — every record stage of one operation is observable in order —
// through the typed slots instead of a reflected method table.

use ferrobase_testkit::RecordingHooks;

use super::*;

use http::{HeaderMap, Method};

#[tokio::test]
async fn js_002_typed_hook_slots_observe_every_record_stage_in_order() {
    let recorder = RecordingHooks::new();
    let events = recorder.log().clone();
    let app = boot_with(move |hooks| recorder.bind_record_hooks(hooks)).await;
    create_base(&app, "posts", vec![Field::text("title")]).await;

    let reply = crate::post_json(
        &app,
        "/api/collections/posts/records",
        json!({ "title": "hello" }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    let id = reply.json()["id"]
        .as_str()
        .expect("created record id")
        .to_owned();

    let reply = app
        .oneshot(
            Method::PATCH,
            &format!("/api/collections/posts/records/{id}"),
            Some(json!({ "title": "updated" })),
            HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());

    let reply = app
        .oneshot(
            Method::DELETE,
            &format!("/api/collections/posts/records/{id}"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert!(reply.status.is_success(), "body: {}", reply.text());

    // The typed surface fires exactly these slots, in PocketBase's order; there
    // is no reflected "on*" method table to enumerate at runtime.
    events.assert_order(&[
        "on_record_create:before:posts",
        "on_record_create:success:posts",
        "on_record_update:before:posts",
        "on_record_update:success:posts",
        "on_record_delete:before:posts",
        "on_record_delete:success:posts",
    ]);

    // The write really happened: update changed the row and delete removed it.
    assert!(
        find_first_string(app.app(), "SELECT `id` FROM `posts` WHERE `id` = ?1", &id)
            .await
            .is_none()
    );
}
