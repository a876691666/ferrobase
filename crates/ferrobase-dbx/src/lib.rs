//! A dbx-style query builder for Ferrobase.
//!
//! This crate is the shared expression and query layer used by core and
//! plugins. The first milestone covers values, expressions, quoting and
//! positional placeholders; query execution, models and DDL follow.
//!
//! ```
//! use ferrobase_dbx::{Expression, NewExp, Params};
//! use serde_json::json;
//!
//! let mut params = Params::new();
//! params.insert("name".into(), json!("Ada"));
//! let expr = NewExp::new("name = {:name}", params);
//! assert_eq!(expr.to_sql().unwrap().sql, "name = ?1");
//! ```

mod error;
mod expression;
mod params;

pub use error::{DbxError, Result};
pub use expression::{
    And, Between, BuildContext, Exists, Expression, HashExp, In, Like, NewExp, Not, Or, SqlExpr,
    between, exists, generate_placeholder, is_in, like, not, not_between, not_exists, not_in,
    not_like, quote_identifier, quote_simple_column_name, quote_simple_table_name,
};
pub use params::{Params, params};
pub use serde_json::Value;
