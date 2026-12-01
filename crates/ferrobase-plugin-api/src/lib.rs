//! Stable, compile-time plugin boundary for Ferrobase.
//!
//! Ferrobase intentionally does **not** embed a JavaScript runtime and does not
//! load `pb_hooks/*.js`. Extension code is ordinary Rust, compiled into the
//! binary through the `ferrobase_core::Plugin` trait.
//!
//! This crate exists so that event payloads (and, later, the hook ABI) can be
//! versioned independently from the core. Keeping this boundary separate means a
//! future out-of-process or WASM host can be added without touching the core
//! hook semantics.

pub use ferrobase_filter::Expr;

/// Version of the compile-time plugin contract.
///
/// Bump only on breaking changes to [`Expr`] or the hook event payloads.
///
/// Version 2 removed the never-triggered record hook variants; a plugin built
/// against version 1 and matching those variants must be updated.
pub const ABI_VERSION: u32 = 2;

/// The lifecycle points a plugin can observe.
///
/// Only hooks that are actually triggered are listed. Record lifecycle and
/// list-query hooks are intentionally absent: Ferrobase has no JavaScript
/// runtime and does not emulate `pb_hooks` record interception, so exposing
/// those variants would compile a plugin against a hook that never fires.
/// The enum is deliberately non-exhaustive so new, implemented events can be
/// added without breaking downstream matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub enum HookKind {
    /// Fired once after the app finished bootstrapping.
    Bootstrap,
    /// Fired when the current bootstrap state is released: explicitly through
    /// `App::clear_bootstrap`, after `OnTerminate` during a graceful stop, or
    /// before a re-bootstrap. It does not fire when the process exits without a
    /// terminate sequence.
    BootstrapClear,
    /// Fired when the process is shutting down.
    Terminate,
}

#[cfg(test)]
mod tests {
    use super::HookKind;

    /// The public enum must not advertise a record hook that has no trigger.
    #[test]
    fn only_triggered_lifecycle_hooks_are_exposed() {
        assert_eq!(format!("{:?}", HookKind::Bootstrap), "Bootstrap");
        assert_eq!(format!("{:?}", HookKind::BootstrapClear), "BootstrapClear");
        assert_eq!(format!("{:?}", HookKind::Terminate), "Terminate");
    }

    /// `BootstrapClear` is a real lifecycle trigger: `AppHooks` in
    /// `ferrobase-core` has a matching `on_bootstrap_clear` hook that
    /// `App::clear_bootstrap` fires.
    #[test]
    fn bootstrap_clear_is_a_serializable_lifecycle_kind() {
        let json = serde_json::to_string(&HookKind::BootstrapClear).unwrap();
        assert_eq!(json, "\"BootstrapClear\"");
        assert_eq!(
            serde_json::from_str::<HookKind>("\"BootstrapClear\"").unwrap(),
            HookKind::BootstrapClear
        );
    }
}

/// Stable dbx-style query API for plugins.
///
/// This module is the **frozen** subset of [`ferrobase_dbx`] that plugins may
/// rely on. It follows Go dbx's shape while using Rust naming (`snake_case`,
/// `where_` because `where` is a keyword, `from_table` instead of `From`).
/// Internal helpers (`BuildContext`, SQL quoting/placeholder internals) are
/// intentionally not re-exported.
///
/// # Go dbx ↔ Rust
///
/// | Go dbx / PocketBase | Rust |
/// |---|---|
/// | `dbx.Builder` | `Builder` |
/// | `dbx.NewSQLiteBuilder` | `SqliteBuilder` / `SqliteBuilder::new` |
/// | `dbx.New` / dual read-write builder | `DualBuilder` |
/// | `Builder.Select` | `Builder::select` → `SelectQuery` |
/// | `Builder.Insert` | `Builder::insert` → `Query` |
/// | `Builder.Upsert` | `Builder::upsert` |
/// | `Builder.Update` | `Builder::update` |
/// | `Builder.Delete` | `Builder::delete` |
/// | `Builder.NewQuery` | `Builder::new_query` |
/// | `Select.From` | `SelectQuery::from_table` |
/// | `Select.Where` | `SelectQuery::where_` |
/// | `Select.AndWhere` / `OrWhere` | `SelectQuery::and_where` / `SelectQuery::or_where` |
/// | `Select.OrderBy` / `Limit` / `Offset` | `SelectQuery::order_by` / `SelectQuery::limit` / `SelectQuery::offset` |
/// | `dbx.Model` | `Model` |
/// | `Builder.Model` | `Builder::model` → `ModelQuery` |
/// | `dbx.Params` | `Params` |
/// | `dbx.Expression` / `HashExp` / `NewExp` | `Expression` / `HashExp` / `NewExp` |
/// | `dbx.CreateTable` / `AddColumn` / … | `Ddl` and the DDL functions |
/// | `dbx.Error` | `DbxError` |
pub mod dbx {
    pub use ferrobase_dbx::{
        And, Builder, CancellationToken, ColumnAlteration, ColumnDef, CreateTable, DbxError, Ddl,
        DualBuilder, Executable, Expression, ForeignKeyAction, ForeignKeyDef, FromRow, FromValue,
        HashExp, Json, Model, ModelQuery, NewExp, Not, Or, Params, Query, QueryBuilder, RawExpr,
        Result, Row, SelectQuery, SqlExpr, SqliteBuilder, ToValue, Value, add_column,
        add_foreign_key, add_primary_key, alter_column, between, create_index, create_table,
        create_unique_index, drop_column, drop_foreign_key, drop_index, drop_primary_key,
        drop_table, exists, is_in, like, not, not_between, not_exists, not_in, not_like, params,
        rename_column, rename_table, truncate_table,
    };
}
