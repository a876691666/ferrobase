// id: spec-platform-filter-002
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/tools/search/provider.go#L236
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: tools/search/provider.go:230-260 (`Provider.Parse` wraps the filter
//         and sort parsing errors), apis/record_crud.go:95
//         (`firstApiError(err, e.BadRequestError("", err))`).
//
// design intent (from the PocketBase source): a filter/sort that does not parse
// is a `400 Bad Request` with the generic message — never a `500`, never an
// empty page — and the parser's detail stays in the request log, not in the
// response body (Go's `safeErrorsData` serializes the wrapped error as `{}`).
//
// Ferrobase mapping: `client_filter_error` and `client_sort`'s error path map
// both to `ApiError::bad_request(GENERIC_BAD_REQUEST)` with the raw detail kept
// in `raw_data` (the log-only field), so the envelope is `{status, message,
// data}` with a generic message and no SQL text or field names.

use ferrobase_schema::Field;
use serde_json::json;

use crate::{create_base, get};

use super::{api_error, seed};

/// PocketBase's generic 400 text (Go's `BadRequestError("", err)` normalization).
const GENERIC_BAD_REQUEST: &str = "Something went wrong while processing your request.";

#[tokio::test]
async fn spec_query_017_invalid_filter_and_sort_are_generic_400s() {
    let app = crate::boot().await;
    create_base(
        &app,
        "things",
        vec![Field::text("title"), Field::number("n")],
    )
    .await;
    seed(&app, "things", json!({"title": "alpha", "n": 1})).await;
    seed(&app, "things", json!({"title": "beta", "n": 2})).await;

    // A malformed expression (dangling operator) is a 400 with the generic text.
    let reply = get(&app, "/api/collections/things/records?filter=title%20~~").await;
    let message = api_error(&reply, http::StatusCode::BAD_REQUEST);
    assert_eq!(message, GENERIC_BAD_REQUEST);

    // An unknown field is the same generic envelope.
    let reply = get(
        &app,
        "/api/collections/things/records?filter=unknownField=1",
    )
    .await;
    let message = api_error(&reply, http::StatusCode::BAD_REQUEST);
    assert_eq!(message, GENERIC_BAD_REQUEST);

    // An unknown sort field is the same envelope.
    let reply = get(&app, "/api/collections/things/records?sort=unknownField").await;
    let message = api_error(&reply, http::StatusCode::BAD_REQUEST);
    assert_eq!(message, GENERIC_BAD_REQUEST);

    // The envelope never leaks parser or SQL detail.
    for path in [
        "/api/collections/things/records?filter=title%20~~",
        "/api/collections/things/records?filter=unknownField=1",
        "/api/collections/things/records?sort=unknownField",
    ] {
        let reply = get(&app, path).await;
        assert_eq!(reply.status, http::StatusCode::BAD_REQUEST, "{path}");
        let body = reply.json();
        assert_eq!(body["status"], json!(400), "{path}: {body}");
        assert_eq!(body["data"], json!({}), "{path}: {body}");
        let text = body.to_string().to_lowercase();
        for leaked in ["select", "sqlite", "unknownfield", "from ", "where "] {
            assert!(
                !text.contains(leaked),
                "the 400 envelope for {path} must not leak {leaked:?}: {body}"
            );
        }
    }

    // An empty sort parameter is *not* an error (Go's `Provider.Parse` skips it).
    let reply = get(&app, "/api/collections/things/records?sort=").await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "an empty sort is accepted: {}",
        reply.text()
    );
    assert_eq!(reply.json()["totalItems"], json!(2));
}
