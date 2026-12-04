//! Shared SQLite introspection helpers for the collections spec scenarios.
//!
//! The collection API is schema-level: several scenarios have to prove what the
//! sync layer did to the *physical* table (a column exists, a column is
//! `NOT NULL`, the table was dropped, the rows are gone) rather than what the
//! JSON response says. These helpers read `PRAGMA table_info` and
//! `sqlite_master` through the app's pooled reader.

use ferrobase_core::App;

/// One column of a physical table.
struct Column {
    name: String,
    not_null: bool,
}

/// Reads `PRAGMA table_info(<table>)`.
async fn columns(app: &App, table: &str) -> Vec<Column> {
    let query = format!("PRAGMA table_info(\"{table}\")");
    app.db()
        .with_conn(move |conn| {
            let mut statement = conn.prepare(&query)?;
            let rows = statement.query_map([], |row| {
                Ok(Column {
                    name: row.get(1)?,
                    not_null: row.get::<_, i64>(3)? != 0,
                })
            })?;
            rows.collect()
        })
        .await
        .unwrap_or_else(|error| panic!("read the columns of {table}: {error}"))
}

/// Whether `table` exists in the main database.
pub(crate) async fn table_present(app: &App, table: &str) -> bool {
    let query = "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)";
    let name = table.to_owned();
    app.db()
        .with_conn(move |conn| conn.query_row(query, [&name], |row| row.get::<_, i64>(0)))
        .await
        .unwrap_or_else(|error| panic!("probe table {table}: {error}"))
        == 1
}

/// The physical column names of `table`, in declaration order.
pub(crate) async fn column_names(app: &App, table: &str) -> Vec<String> {
    columns(app, table)
        .await
        .into_iter()
        .map(|column| column.name)
        .collect()
}

/// Whether `column` of `table` carries a `NOT NULL` constraint.
pub(crate) async fn column_not_null(app: &App, table: &str, column: &str) -> bool {
    columns(app, table)
        .await
        .into_iter()
        .find(|candidate| candidate.name == column)
        .unwrap_or_else(|| panic!("column {column} is missing from {table}"))
        .not_null
}

/// `SELECT COUNT(*)` over `table`.
pub(crate) async fn row_count(app: &App, table: &str) -> i64 {
    let query = format!("SELECT COUNT(*) FROM \"{table}\"");
    app.db()
        .with_conn(move |conn| conn.query_row(&query, [], |row| row.get(0)))
        .await
        .unwrap_or_else(|error| panic!("count rows of {table}: {error}"))
}

/// How many `_collections` rows carry `name`.
pub(crate) async fn collection_rows(app: &App, name: &str) -> i64 {
    let row_name = name.to_owned();
    app.db()
        .with_conn(move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM `_collections` WHERE `name` = ?1",
                [&row_name],
                |row| row.get(0),
            )
        })
        .await
        .unwrap_or_else(|error| panic!("count _collections rows for {name}: {error}"))
}
