//! Client `?sort=` field resolution.
//!
//! Mirrors PocketBase v0.42.3 `tools/search/sort.go`:
//! `ParseSortFromString` splits the comma-separated expression and
//! `SortField.BuildExpr` asks the record field resolver for a plain column
//! identifier. Dotted relation paths therefore resolve to the joined table's
//! column plus the `LEFT JOIN`s that `RecordFieldResolver.UpdateQuery` would
//! append, and JSON fields resolve to the same `JSON_EXTRACT` expression as a
//! client `?filter=`. Bound-parameter macros (`@now`, `@request.*`) and unknown
//! fields are invalid sort fields.
//!
//! Hidden-field filtering and the joined-collection `listRule` gate are the
//! same as for client filters.

use ferrobase_filter::FilterError;
use ferrobase_schema::filter::FilterCompiler;
use ferrobase_schema::{Collection, Field};

fn collections() -> Vec<Collection> {
    let mut authors = Collection::new_base("sort_authors");
    authors.add_field(Field::text("name"));
    authors.add_field(Field::text("secret").with_hidden(true));
    authors.list_rule = Some(String::new());
    authors.prepare_for_save();

    let mut private_authors = Collection::new_base("sort_private_authors");
    private_authors.add_field(Field::text("name"));
    // `nil` listRule: superusers only.
    private_authors.prepare_for_save();

    let mut posts = Collection::new_base("sort_posts");
    posts.add_field(Field::text("title"));
    posts.add_field(Field::json("data"));
    posts.add_field(Field::select("labels", ["red", "green", "blue"], 3));
    posts.add_field(Field::relation("author", &authors.id, 1));
    posts.add_field(Field::relation("reviewers", &authors.id, 3));
    posts.add_field(Field::relation("private_author", &private_authors.id, 1));
    posts.prepare_for_save();

    let mut comments = Collection::new_base("sort_comments");
    comments.add_field(Field::text("text"));
    comments.add_field(Field::number("score"));
    comments.add_field(Field::relation("post", &posts.id, 1));
    comments.list_rule = Some(String::new());
    comments.prepare_for_save();

    vec![authors, private_authors, posts, comments]
}

fn compiler<'a>(collections: &'a [Collection], base: &'a Collection) -> FilterCompiler<'a> {
    FilterCompiler::new(collections, base).with_now("2026-01-02 03:04:05.000Z")
}

#[test]
fn plain_sort_fields_resolve_without_joins() {
    let collections = collections();
    let posts = &collections[2];

    let title = compiler(&collections, posts)
        .resolve_sort("title")
        .expect("plain sort field");
    assert_eq!(title.sql, "\"sort_posts\".\"title\"");
    assert!(title.joins.is_empty());
    assert!(!title.multi_value);
}

#[test]
fn multi_value_sort_paths_are_flagged_for_the_pagination_tiebreaker() {
    let collections = collections();
    let posts = &collections[2];

    // A single-valued forward relation produces exactly one joined row per
    // base record: the sort key is deterministic and no tiebreaker is needed.
    let author = compiler(&collections, posts)
        .resolve_sort("author.name")
        .expect("single-relation sort field");
    assert!(!author.multi_value);

    // A multiple forward relation, a back relation and a `:each` array
    // expansion all fan one base record out into several joined rows, so the
    // `DISTINCT` query picks an implementation-defined representative row.
    for name in [
        "reviewers.name",
        "reviewers.name:lower",
        "sort_comments_via_post.score",
        "labels:each",
    ] {
        let field = compiler(&collections, posts)
            .resolve_sort(name)
            .expect("multi-value sort field");
        assert!(field.multi_value, "{name} must be flagged as multi-value");
    }

    // A multi-select column without a join is ordered by its raw JSON text and
    // keeps Go's plain-column behavior.
    let labels = compiler(&collections, posts)
        .resolve_sort("labels")
        .expect("multi-select sort field");
    assert!(!labels.multi_value);
    assert!(labels.joins.is_empty());
}

#[test]
fn dotted_relation_sort_fields_resolve_with_left_joins() {
    let collections = collections();
    let posts = &collections[2];

    let author = compiler(&collections, posts)
        .resolve_sort("author.name")
        .expect("relation sort field");
    assert_eq!(author.sql, "\"sort_posts_author\".\"name\"");
    assert_eq!(author.joins.len(), 1);
    assert_eq!(author.joins[0].alias, "sort_posts_author");
    assert!(author.joins[0].table.contains("sort_authors"));
    assert!(author.joins[0].on.contains("\"sort_posts\".\"author\""));
    assert!(author.joins[0].params.is_empty());

    // A multi-value relation walks through `json_each`, like Go's resolver.
    let reviewers = compiler(&collections, posts)
        .resolve_sort("reviewers.name")
        .expect("multi-relation sort field");
    assert_eq!(reviewers.sql, "\"sort_posts_reviewers\".\"name\"");
    assert_eq!(reviewers.joins.len(), 2);
    assert!(reviewers.joins[0].table.starts_with("json_each("));
}

#[test]
fn multi_value_select_and_back_relation_sort_fields_resolve_like_go() {
    let collections = collections();
    let posts = &collections[2];

    // A multi-select is a plain JSON array column: Go orders by its raw text
    // and registers no join (`finalizeActivePropsProcessing` default branch).
    let labels = compiler(&collections, posts)
        .resolve_sort("labels")
        .expect("multi-select sort field");
    assert_eq!(labels.sql, "\"sort_posts\".\"labels\"");
    assert!(labels.joins.is_empty());

    // A back relation joins the referencing collection once. The extra
    // `DISTINCT` the list query adds for any join is what keeps each base
    // record on the page exactly once.
    let back = compiler(&collections, posts)
        .resolve_sort("sort_comments_via_post.score")
        .expect("back relation sort field");
    assert_eq!(back.sql, "\"sort_posts_sort_comments_via_post\".\"score\"");
    assert_eq!(back.joins.len(), 1);
    assert_eq!(back.joins[0].alias, "sort_posts_sort_comments_via_post");
    assert!(back.joins[0].table.contains("sort_comments"));
    assert!(
        back.joins[0]
            .on
            .contains("\"sort_posts_sort_comments_via_post\".\"post\""),
        "{}",
        back.joins[0].on
    );
    assert!(back.joins[0].on.contains("\"sort_posts\".\"id\""));
    assert!(back.joins[0].params.is_empty());
}

#[test]
fn json_sort_fields_resolve_with_json_extract_without_joins() {
    let collections = collections();
    let posts = &collections[2];

    let data = compiler(&collections, posts)
        .resolve_sort("data.x")
        .expect("json sort field");
    assert!(data.joins.is_empty());
    assert!(data.sql.contains("JSON_EXTRACT"), "{}", data.sql);
    assert!(data.sql.contains("\"sort_posts\".\"data\""), "{}", data.sql);
}

#[test]
fn hidden_sort_fields_and_restricted_joins_require_allow_hidden_fields() {
    let collections = collections();
    let posts = &collections[2];

    // Collection rules compile with hidden fields allowed.
    assert!(
        compiler(&collections, posts)
            .resolve_sort("author.secret")
            .is_ok()
    );

    let client = || compiler(&collections, posts).with_allow_hidden_fields(false);

    // Hidden leaf field.
    let error = client()
        .resolve_sort("author.secret")
        .expect_err("hidden sort field must be rejected");
    assert!(matches!(error, FilterError::NonFilterableField { .. }));

    // Joined collection without a listRule is treated like a hidden field.
    let error = client()
        .resolve_sort("private_author.name")
        .expect_err("nil listRule join must be rejected");
    assert!(matches!(error, FilterError::NonFilterableCollection { .. }));

    // JSON fields go through the same hidden check.
    let mut hidden_data = collections.clone();
    hidden_data[2].add_field(Field::json("secret_data").with_hidden(true));
    hidden_data[2].prepare_for_save();
    let error = compiler(&hidden_data, &hidden_data[2])
        .with_allow_hidden_fields(false)
        .resolve_sort("secret_data.x")
        .expect_err("hidden JSON sort field must be rejected");
    assert!(matches!(error, FilterError::NonFilterableField { .. }));
}

#[test]
fn parameterized_and_unknown_sort_fields_are_invalid() {
    let collections = collections();
    let posts = &collections[2];

    for name in [
        "@now",
        "@request.auth.id",
        "@collection.sort_authors.name",
        "unknown",
        "author.unknown",
        "",
    ] {
        assert!(
            compiler(&collections, posts).resolve_sort(name).is_err(),
            "{name} must not be a valid sort field"
        );
    }

    // `@random`/`@rowid` are handled by the caller before field resolution.
    assert!(
        compiler(&collections, posts)
            .resolve_sort("@random")
            .is_err()
    );
}
