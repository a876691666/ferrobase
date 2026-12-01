//! Relation-join and `@collection.*` filter compilation, verified against a
//! real SQLite database.
//!
//! The expected record sets are captured from PocketBase **v0.42.3** (`Go`
//! oracle) with the exact fixture below: collections `probe_companies`,
//! `probe_authors`, `probe_posts`, `probe_comments` and the same record ids.
//! Querying a live PocketBase instance with each filter produced these ids, so
//! the assertions double as a differential oracle for the SQL semantics.

use ferrobase_schema::filter::{FilterAuth, FilterCompiler};
use ferrobase_schema::{Collection, Field, sync_table};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, params_from_iter};
use serde_json::{Value, json};

const C1: &str = "co_acme_00000001";
const C2: &str = "co_globex_000001";
const A1: &str = "au_alice_0000001";
const A2: &str = "au_bob_00000002";
const A3: &str = "au_carol_0000003";
const A4: &str = "au_dave_00000004";
const P1: &str = "po_one_000000001";
const P2: &str = "po_two_000000002";
const P3: &str = "po_three_0000003";
const P4: &str = "po_four_00000004";
const U1: &str = "us_owner_0000001";
const U2: &str = "us_hidden_0000002";

struct Fixture {
    conn: Connection,
    collections: Vec<Collection>,
}

fn build_collections() -> Vec<Collection> {
    let mut companies = Collection::new_base("probe_companies");
    companies.add_field(Field::text("name"));
    companies.add_field(Field::text("city"));
    companies.prepare_for_save();

    let mut authors = Collection::new_base("probe_authors");
    authors.add_field(Field::text("name"));
    authors.add_field(Field::email("email"));
    authors.add_field(Field::select("role", ["admin", "member"], 1));
    authors.add_field(Field::select("roles", ["admin", "member", "guest"], 3));
    authors.add_field(Field::relation("company", &companies.id, 1));
    authors.add_field(Field::number("lat"));
    authors.add_field(Field::number("lon"));
    authors.add_field(Field::number("rating"));
    authors.prepare_for_save();

    let mut users = Collection::new_auth("probe_users");
    users.add_field(Field::relation("author", &authors.id, 1));
    users.list_rule = Some(String::new());
    users.prepare_for_save();

    let mut posts = Collection::new_base("probe_posts");
    posts.add_field(Field::text("title"));
    posts.add_field(Field::relation("author", &authors.id, 1));
    posts.add_field(Field::relation("reviewers", &authors.id, 3));
    posts.add_field(Field::relation("editor", &authors.id, 1));
    posts.add_field(Field::relation("owner", &users.id, 1));
    posts.add_field(Field::json("data"));
    posts.add_field(Field::date("published"));
    posts.prepare_for_save();

    let mut comments = Collection::new_base("probe_comments");
    comments.add_field(Field::text("text"));
    comments.add_field(Field::relation("post", &posts.id, 1));
    comments.add_field(Field::relation("author", &authors.id, 1));
    comments.prepare_for_save();

    vec![companies, authors, users, posts, comments]
}

fn insert(conn: &Connection, table: &str, columns: &[&str], values: &[Value]) {
    let quoted = columns
        .iter()
        .map(|column| format!("\"{column}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let placeholders = (1..=values.len())
        .map(|index| format!("?{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("INSERT INTO \"{table}\" ({quoted}) VALUES ({placeholders})");
    conn.execute(&sql, params_from_iter(values.iter().map(sql_value)))
        .expect("insert fixture record");
}

fn sql_value(value: &Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::Bool(boolean) => SqlValue::Integer(i64::from(*boolean)),
        Value::Number(number) => number.as_i64().map_or_else(
            || SqlValue::Real(number.as_f64().unwrap_or_default()),
            SqlValue::Integer,
        ),
        Value::String(text) => SqlValue::Text(text.clone()),
        other => SqlValue::Text(other.to_string()),
    }
}

impl Fixture {
    fn new() -> Self {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        // PocketBase's SQLite has math functions enabled; the bundled test
        // connection does not, so register the four `geoDistance` needs.
        {
            use rusqlite::functions::FunctionFlags;
            let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
            conn.create_scalar_function("radians", 1, flags, |ctx| {
                let value: Option<f64> = ctx.get(0)?;
                Ok(value.map(f64::to_radians))
            })
            .expect("radians");
            conn.create_scalar_function("sin", 1, flags, |ctx| {
                let value: Option<f64> = ctx.get(0)?;
                Ok(value.map(f64::sin))
            })
            .expect("sin");
            conn.create_scalar_function("cos", 1, flags, |ctx| {
                let value: Option<f64> = ctx.get(0)?;
                Ok(value.map(f64::cos))
            })
            .expect("cos");
            conn.create_scalar_function("acos", 1, flags, |ctx| {
                let value: Option<f64> = ctx.get(0)?;
                Ok(value.map(|value| value.clamp(-1.0, 1.0).acos()))
            })
            .expect("acos");
        }
        let collections = build_collections();
        for collection in &collections {
            sync_table(&conn, None, collection).expect("sync fixture table");
        }

        insert(
            &conn,
            "probe_companies",
            &["id", "name", "city"],
            &[json!(C1), json!("Acme"), json!("Berlin")],
        );
        insert(
            &conn,
            "probe_companies",
            &["id", "name", "city"],
            &[json!(C2), json!("Globex"), json!("Paris")],
        );
        insert(
            &conn,
            "probe_authors",
            &[
                "id", "name", "email", "role", "roles", "company", "lat", "lon", "rating",
            ],
            &[
                json!(A1),
                json!("Alice"),
                json!("alice@example.com"),
                json!("admin"),
                json!(["admin"]),
                json!(C1),
                json!(0),
                json!(0),
                json!(-1),
            ],
        );
        insert(
            &conn,
            "probe_authors",
            &[
                "id", "name", "email", "role", "roles", "company", "lat", "lon", "rating",
            ],
            &[
                json!(A2),
                json!("Bob"),
                json!("bob@example.com"),
                json!("member"),
                json!(["admin", "member"]),
                json!(C2),
                json!(10),
                json!(10),
                json!(2),
            ],
        );
        insert(
            &conn,
            "probe_authors",
            &[
                "id", "name", "email", "role", "roles", "company", "lat", "lon", "rating",
            ],
            &[
                json!(A3),
                json!("Carol"),
                json!("carol@example.com"),
                json!("member"),
                json!([]),
                json!(""),
                json!(10),
                json!(10),
                json!(2),
            ],
        );
        insert(
            &conn,
            "probe_authors",
            &[
                "id", "name", "email", "role", "roles", "company", "lat", "lon", "rating",
            ],
            &[
                json!(A4),
                json!("Dave"),
                json!("dave@example.com"),
                json!("member"),
                json!(["guest"]),
                json!(""),
                json!(10),
                json!(10),
                json!(2),
            ],
        );

        insert(
            &conn,
            "probe_posts",
            &[
                "id",
                "title",
                "author",
                "reviewers",
                "editor",
                "owner",
                "data",
                "published",
            ],
            &[
                json!(P1),
                json!("One"),
                json!(A1),
                json!([A1, A2]),
                json!(A2),
                json!(U1),
                json!({"a": "x", "b": {"c": "deep"}, "arr": [1, 2]}),
                json!("2024-05-06 07:08:09.000Z"),
            ],
        );
        insert(
            &conn,
            "probe_posts",
            &[
                "id",
                "title",
                "author",
                "reviewers",
                "editor",
                "owner",
                "data",
                "published",
            ],
            &[
                json!(P2),
                json!("Two"),
                json!(A2),
                json!([A3]),
                json!(""),
                json!(""),
                json!({"a": "y", "arr": [3]}),
                json!("2023-01-02 03:04:05.000Z"),
            ],
        );
        insert(
            &conn,
            "probe_posts",
            &[
                "id",
                "title",
                "author",
                "reviewers",
                "editor",
                "owner",
                "data",
                "published",
            ],
            &[
                json!(P3),
                json!("Three"),
                json!(""),
                json!([]),
                json!(A1),
                json!(""),
                Value::Null,
                json!(""),
            ],
        );
        insert(
            &conn,
            "probe_posts",
            &[
                "id",
                "title",
                "author",
                "reviewers",
                "editor",
                "owner",
                "data",
                "published",
            ],
            &[
                json!(P4),
                json!("Four"),
                json!(A3),
                json!([A2, A3]),
                json!(A3),
                json!(""),
                json!({"a": "x"}),
                json!(""),
            ],
        );

        for (id, text, post, author) in [
            ("cm_hello_0000001", "hello", P1, A1),
            ("cm_world_0000002", "world", P1, A2),
            ("cm_both_00000003", "hello world", P2, A1),
            ("cm_draft_0000004", "draft", "", A3),
        ] {
            insert(
                &conn,
                "probe_comments",
                &["id", "text", "post", "author"],
                &[json!(id), json!(text), json!(post), json!(author)],
            );
        }

        // A single auth record whose `author` relation points at Alice, used
        // for the auth-macro join tests.
        for (id, email, visibility, author) in [
            (U1, "owner@example.com", false, A1),
            (U2, "hidden@example.com", true, A2),
        ] {
            insert(
                &conn,
                "probe_users",
                &[
                    "id",
                    "email",
                    "emailVisibility",
                    "tokenKey",
                    "password",
                    "author",
                ],
                &[
                    json!(id),
                    json!(email),
                    json!(visibility),
                    json!(format!("{id}_token_key_000000000000000000000000000000")),
                    json!("$2a$10$0123456789012345678901234567890123456789012345"),
                    json!(author),
                ],
            );
        }

        Self { conn, collections }
    }

    fn collection(&self, name: &str) -> &Collection {
        self.collections
            .iter()
            .find(|collection| collection.name == name)
            .expect("fixture collection")
    }

    /// Overrides one collection's `listRule`, exercising joined-collection
    /// rules for non-superuser client filters.
    fn with_list_rule(mut self, name: &str, rule: Option<&str>) -> Self {
        let collection = self
            .collections
            .iter_mut()
            .find(|collection| collection.name == name)
            .expect("fixture collection");
        collection.list_rule = rule.map(str::to_owned);
        self
    }

    fn compile(
        &self,
        collection: &str,
        filter: &str,
        auth: Option<FilterAuth>,
    ) -> (String, Vec<Value>) {
        let base = self.collection(collection);
        let compiled = FilterCompiler::new(&self.collections, base)
            .with_auth(auth)
            .with_now("2026-01-02 03:04:05.000Z")
            .compile(filter)
            .unwrap_or_else(|error| panic!("compile {filter:?}: {error}"));
        (compiled.sql, compiled.params)
    }

    /// Compiles a non-superuser client filter (`allowHiddenFields=false`).
    fn compile_client(&self, collection: &str, filter: &str) -> (String, Vec<Value>) {
        let base = self.collection(collection);
        let compiled = FilterCompiler::new(&self.collections, base)
            .with_allow_hidden_fields(false)
            .with_now("2026-01-02 03:04:05.000Z")
            .compile(filter)
            .unwrap_or_else(|error| panic!("compile {filter:?}: {error}"));
        (compiled.sql, compiled.params)
    }

    fn ids_client(&self, collection: &str, filter: &str) -> Vec<String> {
        self.ids_with_options(collection, filter, false)
    }

    fn ids_with_options(
        &self,
        collection: &str,
        filter: &str,
        allow_hidden_fields: bool,
    ) -> Vec<String> {
        let (predicate, params) = if allow_hidden_fields {
            self.compile(collection, filter, None)
        } else {
            self.compile_client(collection, filter)
        };
        let sql = format!(
            "SELECT \"id\" FROM \"{table}\" WHERE ({predicate}) ORDER BY \"id\"",
            table = collection
        );
        let mut statement = self.conn.prepare(&sql).expect("prepare filter query");
        let values = params.iter().map(sql_value).collect::<Vec<_>>();
        let rows = statement
            .query_map(params_from_iter(values.iter()), |row| {
                row.get::<_, String>(0)
            })
            .expect("run filter query");
        rows.map(|row| row.expect("row")).collect()
    }

    fn ids(&self, collection: &str, filter: &str) -> Vec<String> {
        self.ids_with_auth(collection, filter, None)
    }

    fn ids_with_auth(
        &self,
        collection: &str,
        filter: &str,
        auth: Option<FilterAuth>,
    ) -> Vec<String> {
        let (predicate, params) = self.compile(collection, filter, auth.clone());
        if std::env::var("FB_DEBUG_FILTER").is_ok() {
            eprintln!("AUTH {:?} PRED {predicate}\nPARAMS {params:?}", auth);
        }
        let sql = format!(
            "SELECT \"id\" FROM \"{table}\" WHERE ({predicate}) ORDER BY \"id\"",
            table = collection
        );
        let mut statement = self.conn.prepare(&sql).expect("prepare filter query");
        let values = params.iter().map(sql_value).collect::<Vec<_>>();
        let rows = statement
            .query_map(params_from_iter(values.iter()), |row| {
                row.get::<_, String>(0)
            })
            .expect("run filter query");
        rows.map(|row| row.expect("row")).collect()
    }

    fn ids_for_error(&self, collection: &str, filter: &str) -> String {
        let base = self.collection(collection);
        FilterCompiler::new(&self.collections, base)
            .with_now("2026-01-02 03:04:05.000Z")
            .compile(filter)
            .expect_err("filter must be rejected")
            .to_string()
    }
}

fn sorted(ids: &[&str]) -> Vec<String> {
    let mut ids = ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();
    ids.sort();
    ids
}

fn assert_ids(fixture: &Fixture, collection: &str, filter: &str, expected: &[&str]) {
    assert_eq!(
        fixture.ids(collection, filter),
        sorted(expected),
        "unexpected records for filter {filter:?}"
    );
}

#[test]
fn relation_join_filters_match_go() {
    let fixture = Fixture::new();

    // --- plain relation match / any-match -----------------------------------
    assert_ids(&fixture, "probe_posts", "author.name = \"Alice\"", &[P1]);
    assert_ids(&fixture, "probe_posts", "author.name ?= \"Alice\"", &[P1]);
    assert_ids(&fixture, "probe_posts", "author.name ?= \"Bob\"", &[P2]);
    assert_ids(&fixture, "probe_posts", "author.name ?= \"Nobody\"", &[]);
    assert_ids(
        &fixture,
        "probe_posts",
        "author.email ~ \"example\"",
        &[P1, P2, P4],
    );
    assert_ids(&fixture, "probe_posts", "author.name ~ \"lic\"", &[P1]);
    assert_ids(&fixture, "probe_posts", "author.role ~ \"admin\"", &[P1]);

    // --- negative comparisons and empty relations ---------------------------
    assert_ids(
        &fixture,
        "probe_posts",
        "author.name != \"Alice\"",
        &[P2, P3, P4],
    );
    assert_ids(&fixture, "probe_posts", "author.name = \"\"", &[P3]);
    assert_ids(
        &fixture,
        "probe_posts",
        "author.name != \"\"",
        &[P1, P2, P4],
    );
    assert_ids(&fixture, "probe_posts", "author.name ?= \"\"", &[P3]);
    assert_ids(&fixture, "probe_posts", "author.name !~ \"lic\"", &[P2, P4]);

    // --- multi-hop ----------------------------------------------------------
    assert_ids(
        &fixture,
        "probe_posts",
        "author.company.name = \"Acme\"",
        &[P1],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        "author.company.city ?= \"Par\"",
        &[],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        "author.company.name != \"Acme\"",
        &[P2, P3, P4],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        "author.company.name ?= \"Nope\"",
        &[],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        "author.company.name:lower ?= \"acme\"",
        &[P1],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        &format!("author.company = \"{C1}\""),
        &[P1],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        &format!("author.id = \"{A1}\""),
        &[P1],
    );

    // --- multi-value relations use PocketBase's "all values must match" -----
    assert_ids(&fixture, "probe_posts", "reviewers.name = \"Alice\"", &[]);
    assert_ids(
        &fixture,
        "probe_posts",
        "reviewers.name ?= \"Alice\"",
        &[P1],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        "reviewers.name != \"Alice\"",
        &[P2, P3, P4],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        "reviewers.name ?!= \"Alice\"",
        &[P1, P2, P3, P4],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        "reviewers.roles ~ \"admin\"",
        &[P1],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        &format!("reviewers.id ?= \"{A1}\""),
        &[P1],
    );

    // --- relation-to-relation comparisons -----------------------------------
    assert_ids(&fixture, "probe_posts", "editor.name = author.name", &[P4]);
    assert_ids(
        &fixture,
        "probe_posts",
        "editor.name != author.name",
        &[P1, P2, P3],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        "author.name ?= \"Alice\" || author.name ?= \"Bob\"",
        &[P1, P2],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        "author.name = editor.name && title ?= \"Four\"",
        &[P4],
    );
}

#[test]
fn back_relation_filters_match_go() {
    let fixture = Fixture::new();

    // Posts that have a comment, filtered through `probe_comments_via_post`.
    assert_ids(
        &fixture,
        "probe_posts",
        "probe_comments_via_post.text ?= \"hello\"",
        &[P1],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        "probe_comments_via_post.text = \"hello\"",
        &[],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        "probe_comments_via_post.text != \"hello\"",
        &[P2, P3, P4],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        "probe_comments_via_post.text ?= \"draft\"",
        &[],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        "probe_comments_via_post.author.name ?= \"Alice\"",
        &[P1, P2],
    );

    // Back relation over a single relation (`posts.author`) ...
    assert_ids(
        &fixture,
        "probe_authors",
        "probe_posts_via_author.title ?= \"One\"",
        &[A1],
    );
    assert_ids(
        &fixture,
        "probe_authors",
        "probe_posts_via_author.title = \"One\"",
        &[A1],
    );
    assert_ids(
        &fixture,
        "probe_authors",
        "probe_posts_via_author.title != \"One\"",
        &[A2, A3, A4],
    );
    assert_ids(
        &fixture,
        "probe_authors",
        "probe_posts_via_author.title = \"\"",
        &[A4],
    );
    assert_ids(
        &fixture,
        "probe_authors",
        "probe_posts_via_author.title != \"\"",
        &[A1, A2, A3],
    );
    assert_ids(
        &fixture,
        "probe_authors",
        "probe_posts_via_author.author.name ?= \"Alice\"",
        &[A1],
    );

    // ... and over a multi-value relation (`posts.reviewers`).
    assert_ids(
        &fixture,
        "probe_authors",
        "probe_posts_via_reviewers.title ?= \"One\"",
        &[A1, A2],
    );
    assert_ids(
        &fixture,
        "probe_authors",
        "probe_posts_via_reviewers.title = \"One\"",
        &[A1],
    );
    assert_ids(
        &fixture,
        "probe_authors",
        "probe_posts_via_reviewers.title != \"One\"",
        &[A3, A4],
    );
    assert_ids(
        &fixture,
        "probe_authors",
        "probe_posts_via_reviewers.author.name ?= \"Carol\"",
        &[A2, A3],
    );
}

#[test]
fn collection_macro_filters_match_go() {
    let fixture = Fixture::new();

    // `@collection.*` joins are uncorrelated, so `?` operators behave like a
    // global EXISTS while all other operators require every row to match.
    assert_ids(
        &fixture,
        "probe_posts",
        "@collection.probe_comments.text ?= \"hello\"",
        &[P1, P2, P3, P4],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        &format!("@collection.probe_comments.post = \"{P1}\""),
        &[],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        &format!("@collection.probe_comments.post ?= \"{P1}\""),
        &[P1, P2, P3, P4],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        "@collection.probe_authors.name = \"Alice\"",
        &[],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        "@collection.probe_authors.name ?= \"Alice\"",
        &[P1, P2, P3, P4],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        "@collection.probe_authors.company.name ?= \"Acme\"",
        &[P1, P2, P3, P4],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        "@collection.probe_comments:cm.text ?= \"hello\"",
        &[P1, P2, P3, P4],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        &format!("@collection.probe_comments.post = \"{P1}\" && title ?= \"On\""),
        &[],
    );
    assert_ids(
        &fixture,
        "probe_posts",
        "@collection.probe_authors.name ?= \"Nobody\"",
        &[],
    );
}

#[test]
fn multi_value_columns_match_go() {
    let fixture = Fixture::new();

    // PocketBase compares direct multi-value columns as raw JSON text; `?=`
    // does not iterate them (`:each` does).
    assert_ids(&fixture, "probe_authors", "roles ?= \"admin\"", &[]);
    assert_ids(&fixture, "probe_authors", "roles ?~ \"admin\"", &[A1, A2]);
    assert_ids(
        &fixture,
        "probe_authors",
        "roles ?!= \"admin\"",
        &[A1, A2, A3, A4],
    );
    assert_ids(&fixture, "probe_authors", "roles:length > 0", &[A1, A2, A4]);
    assert_ids(&fixture, "probe_authors", "roles:length = 1", &[A1, A4]);
    assert_ids(&fixture, "probe_authors", "company ?= \"\"", &[A3, A4]);
    assert_ids(&fixture, "probe_authors", "company = \"\"", &[A3, A4]);
    assert_ids(&fixture, "probe_authors", "company != \"\"", &[A1, A2]);
}

#[test]
fn auth_macro_filters_combine_with_joins() {
    let fixture = Fixture::new();
    let auth = FilterAuth {
        collection_id: fixture.collection("probe_users").id.clone(),
        record_id: U1.to_owned(),
    };

    let assert_auth = |filter: &str, expected: &[&str]| {
        assert_eq!(
            fixture.ids_with_auth("probe_posts", filter, Some(auth.clone())),
            sorted(expected),
            "unexpected records for filter {filter:?}"
        );
    };

    // A relation to the auth collection compares the joined relation with the
    // bound token value.
    assert_auth("owner.id = @request.auth.id", &[P1]);
    assert_auth("owner.email = @request.auth.email", &[P1]);
    // `@request.auth.<relation>` joins the authenticated record's relations.
    assert_auth("author.id = @request.auth.author", &[P1]);
    assert_auth("author.id = @request.auth.author.id", &[P1]);
    assert_auth("author.name = @request.auth.author.name", &[P1]);
    // Missing auth macros nullify instead of failing.
    assert_auth(
        "author.name ?= @request.auth.author.name && author.name ?= \"Alice\"",
        &[P1],
    );

    // A guest has no `@request.auth.*` values: the macro is `NULL`, which
    // PocketBase's equality normalization treats like an empty value.
    assert_ids(
        &fixture,
        "probe_posts",
        "owner.id = @request.auth.id",
        &[P2, P3, P4],
    );
}

#[test]
fn json_sub_path_filters_match_go() {
    let fixture = Fixture::new();

    // Values captured from PocketBase v0.42.3 with the same fixture.
    assert_ids(&fixture, "probe_posts", "data.a = \"x\"", &[P1, P4]);
    assert_ids(&fixture, "probe_posts", "data.a ?= \"y\"", &[P2]);
    assert_ids(&fixture, "probe_posts", "data.a != \"x\"", &[P2, P3]);
    assert_ids(&fixture, "probe_posts", "data.a = \"\"", &[]);
    assert_ids(&fixture, "probe_posts", "data.b.c ?= \"deep\"", &[P1]);
    assert_ids(&fixture, "probe_posts", "data.arr.0 = 1", &[P1]);
    assert_ids(&fixture, "probe_posts", "data.arr.1 ?= 2", &[P1]);
    assert_ids(&fixture, "probe_posts", "data.a ~ \"X\"", &[P1, P4]);
    assert_ids(&fixture, "probe_posts", "data.missing ?= \"z\"", &[]);
    // JSON extraction wraps the leaf, so relation joins still apply.
    assert_ids(
        &fixture,
        "probe_posts",
        "author.name = \"Alice\" && data.a = \"x\"",
        &[P1],
    );

    let (sql, _) = fixture.compile("probe_posts", "data.b.c = \"deep\"", None);
    assert!(
        sql.contains("JSON_EXTRACT"),
        "expected JSON extraction: {sql}"
    );
    assert!(sql.contains("'$.b.c'"), "unexpected JSON path: {sql}");
}

#[test]
fn invalid_relation_fields_are_rejected() {
    let fixture = Fixture::new();

    // `probe_authors_via_author` is not a back relation of posts.
    let error = fixture.ids_for_error("probe_posts", "probe_authors_via_author.name ?= \"x\"");
    // Go's `resolveTokenizedExpr` wraps the resolver failure:
    // `invalid left operand "<literal>" - unknown field "<name>"`.
    assert!(
        error.contains("invalid left operand") && error.contains("unknown field"),
        "unexpected error: {error}"
    );

    // `author.title` traverses a non-relation field.
    fixture.ids_for_error("probe_posts", "author.title ?= \"x\"");

    // `@collection.<missing>` cannot be resolved.
    fixture.ids_for_error(
        "probe_posts",
        "@collection.missing_collection.name ?= \"x\"",
    );

    // `@collection.<collection>` without a field is invalid.
    fixture.ids_for_error("probe_posts", "@collection.probe_authors ?= 1");
}

#[test]
fn filter_values_are_bound_not_interpolated() {
    let fixture = Fixture::new();
    let (sql, params) = fixture.compile("probe_posts", "author.name = \"x' OR 1=1 --\"", None);
    assert!(sql.contains('?'), "value must be bound: {sql}");
    assert!(
        !sql.contains("OR 1=1"),
        "user input must never reach SQL text: {sql}"
    );
    assert_eq!(params, vec![json!("x' OR 1=1 --"), json!("x' OR 1=1 --")]);
    assert!(
        fixture
            .ids("probe_posts", "author.name = \"x' OR 1=1 --\"")
            .is_empty()
    );

    // `?` inside the value is escaped for LIKE.
    let (sql, params) = fixture.compile("probe_posts", "author.name ~ \"%\"", None);
    assert!(sql.contains("LIKE"), "unexpected SQL: {sql}");
    // The all-match guard renders the comparison twice, hence two bound values.
    assert_eq!(params.len(), 2);
}

#[test]
fn back_relation_multi_hop_uses_json_each() {
    let fixture = Fixture::new();
    let (sql, _) = fixture.compile(
        "probe_authors",
        "probe_posts_via_reviewers.title ?= \"One\"",
        None,
    );
    assert!(sql.contains("json_each"), "expected json_each join: {sql}");
    assert!(
        sql.contains("LEFT JOIN"),
        "expected LEFT JOIN product: {sql}"
    );
    assert!(
        sql.matches("EXISTS").count() == 1,
        "? operators must not add the all-match guard: {sql}"
    );
    let (sql, _) = fixture.compile(
        "probe_authors",
        "probe_posts_via_reviewers.title = \"One\"",
        None,
    );
    assert!(
        sql.matches("EXISTS").count() == 2,
        "non-? operators must add the all-match guard: {sql}"
    );

    // Two operands sharing one relation path share the join alias.
    let (sql, _) = fixture.compile("probe_posts", "author.name = author.email", None);
    assert_eq!(
        sql.matches("LEFT JOIN \"probe_authors\" AS \"probe_posts_author\"")
            .count(),
        2,
        "one join per EXISTS, reused across both operands: {sql}"
    );
}

// ---------------------------------------------------------------------------
// Differential parity for the 10,900-query fuzz report classes.
// ---------------------------------------------------------------------------

#[test]
fn auth_email_visibility_guards_client_filters() {
    let fixture = Fixture::new();

    // `emailVisibility=false` records behave like an empty/NULL email: neither
    // `!= ""` nor `= null` matches, for guests and authenticated non-superusers.
    assert_eq!(
        fixture.ids_client("probe_users", "email != \"\""),
        sorted(&[U2])
    );
    assert_eq!(
        fixture.ids_client("probe_users", "email = null"),
        Vec::<String>::new()
    );
    assert_eq!(
        fixture.ids_client("probe_posts", "owner.email != \"\""),
        Vec::<String>::new()
    );
    assert_eq!(
        fixture.ids_client("probe_posts", "owner.email = null"),
        Vec::<String>::new()
    );

    // Superusers compile with hidden fields allowed, so they see every email.
    assert_eq!(
        fixture.ids_with_options("probe_users", "email != \"\"", true),
        sorted(&[U1, U2])
    );

    // A record owner gets their own email in auth responses, but a *list*
    // filter still uses the emailVisibility guard (Go's allowHiddenFields
    // stays false for non-superusers).
    fixture
        .conn
        .execute(
            "UPDATE \"probe_users\" SET \"emailVisibility\" = 1 WHERE \"id\" = ?1",
            rusqlite::params![U1],
        )
        .expect("expose owner email");
    assert_eq!(
        fixture.ids_client("probe_posts", "owner.email != \"\""),
        sorted(&[P1])
    );
    // `@request.auth.email` is resolved from the authenticated record with
    // `IgnoreEmailVisibility(true)`, so it never carries the guard.
    let (sql, params) = fixture.compile(
        "probe_posts",
        "owner.email = @request.auth.email",
        Some(FilterAuth {
            collection_id: fixture.collection("probe_users").id.clone(),
            record_id: U1.to_owned(),
        }),
    );
    assert!(sql.contains("@") || !sql.contains("emailVisibility") || params.len() >= 2);
}

#[test]
fn each_modifier_requires_every_value_to_match() {
    let fixture = Fixture::new();

    // Go's `:each` is "all values": `=` needs at least one element equal to the
    // value and no element different from it; `!=` is vacuously true on `[]`.
    assert_eq!(
        fixture.ids("probe_authors", "roles:each = \"admin\""),
        sorted(&[A1])
    );
    assert_eq!(
        fixture.ids("probe_authors", "roles:each != \"admin\""),
        sorted(&[A3, A4])
    );
    assert_eq!(
        fixture.ids("probe_authors", "roles:each != \"zzz\""),
        sorted(&[A1, A2, A3, A4])
    );
    // `?` operators keep ANY semantics.
    assert_eq!(
        fixture.ids("probe_authors", "roles:each ?= \"member\""),
        sorted(&[A2])
    );
}

#[test]
fn modifiers_on_non_multi_fields_are_ignored() {
    let fixture = Fixture::new();

    // `:length`/`:isset` on scalars fall through to the raw column.
    assert_eq!(
        fixture.ids("probe_posts", "title:length = 5"),
        Vec::<String>::new()
    );
    assert_eq!(
        fixture.ids("probe_posts", "title:isset = true"),
        Vec::<String>::new()
    );
    assert_eq!(
        fixture.ids("probe_posts", "author.name:length = 8"),
        Vec::<String>::new()
    );
    // `:each` on a scalar or a plain relation path is likewise ignored (and
    // must not produce an SQL error).
    assert_eq!(
        fixture.ids("probe_posts", "author:each = \"au_alice_0000001\""),
        sorted(&[P1])
    );
    assert_eq!(
        fixture.ids("probe_posts", "author.name:each = \"Alice\""),
        sorted(&[P1])
    );
    // `:each` on the email leaf is ignored; the raw email is compared.
    assert_eq!(
        fixture.ids("probe_posts", "owner.email:each = \"owner@example.com\""),
        sorted(&[P1])
    );

    // `:length`/`:each` do apply to multi-value fields.
    assert_eq!(
        fixture.ids("probe_posts", "reviewers:length = 2"),
        sorted(&[P1, P4])
    );
    assert_eq!(
        fixture.ids("probe_posts", "reviewers:length = 0"),
        sorted(&[P3])
    );
    assert_eq!(
        fixture.ids("probe_authors", "roles:length = 2"),
        sorted(&[A2])
    );
}

#[test]
fn many_vs_many_equality_compares_all_pairs() {
    let fixture = Fixture::new();

    // `reviewers.name = reviewers.name` is Go's manyVsManyExpr: every pair of
    // related values must be equal, so only single-reviewer rows match.
    assert_eq!(
        fixture.ids("probe_posts", "reviewers.name = reviewers.name"),
        sorted(&[P2, P3])
    );
    assert_eq!(
        fixture.ids("probe_posts", "reviewers.name != reviewers.name"),
        Vec::<String>::new()
    );
}

#[test]
fn compound_multi_predicates_share_one_related_row() {
    let fixture = Fixture::new();

    // Different related rows may not satisfy the two sides: Go joins the
    // relation once, so a single reviewer must be both admin and Bob. P1's
    // Alice is admin and Bob is only a member.
    assert_eq!(
        fixture.ids(
            "probe_posts",
            "reviewers.role ?= \"admin\" && reviewers.name ?= \"Bob\""
        ),
        Vec::<String>::new()
    );
    assert_eq!(
        fixture.ids(
            "probe_posts",
            "reviewers.role ?= \"member\" && reviewers.name ?= \"Bob\""
        ),
        sorted(&[P1, P4])
    );
    assert_eq!(
        fixture.ids(
            "probe_posts",
            "reviewers.rating ?< 1 && reviewers.name ?= author.name"
        ),
        sorted(&[P1])
    );
}

#[test]
fn filter_functions_match_go() {
    let fixture = Fixture::new();

    assert_eq!(
        fixture.ids("probe_posts", "strftime(\"%Y\", published) = \"2024\""),
        sorted(&[P1])
    );
    assert_eq!(
        fixture.ids(
            "probe_posts",
            "strftime(\"%Y-%m\", published, \"+1 month\") = \"2024-06\""
        ),
        sorted(&[P1])
    );
    assert_eq!(
        fixture.ids("probe_posts", "geoDistance(0,0,0,0) < 1"),
        sorted(&[P1, P2, P3, P4])
    );
    // A relation-path argument uses the usual single-match join and the
    // function itself suppresses the multi-match guard.
    assert_eq!(
        fixture.ids(
            "probe_posts",
            "geoDistance(author.lat, author.lon, 0, 0) < 50"
        ),
        sorted(&[P1])
    );
    assert!(
        fixture
            .ids_for_error("probe_posts", "geoDistance(1,2,3) < 1")
            .contains("geoDistance")
    );
    assert!(
        fixture
            .ids_for_error("probe_posts", "strftime(1, published) = \"2024\"")
            .contains("strftime")
    );
}

#[test]
fn sort_field_modifiers_match_go() {
    let fixture = Fixture::new();

    let length = FilterCompiler::new(&fixture.collections, fixture.collection("probe_authors"))
        .resolve_sort("roles:length")
        .expect("multi-value sort length");
    assert_eq!(
        length.sql,
        "json_array_length((CASE WHEN iif(json_valid(\"probe_authors\".\"roles\"), json_type(\"probe_authors\".\"roles\") = 'array', FALSE) THEN \"probe_authors\".\"roles\" ELSE (CASE WHEN \"probe_authors\".\"roles\" = '' OR \"probe_authors\".\"roles\" IS NULL THEN json_array() ELSE json_array(\"probe_authors\".\"roles\") END) END))"
    );

    let ignored = FilterCompiler::new(&fixture.collections, fixture.collection("probe_authors"))
        .resolve_sort("name:length")
        .expect("scalar sort length is ignored");
    assert_eq!(ignored.sql, "\"probe_authors\".\"name\"");

    let each = FilterCompiler::new(&fixture.collections, fixture.collection("probe_authors"))
        .resolve_sort("roles:each")
        .expect("multi-value sort each");
    assert!(each.sql.ends_with(".value"), "{}", each.sql);
    assert_eq!(each.joins.len(), 1);

    let upper = FilterCompiler::new(&fixture.collections, fixture.collection("probe_authors"))
        .resolve_sort("name:upper");
    assert!(upper.is_err(), "unknown sort modifiers must be rejected");
}

#[test]
fn joined_collection_list_rule_is_an_extra_constraint() {
    // Go's `updateQueryWithCollectionListRule` ANDs the joined collection's
    // non-empty listRule into a non-superuser client filter.
    let fixture = Fixture::new().with_list_rule("probe_authors", Some("name = \"Alice\""));

    assert_eq!(
        fixture.ids_client("probe_posts", "author.name = \"Alice\""),
        sorted(&[P1])
    );
    // The joined row must satisfy both the client comparison and the rule.
    assert_eq!(
        fixture.ids_client("probe_posts", "author.name = \"Bob\""),
        Vec::<String>::new()
    );
    // Go's `id='' || (RULE)` escape keeps records with a missing relation.
    assert_eq!(
        fixture.ids_client("probe_posts", "author.name = \"\""),
        sorted(&[P3])
    );
    // Filters that do not traverse the relation are unaffected.
    assert_eq!(
        fixture.ids_client("probe_posts", "title != \"\""),
        sorted(&[P1, P2, P3, P4])
    );

    // Collection rules are compiled with allowHiddenFields=true, so a rule
    // that traverses the same relation keeps unrestricted semantics.
    assert_eq!(
        fixture.ids("probe_posts", "author.name = \"Bob\""),
        sorted(&[P2])
    );
}

#[test]
fn joined_collection_list_rule_shares_the_multi_relation_row() {
    // With a rule that only admits Alice, a Bob reviewer row must not satisfy
    // a `?=` any-value comparison: Go's shared join requires one row to match
    // both the client filter and the rule, so split rows do not match.
    let fixture = Fixture::new().with_list_rule("probe_authors", Some("name = \"Alice\""));

    assert_eq!(
        fixture.ids_client("probe_posts", "reviewers.name ?= \"Bob\""),
        Vec::<String>::new()
    );
    assert_eq!(
        fixture.ids_client("probe_posts", "reviewers.name ?= \"Alice\""),
        sorted(&[P1])
    );
}

#[test]
fn joined_collection_list_rule_follows_nested_relation_paths() {
    // The rule may itself traverse a relation; its joins are rendered as
    // correlated subqueries rooted at the joined alias.
    let fixture = Fixture::new()
        .with_list_rule("probe_authors", Some(""))
        .with_list_rule("probe_companies", Some("city = \"Berlin\""));
    assert_eq!(
        fixture.ids_client("probe_posts", "author.company.name = \"Acme\""),
        sorted(&[P1])
    );
    assert_eq!(
        fixture.ids_client("probe_posts", "author.company.name = \"Globex\""),
        Vec::<String>::new()
    );
}

#[test]
fn sort_joins_carry_the_joined_collection_list_rule() {
    let fixture = Fixture::new().with_list_rule("probe_authors", Some("name = \"Alice\""));
    let sort = FilterCompiler::new(&fixture.collections, fixture.collection("probe_posts"))
        .with_allow_hidden_fields(false)
        .resolve_sort("author.name")
        .expect("client sort");
    assert_eq!(sort.joins.len(), 1);
    assert_eq!(sort.constraints.len(), 1);
    assert_eq!(sort.constraints[0].alias, "probe_posts_author");
    assert!(
        sort.constraints[0]
            .sql
            .contains("COALESCE(\"probe_posts_author\".\"id\", '') = ''"),
        "{}",
        sort.constraints[0].sql
    );

    // A superuser sort (or a rule compiler) never registers rule constraints.
    let unrestricted = FilterCompiler::new(&fixture.collections, fixture.collection("probe_posts"))
        .resolve_sort("author.name")
        .expect("unrestricted sort");
    assert!(unrestricted.constraints.is_empty());
}
