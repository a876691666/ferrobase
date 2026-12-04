// id: life-018
// source: pocketonehq/pocketone
//         https://github.com/pocketonehq/pocketone/blob/66e478fac0cc847d05b7ba9c0d5144f033e88096/ext/vacuum/vacuum.go#L130-L150
//         (MIT, 66e478fac0cc847d05b7ba9c0d5144f033e88096)
// license: MIT, commit 66e478fac0cc847d05b7ba9c0d5144f033e88096
// pb_ref: ext/vacuum/vacuum.go:130-150 (`app.OnServe().BindFunc(func(se) {
//         se.UIExtensions = append(...); return se.Next() })` and
//         `app.OnTerminate().BindFunc(func(e) { v.stop(); return e.Next() })`).
//
// design intent (from the PocketBase source): the vacuum extension mounts its
// admin UI extension and (re)schedules its background worker when the app
// serves, then stops the worker in `OnTerminate`. The two slots bracket the
// server's lifetime: the worker starts before the first request is accepted and
// stops during graceful shutdown.
//
// Ferrobase mapping: `ServerBuilder::on_serve` is the serve slot and
// `AppHooks::on_terminate` (bound before bootstrap, exactly like `main.go`) is
// the terminate slot; `ServeEvent::add_ui_extension` is the name-only UI
// extension surface. The scenario records the worker lifecycle in one log and
// asserts the order after `RunningServer::shutdown` drains the server task.
//
// deferred: the dashboard JS runtime that would load the extension (ADR 0007).

use std::sync::{Arc, Mutex};

use http::StatusCode;

use super::start_server;

#[tokio::test]
async fn life_018_ui_extension_and_worker_stop_on_terminate() {
    let worker: Arc<Mutex<Vec<String>>> = Arc::default();
    let stopper = Arc::clone(&worker);
    let app = crate::boot_with(move |hooks| {
        hooks.on_terminate.bind(move |_event| {
            stopper
                .lock()
                .expect("worker log")
                .push("worker-stopped".to_owned());
            Ok(())
        });
    })
    .await;

    let extensions = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured = Arc::clone(&extensions);
    let starter = Arc::clone(&worker);
    let server = start_server(app.app_arc(), move |builder| {
        builder.on_serve(move |event| {
            event.add_ui_extension("vacuum");
            starter
                .lock()
                .expect("worker log")
                .push("worker-scheduled".to_owned());
            *captured.lock().expect("ui extensions") = event.ui_extensions().to_vec();
            Ok(())
        });
    })
    .await;

    assert_eq!(
        *extensions.lock().expect("ui extensions"),
        vec!["vacuum".to_owned()]
    );
    assert_eq!(
        *worker.lock().expect("worker log"),
        vec!["worker-scheduled".to_owned()],
        "the worker starts when the app serves"
    );

    let reply = server.get("/api/health").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());

    server.shutdown().await;
    assert_eq!(
        *worker.lock().expect("worker log"),
        vec!["worker-scheduled".to_owned(), "worker-stopped".to_owned()],
        "terminate stops the worker after the serve-time schedule"
    );
    app.events().assert_contains("on_terminate");
}
