// id: rt-006
// source: magooney-loon/pb-ext
//         https://github.com/magooney-loon/pb-ext/blob/a70d3f1d0bf95f6a35934f228cfc092e51835b83/core/logging/logging.go#L217-L230
//         (MIT, a70d3f1d0bf95f6a35934f228cfc092e51835b83)
// license: MIT, commit a70d3f1d0bf95f6a35934f228cfc092e51835b83
// pb_ref: core/logging/logging.go:217-230 (`SetupRecovery`: `e.Router.BindFunc(
//         func(c) { defer func() { RecoverFromPanic(app, c) }(); return c.Next() })`).
//
// design intent (from the PocketBase source): a root middleware installed first
// wraps the whole chain in panic recovery. A handler panic is caught, logged and
// answered with PocketBase's generic 500 envelope; the request still completes
// and the listener keeps serving.
//
// Ferrobase mapping: `RouteTable::bind_func` is the global middleware slot. A
// Rust middleware catches an unwinding panic by polling the rest of the chain
// inside `std::panic::catch_unwind` (the `defer/recover` equivalent); on a panic
// it answers the same `500 Something went wrong while processing your request.`
// envelope. The scenario proves both directions: a panicking handler is
// converted to a 500, and a sibling handler still answers 200 afterwards.
//
// deferred: none — the recovery contract (500 envelope + the process keeps
// serving) is observable.

use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::task::{Context, Poll};

use super::*;

/// A future adapter that turns a panic into `Err(())` (`defer recover`).
struct CatchPanic<F>(F);

impl<F: Future + Unpin> Future for CatchPanic<F> {
    type Output = Result<F::Output, ()>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match catch_unwind(AssertUnwindSafe(|| Pin::new(&mut this.0).poll(context))) {
            Ok(Poll::Ready(value)) => Poll::Ready(Ok(value)),
            Ok(Poll::Pending) => Poll::Pending,
            Err(_) => Poll::Ready(Err(())),
        }
    }
}

async fn boom() -> &'static str {
    panic!("handler panic must be recovered by the global middleware")
}

async fn ok() -> &'static str {
    "still-serving"
}

#[tokio::test]
async fn rt_006_global_middleware_recovers_from_handler_panics() {
    let mut test = RouteTest::boot().await;

    test.start(|table| {
        table.bind_func(|event| async move {
            // `defer RecoverFromPanic(app, c); return c.Next()`
            match CatchPanic(event.next()).await {
                Ok(response) => response,
                Err(()) => Response::error(ApiError::internal(
                    "something went wrong while processing your request",
                ))
                .into_axum(),
            }
        });
        table.get("/custom/panic", boom);
        table.get("/custom/ok", ok);
    })
    .await;

    let reply = test.get("/custom/panic").await;
    assert_eq!(
        reply.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "a panic must become PocketBase's 500 envelope"
    );
    assert_eq!(
        reply.json(),
        json!({
            "status": 500,
            "message": "Something went wrong while processing your request.",
            "data": {},
        })
    );

    // The server is still healthy after the recovered panic.
    let reply = test.get("/custom/ok").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.text(), "still-serving");

    let reply = test.get("/api/health").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());

    test.shutdown().await;
}
