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
//! - `@now`.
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
//! PocketBase's `resolveStaticRequestField`.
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
//! - Time macros other than `@now` are not resolved.
//! - SQL functions with relation-path arguments are rejected.
//! - The standalone `:each` modifier keeps `ferrobase-filter`'s documented
//!   any-value semantics; PocketBase additionally requires every multi-value
//!   element to match for non-`?` operators.
//! - `@request.body.<relation>.<field>` paths resolve from the raw submitted
//!   body instead of joining the relation collection.

use ferrobase_filter::{
    FilterError, MacroKind, MacroRef, NullFallback, RelationJoin, RelationPath, ResolvedField,
    Resolver, TimeMacro, parse, quote_identifier,
};
use serde_json::Value;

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

    /// Overrides the `@now` value (useful for deterministic tests).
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
        let mut resolver = RecordFilterResolver {
            collections: self.collections,
            base: self.base,
            auth: self.auth.clone(),
            now: self.now.clone(),
            context: self.context.clone(),
            method: self.method.clone(),
            headers: self.headers.clone(),
            query: self.query.clone(),
            body: self.body.clone(),
            allow_hidden_fields: self.allow_hidden_fields,
        };
        let compiled = expr.compile(&mut resolver)?;
        Ok(CompiledFilter {
            sql: compiled.sql,
            params: compiled.params,
        })
    }
}

/// The schema-aware [`Resolver`] implementation used by [`FilterCompiler`].
#[derive(Debug, Clone)]
pub struct RecordFilterResolver<'a> {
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

impl<'a> RecordFilterResolver<'a> {
    /// Creates a resolver for `base` with access to every collection.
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

    /// Overrides the `@now` value.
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

    fn find_collection(&self, name_or_id: &str) -> Option<&'a Collection> {
        self.collections
            .iter()
            .find(|collection| collection.name == name_or_id || collection.id == name_or_id)
    }

    /// Resolves `@request.body.<path>` against the submitted request body.
    ///
    /// Mirrors `resolveStaticRequestField`: missing keys, a missing body and
    /// non-object intermediate values all resolve to `NULL`. Plain scalars are
    /// bound as parameters; arrays and objects are bound as their JSON text
    /// (Go falls back to `json.Marshal` for non-castable values).
    fn resolve_body(&self, path: &[String]) -> ResolvedField {
        let Some(body) = self.body.as_ref() else {
            return null_field();
        };
        let mut current = body.get(path.first().map(String::as_str).unwrap_or_default());
        for segment in path.iter().skip(1) {
            current = current
                .and_then(Value::as_object)
                .and_then(|object| object.get(segment));
        }
        match current {
            None | Some(Value::Null) => null_field(),
            Some(value @ (Value::String(_) | Value::Bool(_) | Value::Number(_))) => {
                param_field(value.clone())
            }
            Some(value) => param_field(value.to_string()),
        }
    }

    /// Resolves a plain dotted identifier from the base collection.
    fn resolve_plain(&mut self, identifier: &str) -> Result<ResolvedField, FilterError> {
        let segments: Vec<&str> = identifier.split('.').collect();
        let state = WalkState {
            collection: self.base,
            alias: columnify(&self.base.name),
            joins: Vec::new(),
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
                alias,
                "1",
            )],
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
            alias,
            joins: vec![auth_join],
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
        state.alias = alias;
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
        state.alias = alias;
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
        let mut resolved = if matches!(field.field_type, FieldType::Json | FieldType::GeoPoint) {
            ResolvedField::expression(json_extract_expr(&leaf, ""))
                .with_null_fallback(NullFallback::Disabled)
        } else {
            ResolvedField::expression(&leaf)
        };
        if field.is_multiple() {
            resolved = resolved.with_array_sql(json_array_expr(&leaf));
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
        let resolved = ResolvedField::expression(json_extract_expr(&leaf, &path))
            .with_null_fallback(NullFallback::Disabled);
        Ok(attach_path(resolved, state))
    }
}

impl Resolver for RecordFilterResolver<'_> {
    fn resolve(&mut self, identifier: &str) -> Result<ResolvedField, FilterError> {
        self.resolve_plain(identifier)
    }

    fn resolve_macro(&mut self, mac: &MacroRef) -> Result<ResolvedField, FilterError> {
        match &mac.kind {
            MacroKind::Time(TimeMacro::Now) => Ok(param_field(self.now.clone())),
            MacroKind::Time(_) => Err(FilterError::UnresolvedMacro {
                macro_name: mac.canonical_with_modifier(),
                offset: mac.offset,
            }),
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
            MacroKind::Request { root, path } if root == "body" => Ok(self.resolve_body(path)),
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
}

/// Attaches the accumulated relation joins to a resolved leaf field.
fn attach_path(field: ResolvedField, state: &WalkState<'_>) -> ResolvedField {
    if state.joins.is_empty() {
        return field;
    }
    field.with_relation_path(RelationPath::new(state.joins.clone()))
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
