//! PocketBase-compatible filter expression support.
//!
//! This crate owns the lexer/parser for PocketBase's filter DSL and the opaque
//! [`Expr`] type that hooks may combine. The parser is implemented in M2; M0
//! only establishes the type boundary so plugin APIs do not leak raw SQL
//! strings.

use serde::{Deserialize, Serialize};

/// An opaque, composable SQL predicate.
///
/// Values are **not** interpolated by callers: constructors build the predicate
/// tree, and the core renders it with bound parameters. A raw constructor is
/// intentionally absent once the parser lands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Expr {
    sql: String,
}

impl Expr {
    /// Creates an expression from already-rendered SQL.
    ///
    /// This is a temporary M0 escape hatch used by the bootstrap/health path.
    /// M2 replaces it with the real AST-backed constructors.
    #[doc(hidden)]
    pub fn raw(sql: impl Into<String>) -> Self {
        Self { sql: sql.into() }
    }

    /// Combines two predicates with `AND`.
    #[must_use]
    pub fn and(self, other: Self) -> Self {
        Self {
            sql: format!("({}) AND ({})", self.sql, other.sql),
        }
    }

    /// Combines two predicates with `OR`.
    #[must_use]
    pub fn or(self, other: Self) -> Self {
        Self {
            sql: format!("({}) OR ({})", self.sql, other.sql),
        }
    }

    /// Rendered SQL. The core quotes identifiers and binds values before use.
    #[must_use]
    pub fn as_sql(&self) -> &str {
        &self.sql
    }

    /// Returns `true` when the expression is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sql.trim().is_empty()
    }
}

/// Errors produced while parsing or rendering a filter expression.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FilterError {
    /// The input ended before a complete expression was parsed.
    #[error("unexpected end of filter expression")]
    UnexpectedEnd,
    /// A token was not valid at this position.
    #[error("unexpected token `{token}` at position {offset}")]
    UnexpectedToken {
        /// Offending token text.
        token: String,
        /// Byte offset in the original input.
        offset: usize,
    },
    /// The expression is syntactically valid but not supported yet.
    #[error("unsupported filter feature: {0}")]
    Unsupported(&'static str),
}

/// Parses a PocketBase filter expression.
///
/// M2 implements the full grammar. Until then the function fails explicitly
/// instead of silently accepting input.
pub fn parse(_input: &str) -> Result<Expr, FilterError> {
    Err(FilterError::Unsupported(
        "filter parser lands in milestone M2",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn and_or_compose_structurally() {
        let a = Expr::raw("a = 1");
        let b = Expr::raw("b = 2");
        assert_eq!(a.clone().and(b.clone()).as_sql(), "(a = 1) AND (b = 2)");
        assert_eq!(a.or(b).as_sql(), "(a = 1) OR (b = 2)");
    }

    #[test]
    fn parser_reports_unsupported_in_m0() {
        assert!(matches!(
            parse("title = 'x'"),
            Err(FilterError::Unsupported(_))
        ));
    }
}
