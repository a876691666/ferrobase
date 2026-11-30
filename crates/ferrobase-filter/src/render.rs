//! SQLite rendering for parsed filters and composed [`crate::Expr`] trees.
//!
//! All values become `?` placeholders; the only SQL text taken from the caller
//! is the resolver's output (trusted) and the `doc(hidden)` raw expression.

use serde_json::Value;

use crate::ast::{CompareOp, Filter, LogicalOp, Modifier, Operand};
use crate::resolver::{Join, NullFallback, ResolvedField, Resolver, quote_identifier};
use crate::{Compiled, ExprNode, FilterError};

/// Maximum depth accepted while rendering a composed expression tree.
const MAX_RENDER_DEPTH: usize = 2_048;

/// A SQL fragment with its bound parameters, in placeholder order.
#[derive(Debug, Default)]
struct Frag {
    sql: String,
    params: Vec<Value>,
}

impl Frag {
    fn new(sql: impl Into<String>) -> Self {
        Self {
            sql: sql.into(),
            params: Vec::new(),
        }
    }

    fn push(&mut self, other: Self) {
        self.sql.push_str(&other.sql);
        self.params.extend(other.params);
    }
}

/// A resolved operand, including the comparison-level hints the renderer needs.
#[derive(Debug)]
struct OperandSql {
    sql: String,
    params: Vec<Value>,
    null_fallback: NullFallback,
    multi_value: bool,
    each: Option<ArrayExpr>,
}

/// The array expression a `:each` modifier iterates over.
#[derive(Debug)]
struct ArrayExpr {
    sql: String,
    params: Vec<Value>,
}

impl OperandSql {
    fn bare(sql: String) -> Self {
        Self {
            sql,
            params: Vec::new(),
            null_fallback: NullFallback::Auto,
            multi_value: false,
            each: None,
        }
    }

    fn param(value: Value) -> Self {
        Self {
            sql: "?".to_string(),
            params: vec![value],
            null_fallback: NullFallback::Auto,
            multi_value: false,
            each: None,
        }
    }

    fn from_field(field: ResolvedField) -> Self {
        Self {
            sql: field.sql().to_string(),
            params: field.params().to_vec(),
            null_fallback: field.null_fallback(),
            multi_value: field.is_multi_value(),
            each: None,
        }
    }

    fn into_frag(self) -> Frag {
        Frag {
            sql: self.sql,
            params: self.params,
        }
    }

    fn wrap(self, f: impl FnOnce(&str) -> String) -> Self {
        let sql = f(&self.sql);
        Self {
            sql,
            params: self.params,
            null_fallback: self.null_fallback,
            multi_value: false,
            each: None,
        }
    }

    fn excerpt(self, max: u32, ellipsis: Option<&str>) -> Self {
        let mut sql = format!(
            "CASE WHEN LENGTH({}) > ? THEN SUBSTR({}, 1, ?)",
            self.sql, self.sql
        );
        let mut params = Vec::new();
        params.extend(self.params.iter().cloned());
        params.push(Value::from(max));
        params.extend(self.params.iter().cloned());
        params.push(Value::from(max));
        if let Some(ellipsis) = ellipsis {
            sql.push_str(" || ?");
            params.push(Value::from(ellipsis));
        }
        sql.push_str(&format!(" ELSE {} END", self.sql));
        params.extend(self.params.iter().cloned());
        Self {
            sql,
            params,
            null_fallback: self.null_fallback,
            multi_value: false,
            each: None,
        }
    }
}

/// Renders expression trees into SQL using a [`Resolver`].
pub(crate) struct Renderer<'a, R: Resolver + ?Sized> {
    resolver: &'a mut R,
    joins: Vec<Join>,
    alias_counter: usize,
}

impl<'a, R: Resolver + ?Sized> Renderer<'a, R> {
    pub fn new(resolver: &'a mut R) -> Self {
        Self {
            resolver,
            joins: Vec::new(),
            alias_counter: 0,
        }
    }

    /// Renders the root node and collects joins.
    pub fn compile(mut self, node: &ExprNode) -> Result<Compiled, FilterError> {
        let frag = self.render_node(node, 0)?;
        Ok(Compiled {
            sql: frag.sql,
            params: frag.params,
            joins: self.joins,
        })
    }

    fn next_alias(&mut self, kind: &str) -> String {
        let alias = format!("__fb_{kind}_{}", self.alias_counter);
        self.alias_counter += 1;
        alias
    }

    fn register(&mut self, field: &ResolvedField) {
        for join in field.joins() {
            if !self
                .joins
                .iter()
                .any(|existing| existing.alias == join.alias)
            {
                self.joins.push(join.clone());
            }
        }
    }

    fn render_node(&mut self, node: &ExprNode, depth: usize) -> Result<Frag, FilterError> {
        if depth > MAX_RENDER_DEPTH {
            return Err(FilterError::Unsupported(
                "composed filter expression is too deeply nested",
            ));
        }
        match node {
            ExprNode::Raw(sql) => Ok(Frag::new(sql.clone())),
            ExprNode::Parsed(filter) => self.render_filter(filter, depth),
            ExprNode::And(left, right) => {
                let left = self.render_node(left, depth + 1)?;
                let right = self.render_node(right, depth + 1)?;
                Ok(join_nodes(left, " AND ", right))
            }
            ExprNode::Or(left, right) => {
                let left = self.render_node(left, depth + 1)?;
                let right = self.render_node(right, depth + 1)?;
                Ok(join_nodes(left, " OR ", right))
            }
        }
    }

    fn render_filter(&mut self, filter: &Filter, depth: usize) -> Result<Frag, FilterError> {
        if depth > MAX_RENDER_DEPTH {
            return Err(FilterError::Unsupported(
                "filter expression is too deeply nested",
            ));
        }
        match filter {
            Filter::Comparison(comparison) => {
                let left = self.resolve_operand(&comparison.left)?;
                let right = self.resolve_operand(&comparison.right)?;
                self.render_cmp(comparison.op, left, right)
            }
            Filter::Logical { op, left, right } => {
                let left = self.render_filter(left, depth + 1)?;
                let right = self.render_filter(right, depth + 1)?;
                let keyword = match op {
                    LogicalOp::And => " AND ",
                    LogicalOp::Or => " OR ",
                };
                Ok(join_fragments(left, keyword, right))
            }
        }
    }

    fn resolve_operand(&mut self, operand: &Operand) -> Result<OperandSql, FilterError> {
        match operand {
            Operand::String(value) => Ok(OperandSql::param(Value::from(value.clone()))),
            Operand::Number(number) => Ok(OperandSql::param(number.to_json_value())),
            Operand::Bool { value, offset } => {
                let (identifier, literal) = if *value {
                    ("true", "1")
                } else {
                    ("false", "0")
                };
                self.resolve_keyword(identifier, literal, *offset)
            }
            Operand::Null { offset } => self.resolve_keyword("null", "NULL", *offset),
            Operand::Field(field_ref) => {
                let field = self
                    .resolver
                    .resolve_at(&field_ref.identifier(), field_ref.offset)?;
                self.register(&field);
                self.apply_modifier(field, field_ref.modifier.as_ref())
            }
            Operand::Macro(mac) => {
                let field = self
                    .resolver
                    .resolve_macro(mac)
                    .map_err(|error| error.with_offset(mac.offset))?;
                self.register(&field);
                if matches!(mac.modifier, Some(Modifier::Changed)) {
                    return Ok(OperandSql::from_field(field));
                }
                self.apply_modifier(field, mac.modifier.as_ref())
            }
            Operand::Function(call) => {
                let mut args = Vec::with_capacity(call.args.len());
                for arg in &call.args {
                    let operand = self.resolve_operand(arg)?;
                    if operand.each.is_some() {
                        return Err(FilterError::Unsupported(
                            "the `:each` modifier is not supported inside function arguments",
                        ));
                    }
                    args.push(
                        ResolvedField::expression(operand.sql)
                            .with_params(operand.params)
                            .with_null_fallback(operand.null_fallback)
                            .with_multi_value(operand.multi_value),
                    );
                }
                let field = self.resolver.resolve_function(&call.name, &args)?;
                self.register(&field);
                let mut params = Vec::new();
                for arg in &args {
                    params.extend(arg.params().iter().cloned());
                }
                params.extend(field.params().iter().cloned());
                Ok(OperandSql {
                    sql: field.sql().to_string(),
                    params,
                    null_fallback: field.null_fallback(),
                    multi_value: field.is_multi_value(),
                    each: None,
                })
            }
        }
    }

    /// Resolves a `true`/`false`/`null` keyword.
    ///
    /// PocketBase first asks the resolver (a field literally named `true` wins)
    /// and falls back to the SQL literal only when the identifier is unknown.
    fn resolve_keyword(
        &mut self,
        identifier: &str,
        literal: &str,
        offset: usize,
    ) -> Result<OperandSql, FilterError> {
        match self.resolver.resolve_at(identifier, offset) {
            Ok(field) => {
                self.register(&field);
                Ok(OperandSql::from_field(field))
            }
            Err(FilterError::UnresolvedIdentifier { .. }) => {
                Ok(OperandSql::bare(literal.to_string()))
            }
            Err(error) => Err(error),
        }
    }

    fn apply_modifier(
        &mut self,
        field: ResolvedField,
        modifier: Option<&Modifier>,
    ) -> Result<OperandSql, FilterError> {
        let base = OperandSql::from_field(field);
        let Some(modifier) = modifier else {
            return Ok(base);
        };
        match modifier {
            Modifier::Lower => Ok(base.wrap(|sql| format!("LOWER({sql})"))),
            Modifier::Upper => Ok(base.wrap(|sql| format!("UPPER({sql})"))),
            Modifier::Length => {
                let multi = base.multi_value;
                Ok(base.wrap(move |sql| {
                    if multi {
                        format!("json_array_length({sql})")
                    } else {
                        format!("LENGTH({sql})")
                    }
                }))
            }
            Modifier::Isset => Ok(base.wrap(|sql| format!("({sql} IS NOT NULL)"))),
            Modifier::Excerpt { max, ellipsis } => Ok(base.excerpt(*max, ellipsis.as_deref())),
            Modifier::Each => Ok(OperandSql {
                sql: String::new(),
                params: Vec::new(),
                null_fallback: base.null_fallback,
                multi_value: false,
                each: Some(ArrayExpr {
                    sql: base.sql,
                    params: base.params,
                }),
            }),
            Modifier::Changed => Err(FilterError::Unsupported(
                "the `:changed` modifier requires a context-aware resolver",
            )),
        }
    }

    fn render_cmp(
        &mut self,
        op: CompareOp,
        mut left: OperandSql,
        mut right: OperandSql,
    ) -> Result<Frag, FilterError> {
        if let Some(array) = left.each.take() {
            let alias = self.next_alias("each");
            let inner_left = OperandSql::bare(format!("\"{alias}\".value"));
            let inner = self.render_cmp(op, inner_left, right)?;
            return Ok(exists_over(array, inner, &alias));
        }
        if let Some(array) = right.each.take() {
            let alias = self.next_alias("each");
            let inner_right = OperandSql::bare(format!("\"{alias}\".value"));
            let inner = self.render_cmp(op, left, inner_right)?;
            return Ok(exists_over(array, inner, &alias));
        }
        if op.is_any() {
            let plain = op.plain();
            if left.multi_value && right.multi_value {
                let left_alias = self.next_alias("any");
                let right_alias = self.next_alias("any");
                let inner = render_base(
                    plain,
                    &OperandSql::bare(format!("\"{left_alias}\".value")),
                    &OperandSql::bare(format!("\"{right_alias}\".value")),
                )?;
                let mut frag = Frag::new("EXISTS (SELECT 1 FROM json_each(");
                frag.push(left.into_frag());
                frag.sql.push_str(&format!(
                    ") AS \"{left_alias}\" WHERE EXISTS (SELECT 1 FROM json_each("
                ));
                frag.push(right.into_frag());
                frag.sql.push_str(&format!(") AS \"{right_alias}\" WHERE "));
                frag.push(inner);
                frag.sql.push_str("))");
                return Ok(frag);
            }
            if left.multi_value {
                let alias = self.next_alias("any");
                let inner = render_base(
                    plain,
                    &OperandSql::bare(format!("\"{alias}\".value")),
                    &right,
                )?;
                let mut frag = Frag::new("EXISTS (SELECT 1 FROM json_each(");
                frag.push(left.into_frag());
                frag.sql.push_str(&format!(") AS \"{alias}\" WHERE "));
                frag.push(inner);
                frag.sql.push(')');
                return Ok(frag);
            }
            if right.multi_value {
                let alias = self.next_alias("any");
                let inner = render_base(
                    plain,
                    &left,
                    &OperandSql::bare(format!("\"{alias}\".value")),
                )?;
                let mut frag = Frag::new("EXISTS (SELECT 1 FROM json_each(");
                frag.push(right.into_frag());
                frag.sql.push_str(&format!(") AS \"{alias}\" WHERE "));
                frag.push(inner);
                frag.sql.push(')');
                return Ok(frag);
            }
        }
        render_base(op, &left, &right)
    }
}

/// Wraps a comparison in `EXISTS (SELECT 1 FROM json_each(<array>) ...)`.
fn exists_over(array: ArrayExpr, inner: Frag, alias: &str) -> Frag {
    let mut frag = Frag::new("EXISTS (SELECT 1 FROM json_each(");
    frag.push(Frag {
        sql: array.sql,
        params: array.params,
    });
    frag.sql.push_str(&format!(") AS \"{alias}\" WHERE "));
    frag.push(inner);
    frag.sql.push(')');
    frag
}

fn join_nodes(left: Frag, separator: &str, right: Frag) -> Frag {
    let mut frag = Frag::new("(");
    frag.push(left);
    frag.sql.push(')');
    frag.sql.push_str(separator);
    frag.sql.push('(');
    frag.push(right);
    frag.sql.push(')');
    frag
}

fn join_fragments(left: Frag, separator: &str, right: Frag) -> Frag {
    let mut frag = Frag::new("(");
    frag.push(left);
    frag.sql.push_str(separator);
    frag.push(right);
    frag.sql.push(')');
    frag
}

fn render_base(op: CompareOp, left: &OperandSql, right: &OperandSql) -> Result<Frag, FilterError> {
    match op {
        CompareOp::Eq | CompareOp::AnyEq => Ok(render_equality(true, left, right)),
        CompareOp::Neq | CompareOp::AnyNeq => Ok(render_equality(false, left, right)),
        CompareOp::Like | CompareOp::AnyLike => Ok(render_like(false, left, right)),
        CompareOp::NotLike | CompareOp::AnyNotLike => Ok(render_like(true, left, right)),
        CompareOp::Greater | CompareOp::AnyGreater => Ok(render_ordering(">", left, right)),
        CompareOp::GreaterEq | CompareOp::AnyGreaterEq => Ok(render_ordering(">=", left, right)),
        CompareOp::Less | CompareOp::AnyLess => Ok(render_ordering("<", left, right)),
        CompareOp::LessEq | CompareOp::AnyLessEq => Ok(render_ordering("<=", left, right)),
    }
}

fn render_ordering(symbol: &str, left: &OperandSql, right: &OperandSql) -> Frag {
    let mut frag = Frag::new(left.sql.clone());
    frag.params.extend(left.params.iter().cloned());
    frag.sql.push(' ');
    frag.sql.push_str(symbol);
    frag.sql.push(' ');
    frag.sql.push_str(&right.sql);
    frag.params.extend(right.params.iter().cloned());
    frag
}

/// Renders PocketBase's `=`/`!=` semantics:
///
/// * `NULL` and `''` compare equal for regular columns;
/// * `!=` uses `IS NOT` so nullable columns do not yield SQL `NULL`;
/// * comparisons involving a known non-empty value stay direct;
/// * identifier-to-identifier comparisons fall back to `COALESCE`.
fn render_equality(equal: bool, left: &OperandSql, right: &OperandSql) -> Frag {
    let direct = if equal { "=" } else { "IS NOT" };
    let null_direct = if equal { "IS" } else { "IS NOT" };
    let concat = if equal { "OR" } else { "AND" };
    let null_test = if equal { "IS NULL" } else { "IS NOT NULL" };

    if left.null_fallback == NullFallback::Disabled || right.null_fallback == NullFallback::Disabled
    {
        return concat_operands(left, null_direct, right);
    }

    let left_empty = is_empty_operand(left);
    let right_empty = is_empty_operand(right);

    if left_empty && right_empty {
        return Frag::new(format!("'' {direct} ''"));
    }

    if is_known_non_empty(left) || is_known_non_empty(right) {
        let mut frag = Frag::default();
        if left_empty {
            frag.sql.push_str("''");
        } else {
            frag.sql.push_str(&left.sql);
            frag.params.extend(left.params.iter().cloned());
        }
        frag.sql.push(' ');
        frag.sql.push_str(direct);
        frag.sql.push(' ');
        if right_empty {
            frag.sql.push_str("''");
        } else {
            frag.sql.push_str(&right.sql);
            frag.params.extend(right.params.iter().cloned());
        }
        return frag;
    }

    if left_empty {
        // ('' = right OR right IS NULL)
        let mut frag = Frag::new(format!("('' {direct} "));
        frag.sql.push_str(&right.sql);
        frag.params.extend(right.params.iter().cloned());
        frag.sql.push_str(&format!(" {concat} "));
        frag.sql.push_str(&right.sql);
        frag.params.extend(right.params.iter().cloned());
        frag.sql.push_str(&format!(" {null_test})"));
        return frag;
    }

    if right_empty {
        // (left = '' OR left IS NULL)
        let mut frag = Frag::new("(");
        frag.sql.push_str(&left.sql);
        frag.params.extend(left.params.iter().cloned());
        frag.sql.push_str(&format!(" {direct} '' {concat} "));
        frag.sql.push_str(&left.sql);
        frag.params.extend(left.params.iter().cloned());
        frag.sql.push_str(&format!(" {null_test})"));
        return frag;
    }

    let mut frag = Frag::new(format!("COALESCE({}, '') {direct} COALESCE(", left.sql));
    frag.params.extend(left.params.iter().cloned());
    frag.sql.push_str(&right.sql);
    frag.params.extend(right.params.iter().cloned());
    frag.sql.push_str(", '')");
    frag
}

fn concat_operands(left: &OperandSql, op: &str, right: &OperandSql) -> Frag {
    let mut frag = Frag::new(left.sql.clone());
    frag.params.extend(left.params.iter().cloned());
    frag.sql.push(' ');
    frag.sql.push_str(op);
    frag.sql.push(' ');
    frag.sql.push_str(&right.sql);
    frag.params.extend(right.params.iter().cloned());
    frag
}

fn render_like(not: bool, left: &OperandSql, right: &OperandSql) -> Frag {
    let keyword = if not { "NOT LIKE" } else { "LIKE" };
    if right.params.is_empty() {
        return Frag {
            sql: format!(
                "{} {} ('%' || {} || '%') ESCAPE '\\'",
                left.sql, keyword, right.sql
            ),
            params: left.params.clone(),
        };
    }
    let mut params = left.params.clone();
    params.extend(right.params.iter().map(wrap_like_param));
    Frag {
        sql: format!("{} {} {} ESCAPE '\\'", left.sql, keyword, right.sql),
        params,
    }
}

fn wrap_like_param(value: &Value) -> Value {
    let text = value_to_like_string(value);
    if contains_unescaped_percent(&text) {
        return Value::from(text);
    }
    Value::from(format!("%{}%", escape_like(&text)))
}

fn value_to_like_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        Value::Bool(boolean) => boolean.to_string(),
        Value::Number(number) => number.to_string(),
        Value::Array(_) | Value::Object(_) => value.to_string(),
    }
}

fn contains_unescaped_percent(text: &str) -> bool {
    let mut escaped = false;
    for ch in text.chars() {
        if ch == '%' && !escaped {
            return true;
        }
        escaped = ch == '\\' && !escaped;
    }
    false
}

fn escape_like(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn is_empty_identifier(sql: &str) -> bool {
    matches!(
        sql.trim().to_ascii_lowercase().as_str(),
        "" | "null" | "''" | "\"\"" | "``"
    )
}

fn has_empty_param(params: &[Value]) -> bool {
    params
        .iter()
        .any(|value| value.is_null() || value.as_str() == Some(""))
}

fn is_empty_operand(operand: &OperandSql) -> bool {
    is_empty_identifier(&operand.sql)
        || (operand.null_fallback == NullFallback::Auto
            && operand.params.len() == 1
            && has_empty_param(&operand.params))
}

fn is_known_non_empty(operand: &OperandSql) -> bool {
    if operand.null_fallback == NullFallback::Enforced {
        return false;
    }
    let lower = operand.sql.trim().to_ascii_lowercase();
    if matches!(lower.as_str(), "1" | "0" | "true" | "false") {
        return true;
    }
    !operand.params.is_empty()
        && !has_empty_param(&operand.params)
        && !is_empty_identifier(&operand.sql)
}

/// Renders a display-only SQL representation used by [`crate::Expr::as_sql`].
///
/// Field identifiers are quoted, values are inlined and macros are left as
/// readable placeholders (for example `@request.auth.id`). The result is **not
/// executable**; call [`crate::Expr::to_sql`] with a resolver for that.
pub(crate) fn display_filter(filter: &Filter) -> String {
    match filter {
        Filter::Comparison(comparison) => format!(
            "{} {} {}",
            display_operand(&comparison.left),
            comparison.op.as_str(),
            display_operand(&comparison.right)
        ),
        Filter::Logical { op, left, right } => format!(
            "({} {} {})",
            display_filter(left),
            op.as_sql(),
            display_filter(right)
        ),
    }
}

fn display_operand(operand: &Operand) -> String {
    match operand {
        Operand::String(value) => format!("'{}'", value.replace('\'', "''")),
        Operand::Number(number) => number.as_str().to_string(),
        Operand::Bool { value, .. } => {
            if *value {
                "1".to_string()
            } else {
                "0".to_string()
            }
        }
        Operand::Null { .. } => "NULL".to_string(),
        Operand::Field(field) => {
            let identifier = quote_identifier(&field.identifier());
            match &field.modifier {
                None => identifier,
                Some(Modifier::Lower) => format!("LOWER({identifier})"),
                Some(Modifier::Upper) => format!("UPPER({identifier})"),
                Some(Modifier::Length) => format!("LENGTH({identifier})"),
                Some(Modifier::Isset) => format!("({identifier} IS NOT NULL)"),
                Some(Modifier::Each) => format!("json_each({identifier})"),
                Some(Modifier::Changed) => format!("{identifier}:changed"),
                Some(Modifier::Excerpt { max, .. }) => {
                    format!("substr({identifier}, 1, {max})")
                }
            }
        }
        Operand::Macro(mac) => mac.canonical_with_modifier(),
        Operand::Function(call) => {
            let args = call
                .args
                .iter()
                .map(display_operand)
                .collect::<Vec<_>>()
                .join(", ");
            format!("{}({args})", call.name)
        }
    }
}
