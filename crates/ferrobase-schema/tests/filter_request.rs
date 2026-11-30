//! `@request.*` macro binding and hidden-field filtering.
//!
//! Expected behavior follows PocketBase v0.42.3
//! (`core/record_field_resolver.go`): static request fields resolve to `NULL`
//! when missing, `@request.body.*` reads the submitted data, and hidden fields
//! are only filterable when `allowHiddenFields` is enabled (the default for
//! collection rules) or by superusers (client filters opt out).

use std::collections::BTreeMap;

use ferrobase_filter::FilterError;
use ferrobase_schema::filter::{FilterAuth, FilterCompiler};
use ferrobase_schema::{Collection, Field};
use serde_json::json;

fn collections() -> Vec<Collection> {
    let mut authors = Collection::new_base("req_authors");
    authors.add_field(Field::text("name"));
    authors.add_field(Field::text("secret").with_hidden(true));
    // A defined list rule keeps the joined collection gate (`registerJoin`)
    // out of the hidden-field assertions below; the dedicated
    // `joined_collections_require_a_list_rule_for_client_filters` test clears
    // it to exercise that gate.
    authors.list_rule = Some(String::new());
    authors.prepare_for_save();

    let mut posts = Collection::new_base("req_posts");
    posts.add_field(Field::text("title"));
    posts.add_field(Field::text("secret").with_hidden(true));
    posts.add_field(Field::relation("author", &authors.id, 1));
    posts.add_field(Field::relation("reviewers", &authors.id, 3));
    posts.add_field(Field::relation("hidden_author", &authors.id, 1).with_hidden(true));
    posts.add_field(Field::json("data"));
    posts.prepare_for_save();

    vec![authors, posts]
}

fn compiler<'a>(collections: &'a [Collection], base: &'a Collection) -> FilterCompiler<'a> {
    FilterCompiler::new(collections, base).with_now("2026-01-02 03:04:05.000Z")
}

#[test]
fn request_macros_bind_method_headers_query_and_context() {
    let collections = collections();
    let base = &collections[1];
    let mut headers = BTreeMap::new();
    headers.insert("x_token".to_owned(), "let-me-in".to_owned());
    let mut query = BTreeMap::new();
    query.insert("token".to_owned(), "q1".to_owned());

    let compiled = compiler(&collections, base)
        .with_request(Some("GET"), headers, query)
        .compile(
            "@request.method = 'GET' && @request.headers.x_token = 'let-me-in' \
             && @request.query.token = 'q1' && @request.context = 'default'",
        )
        .expect("compile request macros");
    for expected in [
        json!("GET"),
        json!("let-me-in"),
        json!("q1"),
        json!("default"),
    ] {
        assert!(
            compiled.params.contains(&expected),
            "missing {expected} in {:?}",
            compiled.params
        );
    }

    // Missing static request keys resolve to `NULL` (not a compile error).
    let compiled = compiler(&collections, base)
        .compile("@request.headers.missing = '' && @request.query.missing = ''")
        .expect("missing request keys are NULL");
    // PocketBase renders both `NULL` and `''` operands as `'' = ''`, so two
    // missing keys compare equal without any bound parameter.
    assert_eq!(compiled.params, Vec::<serde_json::Value>::new());
    assert!(compiled.sql.contains("'' = ''"), "{}", compiled.sql);

    // An unbound method is `NULL` as well (`'' = 'GET'` after normalization).
    let compiled = compiler(&collections, base)
        .compile("@request.method = 'GET'")
        .expect("unbound method is NULL");
    assert_eq!(compiled.params, vec![json!("GET")], "{}", compiled.sql);
}

#[test]
fn request_body_macros_read_submitted_values() {
    let collections = collections();
    let base = &collections[1];
    let body = json!({
        "title": "Draft",
        "status": "approved",
        "data": {"nested": {"value": 7}},
        "tags": ["a", "b"],
    })
    .as_object()
    .cloned()
    .expect("object body");

    let compiled = compiler(&collections, base)
        .with_body(body)
        .compile(
            "@request.body.title = 'Draft' && @request.body.status = 'approved' \
             && @request.body.data.nested.value = 7",
        )
        .expect("compile body macros");
    for expected in [json!("Draft"), json!("approved"), json!(7)] {
        assert!(
            compiled.params.contains(&expected),
            "missing {expected} in {:?}",
            compiled.params
        );
    }

    // Arrays/objects are bound as their JSON text, missing keys as `NULL`.
    let compiled = compiler(&collections, base)
        .with_body(json!({"tags": ["a", "b"]}).as_object().cloned().unwrap())
        .compile("@request.body.tags ~ 'a' && @request.body.missing = 'x'")
        .expect("compile container body values");
    assert!(
        compiled.params.contains(&json!("[\"a\",\"b\"]")),
        "{:?}",
        compiled.params
    );
    assert!(
        compiled.params.contains(&json!("x")),
        "{:?}",
        compiled.params
    );

    // No bound body behaves like a missing key.
    let compiled = compiler(&collections, base)
        .compile("@request.body.title = 'Draft'")
        .expect("unbound body is NULL");
    assert_eq!(compiled.params, vec![json!("Draft")], "{}", compiled.sql);
}

#[test]
fn request_body_relation_paths_join_the_referenced_collection() {
    let collections = collections();
    let base = &collections[1];
    let body = |value: serde_json::Value| value.as_object().cloned().expect("object body");

    // `@request.body.author.name` joins the authors collection against the
    // submitted relation id (Go's `processRequestBodyRelationField`).
    let compiled = compiler(&collections, base)
        .with_body(body(json!({"author": "author000000001"})))
        .compile("@request.body.author.name = 'Alice'")
        .expect("compile body relation macro");
    assert!(compiled.sql.contains("req_authors"), "{}", compiled.sql);
    assert!(
        compiled.params.contains(&json!("author000000001")),
        "{:?}",
        compiled.params
    );
    assert!(
        compiled.params.contains(&json!("Alice")),
        "{:?}",
        compiled.params
    );

    // Multiple values are de-duplicated and empty ids dropped, like Go's
    // `list.ToUniqueStringSlice` + `NonzeroUniques`; the join ON parameters are
    // repeated for the EXISTS/NOT EXISTS pair.
    let compiled = compiler(&collections, base)
        .with_body(body(json!({"reviewers": ["a1", "a2", "a1", ""]})))
        .compile("@request.body.reviewers.name = 'Alice'")
        .expect("compile multi-value body relation macro");
    assert_eq!(
        compiled
            .params
            .iter()
            .filter(|value| **value == json!("a1"))
            .count(),
        2,
        "{:?}",
        compiled.params
    );
    assert!(
        compiled.params.contains(&json!("a2")),
        "{:?}",
        compiled.params
    );
    assert!(
        !compiled.params.contains(&json!("")),
        "{:?}",
        compiled.params
    );

    // A JSON encoded array in a multipart string is decoded as well.
    let compiled = compiler(&collections, base)
        .with_body(body(json!({"author": "[\"a1\",\"a2\"]"})))
        .compile("@request.body.author.name = 'Alice'")
        .expect("compile JSON encoded body relation ids");
    for expected in [json!("a1"), json!("a2")] {
        assert!(compiled.params.contains(&expected), "{:?}", compiled.params);
    }

    // A missing relation value resolves to NULL and adds no join.
    let compiled = compiler(&collections, base)
        .with_body(body(json!({"title": "no relation"})))
        .compile("@request.body.author.name = 'Alice'")
        .expect("missing body relation is NULL");
    assert!(!compiled.sql.contains("req_authors"), "{}", compiled.sql);
    assert_eq!(compiled.params, vec![json!("Alice")], "{}", compiled.sql);
}

#[test]
fn hidden_fields_are_rejected_only_when_disallowed() {
    let collections = collections();
    let base = &collections[1];

    // Collection rules compile with hidden fields allowed.
    compiler(&collections, base)
        .compile("secret = 'x'")
        .expect("rules may filter hidden fields");

    let error = compiler(&collections, base)
        .with_allow_hidden_fields(false)
        .compile("secret = 'x'")
        .expect_err("client filter must reject hidden fields");
    assert!(
        error.to_string().contains("non-filterable field `secret`"),
        "{error}"
    );

    // Hidden intermediate relation fields and hidden relation targets are
    // rejected too, matching Go's runner checks.
    let error = compiler(&collections, base)
        .with_allow_hidden_fields(false)
        .compile("hidden_author.name = 'Alice'")
        .expect_err("hidden relation field must be rejected");
    assert!(error.to_string().contains("hidden_author"), "{error}");

    let error = compiler(&collections, base)
        .with_allow_hidden_fields(false)
        .compile("author.secret = 'x'")
        .expect_err("hidden relation leaf must be rejected");
    assert!(error.to_string().contains("secret"), "{error}");

    // `@request.auth.*` fields go through the same hidden check.
    let auth = FilterAuth {
        collection_id: collections[0].id.clone(),
        record_id: "au_1".to_owned(),
    };
    let compiled = compiler(&collections, base)
        .with_auth(Some(auth.clone()))
        .compile("@request.auth.name = 'Alice'")
        .expect("auth fields are filterable");
    assert!(
        compiled.params.contains(&json!("Alice")),
        "{:?}",
        compiled.params
    );

    let error = compiler(&collections, base)
        .with_auth(Some(auth))
        .with_allow_hidden_fields(false)
        .compile("@request.auth.secret = 'x'")
        .expect_err("hidden auth fields must be rejected");
    assert!(error.to_string().contains("secret"), "{error}");
}

#[test]
fn joined_collections_require_a_list_rule_for_client_filters() {
    let mut collections = collections();
    // `req_authors` is superusers-only again: Go's `registerJoin` requires a
    // non-nil `listRule` whenever `allowHiddenFields` is disabled.
    collections[0].list_rule = None;
    let posts = &collections[1];

    // Collection rules (allowHiddenFields = true) may traverse it.
    compiler(&collections, posts)
        .compile("author.name = 'Alice'")
        .expect("collection rules may traverse restricted collections");

    let error = compiler(&collections, posts)
        .with_allow_hidden_fields(false)
        .compile("author.name = 'Alice'")
        .expect_err("client filters may not join a nil listRule collection");
    assert!(
        matches!(&error, FilterError::NonFilterableCollection { name } if name == "req_authors"),
        "{error}"
    );
    assert!(error.to_string().contains("allowHiddenFields"), "{error}");

    // Back relations are gated identically: `req_posts_via_author` joins the
    // posts collection, which has no list rule in this fixture.
    let error = compiler(&collections, &collections[0])
        .with_allow_hidden_fields(false)
        .compile("req_posts_via_author.title = 'x'")
        .expect_err("back relations must be gated too");
    assert!(
        matches!(&error, FilterError::NonFilterableCollection { name } if name == "req_posts"),
        "{error}"
    );

    // `@collection.*` joins go through the same gate.
    let error = compiler(&collections, &collections[1])
        .with_allow_hidden_fields(false)
        .compile("@collection.req_authors.name = 'Alice'")
        .expect_err("@collection joins must be gated too");
    assert!(
        matches!(&error, FilterError::NonFilterableCollection { name } if name == "req_authors"),
        "{error}"
    );

    // A non-nil list rule (even an empty one) satisfies the gate.
    collections[0].list_rule = Some(String::new());
    compiler(&collections, &collections[1])
        .with_allow_hidden_fields(false)
        .compile("author.name = 'Alice'")
        .expect("a defined list rule permits the join");
}
