//! Public record service for the Rust-native record model (W22/W23).
//!
//! [`RecordService`] is the supported, public way to find, save and delete a
//! [`ferrobase_record::Record`](ferrobase_record::Record) from Rust code
//! without going through HTTP. It deliberately reuses the **existing** record
//! pipeline instead of reimplementing it:
//!
//! - creates go through [`crate::records::create_record_internal`] (the same
//!   path OAuth2/internal creates use),
//! - updates go through the factored core of the HTTP update handler
//!   ([`crate::records::update_record_with_rules`]) so the collection rule,
//!   field preparation, validation, token-key rotation and realtime broadcast
//!   are identical,
//! - deletes go through the factored core of the HTTP delete handler
//!   ([`crate::records::delete_record_with_rules`]) including the relation
//!   cascade, lock retry and realtime effect dispatch.
//!
//! The service only exposes [`ferrobase_core::App`], [`ferrobase_schema::Collection`],
//! [`ferrobase_record::Record`] and [`crate::ApiError`]; no axum type appears in
//! its public surface. Errors are returned as [`crate::ApiError`] so callers can
//! reproduce PocketBase's exact `status`/`message`/`data` envelope.
//!
//! # Rules and visibility
//!
//! `save` and `delete` enforce the collection's `createRule`/`updateRule`/
//! `deleteRule` exactly like the HTTP handlers (a `nil` rule means "superusers
//! only", `""` is public). `find_by_id` is a raw point read that bypasses view
//! rules, mirroring Go's `FindRecordById`; use the HTTP API when a read must be
//! evaluated against the `viewRule`. Deletes use the same
//! rule-versus-missing-row 404 distinction as `DELETE .../records/{id}`.
//!
//! # Trusted (server-side) writes
//!
//! PocketBase separates the **DAO write** (`app.Save(record)` /
//! `app.Delete(record)`, which has no request context and never evaluates an
//! API rule) from the **API write** (`forms.RecordUpsert` + rule checks in
//! `apis/record_crud.go`). [`RecordService::save`] and
//! [`RecordService::delete`] are the API-rule path because they take an
//! [`AuthContext`]; passing `None` makes them behave like an anonymous request
//! (a `nil` rule is a `403`, exactly like the HTTP endpoint).
//!
//! [`RecordService::trusted_save`] and [`RecordService::trusted_delete`] are
//! the programmatic, server-trusted write: they run the same pipeline
//! (validation, model/record hooks, realtime broadcast) with an internal
//! superuser actor and therefore never require the caller to fabricate an
//! `AuthContext` for the `_superusers` collection. Use them for migrations,
//! seed data, background jobs and other code that runs **as the server**, and
//! keep the rule-evaluating [`RecordService::save`] for anything that acts on
//! behalf of a request.
//!
//! # Filter queries
//!
//! [`RecordService::find_first_by_filter`], [`RecordService::find_many`] and
//! [`RecordService::count`] mirror PocketBase's `app.FindFirstRecordByFilter`,
//! `app.FindRecordsByFilter` and `app.CountRecords`: they are trusted reads,
//! so they do **not** evaluate `listRule`/`viewRule` and they allow references
//! to hidden fields. The filter DSL is shared with the HTTP `?filter=`
//! parameter, and `{:name}` placeholders are replaced like Go's
//! `search.FilterData` (quoted, never interpolated as raw SQL). A filter that
//! compiles is bound as SQL parameters, so values are never text-interpolated
//! into the statement.
//!
//! # Errors
//!
//! Every fallible method returns [`ApiError`] with PocketBase's exact
//! `status`/`message`/`data` envelope. Inside a hook handler (which returns
//! [`ferrobase_core::Error`]) `?` works directly thanks to the
//! `impl From<ApiError> for ferrobase_core::Error` in [`crate::error`].
//!
//! # Custom data and files
//!
//! [`ferrobase_record::Record::json`] (and therefore [`RecordService::save`])
//! excludes the custom (unknown field) map, so custom values are never
//! persisted.
//!
//! # Programmatic auth passwords
//!
//! PocketBase's programmatic save path is `record.SetPassword(pwd)` followed by
//! `app.Save(record)`: the hash is written directly and the virtual
//! `passwordConfirm` field of the HTTP `forms.RecordUpsert` form is never
//! involved. [`RecordAuthExt`] is the Rust equivalent — it mirrors
//! `core/record_model_auth.go:51` `SetPassword` / `:78` `ValidatePassword` with
//! the repository's bcrypt (`ferrobase_auth::password`, cost 10, `$2a$`) and
//! [`RecordService::save`] then writes the already-hashed value without asking
//! for a confirmation:
//!
//! ```no_run
//! use ferrobase_api::record_service::{RecordAppExt, RecordAuthExt};
//! use ferrobase_record::Record;
//!
//! # async fn example(app: &ferrobase_core::App, collection: std::sync::Arc<ferrobase_schema::Collection>) -> Result<(), ferrobase_api::ApiError> {
//! let mut record = Record::new(collection);
//! record.set("email", "member@example.com");
//! record.set_password("password123").expect("hash the password");
//! app.record_service().save(&mut record, None).await?;
//! assert!(record.validate_password("password123").is_ok());
//! # Ok(())
//! # }
//! ```
//!
//! The HTTP record endpoints are unchanged: a `POST /api/collections/{c}/records`
//! body still has to carry both `password` and `passwordConfirm`.
//!
//! Staged files are supported when the caller attaches bytes with
//! [`ferrobase_record::StagedFile::with_bytes`]. `save` feeds them through the
//! same [`crate::records::apply_uploads`] selection/validation/storage path as
//! multipart HTTP requests: the record is persisted only after every selected
//! upload is stored, and storage failures clean up the files already written.
//! Metadata-only staged files (no bytes) are rejected with `400` rather than
//! silently dropped.
//!
//! # Hooks
//!
//! `save` and `delete` go through the same shared pipeline as the HTTP record
//! handlers, so the core record hooks
//! ([`ferrobase_core::AppHooks::on_record_create`] and the matching
//! update/delete/success/error slots) fire exactly once on both paths. The
//! before slot runs after the service's own view/staged-file checks but
//! **before** the shared pipeline's rule check and validation (PocketBase's
//! `OnRecordCreate`/`OnRecordUpdate` stage); the success slot runs after the row
//! and realtime broadcast exist; the error slot runs for every failure after
//! the before hook. The model slots
//! ([`ferrobase_core::AppHooks::on_model_create`],
//! [`ferrobase_core::AppHooks::on_model_validate`],
//! [`ferrobase_core::AppHooks::on_model_create_execute`] and the matching
//! update/delete/after slots) fire in the same operation, inside the record
//! before/success/error envelope (see [`crate::record_hooks`]). The trigger
//! points live in [`crate::records::create_record_internal`],
//! [`crate::records::update_record_with_rules`] and
//! [`crate::records::delete_record_with_rules`], not in this facade.
//!
//! # Example
//!
//! ```no_run
//! use ferrobase_api::record_service::RecordAppExt;
//! use ferrobase_record::Record;
//!
//! # async fn example(app: &ferrobase_core::App, collection: std::sync::Arc<ferrobase_schema::Collection>) -> Result<(), ferrobase_api::ApiError> {
//! let mut record = Record::new(collection);
//! record.set("title", "Hello");
//! let outcome = app.record_service().save(&mut record, None).await?;
//! assert!(outcome.created);
//! assert!(!record.id().is_empty());
//! # Ok(())
//! # }
//! ```

use std::sync::Arc;

use ferrobase_core::App;
use ferrobase_dbx::{Join, RawExpr, SelectQuery, SqlExpr};
use ferrobase_filter::FilterError;
use ferrobase_record::{ProxyRecord, Record};
use ferrobase_schema::Collection;
use ferrobase_schema::filter::FilterCompiler;
use rusqlite::params_from_iter;
use serde_json::{Map, Value};

use crate::auth::{AuthContext, AuthRecord};
use crate::error::ApiError;
use crate::records::{
    UpdateContext, UploadContext, UploadPart, apply_uploads, cleanup_failed_create,
    cleanup_uploads, create_record_internal, dbx_bind_values, delete_record_with_rules,
    expand_record, generate_id, query_one_by_id, record_fetch_db_error, row_to_record,
    update_record_with_rules, validation_errors,
};

/// The result of a successful [`RecordService::save`].
///
/// `record` is the hydrated record returned by the save pipeline; the record
/// passed to `save` is hydrated in place with the same state. `created`
/// reports whether the call performed a create (`true`) or an update
/// (`false`).
#[derive(Debug, Clone)]
pub struct SaveOutcome {
    /// The stored record, refreshed from the database row.
    pub record: Record,
    /// `true` when a new row was inserted, `false` for an update.
    pub created: bool,
}

/// An error returned by the [`RecordAuthExt`] programmatic password helpers.
///
/// The variants mirror PocketBase's `Record.SetPassword` /
/// `Record.ValidatePassword` outcomes: hashing can fail on bcrypt input
/// (`AuthError::PasswordTooLong`), and validation can fail because the record
/// has no hash at all or because the plain value does not match.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthPasswordError {
    /// The plain password is longer than bcrypt's 72-byte input limit
    /// (Go `bcrypt.ErrPasswordTooLong`, which PocketBase surfaces as a field
    /// error on save).
    #[error("password is too long (bcrypt limit is 72 bytes)")]
    TooLong,
    /// bcrypt rejected the plain value (invalid cost or internal failure).
    #[error("password could not be hashed")]
    HashFailed,
    /// The record has no bcrypt hash to verify against: no programmatic
    /// password was staged and the `password` field does not hold a hash.
    #[error("record has no password hash")]
    MissingHash,
    /// The supplied plain password does not match the record's hash.
    #[error("invalid password")]
    Mismatch,
}

/// Programmatic auth password helpers for [`Record`].
///
/// These mirror PocketBase's `core.Record.SetPassword` and
/// `core.Record.ValidatePassword` (`core/record_model_auth.go:51`/`:78`):
///
/// - [`RecordAuthExt::set_password`] bcrypt-hashes the plain value (cost 10,
///   `$2a$`, the same `ferrobase_auth::password::hash_password` the write
///   pipeline uses) and stages it on the record, so
///   [`RecordService::save`] persists it **without** requiring the virtual
///   `passwordConfirm` field;
/// - [`RecordAuthExt::validate_password`] compares a plain value against the
///   staged hash, or against the `password` column hash of a loaded record.
///
/// This is an extension trait instead of an inherent `impl Record` because the
/// bcrypt hashing lives in `ferrobase-auth`, which `ferrobase-record` does not
/// depend on (see `save_proxy_record` below for the same cross-crate rule).
/// Import the trait to call `record.set_password("...")`.
pub trait RecordAuthExt {
    /// Sets a programmatic password, hashing it with the PocketBase bcrypt
    /// parameters.
    ///
    /// PocketBase's `SetPassword` stores the hash in the `password` field and
    /// keeps the plain value only in memory; the record payload
    /// ([`ferrobase_record::Record::json`]) therefore never contains the plain
    /// value.
    ///
    /// An empty password clears the field (Go's `PasswordField.setValue` leaves
    /// the hash empty for an empty plain value), which makes a later
    /// `RecordService::save` of an auth record fail with the regular
    /// `password: Cannot be blank.` envelope.
    ///
    /// # Errors
    ///
    /// Returns [`AuthPasswordError::TooLong`] for a password over 72 bytes and
    /// [`AuthPasswordError::HashFailed`] when bcrypt rejects the value.
    fn set_password(&mut self, password: &str) -> Result<(), AuthPasswordError>;

    /// Validates a plain password against the record's bcrypt hash.
    ///
    /// The hash comes from [`ferrobase_record::Record::staged_password_hash`]
    /// when a programmatic password was staged, otherwise from the `password`
    /// field of a loaded/persisted record.
    ///
    /// # Errors
    ///
    /// Returns [`AuthPasswordError::Mismatch`] for a wrong password and
    /// [`AuthPasswordError::MissingHash`] when the record carries no bcrypt
    /// hash (for example the plain value of an in-flight HTTP form before the
    /// save pipeline hashed it).
    fn validate_password(&self, password: &str) -> Result<(), AuthPasswordError>;
}

impl RecordAuthExt for Record {
    fn set_password(&mut self, password: &str) -> Result<(), AuthPasswordError> {
        if password.is_empty() {
            // Go's `PasswordField.setValue` produces an empty hash for an empty
            // plain value; clearing the field keeps create/update validation in
            // charge of rejecting it.
            self.set("password", "");
            self.clear_staged_password();
            return Ok(());
        }
        let hash =
            ferrobase_auth::password::hash_password(password).map_err(auth_password_error)?;
        self.set_password_hash(password, &hash);
        Ok(())
    }

    fn validate_password(&self, password: &str) -> Result<(), AuthPasswordError> {
        let hash = match self.staged_password_hash() {
            Some(hash) => hash.to_owned(),
            None => {
                let stored = self.get_str("password");
                if !ferrobase_auth::password::is_bcrypt_hash(&stored) {
                    return Err(AuthPasswordError::MissingHash);
                }
                stored
            }
        };
        if ferrobase_auth::password::verify_password(password, &hash) {
            Ok(())
        } else {
            Err(AuthPasswordError::Mismatch)
        }
    }
}

fn auth_password_error(error: ferrobase_auth::AuthError) -> AuthPasswordError {
    match error {
        ferrobase_auth::AuthError::PasswordTooLong => AuthPasswordError::TooLong,
        _ => AuthPasswordError::HashFailed,
    }
}

/// PocketBase's default `400` envelope message.
///
/// `router.NewApiError` normalizes an empty message to this text for `400` and
/// `500`; a trusted-service filter/sort failure is reported the same way the
/// HTTP list endpoint reports a broken `?filter=`/`?sort=` (the parser detail
/// goes to the request log, never into the envelope).
const GENERIC_BAD_REQUEST: &str = "Something went wrong while processing your request.";

/// PocketBase's built-in superuser collection name.
const SUPERUSERS_COLLECTION: &str = "_superusers";

/// A request auth that acts as PocketBase's context-free `app.Save`/`app.Delete`.
///
/// The id is placeholder-only: trusted writes have no actor to expose to
/// `@request.auth.*` rules (the rules are bypassed), and the superuser
/// collection name is what [`crate::records`] uses for its "is superuser"
/// gate. This is the seven-line `AuthContext{...}` fixture the audit counted;
/// it now lives here so callers never fabricate it themselves.
fn trusted_actor() -> AuthContext {
    AuthContext {
        record: AuthRecord {
            id: "_trusted".to_owned(),
            collection_id: SUPERUSERS_COLLECTION.to_owned(),
            collection_name: SUPERUSERS_COLLECTION.to_owned(),
        },
        token: String::new(),
    }
}

/// Converts a value into PocketBase's `{:name}` filter parameters.
///
/// PocketBase's `FindFirstRecordByFilter(collection, filter, params...)` accepts
/// an optional `dbx.Params` map whose entries fill `{:name}` placeholders in
/// the filter (see `tools/search/filter.go` `FilterData.BuildExpr`). Rust has
/// no variadic arguments, so a method that wants an optional map takes
/// `impl IntoFilterParams` and callers write `()` when there are none.
///
/// The conversion is a plain map because the placeholder substitution happens
/// before parsing: a placeholder is replaced by a **quoted literal**, exactly
/// like Go's `strconv.Quote` branch, so the value never becomes SQL.
pub trait IntoFilterParams {
    /// Returns the placeholder name -> value map.
    fn into_filter_params(self) -> Map<String, Value>;
}

impl IntoFilterParams for () {
    fn into_filter_params(self) -> Map<String, Value> {
        Map::new()
    }
}

impl IntoFilterParams for Map<String, Value> {
    fn into_filter_params(self) -> Map<String, Value> {
        self
    }
}

impl<K, V> IntoFilterParams for (K, V)
where
    K: Into<String>,
    V: Into<Value>,
{
    fn into_filter_params(self) -> Map<String, Value> {
        Map::from_iter([(self.0.into(), self.1.into())])
    }
}

impl<K, V> IntoFilterParams for Vec<(K, V)>
where
    K: Into<String>,
    V: Into<Value>,
{
    fn into_filter_params(self) -> Map<String, Value> {
        self.into_iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect()
    }
}

impl<K, V, const N: usize> IntoFilterParams for [(K, V); N]
where
    K: Into<String>,
    V: Into<Value>,
{
    fn into_filter_params(self) -> Map<String, Value> {
        self.into_iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect()
    }
}

/// Replaces `{:name}` placeholders with quoted literals.
///
/// This mirrors Go's `strings.NewReplacer` pass in `search.FilterData`:
/// matching is textual (so a placeholder inside a quoted string is replaced
/// too, like PocketBase) and the literal rendering follows the same per-type
/// table — `null`, `true`/`false`, numbers verbatim, strings double-quoted, and
/// arrays/objects as their compact JSON text quoted like a string.
///
/// Keys are sorted longest-first so overlapping names resolve deterministically
/// (Go iterates a map, so its order for overlapping placeholders is not
/// observable/predictable either).
fn substitute_filter_params(filter: &str, params: Map<String, Value>) -> String {
    if params.is_empty() {
        return filter.to_owned();
    }
    let mut entries: Vec<(String, Value)> = params.into_iter().collect();
    entries.sort_by(|(left, _), (right, _)| {
        right.len().cmp(&left.len()).then_with(|| left.cmp(right))
    });
    let mut filter = filter.to_owned();
    for (name, value) in entries {
        filter = filter.replace(&format!("{{:{name}}}"), &filter_param_literal(&value));
    }
    filter
}

/// Renders one placeholder value the way Go's `FilterData` does.
fn filter_param_literal(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => quote_filter_string(value),
        // Go cast an array/object to its JSON text and then quoted it.
        other => quote_filter_string(&other.to_string()),
    }
}

/// Double-quotes a string for the filter DSL, escaping `\` and `"`.
///
/// The lexer accepts both quote characters and treats a backslash as an escape
/// for `\`, `'` and `"`; leaving every other character as-is keeps the parsed
/// value byte-identical to the input (Go's `strconv.Quote` produces the same
/// result for the same value).
fn quote_filter_string(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// Maps a filter compile failure to PocketBase's `400` envelope.
///
/// Go's `FindRecordsByFilter` wraps it as
/// `invalid filter expression: <parser error>`, which the audit's trusted
/// callers saw as a plain error; the envelope keeps the generic message and the
/// detail goes to the request log (`raw_data`), exactly like the HTTP list
/// endpoint's `searchProvider.Parse` failure.
fn filter_build_error(error: FilterError) -> ApiError {
    ApiError::bad_request(GENERIC_BAD_REQUEST).with_raw_data(Value::String(format!(
        "invalid filter expression: {}",
        error.go_message()
    )))
}

/// Maps an unresolvable sort field to PocketBase's `400` envelope.
///
/// Go's `search.SortField.BuildExpr` returns `invalid sort field "<name>"`.
fn sort_build_error(name: &str) -> ApiError {
    ApiError::bad_request(GENERIC_BAD_REQUEST)
        .with_raw_data(Value::String(format!("invalid sort field {name:?}")))
}

/// Maps a statement-render failure to the API's internal-error envelope.
fn query_build_error(error: ferrobase_dbx::DbxError) -> ApiError {
    tracing::warn!(%error, "record service query build failed");
    ApiError::internal(GENERIC_BAD_REQUEST).with_raw_data(Value::String(error.to_string()))
}

/// Compiles a trusted `filter` into a bound SQL predicate.
///
/// `None` means "no filter": PocketBase's `FindRecordsByFilter` skips the
/// clause entirely when the filter string is empty (it does not parse it).
fn compile_filter(
    app: &App,
    collection: &Collection,
    filter: &str,
    params: impl IntoFilterParams,
) -> Result<Option<RawExpr>, ApiError> {
    if filter.is_empty() {
        return Ok(None);
    }
    let filter = substitute_filter_params(filter, params.into_filter_params());
    let collections = app.collections();
    // `FilterCompiler` defaults to `allow_hidden_fields = true`, which is what
    // Go's app-level resolver passes (`NewRecordFieldResolver(..., true)`); the
    // HTTP client-filter path is the one that opts out.
    let compiled = FilterCompiler::new(collections.as_slice(), collection)
        .compile(&filter)
        .map_err(filter_build_error)?;
    Ok(Some(RawExpr::new(
        format!("({})", compiled.sql),
        compiled.params,
    )))
}

/// The ORDER BY terms and extra joins a trusted `sort` string resolves to.
#[derive(Default)]
struct SortPlan {
    /// Trusted resolver SQL, in call order (`"title" DESC`, `RANDOM()`, ...).
    order_by: Vec<String>,
    /// `LEFT JOIN` steps required by dotted relation sort paths.
    joins: Vec<Join>,
    /// Joined-collection `listRule` predicates bundled with those joins.
    constraints: Vec<RawExpr>,
}

/// Resolves PocketBase's sort syntax (`"-created,title"`).
///
/// Mirrors `search.ParseSortFromString` + `search.SortField.BuildExpr`: a
/// leading `-` selects `DESC`, a leading `+` (or nothing) selects `ASC`,
/// `@random` becomes `RANDOM()` and `@rowid` becomes `"_rowid_"`. Every other
/// name is resolved against the collection schema (relation paths included).
/// An empty sort string produces no ORDER BY at all (`FindRecordsByFilter`
/// skips it).
fn compile_sort(app: &App, collection: &Collection, sort: &str) -> Result<SortPlan, ApiError> {
    let mut plan = SortPlan::default();
    if sort.is_empty() {
        return Ok(plan);
    }
    let collections = app.collections();
    let compiler = FilterCompiler::new(collections.as_slice(), collection);
    for field in sort.split(',') {
        let field = field.trim();
        let (name, direction) = match field.strip_prefix('-') {
            Some(name) => (name, "DESC"),
            None => (field.strip_prefix('+').unwrap_or(field), "ASC"),
        };
        match name {
            "@random" => {
                plan.order_by.push("RANDOM()".to_owned());
                continue;
            }
            "@rowid" => {
                plan.order_by.push(format!("\"_rowid_\" {direction}"));
                continue;
            }
            _ => {}
        }
        let compiled = compiler
            .resolve_sort(name)
            .map_err(|_| sort_build_error(name))?;
        for join in &compiled.joins {
            plan.joins.push(Join::new(
                join.table.clone(),
                join.alias.clone(),
                join.on.clone(),
            ));
        }
        for constraint in &compiled.constraints {
            plan.constraints.push(RawExpr::new(
                format!("({})", constraint.sql),
                constraint.params.clone(),
            ));
        }
        plan.order_by.push(format!("{} {direction}", compiled.sql));
    }
    Ok(plan)
}

/// Executes a page statement and decodes its rows into [`Record`]s.
///
/// This is the same decoder the HTTP list endpoint uses (`row_to_record`), so a
/// service read and a `?filter=` read hydrate records identically.
async fn query_records(
    app: &App,
    collection: &Collection,
    statement: SqlExpr,
) -> Result<Vec<Record>, ApiError> {
    let collection_for_query = Arc::new(collection.clone());
    app.db()
        .with_conn_retry(move |conn| {
            let values = dbx_bind_values(&statement);
            let mut stmt = conn.prepare(&statement.sql)?;
            let rows = stmt.query_map(params_from_iter(values.iter()), |row| {
                row_to_record(collection_for_query.as_ref(), row)
            })?;
            rows.collect()
        })
        .await
        .map_err(record_fetch_db_error)
}

/// A public find/save/delete facade over the existing record pipeline.
///
/// Obtain one with [`RecordAppExt::record_service`] (or construct it directly
/// from a borrowed [`App`]).
#[derive(Clone, Copy)]
pub struct RecordService<'a> {
    app: &'a App,
}

/// Adds [`App::record_service`] to [`ferrobase_core::App`].
pub trait RecordAppExt {
    /// Returns a [`RecordService`] bound to this app.
    fn record_service(&self) -> RecordService<'_>;
}

impl RecordAppExt for App {
    fn record_service(&self) -> RecordService<'_> {
        RecordService { app: self }
    }
}

impl<'a> RecordService<'a> {
    /// Creates a service for `app`.
    #[must_use]
    pub fn new(app: &'a App) -> Self {
        Self { app }
    }

    /// Returns the app this service writes through.
    #[must_use]
    pub fn app(&self) -> &'a App {
        self.app
    }

    /// Runs `future` inside one `BEGIN IMMEDIATE` transaction.
    ///
    /// Every record operation awaited inside the future is routed through the
    /// same SQLite connection (the database layer's task-local transaction
    /// scope), so a plugin can create/update/delete several records atomically:
    ///
    /// ```ignore
    /// service
    ///     .transaction(async {
    ///         service.save(&mut first, None).await?;
    ///         service.save(&mut second, None).await
    ///     })
    ///     .await?;
    /// ```
    ///
    /// The future is committed only when it returns `Ok`; an `Err` rolls the
    /// whole scope back and is returned unchanged. Nested record calls reuse the
    /// surrounding scope instead of starting a second SQLite transaction.
    pub async fn transaction<T, F>(&self, future: F) -> Result<T, ApiError>
    where
        F: std::future::Future<Output = Result<T, ApiError>>,
    {
        let scope = self
            .app
            .db()
            .begin_transaction_scope()
            .await
            .map_err(|error| ApiError::internal(format!("failed to start transaction: {error}")))?;
        let result = scope.run(future).await;
        match result {
            Ok(value) => {
                scope.commit().map_err(|error| {
                    ApiError::internal(format!("failed to commit transaction: {error}"))
                })?;
                Ok(value)
            }
            Err(error) => {
                let _ = scope.rollback();
                Err(error)
            }
        }
    }

    /// Loads a record by id, or `None` when the row does not exist.
    ///
    /// This is the Rust equivalent of Go's `FindRecordById`: it performs the
    /// plain `WHERE id = ?` point read and does **not** evaluate the collection
    /// `viewRule` (use the HTTP API for a rule-scoped read). The returned
    /// [`Record`] has its original snapshot populated, so it can be mutated
    /// and passed to [`RecordService::save`] for an update.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError`] for database failures (with PocketBase's
    /// `recordFetchError` mapping of timeouts/missing tables to `404`).
    pub async fn find_by_id(
        &self,
        collection: &Collection,
        id: &str,
    ) -> Result<Option<Record>, ApiError> {
        self.find_by_id_with_expand(collection, id, "", None).await
    }

    /// Loads a record by id and, when `expand` is non-empty, resolves the
    /// relation expansion specification against `actor` before hydrating the
    /// [`Record`].
    ///
    /// `expand` uses PocketBase's comma-separated syntax (`"author,tags"`);
    /// nested paths follow the same rules as the HTTP `?expand=` parameter.
    ///
    /// # Errors
    ///
    /// Same as [`RecordService::find_by_id`].
    pub async fn find_by_id_with_expand(
        &self,
        collection: &Collection,
        id: &str,
        expand: &str,
        actor: Option<&AuthContext>,
    ) -> Result<Option<Record>, ApiError> {
        let collection_for_query = Arc::new(collection.clone());
        let id_for_query = id.to_owned();
        let row = self
            .app
            .db()
            .with_conn_retry(move |conn| {
                query_one_by_id(conn, &collection_for_query, &id_for_query)
            })
            .await
            .map_err(record_fetch_db_error)?;

        let Some(mut data) = row else {
            return Ok(None);
        };
        if !expand.is_empty() {
            expand_record(self.app, collection, &mut data, expand, actor, None).await;
        }
        record_from_map(Arc::new(collection.clone()), data).map(Some)
    }

    /// Returns the first record matching `filter`, or `None` when no row does.
    ///
    /// The Rust equivalent of Go's `app.FindFirstRecordByFilter`
    /// (`core/record_query.go:443`): a **trusted** read with no rule
    /// evaluation (it does not run `listRule`/`viewRule` and it may reference
    /// hidden fields), limited to one row. A missing row is `Ok(None)` — Go
    /// returns `sql.ErrNoRows`, which callers almost always want as an
    /// `Option`.
    ///
    /// `filter` is PocketBase's DSL (`"slug = 'x' && published = true"`);
    /// `{:name}` placeholders are filled from `params`, e.g.
    /// `find_first_by_filter(&posts, "slug = {:slug}", [("slug", "x")])`.
    ///
    /// # Errors
    ///
    /// Returns PocketBase's generic `400` envelope when the filter cannot be
    /// parsed or resolved (the parser detail is logged, not exposed), and the
    /// regular record-fetch envelope for database failures.
    pub async fn find_first_by_filter(
        &self,
        collection: &Collection,
        filter: &str,
        params: impl IntoFilterParams,
    ) -> Result<Option<Record>, ApiError> {
        let filter = compile_filter(self.app, collection, filter, params)?;
        let mut query = SelectQuery::select_all_from(collection.name.clone()).limit(1);
        if let Some(filter) = filter {
            query = query.where_(filter);
        }
        let statement = query.to_sql().map_err(query_build_error)?;
        let mut records = query_records(self.app, collection, statement).await?;
        Ok(records.pop())
    }

    /// Returns the records matching `filter`, sorted and paginated.
    ///
    /// The Rust equivalent of Go's `app.FindRecordsByFilter`
    /// (`core/record_query.go:380`): a **trusted** read with no rule
    /// evaluation, `sort` in PocketBase's syntax (`"-created,title"`,
    /// `"@random"`, `"@rowid"`), `limit`/`offset` as the SQL window
    /// (`limit == 0` is "no limit" and `offset == 0` is "from the start",
    /// matching Go's `if limit > 0` / `if offset > 0` guards).
    ///
    /// An empty `filter` skips the WHERE clause and an empty `sort` skips the
    /// ORDER BY, exactly like the Go method.
    ///
    /// # Errors
    ///
    /// Same as [`RecordService::find_first_by_filter`]; an unknown or
    /// non-column sort field is also the generic `400` (Go's
    /// `invalid sort field "<name>"`).
    pub async fn find_many(
        &self,
        collection: &Collection,
        filter: &str,
        sort: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Record>, ApiError> {
        let filter = compile_filter(self.app, collection, filter, ())?;
        let sort = compile_sort(self.app, collection, sort)?;
        let has_joins = !sort.joins.is_empty();
        let mut query = SelectQuery::select_all_from(collection.name.clone())
            .with_distinct(has_joins)
            .order_by_terms(sort.order_by);
        if has_joins {
            query = query.joins(sort.joins);
        }
        if let Some(filter) = filter {
            query = query.where_(filter);
        }
        for constraint in sort.constraints {
            query = query.and_where(constraint);
        }
        if limit > 0 {
            query = query.limit(limit);
        }
        if offset > 0 {
            query = query.offset(offset);
        }
        let statement = query.to_sql().map_err(query_build_error)?;
        query_records(self.app, collection, statement).await
    }

    /// Counts the records matching `filter`.
    ///
    /// The Rust equivalent of Go's `app.CountRecords` with one filter
    /// expression: a trusted `SELECT COUNT(*)` with no rule evaluation. An
    /// empty `filter` counts every row.
    ///
    /// # Errors
    ///
    /// Same as [`RecordService::find_first_by_filter`].
    pub async fn count(&self, collection: &Collection, filter: &str) -> Result<usize, ApiError> {
        let filter = compile_filter(self.app, collection, filter, ())?;
        let mut query = SelectQuery::select_all_from(collection.name.clone());
        if let Some(filter) = filter {
            query = query.where_(filter);
        }
        let statement = query.to_count_sql().map_err(query_build_error)?;
        let total = self
            .app
            .db()
            .with_conn_retry(move |conn| {
                let values = dbx_bind_values(&statement);
                conn.query_row(&statement.sql, params_from_iter(values.iter()), |row| {
                    row.get::<_, i64>(0)
                })
            })
            .await
            .map_err(record_fetch_db_error)?;
        Ok(usize::try_from(total).unwrap_or_default())
    }

    /// Saves `record`: inserts it when it has no persisted original snapshot,
    /// otherwise updates the existing row.
    ///
    /// A record is treated as new when its id is empty or its original
    /// snapshot is empty (a [`Record`] built from scratch or with
    /// [`Record::with_id`]). A record loaded with [`RecordService::find_by_id`]
    /// or returned by a previous save has an original snapshot and is updated.
    ///
    /// On success `record` is hydrated in place from the stored row (new id,
    /// data and original snapshot) and the same snapshot is returned in
    /// [`SaveOutcome::record`].
    ///
    /// # Rules
    ///
    /// Creates evaluate `createRule`, updates evaluate `updateRule`; a `nil`
    /// rule means "superusers only" and `""` is public. Pass the request's
    /// [`AuthContext`] as `actor` to evaluate `{:auth.*}` inside rules. There
    /// is no HTTP request, so `@request.*` resolves to its default context.
    ///
    /// # Auth passwords
    ///
    /// A record whose password was set with [`RecordAuthExt::set_password`] is
    /// saved through PocketBase's programmatic path: the staged plain value is
    /// hashed exactly once by the shared pipeline and the virtual
    /// `passwordConfirm` field of the HTTP form is not required. Everything else
    /// is unchanged, so **updating** the password of an existing auth record
    /// still needs a superuser/`manageRule` actor: Go's old-password check
    /// applies, and `oldPassword` is a virtual form field that is not part of
    /// [`ferrobase_record::Record::json`] and therefore cannot be staged on the
    /// record (a non-manage actor gets PocketBase's
    /// `oldPassword: Cannot be blank.` envelope).
    ///
    /// # Errors
    ///
    /// Returns the same [`ApiError`] envelopes as the HTTP create/update
    /// endpoints (`403` for a `nil` rule, `400 Failed to create record.` /
    /// `Failed to update record.` validation envelopes, `404` for a denied
    /// update rule or a missing row). Staged files without bytes are rejected
    /// with `400`; files staged with [`ferrobase_record::StagedFile::with_bytes`]
    /// are stored through the shared upload pipeline before the row is written.
    pub async fn save(
        &self,
        record: &mut Record,
        actor: Option<&AuthContext>,
    ) -> Result<SaveOutcome, ApiError> {
        let collection = record.collection().clone();
        if collection.is_view() {
            return Err(ApiError::bad_request("Unsupported collection type."));
        }
        let creating = record.id().is_empty() || record.original_id().is_empty();
        // Captured before the write replaces the record state: PocketBase's save
        // interceptor keeps the hash on the model after a successful write and
        // only unsets the plain value, so `validate_password` keeps working
        // (`core/field_password.go`, `Intercept`).
        let staged_password_hash = record.staged_password_hash().map(str::to_owned);
        let mut data = record.json().as_object().cloned().unwrap_or_else(Map::new);
        // PocketBase's programmatic save path (`record.SetPassword(pwd)` +
        // `app.Save(record)`, `core/record_model_auth.go:51`) never runs
        // `forms.RecordUpsert`, so it requires no `passwordConfirm` and hashes
        // the password once, at write time. The record carries the bcrypt hash in
        // its `password` field ([`RecordAuthExt::set_password`]); hand the plain
        // staged value to the shared pipeline instead, so it hashes the password
        // exactly once, and satisfy the auth form's `passwordConfirm` rule from
        // the same value — the virtual field is dropped again before the record
        // is validated and written.
        if let Some(password) = record.staged_password().map(str::to_owned) {
            data.insert("password".to_owned(), Value::String(password.clone()));
            if collection.collection_type == ferrobase_schema::CollectionType::Auth {
                // On a non-auth collection `passwordConfirm` is an ordinary
                // (possibly schema) field and must not be overwritten.
                data.insert("passwordConfirm".to_owned(), Value::String(password));
            }
        }
        let staged = record.take_staged_files();
        let mut saved_files = Vec::new();
        let mut uploaded_record_id = String::new();
        let mut uploads = Vec::new();
        if !staged.is_empty() {
            if staged.iter().any(|file| file.bytes.is_empty()) {
                return Err(ApiError::bad_request("Staged file uploads require bytes."));
            }
            uploads = staged
                .into_iter()
                .map(|file| UploadPart {
                    field: file.field,
                    upload: ferrobase_files::Upload::new(file.bytes, file.name),
                })
                .collect::<Vec<_>>();
            // The create path has no upload-aware internal helper yet, so the
            // selected files are stored here and the generated names are
            // persisted by `create_record_internal`. The update path hands
            // the parts to the shared pipeline, which owns selection, storage
            // and cleanup against the existing row.
            if creating {
                let record_id = data
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| generate_id(&collection));
                data.insert("id".to_owned(), Value::String(record_id.clone()));
                uploaded_record_id = record_id.clone();
                let outcome = apply_uploads(
                    self.app,
                    UploadContext {
                        collection: &collection,
                        record_id: record_id.as_str(),
                        raw: &Map::new(),
                        data: &mut data,
                        uploads,
                        existing_files: &[],
                        failure_message: "Failed to create record.",
                        new_record: true,
                    },
                )
                .await?;
                if !outcome.errors.is_empty() {
                    return Err(validation_errors(
                        outcome.errors,
                        "Failed to create record.",
                    ));
                }
                saved_files = outcome.saved;
                uploads = Vec::new();
            }
        }

        // The record hooks fire inside the shared pipeline
        // (`create_record_internal` / `update_record_with_rules`), so the HTTP
        // handlers and this service share one trigger point and never fire
        // twice.
        let saved = if creating {
            create_record_internal(self.app, &collection, data, actor, None).await
        } else {
            // Target the persisted row, not a mutated id: if the caller changed
            // the primary key, the shared pipeline reports Go's
            // `validation_pk_change` error for the submitted `id`.
            let id = record.original_id().to_owned();
            update_record_with_rules(
                self.app,
                UpdateContext {
                    collection: &collection,
                    id: id.as_str(),
                    data,
                    uploads,
                    auth: actor,
                    request: None,
                    expand_spec: None,
                    form_patch: false,
                },
            )
            .await
        };
        let saved = match saved {
            Ok(saved) => saved,
            Err(error) => {
                if !saved_files.is_empty() {
                    if creating {
                        cleanup_failed_create(
                            self.app,
                            &collection,
                            &uploaded_record_id,
                            &saved_files,
                        )
                        .await;
                    } else {
                        cleanup_uploads(self.app, &collection, &uploaded_record_id, &saved_files)
                            .await;
                    }
                }
                return Err(error);
            }
        };

        let mut saved = hydrate(record, saved)?;
        if let Some(hash) = staged_password_hash {
            // Keep the hash (and only the hash) on the saved record, matching
            // PocketBase's save interceptor: the plain value was consumed by the
            // write, the hash keeps `validate_password` usable.
            saved.retain_password_hash(&hash);
            *record = saved.clone();
        }

        Ok(SaveOutcome {
            record: saved,
            created: creating,
        })
    }

    /// Deletes `record`, enforcing `deleteRule` first.
    ///
    /// The delete runs through the existing cascade path: relation references
    /// are cleaned up, the whole unit is transactional and realtime delete
    /// events are dispatched exactly like `DELETE .../records/{id}`.
    ///
    /// # Errors
    ///
    /// Returns `403` when `deleteRule` is `nil` and the actor is not a
    /// superuser, `404` when the rule denies the row (or the row is missing),
    /// and `400 Failed to delete record. ...` when the cascade fails, matching
    /// the HTTP endpoint's envelopes.
    pub async fn delete(
        &self,
        record: &Record,
        actor: Option<&AuthContext>,
    ) -> Result<(), ApiError> {
        // The delete hooks fire inside `delete_record_with_rules`, the same
        // trigger point the HTTP handler uses.
        delete_record_with_rules(self.app, record.collection(), record.id(), actor, None).await
    }

    /// Saves `record` as the server, bypassing the create/update rules.
    ///
    /// This is PocketBase's `app.Save(record)` (`core/db.go`): a programmatic
    /// write with **no request context and no API rule evaluation**. The shared
    /// pipeline still runs everything else — field preparation, validation,
    /// the record/model hooks, the auth password interceptor, staged uploads
    /// and the realtime broadcast — so it is a trusted write, not a raw SQL
    /// bypass.
    ///
    /// The internal actor is a `_superusers` context, so `nil` rules never
    /// reject the write. The record is hydrated in place on success (new id,
    /// data and original snapshot); use [`RecordService::save`] when the
    /// caller acts on behalf of a request and must be subject to the rules.
    ///
    /// # Errors
    ///
    /// Returns the pipeline's regular envelopes for validation/storage/database
    /// failures; rule-denial envelopes (`403`) cannot occur on this path.
    pub async fn trusted_save(&self, record: &mut Record) -> Result<(), ApiError> {
        let actor = trusted_actor();
        self.save(record, Some(&actor)).await.map(|_| ())
    }

    /// Deletes `record` as the server, bypassing the delete rule.
    ///
    /// This is PocketBase's `app.Delete(record)`: no request context and no
    /// `deleteRule` evaluation, while the cascade, transaction, hooks and
    /// realtime dispatch stay identical to
    /// [`RecordService::delete`]. Use the rule-evaluating variant when the
    /// caller acts on behalf of a request.
    ///
    /// # Errors
    ///
    /// Returns the cascade/database envelopes only; rule denials (`403`) cannot
    /// occur on this path.
    pub async fn trusted_delete(&self, record: &Record) -> Result<(), ApiError> {
        let actor = trusted_actor();
        self.delete(record, Some(&actor)).await
    }
}

/// Saves a [`ProxyRecord`] (W23 convenience).
///
/// This is a free function rather than an inherent `impl ProxyRecord` because
/// the proxy type lives in `ferrobase-record`; adding an inherent impl from
/// `ferrobase-api` would be a cross-crate inherent impl, which Rust forbids.
/// The proxy's underlying record is hydrated in place.
///
/// # Errors
///
/// Same as [`RecordService::save`].
pub async fn save_proxy_record(
    app: &App,
    proxy: &mut ProxyRecord,
    actor: Option<&AuthContext>,
) -> Result<SaveOutcome, ApiError> {
    app.record_service().save(proxy.record_mut(), actor).await
}

/// Deletes a [`ProxyRecord`] (W23 convenience).
///
/// See [`save_proxy_record`] for why this is a free function.
///
/// # Errors
///
/// Same as [`RecordService::delete`].
pub async fn delete_proxy_record(
    app: &App,
    proxy: &ProxyRecord,
    actor: Option<&AuthContext>,
) -> Result<(), ApiError> {
    app.record_service().delete(proxy.record(), actor).await
}

/// Builds a [`Record`] from a stored row map.
///
/// The API-only `collectionId`/`collectionName` helper keys the record
/// endpoints add for serialization are not part of the record model.
fn record_from_map(
    collection: Arc<Collection>,
    mut data: Map<String, Value>,
) -> Result<Record, ApiError> {
    data.remove("collectionId");
    data.remove("collectionName");
    Record::from_data(collection, data).map_err(|error| {
        tracing::warn!(%error, "record service hydration failed");
        ApiError::internal(GENERIC_BAD_REQUEST)
    })
}

/// Replaces `record` with the stored row and returns the hydrated snapshot.
fn hydrate(record: &mut Record, data: Map<String, Value>) -> Result<Record, ApiError> {
    let collection = Arc::clone(record.collection_arc());
    let hydrated = record_from_map(collection, data)?;
    *record = hydrated.clone();
    Ok(hydrated)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};

    use ferrobase_core::Config;
    use ferrobase_schema::{Collection, Field};

    use super::*;

    type Seen = Arc<Mutex<Vec<String>>>;

    fn test_dir(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "ferrobase-api-record-service-{}-{}-{label}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    /// Binds one `label-before` / `label-success` / `label-error` triple to the
    /// create hooks.
    fn bind_create_hooks(app: &mut App, seen: &Seen) {
        let before = Arc::clone(seen);
        app.hooks_mut().on_record_create.bind(move |event| {
            let before = Arc::clone(&before);
            let action = event.action;
            Box::pin(async move {
                before
                    .lock()
                    .unwrap()
                    .push(format!("create-before-{action:?}"));
                Ok(())
            })
        });
        let success = Arc::clone(seen);
        app.hooks_mut().on_record_create_success.bind(move |event| {
            let success = Arc::clone(&success);
            let action = event.action;
            Box::pin(async move {
                success
                    .lock()
                    .unwrap()
                    .push(format!("create-success-{action:?}"));
                Ok(())
            })
        });
        let error = Arc::clone(seen);
        app.hooks_mut().on_record_create_error.bind(move |event| {
            let error = Arc::clone(&error);
            let action = event.action;
            let message = event.error.clone();
            Box::pin(async move {
                error
                    .lock()
                    .unwrap()
                    .push(format!("create-error-{action:?}:{message}"));
                Ok(())
            })
        });
    }

    fn bind_update_hooks(app: &mut App, seen: &Seen) {
        let before = Arc::clone(seen);
        app.hooks_mut().on_record_update.bind(move |event| {
            let before = Arc::clone(&before);
            let action = event.action;
            Box::pin(async move {
                before
                    .lock()
                    .unwrap()
                    .push(format!("update-before-{action:?}"));
                Ok(())
            })
        });
        let success = Arc::clone(seen);
        app.hooks_mut().on_record_update_success.bind(move |event| {
            let success = Arc::clone(&success);
            let action = event.action;
            Box::pin(async move {
                success
                    .lock()
                    .unwrap()
                    .push(format!("update-success-{action:?}"));
                Ok(())
            })
        });
    }

    fn bind_delete_hooks(app: &mut App, seen: &Seen) {
        let before = Arc::clone(seen);
        app.hooks_mut().on_record_delete.bind(move |event| {
            let before = Arc::clone(&before);
            let action = event.action;
            Box::pin(async move {
                before
                    .lock()
                    .unwrap()
                    .push(format!("delete-before-{action:?}"));
                Ok(())
            })
        });
        let success = Arc::clone(seen);
        app.hooks_mut().on_record_delete_success.bind(move |event| {
            let success = Arc::clone(&success);
            let action = event.action;
            Box::pin(async move {
                success
                    .lock()
                    .unwrap()
                    .push(format!("delete-success-{action:?}"));
                Ok(())
            })
        });
    }

    /// Creates a public (rule-less) base collection with a `title` text field.
    async fn public_collection(app: &App, name: &str) -> Collection {
        let mut collection = Collection::new_base(name);
        collection.add_field(Field::text("title"));
        collection.create_rule = Some(String::new());
        collection.update_rule = Some(String::new());
        collection.delete_rule = Some(String::new());
        app.save_collection(&mut collection, None)
            .await
            .expect("save collection");
        collection
    }

    #[tokio::test]
    async fn record_hooks_run_before_then_after_success_and_filter_by_collection() {
        let dir = test_dir("order");
        let _ = std::fs::remove_dir_all(&dir);
        let mut app = App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true));

        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        bind_create_hooks(&mut app, &seen);
        bind_update_hooks(&mut app, &seen);
        bind_delete_hooks(&mut app, &seen);

        // A tag that does not match the saved collection must be skipped.
        let wrong = Arc::clone(&seen);
        app.hooks_mut()
            .on_record_create
            .bind_tagged("some_other_collection", 0, move |_| {
                let wrong = Arc::clone(&wrong);
                Box::pin(async move {
                    wrong.lock().unwrap().push("wrong-tag".to_owned());
                    Ok(())
                })
            });
        // A matching tag runs before the untagged handler (lower priority).
        let tagged = Arc::clone(&seen);
        app.hooks_mut()
            .on_record_create
            .bind_tagged("hook_posts", -10, move |_| {
                let tagged = Arc::clone(&tagged);
                Box::pin(async move {
                    tagged.lock().unwrap().push("tagged-create".to_owned());
                    Ok(())
                })
            });

        app.bootstrap().await.expect("bootstrap");
        let posts = public_collection(&app, "hook_posts").await;

        let mut record = Record::new(Arc::new(posts));
        record.set("title", "one");
        let created = app
            .record_service()
            .save(&mut record, None)
            .await
            .expect("create record");
        assert!(created.created);
        assert!(!record.id().is_empty());

        record.set("title", "two");
        let updated = app
            .record_service()
            .save(&mut record, None)
            .await
            .expect("update record");
        assert!(!updated.created);

        app.record_service()
            .delete(&record, None)
            .await
            .expect("delete record");

        let seen = seen.lock().unwrap();
        assert_eq!(
            *seen,
            vec![
                "tagged-create".to_owned(),
                "create-before-Create".to_owned(),
                "create-success-Create".to_owned(),
                "update-before-Update".to_owned(),
                "update-success-Update".to_owned(),
                "delete-before-Delete".to_owned(),
                "delete-success-Delete".to_owned(),
            ]
        );
        assert!(
            !seen.iter().any(|entry| entry == "wrong-tag"),
            "a tag for another collection must not run: {seen:?}"
        );

        drop(seen);
        app.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn record_create_error_path_fires_the_error_hook_not_success() {
        let dir = test_dir("error");
        let _ = std::fs::remove_dir_all(&dir);
        let mut app = App::new(Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true));
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        bind_create_hooks(&mut app, &seen);
        app.bootstrap().await.expect("bootstrap");

        // A `nil` create rule means "superusers only"; the anonymous service
        // actor is rejected inside the pipeline, after the before hook.
        let mut locked = public_collection(&app, "hook_locked").await;
        let previous = locked.clone();
        locked.create_rule = None;
        app.save_collection(&mut locked, Some(&previous))
            .await
            .expect("lock create rule");

        let mut record = Record::new(Arc::new(locked));
        record.set("title", "denied");
        let error = app
            .record_service()
            .save(&mut record, None)
            .await
            .expect_err("an anonymous create against a nil rule must fail");
        assert_eq!(error.status, axum::http::StatusCode::FORBIDDEN);

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "before + error only: {seen:?}");
        assert_eq!(seen[0], "create-before-Create");
        assert!(
            seen[1].starts_with("create-error-Create:"),
            "unexpected error event: {}",
            seen[1]
        );
        assert!(!seen[1].is_empty());

        drop(seen);
        app.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn programmatic_password_helpers_follow_pocketbase_semantics() {
        let mut record = Record::new(Arc::new(Collection::new_auth("svc_password_helpers")));

        // An over-long plain value is bcrypt's `ErrPasswordTooLong`.
        let too_long = "a".repeat(ferrobase_auth::password::MAX_PASSWORD_BYTES + 1);
        assert_eq!(
            record.set_password(&too_long),
            Err(AuthPasswordError::TooLong)
        );
        assert_eq!(
            record.validate_password("anything"),
            Err(AuthPasswordError::MissingHash),
            "no staged and no stored hash"
        );

        // An empty password is a clear (`PasswordField.setValue` leaves the hash
        // empty), so the create/update validation reports the blank field.
        record.set_password("").expect("an empty password clears");
        assert_eq!(record.get_str("password"), "");
        assert_eq!(
            record.validate_password(""),
            Err(AuthPasswordError::MissingHash)
        );

        // A staged password verifies before the save ...
        record.set_password("password123").expect("stage password");
        record
            .validate_password("password123")
            .expect("the staged hash verifies");
        assert_eq!(
            record.validate_password("wrong-password"),
            Err(AuthPasswordError::Mismatch)
        );
        assert!(
            record
                .staged_password_hash()
                .is_some_and(|hash| hash.starts_with("$2a$10$")),
            "PocketBase hashes with bcrypt cost 10 and the `$2a$` prefix"
        );

        // ... and a hash already stored in the `password` field verifies too
        // (that is how a saved/loaded record is checked).
        let stored = ferrobase_auth::password::hash_password("password456").expect("hash");
        let mut loaded = Record::new(Arc::new(Collection::new_auth("svc_password_loaded")));
        loaded.set("password", stored);
        loaded
            .validate_password("password456")
            .expect("the stored hash verifies");
        assert_eq!(
            loaded.validate_password("password123"),
            Err(AuthPasswordError::Mismatch)
        );
    }
}
