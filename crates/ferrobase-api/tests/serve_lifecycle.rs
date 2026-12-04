//! End-to-end coverage for the host serve lifecycle
//! (bind -> OnServe -> freeze -> serve -> terminate).
//!
//! Every test uses an ephemeral port and a real socket, so the assertions are
//! about observable behavior (reachability, headers, released ports, drained
//! requests) rather than internal bookkeeping.

mod common;

use common::boot_app;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::{StatusCode, header};
use ferrobase_api::server::{RouteAuth, ServeError, ServeEvent, ServeTls, ServerBuilder};
use ferrobase_core::App;
use tokio::sync::{Notify, oneshot};

async fn test_app(label: &str) -> Arc<App> {
    Arc::new(boot_app(label).await)
}

async fn app_with_terminate_counter(label: &str) -> (Arc<App>, Arc<AtomicUsize>) {
    let mut app = boot_app(label).await;
    let terminated = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&terminated);
    app.hooks_mut().on_terminate.bind(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    (Arc::new(app), terminated)
}

/// Reads the HTTP status line from a raw request without any client body
/// length rewriting, which lets a test declare an oversized `Content-Length`.
async fn raw_status_line(addr: SocketAddr, request: String) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("connect to test server");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write request");

    let mut buffer = [0u8; 4096];
    let mut collected = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let count = stream.read(&mut buffer).await?;
            if count == 0 {
                break;
            }
            collected.extend_from_slice(&buffer[..count]);
            if collected.windows(4).any(|window| window == b"\r\n\r\n") || collected.len() > 2048 {
                break;
            }
        }
        Ok::<(), std::io::Error>(())
    })
    .await
    .expect("status response timed out")
    .expect("read response");

    String::from_utf8_lossy(&collected)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_serve_runs_after_bind_and_before_accept() {
    let app = test_app("bind-order").await;
    let (addr_tx, addr_rx) = oneshot::channel::<SocketAddr>();
    let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    let mut builder = ServerBuilder::new(app);
    builder.bind_addr("127.0.0.1:0".parse::<SocketAddr>().unwrap());
    builder.on_serve(move |event: &mut ServeEvent<'_>| {
        let addr = event
            .local_addr()
            .expect("listener must be bound before OnServe runs");
        addr_tx.send(addr).ok();
        // Hold the hook open: the accept loop cannot start until it returns.
        gate_rx.recv().expect("test gate");
        event
            .routes
            .get("/custom/on-serve", || async { "from-on-serve" });
        Ok(())
    });

    let server = tokio::spawn(async move {
        builder
            .serve_with_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
    });

    let addr = addr_rx
        .await
        .expect("OnServe must observe the bound address");
    // The socket is already listening (connect succeeds from the backlog), but
    // the accept loop is still blocked inside the OnServe hook.
    std::net::TcpStream::connect(addr).expect("listener is bound before OnServe returns");
    gate_tx.send(()).expect("release OnServe");

    let response = reqwest::get(format!("http://{addr}/custom/on-serve"))
        .await
        .expect("request to OnServe route");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await.expect("body"), "from-on-serve");

    let _ = shutdown_tx.send(());
    server
        .await
        .expect("server task")
        .expect("graceful shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_serve_routes_inherit_global_layers() {
    let app = test_app("layers").await;
    let (addr_tx, addr_rx) = oneshot::channel::<SocketAddr>();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    let mut builder = ServerBuilder::new(app);
    builder.bind_addr("127.0.0.1:0".parse::<SocketAddr>().unwrap());
    builder.on_serve(move |event: &mut ServeEvent<'_>| {
        addr_tx.send(event.local_addr().expect("bound")).ok();
        // Route-level auth registered after bind.
        event
            .routes
            .get("/custom/secure", || async { "secure" })
            .with_auth(RouteAuth::Superuser);
        // Public POST used to observe the global body limit.
        event.routes.post("/custom/upload", || async { "uploaded" });
        Ok(())
    });

    let server = tokio::spawn(async move {
        builder
            .serve_with_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
    });

    let addr = addr_rx.await.expect("OnServe ran");
    let client = reqwest::Client::new();

    // Auth guard from the route table plus the global security headers.
    let response = client
        .get(format!("http://{addr}/custom/secure"))
        .send()
        .await
        .expect("secure request");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response
            .headers()
            .get("x-content-type-options")
            .expect("security header"),
        "nosniff"
    );
    assert_eq!(
        response
            .headers()
            .get("x-frame-options")
            .expect("frame header"),
        "SAMEORIGIN"
    );

    // CORS runs before the route and echoes the wildcard policy.
    let response = client
        .get(format!("http://{addr}/custom/secure"))
        .header(header::ORIGIN, "http://example.com")
        .send()
        .await
        .expect("CORS request");
    assert_eq!(
        response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .expect("CORS header"),
        "*"
    );

    // The 32 MiB global body limit is installed after the OnServe additions.
    let oversized = 32 * 1024 * 1024 + 1;
    let request = format!(
        "POST /custom/upload HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {oversized}\r\n\
         Connection: close\r\n\r\n"
    );
    let status_line = raw_status_line(addr, request).await;
    assert!(
        status_line.contains("413"),
        "expected 413 Payload Too Large, got {status_line:?}"
    );

    let _ = shutdown_tx.send(());
    server
        .await
        .expect("server task")
        .expect("graceful shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_serve_error_prevents_accept_releases_port_and_terminates() {
    let (app, terminated) = app_with_terminate_counter("on-serve-error").await;
    let (addr_tx, addr_rx) = oneshot::channel::<SocketAddr>();

    let mut builder = ServerBuilder::new(app);
    builder.bind_addr("127.0.0.1:0".parse::<SocketAddr>().unwrap());
    builder.on_serve(move |event: &mut ServeEvent<'_>| {
        addr_tx.send(event.local_addr().expect("bound")).ok();
        Err(ferrobase_api::ApiError::forbidden("no serve for you"))
    });

    let result = builder
        .serve_with_shutdown(std::future::pending::<()>())
        .await;

    let error = result.expect_err("OnServe error must abort startup");
    assert!(matches!(error, ServeError::OnServe(_)), "got {error:?}");
    assert_eq!(terminated.load(Ordering::SeqCst), 1);

    // The listener was dropped before the error was returned: the port can be
    // bound again immediately instead of leaking until process exit.
    let addr = addr_rx.await.expect("OnServe observed the address");
    std::net::TcpListener::bind(addr).expect("port must be released after an OnServe error");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn graceful_shutdown_drains_in_flight_and_terminates_once() {
    let (app, terminated) = app_with_terminate_counter("drain").await;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (addr_tx, addr_rx) = oneshot::channel::<SocketAddr>();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    let mut builder = ServerBuilder::new(app);
    builder.bind_addr("127.0.0.1:0".parse::<SocketAddr>().unwrap());
    {
        let started = Arc::clone(&started);
        let release = Arc::clone(&release);
        builder.route_table().get("/custom/slow", move || {
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            async move {
                started.notify_one();
                release.notified().await;
                "drained"
            }
        });
    }
    builder.on_serve(move |event: &mut ServeEvent<'_>| {
        addr_tx.send(event.local_addr().expect("bound")).ok();
        Ok(())
    });

    let server = tokio::spawn(async move {
        builder
            .serve_with_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
    });

    let addr = addr_rx.await.expect("OnServe ran");
    let request = tokio::spawn(async move {
        reqwest::get(format!("http://{addr}/custom/slow"))
            .await
            .expect("slow request")
            .text()
            .await
            .expect("slow body")
    });

    started.notified().await;
    let _ = shutdown_tx.send(());
    // Give the graceful shutdown a chance to start; it must wait for the
    // in-flight handler instead of terminating the app immediately.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !server.is_finished(),
        "serve must not finish while a request is in flight"
    );
    assert_eq!(
        terminated.load(Ordering::SeqCst),
        0,
        "terminate must run after in-flight requests drain"
    );

    release.notify_one();
    assert_eq!(request.await.expect("request task"), "drained");
    server
        .await
        .expect("server task")
        .expect("graceful shutdown");
    assert_eq!(terminated.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bind_failure_returns_typed_error_and_does_not_leak_port() {
    let (app, terminated) = app_with_terminate_counter("bind-failure").await;
    // Hold a port so the builder's bind is guaranteed to fail with EADDRINUSE.
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").expect("occupy a port");
    let addr = occupied.local_addr().expect("occupied address");

    let mut builder = ServerBuilder::new(app);
    builder.bind_addr(addr);
    let result = builder
        .serve_with_shutdown(std::future::pending::<()>())
        .await;

    let error = result.expect_err("bind failure must be returned");
    match error {
        ServeError::Bind {
            addr: bound_addr, ..
        } => assert_eq!(bound_addr, addr),
        other => panic!("expected ServeError::Bind, got {other:?}"),
    }
    assert_eq!(terminated.load(Ordering::SeqCst), 1);

    // The failed bind did not create a second listener: once the test releases
    // its own handle the address is immediately reusable.
    drop(occupied);
    std::net::TcpListener::bind(addr).expect("bind failure must not leak the port");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listener_factory_error_is_typed_and_terminates() {
    let (app, terminated) = app_with_terminate_counter("listener-factory").await;

    let mut builder = ServerBuilder::new(app);
    builder.listener(|| {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied by test",
        ))
    });

    let result = builder
        .serve_with_shutdown(std::future::pending::<()>())
        .await;

    assert!(matches!(result, Err(ServeError::ListenerFactory(_))));
    assert_eq!(terminated.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prepare_with_listener_runs_tls_on_serve_and_returns_router() {
    let app = test_app("prepare-tls").await;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind listener");
    let addr = listener.local_addr().expect("listener addr");

    let mut builder = ServerBuilder::new(Arc::clone(&app));
    builder.tls(ServeTls::Acme {
        domains: vec!["example.test".to_owned()],
    });
    builder.on_serve(move |event: &mut ServeEvent<'_>| {
        assert_eq!(event.local_addr(), Some(addr));
        assert!(matches!(
            event.tls,
            Some(ServeTls::Acme { domains }) if domains == &["example.test".to_owned()]
        ));
        event
            .routes
            .get("/custom/prepared-tls", || async { "prepared" });
        Ok(())
    });

    let (router, request_log, listener) = builder
        .prepare_with_listener(listener)
        .await
        .expect("prepare listener");
    let listener = tokio::net::TcpListener::from_std(listener).expect("tokio listener");
    let server = tokio::spawn(async move { axum::serve(listener, router).await });

    let response = reqwest::get(format!("http://{addr}/custom/prepared-tls"))
        .await
        .expect("request prepared router");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await.expect("body"), "prepared");

    server.abort();
    request_log.shutdown().await;
    app.terminate().await;
}

#[tokio::test]
async fn on_serve_hooks_run_by_priority_then_registration_order() {
    let app = test_app("on-serve-priority").await;
    let order = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
    let mut builder = ServerBuilder::new(app);

    let high = Arc::clone(&order);
    builder.on_serve_with_priority(999, move |_event: &mut ServeEvent<'_>| {
        high.lock().unwrap().push("high");
        Ok(())
    });
    let zero_a = Arc::clone(&order);
    builder.on_serve(move |_event: &mut ServeEvent<'_>| {
        zero_a.lock().unwrap().push("zero-a");
        Ok(())
    });
    let low = Arc::clone(&order);
    builder.on_serve_with_priority(-99, move |_event: &mut ServeEvent<'_>| {
        low.lock().unwrap().push("low");
        Ok(())
    });
    let zero_b = Arc::clone(&order);
    builder.on_serve(move |_event: &mut ServeEvent<'_>| {
        zero_b.lock().unwrap().push("zero-b");
        Ok(())
    });

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let _ = builder
        .prepare_with_listener(listener)
        .await
        .expect("prepare router");
    assert_eq!(
        *order.lock().unwrap(),
        vec!["low", "zero-a", "zero-b", "high"]
    );
}

#[tokio::test]
async fn on_serve_reads_and_writes_ui_extensions() {
    let app = test_app("ui-extensions").await;
    let first_seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let second_seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

    let mut builder = ServerBuilder::new(app);
    builder.add_ui_extension("first");
    let seen = Arc::clone(&first_seen);
    builder.on_serve(move |event: &mut ServeEvent<'_>| {
        seen.lock()
            .unwrap()
            .extend(event.ui_extensions().iter().cloned());
        assert_eq!(event.ui_extensions(), ["first"]);
        event.add_ui_extension("second");
        Ok(())
    });
    let seen = Arc::clone(&second_seen);
    builder.on_serve_with_priority(1, move |event: &mut ServeEvent<'_>| {
        seen.lock()
            .unwrap()
            .extend(event.ui_extensions().iter().cloned());
        Ok(())
    });

    // `prepare_with_listener` runs the OnServe hooks without accepting.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind listener");
    let (_router, request_log, _listener) = builder
        .prepare_with_listener(listener)
        .await
        .expect("prepare router");
    request_log.shutdown().await;

    assert_eq!(*first_seen.lock().unwrap(), vec!["first".to_owned()]);
    assert_eq!(
        *second_seen.lock().unwrap(),
        vec!["first".to_owned(), "second".to_owned()],
        "hooks observe earlier writes in priority order"
    );
}
