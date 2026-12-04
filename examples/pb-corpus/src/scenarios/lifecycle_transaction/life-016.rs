// id: life-016
// source: iamelevich/pocketbase-plugin-ngrok https://github.com/iamelevich/pocketbase-plugin-ngrok (MIT, 5cc583f9b6d29ab6988ef84ab8c940dbd3878a16)
// go:
//   app.OnServe().BindFunc(func(se *core.ServeEvent) error {
//       if err := p.exposeNgrok(se); err != nil {
//           return err
//       }
//       return se.Next()
//   })
//
// Mapping: `OnServe` → `ServerBuilder::on_serve`. The hook runs after the
// listener is bound and before the router is frozen, so a route (or tunnel
// wiring) mounted there is part of the accepted server. Ferrobase's `OnServe`
// hooks are synchronous, which is what `exposeNgrok(se)` needs.

use http::StatusCode;

use super::start_server;
use crate::boot;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn life_016() {
    let app = boot().await;
    let log = app.events().clone();
    let server = start_server(app.app_arc(), move |builder| {
        builder.on_serve(move |event| {
            // The plugin mount point: routes added here join the same freeze.
            event
                .routes
                .get("/plugin/ngrok", || async { "ngrok tunnel" });
            log.push("on_serve:ngrok");
            Ok(())
        });
    })
    .await;

    let reply = server.get("/plugin/ngrok").await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "the OnServe-mounted route must be served: {}",
        reply.text()
    );
    assert_eq!(reply.text(), "ngrok tunnel");
    app.events()
        .assert_order(&["on_bootstrap", "on_serve:ngrok"]);

    server.shutdown().await;
    app.events().assert_contains("on_terminate");
}
