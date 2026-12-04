//! rt-002 — validate a cron expression inside a custom route.
//!
//! source: seriousm4x/UpSnap
//!         https://github.com/seriousm4x/UpSnap/blob/14b9e031d5a97728820fd978dac2fd78fc457005/backend/pb/handlers.go#L293-L307
//!         (MIT, 14b9e031d5a97728820fd978dac2fd78fc457005)
//! go: the handler binds `{cron}` from the body; an unparsable expression is
//!     `e.BadRequestError("failed to parse cron expression", err)`; a valid one
//!     answers `e.JSON(200, "valid")`.
//!
//! Mapping: `e.BindBody` → `RouteContext::json`; the Go `cron.Parser`
//! (`SecondOptional | Minute | Hour | Dom | Month | Dow`) is the schedule parser
//! behind Ferrobase's scheduler, so validation is `app.cron().add(...)` followed
//! by a rollback of the probe job.

use super::*;

async fn validate_cron(mut context: RouteContext) -> Result<Response, ApiError> {
    let body: Value = context.json().await?;
    let expression = body.get("cron").and_then(Value::as_str).unwrap_or_default();

    let scheduler = context.app().cron();
    match scheduler.add("__corpus_validate_cron__", expression, || async {}) {
        Ok(()) => {
            scheduler.remove("__corpus_validate_cron__");
            Ok(Response::json("valid"))
        }
        Err(_) => Err(ApiError::bad_request("failed to parse cron expression")),
    }
}

// id: rt-002
#[tokio::test]
async fn rt_002_validate_cron_expression_route() {
    let mut test = RouteTest::boot().await;
    test.start(|table| {
        table.post("/api/validate-cron", validate_cron);
    })
    .await;

    let reply = test
        .post_json("/api/validate-cron", json!({ "cron": "*/5 * * * *" }))
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json(), json!("valid"));
    assert!(
        test.app().cron().get("__corpus_validate_cron__").is_none(),
        "the validation probe job must not stay registered"
    );

    let reply = test
        .post_json("/api/validate-cron", json!({ "cron": "not a cron" }))
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.json(),
        json!({
            "status": 400,
            "message": "Failed to parse cron expression.",
            "data": {},
        })
    );

    test.shutdown().await;
}
