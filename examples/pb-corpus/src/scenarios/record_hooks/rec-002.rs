// id: rec-002
// source: seriousm4x/UpSnap
//   https://github.com/seriousm4x/UpSnap/blob/14b9e031d5a97728820fd978dac2fd78fc457005/backend/pb/handlers.go#L20-L52
//   (MIT, 14b9e031d5a97728820fd978dac2fd78fc457005)
// go:
//     func HandlerWake(e *core.RequestEvent) error {
//         record, err := e.App.FindFirstRecordByData("devices", "id", e.Request.PathValue("id"))
//         if err != nil {
//             return apis.NewNotFoundError("The device does not exist.", err)
//         }
//
//         record.Set("status", "pending")
//         if err := e.App.Save(record); err != nil {
//             logging.Logger(e.App).Error("Failed to save pending device status", "device", record.GetString("name"), "error", err)
//         }
//
//         if err := asyncCall(e, func() *router.ApiError {
//             // … (the wake itself)
//             record.Set("status", "online")
//             if err := e.App.Save(record); err != nil {
//                 logging.Logger(e.App).Error("Failed to save device status", "device", record.GetString("name"), "error", err)
//             }
//             return nil
//         }); err != nil {
//             return err
//         }
//
//         return e.JSON(http.StatusOK, record)
//     }
//
// rust: the route is mounted on the real `ServerBuilder` router
// (`RouteTable::get("/api/devices/{id}/wake", ..)`), `e.Request.PathValue("id")`
// → `RouteContext::param("id")`, `FindFirstRecordByData`/`App.Save` →
// `RecordService::find_by_id`/`save`, and `e.JSON(http.StatusOK, record)` →
// `Response::json(record.to_api_map())`. `apis.NewNotFoundError(message)` keeps
// its own `404` message. The scenario serves the real router over a loopback
// socket, so the production middleware chain runs, and asserts the final
// "online" status both in the response and in SQLite.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use ferrobase_api::ApiError;
use ferrobase_api::record_service::RecordAppExt;
use ferrobase_api::server::{Response, RouteContext, RouteTable, ServerBuilder};
use ferrobase_testkit::{TestApp, request};
use http::{HeaderMap, Method};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::*;

/// `HandlerWake`: mark the device pending, run the wake, mark it online.
async fn wake_device(context: RouteContext) -> Result<Response, ApiError> {
    let id = context.param("id")?.to_owned();
    let Some(devices) = context.app().collection("devices") else {
        return Err(ApiError::not_found_with("The device does not exist."));
    };
    let Some(mut record) = context
        .app()
        .record_service()
        .find_by_id(&devices, &id)
        .await?
    else {
        return Err(ApiError::not_found_with("The device does not exist."));
    };

    record.set("status", "pending");
    context
        .app()
        .record_service()
        .save(&mut record, None)
        .await?;

    // The asynchronous wake call completing in-process.
    record.set("status", "online");
    context
        .app()
        .record_service()
        .save(&mut record, None)
        .await?;

    Ok(Response::json(record.to_api_map()))
}

/// A booted app plus the composed router served on a loopback port.
///
/// The custom route only exists on `ServerBuilder`'s router, so the scenario
/// serves it over a real socket (same shape as the routes-middleware group).
struct ScenarioServer {
    app: TestApp,
    base_url: String,
    shutdown_tx: Option<oneshot::Sender<()>>,
    server: Option<JoinHandle<Result<(), ferrobase_api::server::ServeError>>>,
}

impl ScenarioServer {
    fn new(app: TestApp) -> Self {
        Self {
            app,
            base_url: String::new(),
            shutdown_tx: None,
            server: None,
        }
    }

    async fn start(&mut self, configure: impl FnOnce(&mut RouteTable)) {
        let mut builder = ServerBuilder::new(self.app.app_arc());
        configure(builder.route_table());
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
        let addr = listener.local_addr().expect("ephemeral listener address");
        builder.listener(move || Ok(listener));
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            builder
                .serve_with_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await
        });
        self.base_url = format!("http://{addr}");
        self.shutdown_tx = Some(shutdown_tx);
        self.server = Some(server);
        self.wait_until_accepting(addr).await;
    }

    async fn wait_until_accepting(&mut self, addr: SocketAddr) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if self.server.as_ref().is_some_and(JoinHandle::is_finished) {
                let handle = self.server.take().expect("finished server task");
                panic!(
                    "scenario server failed before accepting: {:?}",
                    handle.await
                );
            }
            match tokio::net::TcpStream::connect(addr).await {
                Ok(_) => return,
                Err(_) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) => panic!("scenario server never accepted on {addr}: {error}"),
            }
        }
    }

    async fn get(&self, path: &str) -> ferrobase_testkit::Reply {
        request(&self.base_url, Method::GET, path, None, HeaderMap::new()).await
    }

    async fn shutdown(mut self) {
        if let Some(sender) = self.shutdown_tx.take() {
            let _ = sender.send(());
        }
        if let Some(handle) = self.server.take() {
            match tokio::time::timeout(Duration::from_secs(10), handle).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(error))) => panic!("scenario server exited with {error}"),
                Ok(Err(join)) => panic!("scenario server task failed: {join}"),
                Err(_) => panic!("scenario server did not shut down within 10s"),
            }
        }
    }
}

#[tokio::test]
async fn rec_002_wake_a_device_through_a_custom_route() {
    let app = boot().await;
    create_base(
        &app,
        "devices",
        vec![Field::text("name"), Field::text("status")],
    )
    .await;

    let reply = post_json(
        &app,
        "/api/collections/devices/records",
        json!({"name": "printer", "status": "offline"}),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let id = reply.json()["id"].as_str().expect("created id").to_owned();

    let mut server = ScenarioServer::new(app);
    server
        .start(|table| {
            table.get("/api/devices/{id}/wake", wake_device);
        })
        .await;

    let reply = server.get(&format!("/api/devices/{id}/wake")).await;
    assert_eq!(reply.status, 200, "wake response: {}", reply.text());
    assert_eq!(
        reply.json()["status"],
        json!("online"),
        "the handler answers the final record state"
    );
    assert_eq!(
        app_db_string(
            server.app.app(),
            "SELECT status FROM devices WHERE id = ?1",
            &id
        )
        .await
        .as_deref(),
        Some("online"),
        "both saves must reach the stored row"
    );

    // `apis.NewNotFoundError("The device does not exist.")` keeps its message.
    let reply = server.get("/api/devices/missing_device/wake").await;
    assert_eq!(reply.status, 404, "missing device: {}", reply.text());
    assert_eq!(reply.json()["message"], json!("The device does not exist."));

    // The plain record endpoint still sees the stored state.
    let reply = get(
        &server.app,
        &format!("/api/collections/devices/records/{id}"),
    )
    .await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.json()["status"], json!("online"));

    server.shutdown().await;
}
