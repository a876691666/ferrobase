//! Physical schema synchronization tests against in-memory and temporary
//! file-backed SQLite databases.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use ferrobase_schema::{
    Collection, Field, SyncOperation, create_table_sql, delete_table, materialize_view_fields,
    sync_table, table_columns, table_exists, table_indexes, truncate_table,
};
use rusqlite::Connection;
use serde_json::json;

fn conn() -> Connection {
    Connection::open_in_memory().expect("in-memory sqlite")
}

/// A unique database path under the system temp directory.
fn temp_database(label: &str) -> PathBuf {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "ferrobase-schema-sync-{label}-{}-{unique}.sqlite",
        std::process::id()
    ))
}

fn base_collection(name: &str) -> Collection {
    let mut collection = Collection::new_base(name);
    collection.add_field(Field::text("title").with_required(true));
    collection.add_index("idx_posts_title", false, "title", "");
    collection.ensure_timestamps();
    collection.prepare_for_save();
    collection
}

fn auth_collection(name: &str) -> Collection {
    let mut collection = Collection::new_auth(name);
    collection.add_field(Field::text("name"));
    collection.prepare_for_save();
    collection
}

fn column_names(conn: &Connection, table: &str) -> Vec<String> {
    table_columns(conn, table)
        .unwrap()
        .into_iter()
        .map(|column| column.name)
        .collect()
}

#[test]
fn creates_base_table_with_pocketbase_ddl() {
    let conn = conn();
    let collection = base_collection("posts");

    let report = sync_table(&conn, None, &collection).unwrap();

    let create = report
        .operations
        .iter()
        .find_map(|operation| match operation {
            SyncOperation::CreateTable { table, columns } => Some((table, columns)),
            _ => None,
        })
        .expect("CreateTable operation");
    assert_eq!(create.0, "posts");
    assert_eq!(create.1.as_slice(), ["created", "id", "title", "updated"]);

    let columns = table_columns(&conn, "posts").unwrap();
    let by_name = |name: &str| {
        columns
            .iter()
            .find(|column| column.name == name)
            .unwrap_or_else(|| panic!("missing column {name}"))
    };

    assert_eq!(by_name("id").column_type, "TEXT");
    assert!(by_name("id").primary_key);
    assert!(by_name("id").not_null);
    assert_eq!(by_name("title").column_type, "TEXT");
    assert!(by_name("title").not_null);
    assert_eq!(by_name("title").default_value.as_deref(), Some("''"));

    let created = by_name("created");
    assert_eq!(created.column_type, "TEXT");
    assert!(created.not_null);
    assert_eq!(created.default_value.as_deref(), Some("''"));

    let indexes = table_indexes(&conn, "posts").unwrap();
    assert!(
        indexes
            .iter()
            .any(|index| index.name == "idx_posts_title" && !index.unique),
        "expected the collection index to be created, got {indexes:?}"
    );
}

#[test]
fn creates_auth_table_with_system_fields_and_unique_indexes() {
    let conn = conn();
    let collection = auth_collection("members");

    sync_table(&conn, None, &collection).unwrap();

    let names = column_names(&conn, "members");
    for expected in [
        "id",
        "password",
        "tokenKey",
        "email",
        "emailVisibility",
        "verified",
        "name",
    ] {
        assert!(
            names.iter().any(|name| name == expected),
            "missing {expected} in {names:?}"
        );
    }

    let password = table_columns(&conn, "members")
        .unwrap()
        .into_iter()
        .find(|column| column.name == "password")
        .unwrap();
    assert_eq!(password.column_type, "TEXT");
    assert_eq!(password.default_value.as_deref(), Some("''"));

    let indexes = table_indexes(&conn, "members").unwrap();
    let unique: Vec<&str> = indexes
        .iter()
        .filter(|index| index.unique && index.origin == "c")
        .map(|index| index.name.as_str())
        .collect();
    assert_eq!(unique.len(), 2);
    assert!(unique.iter().any(|name| name.contains("tokenKey")));
    assert!(unique.iter().any(|name| name.contains("email")));

    // the partial unique index allows many empty emails but no duplicates
    conn.execute(
        "INSERT INTO members (id, email, tokenKey) VALUES ('a', '', 't1')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO members (id, email, tokenKey) VALUES ('b', '', 't2')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO members (id, email, tokenKey) VALUES ('c', 'x@y.z', 't3')",
        [],
    )
    .unwrap();
    assert!(
        conn.execute(
            "INSERT INTO members (id, email, tokenKey) VALUES ('d', 'x@y.z', 't4')",
            [],
        )
        .is_err()
    );
}

#[test]
fn adds_a_new_column_and_keeps_existing_data() {
    let conn = conn();
    let old = base_collection("posts");
    sync_table(&conn, None, &old).unwrap();
    conn.execute("INSERT INTO posts (id, title) VALUES ('r1', 'hello')", [])
        .unwrap();

    let mut new = old.clone();
    new.add_field(Field::text("body"));
    let report = sync_table(&conn, Some(&old), &new).unwrap();

    assert!(report.operations.iter().any(
        |operation| matches!(operation, SyncOperation::AddColumn { column, .. } if column == "body")
    ));
    assert!(column_names(&conn, "posts").contains(&"body".to_owned()));
    let title: String = conn
        .query_row("SELECT title FROM posts WHERE id = 'r1'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(title, "hello");
}

#[test]
fn drops_a_removed_column() {
    let conn = conn();
    let mut old = base_collection("posts");
    old.add_field(Field::text("legacy"));
    sync_table(&conn, None, &old).unwrap();
    assert!(column_names(&conn, "posts").contains(&"legacy".to_owned()));

    let mut new = old.clone();
    new.remove_field("legacy");
    let report = sync_table(&conn, Some(&old), &new).unwrap();

    assert!(report.operations.iter().any(
        |operation| matches!(operation, SyncOperation::DropColumn { column, .. } if column == "legacy")
    ));
    assert!(!column_names(&conn, "posts").contains(&"legacy".to_owned()));
}

#[test]
fn renames_a_column_and_preserves_values() {
    let conn = conn();
    let old = base_collection("posts");
    sync_table(&conn, None, &old).unwrap();
    conn.execute("INSERT INTO posts (id, title) VALUES ('r1', 'value')", [])
        .unwrap();

    let mut new = old.clone();
    new.field_mut("title").unwrap().name = "name".to_owned();
    new.indexes = vec!["CREATE INDEX `idx_posts_title` ON `posts` (`name`)".to_owned()];
    sync_table(&conn, Some(&old), &new).unwrap();

    let names = column_names(&conn, "posts");
    assert!(names.contains(&"name".to_owned()));
    assert!(!names.contains(&"title".to_owned()));
    let value: String = conn
        .query_row("SELECT name FROM posts WHERE id = 'r1'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(value, "value");
}

#[test]
fn renames_a_table_and_preserves_data() {
    let conn = conn();
    let old = base_collection("posts");
    sync_table(&conn, None, &old).unwrap();
    conn.execute("INSERT INTO posts (id, title) VALUES ('r1', 'x')", [])
        .unwrap();

    let mut new = old.clone();
    new.name = "articles".to_owned();
    new.normalize_indexes();
    let report = sync_table(&conn, Some(&old), &new).unwrap();

    assert!(report.operations.iter().any(|operation| matches!(
        operation,
        SyncOperation::RenameTable { from, to } if from == "posts" && to == "articles"
    )));
    assert!(!table_exists(&conn, "posts").unwrap());
    assert!(table_exists(&conn, "articles").unwrap());
    let value: String = conn
        .query_row("SELECT title FROM articles WHERE id = 'r1'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(value, "x");

    let indexes = table_indexes(&conn, "articles").unwrap();
    assert!(indexes.iter().any(|index| index.name == "idx_posts_title"));
}

#[test]
fn normalizes_single_to_multiple_select_values() {
    let conn = conn();
    let mut old = Collection::new_base("posts");
    old.add_field(Field::select("tags", ["a", "b"], 1));
    old.prepare_for_save();
    sync_table(&conn, None, &old).unwrap();
    conn.execute("INSERT INTO posts (id, tags) VALUES ('r1', 'a')", [])
        .unwrap();

    let mut new = old.clone();
    new.field_mut("tags")
        .unwrap()
        .set_option("maxSelect", json!(2));
    let report = sync_table(&conn, Some(&old), &new).unwrap();

    assert!(report.operations.iter().any(|operation| matches!(
        operation,
        SyncOperation::NormalizeValues {
            column,
            to_multiple: true,
            ..
        } if column == "tags"
    )));

    let raw: String = conn
        .query_row("SELECT tags FROM posts WHERE id = 'r1'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(raw, r#"["a"]"#);
}

#[test]
fn normalizes_multiple_to_single_select_values() {
    let conn = conn();
    let mut old = Collection::new_base("posts");
    old.add_field(Field::select("tags", ["a", "b", "c"], 3));
    old.prepare_for_save();
    sync_table(&conn, None, &old).unwrap();
    conn.execute(
        r#"INSERT INTO posts (id, tags) VALUES ('r1', '["a","b"]')"#,
        [],
    )
    .unwrap();

    let mut new = old.clone();
    new.field_mut("tags")
        .unwrap()
        .set_option("maxSelect", json!(1));
    sync_table(&conn, Some(&old), &new).unwrap();

    let raw: String = conn
        .query_row("SELECT tags FROM posts WHERE id = 'r1'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(raw, "b");
}

#[test]
fn creates_replaces_and_drops_a_view() {
    let conn = conn();
    let mut view = Collection::new_view("active_posts");
    view.view_options_mut().unwrap().view_query = "select 'r1' as id, 'hello' as title".to_owned();

    sync_table(&conn, None, &view).unwrap();
    assert!(table_exists(&conn, "active_posts").unwrap());
    let title: String = conn
        .query_row("SELECT title FROM active_posts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(title, "hello");

    let mut updated = view.clone();
    updated.view_options_mut().unwrap().view_query = "select 'r1' as id, 'bye' as title".to_owned();
    let report = sync_table(&conn, Some(&view), &updated).unwrap();
    assert!(report.operations.iter().any(|operation| matches!(
        operation,
        SyncOperation::CreateView { view } if view == "active_posts"
    )));
    let title: String = conn
        .query_row("SELECT title FROM active_posts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(title, "bye");

    delete_table(&conn, "active_posts").unwrap();
    assert!(!table_exists(&conn, "active_posts").unwrap());
}

#[test]
fn renders_view_fields_from_the_query_schema() {
    let conn = conn();
    let mut view = Collection::new_view("stats");
    view.view_options_mut().unwrap().view_query =
        "select cast(1 as text) as id, cast(2 as integer) as total, cast('x' as text) as title"
            .to_owned();

    materialize_view_fields(&conn, &mut view).unwrap();

    let names = view.field_names();
    assert_eq!(names, ["id", "total", "title"]);
    assert!(view.field("id").unwrap().as_text().unwrap().primary_key);
    assert_eq!(
        view.field("total").unwrap().field_type,
        ferrobase_schema::FieldType::Number
    );
    assert_eq!(
        view.field("title").unwrap().field_type,
        ferrobase_schema::FieldType::Text
    );
}

#[test]
fn rejects_creating_a_table_that_already_exists() {
    let conn = conn();
    let collection = base_collection("posts");
    sync_table(&conn, None, &collection).unwrap();

    // Same name, no old collection: PocketBase's CREATE TABLE fails.
    assert!(sync_table(&conn, None, &collection).is_err());
}

#[test]
fn honors_the_unique_field_flag() {
    let conn = conn();
    let mut collection = Collection::new_base("posts");
    collection.add_field(
        Field::text("slug")
            .with_required(true)
            .with_option("unique", json!(true)),
    );
    collection.prepare_for_save();

    let report = sync_table(&conn, None, &collection).unwrap();
    assert!(report.operations.iter().any(|operation| matches!(
        operation,
        SyncOperation::CreateIndex { name, .. } if name.starts_with("idx_slug_")
    )));

    conn.execute("INSERT INTO posts (id, slug) VALUES ('a', 'same')", [])
        .unwrap();
    assert!(
        conn.execute("INSERT INTO posts (id, slug) VALUES ('b', 'same')", [])
            .is_err()
    );
}

#[test]
fn truncate_and_delete_table() {
    let conn = conn();
    let collection = base_collection("posts");
    sync_table(&conn, None, &collection).unwrap();
    conn.execute("INSERT INTO posts (id, title) VALUES ('a', 'x')", [])
        .unwrap();
    conn.execute("INSERT INTO posts (id, title) VALUES ('b', 'y')", [])
        .unwrap();

    assert_eq!(truncate_table(&conn, "posts").unwrap(), 2);
    let count: i64 = conn
        .query_row("SELECT count(*) FROM posts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);

    delete_table(&conn, "posts").unwrap();
    assert!(!table_exists(&conn, "posts").unwrap());
    // deleting a missing table is a no-op
    delete_table(&conn, "posts").unwrap();
    truncate_table(&conn, "missing").unwrap_err();
}

#[test]
fn field_name_swap_uses_temporary_columns() {
    let conn = conn();

    let mut old = Collection::new_base("t");
    let mut first = Field::text("first");
    first.id = "id_first".to_owned();
    let mut second = Field::text("second");
    second.id = "id_second".to_owned();
    old.add_field(first);
    old.add_field(second);
    old.prepare_for_save();
    sync_table(&conn, None, &old).unwrap();
    conn.execute(
        "INSERT INTO t (id, first, second) VALUES ('r1', 'A', 'B')",
        [],
    )
    .unwrap();

    let mut new = old.clone();
    for field in &mut new.fields {
        if field.name == "id" {
            continue;
        }
        field.name = match field.id.as_str() {
            "id_first" => "second".to_owned(),
            "id_second" => "first".to_owned(),
            _ => field.name.clone(),
        };
    }
    sync_table(&conn, Some(&old), &new).unwrap();

    let (first, second): (String, String) = conn
        .query_row("SELECT first, second FROM t WHERE id = 'r1'", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(first, "B");
    assert_eq!(second, "A");
}

#[test]
fn noop_sync_of_identical_collections_reports_nothing() {
    let conn = conn();
    let collection = base_collection("posts");
    sync_table(&conn, None, &collection).unwrap();

    let report = sync_table(&conn, Some(&collection), &collection).unwrap();
    assert!(report.is_empty(), "expected no operations, got {report:?}");
}

#[test]
fn create_table_sql_matches_go_ddl() {
    let collection = base_collection("posts");
    assert_eq!(
        create_table_sql(&collection).unwrap(),
        "CREATE TABLE `posts` (`created` TEXT DEFAULT '' NOT NULL, \
         `id` TEXT PRIMARY KEY DEFAULT ('r'||lower(hex(randomblob(7)))) NOT NULL, \
         `title` TEXT DEFAULT '' NOT NULL, `updated` TEXT DEFAULT '' NOT NULL)"
    );
}

#[test]
fn normalizing_values_restores_dependent_views() {
    let conn = conn();
    let mut old = Collection::new_base("posts");
    old.add_field(Field::select("tags", ["a", "b"], 1));
    old.add_field(Field::text("title"));
    old.prepare_for_save();
    sync_table(&conn, None, &old).unwrap();

    let mut view = Collection::new_view("post_titles");
    view.view_options_mut().unwrap().view_query = "select id, title from posts".to_owned();
    sync_table(&conn, None, &view).unwrap();

    conn.execute(
        "INSERT INTO posts (id, title, tags) VALUES ('r1', 'hello', 'a')",
        [],
    )
    .unwrap();

    let mut new = old.clone();
    new.field_mut("tags")
        .unwrap()
        .set_option("maxSelect", json!(2));
    sync_table(&conn, Some(&old), &new).unwrap();

    // The dependent view is dropped temporarily and restored afterwards.
    assert!(table_exists(&conn, "post_titles").unwrap());
    let title: String = conn
        .query_row("SELECT title FROM post_titles WHERE id = 'r1'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(title, "hello");
}

/// End-to-end DDL migration check against a real (temporary) SQLite file: the
/// sync creates, alters, renames and drops tables/columns/indexes through the
/// dbx helpers and the text stored in `sqlite_master` stays PocketBase's.
#[test]
fn syncs_create_alter_rename_drop_and_indexes_on_a_temp_database() {
    let path = temp_database("ddl");
    let conn = Connection::open(&path).expect("temp sqlite database");

    // Create the records table and its collection index.
    let mut old = base_collection("posts");
    old.add_field(Field::text("legacy"));
    let report = sync_table(&conn, None, &old).unwrap();
    assert!(report.operations.iter().any(|operation| matches!(
        operation,
        SyncOperation::CreateTable { table, .. } if table == "posts"
    )));

    let create_sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'posts'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        create_sql.starts_with("CREATE TABLE `posts` ("),
        "dbx helpers must keep PocketBase's backtick quoting: {create_sql}"
    );
    let index_sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'idx_posts_title'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        index_sql,
        "CREATE INDEX `idx_posts_title` ON `posts` (`title`)"
    );

    conn.execute(
        "INSERT INTO posts (id, title, legacy) VALUES ('r1', 'hello', 'x')",
        [],
    )
    .unwrap();

    // Alter: add a column, rename a column, drop a column and rename the table.
    let mut new = old.clone();
    new.add_field(Field::text("body"));
    new.field_mut("title").unwrap().name = "name".to_owned();
    new.remove_field("legacy");
    new.name = "articles".to_owned();
    new.indexes = vec!["CREATE INDEX `idx_posts_title` ON `articles` (`name`)".to_owned()];
    let report = sync_table(&conn, Some(&old), &new).unwrap();
    assert!(report.operations.iter().any(|operation| matches!(
        operation,
        SyncOperation::RenameTable { from, to } if from == "posts" && to == "articles"
    )));
    assert!(report.operations.iter().any(|operation| matches!(
        operation,
        SyncOperation::AddColumn { column, .. } if column == "body"
    )));
    assert!(report.operations.iter().any(|operation| matches!(
        operation,
        SyncOperation::RenameColumn { to, .. } if to == "name"
    )));
    assert!(report.operations.iter().any(|operation| matches!(
        operation,
        SyncOperation::DropColumn { column, .. } if column == "legacy"
    )));

    // Reopen the file to prove the changes were committed.
    drop(conn);
    let conn = Connection::open(&path).expect("reopen temp sqlite database");
    assert!(!table_exists(&conn, "posts").unwrap());
    let names = column_names(&conn, "articles");
    assert!(names.contains(&"name".to_owned()));
    assert!(names.contains(&"body".to_owned()));
    assert!(!names.contains(&"title".to_owned()));
    assert!(!names.contains(&"legacy".to_owned()));
    let value: String = conn
        .query_row("SELECT name FROM articles WHERE id = 'r1'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(value, "hello");
    let index_sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'idx_posts_title'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        index_sql,
        "CREATE INDEX `idx_posts_title` ON `articles` (`name`)"
    );

    // Drop the collection index.
    let mut no_index = new.clone();
    no_index.indexes.clear();
    let report = sync_table(&conn, Some(&new), &no_index).unwrap();
    assert!(report.operations.iter().any(|operation| matches!(
        operation,
        SyncOperation::DropIndex { name } if name == "idx_posts_title"
    )));
    let indexes: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_posts_title'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(indexes, 0);

    // Create the unique-field index through the dbx unique-index helper.
    let mut with_unique = no_index.clone();
    with_unique.add_field(Field::text("slug").with_option("unique", json!(true)));
    let report = sync_table(&conn, Some(&no_index), &with_unique).unwrap();
    let unique_name = report
        .operations
        .iter()
        .find_map(|operation| match operation {
            SyncOperation::CreateIndex { name, .. } if name.starts_with("idx_slug_") => {
                Some(name.clone())
            }
            _ => None,
        })
        .expect("unique field index");
    let index_sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = ?1",
            [&unique_name],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        index_sql,
        format!("CREATE UNIQUE INDEX `{unique_name}` ON `articles` (`slug`)")
    );

    // Removing the unique field drops its index before the column.
    let report = sync_table(&conn, Some(&with_unique), &no_index).unwrap();
    assert!(report.operations.iter().any(|operation| matches!(
        operation,
        SyncOperation::DropIndex { name } if *name == unique_name
    )));
    assert!(!column_names(&conn, "articles").contains(&"slug".to_owned()));

    // Drop the table.
    delete_table(&conn, "articles").unwrap();
    assert!(!table_exists(&conn, "articles").unwrap());

    drop(conn);
    let _ = std::fs::remove_file(&path);
}

/// The dbx helper output is re-quoted to backticks without touching SQL string
/// literals: an identifier with quotes/backticks round-trips and the GeoPoint
/// default keeps its JSON double quotes.
#[test]
fn create_table_sql_keeps_backticks_and_literal_defaults() {
    let mut collection = Collection::new_base("odd`\"t");
    collection.add_field(Field::text("ti`\"tle"));
    collection.add_field(Field::geo_point("point"));
    collection.prepare_for_save();

    let expected = "CREATE TABLE `odd``\"t` (\
         `id` TEXT PRIMARY KEY DEFAULT ('r'||lower(hex(randomblob(7)))) NOT NULL, \
         `point` JSON DEFAULT '{\"lon\":0,\"lat\":0}' NOT NULL, \
         `ti``\"tle` TEXT DEFAULT '' NOT NULL)";
    let sql = create_table_sql(&collection).unwrap();
    assert_eq!(sql, expected);

    // The statement executes, so the literal default survived the re-quoting.
    let conn = conn();
    conn.execute_batch(&sql).unwrap();
    conn.execute("INSERT INTO `odd``\"t` (`id`) VALUES ('r1')", [])
        .unwrap();
    let point: String = conn
        .query_row(
            "SELECT `point` FROM `odd``\"t` WHERE `id` = 'r1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(point, r#"{"lon":0,"lat":0}"#);
}

/// Dotted names keep PocketBase's `schema.table` semantics: the raw fallback
/// fails with `unknown database` instead of creating a table literally named
/// `pdot.` (covered end-to-end by the collections import API test too).
#[test]
fn dotted_table_names_keep_pocketbase_schema_quoting() {
    let conn = conn();
    let mut collection = Collection::new_base("pdot.");
    collection.prepare_for_save();

    assert!(sync_table(&conn, None, &collection).is_err());
    assert!(!table_exists(&conn, "pdot.").unwrap());
}
