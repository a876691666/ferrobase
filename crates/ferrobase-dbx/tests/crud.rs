//! SQLite integration tests for the CRUD query builders.
//!
//! Each test opens a real `ferrobase_db::Database` on a temporary file, creates
//! a table through the database handle, and exercises the public builder and
//! execution API. The table schema is intentionally independent from
//! `ferrobase-core`; T02 only proves the query layer.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ferrobase_db::Database;
use ferrobase_dbx::{
    Builder, DbxError, FromRow, HashExp, Params, Query, RawExpr, Row, SqliteBuilder, between,
    is_in, params,
};
use serde_json::{Value, json};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A typed record scanned through `FromRow`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Post {
    id: String,
    title: String,
    views: i64,
    published: bool,
    note: Option<String>,
}

impl FromRow for Post {
    fn from_row(row: &Row) -> Result<Self, DbxError> {
        Ok(Self {
            id: row.get_named_as("id")?,
            title: row.get_named_as("title")?,
            views: row.get_named_as("views")?,
            published: row.get_named_as("published")?,
            note: row.get_named_as("note")?,
        })
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let sequence = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "ferrobase-dbx-crud-{name}-{}-{sequence}-{nanos}",
        std::process::id()
    ))
}

async fn setup(name: &str) -> (PathBuf, Database) {
    let dir = temp_dir(name);
    let _ = std::fs::remove_dir_all(&dir);
    let db = Database::open(dir.join("data.db"))
        .await
        .expect("open database");

    db.with_write(|conn| {
        conn.execute_batch(
            "CREATE TABLE posts (
                id        TEXT PRIMARY KEY NOT NULL,
                title     TEXT NOT NULL,
                views     INTEGER NOT NULL DEFAULT 0,
                published INTEGER NOT NULL DEFAULT 0,
                note      TEXT DEFAULT NULL
            )",
        )
    })
    .await
    .expect("create posts table");

    (dir, db)
}

async fn teardown(dir: PathBuf, db: Database) {
    db.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

async fn insert_post(db: &Database, id: &str, title: &str, views: i64, published: bool) {
    SqliteBuilder
        .insert(
            "posts",
            params([
                ("id", json!(id)),
                ("title", json!(title)),
                ("views", json!(views)),
                ("published", json!(published)),
            ]),
        )
        .execute(db)
        .await
        .expect("seed insert");
}

async fn seed_posts(db: &Database) {
    insert_post(db, "p1", "Alpha", 1, false).await;
    insert_post(db, "p2", "Bravo", 2, false).await;
    insert_post(db, "p3", "Charlie", 3, true).await;
    insert_post(db, "p4", "Delta", 4, true).await;
}

fn posts_query() -> ferrobase_dbx::SelectQuery {
    SqliteBuilder
        .select(&["id", "title", "views", "published", "note"])
        .from_table("posts")
}

#[tokio::test]
async fn insert_binds_values_and_execute_returns_affected_rows() {
    let (dir, db) = setup("insert").await;
    let builder = SqliteBuilder;
    let title = "O'Brien ?1; DROP TABLE posts; --";

    let query = builder.insert(
        "posts",
        params([
            ("id", json!("p1")),
            ("title", json!(title)),
            ("views", json!(7_i64)),
            ("published", json!(true)),
            ("note", Value::Null),
        ]),
    );
    // Params are ordered by column name; every value is a `?N` bind.
    assert_eq!(
        query.sql(),
        r#"INSERT INTO "posts" ("id", "note", "published", "title", "views") VALUES (?1, ?2, ?3, ?4, ?5)"#
    );
    assert_eq!(
        query.params(),
        &[
            json!("p1"),
            Value::Null,
            json!(true),
            json!(title),
            json!(7_i64)
        ]
    );

    assert_eq!(query.execute(&db).await.expect("insert"), 1);

    let post: Post = posts_query().one(&db).await.expect("scan inserted row");
    assert_eq!(
        post,
        Post {
            id: "p1".into(),
            title: title.into(),
            views: 7,
            published: true,
            note: None,
        }
    );

    // The quote and semicolon in the title were data, not SQL. Reading the
    // raw column also proves TEXT was bound without JSON quotes and the
    // boolean was stored as SQLite's integer 1.
    let (raw_title, raw_published): (String, i64) = db
        .with_conn(|conn| {
            conn.query_row("SELECT title, published FROM posts", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
        })
        .await
        .expect("read raw columns");
    assert_eq!(raw_title, title);
    assert_eq!(raw_published, 1);

    let table_count: i64 = db
        .with_conn(|conn| conn.query_row("SELECT COUNT(*) FROM posts", [], |row| row.get(0)))
        .await
        .expect("count table");
    assert_eq!(table_count, 1);

    teardown(dir, db).await;
}

#[tokio::test]
async fn upsert_updates_the_conflicting_row() {
    let (dir, db) = setup("upsert").await;
    let builder = SqliteBuilder;
    insert_post(&db, "p1", "First", 1, false).await;

    let query = builder.upsert(
        "posts",
        params([
            ("id", json!("p1")),
            ("title", json!("Second")),
            ("views", json!(5_i64)),
            ("published", json!(true)),
        ]),
        &["id"],
    );
    assert_eq!(
        query.sql(),
        r#"INSERT INTO "posts" ("id", "published", "title", "views") VALUES (?1, ?2, ?3, ?4) ON CONFLICT ("id") DO UPDATE SET "published" = excluded."published", "title" = excluded."title", "views" = excluded."views""#
    );
    assert_eq!(query.execute(&db).await.expect("upsert"), 1);

    assert_eq!(
        posts_query()
            .one::<Post>(&db)
            .await
            .expect("scan upserted row"),
        Post {
            id: "p1".into(),
            title: "Second".into(),
            views: 5,
            published: true,
            note: None,
        }
    );
    assert_eq!(
        posts_query().count(&db).await.expect("count after upsert"),
        1
    );

    teardown(dir, db).await;
}

#[tokio::test]
async fn select_filters_orders_and_pages() {
    let (dir, db) = setup("select").await;
    seed_posts(&db).await;

    let query = SqliteBuilder
        .select(&["id", "views"])
        .from_table("posts")
        .where_(between("views", 2_i64, 4_i64))
        .order_by("views DESC")
        .limit(2)
        .offset(1);

    let sql = query.to_sql().expect("render select");
    assert_eq!(
        sql.sql,
        r#"SELECT "id", "views" FROM "posts" WHERE "views" BETWEEN ?1 AND ?2 ORDER BY "views" DESC LIMIT ?3 OFFSET ?4"#
    );
    assert_eq!(sql.params, vec![json!(2), json!(4), json!(2), json!(1)]);

    let rows: Vec<Row> = query.all(&db).await.expect("page rows");
    let ids: Vec<String> = rows
        .iter()
        .map(|row| row.get_named_as("id").expect("id column"))
        .collect();
    assert_eq!(ids, vec!["p3", "p2"]);

    // `count` ignores paging but keeps the WHERE clause.
    assert_eq!(query.count(&db).await.expect("count filtered"), 3);

    // OFFSET without LIMIT is rendered as SQLite's `LIMIT -1 OFFSET n`.
    let ids: Vec<String> = SqliteBuilder
        .select(&["id"])
        .from_table("posts")
        .order_by("views ASC")
        .offset(2)
        .column(&db)
        .await
        .expect("offset without limit");
    assert_eq!(ids, vec!["p3", "p4"]);

    teardown(dir, db).await;
}

#[tokio::test]
async fn update_and_delete_bind_where_parameters() {
    let (dir, db) = setup("mutate").await;
    let builder = SqliteBuilder;
    seed_posts(&db).await;

    let update = builder.update(
        "posts",
        params([("title", json!("Updated")), ("views", json!(9_i64))]),
        Some(Box::new(is_in("id", vec![json!("p1"), json!("p2")]))),
    );
    assert_eq!(
        update.sql(),
        r#"UPDATE "posts" SET "title" = ?1, "views" = ?2 WHERE "id" IN (?3, ?4)"#
    );
    assert_eq!(update.execute(&db).await.expect("update"), 2);

    let updated: Vec<Post> = posts_query()
        .where_(is_in("id", vec![json!("p1"), json!("p2")]))
        .order_by("id ASC")
        .all(&db)
        .await
        .expect("read updated rows");
    assert_eq!(updated.len(), 2);
    assert!(updated.iter().all(|post| post.title == "Updated"));
    assert!(updated.iter().all(|post| post.views == 9));

    let update_all = builder.update("posts", params([("published", json!(true))]), None);
    assert_eq!(update_all.sql(), r#"UPDATE "posts" SET "published" = ?1"#);
    assert_eq!(update_all.execute(&db).await.expect("update all"), 4);

    let delete = builder.delete("posts", Some(Box::new(is_in("id", vec![json!("p1")]))));
    assert_eq!(delete.sql(), r#"DELETE FROM "posts" WHERE "id" IN (?1)"#);
    assert_eq!(delete.execute(&db).await.expect("delete"), 1);
    assert_eq!(posts_query().count(&db).await.expect("count left"), 3);

    let delete_all = builder.delete("posts", None);
    assert_eq!(delete_all.sql(), r#"DELETE FROM "posts""#);
    assert_eq!(delete_all.execute(&db).await.expect("delete all"), 3);

    // A structurally invalid mutation fails with a typed error, no panic.
    assert_eq!(
        builder
            .update("posts", Params::new(), None)
            .execute(&db)
            .await
            .expect_err("empty update must fail"),
        DbxError::EmptyParams
    );

    teardown(dir, db).await;
}

#[tokio::test]
async fn read_helpers_scan_typed_rows() {
    let (dir, db) = setup("read").await;
    seed_posts(&db).await;

    let post: Post = posts_query()
        .where_(HashExp::new(params([("id", json!("p2"))])))
        .one(&db)
        .await
        .expect("one");
    assert_eq!(post.id, "p2");
    assert_eq!(post.title, "Bravo");

    let all: Vec<Post> = posts_query()
        .order_by("views ASC")
        .all(&db)
        .await
        .expect("all");
    assert_eq!(
        all.iter().map(|post| post.id.as_str()).collect::<Vec<_>>(),
        vec!["p1", "p2", "p3", "p4"]
    );

    let row = posts_query()
        .where_(HashExp::new(params([("id", json!("p3"))])))
        .row(&db)
        .await
        .expect("row");
    assert_eq!(
        row.columns(),
        &["id", "title", "views", "published", "note"]
    );
    assert_eq!(row.get_named_as::<String>("title").unwrap(), "Charlie");
    assert_eq!(row.get_named_as::<i64>("views").unwrap(), 3);
    assert!(row.get_named_as::<bool>("published").unwrap());
    assert_eq!(row.get_named_as::<Option<String>>("note").unwrap(), None);

    let ids: Vec<String> = posts_query()
        .order_by("id DESC")
        .column(&db)
        .await
        .expect("column");
    assert_eq!(ids, vec!["p4", "p3", "p2", "p1"]);

    let error = posts_query()
        .where_(is_in("id", vec![json!("missing")]))
        .one::<Post>(&db)
        .await
        .expect_err("empty result must be NoRows");
    assert_eq!(error, DbxError::NoRows);

    let error = row
        .get_named_as::<String>("missing")
        .expect_err("unknown column must be a typed error");
    assert_eq!(error, DbxError::MissingColumn("missing".into()));

    teardown(dir, db).await;
}

#[tokio::test]
async fn new_query_binds_and_executes_raw_sql() {
    let (dir, db) = setup("new-query").await;
    let builder = SqliteBuilder;
    insert_post(&db, "p1", "Alpha", 1, false).await;

    let update = builder
        .new_query("UPDATE posts SET views = ?1, note = ?2 WHERE id = ?3")
        .bind(json!(42_i64))
        .bind(json!("pinned"))
        .bind(json!("p1"));
    assert_eq!(
        update.sql(),
        "UPDATE posts SET views = ?1, note = ?2 WHERE id = ?3"
    );
    assert_eq!(update.params(), &[json!(42), json!("pinned"), json!("p1")]);
    assert_eq!(update.execute(&db).await.expect("raw update"), 1);

    let views: Vec<i64> = builder
        .new_query("SELECT views FROM posts WHERE id = ?1")
        .bind(json!("p1"))
        .column(&db)
        .await
        .expect("raw column");
    assert_eq!(views, vec![42]);

    let rows: Vec<Row> = builder
        .new_query("SELECT id, note FROM posts WHERE views = ?1")
        .bind(json!(42_i64))
        .all(&db)
        .await
        .expect("raw all");
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].get_named_as::<Option<String>>("note").unwrap(),
        Some("pinned".into())
    );

    assert_eq!(
        builder
            .new_query("SELECT * FROM posts WHERE views >= ?1")
            .bind(json!(2_i64))
            .count(&db)
            .await
            .expect("raw count"),
        1
    );

    assert_eq!(
        builder
            .new_query("")
            .execute(&db)
            .await
            .expect_err("empty SQL must fail"),
        DbxError::EmptySql
    );

    teardown(dir, db).await;
}

#[test]
fn builder_exposes_quoting_and_placeholder_hooks() {
    let builder = SqliteBuilder;
    assert_eq!(builder.quote("user id"), r#""user id""#);
    assert_eq!(builder.quote(r#"a"b"#), r#""a""b""#);
    assert_eq!(builder.generate_placeholder(3), "?3");
    assert_eq!(builder.query_builder().quote("posts"), r#""posts""#);
}

#[test]
fn where_clauses_compose_in_call_order() {
    let query = SqliteBuilder
        .select(&["*"])
        .from_table("posts")
        .where_(HashExp::new(params([("published", json!(true))])))
        .or_where(HashExp::new(params([("views", json!(0))])))
        .and_where(HashExp::new(params([("note", Value::Null)])));

    assert_eq!(
        query.to_sql().unwrap().sql,
        r#"SELECT * FROM "posts" WHERE "published" = ?1 OR "views" = ?2 AND "note" IS NULL"#
    );
    assert_eq!(query.to_sql().unwrap().params, vec![json!(true), json!(0)]);
}

#[test]
fn record_helpers_render_bound_probe_count_and_noop_update() {
    let probe = Query::exists("posts", HashExp::new(params([("id", json!("p1"))])));
    assert_eq!(
        probe.sql(),
        r#"SELECT 1 FROM "posts" WHERE "id" = ?1 LIMIT 1"#
    );
    assert_eq!(probe.params(), &[json!("p1")]);

    let noop = Query::record_no_op_update("posts", json!("p1"));
    assert_eq!(noop.sql(), r#"UPDATE "posts" SET id = id WHERE id = ?1"#);
    assert_eq!(noop.params(), &[json!("p1")]);

    let count = Query::count_row(
        "posts",
        vec![
            ("id".to_owned(), json!("p1")),
            ("title".to_owned(), json!("Hello")),
        ],
        RawExpr::new("owner = ?", vec![json!("u1")]),
    );
    assert_eq!(
        count.sql(),
        r#"SELECT COUNT(*) FROM (SELECT ?1 AS "id", ?2 AS "title") AS "posts" WHERE (owner = ?3)"#
    );
    assert_eq!(count.params(), &[json!("p1"), json!("Hello"), json!("u1")]);

    let select_count = SqliteBuilder
        .select(&["*"])
        .from_table("posts")
        .where_(HashExp::new(params([("published", json!(true))])))
        .limit(10)
        .to_count_sql()
        .expect("count SQL");
    assert_eq!(
        select_count.sql,
        r#"SELECT COUNT(*) FROM "posts" WHERE "published" = ?1"#
    );
    assert_eq!(select_count.params, vec![json!(true)]);
}

#[tokio::test]
async fn invalid_builder_input_is_reported_at_render_time() {
    let builder = SqliteBuilder;

    assert_eq!(
        builder.select(&["id"]).to_sql().unwrap_err(),
        DbxError::MissingTable
    );
    assert_eq!(
        builder
            .select(&["*"])
            .from_table("posts")
            .order_by("title sideways")
            .to_sql()
            .unwrap_err(),
        DbxError::InvalidOrderBy("title sideways".into())
    );
    assert_eq!(
        builder
            .upsert("posts", params([("title", json!("x"))]), &["id"],)
            .to_sql()
            .unwrap_err(),
        DbxError::UnknownConflictTarget("id".into())
    );
}
