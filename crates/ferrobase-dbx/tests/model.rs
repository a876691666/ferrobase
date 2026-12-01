//! Integration tests for the `Model` trait, `#[derive(Model)]` and
//! `ModelQuery`.
//!
//! The tests use a real `ferrobase_db::Database` on a temporary file. The table
//! has one column (`headline`) that is renamed in the model and one
//! (`legacy`) the model does not know about, so both the mapping and the
//! unknown-column behavior are exercised against SQLite rather than only
//! against a synthetic row.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ferrobase_db::Database;
use ferrobase_dbx::{
    Builder, DbxError, FromRow, FromValue, HashExp, Json, Model, ModelQuery, Params, Row,
    SqliteBuilder, ToValue, between, is_in, params,
};
use ferrobase_schema::{Collection, Field};
use serde_json::{Value, json};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A derived model: `title` maps to the `headline` column and `transient` is
/// skipped, so it is neither exported nor loaded.
#[derive(Debug, Clone, Default, PartialEq, Model)]
#[dbx(table = "posts", primary_key = "id")]
struct Post {
    id: String,
    #[dbx(rename = "headline")]
    title: String,
    views: i64,
    published: bool,
    note: Option<String>,
    meta: Json<Value>,
    #[dbx(skip)]
    transient: Option<String>,
}

/// A hand-written `Model` implementation, proving the derive is optional and
/// that `ModelQuery` goes through `db_load` rather than the generated
/// `FromRow`.
#[derive(Debug, Clone, Default, PartialEq)]
struct ManualPost {
    id: String,
    title: String,
    views: i64,
    published: bool,
    note: Option<String>,
    meta: Json<Value>,
}

impl Model for ManualPost {
    fn table_name(&self) -> &str {
        "posts"
    }

    fn primary_key(&self) -> String {
        "id".to_owned()
    }

    fn db_export(&self) -> ferrobase_dbx::Result<Params> {
        let mut exported = Params::new();
        exported.insert("id".to_owned(), self.id.to_value()?);
        exported.insert("headline".to_owned(), self.title.to_value()?);
        exported.insert("views".to_owned(), self.views.to_value()?);
        exported.insert("published".to_owned(), self.published.to_value()?);
        exported.insert("note".to_owned(), self.note.to_value()?);
        exported.insert("meta".to_owned(), self.meta.to_value()?);
        Ok(exported)
    }

    fn db_load(&mut self, row: &Row) -> ferrobase_dbx::Result<()> {
        self.id = row.get_named_as("id")?;
        self.title = row.get_named_as("headline")?;
        self.views = row.get_named_as("views")?;
        self.published = row.get_named_as("published")?;
        self.note = row.get_named_as("note")?;
        self.meta = row.get_named_as("meta")?;
        Ok(())
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let sequence = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "ferrobase-dbx-model-{name}-{}-{sequence}-{nanos}",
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
                headline  TEXT NOT NULL,
                views     INTEGER NOT NULL DEFAULT 0,
                published INTEGER NOT NULL DEFAULT 0,
                note      TEXT DEFAULT NULL,
                meta      TEXT DEFAULT NULL,
                legacy    TEXT DEFAULT NULL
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

fn sample_post(id: &str, title: &str, views: i64, published: bool) -> Post {
    Post {
        id: id.to_owned(),
        title: title.to_owned(),
        views,
        published,
        note: None,
        meta: Json(json!({"tags": ["rust"]})),
        transient: None,
    }
}

fn manual_post(id: &str, title: &str, views: i64, published: bool) -> ManualPost {
    ManualPost {
        id: id.to_owned(),
        title: title.to_owned(),
        views,
        published,
        note: None,
        meta: Json(json!({"tags": ["rust"]})),
    }
}

async fn insert_model<M: Model>(db: &Database, model: &M) {
    SqliteBuilder
        .insert(model.table_name(), model.db_export().expect("export model"))
        .execute(db)
        .await
        .expect("insert model");
}

async fn seed_posts(db: &Database) {
    insert_model(db, &sample_post("p1", "Alpha", 1, false)).await;
    insert_model(db, &sample_post("p2", "Bravo", 2, false)).await;
    insert_model(db, &sample_post("p3", "Charlie", 3, true)).await;
    insert_model(db, &sample_post("p4", "Delta", 4, true)).await;
}

#[test]
fn derived_model_reports_table_primary_key_and_columns() {
    let post = Post::default();
    assert_eq!(post.table_name(), "posts");
    assert_eq!(post.primary_key(), "id");

    let exported = post.db_export().expect("export default model");
    let mut columns: Vec<&str> = exported.keys().map(String::as_str).collect();
    columns.sort_unstable();
    // `headline` is the renamed `title`; `transient` is skipped.
    assert_eq!(
        columns,
        vec!["headline", "id", "meta", "note", "published", "views"]
    );
    assert!(!exported.contains_key("title"));
    assert!(!exported.contains_key("transient"));
}

#[test]
fn db_export_renders_null_and_json_values() {
    let mut post = sample_post("p1", "Alpha", 3, true);
    post.note = None;
    let exported = post.db_export().expect("export model");
    assert_eq!(exported.get("note"), Some(&Value::Null));
    assert_eq!(
        exported.get("meta"),
        Some(&Value::String(r#"{"tags":["rust"]}"#.to_owned()))
    );
    assert_eq!(exported.get("published"), Some(&json!(true)));
    assert_eq!(exported.get("views"), Some(&json!(3)));

    post.note = Some("pinned".to_owned());
    assert_eq!(
        post.db_export().expect("export note").get("note"),
        Some(&json!("pinned"))
    );
}

#[test]
fn derived_model_matches_collection_fields() {
    let mut collection = Collection::new_base("posts");
    collection.add_field(Field::text("headline"));
    collection.add_field(Field::number("views"));
    collection.add_field(Field::bool("published"));
    collection.add_field(Field::text("note"));
    collection.add_field(Field::json("meta"));

    let model = Post::default();
    assert_eq!(model.table_name(), collection.name);

    let exported = model.db_export().expect("export model");
    let mut model_columns: Vec<&str> = exported.keys().map(String::as_str).collect();
    let mut collection_columns: Vec<&str> = collection
        .fields
        .iter()
        .map(|field| field.name.as_str())
        .collect();
    model_columns.sort_unstable();
    collection_columns.sort_unstable();
    assert_eq!(model_columns, collection_columns);
}

#[tokio::test]
async fn manual_model_reads_and_writes_through_model_query() {
    let (dir, db) = setup("manual").await;
    let post = manual_post("p1", "Manual", 7, true);
    insert_model(&db, &post).await;

    let query: ModelQuery<ManualPost> = SqliteBuilder
        .model(&ManualPost::default())
        .where_(HashExp::new(params([("id", json!("p1"))])));
    assert_eq!(
        query.to_sql().expect("render model query").sql,
        r#"SELECT * FROM "posts" WHERE "id" = ?1"#
    );

    let loaded: ManualPost = query.one(&db).await.expect("load manual model");
    assert_eq!(loaded, post);

    let all: Vec<ManualPost> = SqliteBuilder
        .model(&ManualPost::default())
        .all(&db)
        .await
        .expect("load all manual models");
    assert_eq!(all, vec![post]);

    teardown(dir, db).await;
}

#[tokio::test]
async fn derived_model_reads_and_writes_through_model_query() {
    let (dir, db) = setup("derived").await;
    let mut post = sample_post("p1", "Derived", 5, true);
    post.note = Some("first".to_owned());
    post.transient = Some("not persisted".to_owned());
    insert_model(&db, &post).await;

    // The write path used db_export: `headline` holds the title, NULLs are
    // stored as NULL and the JSON value is stored as text.
    let (headline, note, meta): (String, Option<String>, Option<String>) = db
        .with_conn(|conn| {
            conn.query_row(
                "SELECT headline, note, meta FROM posts WHERE id = ?1",
                ["p1"],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
        })
        .await
        .expect("read raw columns");
    assert_eq!(headline, "Derived");
    assert_eq!(note.as_deref(), Some("first"));
    assert_eq!(meta.as_deref(), Some(r#"{"tags":["rust"]}"#));

    let loaded: Post = SqliteBuilder
        .model(&Post::default())
        .where_(HashExp::new(params([("id", json!("p1"))])))
        .one(&db)
        .await
        .expect("load derived model");
    let mut expected = post.clone();
    // Skipped fields are not loaded; the model keeps its default value.
    expected.transient = None;
    assert_eq!(loaded, expected);
    assert_eq!(loaded.meta, Json(json!({"tags": ["rust"]})));
    assert_eq!(loaded.note.as_deref(), Some("first"));

    // The generated FromRow also works with the untyped select path.
    let from_select: Post = SqliteBuilder
        .select(&["id", "headline", "views", "published", "note", "meta"])
        .from_table("posts")
        .where_(HashExp::new(params([("id", json!("p1"))])))
        .one(&db)
        .await
        .expect("scan derived model through FromRow");
    assert_eq!(from_select, expected);

    teardown(dir, db).await;
}

#[tokio::test]
async fn null_and_json_values_round_trip() {
    let (dir, db) = setup("null-json").await;

    // Note NULL, JSON object.
    insert_model(&db, &sample_post("p1", "NullNote", 1, false)).await;
    // Note text, JSON null.
    let mut null_meta = sample_post("p2", "NullMeta", 2, true);
    null_meta.note = Some("has note".to_owned());
    null_meta.meta = Json(Value::Null);
    insert_model(&db, &null_meta).await;

    let by_id = |id: &'static str| {
        SqliteBuilder
            .model(&Post::default())
            .where_(HashExp::new(params([("id", json!(id))])))
    };

    let first: Post = by_id("p1").one(&db).await.expect("load p1");
    assert_eq!(first.note, None);
    assert_eq!(first.meta, Json(json!({"tags": ["rust"]})));

    let second: Post = by_id("p2").one(&db).await.expect("load p2");
    assert_eq!(second.note.as_deref(), Some("has note"));
    assert_eq!(second.meta, Json(Value::Null));

    // A NULL read back through `db_export` stays NULL.
    assert_eq!(first.db_export().unwrap().get("note"), Some(&Value::Null));

    teardown(dir, db).await;
}

#[tokio::test]
async fn model_query_filters_orders_and_pages() {
    let (dir, db) = setup("query").await;
    seed_posts(&db).await;

    let query = SqliteBuilder
        .model(&Post::default())
        .where_(between("views", 2_i64, 4_i64))
        .and_where(HashExp::new(params([("published", json!(true))])))
        .and_where(is_in("headline", vec![json!("Charlie"), json!("Delta")]))
        .order_by("views DESC")
        .limit(1)
        .offset(1);

    let sql = query.to_sql().expect("render query");
    assert_eq!(
        sql.sql,
        r#"SELECT * FROM "posts" WHERE "views" BETWEEN ?1 AND ?2 AND "published" = ?3 AND "headline" IN (?4, ?5) ORDER BY "views" DESC LIMIT ?6 OFFSET ?7"#
    );
    assert_eq!(
        sql.params,
        vec![
            json!(2),
            json!(4),
            json!(true),
            json!("Charlie"),
            json!("Delta"),
            json!(1),
            json!(1)
        ]
    );

    let posts: Vec<Post> = query.all(&db).await.expect("page posts");
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].id, "p3");

    let empty: DbxError = SqliteBuilder
        .model(&Post::default())
        .where_(HashExp::new(params([("id", json!("missing"))])))
        .one(&db)
        .await
        .expect_err("no rows");
    assert_eq!(empty, DbxError::NoRows);

    teardown(dir, db).await;
}

#[tokio::test]
async fn unknown_columns_are_ignored_and_missing_columns_are_errors() {
    let (dir, db) = setup("columns").await;
    seed_posts(&db).await;

    // The table has a `legacy` column the model does not declare: SELECT *
    // returns it, and loading must ignore it.
    let post: Post = SqliteBuilder
        .model(&Post::default())
        .where_(HashExp::new(params([("id", json!("p2"))])))
        .one(&db)
        .await
        .expect("load with unknown column");
    assert_eq!(post.id, "p2");
    assert_eq!(post.title, "Bravo");

    let row = Row::new(
        vec![
            "id".to_owned(),
            "headline".to_owned(),
            "views".to_owned(),
            "published".to_owned(),
            "note".to_owned(),
            "meta".to_owned(),
            "legacy".to_owned(),
        ],
        vec![
            json!("p9"),
            json!("With Legacy"),
            json!(9),
            json!(true),
            Value::Null,
            json!({"ok": true}),
            json!("ignored"),
        ],
    );
    let loaded = Post::from_row(&row).expect("extra columns are ignored");
    assert_eq!(loaded.id, "p9");
    assert_eq!(loaded.title, "With Legacy");
    assert_eq!(loaded.transient, None);

    let mut partial = Post::from_row(&row).expect("load full row");
    // The derive loads by column name, so a row without `views` is a typed
    // error rather than a silent default.
    let missing = Row::new(
        vec!["id".to_owned(), "headline".to_owned()],
        vec![json!("p9"), json!("With Legacy")],
    );
    assert_eq!(
        Post::from_row(&missing).expect_err("missing views"),
        DbxError::MissingColumn("views".to_owned())
    );

    // `db_load` leaves unrelated fields untouched.
    partial.views = 42;
    partial.db_load(&row).expect("db_load full row");
    assert_eq!(partial.views, 9);

    teardown(dir, db).await;
}

#[test]
fn builder_stays_object_safe_with_model() {
    // `Builder::model` is generic, so it must keep the trait usable as
    // `&dyn Builder` for the T03 routing builder.
    let builder: &dyn Builder = &SqliteBuilder;
    assert_eq!(builder.quote("posts"), r#""posts""#);
    assert_eq!(
        builder.select(&["id"]).to_sql().unwrap_err(),
        DbxError::MissingTable
    );
}

#[test]
fn json_fields_report_invalid_documents() {
    let error = Json::<Value>::from_value(&Value::String("not json".to_owned()))
        .expect_err("malformed JSON text");
    assert!(matches!(error, DbxError::InvalidJson(_)));
}
