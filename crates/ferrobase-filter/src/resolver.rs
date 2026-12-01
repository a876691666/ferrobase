//! The resolver abstraction that maps filter identifiers and macros to SQLite
//! expressions and bound parameters.
//!
//! The filter crate knows nothing about collections, records or requests. A
//! [`Resolver`] supplies that context: it returns a SQL fragment (`?`
//! placeholders plus parameter values) and, when a dotted relation path requires
//! one, a join registration.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::FilterError;
use crate::ast::MacroRef;

/// How the renderer should treat `NULL` versus the empty string for `=`/`!=`.
///
/// PocketBase treats a `NULL` column as equal to `''` by default. JSON fields
/// disable that fallback and compare using `IS`/`IS NOT` instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum NullFallback {
    /// Normalize `NULL` and `''` (the default for regular columns).
    #[default]
    Auto,
    /// Compare directly with `IS`/`IS NOT` (used by JSON fields).
    Disabled,
    /// Never treat the operand as a known non-empty value.
    Enforced,
}

/// A join registration returned by a resolver for a dotted relation path.
///
/// `table` may be a plain table name or a table-valued expression such as
/// `json_each("tags")`. `on` is raw SQL controlled by the resolver (never by
/// end-user input) and may reference `?` placeholders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Join {
    /// Table name or table-valued expression.
    pub table: String,
    /// Table alias used by the returned column expression.
    pub alias: String,
    /// Optional `ON` condition.
    pub on: Option<String>,
}

impl Join {
    /// Creates a join for `table` under `alias`.
    #[must_use]
    pub fn new(table: impl Into<String>, alias: impl Into<String>) -> Self {
        Self {
            table: table.into(),
            alias: alias.into(),
            on: None,
        }
    }

    /// Adds the `ON` condition.
    #[must_use]
    pub fn with_on(mut self, on: impl Into<String>) -> Self {
        self.on = Some(on.into());
        self
    }
}

/// One `LEFT JOIN` step of a [`RelationPath`].
///
/// `table` may be a plain quoted table name or a table-valued expression such
/// as `json_each(...)`. `on` and `params` are trusted resolver output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationJoin {
    /// Table name or table-valued expression.
    pub table: String,
    /// Table alias.
    pub alias: String,
    /// `ON` condition (always present for a path step).
    pub on: String,
    /// Values for `?` placeholders in `on`, in order.
    pub params: Vec<Value>,
}

impl RelationJoin {
    /// Creates a join step with a parameterless `ON` condition.
    #[must_use]
    pub fn new(table: impl Into<String>, alias: impl Into<String>, on: impl Into<String>) -> Self {
        Self {
            table: table.into(),
            alias: alias.into(),
            on: on.into(),
            params: Vec::new(),
        }
    }

    /// Adds one bound parameter referenced by `on`.
    #[must_use]
    pub fn with_param(mut self, value: impl Into<Value>) -> Self {
        self.params.push(value.into());
        self
    }

    /// Adds several bound parameters referenced by `on`.
    #[must_use]
    pub fn with_params(mut self, params: impl IntoIterator<Item = Value>) -> Self {
        self.params.extend(params);
        self
    }
}

/// A constraint that applies to one alias of a [`RelationPath`].
///
/// PocketBase's `RecordFieldResolver.updateQueryWithCollectionListRule` binds a
/// joined collection's `listRule` to the resolved join alias as an extra
/// predicate (prefixed with an empty-relation escape:
/// `COALESCE(alias.id, '') = '' OR (rule)`). The predicate is evaluated
/// alongside the comparison inside the join product, but outside the
/// multi-match `NOT EXISTS` guard, exactly like Go's top-level `AndWhere`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationConstraint {
    /// Alias of the joined table the predicate refers to.
    pub alias: String,
    /// Trusted resolver SQL, including the empty-relation escape.
    pub sql: String,
    /// Values for `?` placeholders in [`RelationConstraint::sql`].
    pub params: Vec<Value>,
}

impl RelationConstraint {
    /// Creates a constraint for `alias` with no bound parameters.
    #[must_use]
    pub fn new(alias: impl Into<String>, sql: impl Into<String>) -> Self {
        Self {
            alias: alias.into(),
            sql: sql.into(),
            params: Vec::new(),
        }
    }

    /// Adds bound parameters referenced by the predicate.
    #[must_use]
    pub fn with_params(mut self, params: impl IntoIterator<Item = Value>) -> Self {
        self.params.extend(params);
        self
    }
}

/// A correlated relation path that must be traversed before a field can be
/// compared.
///
/// The renderer turns a path into a `LEFT JOIN` product rooted at a synthetic
/// one-row table, which reproduces PocketBase's resolver joins (including the
/// "all related values must match" semantics of non-`?` operators and the
/// `NULL`-extended row used when a relation is empty) without touching the
/// caller's `FROM` clause or producing duplicate rows.
///
/// Steps are de-duplicated by alias when several operands traverse the same
/// path, so `author.name = author.email` compares fields of one related
/// record (like PocketBase's shared join aliases).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RelationPath {
    /// `LEFT JOIN` steps, in order, each targeting a unique alias.
    pub joins: Vec<RelationJoin>,
    /// Extra predicates bound to a join alias (joined-collection `listRule`s).
    pub constraints: Vec<RelationConstraint>,
}

impl RelationPath {
    /// Creates a path from its join steps.
    #[must_use]
    pub fn new(joins: Vec<RelationJoin>) -> Self {
        Self {
            joins,
            constraints: Vec::new(),
        }
    }

    /// Adds a join step.
    #[must_use]
    pub fn with_join(mut self, join: RelationJoin) -> Self {
        self.joins.push(join);
        self
    }

    /// Adds an alias-bound constraint.
    #[must_use]
    pub fn with_constraint(mut self, constraint: RelationConstraint) -> Self {
        self.constraints.push(constraint);
        self
    }

    /// Returns `true` when the path has no join steps.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.joins.is_empty()
    }
}

/// A resolved operand: SQL text, its bound parameters and optional joins.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolvedField {
    sql: String,
    params: Vec<Value>,
    joins: Vec<Join>,
    multi_value: bool,
    null_fallback: NullFallback,
    array_sql: Option<String>,
    relation_path: Option<RelationPath>,
    guard: Option<String>,
    no_multi_match: bool,
}

impl ResolvedField {
    /// Creates a field from raw SQL (trusted; supplied by the resolver).
    #[must_use]
    pub fn expression(sql: impl Into<String>) -> Self {
        Self {
            sql: sql.into(),
            params: Vec::new(),
            joins: Vec::new(),
            multi_value: false,
            null_fallback: NullFallback::Auto,
            array_sql: None,
            relation_path: None,
            guard: None,
            no_multi_match: false,
        }
    }

    /// Creates a field that references the column `identifier`.
    ///
    /// The identifier is quoted as a single SQLite identifier, so embedded
    /// double quotes are escaped safely.
    #[must_use]
    pub fn column(identifier: &str) -> Self {
        Self::expression(quote_identifier(identifier))
    }

    /// Adds one bound parameter.
    #[must_use]
    pub fn with_param(mut self, value: impl Into<Value>) -> Self {
        self.params.push(value.into());
        self
    }

    /// Adds several bound parameters.
    #[must_use]
    pub fn with_params(mut self, params: impl IntoIterator<Item = Value>) -> Self {
        self.params.extend(params);
        self
    }

    /// Adds a join registration.
    #[must_use]
    pub fn with_join(mut self, join: Join) -> Self {
        self.joins.push(join);
        self
    }

    /// Marks the field as holding a multi-value (JSON array) value.
    #[must_use]
    pub fn with_multi_value(mut self, multi_value: bool) -> Self {
        self.multi_value = multi_value;
        self
    }

    /// Selects the `NULL`/empty-string comparison behavior.
    #[must_use]
    pub fn with_null_fallback(mut self, fallback: NullFallback) -> Self {
        self.null_fallback = fallback;
        self
    }

    /// Supplies a SQL expression that coerces this field to a JSON array.
    ///
    /// PocketBase guards multi-value columns with
    /// `CASE WHEN json_valid(col) ... END` before `json_each`/`json_array_length`.
    /// Setting this lets `:length` and `:each` use that expression while plain
    /// comparisons keep using [`ResolvedField::sql`].
    #[must_use]
    pub fn with_array_sql(mut self, sql: impl Into<String>) -> Self {
        self.array_sql = Some(sql.into());
        self
    }

    /// Adds a row-level guard predicate (PocketBase's `AfterBuild`).
    ///
    /// The guard is SQL controlled by the resolver (never end-user input) and
    /// is AND-ed into the comparison without participating in the
    /// "all related values must match" check. It is used for auth
    /// `emailVisibility` filtering.
    #[must_use]
    pub fn with_guard(mut self, sql: impl Into<String>) -> Self {
        self.guard = Some(sql.into());
        self
    }

    /// Disables PocketBase's multi-match "all values" constraint.
    ///
    /// `geoDistance(...)` is documented as not applying the constraint even
    /// when one of its arguments traverses a multi-value relation.
    #[must_use]
    pub fn with_no_multi_match(mut self) -> Self {
        self.no_multi_match = true;
        self
    }

    /// Marks the field as the leaf of a correlated relation path.
    ///
    /// The comparison is rendered inside the path's join product; see
    /// [`RelationPath`].
    #[must_use]
    pub fn with_relation_path(mut self, path: RelationPath) -> Self {
        self.relation_path = Some(path);
        self
    }

    /// Returns the SQL expression.
    #[must_use]
    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// Returns the bound parameters, in placeholder order.
    #[must_use]
    pub fn params(&self) -> &[Value] {
        &self.params
    }

    /// Returns the joins required by this field.
    #[must_use]
    pub fn joins(&self) -> &[Join] {
        &self.joins
    }

    /// Returns the JSON array coercion expression, when configured.
    #[must_use]
    pub fn array_sql(&self) -> Option<&str> {
        self.array_sql.as_deref()
    }

    /// Returns the correlated relation path, when this field is a path leaf.
    #[must_use]
    pub fn relation_path(&self) -> Option<&RelationPath> {
        self.relation_path.as_ref()
    }

    /// Returns the row-level guard predicate, when configured.
    #[must_use]
    pub fn guard(&self) -> Option<&str> {
        self.guard.as_deref()
    }

    /// Returns `true` when the multi-match "all values" constraint is disabled.
    #[must_use]
    pub fn no_multi_match(&self) -> bool {
        self.no_multi_match
    }

    /// Returns `true` when the field holds a multi-value (JSON array) value.
    #[must_use]
    pub fn is_multi_value(&self) -> bool {
        self.multi_value
    }

    /// Returns the configured `NULL`/empty-string behavior.
    #[must_use]
    pub fn null_fallback(&self) -> NullFallback {
        self.null_fallback
    }
}

/// Quotes a SQLite identifier: `foo` becomes `"foo"` and embedded double quotes
/// are doubled.
#[must_use]
pub fn quote_identifier(identifier: &str) -> String {
    let mut out = String::with_capacity(identifier.len() + 2);
    out.push('"');
    for ch in identifier.chars() {
        if ch == '"' {
            out.push('"');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

/// Quotes each path segment and joins them with `.`, for example
/// `["rel_user", "name"]` becomes `"rel_user"."name"`.
#[must_use]
pub fn quote_path<S: AsRef<str>>(segments: &[S]) -> String {
    segments
        .iter()
        .map(|segment| quote_identifier(segment.as_ref()))
        .collect::<Vec<_>>()
        .join(".")
}

/// Maps filter identifiers and macros to SQL.
///
/// Implementations must not interpolate user input into SQL; return `?`
/// placeholders and parameter values instead.
pub trait Resolver {
    /// Resolves a plain identifier (a dotted field path without modifier or
    /// `@` prefix).
    ///
    /// Return [`FilterError::UnresolvedIdentifier`] for identifiers that are not
    /// known: the renderer uses that error to map `true`, `false` and `null`
    /// keywords to SQL literals (PocketBase resolves those identifiers first and
    /// only falls back to literals when the field does not exist).
    fn resolve(&mut self, identifier: &str) -> Result<ResolvedField, FilterError>;

    /// Resolves a macro such as `@now`, `@request.auth.id` or
    /// `@collection.users.name`.
    ///
    /// The macro is passed with its modifier, so a context-aware resolver can
    /// implement `:changed`. The default implementation fails with
    /// [`FilterError::UnresolvedMacro`].
    fn resolve_macro(&mut self, mac: &MacroRef) -> Result<ResolvedField, FilterError> {
        Err(FilterError::UnresolvedMacro {
            macro_name: mac.canonical_with_modifier(),
            offset: mac.offset,
        })
    }

    /// Resolves a function call.
    ///
    /// `args` are the already rendered arguments. The returned SQL may reference
    /// their `?` placeholders, but `params` must only contain *new* parameters:
    /// the renderer appends the argument parameters (in argument order) before
    /// the returned ones. The default implementation is unsupported.
    fn resolve_function(
        &mut self,
        name: &str,
        args: &[ResolvedField],
    ) -> Result<ResolvedField, FilterError> {
        let _ = args;
        Err(FilterError::UnsupportedFunction {
            name: name.to_string(),
        })
    }

    /// Calls [`Resolver::resolve`] and attaches `offset` to resolver errors.
    fn resolve_at(
        &mut self,
        identifier: &str,
        offset: usize,
    ) -> Result<ResolvedField, FilterError> {
        self.resolve(identifier)
            .map_err(|error| error.with_offset(offset))
    }
}

impl<R: Resolver + ?Sized> Resolver for &mut R {
    fn resolve(&mut self, identifier: &str) -> Result<ResolvedField, FilterError> {
        (**self).resolve(identifier)
    }

    fn resolve_macro(&mut self, mac: &MacroRef) -> Result<ResolvedField, FilterError> {
        (**self).resolve_macro(mac)
    }

    fn resolve_function(
        &mut self,
        name: &str,
        args: &[ResolvedField],
    ) -> Result<ResolvedField, FilterError> {
        (**self).resolve_function(name, args)
    }

    fn resolve_at(
        &mut self,
        identifier: &str,
        offset: usize,
    ) -> Result<ResolvedField, FilterError> {
        (**self).resolve_at(identifier, offset)
    }
}

/// A small configurable resolver for tests and simple callers.
///
/// By default (`new`) unknown identifiers are treated as single SQLite columns
/// and quoted, which never panics and cannot inject SQL. Use [`SimpleResolver::strict`]
/// to reject unknown identifiers instead.
#[derive(Debug, Clone)]
pub struct SimpleResolver {
    permissive: bool,
    columns: BTreeMap<String, ResolvedField>,
    macros: BTreeMap<String, ResolvedField>,
}

impl SimpleResolver {
    /// Creates a permissive resolver that quotes unknown identifiers as columns.
    #[must_use]
    pub fn new() -> Self {
        Self {
            permissive: true,
            columns: BTreeMap::new(),
            macros: BTreeMap::new(),
        }
    }

    /// Creates a resolver that rejects unknown identifiers.
    #[must_use]
    pub fn strict() -> Self {
        Self {
            permissive: false,
            columns: BTreeMap::new(),
            macros: BTreeMap::new(),
        }
    }

    /// Registers an explicit SQL mapping for `identifier`.
    ///
    /// `sql` is trusted resolver output; end-user input must be bound through
    /// parameters instead of being formatted into it.
    #[must_use]
    pub fn with_column(mut self, identifier: impl Into<String>, sql: impl Into<String>) -> Self {
        self.columns
            .insert(identifier.into(), ResolvedField::expression(sql));
        self
    }

    /// Registers a fully built field for `identifier`.
    #[must_use]
    pub fn with_resolved(mut self, identifier: impl Into<String>, field: ResolvedField) -> Self {
        self.columns.insert(identifier.into(), field);
        self
    }

    /// Registers a multi-value (JSON array) column.
    #[must_use]
    pub fn with_multi_column(
        mut self,
        identifier: impl Into<String>,
        sql: impl Into<String>,
    ) -> Self {
        let sql = sql.into();
        self.columns.insert(
            identifier.into(),
            ResolvedField::expression(sql.clone())
                .with_multi_value(true)
                .with_array_sql(sql),
        );
        self
    }

    /// Registers a relation column that requires a join.
    #[must_use]
    pub fn with_join_column(
        mut self,
        identifier: impl Into<String>,
        sql: impl Into<String>,
        join: Join,
    ) -> Self {
        self.columns.insert(
            identifier.into(),
            ResolvedField::expression(sql).with_join(join),
        );
        self
    }

    /// Binds a macro to a constant value.
    ///
    /// A `null` value resolves to the SQL `NULL` literal (matching PocketBase's
    /// missing request fields); every other value becomes a bound parameter.
    #[must_use]
    pub fn bind_macro(mut self, macro_name: impl Into<String>, value: impl Into<Value>) -> Self {
        let value = value.into();
        let field = if value.is_null() {
            ResolvedField::expression("NULL")
        } else {
            ResolvedField::expression("?").with_param(value)
        };
        self.macros.insert(macro_name.into(), field);
        self
    }

    /// Binds a macro to a fully built field (SQL expression and joins).
    #[must_use]
    pub fn bind_macro_sql(mut self, macro_name: impl Into<String>, field: ResolvedField) -> Self {
        self.macros.insert(macro_name.into(), field);
        self
    }
}

impl Default for SimpleResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl Resolver for SimpleResolver {
    fn resolve(&mut self, identifier: &str) -> Result<ResolvedField, FilterError> {
        if let Some(field) = self.columns.get(identifier) {
            return Ok(field.clone());
        }
        if self.permissive {
            let lower = identifier.to_ascii_lowercase();
            if matches!(lower.as_str(), "true" | "false" | "null") {
                return Err(FilterError::UnresolvedIdentifier {
                    identifier: identifier.to_string(),
                    offset: 0,
                });
            }
            return Ok(ResolvedField::column(identifier));
        }
        Err(FilterError::UnresolvedIdentifier {
            identifier: identifier.to_string(),
            offset: 0,
        })
    }

    fn resolve_macro(&mut self, mac: &MacroRef) -> Result<ResolvedField, FilterError> {
        let with_modifier = mac.canonical_with_modifier();
        if let Some(field) = self.macros.get(&with_modifier) {
            return Ok(field.clone());
        }
        let canonical = mac.canonical();
        if let Some(field) = self.macros.get(&canonical) {
            return Ok(field.clone());
        }
        Err(FilterError::UnresolvedMacro {
            macro_name: with_modifier,
            offset: mac.offset,
        })
    }
}
