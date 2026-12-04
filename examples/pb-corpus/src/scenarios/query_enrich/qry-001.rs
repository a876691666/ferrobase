// id: qry-001
// source: spinspire/pocketbase-sveltekit-starter https://github.com/spinspire/pocketbase-sveltekit-starter/blob/66f6dee6a22f5a604e5376848ea0f5408be1a344/pb/hooks/hooks.go#L46-L66
// license: MIT, commit 66f6dee6a22f5a604e5376848ea0f5408be1a344
//
// go (quoted verbatim, MIT, 21 lines):
//
//	// cache of "hooks" table rows (all where disabled=false)
//	// key=collection:event, value=array-of-rows
//	var hookRowsMap map[string][]dbx.NullStringMap
//
//	func loadHookRows(db dbx.Builder) {
//		if hookRowsMap != nil {
//			return // already loaded (cached)
//		}
//		hookRowsMap = make(map[string][]dbx.NullStringMap)
//		var rows []dbx.NullStringMap
//		db.Select("*").
//			From("hooks").
//			Where(dbx.HashExp{"disabled": false}). // exclude "disabled" rows
//			All(&rows)
//		for _, row := range rows {
//			collection := row["collection"].String
//			event := row["event"].String
//			key := collection + ":" + event
//			hookRowsMap[key] = append(hookRowsMap[key], row)
//		}
//	}
//
// Behaviour: the extension loads every enabled row of the `hooks` table with a
// raw SQL read (`SELECT * ... WHERE disabled = false`) and groups the rows by
// `collection:event`. Disabled rows are excluded, and repeated keys keep every
// row in insertion order.
//
// Ferrobase mapping: `app.DB().Select(...).All(&rows)` is
// `App::db().with_conn` plus a rusqlite statement; `dbx.NullStringMap` becomes
// a plain tuple of the selected columns. The assertion is on the loaded cache
// (keys, row codes and the disabled exclusion), not on the fact that a query
// ran, and it also reads the unfiltered table to prove the `WHERE` narrowed the
// result.

use std::collections::BTreeMap;

use ferrobase_schema::Field;
use serde_json::json;

use crate::{create_base, post_json};

#[tokio::test]
async fn qry_001_load_hook_rows_with_raw_sql() {
    let app = crate::boot().await;
    create_base(
        &app,
        "hooks",
        vec![
            Field::text("collection"),
            Field::text("event"),
            Field::text("code"),
            Field::bool("disabled"),
        ],
    )
    .await;

    // Two enabled rows with different keys, one disabled row for the same
    // `posts:create` key that must not be loaded.
    for body in [
        json!({"collection": "posts", "event": "create", "code": "create-code", "disabled": false}),
        json!({"collection": "posts", "event": "update", "code": "update-code", "disabled": false}),
        json!({"collection": "posts", "event": "create", "code": "disabled-code", "disabled": true}),
    ] {
        let reply = post_json(&app, "/api/collections/hooks/records", body).await;
        assert_eq!(
            reply.status,
            http::StatusCode::OK,
            "seed hooks row: {}",
            reply.text()
        );
    }

    // PocketBase: `db.Select("*").From("hooks").Where(dbx.HashExp{"disabled": false}).All(&rows)`
    let rows: Vec<(String, String, String, bool)> = app
        .app()
        .db()
        .with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT collection, event, code, disabled FROM hooks WHERE disabled = 0 ORDER BY rowid",
            )?;
            let mut rows = Vec::new();
            let mapped = statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, bool>(3)?,
                ))
            })?;
            for row in mapped {
                rows.push(row?);
            }
            Ok(rows)
        })
        .await
        .expect("load the hook rows with raw SQL");

    let mut cache: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (collection, event, code, disabled) in &rows {
        assert!(!disabled, "the WHERE clause must exclude disabled rows");
        cache
            .entry(format!("{collection}:{event}"))
            .or_default()
            .push(code.clone());
    }

    assert_eq!(
        cache.keys().collect::<Vec<_>>(),
        ["posts:create", "posts:update"],
        "only the enabled keys are cached"
    );
    assert_eq!(cache["posts:create"], ["create-code"]);
    assert_eq!(cache["posts:update"], ["update-code"]);
    assert!(
        !cache["posts:create"].contains(&"disabled-code".to_owned()),
        "a disabled row must never reach the cache"
    );

    // The same table without the filter has three rows, so the filter is what
    // excluded the disabled hook rather than a missing insert.
    let total: i64 = app
        .app()
        .db()
        .with_conn(|conn| conn.query_row("SELECT COUNT(*) FROM hooks", [], |row| row.get(0)))
        .await
        .expect("count every hooks row");
    assert_eq!(total, 3);
}
