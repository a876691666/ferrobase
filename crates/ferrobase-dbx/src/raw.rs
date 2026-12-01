//! Adapter for pre-rendered SQL fragments.
//!
//! [`ferrobase_filter`](https://docs.rs/ferrobase-filter) and other parsers
//! produce SQL text plus ordered values (`SqlExpr` in the RFC). [`RawExpr`]
//! turns that pair into an [`Expression`] that can be composed with expression
//! combinators and [`crate::SelectQuery::where_`] without placeholder
//! collisions.
//!
//! The fragment must use anonymous `?` placeholders. Each `?` consumes the next
//! supplied value and is re-rendered as the enclosing builder's `?N`, so
//! composing with `NewExp`, `and`/`or` or additional WHERE terms keeps a single
//! sequential bind order:
//!
//! ```
//! use ferrobase_dbx::{And, Expression, NewExp, RawExpr, params};
//! use serde_json::json;
//!
//! let filter = RawExpr::new(
//!     "status = ? AND title LIKE ?",
//!     vec![json!("active"), json!("%Rust%")],
//! );
//! let expression = And::new(vec![
//!     Box::new(NewExp::new("id = {:id}", params([("id", json!("p1"))]))),
//!     Box::new(filter),
//! ]);
//!
//! let sql = expression.to_sql().unwrap();
//! assert_eq!(sql.sql, "(id = ?1 AND status = ?2 AND title LIKE ?3)");
//! assert_eq!(sql.params, vec![json!("p1"), json!("active"), json!("%Rust%")]);
//! ```
//!
//! Additional syntax rules:
//!
//! - `?` inside `'...'`, `"..."`, `` `...` ``, `[...]`, `--` comments and
//!   `/* ... */` comments is treated as literal text.
//! - Explicit `?N` placeholders are rejected
//!   ([`DbxError::ExplicitRawPlaceholder`]): rebasing a fragment that already
//!   chose its own indices cannot be done safely. Already-rendered `?N` SQL
//!   can still be executed verbatim with [`crate::Query::new`].
//! - The number of `?` placeholders must equal the number of values
//!   ([`DbxError::RawParamCountMismatch`]).

use serde_json::Value;

use crate::error::{DbxError, Result};
use crate::expression::{BuildContext, Expression};

/// A raw SQL fragment with anonymous `?` placeholders and ordered values.
///
/// See the [module docs](self) for composition and placeholder rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawExpr {
    sql: String,
    params: Vec<Value>,
}

impl RawExpr {
    /// Create a fragment such as `"status = ? AND title LIKE ?"` with the
    /// values for each `?` in order.
    pub fn new(sql: impl Into<String>, params: Vec<Value>) -> Self {
        Self {
            sql: sql.into(),
            params,
        }
    }

    /// The original SQL text.
    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// The original values, in placeholder order.
    pub fn params(&self) -> &[Value] {
        &self.params
    }
}

impl Expression for RawExpr {
    fn build(&self, ctx: &mut BuildContext) -> Result<()> {
        let placeholders = count_placeholders(&self.sql)?;
        if placeholders != self.params.len() {
            return Err(DbxError::RawParamCountMismatch {
                placeholders,
                params: self.params.len(),
            });
        }

        let mut text_start = 0;
        let mut values = self.params.iter();
        scan_placeholders(&self.sql, &mut |placeholder_at| {
            ctx.push_sql(&self.sql[text_start..placeholder_at]);
            let value = values.next().ok_or(DbxError::RawParamCountMismatch {
                placeholders,
                params: self.params.len(),
            })?;
            let placeholder = ctx.bind(value.clone());
            ctx.push_sql(&placeholder);
            text_start = placeholder_at + 1;
            Ok(())
        })?;
        ctx.push_sql(&self.sql[text_start..]);
        Ok(())
    }
}

fn count_placeholders(sql: &str) -> Result<usize> {
    scan_placeholders(sql, &mut |_| Ok(()))
}

/// Walk `sql` and invoke `on_placeholder` for every anonymous `?` outside
/// literals, quoted identifiers and comments.
fn scan_placeholders(
    sql: &str,
    on_placeholder: &mut dyn FnMut(usize) -> Result<()>,
) -> Result<usize> {
    let bytes = sql.as_bytes();
    let mut index = 0;
    let mut count = 0;

    while index < bytes.len() {
        match bytes[index] {
            b'\'' => index = skip_quoted(bytes, index, b'\''),
            b'"' => index = skip_quoted(bytes, index, b'"'),
            b'`' => index = skip_quoted(bytes, index, b'`'),
            b'[' => index = skip_bracket(bytes, index),
            b'-' if bytes.get(index + 1) == Some(&b'-') => {
                index += 2;
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index += 2;
                while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/')
                {
                    index += 1;
                }
                index = (index + 2).min(bytes.len());
            }
            b'?' => {
                if bytes
                    .get(index + 1)
                    .is_some_and(|byte| byte.is_ascii_digit())
                {
                    return Err(DbxError::ExplicitRawPlaceholder);
                }
                on_placeholder(index)?;
                count += 1;
                index += 1;
            }
            _ => index += 1,
        }
    }

    Ok(count)
}

/// Skip a `'...'`, `"..."` or `` `...` `` literal, honoring doubled quotes.
fn skip_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut index = start + 1;
    while index < bytes.len() {
        if bytes[index] == quote {
            if bytes.get(index + 1) == Some(&quote) {
                index += 2;
                continue;
            }
            return index + 1;
        }
        index += 1;
    }
    bytes.len()
}

/// Skip a `[...]` identifier.
fn skip_bracket(bytes: &[u8], start: usize) -> usize {
    let mut index = start + 1;
    while index < bytes.len() {
        if bytes[index] == b']' {
            return index + 1;
        }
        index += 1;
    }
    bytes.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::{Builder, SqliteBuilder};
    use crate::expression::{And, NewExp, Or};
    use crate::params::params;
    use serde_json::json;

    #[test]
    fn raw_fragment_rebases_after_a_new_expression() {
        let raw = RawExpr::new(
            "status = ? AND title LIKE ?",
            vec![json!("active"), json!("%Rust%")],
        );
        let expression = And::new(vec![
            Box::new(NewExp::new("id = {:id}", params([("id", json!("p1"))]))),
            Box::new(raw),
        ]);

        let sql = expression.to_sql().expect("compose");
        assert_eq!(sql.sql, "(id = ?1 AND status = ?2 AND title LIKE ?3)");
        assert_eq!(
            sql.params,
            vec![json!("p1"), json!("active"), json!("%Rust%")]
        );
    }

    #[test]
    fn raw_fragment_rebases_after_each_other() {
        // Filters are commonly combined with OR; the second fragment must
        // continue numbering instead of restarting at ?1.
        let left = RawExpr::new("status = ?", vec![json!("active")]);
        let right = RawExpr::new("owner = ?", vec![json!("u1")]);
        let sql = Or::new(vec![Box::new(left), Box::new(right)])
            .to_sql()
            .expect("compose");
        assert_eq!(sql.sql, "(status = ?1 OR owner = ?2)");
        assert_eq!(sql.params, vec![json!("active"), json!("u1")]);
    }

    #[test]
    fn placeholders_inside_literals_and_comments_are_ignored() {
        let raw = RawExpr::new(
            "note = 'why?' /* ? */ AND code = ? -- trailing ?",
            vec![json!("x")],
        );
        let sql = raw.to_sql().expect("literal question marks");
        assert_eq!(sql.sql, "note = 'why?' /* ? */ AND code = ?1 -- trailing ?");
        assert_eq!(sql.params, vec![json!("x")]);
    }

    #[test]
    fn explicit_indexed_placeholders_are_rejected() {
        assert_eq!(
            RawExpr::new("id = ?1", vec![json!("p1")])
                .to_sql()
                .unwrap_err(),
            DbxError::ExplicitRawPlaceholder
        );
    }

    #[test]
    fn placeholder_and_param_counts_must_match() {
        assert_eq!(
            RawExpr::new("a = ? AND b = ?", vec![json!(1)])
                .to_sql()
                .unwrap_err(),
            DbxError::RawParamCountMismatch {
                placeholders: 2,
                params: 1,
            }
        );
        assert_eq!(
            RawExpr::new("a = ?", vec![json!(1), json!(2)])
                .to_sql()
                .unwrap_err(),
            DbxError::RawParamCountMismatch {
                placeholders: 1,
                params: 2,
            }
        );
    }

    #[test]
    fn raw_fragment_composes_with_a_select_where() {
        let query = SqliteBuilder
            .select(&["*"])
            .from_table("posts")
            .where_(NewExp::new("views > {:min}", params([("min", json!(1))])))
            .and_where(RawExpr::new(
                "(title LIKE ? OR note LIKE ?)",
                vec![json!("%a%"), json!("%b%")],
            ));

        let sql = query.to_sql().expect("compose select");
        assert_eq!(
            sql.sql,
            r#"SELECT * FROM "posts" WHERE views > ?1 AND (title LIKE ?2 OR note LIKE ?3)"#
        );
        assert_eq!(sql.params, vec![json!(1), json!("%a%"), json!("%b%")]);
    }
}
