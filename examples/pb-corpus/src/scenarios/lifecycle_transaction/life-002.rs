// id: life-002
// source: seriousm4x/UpSnap https://github.com/seriousm4x/UpSnap/blob/14b9e031d5a97728820fd978dac2fd78fc457005/backend/pb/pb.go#L278-L294 (MIT, 14b9e031d5a97728820fd978dac2fd78fc457005)
// go:
//   httpListen := os.Getenv("UPSNAP_HTTP_LISTEN")
//   if httpListen != "" {
//       if err := app.Bootstrap(); err != nil {
//           return err
//       }
//       if err := apis.Serve(app, apis.ServeConfig{
//           HttpAddr:        httpListen,
//           ShowStartBanner: true,
//       }); err != nil {
//           return err
//       }
//   } else {
//       if err := app.Start(); err != nil {
//           return err
//       }
//   }
//
// Mapping: `app.Bootstrap()` → `TestApp::builder().build()` (the app is
// bootstrapped before serving); `apis.Serve(app, ServeConfig{HttpAddr})` →
// `ServerBuilder::bind_addr` + `serve_with_shutdown`. Ferrobase binds before
// `OnServe` (PocketBase runs `OnServe` before `net.Listen`), so the hook sees
// the actual address the custom `HttpAddr` resolved to.

use std::net::SocketAddr;

use ferrobase_testkit::free_port;
use http::StatusCode;

use super::start_server;
use crate::boot;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn life_002() {
    let app = boot().await;
    let addr = SocketAddr::from(([127, 0, 0, 1], free_port()));
    let log = app.events().clone();
    let expected = addr;
    let server = start_server(app.app_arc(), move |builder| {
        builder.bind_addr(expected);
        builder.on_serve(move |event| {
            assert_eq!(
                event.local_addr(),
                Some(expected),
                "ServeConfig.HttpAddr must be the bound address"
            );
            log.push("on_serve");
            Ok(())
        });
    })
    .await;

    assert_eq!(
        server.addr(),
        addr,
        "the server must listen on the configured custom address"
    );
    let reply = server.get("/api/health").await;
    assert_eq!(reply.status, StatusCode::OK, "health: {}", reply.text());
    app.events().assert_order(&["on_bootstrap", "on_serve"]);

    server.shutdown().await;
    app.events().assert_contains("on_terminate");
}
