//! dx-service-001 — the `RecordService` facade is enough for a Rust-native
//! extension.
//!
//! A PocketBase Go extension calls the app directly
//! (`app.FindFirstRecordByFilter`, `app.FindRecordsByFilter`, `app.CountRecords`,
//! `app.Save`, `app.Delete`) and only goes through HTTP when it needs a request
//! context. The Ferrobase equivalent is `App::record_service()`
//! (`ferrobase-api`'s `RecordAppExt`); this scenario is the corpus evidence for
//! that facade.
//!
//! What it pins, in the same order a plugin would use it:
//!
//! * the schema and both rows are created through the **real HTTP router**
//!   (superuser login → `POST /api/collections` → two
//!   `POST /api/collections/{name}/records`), so the facade reads rows the HTTP
//!   path wrote, not rows a fixture injected;
//! * `find_first_by_filter` — Go `FindFirstRecordByFilter`: a hit, a
//!   `{:param}` placeholder whose value would break a text-interpolated SQL
//!   string (`it's alpha`), and a miss as `Ok(None)` (Go's `sql.ErrNoRows`);
//! * `find_many` — Go `FindRecordsByFilter`: filter + descending sort +
//!   `limit`/`offset` window (`limit == 0` is "no limit");
//! * `count` — Go `CountRecords`, with and without a filter;
//! * `trusted_save`/`trusted_delete` — Go's context-free `app.Save`/`app.Delete`:
//!   they write a `nil`-rule collection with no actor, while the rule path
//!   (`save(..., None)`) answers `403` on that same collection.
//!
//! The rule split is the observable difference the two API shapes exist for:
//! `trusted_save` is server code (migrations, seeds, jobs), `save(actor)` is a
//! request. Getting it wrong is a security bug, so the contrast is asserted
//! instead of assumed.

use ferrobase_api::plugin_api::{Record, RecordAppExt};
use http::Method;
use serde_json::json;

use super::{post_json, send, superuser_token};

// id: dx-service-001
#[tokio::test]
async fn dx_service_001_record_service_reads_and_writes_round_trip() {
    let app = crate::boot().await;
    // Collection CRUD is superuser-only; log in through the real route the
    // admin UI uses instead of fabricating a token.
    let token = superuser_token(&app).await;

    // --- schema through the real collection endpoint -----------------------
    let reply = send(
        &app,
        Method::POST,
        "/api/collections",
        Some(json!({
            "name": "dx_service_posts",
            "type": "base",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "rank", "type": "number" },
                { "name": "published", "type": "bool" },
            ],
            "createRule": "",
            "listRule": "",
            "viewRule": "",
            "updateRule": "",
            "deleteRule": "",
        })),
        Some(&token),
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "create the public collection: {}",
        reply.text()
    );
    let posts = app
        .app()
        .collection("dx_service_posts")
        .expect("the HTTP-created collection is cached");

    // --- two rows through the real record endpoint ------------------------
    // The apostrophe is deliberate: a `{:title}` placeholder must be rendered
    // as a quoted literal, so a value that would produce invalid SQL under
    // text interpolation still matches.
    let reply = post_json(
        &app,
        "/api/collections/dx_service_posts/records",
        json!({ "title": "it's alpha", "rank": 1, "published": true }),
    )
    .await;
    assert_eq!(reply.status, 200, "create alpha: {}", reply.text());
    let alpha_id = reply.json()["id"]
        .as_str()
        .expect("the create response carries the id")
        .to_owned();

    let reply = post_json(
        &app,
        "/api/collections/dx_service_posts/records",
        json!({ "title": "beta", "rank": 2, "published": false }),
    )
    .await;
    assert_eq!(reply.status, 200, "create beta: {}", reply.text());

    let service = app.app().record_service();

    // --- FindFirstRecordByFilter: hit, `{:param}`, miss -------------------
    let found = service
        .find_first_by_filter(&posts, "title = {:title}", [("title", "it's alpha")])
        .await
        .expect("a compilable filter is not an error")
        .expect("the placeholder matches the seeded row");
    assert_eq!(found.id(), alpha_id);
    assert_eq!(found.get_str("title"), "it's alpha");

    // Go: `FindFirstRecordByFilter` returns `sql.ErrNoRows`; the Rust facade
    // maps that to `Ok(None)`, which is what a caller's `if let Some(..)` wants.
    let missing = service
        .find_first_by_filter(&posts, "title = {:title}", [("title", "gamma")])
        .await
        .expect("a miss is not an error");
    assert!(missing.is_none(), "a filter miss must be Ok(None)");

    // --- FindRecordsByFilter: filter + sort + limit/offset ----------------
    let titles = |records: Vec<Record>| -> Vec<String> {
        records
            .iter()
            .map(|record| record.get_str("title"))
            .collect()
    };
    let all = service
        .find_many(&posts, "", "-rank", 0, 0)
        .await
        .expect("list every row");
    assert_eq!(
        titles(all),
        ["beta", "it's alpha"],
        "`-rank` is DESC (2 before 1) and limit 0 means no limit"
    );

    let page = service
        .find_many(&posts, "", "-rank", 1, 1)
        .await
        .expect("one-row page");
    assert_eq!(
        titles(page),
        ["it's alpha"],
        "limit/offset is the SQL window, not a filter"
    );

    let published = service
        .find_many(&posts, "published = true", "", 0, 0)
        .await
        .expect("filtered list");
    assert_eq!(
        titles(published),
        ["it's alpha"],
        "the filter DSL applies to find_many too"
    );

    // --- CountRecords -----------------------------------------------------
    assert_eq!(
        service.count(&posts, "").await.expect("unfiltered count"),
        2,
        "an empty filter counts every row"
    );
    assert_eq!(
        service
            .count(&posts, "published = true")
            .await
            .expect("filtered count"),
        1,
        "a filter counts only its matches"
    );

    // --- trusted writes vs. the rule path, on a `nil`-rule collection -----
    // Omitted rules mean `nil` ("superusers only"), exactly like a collection
    // created from a migration with no rules.
    let reply = send(
        &app,
        Method::POST,
        "/api/collections",
        Some(json!({
            "name": "dx_service_locked",
            "type": "base",
            "fields": [{ "name": "title", "type": "text" }],
        })),
        Some(&token),
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "create the nil-rule collection: {}",
        reply.text()
    );
    let locked = app
        .app()
        .collection("dx_service_locked")
        .expect("the nil-rule collection is cached");

    // Go: `app.Save(record)` — no request, no rule evaluation.
    let mut trusted = Record::new(std::sync::Arc::clone(&locked));
    trusted.set("title", "seeded by trusted_save");
    service
        .trusted_save(&mut trusted)
        .await
        .expect("a trusted write bypasses the nil create rule");
    assert!(
        !trusted.id().is_empty(),
        "trusted_save hydrates the generated id"
    );
    let stored = service
        .find_by_id(&locked, trusted.id())
        .await
        .expect("find the trusted row")
        .expect("trusted_save really inserted the row");
    assert_eq!(stored.get_str("title"), "seeded by trusted_save");

    // Go: `forms.RecordUpsert` + rule check — an anonymous actor on a `nil`
    // rule is the HTTP endpoint's `403`, so the same record through `save`
    // must be rejected. This is the contrast that keeps the trusted path from
    // becoming a silent rule bypass.
    let mut by_rules = Record::new(std::sync::Arc::clone(&locked));
    by_rules.set("title", "denied");
    let denied = service
        .save(&mut by_rules, None)
        .await
        .expect_err("a nil create rule must reject an anonymous save");
    assert_eq!(denied.status, http::StatusCode::FORBIDDEN);
    assert_eq!(
        service.count(&locked, "").await.expect("locked count"),
        1,
        "the rejected rule-path write must not insert a row"
    );

    // Go: `app.Delete(record)` — the same trusted path for deletes.
    service
        .trusted_delete(&trusted)
        .await
        .expect("a trusted delete bypasses the nil delete rule");
    assert!(
        service
            .find_by_id(&locked, trusted.id())
            .await
            .expect("find after delete")
            .is_none(),
        "trusted_delete removes the row"
    );
    assert_eq!(
        service
            .count(&locked, "")
            .await
            .expect("count after delete"),
        0
    );
}
