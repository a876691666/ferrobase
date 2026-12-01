//! Typed projection derive tests.

use std::sync::Arc;

use chrono::{TimeZone, Utc};
use ferrobase_record::{Record, RecordProxy, RecordProxy as DeriveRecordProxy, TableName};
use ferrobase_schema::{Collection, Field};
use serde_json::{Value, json};

#[derive(Debug, DeriveRecordProxy)]
#[pb(collection = "posts")]
struct Post {
    #[pb(record)]
    record: Record,
    #[pb(field = "title")]
    title: String,
    #[pb(field = "views")]
    views: i64,
    #[pb(field = "published")]
    published: bool,
    #[pb(field = "tags")]
    tags: Vec<String>,
    #[pb(field = "meta")]
    meta: Value,
    #[pb(field = "published_at")]
    published_at: chrono::DateTime<Utc>,
    #[pb(field = "subtitle")]
    subtitle: Option<String>,
    #[pb(skip)]
    cache: Option<String>,
}

fn collection() -> Arc<Collection> {
    let mut collection = Collection::new_base("posts");
    collection.add_field(Field::text("title"));
    collection.add_field(Field::number("views"));
    collection.add_field(Field::bool("published"));
    collection.add_field(Field::select("tags", ["rust", "go"], 3));
    collection.add_field(Field::json("meta"));
    collection.add_field(Field::date("published_at"));
    collection.add_field(Field::text("subtitle"));
    Arc::new(collection)
}

#[test]
fn derives_table_name_and_record_proxy() {
    let mut record = Record::with_id(collection(), "post1");
    record.set("published_at", "2024-06-01T12:00:00Z");
    let mut post = Post::from_record(record).expect("same table");
    assert_eq!(post.table_name(), "posts");
    assert_eq!(post.id(), "post1");
    assert_eq!(post.proxy_record().id(), "post1");
    post.proxy_record_mut().set("title", "direct");
    assert_eq!(post.get_str("title"), "direct");
}

#[test]
fn from_record_projects_supported_types() {
    let collection = collection();
    let mut record = Record::with_id(collection, "post1");
    record.set("title", "Hello");
    record.set("views", json!(7));
    record.set("published", json!(true));
    record.set("tags", json!(["rust", "go", "rust"]));
    record.set("meta", json!({"nested": true}));
    record.set("published_at", "2024-06-01T12:00:00Z");
    record.set("subtitle", "Sub");

    let post = Post::from_record(record).expect("same table");
    assert_eq!(post.title, "Hello");
    assert_eq!(post.views, 7);
    assert!(post.published);
    assert_eq!(post.tags, vec!["rust", "go"]);
    assert_eq!(post.meta, json!({"nested": true}));
    assert_eq!(
        post.published_at,
        Utc.with_ymd_and_hms(2024, 6, 1, 12, 0, 0).unwrap()
    );
    assert_eq!(post.subtitle.as_deref(), Some("Sub"));
    assert_eq!(post.cache, None);
}

#[test]
fn apply_to_record_writes_the_snapshot() {
    let collection = collection();
    let mut record = Record::with_id(collection.clone(), "post1");
    record.set("tags", json!(["go"]));
    record.set("published_at", "2024-06-01T12:00:00Z");
    let mut post = Post::from_record(record).expect("same table");

    post.title = "Changed".to_owned();
    post.views = 42;
    post.published = true;
    post.tags = vec!["rust".to_owned(), "go".to_owned()];
    post.meta = json!({"ok": true});
    post.published_at = Utc.with_ymd_and_hms(2024, 6, 2, 3, 4, 5).unwrap();
    post.subtitle = None;
    post.apply_to_record();

    assert_eq!(post.record.get_str("title"), "Changed");
    assert_eq!(post.record.get_i64("views"), 42);
    assert!(post.record.get_bool("published"));
    assert_eq!(post.record.get_relation_ids("tags"), vec!["rust", "go"]);
    assert_eq!(post.record.get("meta"), json!({"ok": true}));
    assert_eq!(post.record.get("subtitle"), json!(""));
    assert_eq!(
        post.record.get_str("published_at"),
        "2024-06-02 03:04:05.000Z"
    );
}

#[test]
fn table_mismatch_is_rejected() {
    let other = Record::with_id(Arc::new(Collection::new_base("comments")), "c1");
    let error = Post::from_record(other).expect_err("wrong table");
    assert!(matches!(
        error,
        ferrobase_record::ProxyError::TableMismatch { .. }
    ));

    let mut seed = Record::with_id(collection(), "p1");
    seed.set("published_at", "2024-06-01T12:00:00Z");
    let mut post = Post::from_record(seed).expect("same table");
    let error = post
        .set_proxy_record(Record::with_id(
            Arc::new(Collection::new_base("comments")),
            "c1",
        ))
        .expect_err("wrong table");
    assert!(matches!(
        error,
        ferrobase_record::ProxyError::TableMismatch { .. }
    ));
}

#[test]
fn missing_datetime_is_a_proxy_error() {
    let error = Post::from_record(Record::with_id(collection(), "p1"))
        .expect_err("missing required datetime");
    assert!(matches!(
        error,
        ferrobase_record::ProxyError::Record(ferrobase_record::RecordError::InvalidValue { .. })
    ));
}
