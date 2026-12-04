//! PocketBase record filter compilation.
//!
//! This module is the schema-aware [`Resolver`] used by REST rules, client
//! `?filter=` parameters and realtime subscription filters. It reproduces
//! PocketBase's [`core.RecordFieldResolver`] for the subset Ferrobase supports:
//!
//! - dotted relation paths (`author.name`, `author.company.city`), including
//!   multi-value relations (`reviewers.name`) with PocketBase's "all related
//!   values must match unless the operator is `?`" semantics;
//! - back relations (`comments_via_post.text`);
//! - `@collection.<name>[:alias].<path>` joins;
//! - `@request.auth.<path>` (relation paths from the authenticated record);
//! - JSON/geoPoint sub-paths (`data.a.b`, `point.lat`) through
//!   `JSON_EXTRACT`, with PocketBase's `NULL` fallback disabled;
//! - every PocketBase time macro (`@now`, `@yesterday`, `@tomorrow`,
//!   `@second`, `@minute`, `@hour`, `@day`, `@month`, `@weekday`, `@year`,
//!   `@todayStart`, `@todayEnd`, `@monthStart`, `@monthEnd`, `@yearStart`,
//!   `@yearEnd`) with Go's UTC date semantics and
//!   `YYYY-MM-DD HH:MM:SS.sssZ` formatting;
//!
//! # SQL shape
//!
//! PocketBase `LEFT JOIN`s the traversed relations onto the caller's query and
//! adds `NOT EXISTS (...)` "multi-match" checks for non-`?` operators. Adding
//! joins to the outer query is not possible for every Ferrobase call site (for
//! example a realtime subscription filter is evaluated as a single-row
//! `SELECT COUNT(*) ... WHERE id = ?`), so this resolver emits a **correlated
//! product** instead:
//!
//! ```text
//! EXISTS (SELECT 1 FROM (SELECT 1) AS "__fb_path"
//!          LEFT JOIN "users" AS "posts_author" ON "posts_author"."id" = "posts"."author"
//!          WHERE <comparison>)
//! AND NOT EXISTS (SELECT 1 FROM (SELECT 1) AS "__fb_path"
//!          LEFT JOIN "users" AS "posts_author" ON "posts_author"."id" = "posts"."author"
//!          WHERE NOT (<comparison>))
//! ```
//!
//! The synthetic one-row root reproduces the `NULL`-extended row PocketBase gets
//! from `LEFT JOIN` for empty relations; the `EXISTS`/`NOT EXISTS` pair
//! reproduces both "at least one related value matches" and "every related
//! value matches". No rows are duplicated and the caller's query needs no
//! `DISTINCT`, de-duplication or extra join bookkeeping, so rules and realtime
//! filters benefit automatically.
//!
//! Aliases are derived from the traversed path (like PocketBase:
//! `posts_author`, `posts_author_company`, ...), so two comparisons that
//! reference the same relation share one join inside the product (for example
//! `author.name = author.email` compares fields of the same related record).
//!
//! # Request macros
//!
//! `@request.context`, `@request.method`, `@request.headers.*`,
//! `@request.query.*` and `@request.body.*` are bound through
//! [`FilterCompiler::with_request`]/[`FilterCompiler::with_body`]. Missing
//! request values (including an unbound method) resolve to `NULL`, matching
//! PocketBase's `resolveStaticRequestField`. `@request.body.<relation>.<path>`
//! joins the relation collection against the submitted relation id(s), like
//! PocketBase's `processRequestBodyRelationField`.
//!
//! Client `?filter=`/`?sort=` parameters are compiled with
//! [`FilterCompiler::with_allow_hidden_fields`]`(false)` for non-superusers, so
//! a reference to a hidden field fails with
//! [`FilterError::NonFilterableField`]. Every traversed relation (forward or
//! back relation, `@collection.*` or `@request.auth.*` join) is gated the same
//! way: PocketBase's `registerJoin` also requires the joined collection to have
//! a non-nil `listRule` when `allowHiddenFields` is disabled, so a nil rule
//! fails with [`FilterError::NonFilterableCollection`]. Collection rules keep
//! the default (`true`) and may reference hidden fields and restricted
//! collections.
//!
//! # Known gaps
//!
//! - A joined collection's non-empty `listRule` is gated (requires non-nil)
//!   but not applied as an additional constraint on client filters.
//! - `:each`/`:length` follow PocketBase's `MultiValuer` rules: they are
//!   ignored on scalar fields and plain relation-path leaves, and `:each`
//!   requires *every* element to match for non-`?` operators.
//! - Auth `email` fields are guarded by `emailVisibility = TRUE` whenever
//!   hidden fields are not allowed (every non-superuser client filter);
//!   `@request.auth.email` is exempt, like Go's `IgnoreEmailVisibility(true)`.
//! - `@request.body.<relation>.<path>` uses a stable join alias instead of
//!   PocketBase's per-resolution random suffix; the resulting SQL semantics are
//!   the same.

use chrono::{Datelike, Duration, NaiveDate, Timelike, Utc};
use ferrobase_filter::{
    FilterError, MacroKind, MacroRef, NullFallback, RelationConstraint, RelationJoin, RelationPath,
    ResolvedField, Resolver, TimeMacro, parse, quote_identifier,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::util::{format_datetime, parse_datetime};
use crate::{Collection, Field, FieldType};

/// Maximum number of relation hops accepted in a single path.
///
/// PocketBase's `maxNestedRels` is 6: six hops plus a leaf field are allowed,
/// seven hops are rejected.
pub const MAX_NESTED_RELATIONS: usize = 6;

/// The authenticated record values available to `@request.auth.*` macros.
///
/// Only the identifiers are needed: plain auth identifiers (`id`,
/// `collectionId`, `collectionName`) are bound as parameters, and every other
/// auth field is resolved through the auth collection join.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FilterAuth {
    /// Owning (auth) collection id.
    pub collection_id: String,
    /// Authenticated record id.
    pub record_id: String,
}

/// A resolved SQL predicate plus its bound parameters.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledFilter {
    /// SQLite predicate with `?` placeholders.
    pub sql: String,
    /// Bound parameter values, in placeholder order.
    pub params: Vec<Value>,
}

/// One resolved field identifier plus the joins and bind parameters it needs.
///
/// This mirrors PocketBase's `search.ResolverResult`
/// (`core/record_field_resolver.go:302`), with the relation joins lifted out of
/// the resolver's internal accumulation so a handler can decide where to put
/// them:
///
/// - [`ResolveResult::identifier`] is the SQL expression to paste into the
///   caller's `WHERE` (`"posts_author"."name"`);
/// - [`ResolveResult::joins`] maps every relation alias the identifier needs to
///   its `ON` condition (`"posts_author" -> "posts_author"."id" =
///   "posts"."author"`). A `BTreeMap` iterates the nested-path aliases in
///   prefix order (`posts_author` before `posts_author_company`), which is also
///   a valid `LEFT JOIN` order;
/// - [`ResolveResult::params`] holds the `?` bindings needed, in the same
///   order: the `ON` parameters of [`ResolveResult::joins`] (in map order)
///   first, then the identifier's own parameters.
///
/// Joined-collection `listRule` constraints are not part of this shape, exactly
/// like Go's `ResolverResult`: PocketBase applies them through
/// `RecordFieldResolver.UpdateQuery`, and Ferrobase applies them inside its
/// correlated renderer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveResult {
    /// SQL identifier for the resolved field.
    pub identifier: String,
    /// Bound values for the `?` placeholders in `identifier` and the join
    /// `ON` conditions, in that placeholder order.
    pub params: Vec<Value>,
    /// Relation join alias -> `ON` condition for every join the identifier
    /// requires.
    pub joins: BTreeMap<String, String>,
}

impl ResolveResult {
    /// Projects a renderer-shaped [`ResolvedField`] onto PocketBase's resolver
    /// result shape.
    fn from_field(field: &ResolvedField) -> Self {
        let mut joins = BTreeMap::new();
        // Parameters of each join `ON`, keyed by alias so they follow the map's
        // iteration order in `params`.
        let mut join_params: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        if let Some(path) = field.relation_path() {
            for join in &path.joins {
                joins.insert(join.alias.clone(), join.on.clone());
                if !join.params.is_empty() {
                    join_params.insert(join.alias.clone(), join.params.clone());
                }
            }
        }
        // Resolver-registered joins (PocketBase's `search.Join`) carry an
        // optional `ON` and no parameters; include them when present.
        for join in field.joins() {
            if let Some(on) = join.on.clone() {
                joins.entry(join.alias.clone()).or_insert(on);
            }
        }
        let mut params = Vec::new();
        for alias in joins.keys() {
            if let Some(values) = join_params.get(alias) {
                params.extend(values.iter().cloned());
            }
        }
        params.extend(field.params().iter().cloned());
        Self {
            identifier: field.sql().to_owned(),
            params,
            joins,
        }
    }
}

/// A resolved client `?sort=` field.
///
/// Mirrors Go's `search.SortField.BuildExpr` result: a plain SQL identifier
/// (relation path leaves and JSON extraction expressions included) plus the
/// `LEFT JOIN` steps the caller must add to its query for dotted relation
/// paths. PocketBase's resolver appends these joins through
/// `RecordFieldResolver.UpdateQuery`.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledSortField {
    /// SQLite sort expression (without the `ASC`/`DESC` direction).
    pub sql: String,
    /// `LEFT JOIN` steps required by a dotted relation path, in order.
    pub joins: Vec<ferrobase_filter::RelationJoin>,
    /// Extra predicates bound to one of [`CompiledSortField::joins`]' aliases.
    ///
    /// Go's `RecordFieldResolver.UpdateQuery` ANDs each joined collection's
    /// `listRule` into the query even when the join was registered by a sort
    /// field, so callers must append these to their `WHERE` clause whenever
    /// [`CompiledSortField::joins`] is non-empty.
    pub constraints: Vec<ferrobase_filter::RelationConstraint>,
    /// The sort path traverses a multiple relation, a back relation or a
    /// multi-value `:each` expansion, so one base record can produce several
    /// joined rows.
    ///
    /// Such a sort key comes from an implementation-selected *representative*
    /// joined row when the list query runs `SELECT DISTINCT base.* ... ORDER BY
    /// joined.column`. Callers that paginate must add a deterministic
    /// tie-breaker of their own (Ferrobase appends the base `id`) so two base
    /// records whose representative values tie can never swap places between
    /// pages. Single-valued relation paths are not flagged: they produce
    /// exactly one row per base record.
    pub multi_value: bool,
}

/// Compiles filter expressions against a collection schema.
///
/// ```no_run
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use ferrobase_schema::{Collection, Field, filter::FilterCompiler};
///
/// let mut authors = Collection::new_base("authors");
/// authors.add_field(Field::text("name"));
/// let mut posts = Collection::new_base("posts");
/// posts.add_field(Field::relation("author", &authors.id, 1));
/// let collections = vec![authors, posts];
///
/// let compiled = FilterCompiler::new(&collections, &collections[1])
///     .compile("author.name = 'Alice'")?;
/// assert!(compiled.sql.contains("LEFT JOIN"));
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct FilterCompiler<'a> {
    collections: &'a [Collection],
    base: &'a Collection,
    auth: Option<FilterAuth>,
    now: String,
    context: String,
    method: Option<String>,
    headers: std::collections::BTreeMap<String, String>,
    query: std::collections::BTreeMap<String, String>,
    body: Option<serde_json::Map<String, Value>>,
    allow_hidden_fields: bool,
}

impl<'a> FilterCompiler<'a> {
    /// Creates a compiler for `base` with access to every collection.
    #[must_use]
    pub fn new(collections: &'a [Collection], base: &'a Collection) -> Self {
        Self {
            collections,
            base,
            auth: None,
            now: crate::now_timestamp(),
            context: "default".to_owned(),
            method: None,
            headers: std::collections::BTreeMap::new(),
            query: std::collections::BTreeMap::new(),
            body: None,
            allow_hidden_fields: true,
        }
    }

    /// Supplies the authenticated record for `@request.auth.*` macros.
    #[must_use]
    pub fn with_auth(mut self, auth: Option<FilterAuth>) -> Self {
        self.auth = auth;
        self
    }

    /// Overrides the UTC instant used by every time macro (useful for
    /// deterministic tests).
    #[must_use]
    pub fn with_now(mut self, now: impl Into<String>) -> Self {
        self.now = now.into();
        self
    }

    /// Overrides `@request.context` (`"default"` for normal API requests,
    /// `"expand"` inside relation expansion, `"realtime"` for subscriptions).
    #[must_use]
    pub fn with_context(mut self, context: impl Into<String>) -> Self {
        self.context = context.into();
        self
    }

    /// Binds the `@request.method`/`@request.headers.*`/`@request.query.*`
    /// values of the current request (or of the mock realtime request).
    #[must_use]
    pub fn with_request(
        mut self,
        method: Option<impl Into<String>>,
        headers: std::collections::BTreeMap<String, String>,
        query: std::collections::BTreeMap<String, String>,
    ) -> Self {
        self.method = method.map(Into::into);
        self.headers = headers;
        self.query = query;
        self
    }

    /// Binds the submitted `@request.body.*` values.
    #[must_use]
    pub fn with_body(mut self, body: serde_json::Map<String, Value>) -> Self {
        self.body = Some(body);
        self
    }

    /// Enables or disables references to hidden fields.
    ///
    /// PocketBase constructs the resolver with `allowHiddenFields=true` for
    /// collection rules and then calls `SetAllowHiddenFields(false)` for
    /// client-side `?filter=`/`?sort=` parameters of non-superusers. The
    /// default here is `true` (rules); client filters opt out explicitly.
    #[must_use]
    pub fn with_allow_hidden_fields(mut self, allow: bool) -> Self {
        self.allow_hidden_fields = allow;
        self
    }

    /// Parses and compiles `expression` into SQL and bound parameters.
    ///
    /// # Errors
    ///
    /// Returns a [`FilterError`] for invalid syntax, unknown fields, unknown
    /// collections and paths deeper than [`MAX_NESTED_RELATIONS`].
    pub fn compile(&self, expression: &str) -> Result<CompiledFilter, FilterError> {
        let expr = parse(expression)?;
        let mut resolver = self.resolver();
        let compiled = expr.compile(&mut resolver)?;
        Ok(CompiledFilter {
            sql: compiled.sql,
            params: compiled.params,
        })
    }

    /// Resolves one client `?sort=` field like Go's `search.SortField.BuildExpr`.
    ///
    /// The returned SQL is the field resolver's identifier, so dotted relation
    /// paths (`author.name`) and JSON/geoPoint paths (`data.x`) work exactly
    /// like in a client `?filter=`. `joins` contains the `LEFT JOIN` steps the
    /// caller must append to its query for relation paths (Go's
    /// `RecordFieldResolver.UpdateQuery`).
    ///
    /// Following Go, a sort field that does not resolve to a plain column
    /// identifier is rejected: bound parameters (`@now`, `@request.*`, plain
    /// values) and `NULL` identifiers are invalid sort fields. Special keys
    /// (`@random`, `@rowid`) are handled by the caller before this point.
    ///
    /// # Errors
    ///
    /// Returns a [`FilterError`] for unknown/invalid fields, hidden fields when
    /// hidden-field filtering is disabled, and relation joins rejected by the
    /// hidden-field gate.
    pub fn resolve_sort(&self, name: &str) -> Result<CompiledSortField, FilterError> {
        let (field_name, modifier) = split_sort_modifier(name)?;
        let mut resolver = self.resolver();
        let field = resolver.resolve(field_name)?;
        let field = apply_sort_modifier(field, modifier)?;

        // Go: `err != nil || len(result.Params) > 0 || result.Identifier == "" ||
        // strings.EqualFold(result.Identifier, "null")`.
        if !field.params().is_empty()
            || field.sql().is_empty()
            || field.sql().eq_ignore_ascii_case("null")
        {
            return Err(FilterError::UnresolvedIdentifier {
                identifier: name.to_owned(),
                offset: 0,
            });
        }

        let joins = field
            .relation_path()
            .map(|path| path.joins.clone())
            .unwrap_or_default();
        let constraints = field
            .relation_path()
            .map(|path| path.constraints.clone())
            .unwrap_or_default();
        // The joins generated for plain relation/JSON paths never bind
        // parameters. A parameterized join would need its values interleaved
        // before the caller's filter parameters, which no supported sort path
        // produces.
        if joins.iter().any(|join| !join.params.is_empty()) {
            return Err(FilterError::Unsupported(
                "sort fields with parameterized relation joins are not supported",
            ));
        }

        let multi_value = field.is_multi_value();
        Ok(CompiledSortField {
            sql: field.sql().to_owned(),
            joins,
            constraints,
            multi_value,
        })
    }

    /// Builds the resolver with the compiler's request data.
    fn resolver(&self) -> RecordFilterResolver<'a> {
        RecordFilterResolver {
            collections: self.collections,
            base: self.base,
            base_alias: None,
            auth: self.auth.clone(),
            now: self.now.clone(),
            context: self.context.clone(),
            method: self.method.clone(),
            headers: self.headers.clone(),
            query: self.query.clone(),
            body: self.body.clone(),
            allow_hidden_fields: self.allow_hidden_fields,
        }
    }
}

/// Atomic suffix for `:each` sort joins, keeping aliases unique when several
/// sort fields iterate arrays.
static SORT_EACH_ALIAS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Splits PocketBase's `field:modifier` sort token.
///
/// Go's `splitModifier` treats anything that is not exactly two colon parts as
/// a plain field name; a two-part token with an unknown suffix is an error.
fn split_sort_modifier(name: &str) -> Result<(&str, Option<&str>), FilterError> {
    let parts: Vec<&str> = name.split(':').collect();
    if parts.len() != 2 {
        return Ok((name, None));
    }
    match parts[1] {
        "isset" | "each" | "length" | "lower" | "changed" => Ok((parts[0], Some(parts[1]))),
        _ => Err(FilterError::UnresolvedIdentifier {
            identifier: name.to_owned(),
            offset: 0,
        }),
    }
}

/// Applies a sort field modifier exactly like PocketBase's
/// `finalizeActivePropsProcessing`: `:length`/`:each` only for multi-value
/// fields, `:lower` wraps the identifier, and `:isset`/`:changed` are ignored.
fn apply_sort_modifier(
    field: ResolvedField,
    modifier: Option<&str>,
) -> Result<ResolvedField, FilterError> {
    let Some(modifier) = modifier else {
        return Ok(field);
    };
    match modifier {
        "lower" => {
            let mut out = ResolvedField::expression(format!("LOWER({})", field.sql()))
                .with_multi_value(field.is_multi_value());
            if let Some(path) = field.relation_path() {
                out = out.with_relation_path(path.clone());
            }
            Ok(out)
        }
        "length" => {
            let Some(array) = field.array_sql() else {
                return Ok(field);
            };
            let mut out = ResolvedField::expression(format!("json_array_length({array})"))
                .with_multi_value(field.is_multi_value());
            if let Some(path) = field.relation_path() {
                out = out.with_relation_path(path.clone());
            }
            Ok(out)
        }
        "each" => {
            let Some(array) = field.array_sql() else {
                return Ok(field);
            };
            let suffix = SORT_EACH_ALIAS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let alias = format!("__sort_each_{suffix}");
            let mut path = field.relation_path().cloned().unwrap_or_default();
            path.joins.push(RelationJoin::new(
                format!("json_each({array})"),
                alias.clone(),
                "1",
            ));
            Ok(
                ResolvedField::expression(format!("{}.value", quote_identifier(&alias)))
                    .with_relation_path(path)
                    .with_multi_value(true),
            )
        }
        // Go ignores these two for regular sort fields.
        "isset" | "changed" => Ok(field),
        _ => Ok(field),
    }
}

/// The schema-aware [`Resolver`] implementation used by [`FilterCompiler`].
#[derive(Debug, Clone)]
pub struct RecordFilterResolver<'a> {
    collections: &'a [Collection],
    base: &'a Collection,
    /// SQL alias of the base collection when this resolver compiles a joined
    /// collection's `listRule` (Go's `baseCollectionAlias`).
    base_alias: Option<String>,
    auth: Option<FilterAuth>,
    now: String,
    context: String,
    method: Option<String>,
    headers: std::collections::BTreeMap<String, String>,
    query: std::collections::BTreeMap<String, String>,
    body: Option<serde_json::Map<String, Value>>,
    allow_hidden_fields: bool,
}

impl<'a> RecordFilterResolver<'a> {
    /// Creates a resolver for `base` with access to every collection.
    #[must_use]
    pub fn new(collections: &'a [Collection], base: &'a Collection) -> Self {
        Self {
            collections,
            base,
            base_alias: None,
            auth: None,
            now: crate::now_timestamp(),
            context: "default".to_owned(),
            method: None,
            headers: std::collections::BTreeMap::new(),
            query: std::collections::BTreeMap::new(),
            body: None,
            allow_hidden_fields: true,
        }
    }

    /// Supplies the authenticated record for `@request.auth.*` macros.
    #[must_use]
    pub fn with_auth(mut self, auth: Option<FilterAuth>) -> Self {
        self.auth = auth;
        self
    }

    /// Overrides the UTC instant used by every time macro.
    #[must_use]
    pub fn with_now(mut self, now: impl Into<String>) -> Self {
        self.now = now.into();
        self
    }

    /// Overrides `@request.context`.
    #[must_use]
    pub fn with_context(mut self, context: impl Into<String>) -> Self {
        self.context = context.into();
        self
    }

    /// Binds mock request macro values.
    #[must_use]
    pub fn with_request(
        mut self,
        method: Option<String>,
        headers: std::collections::BTreeMap<String, String>,
        query: std::collections::BTreeMap<String, String>,
    ) -> Self {
        self.method = method;
        self.headers = headers;
        self.query = query;
        self
    }

    /// Binds the submitted `@request.body.*` values.
    #[must_use]
    pub fn with_body(mut self, body: serde_json::Map<String, Value>) -> Self {
        self.body = Some(body);
        self
    }

    /// Enables or disables references to hidden fields.
    #[must_use]
    pub fn with_allow_hidden_fields(mut self, allow: bool) -> Self {
        self.allow_hidden_fields = allow;
        self
    }

    /// Rejects `field` when hidden-field filtering is disabled.
    fn check_filterable(&self, field: &Field) -> Result<(), FilterError> {
        if field.hidden && !self.allow_hidden_fields {
            return Err(FilterError::NonFilterableField {
                name: field.name.clone(),
            });
        }
        Ok(())
    }

    /// Rejects a join to a collection without a `listRule` when hidden-field
    /// filtering is disabled.
    ///
    /// This is Go's `RecordFieldResolver.registerJoin` gate: when
    /// `allowHiddenFields` is `false` (a non-superuser client filter) the
    /// resolver treats the whole joined collection like a hidden field and
    /// requires `listRule != nil`. A nil rule means "superusers only", so the
    /// join would leak records the caller may not list; the returned error is
    /// reported as PocketBase's generic client-filter 400.
    fn check_join_collection(&self, collection: &Collection) -> Result<(), FilterError> {
        if !self.allow_hidden_fields && collection.list_rule.is_none() {
            return Err(FilterError::NonFilterableCollection {
                name: collection.name.clone(),
            });
        }
        Ok(())
    }

    /// Builds Go's joined-collection `listRule` extra predicate for `alias`.
    ///
    /// `RecordFieldResolver.updateQueryWithCollectionListRule` compiles the
    /// joined collection's rule with `baseCollection = <joined collection>`,
    /// `baseCollectionAlias = <join alias>` and `allowHiddenFields = true`,
    /// then ANDs `id='' || (RULE)` at the top query level. The empty-id escape
    /// keeps client filters usable when a referenced relation is missing: the
    /// `LEFT JOIN` produces a `NULL`-extended row there, so `COALESCE(id, '')`
    /// is `''` and the constraint passes.
    ///
    /// The predicate is returned as an alias-bound [`RelationConstraint`] so
    /// the renderer can evaluate it *inside* the comparison's join product
    /// (sharing the related row) but outside the multi-match guard, which is
    /// the same relationship Go's top-level `AndWhere` + shared aliases have.
    fn rule_constraint(
        &self,
        collection: &'a Collection,
        alias: &str,
    ) -> Result<Option<RelationConstraint>, FilterError> {
        if self.allow_hidden_fields {
            return Ok(None);
        }
        let Some(rule) = collection
            .list_rule
            .as_deref()
            .filter(|rule| !rule.trim().is_empty())
        else {
            return Ok(None);
        };
        let expr = parse(rule)?;
        let mut resolver = RecordFilterResolver {
            collections: self.collections,
            base: collection,
            base_alias: Some(alias.to_owned()),
            auth: self.auth.clone(),
            now: self.now.clone(),
            context: self.context.clone(),
            method: self.method.clone(),
            headers: self.headers.clone(),
            query: self.query.clone(),
            body: self.body.clone(),
            // Go's clone resolver intentionally allows hidden fields so a
            // collection's own rule can reference its hidden columns.
            allow_hidden_fields: true,
        };
        let compiled = expr.compile(&mut resolver)?;
        let sql = format!(
            "(COALESCE({}.{}, '') = '' OR ({}))",
            quote_identifier(alias),
            quote_identifier("id"),
            compiled.sql
        );
        Ok(Some(RelationConstraint {
            alias: alias.to_owned(),
            sql,
            params: compiled.params,
        }))
    }

    fn find_collection(&self, name_or_id: &str) -> Option<&'a Collection> {
        self.collections
            .iter()
            .find(|collection| collection.name == name_or_id || collection.id == name_or_id)
    }

    /// Resolves `@request.body.<path>`.
    ///
    /// `@request.body.<relation>.<path>` follows PocketBase's
    /// `processRequestBodyRelationField`: the referenced collection is joined
    /// against the submitted relation id(s), so a rule such as
    /// `@request.body.author.name = 'Alice'` checks the joined record instead
    /// of the raw id string. A missing relation value resolves to `NULL`.
    ///
    /// Every other path mirrors `resolveStaticRequestField`: missing keys, a
    /// missing body and non-object intermediate values all resolve to `NULL`.
    /// Plain scalars are bound as parameters; arrays and objects are bound as
    /// their JSON text (Go falls back to `json.Marshal` for non-castable
    /// values).
    fn resolve_body(
        &mut self,
        path: &[String],
        canonical: &str,
    ) -> Result<ResolvedField, FilterError> {
        // Go only takes the relation join branch when the first path segment is
        // a known relation field of the base collection (`bodyField.Type() ==
        // FieldTypeRelation && totalProps > 3`).
        if path.len() > 1
            && let Some(field) = self.base.field(&path[0])
            && field.field_type == FieldType::Relation
        {
            return self.resolve_body_relation(field, &path[1..], canonical);
        }

        let Some(body) = self.body.as_ref() else {
            return Ok(null_field());
        };
        let mut current = body.get(path.first().map(String::as_str).unwrap_or_default());
        for segment in path.iter().skip(1) {
            current = current
                .and_then(Value::as_object)
                .and_then(|object| object.get(segment));
        }
        Ok(match current {
            None | Some(Value::Null) => null_field(),
            Some(value @ (Value::String(_) | Value::Bool(_) | Value::Number(_))) => {
                param_field(value.clone())
            }
            Some(value) => param_field(value.to_string()),
        })
    }

    /// Joins the collection of a `@request.body.<relation>` field and walks the
    /// remaining path (`@request.body.author.name` → authors join + `name`).
    fn resolve_body_relation(
        &mut self,
        field: &'a Field,
        rest: &[String],
        canonical: &str,
    ) -> Result<ResolvedField, FilterError> {
        let options = field.as_relation().map_err(|_| unresolved(canonical))?;
        let target = self
            .find_collection(&options.collection_id)
            .ok_or_else(|| unresolved(canonical))?;
        // Go's `registerJoin` gate applies to `@request.body.<relation>` joins
        // as well.
        self.check_join_collection(target)?;
        let ids = self.body_relation_ids(&field.name);
        if ids.is_empty() {
            return Ok(null_field());
        }

        let alias = format!(
            "__data_{}_{}",
            columnify(&target.name),
            columnify(&field.name)
        );
        let placeholders = vec!["?"; ids.len()].join(", ");
        let join = RelationJoin::new(
            quote_identifier(&target.name),
            alias.clone(),
            format!(
                "{}.{} IN ({placeholders})",
                quote_identifier(&alias),
                quote_identifier("id")
            ),
        )
        .with_params(ids.into_iter().map(Value::String));
        let state = WalkState {
            collection: target,
            alias: alias.clone(),
            joins: vec![join],
            constraints: self.rule_constraint(target, &alias)?.into_iter().collect(),
            multi: false,
            guard_auth_email: true,
        };
        let segments: Vec<&str> = rest.iter().map(String::as_str).collect();
        self.walk(state, &segments, canonical)
    }

    /// Reads the submitted relation id(s) for `field` like Go's
    /// `list.ToUniqueStringSlice`: a single string (or a JSON encoded array in
    /// a multipart string), an array of strings/numbers and numbers are all
    /// accepted; empty values and duplicates are dropped in order.
    fn body_relation_ids(&self, field: &str) -> Vec<String> {
        let Some(value) = self.body.as_ref().and_then(|body| body.get(field)) else {
            return Vec::new();
        };

        let mut ids = Vec::new();
        match value {
            Value::Null | Value::Object(_) => {}
            Value::String(text) if text.is_empty() => {}
            Value::String(text) => {
                if text.contains('[') {
                    // Go unmarshals into `[]string`; anything that is not a
                    // JSON string array (including `[1]`) falls back to the
                    // raw string as a single id.
                    match serde_json::from_str::<Vec<String>>(text) {
                        Ok(items) => ids.extend(items),
                        Err(_) => ids.push(text.clone()),
                    }
                } else {
                    ids.push(text.clone());
                }
            }
            Value::Array(items) => ids.extend(items.iter().filter_map(json_id_string)),
            other => {
                if let Some(id) = json_id_string(other) {
                    ids.push(id);
                }
            }
        }

        // Go's `NonzeroUniques`: drop empty values, keep first-seen order.
        let mut seen = std::collections::BTreeSet::new();
        ids.retain(|id| !id.is_empty() && seen.insert(id.clone()));
        ids
    }

    /// Resolves a PocketBase time macro against the compiler's UTC "now".
    ///
    /// Go looks the raw token up in its macro table *before* the field resolver
    /// runs, so a modifier makes the token a non-macro (`@now:upper` fails to
    /// resolve and the whole filter is rejected). Ferrobase parses the modifier
    /// separately, so it is rejected here explicitly.
    fn resolve_time_macro(
        &self,
        time: TimeMacro,
        mac: &MacroRef,
    ) -> Result<ResolvedField, FilterError> {
        if mac.modifier.is_some() {
            return Err(FilterError::UnresolvedMacro {
                macro_name: mac.canonical_with_modifier(),
                offset: mac.offset,
            });
        }
        Ok(param_field(time_macro_value(&self.now, time)))
    }

    /// Resolves a plain dotted identifier from the base collection.
    fn resolve_plain(&mut self, identifier: &str) -> Result<ResolvedField, FilterError> {
        let segments: Vec<&str> = identifier.split('.').collect();
        let state = WalkState {
            collection: self.base,
            alias: self
                .base_alias
                .clone()
                .unwrap_or_else(|| columnify(&self.base.name)),
            joins: Vec::new(),
            constraints: Vec::new(),
            multi: false,
            guard_auth_email: true,
        };
        self.walk(state, &segments, identifier)
    }

    /// Resolves `@collection.<name>[:alias].<path>`.
    fn resolve_collection(
        &mut self,
        collection: &str,
        alias: Option<&str>,
        path: &[String],
        canonical: &str,
    ) -> Result<ResolvedField, FilterError> {
        let target = self
            .find_collection(collection)
            .ok_or_else(|| unresolved_macro(canonical))?;
        self.check_join_collection(target)?;
        if path.is_empty() {
            return Err(unresolved_macro(canonical));
        }
        let alias = match alias {
            Some(alias) if !alias.is_empty() => format!("__collection_alias_{}", columnify(alias)),
            _ => format!("__collection_{}", columnify(&target.name)),
        };
        let state = WalkState {
            collection: target,
            alias: alias.clone(),
            joins: vec![RelationJoin::new(
                quote_identifier(&target.name),
                alias.clone(),
                "1",
            )],
            constraints: self.rule_constraint(target, &alias)?.into_iter().collect(),
            multi: false,
            guard_auth_email: true,
        };
        let segments: Vec<&str> = path.iter().map(String::as_str).collect();
        self.walk(state, &segments, canonical)
    }

    /// Resolves `@request.auth.<path>`.
    ///
    /// Missing auth fields resolve to `NULL` (PocketBase's
    /// `nullifyMisingField`), and a guest request resolves the whole macro to
    /// `NULL`.
    fn resolve_auth(
        &mut self,
        path: &[String],
        canonical: &str,
    ) -> Result<ResolvedField, FilterError> {
        let Some(auth) = self.auth.clone() else {
            return Ok(null_field());
        };
        if path.is_empty() {
            return Err(unresolved_macro(canonical));
        }
        if path.len() == 1 {
            match path[0].as_str() {
                "id" => return Ok(param_field(auth.record_id)),
                "collectionId" => return Ok(param_field(auth.collection_id)),
                "collectionName" => {
                    let Some(collection) = self.find_collection(&auth.collection_id) else {
                        return Ok(null_field());
                    };
                    return Ok(param_field(collection.name.clone()));
                }
                _ => {}
            }
        }
        let Some(collection) = self.find_collection(&auth.collection_id) else {
            return Ok(null_field());
        };
        self.check_join_collection(collection)?;
        let alias = format!("__auth_{}", columnify(&collection.name));
        let auth_join = RelationJoin::new(
            quote_identifier(&collection.name),
            alias.clone(),
            format!(
                "{}.{} = ?",
                quote_identifier(&alias),
                quote_identifier("id")
            ),
        )
        .with_param(auth.record_id);
        let state = WalkState {
            collection,
            alias: alias.clone(),
            joins: vec![auth_join],
            constraints: self
                .rule_constraint(collection, &alias)?
                .into_iter()
                .collect(),
            multi: false,
            // `@request.auth.email` is bound from the auth record with
            // `IgnoreEmailVisibility(true)` in Go, so it never carries the
            // auth-email visibility guard.
            guard_auth_email: false,
        };
        let segments: Vec<&str> = path.iter().map(String::as_str).collect();
        match self.walk(state, &segments, canonical) {
            Ok(field) => Ok(field),
            Err(FilterError::UnresolvedIdentifier { .. } | FilterError::Unsupported(_)) => {
                Ok(null_field())
            }
            Err(error) => Err(error),
        }
    }

    /// Walks `segments` from `state`, registering relation joins.
    fn walk(
        &mut self,
        mut state: WalkState<'a>,
        segments: &[&str],
        identifier: &str,
    ) -> Result<ResolvedField, FilterError> {
        let mut hops = 0usize;
        for (index, prop) in segments.iter().enumerate() {
            if index + 1 == segments.len() {
                return self.finish_field(&state, prop);
            }
            let collection = state.collection;
            match collection.field(prop) {
                Some(field) => {
                    self.check_filterable(field)?;
                    if matches!(field.field_type, FieldType::Json | FieldType::GeoPoint) {
                        return self.finish_json(&state, field, &segments[index + 1..]);
                    }
                    if field.field_type == FieldType::Relation {
                        if hops >= MAX_NESTED_RELATIONS {
                            return Err(FilterError::Unsupported(
                                "max nested relations reached in filter field",
                            ));
                        }
                        hops += 1;
                        self.join_forward(&mut state, field)?;
                    } else {
                        return Err(unresolved(identifier));
                    }
                }
                None => {
                    if hops >= MAX_NESTED_RELATIONS {
                        return Err(FilterError::Unsupported(
                            "max nested relations reached in filter field",
                        ));
                    }
                    hops += 1;
                    self.join_back_relation(&mut state, prop, identifier)?;
                }
            }
        }
        Err(unresolved(identifier))
    }

    /// Registers a forward relation join and advances the walk state.
    fn join_forward(
        &mut self,
        state: &mut WalkState<'a>,
        field: &'a Field,
    ) -> Result<(), FilterError> {
        state.multi |= field.is_multiple();
        let options = field.as_relation().map_err(|_| unresolved(&field.name))?;
        let target = self
            .find_collection(&options.collection_id)
            .ok_or_else(|| unresolved(&field.name))?;
        self.check_join_collection(target)?;
        let alias = format!("{}_{}", state.alias, columnify(&field.name));
        let table = quote_identifier(&target.name);
        let leaf = format!(
            "{}.{}",
            quote_identifier(&state.alias),
            quote_identifier(&field.name)
        );
        if field.is_multiple() {
            let json_each = format!("__je_{alias}");
            state.joins.push(RelationJoin::new(
                json_each_table(&leaf),
                json_each.clone(),
                "1",
            ));
            state.joins.push(RelationJoin::new(
                table,
                alias.clone(),
                format!(
                    "{}.{} = {}.value",
                    quote_identifier(&alias),
                    quote_identifier("id"),
                    quote_identifier(&json_each)
                ),
            ));
        } else {
            state.joins.push(RelationJoin::new(
                table,
                alias.clone(),
                format!(
                    "{}.{} = {}.{}",
                    quote_identifier(&alias),
                    quote_identifier("id"),
                    quote_identifier(&state.alias),
                    quote_identifier(&field.name)
                ),
            ));
        }
        state.collection = target;
        state.alias = alias.clone();
        if let Some(constraint) = self.rule_constraint(target, &alias)? {
            state.constraints.push(constraint);
        }
        Ok(())
    }

    /// Registers a back-relation join (`<collection>_via_<field>`) and advances
    /// the walk state.
    fn join_back_relation(
        &mut self,
        state: &mut WalkState<'a>,
        prop: &str,
        identifier: &str,
    ) -> Result<(), FilterError> {
        let (back_collection_name, back_field_name) =
            split_back_relation(prop).ok_or_else(|| unresolved(identifier))?;
        let back_collection = self
            .find_collection(back_collection_name)
            .ok_or_else(|| unresolved(identifier))?;
        self.check_join_collection(back_collection)?;
        let back_field = back_collection
            .field(back_field_name)
            .ok_or_else(|| unresolved(identifier))?;
        if back_field.field_type != FieldType::Relation {
            return Err(unresolved(identifier));
        }
        self.check_filterable(back_field)?;
        // A back relation always expands to zero or more related records; Go
        // enables the multi-match guard unless the relation field has a
        // single-column unique index (a rare optimization, not modelled here).
        state.multi = true;
        let options = back_field
            .as_relation()
            .map_err(|_| unresolved(identifier))?;
        if options.collection_id != state.collection.id {
            return Err(unresolved(identifier));
        }

        let alias = format!("{}_{}", state.alias, columnify(prop));
        let table = quote_identifier(&back_collection.name);
        let leaf = format!(
            "{}.{}",
            quote_identifier(&alias),
            quote_identifier(&back_field.name)
        );
        if back_field.is_multiple() {
            let json_each = format!("__je_{alias}");
            state.joins.push(RelationJoin::new(
                table,
                alias.clone(),
                format!(
                    "{}.{} IN (SELECT {}.value FROM json_each({}) AS {})",
                    quote_identifier(&state.alias),
                    quote_identifier("id"),
                    quote_identifier(&json_each),
                    json_array_expr(&leaf),
                    quote_identifier(&json_each)
                ),
            ));
        } else {
            state.joins.push(RelationJoin::new(
                table,
                alias.clone(),
                format!(
                    "{}.{} = {}.{}",
                    quote_identifier(&alias),
                    quote_identifier(&back_field.name),
                    quote_identifier(&state.alias),
                    quote_identifier("id")
                ),
            ));
        }
        state.collection = back_collection;
        state.alias = alias.clone();
        if let Some(constraint) = self.rule_constraint(back_collection, &alias)? {
            state.constraints.push(constraint);
        }
        Ok(())
    }

    /// Resolves the final segment of a path to a column expression.
    fn finish_field(
        &mut self,
        state: &WalkState<'a>,
        prop: &str,
    ) -> Result<ResolvedField, FilterError> {
        let field = state
            .collection
            .field(prop)
            .ok_or_else(|| unresolved(prop))?;
        self.check_filterable(field)?;
        let leaf = format!(
            "{}.{}",
            quote_identifier(&state.alias),
            quote_identifier(&field.name)
        );
        // Go only wraps `json` fields in `json_extract` here; a top-level
        // `geoPoint` comparison/sort uses the raw JSON-text column (its
        // sub-paths such as `location.lat` still go through `finish_json`).
        let mut resolved = if field.field_type == FieldType::Json {
            ResolvedField::expression(json_extract_expr(&leaf, ""))
                .with_null_fallback(NullFallback::Disabled)
        } else {
            ResolvedField::expression(&leaf)
        };
        if field.is_multiple() {
            resolved = resolved.with_array_sql(json_array_expr(&leaf));
        }
        if state.multi {
            resolved = resolved.with_multi_value(true);
        }
        // PocketBase's record resolver restricts auth emails to
        // `emailVisibility = TRUE` whenever hidden fields are not allowed
        // (i.e. every non-superuser client filter), even for the record owner.
        if state.guard_auth_email
            && !self.allow_hidden_fields
            && state.collection.is_auth()
            && field.name == "email"
        {
            resolved = resolved.with_guard(format!(
                "{}.{} = TRUE",
                quote_identifier(&state.alias),
                quote_identifier("emailVisibility")
            ));
        }
        Ok(attach_path(resolved, state))
    }

    /// Resolves the remaining segments of a JSON/geoPoint field as a JSON path.
    fn finish_json(
        &mut self,
        state: &WalkState<'a>,
        field: &'a Field,
        rest: &[&str],
    ) -> Result<ResolvedField, FilterError> {
        let path = json_path(rest)?;
        let leaf = format!(
            "{}.{}",
            quote_identifier(&state.alias),
            quote_identifier(&field.name)
        );
        let mut resolved = ResolvedField::expression(json_extract_expr(&leaf, &path))
            .with_null_fallback(NullFallback::Disabled);
        if state.multi {
            resolved = resolved.with_multi_value(true);
        }
        Ok(attach_path(resolved, state))
    }
}

/// An **owned** [`Resolver`] with exactly the behaviour of
/// [`RecordFilterResolver`].
///
/// The borrowed resolver cannot leave the scope that owns its collections, so a
/// hook event that wants to expose a resolver to handlers (and outlive the
/// endpoint's parse step) needs a value that holds the schema itself. This type
/// keeps the same collection, auth and request context behind [`Arc`] handles
/// and delegates every resolution to a short-lived borrowed resolver built from
/// that data, so the two forms cannot drift: `resolve`/`resolve_macro` produce
/// byte-identical [`ResolvedField`] SQL and parameters.
///
/// [`RecordFilterResolver::new`] keeps its borrowed signature; the endpoint and
/// [`FilterCompiler`] are unaffected by this type.
#[derive(Debug, Clone)]
pub struct OwnedRecordFilterResolver {
    collections: Arc<Vec<Collection>>,
    base: Arc<Collection>,
    /// SQL alias of the base collection when resolving a joined collection's
    /// `listRule` (Go's `baseCollectionAlias`).
    base_alias: Option<String>,
    auth: Option<FilterAuth>,
    now: String,
    context: String,
    method: Option<String>,
    headers: std::collections::BTreeMap<String, String>,
    query: std::collections::BTreeMap<String, String>,
    body: Option<serde_json::Map<String, Value>>,
    allow_hidden_fields: bool,
    /// Handler-registered column expressions (PocketBase's
    /// `RecordFieldResolver.RegisterField`), shared by clones.
    fields: Arc<Mutex<BTreeMap<String, String>>>,
}

impl OwnedRecordFilterResolver {
    /// Creates an owned resolver for `collection` with access to every
    /// `collection` definition.
    ///
    /// This mirrors [`RecordFilterResolver::new`] plus
    /// [`RecordFilterResolver::with_auth`]: the remaining request context
    /// defaults to the same values and can be overridden with the `with_*`
    /// builders.
    #[must_use]
    pub fn owned(
        collection: Arc<Collection>,
        collections: Arc<Vec<Collection>>,
        auth: Option<FilterAuth>,
    ) -> Self {
        Self {
            collections,
            base: collection,
            base_alias: None,
            auth,
            now: crate::now_timestamp(),
            context: "default".to_owned(),
            method: None,
            headers: std::collections::BTreeMap::new(),
            query: std::collections::BTreeMap::new(),
            body: None,
            allow_hidden_fields: true,
            fields: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// Supplies the authenticated record for `@request.auth.*` macros.
    #[must_use]
    pub fn with_auth(mut self, auth: Option<FilterAuth>) -> Self {
        self.auth = auth;
        self
    }

    /// Overrides the UTC instant used by every time macro.
    #[must_use]
    pub fn with_now(mut self, now: impl Into<String>) -> Self {
        self.now = now.into();
        self
    }

    /// Overrides `@request.context`.
    #[must_use]
    pub fn with_context(mut self, context: impl Into<String>) -> Self {
        self.context = context.into();
        self
    }

    /// Binds mock request macro values.
    #[must_use]
    pub fn with_request(
        mut self,
        method: Option<String>,
        headers: std::collections::BTreeMap<String, String>,
        query: std::collections::BTreeMap<String, String>,
    ) -> Self {
        self.method = method;
        self.headers = headers;
        self.query = query;
        self
    }

    /// Binds the submitted `@request.body.*` values.
    #[must_use]
    pub fn with_body(mut self, body: serde_json::Map<String, Value>) -> Self {
        self.body = Some(body);
        self
    }

    /// Enables or disables references to hidden fields.
    #[must_use]
    pub fn with_allow_hidden_fields(mut self, allow: bool) -> Self {
        self.allow_hidden_fields = allow;
        self
    }

    /// Registers a handler-provided column expression under `name`
    /// (PocketBase's `RecordFieldResolver.RegisterField`, exposed as `Field`).
    ///
    /// A later [`OwnedRecordFilterResolver::resolve`] of the same name returns
    /// `sql` verbatim as the identifier before the collection schema is
    /// consulted, so a handler can filter on a computed/derived column the
    /// collection does not declare (for example `field("rank", "1 + 1")`).
    /// Registering the same name twice replaces the previous expression.
    ///
    /// The registry is shared with every clone of this resolver (and with the
    /// event that owns it), because PocketBase's resolver is a single object for
    /// the whole request.
    pub fn field(&self, name: impl Into<String>, sql: impl Into<String>) {
        self.fields
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name.into(), sql.into());
    }

    /// Resolves `path` to PocketBase's resolver result: a SQL identifier, the
    /// relation joins it requires and the bound parameters.
    ///
    /// This is the PocketBase-named accessor (`e.Resolver().Resolve(...)`); it
    /// projects the joins into [`ResolveResult::joins`], while the
    /// renderer-shaped alias [`OwnedRecordFilterResolver::resolve_field`]
    /// returns the same resolution as a [`ResolvedField`]. Dotted relation paths
    /// (`author.name`, `author.company.name`), JSON/geoPoint sub-paths and
    /// registered [`OwnedRecordFilterResolver::field`] columns are all
    /// supported; an unknown field reports
    /// [`FilterError::UnresolvedIdentifier`].
    ///
    /// # Errors
    ///
    /// Returns [`FilterError::UnresolvedIdentifier`] for unknown fields,
    /// [`FilterError::NonFilterableField`]/[`FilterError::NonFilterableCollection`]
    /// when hidden-field filtering is disabled, and
    /// [`FilterError::Unsupported`] for paths deeper than
    /// [`MAX_NESTED_RELATIONS`].
    pub fn resolve(&self, path: &str) -> Result<ResolveResult, FilterError> {
        self.resolve_field(path)
            .map(|field| ResolveResult::from_field(&field))
    }

    /// Resolves `path` to the renderer-shaped [`ResolvedField`].
    ///
    /// This is the alias of [`Resolver::resolve`] kept for existing callers:
    /// the trait method needs `&mut self`, while a handler that only holds the
    /// event's `&OwnedRecordFilterResolver` can call this directly. Passing the
    /// returned field to the filter renderer produces the same SQL as resolving
    /// through the trait, and registered [`OwnedRecordFilterResolver::field`]
    /// columns win over the schema.
    ///
    /// # Errors
    ///
    /// See [`OwnedRecordFilterResolver::resolve`].
    pub fn resolve_field(&self, path: &str) -> Result<ResolvedField, FilterError> {
        if let Some(sql) = self
            .fields
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(path)
            .cloned()
        {
            return Ok(ResolvedField::expression(sql));
        }
        self.borrowed().resolve(path)
    }

    /// Builds the borrowed resolver this owned value delegates to.
    fn borrowed(&self) -> RecordFilterResolver<'_> {
        RecordFilterResolver {
            collections: self.collections.as_slice(),
            base: self.base.as_ref(),
            base_alias: self.base_alias.clone(),
            auth: self.auth.clone(),
            now: self.now.clone(),
            context: self.context.clone(),
            method: self.method.clone(),
            headers: self.headers.clone(),
            query: self.query.clone(),
            body: self.body.clone(),
            allow_hidden_fields: self.allow_hidden_fields,
        }
    }
}

impl Resolver for OwnedRecordFilterResolver {
    fn resolve(&mut self, identifier: &str) -> Result<ResolvedField, FilterError> {
        self.resolve_field(identifier)
    }

    fn resolve_macro(&mut self, mac: &MacroRef) -> Result<ResolvedField, FilterError> {
        self.borrowed().resolve_macro(mac)
    }
}

impl Resolver for RecordFilterResolver<'_> {
    fn resolve(&mut self, identifier: &str) -> Result<ResolvedField, FilterError> {
        self.resolve_plain(identifier)
    }

    fn resolve_macro(&mut self, mac: &MacroRef) -> Result<ResolvedField, FilterError> {
        match &mac.kind {
            MacroKind::Time(time) => self.resolve_time_macro(*time, mac),
            MacroKind::Request { root, path } if root == "auth" => {
                self.resolve_auth(path, &mac.canonical())
            }
            MacroKind::Request { root, path } if root == "context" && path.is_empty() => {
                Ok(param_field(self.context.clone()))
            }
            MacroKind::Request { root, path } if root == "method" && path.is_empty() => Ok(self
                .method
                .clone()
                .map(param_field)
                .unwrap_or_else(null_field)),
            // Go's `resolveStaticRequestField` returns `NULL` for missing
            // request keys (the request data is dynamic), never a hard error.
            MacroKind::Request { root, path } if root == "headers" => Ok(self
                .headers
                .get(&path.join("."))
                .cloned()
                .map(param_field)
                .unwrap_or_else(null_field)),
            MacroKind::Request { root, path } if root == "query" => Ok(self
                .query
                .get(&path.join("."))
                .cloned()
                .map(param_field)
                .unwrap_or_else(null_field)),
            MacroKind::Request { root, path } if root == "body" => {
                self.resolve_body(path, &mac.canonical())
            }
            MacroKind::Request { .. } => Err(FilterError::UnresolvedMacro {
                macro_name: mac.canonical_with_modifier(),
                offset: mac.offset,
            }),
            MacroKind::Collection {
                collection,
                alias,
                path,
            } => self.resolve_collection(collection, alias.as_deref(), path, &mac.canonical()),
        }
    }
}

/// Mutable state while walking a dotted path.
struct WalkState<'a> {
    collection: &'a Collection,
    alias: String,
    joins: Vec<RelationJoin>,
    /// Alias-bound constraints (joined-collection `listRule`s) collected along
    /// the path.
    constraints: Vec<RelationConstraint>,
    /// A multiple relation or back relation was traversed.
    multi: bool,
    /// Whether an auth `email` leaf gets PocketBase's `emailVisibility` guard.
    guard_auth_email: bool,
}

/// Attaches the accumulated relation joins and their constraints to a resolved
/// leaf field.
fn attach_path(field: ResolvedField, state: &WalkState<'_>) -> ResolvedField {
    if state.joins.is_empty() && state.constraints.is_empty() {
        return field;
    }
    let mut path = RelationPath::new(state.joins.clone());
    path.constraints = state.constraints.clone();
    field.with_relation_path(path)
}

/// Resolves a `true`/`false`/`null` keyword like PocketBase: a real field with
/// that name wins, otherwise the resolver reports the identifier as unknown and
/// the renderer falls back to the SQL literal.
fn param_field(value: impl Into<Value>) -> ResolvedField {
    ResolvedField::expression("?").with_param(value)
}

fn null_field() -> ResolvedField {
    ResolvedField::expression("NULL")
}

fn unresolved(identifier: &str) -> FilterError {
    FilterError::UnresolvedIdentifier {
        identifier: identifier.to_owned(),
        offset: 0,
    }
}

fn unresolved_macro(macro_name: &str) -> FilterError {
    FilterError::UnresolvedMacro {
        macro_name: macro_name.to_owned(),
        offset: 0,
    }
}

/// Evaluates a PocketBase time macro against a UTC "now".
///
/// Mirrors `tools/search/identifier_macros.go` exactly:
/// `@now`/`@yesterday`/`@tomorrow` are the shifted instants,
/// `@todayStart`/`@todayEnd`/`@monthStart`/`@monthEnd`/`@yearStart`/
/// `@yearEnd` are the UTC day/month/year boundaries (end boundaries are
/// `23:59:59.999Z`, matching Go's nanosecond `999999999` truncated by the
/// datetime formatter), and `@second`..`@year` are plain integers.
fn time_macro_value(now: &str, time: TimeMacro) -> Value {
    // `with_now` defaults to `now_timestamp()`, so parsing only fails for a
    // malformed test/manual override; fall back to the current instant then.
    let now = parse_datetime(now).unwrap_or_else(Utc::now);
    let date = now.date_naive();
    match time {
        TimeMacro::Now => Value::from(format_datetime(now)),
        TimeMacro::Yesterday => Value::from(format_datetime(now - Duration::days(1))),
        TimeMacro::Tomorrow => Value::from(format_datetime(now + Duration::days(1))),
        TimeMacro::Second => Value::from(i64::from(now.second())),
        TimeMacro::Minute => Value::from(i64::from(now.minute())),
        TimeMacro::Hour => Value::from(i64::from(now.hour())),
        TimeMacro::Day => Value::from(i64::from(now.day())),
        TimeMacro::Month => Value::from(i64::from(now.month())),
        // Go's `time.Weekday` is Sunday=0..Saturday=6.
        TimeMacro::Weekday => Value::from(i64::from(now.weekday().num_days_from_sunday())),
        TimeMacro::Year => Value::from(i64::from(now.year())),
        TimeMacro::TodayStart => Value::from(day_boundary(date, false)),
        TimeMacro::TodayEnd => Value::from(day_boundary(date, true)),
        TimeMacro::MonthStart => Value::from(day_boundary(
            NaiveDate::from_ymd_opt(now.year(), now.month(), 1).unwrap_or(date),
            false,
        )),
        TimeMacro::MonthEnd => Value::from(day_boundary(last_day_of_month(date), true)),
        TimeMacro::YearStart => Value::from(day_boundary(
            NaiveDate::from_ymd_opt(now.year(), 1, 1).unwrap_or(date),
            false,
        )),
        TimeMacro::YearEnd => Value::from(day_boundary(
            NaiveDate::from_ymd_opt(now.year(), 12, 31).unwrap_or(date),
            true,
        )),
    }
}

/// Formats a UTC date at PocketBase's start/end of day, e.g.
/// `2026-01-02 00:00:00.000Z` or `2026-01-02 23:59:59.999Z`.
fn day_boundary(date: NaiveDate, end: bool) -> String {
    let date = format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day());
    if end {
        format!("{date} 23:59:59.999Z")
    } else {
        format!("{date} 00:00:00.000Z")
    }
}

/// Returns the last UTC day of `date`'s month (Go's `@monthEnd`).
fn last_day_of_month(date: NaiveDate) -> NaiveDate {
    let (year, month) = (date.year(), date.month());
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    NaiveDate::from_ymd_opt(next_year, next_month, 1)
        .and_then(|first| first.pred_opt())
        .unwrap_or(date)
}

/// Casts one JSON value the way Go's `cast.ToString` does for request bodies.
fn json_id_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

/// Splits PocketBase's back-relation name `<collection>_via_<field>`.
fn split_back_relation(prop: &str) -> Option<(&str, &str)> {
    let (collection, field) = prop.split_once("_via_")?;
    let word =
        |text: &str| !text.is_empty() && text.chars().all(|ch| ch.is_alphanumeric() || ch == '_');
    (word(collection) && word(field)).then_some((collection, field))
}

/// Mirrors PocketBase's `inflector.Columnify` for the identifiers used in join
/// aliases (collection/field names are already word characters).
fn columnify(name: &str) -> String {
    name.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// PocketBase's `json_each(CASE WHEN ... THEN col ELSE json_array(col) END)`.
fn json_each_table(column: &str) -> String {
    format!("json_each({})", json_array_expr(column))
}

/// Coerces a column to a JSON array, matching PocketBase's `dbutils.JSONEach`
/// guard so both arrays and legacy scalar values are iterated correctly.
fn json_array_expr(column: &str) -> String {
    format!(
        "(CASE WHEN iif(json_valid({column}), json_type({column}) = 'array', FALSE) \
         THEN {column} ELSE (CASE WHEN {column} = '' OR {column} IS NULL \
         THEN json_array() ELSE json_array({column}) END) END)",
        column = column
    )
}

/// PocketBase's `dbutils.JSONExtract` wrapper.
///
/// The extra object wrapping keeps primitive scalars extractable and matches
/// Go's `JSON_EXTRACT` fallback exactly.
fn json_extract_expr(column: &str, path: &str) -> String {
    let path = if path.is_empty() || path.starts_with('[') {
        path.to_owned()
    } else {
        format!(".{path}")
    };
    format!(
        "(CASE WHEN json_valid({column}) THEN JSON_EXTRACT({column}, '{dollar}{path}') \
         ELSE JSON_EXTRACT(json_object('pb', {column}), '{dollar}.pb{path}') END)",
        column = column,
        path = path,
        dollar = "$",
    )
}

/// Builds PocketBase's JSON path (`a.b`, `array[0]`) from path segments.
///
/// Segments are validated to word characters so the path can never break out of
/// the SQL string literal.
fn json_path(segments: &[&str]) -> Result<String, FilterError> {
    let mut path = String::new();
    for (index, segment) in segments.iter().enumerate() {
        if segment.is_empty()
            || !segment
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        {
            return Err(FilterError::Unsupported(
                "unsupported JSON path segment in filter field",
            ));
        }
        if segment.chars().all(|ch| ch.is_ascii_digit()) {
            path.push('[');
            path.push_str(segment);
            path.push(']');
        } else {
            if index > 0 {
                path.push('.');
            }
            path.push_str(segment);
        }
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic `@now` so time macros never differ between the two forms.
    const NOW: &str = "2026-01-02 03:04:05.000Z";

    /// `posts` (`title`, `author` relation) plus the auth collection the
    /// `@request.auth.id` macro points at.
    fn fixture() -> (Vec<Collection>, Collection, FilterAuth) {
        let mut companies = Collection::new_base("companies");
        companies.add_field(Field::text("name"));
        companies.list_rule = Some(String::new());
        companies.prepare_for_save();

        let mut authors = Collection::new_base("authors");
        authors.add_field(Field::text("name"));
        authors.add_field(Field::relation("company", &companies.id, 1));
        // A non-nil list rule so the joined collection passes the hidden-field
        // (`allow_hidden_fields = false`) gate.
        authors.list_rule = Some(String::new());
        authors.prepare_for_save();

        let mut posts = Collection::new_base("posts");
        posts.add_field(Field::text("title"));
        posts.add_field(Field::relation("author", &authors.id, 1));
        posts.prepare_for_save();

        let auth = FilterAuth {
            collection_id: authors.id.clone(),
            record_id: "au_alice".to_owned(),
        };
        (vec![companies, authors, posts.clone()], posts, auth)
    }

    #[test]
    fn owned_and_borrowed_resolve_identically() {
        let (collections, posts, auth) = fixture();
        let mut borrowed = RecordFilterResolver::new(&collections, &posts)
            .with_auth(Some(auth.clone()))
            .with_now(NOW)
            .with_allow_hidden_fields(false);
        let mut owned = OwnedRecordFilterResolver::owned(
            Arc::new(posts.clone()),
            Arc::new(collections.clone()),
            Some(auth),
        )
        .with_now(NOW)
        .with_allow_hidden_fields(false);

        for identifier in ["title", "author.name", "author.company.name"] {
            let borrowed_field = borrowed.resolve(identifier).expect(identifier);
            let owned_field = owned.resolve_field(identifier).expect(identifier);
            assert_eq!(owned_field.sql(), borrowed_field.sql(), "{identifier}");
            assert_eq!(
                owned_field.params(),
                borrowed_field.params(),
                "{identifier}"
            );
            assert_eq!(owned_field, borrowed_field, "{identifier}");
        }

        let auth_id = MacroRef {
            kind: MacroKind::Request {
                root: "auth".to_owned(),
                path: vec!["id".to_owned()],
            },
            modifier: None,
            offset: 0,
        };
        assert_eq!(
            owned.resolve_macro(&auth_id).unwrap(),
            borrowed.resolve_macro(&auth_id).unwrap()
        );

        assert_eq!(
            owned.resolve_field("missing_field").unwrap_err(),
            borrowed.resolve("missing_field").unwrap_err()
        );

        // The whole renderer path (joins, params, guards) must agree as well.
        let expression = "(title = 'hello' && author.name = 'Alice') || @request.auth.id = ''";
        let owned_compiled = parse(expression).unwrap().compile(&mut owned).unwrap();
        let borrowed_compiled = parse(expression).unwrap().compile(&mut borrowed).unwrap();
        assert_eq!(owned_compiled, borrowed_compiled);
    }

    fn owned_fixture() -> OwnedRecordFilterResolver {
        let (collections, posts, auth) = fixture();
        OwnedRecordFilterResolver::owned(Arc::new(posts), Arc::new(collections), Some(auth))
            .with_now(NOW)
            .with_allow_hidden_fields(false)
    }

    #[test]
    fn owned_resolve_reports_pocketbase_identifier_and_joins() {
        let owned = owned_fixture();

        // A one-hop relation path: the identifier is alias-qualified and the
        // join list maps the alias to its ON condition.
        let resolved = owned.resolve("author.name").expect("author.name");
        assert_eq!(resolved.identifier, r#""posts_author"."name""#);
        assert!(
            resolved.params.is_empty(),
            "a plain relation path binds no parameters: {:?}",
            resolved.params
        );
        assert_eq!(
            resolved.joins.len(),
            1,
            "author.name needs exactly one join: {:?}",
            resolved.joins
        );
        assert_eq!(
            resolved.joins.get("posts_author").map(String::as_str),
            Some(r#""posts_author"."id" = "posts"."author""#)
        );

        // Two nested hops: both aliases are registered and the second ON
        // references the first alias.
        let nested = owned
            .resolve("author.company.name")
            .expect("author.company.name");
        assert_eq!(nested.identifier, r#""posts_author_company"."name""#);
        assert_eq!(
            nested.joins.len(),
            2,
            "author.company.name needs two joins: {:?}",
            nested.joins
        );
        assert!(nested.joins.contains_key("posts_author"));
        assert_eq!(
            nested.joins.get("posts_author_company").map(String::as_str),
            Some(r#""posts_author_company"."id" = "posts_author"."company""#)
        );

        // A plain column keeps working and registers no join.
        let plain = owned.resolve("title").expect("title");
        assert_eq!(plain.identifier, r#""posts"."title""#);
        assert!(plain.joins.is_empty());
    }

    #[test]
    fn owned_resolve_rejects_unknown_fields() {
        let owned = owned_fixture();
        assert_eq!(
            owned.resolve("missing_field").unwrap_err(),
            FilterError::UnresolvedIdentifier {
                identifier: "missing_field".to_owned(),
                offset: 0,
            }
        );
        assert_eq!(
            owned.resolve("author.missing").unwrap_err(),
            FilterError::UnresolvedIdentifier {
                identifier: "missing".to_owned(),
                offset: 0,
            }
        );
    }

    #[test]
    fn owned_registered_field_wins_over_the_schema() {
        let mut owned = owned_fixture();
        owned.field("score", "1 + 1");

        // The PB-shaped accessor returns the registered expression verbatim.
        let resolved = owned.resolve("score").expect("registered field");
        assert_eq!(resolved.identifier, "1 + 1");
        assert!(resolved.params.is_empty());
        assert!(resolved.joins.is_empty());

        // The renderer-shaped alias sees the same registration, so compiling a
        // filter against it uses the handler-provided column.
        assert_eq!(owned.resolve_field("score").unwrap().sql(), "1 + 1");
        let compiled = parse("score = 2").unwrap().compile(&mut owned).unwrap();
        assert!(compiled.sql.contains("1 + 1"), "{}", compiled.sql);
        assert_eq!(compiled.params, vec![Value::from(2)]);

        // Unrelated names still fail.
        assert!(owned.resolve("score2").is_err());

        // Re-registration replaces the expression, and clones share the
        // registry (the event hands clones to handlers).
        owned.field("score", "2 + 2");
        assert_eq!(owned.resolve("score").unwrap().identifier, "2 + 2");
        assert_eq!(owned.clone().resolve("score").unwrap().identifier, "2 + 2");
    }
}
