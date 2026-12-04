// id: life-017
// source: pocketonehq/pocketone
//         https://github.com/pocketonehq/pocketone/blob/66e478fac0cc847d05b7ba9c0d5144f033e88096/ext/extkit/contracts.go#L138-L158
//         (MIT, 66e478fac0cc847d05b7ba9c0d5144f033e88096)
// license: MIT, commit 66e478fac0cc847d05b7ba9c0d5144f033e88096
// pb_ref: ext/extkit/contracts.go:138-158 (`app.OnBootstrap().BindFunc(func(e) {
//         if err := e.Next(); err != nil { ... }; _, err := seal(); ... })` then
//         `app.OnServe().BindFunc(func(se) { auto, err := seal(); if auto { ...;
//         mountUIs(app, se) }; return se.Next() })`).
//
// design intent (from the PocketBase source): bootstrap runs first and seals the
// extension contracts; every later serve (including a restart) re-seals (the
// second `seal()` returns `auto=false` once sealed) and mounts the UI
// extensions only when the seal reports a fresh build. The two phases therefore
// have a fixed order: bootstrap -> seal -> serve -> mount.
//
// Ferrobase mapping: `AppHooks::on_bootstrap` is the bootstrap slot (it runs
// inside `App::bootstrap`, before any router exists) and
// `ServerBuilder::on_serve` is the serve slot. The scenario models the
// `seal()`/`auto` pair with a shared flag: the bootstrap handler seals, the
// serve handler observes it and mounts the UI extension. The second serve
// re-seals and reports `auto=false`; that restart half has no in-process
// restart in Ferrobase, so it is described rather than run.
//
// deferred: the contract registry (`extkit.Contract.ProvideDefault`/`seal`) and
// the in-process restart. The lifecycle order and the `auto` gate are
// observable.

use std::sync::{Arc, Mutex};

use http::StatusCode;

use super::start_server;

#[tokio::test]
async fn life_017_bootstrap_seals_contracts_before_serve_mounts_uis() {
    let sealed = Arc::new(Mutex::new(false));
    let sealer = Arc::clone(&sealed);
    let app = crate::boot_with(move |hooks| {
        hooks.on_bootstrap.bind(move |_event| {
            // `if err := e.Next(); err != nil { return err }; seal()`
            *sealer.lock().expect("seal flag") = true;
            Ok(())
        });
    })
    .await;
    // The bootstrap hook already ran during `TestApp` construction.
    assert!(
        *sealed.lock().expect("seal flag"),
        "bootstrap seals the contracts"
    );

    let extensions = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured = Arc::clone(&extensions);
    let mount_flag = Arc::clone(&sealed);
    let events = app.events().clone();
    let server = start_server(app.app_arc(), move |builder| {
        builder.on_serve(move |event| {
            events.push("on_serve");
            // `auto, err := seal(); if auto { mountUIs(app, se) }`
            let auto = *mount_flag.lock().expect("seal flag");
            assert!(auto, "the serve hook observes the sealed contracts");
            if auto {
                event.add_ui_extension("contracts-ui");
            }
            *captured.lock().expect("ui extensions") = event.ui_extensions().to_vec();
            Ok(())
        });
    })
    .await;

    assert_eq!(
        *extensions.lock().expect("ui extensions"),
        vec!["contracts-ui".to_owned()]
    );
    // Bootstrap ran before serve, in that order.
    app.events().assert_order(&["on_bootstrap", "on_serve"]);

    let reply = server.get("/api/health").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());

    server.shutdown().await;
    app.events().assert_contains("on_terminate");
}
