//! PocketBase-compatible filter expressions for Ferrobase.
//!
//! This crate implements PocketBase's filter DSL as a standalone library:
//!
//! ```text
//! input -> tokens -> AST -> resolver -> SQLite SQL + bound parameters
//! ```
//!
//! The public entry point is [`parse`], which returns an opaque [`Expr`]. The
//! expression can be combined with [`Expr::and`] / [`Expr::or`] and rendered with
//! [`Expr::to_sql`] using a caller supplied [`Resolver`]:
//!
//! ```
//! use ferrobase_filter::{Expr, SimpleResolver};
//! use serde_json::json;
//!
//! let expr = ferrobase_filter::parse("title = 'hello' && views > 3").unwrap();
//! let mut resolver = SimpleResolver::new().with_column("title", "\"title\"");
//! let (sql, params) = expr.to_sql(&mut resolver).unwrap();
//! assert_eq!(sql, "(\"title\" = ? AND \"views\" > ?)");
//! assert_eq!(params, vec![json!("hello"), json!(3)]);
//! ```
//!
//! The crate has no dependency on `ferrobase-core`: collection metadata,
//! relation joins and `@request.*` values are supplied by the [`Resolver`], so
//! the same compiler serves record filters and collection rules.
//!
//! # Compatibility notes
//!
//! * `&&` and `||` follow PocketBase's observable precedence: `&&` binds
//!   tighter (`||` is lower), which is what SQLite does with the flat SQL text
//!   PocketBase builds.
//! * PocketBase v0.42.3 modifiers `:lower`, `:each`, `:length`, `:isset` and
//!   `:changed` are supported. `:upper` and `:excerpt(max[, ellipsis])` are
//!   accepted as extensions (`:excerpt` is PocketBase's fields-picker modifier,
//!   not a filter modifier).
//! * `?` ("any") operators on fields the resolver marks
//!   [`ResolvedField::with_multi_value`] are rendered as `json_each` subqueries
//!   (a resolver-supplied convenience for non-path multi values). Path-based
//!   multi values instead follow PocketBase's multi-match subqueries.
//! * `:each` on a multi-value field is "all values match" (Go's
//!   `MultiValuer` rule): `=` requires at least one element to match and no
//!   element to differ, `!=` is vacuously true for an empty array, and the
//!   modifier is ignored on scalars and plain relation-path leaves.
//! * `strftime(format, time[, modifiers...])` and
//!   `geoDistance(lonA, latA, lonB, latB)` are rendered locally, including
//!   relation-path arguments and Go's null/parameter behavior.
//! * A resolver can return [`ResolvedField::with_relation_path`] for dotted
//!   relation paths. The renderer then evaluates the comparison inside a
//!   correlated `LEFT JOIN` product and reproduces PocketBase's semantics:
//!   `?` operators match at least one related value, every other operator
//!   requires all related values to match, and an empty relation compares
//!   using its `NULL`-extended row. Comparisons in one `&&` chain share the
//!   same join product, so two predicates on the same relation must be
//!   satisfied by one related row (Go's outer-join semantics).
//! * `@collection.*` and `@request.*` carry no hidden app state. A resolver
//!   binds them to SQL/parameters (see [`SimpleResolver::bind_macro`]); time
//!   macros such as `@now` are bound the same way so the caller controls the
//!   clock.

mod ast;
mod lexer;
mod parser;
mod render;
mod resolver;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use ast::{
    CompareOp, Comparison, FieldRef, Filter, FunctionCall, LogicalOp, MacroKind, MacroRef,
    Modifier, NumberLiteral, Operand, TimeMacro,
};
pub use resolver::{
    Join, NullFallback, RelationConstraint, RelationJoin, RelationPath, ResolvedField, Resolver,
    SimpleResolver, quote_identifier, quote_path,
};

pub(crate) use ast::ExprNode;

/// The result of rendering an expression with a [`Resolver`].
#[derive(Debug, Clone, PartialEq)]
pub struct Compiled {
    /// SQL predicate with `?` placeholders.
    pub sql: String,
    /// Bound parameter values, in placeholder order.
    pub params: Vec<Value>,
    /// Joins required by relation paths or `@collection.*` macros.
    ///
    /// Joins are de-duplicated by alias. The caller is responsible for adding
    /// them (`LEFT JOIN <table> <alias> ON <on>`) to the surrounding query.
    pub joins: Vec<Join>,
}

/// An opaque, composable SQL predicate.
///
/// Expressions produced by [`parse`] are syntax trees: they never interpolate
/// user values into SQL. Call [`Expr::to_sql`] (or [`Expr::compile`]) with a
/// [`Resolver`] to obtain executable SQLite SQL and bound parameters.
///
/// Values are **not** interpolated by callers: constructors build the predicate
/// tree, and the core renders it with bound parameters. A raw constructor is
/// intentionally absent from the supported surface; [`Expr::raw`] exists only
/// as a `doc(hidden)` bootstrap escape hatch for the integration layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Expr {
    node: ExprNode,
    sql: String,
}

impl Expr {
    /// Creates an expression from already-rendered SQL.
    ///
    /// This is a temporary M0 escape hatch used by the bootstrap/health path and
    /// by the integration layer when composing trusted SQL fragments. It does
    /// not accept user input.
    #[doc(hidden)]
    pub fn raw(sql: impl Into<String>) -> Self {
        let sql = sql.into();
        Self {
            node: ExprNode::Raw(sql.clone()),
            sql,
        }
    }

    /// Wraps an already parsed [`Filter`] in an expression.
    #[must_use]
    pub fn from_filter(filter: Filter) -> Self {
        let sql = render::display_filter(&filter);
        Self {
            node: ExprNode::Parsed(Box::new(filter)),
            sql,
        }
    }

    /// Combines two predicates with `AND`.
    #[must_use]
    pub fn and(self, other: Self) -> Self {
        let sql = format!("({}) AND ({})", self.sql, other.sql);
        Self {
            node: ExprNode::And(Box::new(self.node), Box::new(other.node)),
            sql,
        }
    }

    /// Combines two predicates with `OR`.
    #[must_use]
    pub fn or(self, other: Self) -> Self {
        let sql = format!("({}) OR ({})", self.sql, other.sql);
        Self {
            node: ExprNode::Or(Box::new(self.node), Box::new(other.node)),
            sql,
        }
    }

    /// Rendered SQL representation.
    ///
    /// For expressions created with [`Expr::raw`] this is the original SQL. For
    /// parsed expressions it is a **display-only** rendering: identifiers are
    /// quoted, values are inlined and macros stay as readable placeholders such
    /// as `@request.auth.id`. It is not executable; use [`Expr::to_sql`] for
    /// that.
    #[must_use]
    pub fn as_sql(&self) -> &str {
        &self.sql
    }

    /// Returns `true` when the expression is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sql.trim().is_empty()
    }

    /// Renders the expression to SQLite SQL and bound parameters.
    ///
    /// Joins collected from the resolver are discarded; use [`Expr::compile`] to
    /// retrieve them.
    pub fn to_sql(
        &self,
        resolver: &mut impl Resolver,
    ) -> Result<(String, Vec<Value>), FilterError> {
        let compiled = self.compile(resolver)?;
        Ok((compiled.sql, compiled.params))
    }

    /// Renders the expression to SQL, bound parameters and join registrations.
    pub fn compile(&self, resolver: &mut impl Resolver) -> Result<Compiled, FilterError> {
        render::Renderer::new(resolver).compile(&self.node)
    }
}

impl std::fmt::Display for Expr {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_sql())
    }
}

/// Errors produced while parsing or rendering a filter expression.
///
/// Every syntax error carries the byte offset in the original filter input.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FilterError {
    /// The filter is empty (or consists only of whitespace and comments).
    #[error("empty filter expression at byte {offset}")]
    Empty {
        /// Byte offset in the original input.
        offset: usize,
    },
    /// The input ended before a complete expression was parsed.
    #[error("unexpected end of filter expression at byte {offset}")]
    UnexpectedEnd {
        /// Byte offset in the original input.
        offset: usize,
    },
    /// A token was not valid at this position.
    #[error("unexpected token `{token}` at byte {offset}")]
    UnexpectedToken {
        /// Offending token text.
        token: String,
        /// Byte offset in the original input.
        offset: usize,
    },
    /// A character is not part of the filter language.
    #[error("unexpected character `{character}` at byte {offset}")]
    UnexpectedCharacter {
        /// Offending character.
        character: String,
        /// Byte offset in the original input.
        offset: usize,
    },
    /// Generic syntax error with a readable message.
    #[error("{message} at byte {offset}")]
    Syntax {
        /// Human readable explanation.
        message: String,
        /// Byte offset in the original input.
        offset: usize,
    },
    /// A numeric literal was malformed (`-` or a trailing dot).
    #[error("invalid number `{literal}` at byte {offset}")]
    InvalidNumber {
        /// Offending literal.
        literal: String,
        /// Byte offset in the original input.
        offset: usize,
    },
    /// A quoted string was not terminated.
    #[error("unterminated string literal starting at byte {offset}")]
    UnterminatedString {
        /// Unconsumed literal, including the opening quote (Go's token
        /// literal, used verbatim in `invalid quoted text %q`).
        literal: String,
        /// Byte offset of the opening quote.
        offset: usize,
    },
    /// A field modifier is unknown.
    #[error("unknown field modifier `:{modifier}` at byte {offset}")]
    UnknownModifier {
        /// Modifier name without the leading colon.
        modifier: String,
        /// Byte offset in the original input.
        offset: usize,
    },
    /// A macro is structurally invalid or unknown.
    #[error("invalid filter macro `{literal}` at byte {offset}")]
    InvalidMacro {
        /// Macro text as written.
        literal: String,
        /// Byte offset in the original input.
        offset: usize,
    },
    /// The resolver rejected an identifier.
    #[error("unresolved filter identifier `{identifier}` at byte {offset}")]
    UnresolvedIdentifier {
        /// Rejected identifier.
        identifier: String,
        /// Byte offset in the original input.
        offset: usize,
    },
    /// The resolver rejected a plain field identifier, reported with Go's
    /// `SimpleFieldResolver` wording (`failed to resolve field "x"`).
    ///
    /// The log filter resolver uses this variant: PocketBase renders a log
    /// `?filter=` against `search.SimpleFieldResolver`, whose diagnostic
    /// differs from the record field resolver's `unknown field`.
    #[error("failed to resolve field \"{identifier}\"")]
    UnresolvedField {
        /// Rejected identifier.
        identifier: String,
    },
    /// The resolver rejected a macro.
    #[error("unresolved filter macro `{macro_name}` at byte {offset}")]
    UnresolvedMacro {
        /// Canonical macro name.
        macro_name: String,
        /// Byte offset in the original input.
        offset: usize,
    },
    /// The resolver does not support a function.
    #[error("unsupported filter function `{name}`")]
    UnsupportedFunction {
        /// Function name.
        name: String,
    },
    /// The expression uses a feature this crate does not implement.
    #[error("unsupported filter feature: {0}")]
    Unsupported(&'static str),
    /// The resolver rejected a reference to a hidden (non-filterable) field.
    ///
    /// PocketBase raises this from its `RecordFieldResolver` when
    /// `allowHiddenFields` is disabled, which is the case for client-side
    /// `?filter=`/`?sort=` parameters requested by non-superusers.
    #[error("non-filterable field `{name}`")]
    NonFilterableField {
        /// Rejected field name.
        name: String,
    },
    /// The resolver rejected a join to a collection without a list rule.
    ///
    /// PocketBase's `RecordFieldResolver.registerJoin` applies the same
    /// `allowHiddenFields` gate to whole joined collections: a non-superuser
    /// client filter may not traverse a relation (or `@collection.*` join)
    /// whose collection has a `nil` `listRule`, because its records would
    /// otherwise be readable without the collection's own restriction.
    #[error(
        "\"{name}\" fields can be accessed only when allowHiddenFields is enabled or by superusers"
    )]
    NonFilterableCollection {
        /// Joined collection name.
        name: String,
    },
    /// An operand could not be resolved while rendering a comparison.
    ///
    /// Go's `resolveTokenizedExpr` wraps the resolver error with the operand
    /// side and literal: `invalid left operand "x" - unknown field "x"`.
    #[error("invalid {side} operand {literal:?} - {reason}")]
    InvalidOperand {
        /// `left` or `right`.
        side: &'static str,
        /// Operand text as written.
        literal: String,
        /// Underlying resolution failure.
        reason: String,
    },
}

impl FilterError {
    /// Returns the byte offset associated with the error, when known.
    #[must_use]
    pub fn offset(&self) -> Option<usize> {
        match self {
            Self::Empty { offset }
            | Self::UnexpectedEnd { offset }
            | Self::UnexpectedToken { offset, .. }
            | Self::UnexpectedCharacter { offset, .. }
            | Self::Syntax { offset, .. }
            | Self::InvalidNumber { offset, .. }
            | Self::UnterminatedString { offset, .. }
            | Self::UnknownModifier { offset, .. }
            | Self::InvalidMacro { offset, .. }
            | Self::UnresolvedIdentifier { offset, .. }
            | Self::UnresolvedMacro { offset, .. } => Some(*offset),
            Self::UnsupportedFunction { .. }
            | Self::Unsupported(_)
            | Self::UnresolvedField { .. }
            | Self::NonFilterableField { .. }
            | Self::NonFilterableCollection { .. }
            | Self::InvalidOperand { .. } => None,
        }
    }

    /// Renders the failure the way Go's `fexpr` scanner/parser and PocketBase's
    /// field resolvers do.
    ///
    /// PocketBase logs the wrapped error text as the request log's `details`
    /// attribute (`logger.normalizeLogAttrValue` calls `err.Error()` on the
    /// `ApiError.RawData()`), so matching these strings is observable through
    /// `GET /api/logs`. Go's messages never contain byte offsets; this method
    /// therefore reconstructs the equivalent text instead of using
    /// [`std::fmt::Display`].
    #[must_use]
    pub fn go_message(&self) -> String {
        match self {
            Self::Empty { .. } => "empty filter expression".to_owned(),
            Self::UnexpectedEnd { .. } => "invalid or incomplete filter expression".to_owned(),
            Self::UnexpectedToken { token, .. } => go_unexpected_token(token),
            Self::UnexpectedCharacter { character, .. } => {
                format!("unexpected character {}", go_rune_quote(character))
            }
            Self::Syntax { message, .. } => go_syntax_message(message),
            Self::InvalidNumber { literal, .. } => format!("invalid number {literal:?}"),
            Self::UnterminatedString { literal, .. } => {
                format!("invalid quoted text {literal:?}")
            }
            Self::UnknownModifier { modifier, .. } => {
                format!("unknown modifier in {:?}", format!(":{modifier}"))
            }
            Self::InvalidMacro { literal, .. } => {
                format!("failed to resolve field {literal:?}")
            }
            Self::UnresolvedIdentifier { identifier, .. } => {
                format!("unknown field {identifier:?}")
            }
            Self::UnresolvedField { identifier } => {
                format!("failed to resolve field {identifier:?}")
            }
            Self::UnresolvedMacro { macro_name, .. } => {
                format!("failed to resolve field {macro_name:?}")
            }
            Self::NonFilterableField { name } => format!("non-filterable field {name:?}"),
            Self::NonFilterableCollection { name } => format!(
                "{name:?} fields can be accessed only when allowHiddenFields is enabled or by superusers"
            ),
            Self::InvalidOperand { .. } => self.to_string(),
            Self::UnsupportedFunction { name } => format!("unsupported function {name:?}"),
            Self::Unsupported(message) => (*message).to_owned(),
        }
    }

    /// Attaches a resolver-supplied byte offset when the error has none yet.
    pub(crate) fn with_offset(self, offset: usize) -> Self {
        match self {
            Self::UnresolvedIdentifier {
                identifier,
                offset: 0,
            } => Self::UnresolvedIdentifier { identifier, offset },
            Self::UnresolvedMacro {
                macro_name,
                offset: 0,
            } => Self::UnresolvedMacro { macro_name, offset },
            other => other,
        }
    }
}

/// Go `%q` for a single-rune scanner token (`unexpected character ')'`).
fn go_rune_quote(value: &str) -> String {
    let mut chars = value.chars();
    let (Some(ch), None) = (chars.next(), chars.next()) else {
        return format!("{value:?}");
    };
    match ch {
        '\'' => "'\\''".to_owned(),
        '\\' => "'\\\\'".to_owned(),
        '\n' => "'\\n'".to_owned(),
        '\r' => "'\\r'".to_owned(),
        '\t' => "'\\t'".to_owned(),
        ch if ch.is_control() => format!("'\\u{{{:x}}}'", ch as u32),
        ch => format!("'{ch}'"),
    }
}

/// Guesses the Go token type name used in `expected ... got %q (%s)`.
fn go_token_type(token: &str) -> &'static str {
    if token.starts_with('\'') || token.starts_with('"') {
        "text"
    } else if token.parse::<f64>().is_ok() {
        "number"
    } else {
        "identifier"
    }
}

/// Go's parser error for a token that cannot start or continue an expression.
fn go_unexpected_token(token: &str) -> String {
    let mut chars = token.chars();
    if let (Some(ch), None) = (chars.next(), chars.next())
        && !ch.is_alphanumeric()
        && ch != '_'
    {
        return format!("unexpected character {}", go_rune_quote(token));
    }
    format!(
        "expected && or ||, got {token:?} ({})",
        go_token_type(token)
    )
}

/// Rewrites the parser's private syntax messages into Go's `fexpr` wording.
fn go_syntax_message(message: &str) -> String {
    if let Some(rest) = message.strip_prefix("invalid operator `")
        && let Some(op) = rest.strip_suffix('`')
    {
        return format!("invalid sign operator {op:?}");
    }
    if let Some(rest) = message.strip_prefix("invalid join operator `")
        && let Some((op, _)) = rest.split_once('`')
    {
        return format!("invalid join operator {op:?}");
    }
    if message == "invalid comment; expected `//`" {
        return "invalid comment".to_owned();
    }
    if let Some(rest) = message.strip_prefix("invalid identifier `")
        && let Some(identifier) = rest.strip_suffix('`')
    {
        return format!("invalid identifier {identifier:?}");
    }
    if let Some(rest) = message.strip_prefix("expected an operator, found `")
        && let Some(token) = rest.strip_suffix('`')
    {
        return format!(
            "expected a sign operator, got {token:?} ({})",
            go_token_type(token)
        );
    }
    message.to_owned()
}

/// Parses a PocketBase filter expression.
///
/// # Errors
///
/// Returns a [`FilterError`] with a byte offset for empty input, invalid
/// syntax, unknown modifiers/macros and trailing tokens. Parsing never panics
/// on user input.
pub fn parse(input: &str) -> Result<Expr, FilterError> {
    let filter = parser::parse_filter(input)?;
    Ok(Expr::from_filter(filter))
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
    fn raw_expression_renders_itself() {
        let expr = Expr::raw("a = 1");
        let mut resolver = SimpleResolver::new();
        let (sql, params) = expr.to_sql(&mut resolver).expect("raw expression");
        assert_eq!(sql, "a = 1");
        assert!(params.is_empty());
    }

    #[test]
    fn empty_raw_expression_is_empty() {
        assert!(Expr::raw("   ").is_empty());
        assert!(!Expr::raw("a = 1").is_empty());
    }

    /// Strings captured from the Go oracle (`pocketbase-go v0.42.3`), which
    /// logs the raw `ApiError.RawData()` error text as the request log's
    /// `details` attribute.
    #[test]
    fn go_messages_match_the_oracle() {
        let compile = |input: &str| {
            let mut resolver = SimpleResolver::strict().with_column("level", "\"level\"");
            match parse(input) {
                Ok(expr) => expr
                    .compile(&mut resolver)
                    .expect_err("filter must fail")
                    .go_message(),
                Err(error) => error.go_message(),
            }
        };

        for (input, expected) in [
            (
                "nope=1",
                "invalid left operand \"nope\" - unknown field \"nope\"",
            ),
            (
                "1=nope",
                "invalid right operand \"nope\" - unknown field \"nope\"",
            ),
            ("level>>8", "invalid sign operator \">>\""),
            ("level>=1 & 2", "invalid join operator \"&\""),
            ("level>=", "invalid or incomplete filter expression"),
            (
                "(level=1",
                "invalid formatted group - missing 1 closing bracket(s)",
            ),
            (
                "((level=1",
                "invalid formatted group - missing 2 closing bracket(s)",
            ),
            ("level=1)", "unexpected character ')'"),
            ("{}", "unexpected character '{'"),
            ("level=1.2.3", "unexpected character '.'"),
            (
                "level=\"unterminated",
                "invalid quoted text \"\\\"unterminated\"",
            ),
            ("level=0x", "expected && or ||, got \"x\" (identifier)"),
            ("level=1 2", "expected && or ||, got \"2\" (number)"),
            (
                "level in (1,2)",
                "expected a sign operator, got \"in\" (identifier)",
            ),
            ("level=1,", "unexpected character ','"),
        ] {
            assert_eq!(compile(input), expected, "{input}");
        }
    }
}
