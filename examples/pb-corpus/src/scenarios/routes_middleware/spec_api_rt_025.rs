// id: rt-025
// source: magooney-loon/pb-ext
//         https://github.com/magooney-loon/pb-ext/blob/a70d3f1d0bf95f6a35934f228cfc092e51835b83/core/audit/collector.go#L53-L63
//         (MIT, a70d3f1d0bf95f6a35934f228cfc092e51835b83)
// license: MIT, commit a70d3f1d0bf95f6a35934f228cfc092e51835b83
// pb_ref: core/audit/collector.go:53-63 (`err := re.Next(); if ev, ok :=
//         a.classify(re, start, err); ok { a.Track(ev) }; return err`).
//
// design intent (from the PocketBase source): the audit collector classifies a
// request **after** the rest of the chain ran, including the error return, so a
// failed request is still recorded. The middleware never swallows the error —
// `return err` hands the response/error back unchanged.
//
// Ferrobase mapping: a global `RouteTable::bind_func` middleware obtains the
// response from `event.next()` and records the status even when the handler
// mapped an `ApiError` (the route dispatcher renders the envelope, then the
// middleware observes the 4xx/5xx response). The assertion pins both halves:
// every request is recorded, and the response is the handler's own.
//
// deferred: none — error responses travel through the global middleware.

use std::sync::{Arc, Mutex};

use super::*;

/// One audited request: `(method, path, status)`.
type Audit = Arc<Mutex<Vec<(String, String, u16)>>>;

async fn ok() -> &'static str {
    "ok"
}

async fn fail() -> Result<Response, ApiError> {
    Err(ApiError::internal("audited failure"))
}

#[tokio::test]
async fn rt_025_audit_middleware_records_successful_and_failed_requests() {
    let mut test = RouteTest::boot().await;
    let audit: Audit = Arc::default();
    let sink = Arc::clone(&audit);

    test.start_with(move |builder| {
        builder.route_table().bind_func(move |event| {
            let sink = Arc::clone(&sink);
            let method = event.method().to_string();
            let path = event.path().to_owned();
            async move {
                // `err := re.Next()` — the response (success or error rendered
                // by the dispatcher) is what the audit entry sees.
                let response = event.next().await;
                sink.lock()
                    .expect("audit log")
                    .push((method, path, response.status().as_u16()));
                response
            }
        });
        builder.route_table().get("/custom/audit-ok", ok);
        builder.route_table().get("/custom/audit-fail", fail);
    })
    .await;

    let reply = test.get("/custom/audit-ok").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());

    let reply = test.get("/custom/audit-fail").await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.json(),
        json!({"status": 500, "message": "Audited failure.", "data": {}})
    );

    let reply = test.get("/custom/audit-missing").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);

    let entries = audit.lock().expect("audit log").clone();
    assert_eq!(entries.len(), 3, "every request is audited: {entries:?}");
    assert_eq!(
        entries[0],
        ("GET".to_owned(), "/custom/audit-ok".to_owned(), 200)
    );
    assert_eq!(
        entries[1],
        ("GET".to_owned(), "/custom/audit-fail".to_owned(), 500),
        "a failed request must still be recorded"
    );
    assert_eq!(
        entries[2],
        ("GET".to_owned(), "/custom/audit-missing".to_owned(), 404)
    );

    test.shutdown().await;
}
