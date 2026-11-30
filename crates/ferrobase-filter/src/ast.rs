//! Abstract syntax tree for PocketBase filter expressions.
//!
//! The tree is the result of [`crate::parse`] and the input to
//! [`crate::Expr::compile`]. Operands keep the raw shape written by the caller
//! (dotted paths, modifiers, macros); the SQL meaning is supplied by a
//! [`crate::Resolver`] at render time.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How two filter expressions are combined.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogicalOp {
    /// `&&` — logical conjunction.
    And,
    /// `||` — logical disjunction.
    Or,
}

impl LogicalOp {
    /// Returns the operator as written in a filter (`&&` or `||`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::And => "&&",
            Self::Or => "||",
        }
    }

    /// Returns the SQL keyword (`AND` or `OR`).
    #[must_use]
    pub fn as_sql(self) -> &'static str {
        match self {
            Self::And => "AND",
            Self::Or => "OR",
        }
    }
}

/// A comparison operator supported by the filter DSL.
///
/// The `Any*` variants mirror PocketBase's `?` operators (for example `?=` is
/// "any/at-least-one-of equal") and are rendered against multi-value fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompareOp {
    /// `=`
    Eq,
    /// `!=`
    Neq,
    /// `>`
    Greater,
    /// `>=`
    GreaterEq,
    /// `<`
    Less,
    /// `<=`
    LessEq,
    /// `~` (case-insensitive LIKE/contains)
    Like,
    /// `!~` (NOT LIKE/contains)
    NotLike,
    /// `?=` any equal
    AnyEq,
    /// `?!=` any not equal
    AnyNeq,
    /// `?>` any greater
    AnyGreater,
    /// `?>=` any greater or equal
    AnyGreaterEq,
    /// `?<` any less
    AnyLess,
    /// `?<=` any less or equal
    AnyLessEq,
    /// `?~` any like
    AnyLike,
    /// `?!~` any not like
    AnyNotLike,
}

impl CompareOp {
    /// Parses an operator symbol exactly as written in a filter.
    #[must_use]
    pub fn from_symbol(symbol: &str) -> Option<Self> {
        let op = match symbol {
            "=" => Self::Eq,
            "!=" => Self::Neq,
            ">" => Self::Greater,
            ">=" => Self::GreaterEq,
            "<" => Self::Less,
            "<=" => Self::LessEq,
            "~" => Self::Like,
            "!~" => Self::NotLike,
            "?=" => Self::AnyEq,
            "?!=" => Self::AnyNeq,
            "?>" => Self::AnyGreater,
            "?>=" => Self::AnyGreaterEq,
            "?<" => Self::AnyLess,
            "?<=" => Self::AnyLessEq,
            "?~" => Self::AnyLike,
            "?!~" => Self::AnyNotLike,
            _ => return None,
        };
        Some(op)
    }

    /// Returns the operator as written in a filter.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::Neq => "!=",
            Self::Greater => ">",
            Self::GreaterEq => ">=",
            Self::Less => "<",
            Self::LessEq => "<=",
            Self::Like => "~",
            Self::NotLike => "!~",
            Self::AnyEq => "?=",
            Self::AnyNeq => "?!=",
            Self::AnyGreater => "?>",
            Self::AnyGreaterEq => "?>=",
            Self::AnyLess => "?<",
            Self::AnyLessEq => "?<=",
            Self::AnyLike => "?~",
            Self::AnyNotLike => "?!~",
        }
    }

    /// Returns `true` for the `?` ("any") operator family.
    #[must_use]
    pub fn is_any(self) -> bool {
        matches!(
            self,
            Self::AnyEq
                | Self::AnyNeq
                | Self::AnyGreater
                | Self::AnyGreaterEq
                | Self::AnyLess
                | Self::AnyLessEq
                | Self::AnyLike
                | Self::AnyNotLike
        )
    }

    /// Returns the non-`?` operator with the same comparison semantics.
    #[must_use]
    pub fn plain(self) -> Self {
        match self {
            Self::AnyEq => Self::Eq,
            Self::AnyNeq => Self::Neq,
            Self::AnyGreater => Self::Greater,
            Self::AnyGreaterEq => Self::GreaterEq,
            Self::AnyLess => Self::Less,
            Self::AnyLessEq => Self::LessEq,
            Self::AnyLike => Self::Like,
            Self::AnyNotLike => Self::NotLike,
            other => other,
        }
    }
}

/// A field modifier such as `title:lower`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Modifier {
    /// `:lower` — lowercases the operand (`LOWER(...)`).
    Lower,
    /// `:upper` — uppercases the operand (`UPPER(...)`).
    Upper,
    /// `:each` — compares against every element of a JSON array.
    Each,
    /// `:length` — length of a text or JSON array value.
    Length,
    /// `:isset` — `true` when the operand is not `NULL`.
    Isset,
    /// `:changed` — delegated to the resolver (request-body / update rules).
    Changed,
    /// `:excerpt(max[, ellipsis])` — truncates a value to `max` characters.
    Excerpt {
        /// Maximum number of characters to keep.
        max: u32,
        /// Optional suffix appended when the value was truncated.
        ellipsis: Option<String>,
    },
}

impl Modifier {
    /// Returns the modifier without arguments, for example `:lower`.
    #[must_use]
    pub fn canonical_suffix(&self) -> String {
        match self {
            Self::Lower => ":lower".to_string(),
            Self::Upper => ":upper".to_string(),
            Self::Each => ":each".to_string(),
            Self::Length => ":length".to_string(),
            Self::Isset => ":isset".to_string(),
            Self::Changed => ":changed".to_string(),
            Self::Excerpt { max, ellipsis } => match ellipsis {
                Some(ellipsis) => {
                    format!(":excerpt({max}, '{}')", ellipsis.replace('\'', "''"))
                }
                None => format!(":excerpt({max})"),
            },
        }
    }
}

/// A dotted field reference, for example `rel.user.name:lower`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldRef {
    /// Path segments as written, without the modifier.
    pub path: Vec<String>,
    /// Optional field modifier.
    pub modifier: Option<Modifier>,
    /// Byte offset of the identifier in the original filter.
    pub offset: usize,
}

impl FieldRef {
    /// Returns the dotted identifier without the modifier.
    #[must_use]
    pub fn identifier(&self) -> String {
        self.path.join(".")
    }
}

/// Time based macros supported by PocketBase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimeMacro {
    /// `@now`
    Now,
    /// `@yesterday`
    Yesterday,
    /// `@tomorrow`
    Tomorrow,
    /// `@second`
    Second,
    /// `@minute`
    Minute,
    /// `@hour`
    Hour,
    /// `@day`
    Day,
    /// `@month`
    Month,
    /// `@weekday`
    Weekday,
    /// `@year`
    Year,
    /// `@todayStart`
    TodayStart,
    /// `@todayEnd`
    TodayEnd,
    /// `@monthStart`
    MonthStart,
    /// `@monthEnd`
    MonthEnd,
    /// `@yearStart`
    YearStart,
    /// `@yearEnd`
    YearEnd,
}

impl TimeMacro {
    /// Returns the macro including the leading `@`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Now => "@now",
            Self::Yesterday => "@yesterday",
            Self::Tomorrow => "@tomorrow",
            Self::Second => "@second",
            Self::Minute => "@minute",
            Self::Hour => "@hour",
            Self::Day => "@day",
            Self::Month => "@month",
            Self::Weekday => "@weekday",
            Self::Year => "@year",
            Self::TodayStart => "@todayStart",
            Self::TodayEnd => "@todayEnd",
            Self::MonthStart => "@monthStart",
            Self::MonthEnd => "@monthEnd",
            Self::YearStart => "@yearStart",
            Self::YearEnd => "@yearEnd",
        }
    }

    /// Parses a time macro name (including the leading `@`).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        let macro_ = match name {
            "@now" => Self::Now,
            "@yesterday" => Self::Yesterday,
            "@tomorrow" => Self::Tomorrow,
            "@second" => Self::Second,
            "@minute" => Self::Minute,
            "@hour" => Self::Hour,
            "@day" => Self::Day,
            "@month" => Self::Month,
            "@weekday" => Self::Weekday,
            "@year" => Self::Year,
            "@todayStart" => Self::TodayStart,
            "@todayEnd" => Self::TodayEnd,
            "@monthStart" => Self::MonthStart,
            "@monthEnd" => Self::MonthEnd,
            "@yearStart" => Self::YearStart,
            "@yearEnd" => Self::YearEnd,
            _ => return None,
        };
        Some(macro_)
    }
}

/// The kind of a `@` macro.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MacroKind {
    /// A built-in time macro such as `@now`.
    Time(TimeMacro),
    /// `@request.<root>[.<path>...]`, for example `@request.auth.id`.
    Request {
        /// One of `context`, `method`, `auth`, `body`, `query`, `headers`.
        root: String,
        /// Remaining path segments.
        path: Vec<String>,
    },
    /// `@collection.<name>[:alias][.<path>...]`.
    Collection {
        /// Collection name or id.
        collection: String,
        /// Optional table alias requested by the filter author.
        alias: Option<String>,
        /// Field path inside the collection.
        path: Vec<String>,
    },
}

/// A macro operand such as `@now`, `@request.auth.id` or `@collection.users.name`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacroRef {
    /// Parsed macro kind.
    pub kind: MacroKind,
    /// Optional field modifier.
    pub modifier: Option<Modifier>,
    /// Byte offset of the macro in the original filter.
    pub offset: usize,
}

impl MacroRef {
    /// Returns the canonical macro text without a modifier.
    #[must_use]
    pub fn canonical(&self) -> String {
        match &self.kind {
            MacroKind::Time(time) => time.as_str().to_string(),
            MacroKind::Request { root, path } => {
                if path.is_empty() {
                    format!("@request.{root}")
                } else {
                    format!("@request.{root}.{}", path.join("."))
                }
            }
            MacroKind::Collection {
                collection,
                alias,
                path,
            } => {
                let mut out = format!("@collection.{collection}");
                if let Some(alias) = alias {
                    out.push(':');
                    out.push_str(alias);
                }
                for segment in path {
                    out.push('.');
                    out.push_str(segment);
                }
                out
            }
        }
    }

    /// Returns the canonical macro text including its modifier.
    #[must_use]
    pub fn canonical_with_modifier(&self) -> String {
        let mut out = self.canonical();
        if let Some(modifier) = &self.modifier {
            out.push_str(&modifier.canonical_suffix());
        }
        out
    }
}

/// A numeric literal.
///
/// The raw text is preserved so the AST stays `Eq` and round-trips exactly;
/// call [`NumberLiteral::to_json_value`] to get the bound parameter value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NumberLiteral {
    raw: String,
}

impl NumberLiteral {
    /// Creates a numeric literal from already validated text.
    #[must_use]
    pub fn new(raw: impl Into<String>) -> Self {
        Self { raw: raw.into() }
    }

    /// Returns the literal as written in the filter.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// Converts the literal into a JSON number.
    ///
    /// Integers that fit in `i64` stay integers; everything else becomes a
    /// float. Invalid text (which the parser never produces) becomes `0`.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        if self.raw.contains('.') {
            return self
                .as_f64()
                .and_then(serde_json::Number::from_f64)
                .map_or_else(|| Value::from(0), Value::Number);
        }
        if let Ok(int) = self.raw.parse::<i64>() {
            return Value::from(int);
        }
        self.as_f64()
            .and_then(serde_json::Number::from_f64)
            .map_or_else(|| Value::from(0), Value::Number)
    }

    /// Returns the literal as `f64`.
    #[must_use]
    pub fn as_f64(&self) -> Option<f64> {
        let normalized;
        let text = if let Some(rest) = self.raw.strip_prefix("-.") {
            normalized = format!("-0.{rest}");
            normalized.as_str()
        } else if let Some(rest) = self.raw.strip_prefix('.') {
            normalized = format!("0.{rest}");
            normalized.as_str()
        } else {
            self.raw.as_str()
        };
        text.parse::<f64>().ok()
    }
}

/// A function call operand such as `strftime('%Y', created)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionCall {
    /// Function name as written.
    pub name: String,
    /// Arguments in source order.
    pub args: Vec<Operand>,
    /// Byte offset of the function name in the original filter.
    pub offset: usize,
}

/// A single filter operand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Operand {
    /// A field reference (`title`, `rel.name:lower`, ...).
    Field(FieldRef),
    /// A macro (`@now`, `@request.auth.id`, ...).
    Macro(MacroRef),
    /// A quoted string.
    String(String),
    /// A numeric literal.
    Number(NumberLiteral),
    /// `true` or `false`.
    Bool {
        /// The parsed value.
        value: bool,
        /// Byte offset of the literal.
        offset: usize,
    },
    /// `null`.
    Null {
        /// Byte offset of the literal.
        offset: usize,
    },
    /// A function call.
    Function(FunctionCall),
}

/// A single `left op right` comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comparison {
    /// Left operand.
    pub left: Operand,
    /// Comparison operator.
    pub op: CompareOp,
    /// Right operand.
    pub right: Operand,
    /// Byte offset of the operator.
    pub offset: usize,
}

/// A parsed filter expression.
///
/// `&&` binds tighter than `||` and both are left-associative, which matches
/// the SQL that PocketBase builds from the flat `fexpr` token stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Filter {
    /// A leaf comparison.
    Comparison(Box<Comparison>),
    /// Two filters combined with `&&` or `||`.
    Logical {
        /// Logical operator.
        op: LogicalOp,
        /// Left-hand side.
        left: Box<Filter>,
        /// Right-hand side.
        right: Box<Filter>,
    },
}

/// Internal representation of an [`crate::Expr`]: raw trusted SQL, a parsed
/// filter, or a logical composition of any of those.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ExprNode {
    /// Raw SQL supplied through [`crate::Expr::raw`].
    Raw(String),
    /// A parsed filter.
    Parsed(Box<Filter>),
    /// `(left) AND (right)`.
    And(Box<ExprNode>, Box<ExprNode>),
    /// `(left) OR (right)`.
    Or(Box<ExprNode>, Box<ExprNode>),
}
