//! A dbx-style query builder for Ferrobase.
//!
//! This crate is the shared expression and query layer used by core and
//! plugins. It covers values, expressions, quoting, positional placeholders and
//! CRUD query construction (`dbx.Builder` in Go). Queries are rendered with
//! `?N` placeholders and bound [`serde_json::Value`] parameters, then executed
//! explicitly against a [`ferrobase_db::Database`].
//!
//! ```
//! use ferrobase_dbx::{Builder, SqliteBuilder, params};
//! use serde_json::json;
//!
//! let query = SqliteBuilder::new()
//!     .select(&["id", "title"])
//!     .from_table("posts")
//!     .where_(ferrobase_dbx::HashExp::new(params([("published", json!(true))])))
//!     .order_by("title ASC")
//!     .limit(10);
//!
//! let sql = query.to_sql().unwrap();
//! assert_eq!(
//!     sql.sql,
//!     r#"SELECT "id", "title" FROM "posts" WHERE "published" = ?1 ORDER BY "title" ASC LIMIT ?2"#
//! );
//! assert_eq!(sql.params, vec![json!(true), json!(10)]);
//! ```
//!
//! Values are never interpolated into SQL. Read helpers (`all`, `one`, `row`,
//! `column`, `count`) run on the read pool; `execute` runs on the writer. Both
//! honor an active `ferrobase_db` transaction scope. [`DualBuilder`] bundles a
//! [`ferrobase_db::Database`] with the same routing so callers do not pass the
//! database around. Attach [`CancellationToken`] with
//! [`Query::with_context`]/[`SelectQuery::with_context`] to interrupt a running
//! statement through SQLite's progress handler; the database query deadline
//! still applies and both map to typed [`DbxError`] variants.
//!
//! Filters and other pre-rendered SQL fragments enter through [`RawExpr`]:
//! it rebases anonymous `?` placeholders into the enclosing statement so the
//! `ferrobase-filter` → `SqlExpr` → dbx boundary stays sequential.
//!
//! Go dbx names are documented next to the Rust items:
//! `Builder`, `Select`, `Model`, `Insert`, `Upsert`, `Update`, `Delete`,
//! `NewQuery`, `Where` → [`SelectQuery::where_`], `From` →
//! [`SelectQuery::from_table`].
//!
//! Typed models use the [`Model`] trait (or the re-exported `#[derive(Model)]`
//! macro) with [`ModelQuery`]. The derive is available through the default
//! `derive` feature; expand it with `features = ["derive"]` when the
//! dependency disables default features.

mod builder;
mod dual;
mod error;
mod expression;
mod list;
mod model;
mod params;
mod query;
mod raw;
mod schema;

pub use builder::{Builder, QueryBuilder, SqliteBuilder};
pub use dual::DualBuilder;
pub use error::{DbxError, Result};
pub use expression::{
    And, Between, BuildContext, Exists, Expression, HashExp, In, JsonEachExists, Like, NewExp, Not,
    Or, SqlExpr, between, exists, generate_placeholder, is_in, json_each_exists, json_each_source,
    like, not, not_between, not_exists, not_in, not_like, quote_identifier,
    quote_simple_column_name, quote_simple_table_name,
};
pub use list::{Join, JoinKind, ListQuery};
pub use model::{Model, ModelQuery};
pub use params::{Params, params};
pub use query::{Executable, FromRow, FromValue, Json, Query, Row, SelectQuery, ToValue};
pub use raw::RawExpr;
pub use schema::{
    ColumnAlteration, ColumnDef, CreateTable, Ddl, ForeignKeyAction, ForeignKeyDef, add_column,
    add_foreign_key, add_primary_key, alter_column, create_index, create_table,
    create_unique_index, drop_column, drop_foreign_key, drop_index, drop_primary_key, drop_table,
    rename_column, rename_table, truncate_table,
};
pub use serde_json::Value;

/// `#[derive(Model)]`: generates [`Model`] and [`FromRow`] for a struct.
///
/// The macro shares its name with the [`Model`] trait (it lives in the macro
/// namespace), so `use ferrobase_dbx::Model;` imports both.
#[cfg(feature = "derive")]
pub use ferrobase_dbx_derive::Model;
pub use tokio_util::sync::CancellationToken;
