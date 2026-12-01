//! SQLite rendering for parsed filters and composed [`crate::Expr`] trees.
//!
//! All values become `?` placeholders; the only SQL text taken from the caller
//! is the resolver's output (trusted) and the `doc(hidden)` raw expression.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::ast::{CompareOp, Filter, LogicalOp, Modifier, Operand};
use crate::resolver::{
    Join, NullFallback, RelationConstraint, RelationJoin, RelationPath, ResolvedField, Resolver,
    quote_identifier,
};
use crate::{Compiled, ExprNode, FilterError};

/// Maximum depth accepted while rendering a composed expression tree.
const MAX_RENDER_DEPTH: usize = 2_048;

/// Text of an operand as written, for Go's `invalid <side> operand "<literal>"`
/// error wrapper.
fn operand_literal(operand: &Operand) -> String {
    match operand {
        Operand::Field(field) => field.identifier(),
        Operand::Macro(mac) => mac.canonical(),
        Operand::String(value) => {
            serde_json::to_string(value).unwrap_or_else(|_| format!("{value:?}"))
        }
        Operand::Number(number) => number.as_str().to_owned(),
        Operand::Bool { value, .. } => value.to_string(),
        Operand::Null { .. } => "null".to_owned(),
        Operand::Function(call) => call.name.clone(),
    }
}

/// Wraps an operand resolution failure the way Go's `resolveTokenizedExpr`
/// does (`invalid left operand "x" - unknown field "x"`).
///
/// Go wraps *every* resolver failure (unknown fields, unknown macros,
/// non-filterable fields/collections) with the operand side and literal; the
/// resolver error text becomes the reason. The record field resolver reports
/// unknown columns as `unknown field "x"`, while its macro handling and the
/// simple (log) resolver report `failed to resolve field "x"`.
fn operand_error(side: &'static str, operand: &Operand, error: FilterError) -> FilterError {
    let reason = match &error {
        FilterError::UnresolvedIdentifier { identifier, .. } => {
            if identifier.starts_with('@') {
                format!("failed to resolve field {identifier:?}")
            } else {
                format!("unknown field {identifier:?}")
            }
        }
        FilterError::UnresolvedField { identifier } => {
            format!("failed to resolve field {identifier:?}")
        }
        FilterError::UnresolvedMacro { macro_name, .. } => {
            format!("failed to resolve field {macro_name:?}")
        }
        FilterError::InvalidMacro { literal, .. } => {
            format!("failed to resolve field {literal:?}")
        }
        FilterError::NonFilterableField { name } => format!("non-filterable field {name:?}"),
        FilterError::NonFilterableCollection { name } => format!(
            "{name:?} fields can be accessed only when allowHiddenFields is enabled or by superusers"
        ),
        _ => return error,
    };
    FilterError::InvalidOperand {
        side,
        literal: operand_literal(operand),
        reason,
    }
}

/// A SQL fragment with its bound parameters, in placeholder order.
#[derive(Debug, Default, Clone)]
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
    array_sql: Option<String>,
    path: Option<RelationPath>,
    guard: Option<String>,
    no_multi_match: bool,
}

impl OperandSql {
    fn bare(sql: String) -> Self {
        Self {
            sql,
            params: Vec::new(),
            null_fallback: NullFallback::Auto,
            multi_value: false,
            array_sql: None,
            path: None,
            guard: None,
            no_multi_match: false,
        }
    }

    fn param(value: Value) -> Self {
        Self {
            sql: "?".to_string(),
            params: vec![value],
            null_fallback: NullFallback::Auto,
            multi_value: false,
            array_sql: None,
            path: None,
            guard: None,
            no_multi_match: false,
        }
    }

    fn from_field(field: ResolvedField) -> Self {
        Self {
            sql: field.sql().to_string(),
            params: field.params().to_vec(),
            null_fallback: field.null_fallback(),
            multi_value: field.is_multi_value(),
            array_sql: field.array_sql().map(str::to_owned),
            path: field.relation_path().cloned(),
            guard: field.guard().map(str::to_owned),
            no_multi_match: field.no_multi_match(),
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
            array_sql: self.array_sql,
            path: self.path,
            guard: self.guard,
            no_multi_match: self.no_multi_match,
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
            array_sql: self.array_sql,
            path: self.path,
            guard: self.guard,
            no_multi_match: self.no_multi_match,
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
                let left = self
                    .resolve_operand(&comparison.left)
                    .map_err(|error| operand_error("left", &comparison.left, error))?;
                let right = self
                    .resolve_operand(&comparison.right)
                    .map_err(|error| operand_error("right", &comparison.right, error))?;
                self.render_cmp(comparison.op, left, right)
            }
            Filter::Logical {
                op: LogicalOp::And, ..
            } => self.render_conjunction(filter, depth),
            Filter::Logical {
                op: LogicalOp::Or,
                left,
                right,
            } => {
                let left = self.render_filter(left, depth + 1)?;
                let right = self.render_filter(right, depth + 1)?;
                Ok(join_fragments(left, " OR ", right))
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
                // PocketBase's record field resolver ignores `:isset` and
                // `:changed` for regular fields (they fall through to the
                // default column expression); only `:length`/`:each` on a
                // multi-value field and `:lower` are meaningful there.
                if matches!(
                    field_ref.modifier,
                    Some(Modifier::Isset | Modifier::Changed)
                ) {
                    return Ok(OperandSql::from_field(field));
                }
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
            Operand::Function(call) => self.resolve_function_call(call),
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
            // Go's `resolveToken` falls back to the normalized keyword when
            // the field resolver rejects the identifier, regardless of the
            // resolver's error flavor (the simple resolvers report
            // `failed to resolve field`).
            Err(FilterError::UnresolvedIdentifier { .. } | FilterError::UnresolvedField { .. }) => {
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
        let mut base = OperandSql::from_field(field);
        let Some(modifier) = modifier else {
            return Ok(base);
        };
        match modifier {
            Modifier::Lower => Ok(base.wrap(|sql| format!("LOWER({sql})"))),
            Modifier::Upper => Ok(base.wrap(|sql| format!("UPPER({sql})"))),
            Modifier::Length => {
                // PocketBase applies `:length` only to `MultiValuer` fields
                // (multi relation/select/file); on any other field the
                // modifier is silently ignored and the raw column is used.
                let Some(array) = base.array_sql.clone() else {
                    return Ok(base);
                };
                let multi = base.multi_value;
                let mut out = base.wrap(move |_| format!("json_array_length({array})"));
                out.multi_value = multi;
                Ok(out)
            }
            Modifier::Isset => Ok(base.wrap(|sql| format!("({sql} IS NOT NULL)"))),
            Modifier::Excerpt { max, ellipsis } => Ok(base.excerpt(*max, ellipsis.as_deref())),
            Modifier::Each => {
                // `:each` iterates the coerced JSON array through a
                // `LEFT JOIN json_each(...)`, which also supplies the
                // NULL-extended row Go sees for empty arrays. Only
                // `MultiValuer` fields accept the modifier; on scalars and
                // plain relation path leaves it is ignored.
                let Some(array) = base.array_sql.clone() else {
                    return Ok(base);
                };
                let alias = self.next_alias("each");
                let mut path = base.path.take().unwrap_or_default();
                let mut join = RelationJoin::new(format!("json_each({array})"), alias.clone(), "1");
                join.params = base.params.clone();
                path.joins.push(join);
                Ok(OperandSql {
                    sql: quote_identifier(&alias).to_string() + ".value",
                    params: Vec::new(),
                    null_fallback: base.null_fallback,
                    multi_value: true,
                    array_sql: None,
                    path: Some(path),
                    guard: base.guard,
                    no_multi_match: false,
                })
            }
            Modifier::Changed => Err(FilterError::Unsupported(
                "the `:changed` modifier requires a context-aware resolver",
            )),
        }
    }

    /// Resolves a function call operand.
    ///
    /// `strftime` and `geoDistance` are rendered here because they need the
    /// raw argument token kinds (PocketBase's `TokenFunctions` receive the
    /// `fexpr.Token`s, not only resolved SQL). Other function names are
    /// delegated to the resolver.
    fn resolve_function_call(
        &mut self,
        call: &crate::ast::FunctionCall,
    ) -> Result<OperandSql, FilterError> {
        match call.name.as_str() {
            "strftime" => self.render_strftime(call),
            "geoDistance" => self.render_geo_distance(call),
            _ => {
                let mut operands = Vec::with_capacity(call.args.len());
                for arg in &call.args {
                    operands.push(self.resolve_operand(arg)?);
                }
                let mut args = Vec::with_capacity(operands.len());
                for operand in &operands {
                    let mut resolved = ResolvedField::expression(operand.sql.clone())
                        .with_params(operand.params.iter().cloned())
                        .with_null_fallback(operand.null_fallback)
                        .with_multi_value(operand.multi_value);
                    if let Some(path) = operand.path.clone() {
                        resolved = resolved.with_relation_path(path);
                    }
                    if let Some(array) = operand.array_sql.clone() {
                        resolved = resolved.with_array_sql(array);
                    }
                    if let Some(guard) = operand.guard.clone() {
                        resolved = resolved.with_guard(guard);
                    }
                    if operand.no_multi_match {
                        resolved = resolved.with_no_multi_match();
                    }
                    args.push(resolved);
                }
                let field = self.resolver.resolve_function(&call.name, &args)?;
                self.register(&field);
                let mut params = Vec::new();
                for arg in &args {
                    params.extend(arg.params().iter().cloned());
                }
                params.extend(field.params().iter().cloned());

                // The resolver builds SQL from the rendered arguments, so any
                // relation path those arguments traverse must be carried by
                // the result. Otherwise the argument's join aliases would be
                // out of scope once the renderer wraps the comparison in its
                // correlated product.
                let mut path_joins: Vec<RelationJoin> = Vec::new();
                let mut path_seen = std::collections::BTreeSet::new();
                let mut path_constraints: Vec<RelationConstraint> = Vec::new();
                let mut constraint_seen = std::collections::BTreeSet::new();
                for path in operands
                    .iter()
                    .filter_map(|operand| operand.path.as_ref())
                    .chain(field.relation_path())
                {
                    for join in &path.joins {
                        if path_seen.insert(join.alias.clone()) {
                            path_joins.push(join.clone());
                        }
                    }
                    for constraint in &path.constraints {
                        if constraint_seen.insert(constraint.alias.clone()) {
                            path_constraints.push(constraint.clone());
                        }
                    }
                }
                let path = (!path_joins.is_empty() || !path_constraints.is_empty()).then_some(
                    RelationPath {
                        joins: path_joins,
                        constraints: path_constraints,
                    },
                );

                let mut guards: Vec<String> = operands
                    .iter()
                    .filter_map(|operand| operand.guard.clone())
                    .collect();
                if let Some(guard) = field.guard() {
                    guards.push(guard.to_owned());
                }
                let guard = (!guards.is_empty()).then(|| guards.join(" AND "));

                // A multi-valued argument keeps PocketBase's multi-match
                // constraint unless the resolver explicitly disables it.
                let multi_value =
                    field.is_multi_value() || operands.iter().any(|operand| operand.multi_value);
                Ok(OperandSql {
                    sql: field.sql().to_string(),
                    params,
                    null_fallback: field.null_fallback(),
                    multi_value,
                    array_sql: field.array_sql().map(str::to_owned),
                    path,
                    guard,
                    no_multi_match: field.no_multi_match(),
                })
            }
        }
    }

    /// Renders PocketBase's `strftime(format, [timeValue, modifiers...])`.
    fn render_strftime(
        &mut self,
        call: &crate::ast::FunctionCall,
    ) -> Result<OperandSql, FilterError> {
        let total = call.args.len();
        if total < 1 {
            return Err(FilterError::Unsupported(
                "[strftime] expected at least 1 arguments",
            ));
        }
        if total > 10 {
            return Err(FilterError::Unsupported(
                "[strftime] too many arguments (max allowed 10)",
            ));
        }
        if !matches!(call.args[0], Operand::String(_)) {
            return Err(FilterError::Unsupported(
                "[strftime] expects the first argument to be a format string",
            ));
        }
        if total > 1
            && !matches!(
                call.args[1],
                Operand::String(_)
                    | Operand::Number(_)
                    | Operand::Field(_)
                    | Operand::Macro(_)
                    | Operand::Bool { .. }
                    | Operand::Null { .. }
            )
        {
            return Err(FilterError::Unsupported(
                "[strftime] expects the second argument to be a valid time-value type",
            ));
        }
        for arg in call.args.iter().skip(2) {
            if !matches!(arg, Operand::String(_)) {
                return Err(FilterError::Unsupported(
                    "[strftime] modifiers must be string literals",
                ));
            }
        }
        let mut operands = Vec::with_capacity(total);
        for arg in &call.args {
            operands.push(self.resolve_operand(arg)?);
        }
        let sql = format!(
            "strftime({})",
            operands
                .iter()
                .map(|operand| operand.sql.as_str())
                .collect::<Vec<_>>()
                .join(",")
        );
        let mut params = Vec::new();
        for operand in &operands {
            params.extend(operand.params.iter().cloned());
        }
        let path = combine_paths(&operands);
        let guard = combine_guards(&operands);
        let multi_value = operands.get(1).is_some_and(|operand| operand.multi_value);
        Ok(OperandSql {
            sql,
            params,
            null_fallback: NullFallback::Enforced,
            multi_value,
            array_sql: None,
            path,
            guard,
            no_multi_match: false,
        })
    }

    /// Renders PocketBase's Haversine `geoDistance(lonA, latA, lonB, latB)`.
    fn render_geo_distance(
        &mut self,
        call: &crate::ast::FunctionCall,
    ) -> Result<OperandSql, FilterError> {
        if call.args.len() != 4 {
            return Err(FilterError::Unsupported(
                "[geoDistance] expected 4 arguments",
            ));
        }
        for arg in &call.args {
            if !matches!(
                arg,
                Operand::Field(_)
                    | Operand::Macro(_)
                    | Operand::Number(_)
                    | Operand::Bool { .. }
                    | Operand::Null { .. }
            ) {
                return Err(FilterError::Unsupported(
                    "[geoDistance] argument must be an identifier or number",
                ));
            }
        }
        let mut operands = Vec::with_capacity(4);
        for arg in &call.args {
            operands.push(self.resolve_operand(arg)?);
        }
        let lon_a = &operands[0].sql;
        let lat_a = &operands[1].sql;
        let lon_b = &operands[2].sql;
        let lat_b = &operands[3].sql;
        let sql = format!(
            "(6371 * acos(min(1, max(-1, cos(radians({lat_a})) * cos(radians({lat_b})) *              cos(radians({lon_b}) - radians({lon_a})) + sin(radians({lat_a})) * sin(radians({lat_b}))))))"
        );
        // The Haversine SQL references `latA`/`latB` twice and `lonA`/`lonB`
        // once; positional `?` parameters must be repeated in textual order.
        let mut params = Vec::new();
        for operand in [
            &operands[1],
            &operands[3],
            &operands[2],
            &operands[0],
            &operands[1],
            &operands[3],
        ] {
            params.extend(operand.params.iter().cloned());
        }
        Ok(OperandSql {
            sql,
            params,
            null_fallback: NullFallback::Disabled,
            multi_value: false,
            array_sql: None,
            path: combine_paths(&operands),
            guard: combine_guards(&operands),
            no_multi_match: true,
        })
    }

    /// Renders an `&&` chain, sharing one relation join product across every
    /// comparison that traverses a relation.
    ///
    /// PocketBase's resolver `LEFT JOIN`s relation paths onto the outer query,
    /// so two predicates on the same relation (`reviewers.rating ?< 1 &&
    /// reviewers.name ?= author.name`) are evaluated against the *same* related
    /// row. Rendering each comparison as an independent `EXISTS` would accept
    /// rows where different related records satisfy each side. Grouping the
    /// conjunction's path comparisons into one product restores Go's per-row
    /// semantics.
    fn render_conjunction(&mut self, filter: &Filter, depth: usize) -> Result<Frag, FilterError> {
        let mut items = Vec::new();
        flatten_and(filter, &mut items);

        // (op, left, right, own joins) for relational comparisons that can be
        // evaluated inside one shared product.
        let mut relational: Vec<(CompareOp, OperandSql, OperandSql)> = Vec::new();
        let mut fragments: Vec<Frag> = Vec::new();
        for item in items {
            let Filter::Comparison(comparison) = item else {
                fragments.push(self.render_filter(item, depth + 1)?);
                continue;
            };
            let left = self
                .resolve_operand(&comparison.left)
                .map_err(|error| operand_error("left", &comparison.left, error))?;
            let right = self
                .resolve_operand(&comparison.right)
                .map_err(|error| operand_error("right", &comparison.right, error))?;
            if left.path.is_none() && right.path.is_none() {
                fragments.push(self.render_cmp(comparison.op, left, right)?);
                continue;
            }
            // A many-vs-many comparison has its own independent subqueries in
            // Go, so it cannot share the outer product.
            if !comparison.op.is_any()
                && left.multi_value
                && right.multi_value
                && !left.no_multi_match
                && !right.no_multi_match
            {
                fragments.push(self.render_cmp(comparison.op, left, right)?);
                continue;
            }
            relational.push((comparison.op, left, right));
        }

        if !relational.is_empty() {
            fragments.push(self.render_relational_conjunction(relational)?);
        }

        let mut combined: Option<Frag> = None;
        for fragment in fragments {
            combined = Some(match combined {
                Some(previous) => join_fragments(previous, " AND ", fragment),
                None => fragment,
            });
        }
        Ok(combined.unwrap_or_else(|| Frag::new("1=1")))
    }

    fn render_relational_conjunction(
        &mut self,
        mut comparisons: Vec<(CompareOp, OperandSql, OperandSql)>,
    ) -> Result<Frag, FilterError> {
        // Union the joins of every comparison (deduplicated by alias) for the
        // shared base predicate.
        let mut shared: Vec<RelationJoin> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for (_, left, right) in &comparisons {
            for join in left
                .path
                .iter()
                .chain(right.path.iter())
                .flat_map(|path| path.joins.iter())
            {
                if seen.insert(join.alias.clone()) {
                    shared.push(join.clone());
                }
            }
        }
        // Joined-collection `listRule`s registered for any path in the shared
        // product are AND-ed into its body (Go's top-level `AndWhere`). They
        // deliberately stay out of the per-comparison multi-match guards.
        let shared_constraints = collect_constraints(
            comparisons
                .iter()
                .flat_map(|(_, left, right)| left.path.iter().chain(right.path.iter())),
        );
        let shared_product = join_product_root(&shared, "__fb_path");

        let mut base: Option<Frag> = None;
        let mut all_checks: Vec<(Vec<RelationJoin>, Frag)> = Vec::new();
        let mut guards: Vec<String> = Vec::new();

        for (op, left, right) in &mut comparisons {
            let any = op.is_any();
            let no_multi_match = left.no_multi_match || right.no_multi_match;
            if let Some(guard) = left.guard.take() {
                guards.push(guard);
            }
            if let Some(guard) = right.guard.take() {
                guards.push(guard);
            }
            // This comparison's own joins are all the all-match guard needs
            // (Go's multi-match subquery only contains the operand's path).
            let mut own: Vec<RelationJoin> = Vec::new();
            let mut own_seen: BTreeSet<String> = BTreeSet::new();
            for join in left
                .path
                .take()
                .into_iter()
                .chain(right.path.take())
                .flat_map(|path| path.joins)
            {
                if own_seen.insert(join.alias.clone()) {
                    own.push(join);
                }
            }
            // Strip the multi marker: the product now owns the relation.
            let left_multi = left.multi_value;
            let right_multi = right.multi_value;
            left.multi_value = false;
            right.multi_value = false;

            let predicate = render_base(*op, left, right)?;
            base = Some(match base {
                Some(previous) => join_fragments(previous, " AND ", predicate.clone()),
                None => Frag {
                    sql: predicate.sql.clone(),
                    params: predicate.params.clone(),
                },
            });
            if !any && !no_multi_match && (left_multi || right_multi) {
                let mut own_shared: Vec<RelationJoin> = Vec::new();
                let mut own_aliases = BTreeSet::new();
                for join in own {
                    if own_aliases.insert(join.alias.clone()) {
                        own_shared.push(join);
                    }
                }
                all_checks.push((own_shared, predicate));
            }
        }

        let base = base.unwrap_or_else(|| Frag::new("1=1"));
        let base = match constraint_frag(&shared_constraints) {
            Some(constraints) => join_fragments(constraints, " AND ", base),
            None => base,
        };
        let mut frag = relation_exists(&shared_product, &shared, base);
        // Go's `AfterBuild` (auth email visibility) is AND-ed outside the
        // multi-match guard, so it only needs any visible joined row.
        for guard in guards {
            frag = join_fragments(
                frag,
                " AND ",
                relation_exists(&shared_product, &shared, Frag::new(guard)),
            );
        }
        for (joins, predicate) in all_checks {
            let product = join_product_root(&joins, "__fb_path");
            frag = join_fragments(
                frag,
                " AND ",
                relation_not_exists(&product, &joins, predicate),
            );
        }
        Ok(frag)
    }

    fn render_cmp(
        &mut self,
        op: CompareOp,
        left: OperandSql,
        right: OperandSql,
    ) -> Result<Frag, FilterError> {
        if left.path.is_some() || right.path.is_some() {
            return self.render_relation_cmp(op, left, right);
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
        let base = render_base(op, &left, &right)?;
        let mut frag = base;
        // A guarded (auth email) operand without a relation path is a plain
        // column on the base table, so the guard is a simple conjunction.
        if let Some(guard) = left.guard {
            frag = join_fragments(frag, " AND ", Frag::new(guard));
        }
        if let Some(guard) = right.guard {
            frag = join_fragments(frag, " AND ", Frag::new(guard));
        }
        Ok(frag)
    }

    /// Renders a comparison that references at least one correlated relation
    /// path.
    ///
    /// PocketBase's resolver `LEFT JOIN`s relation fields onto the query and,
    /// for non-`?` operators, additionally requires that *no* related row
    /// violates the comparison (`NOT EXISTS (... NOT cmp)`). The equivalent
    /// here is a correlated product rooted at a synthetic one-row table: the
    /// `LEFT JOIN` chain reproduces the `NULL`-extended row of an empty
    /// relation and the `EXISTS`/`NOT EXISTS` pair reproduces the multi-match
    /// semantics without joining the caller's query, so no duplicate rows are
    /// produced and no `DISTINCT` is needed.
    ///
    /// When *both* operands are multi-valued, PocketBase evaluates two
    /// independent multi-match subqueries (`manyVsManyExpr`), so two distinct
    /// relation rows are compared against each other rather than a row being
    /// compared with itself. That is rendered as a cross product of the two
    /// paths with prefixed aliases.
    fn render_relation_cmp(
        &mut self,
        op: CompareOp,
        mut left: OperandSql,
        mut right: OperandSql,
    ) -> Result<Frag, FilterError> {
        let any = op.is_any();
        let no_multi_match = left.no_multi_match || right.no_multi_match;
        let both_multi = left.multi_value && right.multi_value;
        let left_guard = left.guard.take();
        let right_guard = right.guard.take();
        let left_path = left.path.take();
        let right_path = right.path.take();
        let mut constraints = collect_constraints(left_path.iter().chain(right_path.iter()));
        let left_joins = left_path.map(|path| path.joins).unwrap_or_default();
        let right_joins = right_path.map(|path| path.joins).unwrap_or_default();

        let all_check = !any && !no_multi_match;

        // PocketBase's `manyVsManyExpr`: two multi-match subqueries are
        // evaluated independently, hence a cross product of their values.
        if all_check && both_multi {
            let mapping: std::collections::BTreeMap<String, String> = right_joins
                .iter()
                .map(|join| (join.alias.clone(), format!("__r_{}", join.alias)))
                .collect();
            let mut renamed_sql = right.sql.clone();
            for (old, new) in &mapping {
                renamed_sql = rename_quoted_alias(&renamed_sql, old, new);
            }
            let renamed_joins: Vec<RelationJoin> = right_joins
                .iter()
                .map(|join| RelationJoin {
                    table: join.table.clone(),
                    alias: mapping
                        .get(&join.alias)
                        .cloned()
                        .unwrap_or_else(|| join.alias.clone()),
                    on: mapping.iter().fold(join.on.clone(), |sql, (old, new)| {
                        rename_quoted_alias(&sql, old, new)
                    }),
                    params: join.params.clone(),
                })
                .collect();
            right.sql = renamed_sql;
            // The right path's `listRule` constraint refers to the renamed
            // aliases too.
            for constraint in &mut constraints {
                if let Some(new) = mapping.get(&constraint.alias) {
                    constraint.sql = rename_quoted_alias(&constraint.sql, &constraint.alias, new);
                    constraint.alias = new.clone();
                }
            }
            let right_guard = right_guard.map(|guard| {
                mapping
                    .iter()
                    .fold(guard, |sql, (old, new)| rename_quoted_alias(&sql, old, new))
            });

            let left_count = left_joins.len();
            let mut joins = left_joins;
            joins.extend(renamed_joins);
            let product = format!(
                "{}, {}",
                join_product_root(&joins[..left_count], "__fb_path_l"),
                join_product_root(&joins[left_count..], "__fb_path_r")
            );
            let predicate = render_base(op, &left, &right)?;
            let body = match constraint_frag(&constraints) {
                Some(constraints) => join_fragments(constraints, " AND ", predicate.clone()),
                None => predicate.clone(),
            };
            let mut frag = relation_exists(&product, &joins, body);
            if let Some(guard) = left_guard {
                frag = join_fragments(
                    frag,
                    " AND ",
                    relation_exists(&product, &joins, Frag::new(guard)),
                );
            }
            if let Some(guard) = right_guard {
                frag = join_fragments(
                    frag,
                    " AND ",
                    relation_exists(&product, &joins, Frag::new(guard)),
                );
            }
            // Go deliberately omits the joined-collection `listRule` joins
            // from the multi-match guard, so only the plain comparison is
            // negated here.
            frag = join_fragments(
                frag,
                " AND ",
                relation_not_exists(&product, &joins, predicate),
            );
            return Ok(frag);
        }

        // The path is now carried by the product; clear the multi-value
        // marker so the recursive base rendering never wraps the leaf column
        // in another `json_each`.
        left.multi_value = false;
        right.multi_value = false;

        // Shared joins: `author.name = author.email` sees one related row.
        let mut joins: Vec<RelationJoin> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for join in left_joins.into_iter().chain(right_joins) {
            if seen.insert(join.alias.clone()) {
                joins.push(join);
            }
        }

        // Render the comparison against the path leaves; the operands no
        // longer carry a path, so `render_cmp` returns the base comparison.
        let predicate = self.render_cmp(op, left, right)?;
        let body = match constraint_frag(&constraints) {
            Some(constraints) => join_fragments(constraints, " AND ", predicate.clone()),
            None => predicate.clone(),
        };
        let product = join_product_root(&joins, "__fb_path");

        let mut frag = relation_exists(&product, &joins, body);
        // A guarded operand (auth email) is PocketBase's `AfterBuild`: the
        // guard is AND-ed outside the multi-match "all values" check, so the
        // NOT EXISTS below deliberately omits it.
        for guard in [left_guard, right_guard].into_iter().flatten() {
            frag = join_fragments(
                frag,
                " AND ",
                relation_exists(&product, &joins, Frag::new(guard)),
            );
        }

        if all_check {
            // Joined-collection `listRule` constraints are intentionally not
            // part of the negated "all values match" guard (Go's
            // `updateQueryWithCollectionListRule` comment).
            frag = join_fragments(
                frag,
                " AND ",
                relation_not_exists(&product, &joins, predicate),
            );
        }

        Ok(frag)
    }
}

/// Flattens an `&&` tree into its leaf expressions (keeps `||` subtrees whole).
fn flatten_and<'a>(filter: &'a Filter, out: &mut Vec<&'a Filter>) {
    match filter {
        Filter::Logical {
            op: LogicalOp::And,
            left,
            right,
        } => {
            flatten_and(left, out);
            flatten_and(right, out);
        }
        other => out.push(other),
    }
}

/// Builds the `LEFT JOIN` product used to evaluate a relation path.
fn join_product_root(joins: &[RelationJoin], root: &str) -> String {
    let mut from = format!("(SELECT 1) AS {}", quote_identifier(root));
    for join in joins {
        from.push_str(" LEFT JOIN ");
        from.push_str(&join.table);
        from.push_str(" AS ");
        from.push_str(&quote_identifier(&join.alias));
        from.push_str(" ON ");
        from.push_str(&join.on);
    }
    from
}

/// Builds `EXISTS (SELECT 1 FROM <product> WHERE <body>)`, binding the join
/// parameters before the body parameters.
fn relation_exists(product: &str, joins: &[RelationJoin], body: Frag) -> Frag {
    let mut frag = Frag::new(format!("EXISTS (SELECT 1 FROM {product} WHERE "));
    push_join_params(&mut frag, joins);
    frag.push(body);
    frag.sql.push(')');
    frag
}

/// Builds `NOT EXISTS (SELECT 1 FROM <product> WHERE NOT (<body>))`.
fn relation_not_exists(product: &str, joins: &[RelationJoin], body: Frag) -> Frag {
    let mut frag = Frag::new(format!("NOT EXISTS (SELECT 1 FROM {product} WHERE NOT ("));
    push_join_params(&mut frag, joins);
    frag.push(body);
    frag.sql.push_str("))");
    frag
}

/// Replaces every quoted occurrence of `old` with `new`.
fn rename_quoted_alias(sql: &str, old: &str, new: &str) -> String {
    sql.replace(
        &quote_identifier(old).to_string(),
        &quote_identifier(new).to_string(),
    )
}

/// Combines the relation paths of several operands, de-duplicating joins and
/// alias-bound constraints.
fn combine_paths(operands: &[OperandSql]) -> Option<RelationPath> {
    let mut joins: Vec<RelationJoin> = Vec::new();
    let mut seen = BTreeSet::new();
    for operand in operands {
        if let Some(path) = &operand.path {
            for join in &path.joins {
                if seen.insert(join.alias.clone()) {
                    joins.push(join.clone());
                }
            }
        }
    }
    let constraints =
        collect_constraints(operands.iter().filter_map(|operand| operand.path.as_ref()));
    (!joins.is_empty() || !constraints.is_empty()).then_some(RelationPath { joins, constraints })
}

/// De-duplicates the alias-bound constraints of several relation paths.
fn collect_constraints<'a>(
    paths: impl IntoIterator<Item = &'a RelationPath>,
) -> Vec<RelationConstraint> {
    let mut constraints: Vec<RelationConstraint> = Vec::new();
    let mut seen = BTreeSet::new();
    for path in paths {
        for constraint in &path.constraints {
            if seen.insert(constraint.alias.clone()) {
                constraints.push(constraint.clone());
            }
        }
    }
    constraints
}

/// Renders alias-bound constraints as an `AND` chain.
fn constraint_frag(constraints: &[RelationConstraint]) -> Option<Frag> {
    let mut combined: Option<Frag> = None;
    for constraint in constraints {
        let mut current = Frag::new(format!("({})", constraint.sql));
        current.params.extend(constraint.params.iter().cloned());
        combined = Some(match combined {
            Some(previous) => join_fragments(previous, " AND ", current),
            None => current,
        });
    }
    combined
}

/// Combines row-level guards with `AND`.
fn combine_guards(operands: &[OperandSql]) -> Option<String> {
    let guards: Vec<&str> = operands
        .iter()
        .filter_map(|operand| operand.guard.as_deref())
        .collect();
    (!guards.is_empty()).then(|| guards.join(" AND "))
}

/// Appends the parameters referenced by the product's `ON` conditions.
fn push_join_params(frag: &mut Frag, joins: &[RelationJoin]) {
    for join in joins {
        frag.params.extend(join.params.iter().cloned());
    }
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
