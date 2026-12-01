//! Integration tests: every supported DDL helper is generated and executed
//! against a real in-memory SQLite database.

use ferrobase_dbx::{
    ColumnAlteration, ColumnDef, DbxError, Ddl, ForeignKeyAction, ForeignKeyDef, add_column,
    add_foreign_key, add_primary_key, alter_column, create_index, create_table,
    create_unique_index, drop_column, drop_foreign_key, drop_index, drop_primary_key, drop_table,
    rename_column, rename_table, truncate_table,
};
use rusqlite::Connection;

fn connection() -> Connection {
    Connection::open_in_memory().unwrap()
}

fn execute(connection: &Connection, ddl: &Ddl) {
    connection.execute_batch(&ddl.sql).unwrap();
}

fn column_names(connection: &Connection, table: &str) -> Vec<String> {
    let mut statement = connection
        .prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid")
        .unwrap();
    statement
        .query_map([table], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

fn column_flags(connection: &Connection, table: &str, column: &str) -> (i64, i64) {
    connection
        .query_row(
            r#"SELECT "notnull", "pk" FROM pragma_table_info(?1) WHERE name = ?2"#,
            [table, column],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

fn table_exists(connection: &Connection, table: &str) -> bool {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [table],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
}

fn index_exists(connection: &Connection, index: &str) -> bool {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1)",
            [index],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
}

fn count_rows(connection: &Connection, table: &str) -> i64 {
    connection
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
}

#[test]
fn create_table_with_columns_and_primary_key_executes() {
    let connection = connection();
    let ddl = create_table("posts")
        .column(ColumnDef::new("id", "TEXT").primary_key().not_null())
        .column(ColumnDef::new("title", "TEXT").not_null().default_sql("''"))
        .column(
            ColumnDef::new("views", "INTEGER")
                .not_null()
                .default_sql("0"),
        )
        .build()
        .unwrap();

    assert_eq!(
        ddl.sql,
        r#"CREATE TABLE "posts" ("id" TEXT PRIMARY KEY NOT NULL, "title" TEXT NOT NULL DEFAULT '', "views" INTEGER NOT NULL DEFAULT 0)"#
    );
    execute(&connection, &ddl);

    assert_eq!(
        column_names(&connection, "posts"),
        vec!["id", "title", "views"]
    );
    assert_eq!(column_flags(&connection, "posts", "id"), (1, 1));

    connection
        .execute(r#"INSERT INTO "posts" ("id") VALUES (?1)"#, ["post-1"])
        .unwrap();
    let (title, views): (String, i64) = connection
        .query_row(
            r#"SELECT "title", "views" FROM "posts" WHERE "id" = ?1"#,
            ["post-1"],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(title, "");
    assert_eq!(views, 0);

    assert!(
        connection
            .execute(r#"INSERT INTO "posts" ("id") VALUES (?1)"#, ["post-1"],)
            .is_err(),
        "primary key must reject a duplicate id"
    );
}

#[test]
fn create_table_with_table_key_and_foreign_key_executes() {
    let connection = connection();
    execute(
        &connection,
        &create_table("users")
            .column(ColumnDef::new("id", "TEXT").primary_key().not_null())
            .build()
            .unwrap(),
    );

    let ddl = create_table("memberships")
        .columns([
            ColumnDef::new("user_id", "TEXT").not_null(),
            ColumnDef::new("team_id", "TEXT").not_null(),
            ColumnDef::new("role", "TEXT")
                .not_null()
                .default_sql("'member'"),
        ])
        .primary_key(["user_id", "team_id"])
        .foreign_key(
            ForeignKeyDef::new(["user_id"], "users", ["id"]).on_delete(ForeignKeyAction::Cascade),
        )
        .build()
        .unwrap();

    assert_eq!(
        ddl.sql,
        r#"CREATE TABLE "memberships" ("user_id" TEXT NOT NULL, "team_id" TEXT NOT NULL, "role" TEXT NOT NULL DEFAULT 'member', PRIMARY KEY ("user_id", "team_id"), FOREIGN KEY ("user_id") REFERENCES "users" ("id") ON DELETE CASCADE)"#
    );
    execute(&connection, &ddl);
    connection
        .execute_batch("PRAGMA foreign_keys = ON")
        .unwrap();

    connection
        .execute(r#"INSERT INTO "users" ("id") VALUES (?1)"#, ["user-1"])
        .unwrap();
    connection
        .execute(
            r#"INSERT INTO "memberships" ("user_id", "team_id") VALUES (?1, ?2)"#,
            ["user-1", "team-1"],
        )
        .unwrap();

    let role: String = connection
        .query_row(r#"SELECT "role" FROM "memberships""#, [], |row| row.get(0))
        .unwrap();
    assert_eq!(role, "member");

    assert!(
        connection
            .execute(
                r#"INSERT INTO "memberships" ("user_id", "team_id") VALUES (?1, ?2)"#,
                ["user-1", "team-1"],
            )
            .is_err(),
        "composite primary key must reject duplicate pairs"
    );
    assert!(
        connection
            .execute(
                r#"INSERT INTO "memberships" ("user_id", "team_id") VALUES (?1, ?2)"#,
                ["missing-user", "team-2"],
            )
            .is_err(),
        "foreign key must reject an unknown user"
    );

    connection
        .execute(r#"DELETE FROM "users" WHERE "id" = ?1"#, ["user-1"])
        .unwrap();
    assert_eq!(count_rows(&connection, "memberships"), 0);
}

#[test]
fn add_drop_and_rename_column_execute() {
    let connection = connection();
    execute(
        &connection,
        &create_table("posts")
            .column(ColumnDef::new("id", "TEXT").primary_key().not_null())
            .column(ColumnDef::new("title", "TEXT").not_null().default_sql("''"))
            .build()
            .unwrap(),
    );
    connection
        .execute(
            r#"INSERT INTO "posts" ("id", "title") VALUES (?1, ?2)"#,
            ["post-1", "Hello"],
        )
        .unwrap();

    let add = add_column(
        "posts",
        ColumnDef::new("views", "INTEGER")
            .not_null()
            .default_sql("0"),
    )
    .unwrap();
    assert_eq!(
        add.sql,
        r#"ALTER TABLE "posts" ADD COLUMN "views" INTEGER NOT NULL DEFAULT 0"#
    );
    execute(&connection, &add);
    assert_eq!(
        column_names(&connection, "posts"),
        vec!["id", "title", "views"]
    );
    let views: i64 = connection
        .query_row(
            r#"SELECT "views" FROM "posts" WHERE "id" = ?1"#,
            ["post-1"],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(views, 0, "existing rows receive the default");

    execute(&connection, &drop_column("posts", "title"));
    assert_eq!(column_names(&connection, "posts"), vec!["id", "views"]);

    execute(&connection, &rename_column("posts", "views", "view_count"));
    assert_eq!(column_names(&connection, "posts"), vec!["id", "view_count"]);
    let views: i64 = connection
        .query_row(
            r#"SELECT "view_count" FROM "posts" WHERE "id" = ?1"#,
            ["post-1"],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(views, 0, "renaming a column preserves its data");
}

#[test]
fn alter_column_rename_executes_and_unsupported_alters_are_rejected() {
    let connection = connection();
    execute(
        &connection,
        &create_table("posts")
            .column(ColumnDef::new("title", "TEXT").not_null().default_sql("''"))
            .build()
            .unwrap(),
    );
    connection
        .execute(r#"INSERT INTO "posts" ("title") VALUES (?1)"#, ["Hello"])
        .unwrap();

    let ddl = alter_column("posts", "title", ColumnAlteration::RenameTo("name".into())).unwrap();
    assert_eq!(
        ddl.sql,
        r#"ALTER TABLE "posts" RENAME COLUMN "title" TO "name""#
    );
    execute(&connection, &ddl);
    assert_eq!(column_names(&connection, "posts"), vec!["name"]);

    for alteration in [
        ColumnAlteration::SetType("INTEGER".into()),
        ColumnAlteration::SetNotNull,
        ColumnAlteration::DropNotNull,
        ColumnAlteration::SetDefault("'x'".into()),
        ColumnAlteration::DropDefault,
    ] {
        assert!(
            matches!(
                alter_column("posts", "name", alteration),
                Err(DbxError::UnsupportedDdl(_))
            ),
            "SQLite cannot alter a column in place"
        );
    }
}

#[test]
fn create_and_drop_indexes_execute() {
    let connection = connection();
    execute(
        &connection,
        &create_table("posts")
            .column(ColumnDef::new("id", "TEXT").primary_key().not_null())
            .column(ColumnDef::new("title", "TEXT").not_null().default_sql("''"))
            .column(ColumnDef::new("slug", "TEXT").not_null().default_sql("''"))
            .build()
            .unwrap(),
    );

    let index = create_index("idx_posts_title", "posts", &["title"]).unwrap();
    assert_eq!(
        index.sql,
        r#"CREATE INDEX "idx_posts_title" ON "posts" ("title")"#
    );
    execute(&connection, &index);

    let unique = create_unique_index("uidx_posts_slug", "posts", &["slug"]).unwrap();
    assert_eq!(
        unique.sql,
        r#"CREATE UNIQUE INDEX "uidx_posts_slug" ON "posts" ("slug")"#
    );
    execute(&connection, &unique);

    assert!(index_exists(&connection, "idx_posts_title"));
    assert!(index_exists(&connection, "uidx_posts_slug"));

    connection
        .execute(
            r#"INSERT INTO "posts" ("id", "slug") VALUES (?1, ?2)"#,
            ["post-1", "same"],
        )
        .unwrap();
    assert!(
        connection
            .execute(
                r#"INSERT INTO "posts" ("id", "slug") VALUES (?1, ?2)"#,
                ["post-2", "same"],
            )
            .is_err(),
        "unique index must reject duplicate slugs"
    );

    execute(&connection, &drop_index("idx_posts_title"));
    assert!(!index_exists(&connection, "idx_posts_title"));
    assert!(index_exists(&connection, "uidx_posts_slug"));
}

#[test]
fn rename_and_drop_table_execute() {
    let connection = connection();
    execute(
        &connection,
        &create_table("authors")
            .column(ColumnDef::new("id", "TEXT").primary_key().not_null())
            .column(ColumnDef::new("name", "TEXT").not_null().default_sql("''"))
            .build()
            .unwrap(),
    );
    connection
        .execute(
            r#"INSERT INTO "authors" ("id", "name") VALUES (?1, ?2)"#,
            ["author-1", "Ada"],
        )
        .unwrap();

    let rename = rename_table("authors", "writers");
    assert_eq!(rename.sql, r#"ALTER TABLE "authors" RENAME TO "writers""#);
    execute(&connection, &rename);

    assert!(!table_exists(&connection, "authors"));
    assert!(table_exists(&connection, "writers"));
    let name: String = connection
        .query_row(
            r#"SELECT "name" FROM "writers" WHERE "id" = ?1"#,
            ["author-1"],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(name, "Ada");

    let drop = drop_table("writers");
    assert_eq!(drop.sql, r#"DROP TABLE "writers""#);
    execute(&connection, &drop);
    assert!(!table_exists(&connection, "writers"));
}

#[test]
fn truncate_table_deletes_rows_and_keeps_schema() {
    let connection = connection();
    execute(
        &connection,
        &create_table("events")
            .column(ColumnDef::new("id", "TEXT").primary_key().not_null())
            .column(ColumnDef::new("kind", "TEXT").not_null().default_sql("''"))
            .build()
            .unwrap(),
    );
    connection
        .execute(
            r#"INSERT INTO "events" ("id", "kind") VALUES (?1, ?2), (?3, ?4)"#,
            ["event-1", "a", "event-2", "b"],
        )
        .unwrap();
    assert_eq!(count_rows(&connection, "events"), 2);

    let truncate = truncate_table("events");
    assert_eq!(truncate.sql, r#"DELETE FROM "events""#);
    execute(&connection, &truncate);

    assert_eq!(count_rows(&connection, "events"), 0);
    assert!(table_exists(&connection, "events"));
    assert_eq!(
        column_names(&connection, "events"),
        vec!["id", "kind"],
        "truncate must not change the schema"
    );
}

#[test]
fn identifiers_are_quoted_and_raw_defaults_are_literal_sql() {
    let connection = connection();
    let ddl = create_table(r#"odd"table"#)
        .column(
            ColumnDef::new(r#"a"b"#, "TEXT")
                .not_null()
                .default_sql("'O''Reilly'"),
        )
        .build()
        .unwrap();

    assert_eq!(
        ddl.sql,
        r#"CREATE TABLE "odd""table" ("a""b" TEXT NOT NULL DEFAULT 'O''Reilly')"#
    );
    execute(&connection, &ddl);

    assert!(table_exists(&connection, r#"odd"table"#));
    assert_eq!(
        column_names(&connection, r#"odd"table"#),
        vec![r#"a"b"#],
        "embedded quotes are doubled inside a quoted identifier"
    );
    connection
        .execute_batch(r#"INSERT INTO "odd""table" DEFAULT VALUES"#)
        .unwrap();
    let value: String = connection
        .query_row(r#"SELECT "a""b" FROM "odd""table""#, [], |row| row.get(0))
        .unwrap();
    assert_eq!(value, "O'Reilly");
}

#[test]
fn unsupported_constraint_alters_do_not_emit_sql() {
    let errors = [
        add_primary_key("posts", "pk_posts", &["id"]),
        drop_primary_key("posts", "pk_posts"),
        add_foreign_key(
            "posts",
            "fk_posts_author",
            ForeignKeyDef::new(["author"], "users", ["id"]),
        ),
        drop_foreign_key("posts", "fk_posts_author"),
    ];
    for error in errors {
        let error = error.unwrap_err();
        assert!(matches!(error, DbxError::UnsupportedDdl(_)));
        assert!(
            error.to_string().contains("SQLite cannot"),
            "the error must explain the SQLite limitation"
        );
    }
}

#[test]
fn invalid_definitions_fail_before_touching_sqlite() {
    assert!(matches!(
        create_table("posts").build(),
        Err(DbxError::InvalidDdl(_))
    ));
    assert!(matches!(
        create_index("idx_posts_title", "posts", &[]),
        Err(DbxError::InvalidDdl(_))
    ));
    assert!(matches!(
        add_column("posts", ColumnDef::new("flag", "INTEGER").not_null()),
        Err(DbxError::InvalidDdl(_))
    ));
}
