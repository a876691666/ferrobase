//! Unit tests for the authoritative record model and proxy.

use std::sync::Arc;

use chrono::{TimeZone, Utc};
use ferrobase_schema::{Collection, Field};
use serde_json::{Map, Value, json};

use super::*;

fn posts_collection() -> Arc<Collection> {
    let mut collection = Collection::new_base("posts");
    collection.add_field(Field::text("title"));
    collection.add_field(Field::number("views"));
    collection.add_field(Field::bool("published"));
    collection.add_field(Field::date("published_at"));
    collection.add_field(Field::select("tags", ["rust", "go"], 3));
    collection.add_field(Field::relation("author", "pbc_users", 1));
    collection.add_field(Field::relation("related", "pbc_posts", 3));
    collection.add_field(Field::json("meta"));
    collection.add_field(Field::geo_point("location"));
    collection.add_field(Field::file("attachments", 5_000_000));
    collection.add_field(Field::file("gallery", 5_000_000).with_option("maxSelect", json!(5)));
    collection.add_field(Field::autodate_created("created"));
    Arc::new(collection)
}

#[test]
fn get_set_and_roundtrip() {
    let collection = posts_collection();
    let mut record = Record::with_id(collection.clone(), "post1");

    record.set("title", "Hello");
    record.set("views", json!(42));
    record.set("published", json!(true));
    record.set("published_at", "2024-06-01T12:00:00Z");
    record.set("tags", json!(["rust", "go", "rust"]));
    record.set("author", "user1");
    record.set("related", json!(["post2", "post3"]));
    record.set("meta", json!({"nested": {"ok": true}}));
    record.set("location", json!({"lon": 12.5, "lat": -7.25}));
    record.set("attachments", "cover.png");
    record.set("gallery", json!(["a.png", "b.png", "a.png"]));

    assert_eq!(record.id(), "post1");
    assert_eq!(record.get_str("title"), "Hello");
    assert_eq!(record.get_i64("views"), 42);
    assert_eq!(record.get_f64("views"), 42.0);
    assert!(record.get_bool("published"));
    assert_eq!(
        record.get_datetime("published_at").unwrap().to_rfc3339(),
        "2024-06-01T12:00:00+00:00"
    );
    assert_eq!(record.get_relation_ids("author"), vec!["user1"]);
    assert_eq!(record.get_relation_ids("related"), vec!["post2", "post3"]);
    assert_eq!(record.get_files("attachments"), vec!["cover.png"]);
    assert_eq!(record.get_files("gallery"), vec!["a.png", "b.png"]);
    assert_eq!(record.get("tags"), json!(["rust", "go"]));
    assert_eq!(record.get("meta"), json!({"nested": {"ok": true}}));
    assert_eq!(
        record.get("location")["lon"].as_f64(),
        Some(12.5),
        "geo points are normalized"
    );

    let value = record.json();
    assert_eq!(value["id"], json!("post1"));
    assert_eq!(value["title"], json!("Hello"));
    assert_eq!(value["published_at"], json!("2024-06-01 12:00:00.000Z"));
    assert_eq!(value["tags"], json!(["rust", "go"]));
    assert_eq!(value["related"], json!(["post2", "post3"]));
    assert_eq!(value["gallery"], json!(["a.png", "b.png"]));
    assert!(value.get("extra").is_none());

    let encoded = serde_json::to_value(&record).expect("record serializes");
    assert_eq!(encoded, value);

    let loaded = Record::from_json(collection, value).expect("record loads");
    assert_eq!(loaded.id(), "post1");
    assert_eq!(loaded.get_str("title"), "Hello");
    assert_eq!(loaded.get_i64("views"), 42);
    assert!(loaded.changed_fields().is_empty());
}

#[test]
fn unknown_fields_go_to_custom_and_try_set_rejects() {
    let mut record = Record::new(posts_collection());

    record.set("nickname", "ferro");
    assert_eq!(record.custom().get("nickname"), Some(&json!("ferro")));
    assert!(record.data().get("nickname").is_none());
    assert_eq!(record.get_str("nickname"), "ferro");
    assert_eq!(record.get_raw("nickname"), json!("ferro"));
    assert_eq!(record.get_raw("missing"), Value::Null);

    let error = record.try_set("nickname", "other").unwrap_err();
    assert!(matches!(error, RecordError::UnknownField(field) if field == "nickname"));

    record.try_set("title", "Known").unwrap();
    assert_eq!(record.get_str("title"), "Known");
    assert!(record.custom().get("title").is_none());
}

#[test]
fn relation_single_and_multi_follow_max_select() {
    let mut record = Record::new(posts_collection());

    record.set_relation("author", ["u1"]).unwrap();
    assert_eq!(record.get_relation_ids("author"), vec!["u1"]);

    // A single relation keeps the last selected id, like PocketBase.
    record.set_relation("author", ["u1", "u2"]).unwrap();
    assert_eq!(record.get_relation_ids("author"), vec!["u2"]);

    record.set_relation("related", ["p1", "p2", "p1"]).unwrap();
    assert_eq!(record.get_relation_ids("related"), vec!["p1", "p2"]);
    assert_eq!(record.get("related"), json!(["p1", "p2"]));

    let error = record.set_relation("title", ["x"]).unwrap_err();
    assert!(matches!(
        error,
        RecordError::TypeMismatch {
            actual: FieldType::Text,
            ..
        }
    ));

    let error = record.set_relation("missing", ["x"]).unwrap_err();
    assert!(matches!(error, RecordError::UnknownField(field) if field == "missing"));
}

#[test]
fn file_fields_are_normalized_and_read_back() {
    let mut record = Record::new(posts_collection());

    record.set("attachments", "cover.png");
    assert_eq!(record.get_files("attachments"), vec!["cover.png"]);

    // A single-file field keeps the last submitted name.
    record.set("attachments", json!(["old.png", "new.png"]));
    assert_eq!(record.get_files("attachments"), vec!["new.png"]);

    record.set("gallery", json!(["a.png", 7, "a.png", "b.png"]));
    assert_eq!(record.get_files("gallery"), vec!["a.png", "b.png"]);

    // Multipart can transport an array as a JSON string.
    record.set("gallery", "[\"x.png\",\"y.png\"]");
    assert_eq!(record.get_files("gallery"), vec!["x.png", "y.png"]);

    assert!(record.get_files("missing").is_empty());
}

#[test]
fn api_map_includes_custom_and_expand_while_json_omits_custom() {
    let collection = posts_collection();
    let mut data = Map::new();
    data.insert("id".to_owned(), json!("p1"));
    data.insert("title".to_owned(), json!("Hello"));
    data.insert("legacy_column".to_owned(), json!("kept"));
    data.insert("expand".to_owned(), json!({"author": {"id": "u1"}}));

    let record = Record::from_data(collection, data).expect("record loads");

    // `json()` keeps the documented `WithCustomData(false)` shape.
    assert!(record.json().get("legacy_column").is_none());
    assert_eq!(record.json()["title"], json!("Hello"));

    let api = record.to_api_map();
    assert_eq!(api["id"], json!("p1"));
    assert_eq!(api["title"], json!("Hello"));
    assert_eq!(api["legacy_column"], json!("kept"));
    assert_eq!(api["expand"]["author"]["id"], json!("u1"));
    assert_eq!(
        Value::Object(api),
        json!({
            "id": "p1",
            "title": "Hello",
            "legacy_column": "kept",
            "expand": {"author": {"id": "u1"}},
        })
    );
}

#[test]
fn api_map_omits_expand_when_empty() {
    let collection = posts_collection();
    let record = Record::with_id(collection, "p1");

    let api = record.to_api_map();
    assert_eq!(Value::Object(api), json!({"id": "p1"}));
}

#[test]
fn expanded_lookup_handles_single_and_many() {
    let collection = posts_collection();
    let mut record = Record::with_id(collection.clone(), "post1");

    assert_eq!(record.expanded_one("author"), None);
    assert!(record.expanded_many("author").is_empty());

    record.set_expand("author", json!({"id": "u1", "name": "Ann"}));
    record.set_expand("related", json!([{"id": "p2"}, {"id": "p3"}]));

    assert_eq!(record.expanded_one("author").unwrap()["name"], json!("Ann"));
    assert_eq!(record.expanded_one("related").unwrap()["id"], json!("p2"));
    assert_eq!(record.expanded_many("author").len(), 1);
    assert_eq!(record.expanded_many("related").len(), 2);
    assert_eq!(record.json()["expand"]["author"]["id"], json!("u1"));

    let loaded = Record::from_json(collection, record.json()).expect("record loads");
    assert_eq!(loaded.expanded_many("related").len(), 2);
    assert_eq!(loaded.expanded_one("author").unwrap()["name"], json!("Ann"));
}

#[test]
fn original_snapshot_drives_changed_fields() {
    let collection = posts_collection();
    let mut data = Map::new();
    data.insert("id".to_owned(), json!("p1"));
    data.insert("title".to_owned(), json!("Old"));
    data.insert("views".to_owned(), json!(1));

    let mut record = Record::from_data(collection, data).expect("record loads");
    assert!(record.changed_fields().is_empty());
    assert_eq!(record.original().get("title"), Some(&json!("Old")));
    assert_eq!(record.original_id(), "p1");

    record.set("title", "New");
    record.set("published", true);
    record.set_id("p2");

    assert_eq!(
        record.changed_fields(),
        vec!["id", "title", "published"],
        "id first, then collection field order"
    );
    assert_eq!(record.original().get("title"), Some(&json!("Old")));
    assert_eq!(record.original_id(), "p1");

    record.mark_original();
    assert!(record.changed_fields().is_empty());
    assert_eq!(record.original().get("title"), Some(&json!("New")));
    assert_eq!(record.original_id(), "p2");
}

#[test]
fn typed_setters_reject_wrong_field_kinds_and_bad_values() {
    let mut record = Record::new(posts_collection());

    let error = record.set_str("views", "12").unwrap_err();
    assert!(matches!(
        error,
        RecordError::TypeMismatch {
            actual: FieldType::Number,
            ..
        }
    ));

    let error = record.set_bool("title", true).unwrap_err();
    assert!(matches!(
        error,
        RecordError::TypeMismatch {
            actual: FieldType::Text,
            ..
        }
    ));

    let error = record.set_i64("published", 1).unwrap_err();
    assert!(matches!(
        error,
        RecordError::TypeMismatch {
            actual: FieldType::Bool,
            ..
        }
    ));

    let error = record.set_f64("title", 1.0).unwrap_err();
    assert!(matches!(
        error,
        RecordError::TypeMismatch {
            actual: FieldType::Text,
            ..
        }
    ));

    let error = record.set_datetime("title", Utc::now()).unwrap_err();
    assert!(matches!(
        error,
        RecordError::TypeMismatch {
            actual: FieldType::Text,
            ..
        }
    ));

    record.set_str("title", "typed").unwrap();
    record.set_bool("published", true).unwrap();
    record.set_i64("views", 7).unwrap();
    record.set_f64("views", 7.5).unwrap();
    record.set_str("author", "u1").unwrap();
    record
        .set_datetime(
            "published_at",
            Utc.with_ymd_and_hms(2024, 6, 1, 12, 0, 0).unwrap(),
        )
        .unwrap();

    assert_eq!(record.get_str("title"), "typed");
    assert!(record.get_bool("published"));
    assert_eq!(record.get_f64("views"), 7.5);
    assert_eq!(record.get_relation_ids("author"), vec!["u1"]);
    assert_eq!(record.get_str("published_at"), "2024-06-01 12:00:00.000Z");

    let error = record.set_str("published_at", "not a date").unwrap_err();
    assert!(matches!(error, RecordError::InvalidValue { .. }));

    let error = record.set_str("gallery", "one.png").unwrap_err();
    assert!(matches!(
        error,
        RecordError::TypeMismatch {
            actual: FieldType::File,
            ..
        }
    ));

    let error = record.set_str("missing", "x").unwrap_err();
    assert!(matches!(error, RecordError::UnknownField(field) if field == "missing"));
}

#[test]
fn dates_and_geo_points_are_canonicalized() {
    let mut record = Record::new(posts_collection());

    record.set("published_at", "2024-06-01T12:00:00+02:00");
    assert_eq!(record.get_str("published_at"), "2024-06-01 10:00:00.000Z");
    assert_eq!(
        record.get_datetime("published_at").unwrap(),
        Utc.with_ymd_and_hms(2024, 6, 1, 10, 0, 0).unwrap()
    );

    // The total setter mirrors PrepareValue: an invalid date becomes the zero
    // value instead of failing.
    record.set("published_at", "nonsense");
    assert_eq!(record.get_str("published_at"), "");
    assert!(record.get_datetime("published_at").is_none());

    record.set("location", json!({"lon": 1.5, "lat": -2.5}));
    assert_eq!(record.get("location")["lon"].as_f64(), Some(1.5));
    assert_eq!(record.get("location")["lat"].as_f64(), Some(-2.5));

    record.set("location", "{\"lon\":3,\"lat\":4}");
    assert_eq!(record.get("location")["lon"].as_f64(), Some(3.0));
    assert_eq!(record.get("location")["lat"].as_f64(), Some(4.0));
}

#[test]
fn custom_data_is_explicit_and_not_serialized_by_default() {
    let mut record = Record::new(posts_collection());

    assert_eq!(record.set_custom("trace", json!("abc")), None);
    assert_eq!(record.set_custom("trace", json!("def")), Some(json!("abc")));
    assert_eq!(record.get_str("trace"), "def");
    assert_eq!(record.custom().get("trace"), Some(&json!("def")));
    assert!(record.json().get("trace").is_none());
}

#[test]
fn proxy_record_delegates_and_validates_the_table() {
    let collection = posts_collection();
    let mut record = Record::with_id(collection.clone(), "p1");
    record.set("title", "Hello");
    record.set_expand("author", json!({"id": "u1", "name": "Ann"}));

    let mut proxy = ProxyRecord::new(record);
    assert_eq!(proxy.table_name(), "posts");
    assert_eq!(proxy.id(), "p1");
    assert_eq!(proxy.get_str("title"), "Hello");
    assert_eq!(proxy.expanded_one("author").unwrap()["name"], json!("Ann"));

    proxy.set("title", json!("Bye"));
    proxy.set_relation("author", &["u1"]).unwrap();
    assert_eq!(proxy.get_str("title"), "Bye");
    assert_eq!(proxy.get_relation_ids("author"), vec!["u1"]);

    let replacement = Record::with_id(proxy.record().collection_arc().clone(), "p2");
    proxy.set_proxy_record(replacement).unwrap();
    assert_eq!(proxy.id(), "p2");

    let other = Record::with_id(Arc::new(Collection::new_base("comments")), "c1");
    let error = proxy.set_proxy_record(other).unwrap_err();
    assert!(matches!(
        error,
        ProxyError::TableMismatch { expected, actual }
            if expected == "posts" && actual == "comments"
    ));

    let error = ProxyRecord::for_table(Record::with_id(collection, "p3"), "comments").unwrap_err();
    assert!(matches!(
        error,
        ProxyError::TableMismatch { expected, actual }
            if expected == "comments" && actual == "posts"
    ));
}

#[test]
fn proxy_record_is_object_safe() {
    let collection = posts_collection();
    let record = Record::with_id(collection, "p1");
    let mut proxy: Box<dyn RecordProxy> = Box::new(ProxyRecord::new(record));

    assert_eq!(proxy.table_name(), "posts");
    proxy.set("title", json!("Dynamic"));
    assert_eq!(proxy.get_str("title"), "Dynamic");
}

#[test]
fn record_data_wrapper_round_trips_as_a_json_object() {
    let mut data = RecordData::new();
    data.insert("title".to_owned(), json!("x"));
    assert_eq!(data.get("title"), Some(&json!("x")));
    assert_eq!(data.len(), 1);

    let map: Map<String, Value> = data.into_map();
    assert_eq!(map.get("title"), Some(&json!("x")));

    let data: RecordData = map.into();
    let encoded = serde_json::to_value(&data).unwrap();
    assert_eq!(encoded, json!({"title": "x"}));
}

#[test]
fn staged_files_are_placeholders_until_the_save_pipeline() {
    let mut record = Record::new(posts_collection());

    record.stage_file(StagedFile::new("attachments", "a.png").with_size(3));
    record.stage_file(StagedFile::new("gallery", "b.png").with_content_type("image/png"));
    assert_eq!(record.staged_files().len(), 2);

    let taken = record.take_staged_files();
    assert_eq!(taken.len(), 2);
    assert_eq!(taken[0].name, "a.png");
    assert_eq!(taken[1].content_type.as_deref(), Some("image/png"));
    assert!(record.staged_files().is_empty());

    record.stage_file(StagedFile::new("attachments", "c.png"));
    record.clear_staged_files();
    assert!(record.staged_files().is_empty());
}

#[test]
fn id_is_special_cased_out_of_schema_data() {
    let mut record = Record::new(posts_collection());

    record.set("id", "abc");
    assert_eq!(record.id(), "abc");
    assert!(record.data().get("id").is_none());
    assert_eq!(record.get("id"), json!("abc"));
    assert_eq!(record.get_raw("id"), json!("abc"));
    assert_eq!(record.json()["id"], json!("abc"));

    record.set_id("def");
    assert_eq!(record.get_str("id"), "def");
}

#[test]
fn from_json_rejects_malformed_input() {
    let collection = posts_collection();

    assert!(matches!(
        Record::from_json(collection.clone(), json!([1, 2])),
        Err(RecordError::NotAnObject)
    ));

    let mut data = Map::new();
    data.insert("expand".to_owned(), json!(["not", "an", "object"]));
    assert!(matches!(
        Record::from_json(collection.clone(), Value::Object(data)),
        Err(RecordError::InvalidExpand)
    ));

    assert!(matches!(
        Record::from_json_str(collection, "{not json"),
        Err(RecordError::Json(_))
    ));
}

#[test]
fn request_context_carries_request_metadata() {
    let actor = Actor::record("users", "u1");
    let context = RequestContext::new("POST", "/api/collections/posts/records")
        .with_context("batch")
        .with_header("X-Token", "abc")
        .with_body(json!({"title": "x"}))
        .with_actor(actor.clone());

    assert_eq!(context.method, "POST");
    assert_eq!(context.path, "/api/collections/posts/records");
    assert_eq!(context.context, "batch");
    assert_eq!(context.header("x-token"), Some("abc"));
    assert_eq!(context.header("X-TOKEN"), Some("abc"));
    assert_eq!(context.body.unwrap()["title"], json!("x"));
    assert_eq!(context.actor, Some(actor));

    let default = RequestContext::default();
    assert_eq!(default.method, "GET");
    assert_eq!(default.context, REQUEST_CONTEXT_DEFAULT);
    assert!(Actor::anonymous().is_anonymous());
    assert!(!Actor::superuser().is_anonymous());
}
