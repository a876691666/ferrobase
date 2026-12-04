//! `/api/collections/{collection}/records` CRUD with PocketBase rules.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::body::to_bytes;
use axum::extract::{FromRequest, Multipart, Path, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use ferrobase_core::{
    App, ModelAction, ModelValue, RecordAction, RecordRequestEvent, TransactionOutcome,
    UploadDescriptor,
};
use ferrobase_db::LOCK_RETRY_MAX_ATTEMPTS;
use ferrobase_dbx::{
    And, Builder, Expression, HashExp, Join, ListQuery, Query, RawExpr, SelectQuery, SqlExpr,
    SqliteBuilder, is_in, json_each_exists, params as dbx_params,
};
use ferrobase_filter::{
    FilterError, RelationConstraint, RelationJoin, quote_identifier as quote_order_identifier,
};
use ferrobase_record::{Actor, Record, RecordError, RequestContext};
use ferrobase_schema::filter::{FilterAuth, FilterCompiler};
#[cfg(test)]
use ferrobase_schema::quote_identifier;
use ferrobase_schema::{
    Collection, Field, FieldType, GeoPoint, OwnedRecordFilterResolver,
    find_single_column_unique_index,
};
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, params_from_iter};
use serde_json::{Map, Value, json};

use crate::auth::AuthContext;
use crate::error::ApiError;
use crate::pick_fields::pick_fields;
use crate::record_hooks;

/// Go's `recordDelete` fallback message for a rejected/failed delete.
const DELETE_FAILED_MESSAGE: &str = "Failed to delete record. Make sure that the record is not part of a required relation reference.";
/// The after-error message a deferred save reports when the surrounding
/// transaction rolled back instead of committing.
const TRANSACTION_ROLLED_BACK: &str = "The surrounding transaction was rolled back.";
/// `router.JSONPayloadKey`: the serialized json field of multipart bodies.
const JSON_PAYLOAD_KEY: &str = "@jsonPayload";
/// Go's `search.DefaultPerPage` (`tools/search/provider.go:19`).
const DEFAULT_PER_PAGE: usize = ferrobase_core::events::DEFAULT_PER_PAGE as usize;
/// Go's `search.MaxPerPage` (`tools/search/provider.go:28`).
const MAX_PER_PAGE: usize = ferrobase_core::events::MAX_PER_PAGE as usize;
/// The 1-based page `search.Provider` starts from (`NewProvider`).
const DEFAULT_PAGE: usize = ferrobase_core::events::DEFAULT_PAGE as usize;
/// PocketBase's built-in superuser collection name.
const SUPERUSERS_COLLECTION: &str = "_superusers";

/// Go's `RequestInfoContextDefault`: the `@request.context` value of every
/// normal API request.
pub(crate) const REQUEST_CONTEXT_DEFAULT: &str = "default";
/// Go's `RequestInfoContextExpand`: set inside relation expansion.
const REQUEST_CONTEXT_EXPAND: &str = "expand";
/// Go's `RequestInfoContextRealtime`: set for realtime subscription checks.
const REQUEST_CONTEXT_REALTIME: &str = "realtime";
/// Go's `RequestInfoContextProtectedFile`: set when a protected file's
/// `viewRule` is evaluated (`apis/file.go`).
pub(crate) const REQUEST_CONTEXT_PROTECTED_FILE: &str = "protectedFile";
/// Go's `RequestInfoContextOAuth2`: set by the internal OAuth2 record create.
pub(crate) const REQUEST_CONTEXT_OAUTH2: &str = "oauth2";
/// Go's `RequestInfoContextOTP`: set by `auth-with-otp`.
pub(crate) const REQUEST_CONTEXT_OTP: &str = "otp";
/// Go's `RequestInfoContextPasswordAuth`: set by `auth-with-password`.
pub(crate) const REQUEST_CONTEXT_PASSWORD_AUTH: &str = "password";
/// Go's `RequestInfoContextBatch`: set for every internal request replayed by
/// `POST /api/batch`.
pub(crate) const REQUEST_CONTEXT_BATCH: &str = "batch";

/// Overrides the `@request.context` of a request that is re-dispatched
/// internally instead of arriving over HTTP.
///
/// PocketBase stores the context in the request event store
/// (`RequestEventKeyInfoContext`), so the batch processor can run the regular
/// record handlers under the `"batch"` context while the REST routes keep the
/// default one. Ferrobase passes the same information as a request extension;
/// [`RequestInfo::from_http`] reads it.
#[derive(Debug, Clone)]
pub(crate) struct RequestContextOverride(pub(crate) String);

/// Go's default client-filter error message.
///
/// `searchProvider.Parse` errors are wrapped with `e.BadRequestError("", err)`,
/// whose empty message is normalized to this generic string (the detail is
/// never exposed, including for hidden/non-filterable fields).
const GENERIC_BAD_REQUEST: &str = "Something went wrong while processing your request.";

tokio::task_local! {
    /// Set when a record handler observes terminal SQLite lock contention.
    ///
    /// `POST /api/batch` installs this around its transaction. An item handler
    /// must not retry a locked write inside the batch scope (a busy statement
    /// dooms the surrounding transaction), so it only flags the contention and
    /// the batch owner rolls the whole transaction back and replays it.
    static LOCK_CONTENTION: Arc<AtomicBool>;
}

/// Runs `future` with lock-contention observations routed to `flag`.
pub(crate) async fn track_lock_contention<F>(flag: Arc<AtomicBool>, future: F) -> F::Output
where
    F: std::future::Future,
{
    LOCK_CONTENTION.scope(flag, future).await
}

/// Flags SQLite busy/locked contention for the enclosing batch transaction.
pub(crate) fn note_lock_contention() {
    let _ = LOCK_CONTENTION.try_with(|flag| flag.store(true, Ordering::SeqCst));
}

/// Go's `recordFetchError`: a failed single-record fetch is reported as a 404.
///
/// `recordView`/`recordUpdate`/`recordDelete` run their fetch inside
/// `recordFetchError`, which turns every non-`ApiError` (including an expired
/// query context) into the generic 404 while the raw error goes to the request
/// log as `details`. Ferrobase keeps its existing 500 for unrelated database
/// failures and mirrors the 404 for the two states where Go's behavior is
/// observable in the API: a `--queryTimeout` cancellation and a phantom-cache
/// collection whose physical table is missing (SQLite's `no such table`).
pub(crate) fn record_fetch_db_error(error: ferrobase_db::Error) -> ApiError {
    if error.is_lock_error() {
        // The fetch already exhausted the per-read retry budget; the batch
        // owner is the only layer that can retry the enclosing transaction.
        note_lock_contention();
    }
    if error.is_query_timeout() || error.is_missing_table() {
        ApiError::not_found().with_raw_data(json!(error.to_string()))
    } else {
        ApiError::internal("Something went wrong while processing your request.")
    }
}

/// The HTTP request data available to `@request.*` rule macros.
///
/// Mirrors PocketBase's `core.RequestInfo` for the fields the filter resolver
/// consumes: method, context, headers (snake_case normalized), the first value
/// of every query param and the submitted body. It also carries the
/// framework-neutral [`ferrobase_core::RequestContext`] snapshot
/// ([`RequestInfo::hook_request`]) so every event built from this request info
/// exposes the same `e.Request` payload.
#[derive(Debug, Clone, Default)]
pub(crate) struct RequestInfo {
    pub(crate) method: Option<String>,
    pub(crate) context: String,
    pub(crate) headers: std::collections::BTreeMap<String, String>,
    pub(crate) query: std::collections::BTreeMap<String, String>,
    pub(crate) body: Option<Map<String, Value>>,
    /// The HTTP request snapshot the request-level hook events carry
    /// (PocketBase's `e.Request`).
    pub(crate) hook_request: Option<Arc<ferrobase_core::RequestContext>>,
}

impl RequestInfo {
    /// Captures the method, headers and query of a real HTTP request.
    pub(crate) fn from_http(request: &Request, context: &str) -> Self {
        let mut headers = std::collections::BTreeMap::new();
        for (name, value) in request.headers() {
            let Ok(value) = value.to_str() else {
                continue;
            };
            headers
                .entry(normalize_header_name(name.as_str()))
                .or_insert_with(|| value.to_owned());
        }
        let mut query = std::collections::BTreeMap::new();
        if let Some(raw) = request.uri().query() {
            for (key, value) in query_pairs(raw) {
                query.entry(key).or_insert(value);
            }
        }
        // Internally re-dispatched requests (batch) override the default
        // context; `@request.method` still comes from the internal request.
        let context = request
            .extensions()
            .get::<RequestContextOverride>()
            .map_or(context, |override_context| override_context.0.as_str());
        Self {
            method: Some(request.method().as_str().to_owned()),
            context: context.to_owned(),
            headers,
            query,
            body: None,
            hook_request: Some(Arc::new(crate::request_context::from_request(
                request, None,
            ))),
        }
    }

    /// Captures the mock `GET` request Go builds for subscription access
    /// checks (`realtimeCanAccessRecord`).
    ///
    /// There is no HTTP request behind it, so the hook payload has no request
    /// context either.
    pub(crate) fn from_subscription(options: &ferrobase_realtime::SubscriptionOptions) -> Self {
        Self {
            method: Some("GET".to_owned()),
            context: REQUEST_CONTEXT_REALTIME.to_owned(),
            headers: options.headers.clone(),
            query: options.query.clone(),
            body: None,
            hook_request: None,
        }
    }

    /// Binds the submitted request body (`@request.body.*`).
    #[must_use]
    pub(crate) fn with_body(mut self, body: Map<String, Value>) -> Self {
        self.body = Some(body);
        self
    }

    /// Attaches the raw submitted bytes to the hook request snapshot so request
    /// hooks can read them through `event.request().json::<T>()`
    /// (PocketBase's `e.RequestInfo.Body`).
    #[must_use]
    pub(crate) fn with_hook_body(mut self, body: Vec<u8>) -> Self {
        if let Some(request) = self.hook_request.as_ref() {
            self.hook_request = Some(Arc::new(request.as_ref().clone().with_body(body)));
        }
        self
    }

    /// Returns a copy evaluated in another request context.
    #[must_use]
    pub(crate) fn in_context(&self, context: &str) -> Self {
        let mut clone = self.clone();
        clone.context = context.to_owned();
        clone
    }
}

/// Go's header normalization (`inflector.Snakecase`): `X-Token` becomes
/// `x_token`.
fn normalize_header_name(name: &str) -> String {
    name.chars()
        .map(|ch| {
            if ch == '-' {
                '_'
            } else {
                ch.to_ascii_lowercase()
            }
        })
        .collect()
}

fn missing_collection_context() -> Response {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "Missing collection context.",
        json!({}),
    )
    .with_raw_data(json!("sql: no rows in result set"))
    .into_response()
}

/// Go binds `POST /records` and `PATCH /records/{id}` with
/// `dynamicCollectionBodyLimit`, which resolves the collection before the
/// handler and reports `Missing or invalid collection context.`. The other
/// methods reach the record handler's own `Missing collection context.` error.
/// Both wrap the failed `FindCachedCollectionByNameOrId` lookup, whose raw
/// error is `sql: no rows in result set`.
fn missing_collection_context_for(method: &Method) -> Response {
    if matches!(*method, Method::POST | Method::PATCH) {
        ApiError::not_found_with("Missing or invalid collection context.")
            .with_raw_data(json!("sql: no rows in result set"))
            .into_response()
    } else {
        missing_collection_context()
    }
}

/// `/api/collections/{collection}/records`
pub(crate) async fn root(
    State(app): State<Arc<App>>,
    Path(collection): Path<String>,
    request: Request,
) -> Response {
    let Some(collection) = app.collection(&collection) else {
        return missing_collection_context_for(request.method());
    };

    match *request.method() {
        Method::GET => list(State(app), collection, request).await,
        Method::POST => create(State(app), collection, request).await,
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        _ => ApiError::not_found().into_response(),
    }
}

/// `/api/collections/{collection}/records/{id}`
pub(crate) async fn item(
    State(app): State<Arc<App>>,
    Path((collection, id)): Path<(String, String)>,
    request: Request,
) -> Response {
    let Some(collection) = app.collection(&collection) else {
        return missing_collection_context_for(request.method());
    };

    match *request.method() {
        Method::GET => view(State(app), collection, id, request).await,
        Method::PATCH => update(State(app), collection, id, request).await,
        Method::DELETE => delete(State(app), collection, id, request).await,
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        _ => ApiError::not_found().into_response(),
    }
}

/// Buffers a JSON/form body so the request hooks that run before the pipeline
/// can read it (PocketBase's `e.RequestInfo()` binds the body lazily, and the
/// hook runs while the body is still unread). Multipart bodies are left
/// streamed here; the record endpoints parse them up front instead (see
/// [`RecordReadBody`]) so `e.FindUploadedFiles(field)` works inside the hook.
async fn buffer_hook_body(request: Request, collection: &Collection) -> (Request, Option<Vec<u8>>) {
    if crate::request_body::is_multipart(&request) {
        return (request, None);
    }
    let (parts, body) = request.into_parts();
    let limit = crate::body_limit::collection_body_limit(collection);
    match to_bytes(body, limit).await {
        Ok(bytes) => {
            let request = Request::from_parts(parts, axum::body::Body::from(bytes.clone()));
            (request, Some(bytes.to_vec()))
        }
        Err(_) => (Request::from_parts(parts, axum::body::Body::empty()), None),
    }
}

/// The record request body as the request-hook chain sees it.
///
/// PocketBase calls `e.RequestInfo()` — which binds and parses the body,
/// multipart form included — **before** it triggers the record request hook
/// (`apis/record_crud.go:253` for create, `:441` for update), so a handler can
/// call `e.FindUploadedFiles(field)` on the request that triggered the hook.
/// Ferrobase keeps JSON/form bodies streamed to the chain's terminal handler
/// (`buffer_hook_body` already snapshots their bytes); a multipart body is
/// parsed once up front so its staged uploads are part of the hook's request
/// snapshot and the terminal handler reuses that same parse instead of reading
/// the body a second time.
enum RecordReadBody {
    /// The chain's terminal handler still parses the body from this request.
    Streamed(Request),
    /// The multipart form was parsed before the hook so
    /// `RequestContext::find_uploaded_files(field)` matches there.
    Parsed(Map<String, Value>, Vec<UploadPart>),
}

/// Adds the staged multipart parts to the request snapshot the hook reads.
///
/// `RequestContext::find_uploaded_files(field)` keys the descriptors by the
/// multipart field they were submitted under, exactly like PocketBase's
/// `e.FindUploadedFiles(field)` reading `Request.MultipartForm.File[field]`.
/// The body snapshot carries the same decoded payload the existing
/// `buffer_hook_body` path stores, so a handler can still read
/// `event.request().body_bytes()` after `e.Next()`.
///
/// The body snapshot is kept even when the form carried **no file part**:
/// PocketBase's `e.RequestInfo()` binds the multipart form before the hook, so
/// `e.RequestInfo().Body` (the text fields) is populated for a files-less
/// multipart create/update too. Only the upload descriptor list stays empty in
/// that case.
fn attach_upload_snapshot(
    mut request_info: RequestInfo,
    raw: &Map<String, Value>,
    uploads: &[UploadPart],
) -> RequestInfo {
    if let Some(request) = request_info.hook_request.as_ref() {
        let mut request = request
            .as_ref()
            .clone()
            .with_body(serde_json::to_vec(raw).unwrap_or_default());
        if !uploads.is_empty() {
            request = request.with_uploads(uploads.iter().map(hook_upload_descriptor).collect());
        }
        request_info.hook_request = Some(Arc::new(request));
    }
    request_info
}

async fn list(
    State(app): State<Arc<App>>,
    collection: Arc<Collection>,
    request: Request,
) -> Response {
    let auth = auth_context(&request);
    let request_info = RequestInfo::from_http(&request, REQUEST_CONTEXT_DEFAULT);
    // PocketBase's `OnRecordsListRequest` stage: the collection and auth are
    // resolved, but no query parameter was parsed and no row was loaded. A
    // handler error aborts the request with the generic 400 envelope; a handler
    // that wrote a response skips the default logic.
    let mut outcome = match record_hooks::trigger_request(
        &app,
        record_hooks::RequestAction::List,
        &collection,
        || None,
        auth.as_ref(),
        Some(&request_info),
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => return error.into_response(),
    };
    if let Some(response) = record_hooks::short_circuit(&mut outcome) {
        return response;
    }
    if let Err(error) = require_rule(&collection, collection.list_rule.as_deref(), auth.as_ref()) {
        return error.into_response();
    }

    let query = request.uri().query().unwrap_or_default();
    let params = query_pairs(query);
    // Go's `search.Provider.Parse` uses `strconv.ParseBool` for `skipTotal`;
    // anything else (`maybe`, `2`, `-1`, ...) fails the whole list request.
    let skip_total = match go_parse_bool(param(&params, "skipTotal")) {
        Ok(value) => value,
        Err(()) => return ApiError::bad_request(GENERIC_BAD_REQUEST).into_response(),
    };
    // Go's `search.Provider.Parse` uses `strconv.Atoi`: a non-numeric `page`
    // or `perPage` aborts the whole list request with the generic 400 envelope
    // instead of silently falling back to the defaults. The parsed values are
    // kept raw for the hook event (`e.Page()`/`e.PerPage()` expose the provider
    // value before `Exec` normalizes it) and normalized for the window the
    // endpoint builds, exactly like `search.Provider.Exec`.
    let (raw_page, raw_per_page) = match parse_paging(&params) {
        Ok(paging) => paging,
        Err(error) => return error.into_response(),
    };
    let page = provider_page(raw_page.unwrap_or(DEFAULT_PAGE as i64));
    let per_page = provider_per_page(raw_per_page.unwrap_or(DEFAULT_PER_PAGE as i64));

    // Go's `checkForSuperuserOnlyRuleFields`: client `?filter=`/`?sort=` may
    // not reference the superuser-only request macros.
    if !is_superuser(auth.as_ref()) {
        for rule_param in ["filter", "sort"] {
            for field in ["@collection.", "@request."] {
                if param(&params, rule_param).is_some_and(|value| value.contains(field)) {
                    return ApiError::forbidden(format!("Only superusers can filter by {field}"))
                        .into_response();
                }
            }
        }
    }

    let collections = app.collections();
    // Filters are rendered by `ferrobase-filter` with anonymous `?`
    // placeholders; `RawExpr` rebases each fragment into the enclosing
    // `SelectQuery`/`Query` bind order, so no value is ever interpolated.
    let mut clauses: Vec<RawExpr> = Vec::new();

    if !is_superuser(auth.as_ref())
        && let Some(rule) = collection
            .list_rule
            .as_deref()
            .filter(|rule| !rule.is_empty())
    {
        match compile_rule(
            &collection,
            collections.as_slice(),
            rule,
            auth.as_ref(),
            Some(&request_info),
        ) {
            Ok((sql, params)) => {
                clauses.push(RawExpr::new(
                    format!("({sql})"),
                    params.iter().map(sql_value_to_json).collect(),
                ));
            }
            Err(error) => return ApiError::bad_request(error).into_response(),
        }
    }

    let client_filter = match param(&params, "filter") {
        Some(value) if !value.is_empty() => match normalize_client_filter(value) {
            Ok(filter) => Some(filter),
            Err(error) => return error.into_response(),
        },
        _ => None,
    };
    if let Some(filter) = client_filter {
        // Client filters/sorts may not reference hidden fields unless the
        // caller is a superuser (Go's `SetAllowHiddenFields(false)`).
        match compile_client_filter(
            &collection,
            collections.as_slice(),
            &filter,
            auth.as_ref(),
            &request_info,
            is_superuser(auth.as_ref()),
        ) {
            Ok((sql, params)) => {
                clauses.push(RawExpr::new(
                    format!("({sql})"),
                    params.iter().map(sql_value_to_json).collect(),
                ));
            }
            Err(error) => return error.into_response(),
        }
    }

    // Sorting is resolved before the WHERE clause because Go's field resolver
    // appends the joined collections' `listRule`s to the same query that
    // carries the sort joins (`RecordFieldResolver.UpdateQuery`). The
    // sort-less clauses are kept so a handler-set sort can rebuild the joins
    // and constraints it replaces.
    let list_query_hook_active = !app.hooks().on_records_list_query.is_empty();
    let pre_sort_clauses = list_query_hook_active.then(|| clauses.clone());
    let sort_param = param(&params, "sort").map(String::as_str);
    let sort = match client_sort(
        &collection,
        collections.as_slice(),
        sort_param,
        is_superuser(auth.as_ref()),
    ) {
        Ok(sort) => sort,
        Err(error) => return error.into_response(),
    };
    for constraint in &sort.constraints {
        clauses.push(RawExpr::new(
            format!("({})", constraint.sql),
            constraint.params.clone(),
        ));
    }

    let filter_expr = match combine_filter_clauses(clauses) {
        Ok(filter_expr) => filter_expr,
        Err(error) => {
            tracing::warn!(%error, "list filter build failed");
            return ApiError::internal("Something went wrong while processing your request.")
                .into_response();
        }
    };

    let expand_spec = param(&params, "expand").cloned();
    let fields_spec = param(&params, "fields").cloned();
    let offset = (page - 1).saturating_mul(per_page);
    // PocketBase's `OnRecordsListQuery` stage: the page query was built and is
    // about to run (the count statement is rendered from the same query inside
    // the default, so the hook fires exactly once). The hook path hands over the
    // real `SelectQuery` handle and the owned field resolver and makes the
    // page/count read the chain's terminal element: a handler's `next()`
    // executes it with the query the handler left, a handler that returns
    // without `next()` skips it and the request answers the un-written `200 OK`.
    // A handler error aborts the list request with the generic 400.
    let read = if list_query_hook_active {
        let mut query = SelectQuery::select_all_from(collection.name.clone())
            .with_distinct(!sort.joins.is_empty())
            .joins(sort.dbx_joins())
            .order_by_terms(sort.order_by.iter().cloned())
            .limit(per_page)
            .offset(offset);
        if let Some(filter) = filter_expr {
            query = query.where_(filter);
        }
        // Rendering before the hook lets the default read compare what the
        // handler left with what the endpoint built. The full SQL decides the
        // legacy `set_sort` precedence; the `LIMIT`/`OFFSET` pair decides
        // whether the handler wrote the page window itself (see the default
        // read below).
        let before_hook = query.to_sql().ok();
        let before_limit = query.limit_value();
        let before_offset = query.offset_value();
        // One-shot result slot: `None` means the handler stopped the chain
        // before `next()`, so neither statement ran.
        let slot: Arc<Mutex<Option<Result<ListQueryRead, ApiError>>>> = Arc::new(Mutex::new(None));
        let default_slot = Arc::clone(&slot);
        let default_app = Arc::clone(&app);
        let default_collection = Arc::clone(&collection);
        let default_pre_sort_clauses = pre_sort_clauses;
        let triggered = record_hooks::trigger_list_query(
            &app,
            record_hooks::RecordsListQueryHookInput {
                collection: collection.as_ref(),
                query,
                resolver: list_query_resolver(
                    &collection,
                    &collections,
                    auth.as_ref(),
                    &request_info,
                ),
                page: raw_page,
                per_page: raw_per_page,
                skip_total,
                actor: record_hooks::actor_from_auth(auth.as_ref()),
                context: record_hooks::request_context(auth.as_ref(), Some(&request_info)),
                hook_request: request_info.hook_request.clone(),
            },
            move |event| {
                let slot = Arc::clone(&default_slot);
                let app = Arc::clone(&default_app);
                let collection = Arc::clone(&default_collection);
                let pre_sort_clauses = default_pre_sort_clauses;
                Box::pin(async move {
                    // The default read takes the event's provider view at
                    // `next()` time, so a post-`next()` handler mutation cannot
                    // change the page or its total (PocketBase's ordering).
                    let changes = record_hooks::ListQueryHookResult::take_from(event);
                    let mut query = changes.query;
                    // PocketBase's `search.Provider.Exec` normalizes the paging
                    // view once, right before turning it into LIMIT/OFFSET
                    // (`tools/search/provider.go:297-350`): `page <= 0` -> 1,
                    // `perPage <= 0` -> 30, `perPage > 1000` -> 1000.
                    let (page, per_page) = (
                        provider_page(changes.page),
                        provider_per_page(changes.per_page),
                    );
                    // A handler may write the page window itself through
                    // `query_mut()` (a Ferrobase extension: PocketBase's event
                    // exposes only the provider). A changed LIMIT/OFFSET wins
                    // over `page`/`per_page`; any other handle mutation (a
                    // WHERE term, an ORDER BY) keeps the provider view.
                    let handle_paging_changed = query.limit_value() != before_limit
                        || query.offset_value() != before_offset;
                    // The full statement decides the legacy `set_sort`
                    // precedence: a handler that already wrote the ordering on
                    // the handle (or anything else) keeps it.
                    let handle_changed = query.to_sql().ok() != before_hook;
                    let legacy_sort = changes.sort.as_deref().filter(|_| !handle_changed);
                    let (page, per_page) = if let Some(sort_value) = legacy_sort {
                        // Rebuild the statement so the resolver joins and
                        // joined-collection `listRule` constraints the
                        // handler-set sort needs replace the request's, exactly
                        // like the previous approximation of `e.Query.OrderBy`.
                        let sort = match parse_hook_sort(&app, &collection, sort_value) {
                            Ok(sort) => sort,
                            Err(error) => {
                                *slot
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                    Some(Err(error));
                                return Ok(());
                            }
                        };
                        let mut clauses = pre_sort_clauses.unwrap_or_default();
                        for constraint in &sort.constraints {
                            clauses.push(RawExpr::new(
                                format!("({})", constraint.sql),
                                constraint.params.clone(),
                            ));
                        }
                        if let Some(condition) = changes.condition {
                            clauses.push(condition);
                        }
                        let filter_expr = match combine_filter_clauses(clauses) {
                            Ok(filter_expr) => filter_expr,
                            Err(error) => {
                                tracing::warn!(%error, "list hook filter build failed");
                                *slot
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                    Some(Err(ApiError::internal(
                                        "Something went wrong while processing your request.",
                                    )));
                                return Ok(());
                            }
                        };
                        let mut rebuilt = SelectQuery::select_all_from(collection.name.clone())
                            .with_distinct(!sort.joins.is_empty())
                            .joins(sort.dbx_joins())
                            .order_by_terms(sort.order_by.iter().cloned())
                            .limit(per_page)
                            .offset((page - 1).saturating_mul(per_page));
                        if let Some(filter) = filter_expr {
                            rebuilt = rebuilt.where_(filter);
                        }
                        query = rebuilt;
                        (page, per_page)
                    } else {
                        // A legacy condition still narrows the query.
                        if let Some(condition) = changes.condition {
                            query = query.and_where(condition);
                        }
                        if handle_paging_changed {
                            // The handler wrote LIMIT/OFFSET: execute that
                            // window as-is and report the page/perPage it
                            // encodes (Ferrobase's documented extension).
                            let (page, per_page) = handle_paging(&query, per_page);
                            query = query
                                .limit(per_page)
                                .offset((page - 1).saturating_mul(per_page));
                            (page, per_page)
                        } else {
                            // The provider view drives the window, exactly like
                            // `modelsQuery.Limit(perPage).Offset(perPage*(page-1))`
                            // in `search.Provider.Exec`.
                            let offset = (page - 1).saturating_mul(per_page);
                            query = query.limit(per_page).offset(offset);
                            (page, per_page)
                        }
                    };
                    let outcome = match render_list_statements(&query) {
                        Ok(statements) => {
                            read_list_page(
                                &app,
                                &collection,
                                statements,
                                changes.skip_total,
                                page,
                                per_page,
                            )
                            .await
                        }
                        Err(error) => Err(error),
                    };
                    *slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(outcome);
                    Ok(())
                })
            },
        )
        .await;
        if let Err(error) = triggered {
            return error.into_response();
        }
        match slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            // A handler returned without `e.Next()`: no statement ran.
            None => return record_hooks::default_skipped_response(),
            Some(outcome) => outcome,
        }
    } else {
        let query = list_statement(&collection, &sort, filter_expr, per_page, offset);
        match render_list_statements(&query) {
            Ok(statements) => {
                read_list_page(&app, &collection, statements, skip_total, page, per_page).await
            }
            Err(error) => return error.into_response(),
        }
    };
    let read = match read {
        Ok(read) => read,
        Err(error) => return error.into_response(),
    };
    let (page, per_page) = (read.page, read.per_page);
    let total = read.total;
    let (total_items, total_pages) = if total < 0 {
        (-1_i64, -1_i64)
    } else {
        let total = total as u64;
        (total as i64, total.div_ceil(per_page as u64) as i64)
    };
    let mut items: Vec<Map<String, Value>> = read
        .items
        .into_iter()
        .map(|record| record.to_api_map())
        .collect();
    for item in &mut items {
        item.insert("collectionId".to_owned(), json!(collection.id));
        item.insert("collectionName".to_owned(), json!(collection.name));
    }
    if let Some(spec) = expand_spec.as_deref() {
        expand_record_batch(
            &app,
            &collection,
            &mut items,
            spec,
            auth.as_ref(),
            Some(&request_info),
        )
        .await;
    }
    // Apply the hidden-field/emailVisibility rules before `fields`
    // picking so a hidden field can never be requested back into the
    // response.
    let mut items = crate::record_visibility::visible_records(
        &app,
        &collection,
        &items,
        auth.as_ref(),
        Some(&request_info),
    )
    .await;
    if let Some(spec) = fields_spec.as_deref() {
        for item in &mut items {
            match pick_fields(&Value::Object(item.clone()), spec) {
                Ok(Value::Object(picked)) => *item = picked,
                Ok(_) | Err(_) => {
                    return ApiError::bad_request(
                        "Something went wrong while processing your request.",
                    )
                    .into_response();
                }
            }
        }
    }
    // PocketBase's `OnRecordEnrich` stage for a list response: one
    // event per serialized record, after expand/visibility/fields. The
    // handler may add or rewrite fields; the mutation is visible in the
    // response only.
    if !app.hooks().on_record_enrich.is_empty() {
        let enrich_actor = record_hooks::actor_from_auth(auth.as_ref());
        let enrich_context = record_hooks::request_context(auth.as_ref(), Some(&request_info));
        for item in &mut items {
            if let Err(error) = record_hooks::trigger_enrich(
                &app,
                &collection,
                item,
                enrich_actor.clone(),
                enrich_context.clone(),
                record_hooks::ENRICH_RECORDS_ERROR,
            )
            .await
            {
                return error.into_response();
            }
        }
    }
    Json(json!({
        "page": page,
        "perPage": per_page,
        "totalItems": total_items,
        "totalPages": total_pages,
        "items": items,
    }))
    .into_response()
}

async fn view(
    State(app): State<Arc<App>>,
    collection: Arc<Collection>,
    id: String,
    request: Request,
) -> Response {
    let auth = auth_context(&request);
    let request_info = RequestInfo::from_http(&request, REQUEST_CONTEXT_DEFAULT);
    // PocketBase's `OnRecordViewRequest` stage: the collection and auth are
    // resolved, but the row has not been loaded. The event carries the target
    // id; a handler error aborts with the generic 400 envelope, a stored
    // response skips the row load and serialization.
    let mut outcome = match record_hooks::trigger_request(
        &app,
        record_hooks::RequestAction::View,
        &collection,
        || Some(Record::with_id(Arc::clone(&collection), id.clone())),
        auth.as_ref(),
        Some(&request_info),
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => return error.into_response(),
    };
    if let Some(response) = record_hooks::short_circuit(&mut outcome) {
        return response;
    }
    if collection.view_rule.is_none() && !is_superuser(auth.as_ref()) {
        return only_superusers().into_response();
    }

    let expand_spec = query_param(&request, "expand");
    let fields_spec = query_param(&request, "fields");
    let (rule_sql, rule_params) = if is_superuser(auth.as_ref()) {
        (String::new(), Vec::new())
    } else {
        let collections = app.collections();
        match rule_clause(
            &collection,
            collections.as_slice(),
            collection.view_rule.as_deref(),
            auth.as_ref(),
            Some(&request_info),
        ) {
            Ok(clause) => clause,
            Err(error) => return ApiError::bad_request(error).into_response(),
        }
    };
    // PocketBase's `OnRecordViewQuery` stage: the view rule was resolved and
    // the point-read query is about to run. The endpoint hands the handler the
    // real `SelectQuery` (id predicate + rule + LIMIT 1) and its field
    // resolver, and makes the read the chain's terminal element
    // (`point_read_with_query_hook`): `next()` executes it with the query the
    // handler left, while a handler that returns without `next()` skips the
    // read and the request answers the un-written `200 OK`. The rule is part of
    // that query, so a handler can narrow the read but cannot escape the rule
    // scope. A handler error follows `recordFetchError`, i.e. it is reported as
    // the normal 404 and not as a 500.
    let point_read = if app.hooks().on_record_view_query.is_empty() {
        None
    } else {
        match point_read_with_query_hook(
            &app,
            &collection,
            &id,
            Some((rule_sql.as_str(), rule_params.as_slice())),
            record_hooks::QueryAction::View,
            auth.as_ref(),
            Some(&request_info),
        )
        .await
        {
            // A handler returned without `e.Next()`: the read never ran.
            Ok(None) => return record_hooks::default_skipped_response(),
            Ok(Some(record)) => Some(record),
            Err(error) => return error.into_response(),
        }
    };
    let result: Result<Option<Record>, ApiError> = match point_read {
        // The chained default already executed the point read.
        Some(record) => Ok(record),
        None => {
            // No handler bound: the original point-read builder renders the
            // exact statement a no-hook request renders.
            let statement = match record_select_statement_with_condition(
                &collection,
                &id,
                Some((rule_sql.as_str(), rule_params.as_slice())),
                None,
                None,
            ) {
                Ok(statement) => statement,
                Err(error) => {
                    tracing::warn!(%error, "view record query build failed");
                    return ApiError::internal(
                        "Something went wrong while processing your request.",
                    )
                    .into_response();
                }
            };
            let collection_for_query = Arc::clone(&collection);
            app.db()
                .with_conn_retry(move |conn| {
                    query_one(
                        conn,
                        &statement.sql,
                        &dbx_bind_values(&statement),
                        &collection_for_query,
                    )
                })
                .await
                .map_err(record_fetch_db_error)
        }
    };

    match result {
        Ok(Some(record)) => {
            let mut record = record.to_api_map();
            record.insert("collectionId".to_owned(), json!(collection.id));
            record.insert("collectionName".to_owned(), json!(collection.name));
            if let Some(spec) = expand_spec.as_deref() {
                expand_record(
                    &app,
                    &collection,
                    &mut record,
                    spec,
                    auth.as_ref(),
                    Some(&request_info),
                )
                .await;
            }
            record = crate::record_visibility::visible_record(
                &app,
                &collection,
                &record,
                auth.as_ref(),
                Some(&request_info),
            )
            .await;
            if let Some(spec) = fields_spec.as_deref() {
                match pick_fields(&Value::Object(record.clone()), spec) {
                    Ok(Value::Object(picked)) => record = picked,
                    Ok(_) | Err(_) => {
                        return ApiError::bad_request(
                            "Something went wrong while processing your request.",
                        )
                        .into_response();
                    }
                }
            }
            // PocketBase's `OnRecordEnrich` stage for a view response.
            if !app.hooks().on_record_enrich.is_empty()
                && let Err(error) = record_hooks::trigger_enrich(
                    &app,
                    &collection,
                    &mut record,
                    record_hooks::actor_from_auth(auth.as_ref()),
                    record_hooks::request_context(auth.as_ref(), Some(&request_info)),
                    record_hooks::ENRICH_RECORD_ERROR,
                )
                .await
            {
                return error.into_response();
            }
            Json(Value::Object(record)).into_response()
        }
        Ok(None) => ApiError::not_found_row().into_response(),
        Err(error) => {
            tracing::warn!(?error, "view record failed");
            error.into_response()
        }
    }
}

async fn create(
    State(app): State<Arc<App>>,
    collection: Arc<Collection>,
    request: Request,
) -> Response {
    // Go's `recordCreate` rejects view collections before touching the body.
    if collection.is_view() {
        return ApiError::bad_request("Unsupported collection type.").into_response();
    }
    let auth = auth_context(&request);
    let expand_spec = query_param(&request, "expand");
    let (request, hook_body) = buffer_hook_body(request, &collection).await;
    let request_info = match hook_body {
        Some(body) => {
            RequestInfo::from_http(&request, REQUEST_CONTEXT_DEFAULT).with_hook_body(body)
        }
        None => RequestInfo::from_http(&request, REQUEST_CONTEXT_DEFAULT),
    };
    // PocketBase binds `e.RequestInfo()` (multipart form included) before it
    // triggers `OnRecordCreateRequest` (`apis/record_crud.go:253`), so the
    // request snapshot the hook reads already carries the staged uploads.
    let (request_info, body) = if crate::request_body::is_multipart(&request) {
        match read_record_body(request, &collection).await {
            Ok((raw, uploads)) => (
                attach_upload_snapshot(request_info, &raw, &uploads),
                RecordReadBody::Parsed(raw, uploads),
            ),
            Err(error) => return error.into_response(),
        }
    } else {
        (request_info, RecordReadBody::Streamed(request))
    };
    // PocketBase's `OnRecordCreateRequest` stage wraps the whole create pipeline
    // (`apis/record_crud.go:374`): a handler that calls `e.Next()` runs it, one
    // that returns without it answers the un-written empty `200` and nothing is
    // parsed, validated or written.
    let event = record_hooks::request_event(
        &app,
        &collection,
        Some(Record::new(Arc::clone(&collection))),
        auth.as_ref(),
        Some(&request_info),
    );
    let default_app = Arc::clone(&app);
    record_hooks::trigger_request_chain(
        &app,
        record_hooks::RequestAction::Create,
        event,
        move |event| {
            Box::pin(async move {
                let response = create_default(
                    event,
                    default_app,
                    collection,
                    body,
                    auth,
                    expand_spec,
                    request_info,
                )
                .await;
                event.set_response(response);
                Ok(())
            })
        },
    )
    .await
}

/// The state PocketBase's `OnModelCreate` default body owns for an HTTP record
/// create (see [`create_default`]).
///
/// The model chain's terminal default must be `'static`, so the prepared values
/// live here and the storage map travels on an `Arc<Mutex<Option<_>>>` slot
/// while a nested chain (validate/execute) runs.
struct CreateState {
    app: Arc<App>,
    collection: Arc<Collection>,
    raw: Map<String, Value>,
    uploads: Vec<UploadPart>,
    data: Map<String, Value>,
    submitted_id: Option<String>,
    superuser: bool,
    auth: Option<AuthContext>,
    request_info: RequestInfo,
    auth_form: AuthPasswordForm,
    passwords: PasswordHashes,
    submitted_passwords: std::collections::BTreeSet<String>,
    record_id: String,
    actor: Option<Actor>,
    context: RequestContext,
    hook_record: Option<Record>,
    error_record: Option<Record>,
    error_hooks_fired: Arc<AtomicBool>,
    /// Files staged by the successful upload pass (cleaned up on later errors).
    saved_files: Vec<(String, String)>,
    /// Field errors the upload pass collected; merged into the schema pass.
    upload_errors: Vec<ferrobase_schema::ValidationError>,
    /// The row the INSERT returned, once the execute stage wrote it.
    written: Option<Map<String, Value>>,
    /// The record the execute-stage chain carried last, used for the response
    /// when a handler stopped the chain.
    event_record: Option<Record>,
}

impl CreateState {
    /// Applies a model event's record to the storage map the SQL is built from.
    fn apply_model_record(&mut self, record: &Record) {
        record_hooks::apply_hook_record(&self.collection, &mut self.data, record);
    }

    /// Hydrates the record the current storage map represents.
    fn chain_record(&self) -> Option<Record> {
        record_hooks::submitted_record(&self.collection, &self.data)
    }

    /// PocketBase's one-off `OnModelCreate` default body.
    ///
    /// Runs inside the handler's `event.next()` (`core/db.go:262-336`): the
    /// uploads, the create rule, the `OnModelValidate` chain, the
    /// `OnModelCreateExecute` chain and the INSERT. Every failure returns to
    /// `next().await?` and the caller maps it back to the pipeline's
    /// [`ApiError`].
    async fn run_save(mut self) -> Result<ModelSaveOutcome, ApiError> {
        let app = self.app.as_ref();
        let outcome = Box::pin(apply_uploads(
            app,
            UploadContext {
                collection: &self.collection,
                record_id: &self.record_id,
                raw: &self.raw,
                data: &mut self.data,
                uploads: std::mem::take(&mut self.uploads),
                existing_files: &[],
                failure_message: "Failed to create record.",
                new_record: true,
            },
        ))
        .await?;
        let saved_files = outcome.saved;
        // Go's `recordCreate` checks the request and record data against the
        // create rule right after the form is loaded (before `created`/`updated`
        // are set) and before the record is inserted.
        if let Err(error) = Box::pin(ensure_create_rule(
            app,
            &self.collection,
            &self.data,
            self.submitted_id.as_deref(),
            self.auth.as_ref(),
            Some(&self.request_info),
        ))
        .await
        {
            cleanup_failed_create(app, &self.collection, &self.record_id, &saved_files).await;
            return Err(error);
        }
        // `RecordUpsert.Submit` validates the special password fields before the
        // record fields (create requires both `password` and `passwordConfirm`).
        let password_form_errors = auth_password_form_errors(
            &self.collection,
            &self.auth_form,
            true,
            self.superuser,
            None,
            &self.data,
            None,
        );
        if !password_form_errors.is_empty() {
            cleanup_failed_create(app, &self.collection, &self.record_id, &saved_files).await;
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "Failed to create record.",
                Value::Object(password_form_errors),
            ));
        }
        force_superuser_verified(&self.collection, &mut self.data);
        sync_create_hook_record(&mut self.hook_record, &self.data, "verified");
        populate_autodate_values(&self.collection, &mut self.data, true);
        for field in &self.collection.fields {
            if field.field_type == FieldType::Autodate {
                sync_create_hook_record(&mut self.hook_record, &self.data, &field.name);
            }
        }
        self.saved_files = saved_files;
        self.upload_errors = outcome.errors;
        self = Box::pin(run_create_validate(self)).await?;
        self = Box::pin(run_create_execute(self)).await?;
        match self.written {
            Some(row) => Ok(ModelSaveOutcome::Written(row)),
            None => Ok(ModelSaveOutcome::Skipped(
                self.event_record
                    .expect("the execute chain carries the model record"),
            )),
        }
    }
}

/// Runs PocketBase's `OnModelValidate` chain for an HTTP create.
async fn run_create_validate(state: CreateState) -> Result<CreateState, ApiError> {
    let Some(record) = state.chain_record() else {
        return Ok(state);
    };
    let app = Arc::clone(&state.app);
    let failure = record_hooks::model_chain_failure();
    let cell = Arc::new(Mutex::new(Some(state)));
    let terminal_cell = Arc::clone(&cell);
    let terminal_failure = Arc::clone(&failure);
    let run = Box::pin(record_hooks::trigger_model_validate_chain(
        app.as_ref(),
        RecordAction::Create,
        record,
        Arc::clone(&failure),
        move |event| {
            let cell = Arc::clone(&terminal_cell);
            let failure = Arc::clone(&terminal_failure);
            let snapshot = event.model.as_record().cloned();
            Box::pin(async move {
                let mut state = take_chain_state(&cell);
                if let Some(record) = snapshot.as_ref() {
                    state.apply_model_record(record);
                }
                let result = Box::pin(run_create_validation(&mut state)).await;
                // PocketBase shares the `*core.Record` between the record and
                // model events, so the repair the record validate chain made is
                // on `event.model` once the stage body returns. A handler that
                // called `next()` reads the repaired values; one that did not
                // (the default body never ran) keeps the submitted snapshot.
                if result.is_ok() {
                    record_hooks::sync_model_event_record(event, state.chain_record());
                }
                put_chain_state(&cell, state);
                store_stage_result(&failure, result)
            })
        },
    ))
    .await?;
    let mut state = take_chain_state(&cell);
    if let Some(error) = take_chain_failure(&failure) {
        cleanup_failed_create(
            state.app.as_ref(),
            &state.collection,
            &state.record_id,
            &state.saved_files,
        )
        .await;
        return Err(error);
    }
    // When the chain ran, its terminal already applied the handler's model and
    // the `OnRecordValidate` mutation to the storage map; re-applying the
    // terminal's snapshot would clobber that pass. When a handler stopped the
    // chain, the final model is all the later stages must see.
    if !run.ran_default {
        state.apply_model_record(&run.record);
    }
    state.event_record = Some(run.record);
    Ok(state)
}

/// The `OnRecordValidate` + schema validation pass of an HTTP create.
async fn run_create_validation(state: &mut CreateState) -> Result<(), ApiError> {
    let saved_files = state.saved_files.clone();
    let app = Arc::clone(&state.app);
    let collection = Arc::clone(&state.collection);
    // PocketBase's `OnModelValidate` stage: fires immediately before the
    // schema/storage validation pass. A hook error aborts before validation and
    // before the row is written (staged uploads are cleaned up first).
    if let Some(record) = record_hooks::submitted_record(&collection, &state.data)
        && record_hooks::has_validate_hook(app.as_ref())
    {
        // PocketBase's `OnRecordValidate` stage: immediately after
        // `OnModelValidate` and before the schema validation pass. The hook
        // sees the bcrypt hash; `restore_password_plaintext` below only
        // affects the schema checks. A handler mutation (for example
        // repairing a field) is applied to the values that are validated
        // and written.
        let record = record_hooks::trigger_validate(
            app.as_ref(),
            RecordAction::Create,
            &collection,
            record,
            state.actor.clone(),
            state.context.clone(),
        )
        .await?;
        record_hooks::apply_hook_record(&collection, &mut state.data, &record);
    }
    // The validate hook payload carries the bcrypt hash computed before the
    // hooks; the schema pass below still sees the plain value so Go's
    // min/max/bcrypt field errors stay readable.
    restore_password_plaintext(&mut state.data, &state.passwords);
    let mut errors = collection
        .validate_record_values(&state.data)
        .err()
        .unwrap_or_default();
    errors.extend(validate_storage_constraints(app.as_ref(), &collection, &state.data, None).await);
    if !state.upload_errors.is_empty() {
        errors = combine_upload_errors(std::mem::take(&mut state.upload_errors), Some(errors));
    }
    if !errors.is_empty() {
        cleanup_failed_create(app.as_ref(), &collection, &state.record_id, &saved_files).await;
        return Err(validation_errors(errors, "Failed to create record."));
    }
    // Apply the hash the hooks already saw; a hash error must abort before the
    // write so a plain-text password can never be persisted.
    if let Err(error) = hash_password_fields_before_write(
        &collection,
        &mut state.data,
        &state.submitted_passwords,
        &state.passwords.hashes,
        "Failed to create record.",
    ) {
        cleanup_failed_create(app.as_ref(), &collection, &state.record_id, &saved_files).await;
        return Err(error);
    }
    state.saved_files = saved_files;
    Ok(())
}

/// Runs PocketBase's `OnModelCreateExecute` chain and the INSERT inside the
/// write transaction (`core/db.go:283-336`).
async fn run_create_execute(state: CreateState) -> Result<CreateState, ApiError> {
    let app: App = state.app.as_ref().clone();
    let collection = Arc::clone(&state.collection);
    let cleanup_collection = Arc::clone(&collection);
    let fired = Arc::clone(&state.error_hooks_fired);
    let error_record = state.error_record.clone();
    let actor = state.actor.clone();
    let context = state.context.clone();
    let cell = Arc::new(Mutex::new(Some(state)));
    let transaction_cell = Arc::clone(&cell);
    let written = Box::pin(app.transaction_scoped(
        move |tx_app| {
            let cell = Arc::clone(&transaction_cell);
            let fired = Arc::clone(&fired);
            let error_record = error_record.clone();
            let actor = actor.clone();
            let context = context.clone();
            let collection = collection.clone();
            async move {
                let result: Result<(), ApiError> = async {
                    let state = take_chain_state(&cell);
                    let Some(record) = state.chain_record() else {
                        let mut state = state;
                        let inserted = insert_create_row(&mut state, tx_app.as_ref()).await;
                        put_chain_state(&cell, state);
                        return inserted;
                    };
                    put_chain_state(&cell, state);
                    let failure = record_hooks::model_chain_failure();
                    let execute_app = tx_app.as_ref().clone();
                    let run = Box::pin(record_hooks::trigger_model_execute_chain(
                        tx_app.as_ref(),
                        RecordAction::Create,
                        record,
                        Arc::clone(&failure),
                        {
                            let cell = Arc::clone(&cell);
                            let failure = Arc::clone(&failure);
                            move |event| {
                                let cell = Arc::clone(&cell);
                                let failure = Arc::clone(&failure);
                                let execute_app = execute_app.clone();
                                let snapshot = event.model.as_record().cloned();
                                Box::pin(async move {
                                    let mut state = take_chain_state(&cell);
                                    if let Some(record) = snapshot.as_ref() {
                                        state.apply_model_record(record);
                                    }
                                    let result = Box::pin(run_create_execute_stage(
                                        &mut state,
                                        &execute_app,
                                    ))
                                    .await;
                                    put_chain_state(&cell, state);
                                    store_stage_result(&failure, result)
                                })
                            }
                        },
                    ))
                    .await?;
                    if let Some(error) = take_chain_failure(&failure) {
                        return Err(error);
                    }
                    let mut state = take_chain_state(&cell);
                    // The execute terminal already applied the handler's
                    // model and the `OnRecordExecute` mutation to the storage
                    // map the SQL consumed; the success/response record is
                    // the value that write produced.
                    state.event_record = state.chain_record().or(Some(run.record));
                    put_chain_state(&cell, state);
                    Ok(())
                }
                .await;
                if let Err(error) = &result {
                    Box::pin(fire_write_error_hooks(
                        tx_app.as_ref(),
                        RecordAction::Create,
                        &collection,
                        error_record,
                        actor,
                        context,
                        error,
                    ))
                    .await;
                    fired.store(true, Ordering::SeqCst);
                }
                result
            }
        },
        |error| scoped_write_error("Failed to create record.", error),
    ))
    .await;
    let state = take_chain_state(&cell);
    match written {
        Ok(()) => Ok(state),
        Err(error) => {
            // The INSERT and the execute/record slots' error paths already
            // removed their files; this also covers a handler that aborted the
            // chain before the default ran.
            cleanup_failed_create(
                &app,
                &cleanup_collection,
                &state.record_id,
                &state.saved_files,
            )
            .await;
            Err(error)
        }
    }
}

/// The execute-stage default: the record execute slot and the INSERT.
async fn run_create_execute_stage(state: &mut CreateState, tx_app: &App) -> Result<(), ApiError> {
    if let Some(record) = state.chain_record() {
        // PocketBase's `OnRecordCreateExecute`: the last hook before the
        // INSERT. Mutations made by the handler are persisted, which is
        // PocketBase's "force a field after validation" use case.
        let record = Box::pin(record_hooks::trigger_execute(
            tx_app,
            RecordAction::Create,
            &state.collection,
            record,
            state.actor.clone(),
            state.context.clone(),
        ))
        .await?;
        state.apply_model_record(&record);
    }
    Box::pin(insert_create_row(state, tx_app)).await
}

/// The INSERT of an HTTP create (Go's `OnModelCreateExecute` terminal).
async fn insert_create_row(state: &mut CreateState, tx_app: &App) -> Result<(), ApiError> {
    let app = Arc::clone(&state.app);
    let collection = Arc::clone(&state.collection);
    let saved_files = state.saved_files.clone();
    let statement = match insert_statement(&collection, &state.data) {
        Ok(statement) => statement,
        Err(error) => {
            tracing::warn!(%error, "create record query build failed");
            cleanup_failed_create(app.as_ref(), &collection, &state.record_id, &saved_files).await;
            return Err(ApiError::internal(crate::hook_errors::GENERIC_HOOK_MESSAGE));
        }
    };
    let values = dbx_bind_values(&statement);
    let sql = statement.sql;
    // Go's `pbSuperusersRecordSaveExec` hook deletes the installer placeholder
    // as soon as a real superuser is created (`core/record_model_superusers.go`).
    let delete_installer = collection.name == "_superusers"
        && state
            .data
            .get("email")
            .and_then(Value::as_str)
            .is_some_and(|email| !ferrobase_core::is_installer_email(email));
    let installer_cleanup = if delete_installer {
        match installer_cleanup_statement() {
            Ok(statement) => Some(statement),
            Err(error) => {
                tracing::warn!(%error, "installer cleanup statement build failed");
                cleanup_failed_create(app.as_ref(), &collection, &state.record_id, &saved_files)
                    .await;
                return Err(ApiError::internal(crate::hook_errors::GENERIC_HOOK_MESSAGE));
            }
        }
    } else {
        None
    };
    let collection_for_query = Arc::clone(&collection);
    let id_for_query = state.record_id.clone();
    let result = tx_app
        .db()
        .with_write_transaction(move |conn| {
            conn.execute(&sql, params_from_iter(values.iter()))?;
            if let Some((cleanup_sql, cleanup_values)) = installer_cleanup.as_ref() {
                conn.execute(cleanup_sql, params_from_iter(cleanup_values.iter()))?;
            }
            query_one_by_id(conn, &collection_for_query, &id_for_query)
        })
        .await;
    match result {
        Ok(Some(record)) => {
            state.written = Some(record);
            Ok(())
        }
        Ok(None) => Err(ApiError::internal(crate::hook_errors::GENERIC_HOOK_MESSAGE)),
        Err(error) => {
            tracing::warn!(%error, "create record failed");
            if error.is_lock_error() {
                note_lock_contention();
            }
            cleanup_failed_create(app.as_ref(), &collection, &state.record_id, &saved_files).await;
            let unique_errors = normalize_unique_constraint_error(&error, &collection);
            let failure = if unique_errors.is_empty() {
                ApiError::bad_request("Failed to create record.")
            } else {
                validation_errors(unique_errors, "Failed to create record.")
            };
            Err(crate::hook_errors::with_driver_error(failure, &error))
        }
    }
}

/// The default work of a `POST /api/collections/{collection}/records` request.
///
/// PocketBase's `recordCreate` body (`apis/record_crud.go:300`), run as the
/// terminal element of the [`record_hooks::trigger_request_chain`] chain: parse
/// the body, apply the rule/preparation/validation steps, write the row, fire
/// the after-success/after-error slots, enrich and answer. `event` carries the
/// request-hook payload, so a handler that mutated `event.record` before
/// `e.Next()` changes the submitted values (PocketBase's `form.SetRecord(e.Record)`).
async fn create_default(
    event: &mut RecordRequestEvent,
    app: Arc<App>,
    collection: Arc<Collection>,
    body: RecordReadBody,
    auth: Option<AuthContext>,
    expand_spec: Option<String>,
    request_info: RequestInfo,
) -> Response {
    let superuser = is_superuser(auth.as_ref());
    // Go's `recordCreate` calls `e.RequestInfo()` (which binds and therefore
    // parses the request body) before the nil-rule gate and before the form is
    // loaded. A malformed body is consequently a generic 400 even for guests
    // that would otherwise receive the 403 `Only superusers ...` response.
    // A multipart form was already parsed before the hook (see
    // [`RecordReadBody`]); the other content types are parsed here.
    let (raw, mut uploads) = match body {
        RecordReadBody::Streamed(request) => match read_record_body(request, &collection).await {
            Ok(value) => value,
            Err(error) => return error.into_response(),
        },
        RecordReadBody::Parsed(raw, uploads) => (raw, uploads),
    };
    // PocketBase binds the body to `RequestInfo.Body` before the rule; mirror
    // the same snapshot on the request context so request hooks can read it.
    event.set_request_body(serde_json::to_vec(&raw).unwrap_or_default());
    if collection.create_rule.is_none() && !superuser {
        return only_superusers().into_response();
    }
    // Go's `recordCreate` binds the submitted data to `RequestInfo.Body`
    // before evaluating the create rule.
    let request_info = request_info.with_body(raw.clone());

    let mut raw = prepare_input(&collection, raw, superuser);

    // PocketBase re-binds the form to the event record before
    // submitting (`form.SetRecord(e.Record)`, `apis/record_crud.go:378`),
    // so the fields a request handler set on `event.record` before `next()`
    // are part of the values that are validated and written.
    if let Some(record) = event.record.as_ref() {
        record_hooks::apply_hook_record(&collection, &mut raw, record);
    }
    if !superuser {
        uploads.retain(|part| !is_hidden_upload(&collection, &part.field));
    }
    // Go's `recordDataFromRequest` resolves the modifiers against a blank
    // record on create (`field-` therefore removes nothing / is a no-op).
    let empty = Map::new();
    let mut data = resolve_modifiers(&collection, &empty, raw.clone());
    // Go's `Record.Load` applies `Field.PrepareValue` before validation: the
    // submitted value is coerced to the field type (JSON null included) and
    // only then validated.
    prepare_record_values(&collection, &mut data);
    // Go's `forms.RecordUpsert` reads the special auth password fields before
    // the record fields; the virtual fields stay form state while the password
    // itself is hashed now, like `PasswordField.setValue` during `Load`, so the
    // record/model hooks below see the bcrypt hash. The plain value is kept
    // aside for the schema min/max/bcrypt checks.
    let auth_form = take_auth_password_form(&collection, &mut data);
    let hash_targets = submitted_password_fields(&collection, &data);
    let passwords = hash_password_fields_for_hooks(&collection, &mut data, &hash_targets);
    // The admin UI always submits `"id": ""` for new records; Go generates
    // an id when the submitted value is missing or blank. The create rule is
    // evaluated against Go's dummy record id (`__temp_id__<random>`) when the
    // client did not submit one.
    let submitted_id = data
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    if submitted_id.is_none() {
        data.insert("id".to_owned(), json!(generate_id(&collection)));
    }
    // The auth password/tokenKey preparation goes through the same Record-aware
    // merge as the internal create: an empty creating record is the base, the
    // prepared submitted values are loaded on top of it, the auth token key is
    // initialized and the storage map below is derived from the merged record.
    // The pre-hook hash travels through the merge so the hooks see the value
    // that will be persisted.
    let AuthMergeOutcome {
        record: merged_record,
        data: merged_data,
        submitted_passwords,
        ..
    } = merge_auth_record(
        &collection,
        Record::new(Arc::clone(&collection)),
        data,
        None,
        true,
    );
    let mut data = merged_data;
    let record_id = data
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    // Go's create-rule dummy record export runs before `Submit`: a bcrypt
    // error in the plain password makes `DBExport` fail, and `recordCreate`
    // turns that plain error into a 400 with empty `data` for non-superusers
    // (superusers skip the dummy export and get the field-level detail).
    if !superuser
        && let Some(password) = passwords.plaintext.get("password").and_then(Value::as_str)
        && password.len() > ferrobase_auth::password::MAX_PASSWORD_BYTES
    {
        return ApiError::bad_request("Failed to create record.").into_response();
    }
    // PocketBase's `OnRecordCreate` stage: the submitted data has been loaded
    // and prepared (including the generated id) but the create rule and the
    // field validation have not run yet. The hook sees the merged record built
    // above and a hook error aborts before anything is uploaded or written.
    //
    // The returned record carries the handler's mutations: PocketBase gives the
    // handler the same `*core.Record` the save persists
    // (`core/record_model.go:75-90`), so the fields are written back into the
    // values that are ruled on, validated and inserted below, and the mutated
    // record is what the model slots and the after-error event see.
    let hook_actor = record_hooks::actor_from_auth(auth.as_ref());
    let hook_context = record_hooks::request_context(auth.as_ref(), Some(&request_info));
    let mut hook_record = Some(merged_record);
    if let Some(record) = hook_record.take() {
        match Box::pin(record_hooks::trigger_before(
            &app,
            RecordAction::Create,
            &collection.name,
            record,
            hook_actor.clone(),
            hook_context.clone(),
        ))
        .await
        {
            Ok(record) => {
                record_hooks::apply_hook_record(&collection, &mut data, &record);
                hook_record = Some(record);
            }
            Err(error) => return error.into_response(),
        }
    }

    // Set when the write transaction fires the after-error slots inside its
    // scope; the outer error branch then leaves them alone (fire once).
    let error_hooks_fired = Arc::new(AtomicBool::new(false));
    let error_record = hook_record.clone();
    let state = CreateState {
        app: Arc::clone(&app),
        collection: Arc::clone(&collection),
        raw,
        uploads,
        data,
        submitted_id,
        superuser,
        auth: auth.clone(),
        request_info: request_info.clone(),
        auth_form,
        passwords,
        submitted_passwords,
        record_id,
        actor: hook_actor.clone(),
        context: hook_context.clone(),
        hook_record: hook_record.clone(),
        error_record: error_record.clone(),
        error_hooks_fired: Arc::clone(&error_hooks_fired),
        saved_files: Vec::new(),
        upload_errors: Vec::new(),
        written: None,
        event_record: hook_record.clone(),
    };
    // PocketBase's `OnModelCreate` is the root chain: its terminal default is
    // the rest of the save — uploads, rule, validation, the execute slot and the
    // INSERT (`core/db.go:262-336`). A handler that returns without
    // `event.next()` writes nothing; Go's `Save` still reports success, so the
    // endpoint answers the record the model chain carries and the success slots
    // fire (`apis/record_crud.go:370-390`).
    let failure = record_hooks::model_chain_failure();
    let cell: Arc<Mutex<Option<CreateState>>> = Arc::new(Mutex::new(Some(state)));
    let outcome_slot: Arc<Mutex<Option<Result<ModelSaveOutcome, ApiError>>>> =
        Arc::new(Mutex::new(None));
    let created: Result<ModelSaveOutcome, ApiError> =
        if let Some(model_record) = hook_record.clone() {
            let terminal_cell = Arc::clone(&cell);
            let terminal_failure = Arc::clone(&failure);
            let terminal_outcome = Arc::clone(&outcome_slot);
            let run = Box::pin(record_hooks::trigger_model_write_chain(
                &app,
                RecordAction::Create,
                model_record,
                Arc::clone(&failure),
                move |event| {
                    let cell = Arc::clone(&terminal_cell);
                    let failure = Arc::clone(&terminal_failure);
                    let outcome = Arc::clone(&terminal_outcome);
                    let snapshot = event.model.as_record().cloned();
                    Box::pin(async move {
                        let mut state = take_chain_state(&cell);
                        if let Some(record) = snapshot.as_ref() {
                            state.apply_model_record(record);
                        }
                        let result = Box::pin(state.run_save()).await;
                        // PocketBase shares one `*core.Record` across the chain:
                        // publish the default's final model on the root event so a
                        // post-`next()` handler observes it.
                        if let Ok(ModelSaveOutcome::Skipped(record)) = &result {
                            event.model = ModelValue::Record(record.clone());
                        }
                        let chained = match &result {
                            Ok(_) => Ok(()),
                            Err(error) => {
                                store_chain_failure(&failure, error);
                                Err(record_hooks::api_error_to_core(error))
                            }
                        };
                        *outcome
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
                        chained
                    })
                },
            ))
            .await;
            match run {
                Err(error) => Err(error),
                Ok(run) => match take_chain_result(&outcome_slot) {
                    Some(Ok(outcome)) => Ok(outcome),
                    Some(Err(error)) => Err(error),
                    // A handler returned before `next()`: the terminal default never
                    // ran, nothing was written and `Save` reports success with the
                    // model record the event carries.
                    None => Ok(ModelSaveOutcome::Skipped(run.record)),
                },
            }
        } else {
            let state = take_chain_state(&cell);
            Box::pin(state.run_save()).await
        };

    let (mut record, success_record) = match created {
        Ok(ModelSaveOutcome::Written(row)) => {
            let mut record = row;
            record.insert("collectionId".to_owned(), json!(collection.id));
            record.insert("collectionName".to_owned(), json!(collection.name));
            // Hydrated after `expand_record` below, so the success event carries
            // the expanded relation like the pre-chain pipeline did.
            (record, None)
        }
        Ok(ModelSaveOutcome::Skipped(record)) => {
            // Go's `Save` returned the handler's `nil`: the row was not written
            // but the endpoint answers the record the model chain left.
            let mut response = record.to_api_map();
            response.insert("collectionId".to_owned(), json!(collection.id));
            response.insert("collectionName".to_owned(), json!(collection.name));
            (response, Some(record))
        }
        Err(error) => {
            // A pre-transaction failure (before/validate/rule stage) still
            // fires the slots here on the pooled app; a write failure already
            // fired them inside the transaction with the scoped app.
            if !error_hooks_fired.load(Ordering::SeqCst) {
                Box::pin(fire_write_error_hooks(
                    &app,
                    RecordAction::Create,
                    &collection,
                    error_record,
                    hook_actor,
                    hook_context,
                    &error,
                ))
                .await;
            }
            return error.into_response();
        }
    };
    if let Some(spec) = expand_spec.as_deref() {
        Box::pin(expand_record(
            &app,
            &collection,
            &mut record,
            spec,
            auth.as_ref(),
            Some(&request_info),
        ))
        .await;
    }
    Box::pin(broadcast_record(
        &app,
        &collection,
        &record,
        ferrobase_realtime::RecordAction::Create,
    ))
    .await;
    let success_record =
        success_record.or_else(|| record_hooks::stored_record(&collection, &record));
    if let Some(hook_record) = success_record {
        // PocketBase binds the record after-success proxy at priority `-99` on
        // the `OnModelAfterCreateSuccess` chain (`core/record_model.go:112`) and
        // `tools/hook/hook.go:98-100` runs handlers in ascending priority, so a
        // default-priority model handler observes the record slot first. A save
        // nested in a surrounding transaction defers both slots to its commit
        // and reports them through the error slots on rollback.
        Box::pin(fire_write_success(
            &app,
            RecordAction::Create,
            &collection,
            hook_record,
            None,
            hook_actor,
            hook_context,
        ))
        .await;
    }
    let mut record = Box::pin(crate::record_visibility::visible_record(
        &app,
        &collection,
        &record,
        auth.as_ref(),
        Some(&request_info),
    ))
    .await;
    // PocketBase's `OnRecordEnrich` stage for the create response.
    if !app.hooks().on_record_enrich.is_empty()
        && let Err(error) = Box::pin(record_hooks::trigger_enrich(
            &app,
            &collection,
            &mut record,
            record_hooks::actor_from_auth(auth.as_ref()),
            record_hooks::request_context(auth.as_ref(), Some(&request_info)),
            record_hooks::ENRICH_RECORD_ERROR,
        ))
        .await
    {
        return error.into_response();
    }
    Json(Value::Object(record)).into_response()
}

async fn update(
    State(app): State<Arc<App>>,
    collection: Arc<Collection>,
    id: String,
    request: Request,
) -> Response {
    // Go's `recordUpdate` rejects view collections before touching the body.
    if collection.is_view() {
        return ApiError::bad_request("Unsupported collection type.").into_response();
    }
    let auth = auth_context(&request);
    let expand_spec = query_param(&request, "expand");
    let (request, hook_body) = buffer_hook_body(request, &collection).await;
    let request_info = match hook_body {
        Some(body) => {
            RequestInfo::from_http(&request, REQUEST_CONTEXT_DEFAULT).with_hook_body(body)
        }
        None => RequestInfo::from_http(&request, REQUEST_CONTEXT_DEFAULT),
    };
    // PocketBase binds `e.RequestInfo()` (multipart form included) before it
    // triggers `OnRecordUpdateRequest` (`apis/record_crud.go:441`), so the
    // request snapshot the hook reads already carries the staged uploads.
    let (request_info, body) = if crate::request_body::is_multipart(&request) {
        match read_record_body(request, &collection).await {
            Ok((raw, uploads)) => (
                attach_upload_snapshot(request_info, &raw, &uploads),
                RecordReadBody::Parsed(raw, uploads),
            ),
            Err(error) => return error.into_response(),
        }
    } else {
        (request_info, RecordReadBody::Streamed(request))
    };
    // PocketBase's `OnRecordUpdateRequest` stage wraps the update pipeline
    // (`apis/record_crud.go:515`): a handler that returns without `e.Next()`
    // answers the un-written empty `200` and the row is not touched.
    let event = record_hooks::request_event(
        &app,
        &collection,
        Some(Record::with_id(Arc::clone(&collection), id.clone())),
        auth.as_ref(),
        Some(&request_info),
    );
    let default_app = Arc::clone(&app);
    record_hooks::trigger_request_chain(
        &app,
        record_hooks::RequestAction::Update,
        event,
        move |event| {
            Box::pin(async move {
                let response = update_default(
                    event,
                    UpdateDefaultContext {
                        app: default_app,
                        collection,
                        id,
                        body,
                        auth,
                        expand_spec,
                        request_info,
                    },
                )
                .await;
                event.set_response(response);
                Ok(())
            })
        },
    )
    .await
}

/// The request-scoped inputs [`update_default`] needs from the surrounding
/// `PATCH`/`PUT` record handler.
///
/// Bundled so the default stays within clippy's argument budget without an
/// allow; the field order mirrors the call site's evaluation order.
struct UpdateDefaultContext {
    app: Arc<App>,
    collection: Arc<Collection>,
    id: String,
    body: RecordReadBody,
    auth: Option<AuthContext>,
    expand_spec: Option<String>,
    request_info: RequestInfo,
}

/// The default work of a `PATCH`/`PUT /api/collections/{collection}/records/{id}`
/// request.
///
/// PocketBase's `recordUpdate` body (`apis/record_crud.go:430`), run as the
/// terminal element of the [`record_hooks::trigger_request_chain`] chain. The
/// shared [`update_record_with_rules`] pipeline keeps the model/record hooks; a
/// request handler that mutated `event.record` before `e.Next()` has those
/// fields overlaid onto the submitted patch (PocketBase's
/// `form.SetRecord(e.Record)`).
async fn update_default(event: &mut RecordRequestEvent, context: UpdateDefaultContext) -> Response {
    let UpdateDefaultContext {
        app,
        collection,
        id,
        body,
        auth,
        expand_spec,
        request_info,
    } = context;
    let superuser = is_superuser(auth.as_ref());
    // Go's `recordUpdate` resolves `e.RequestInfo()` (body parse) before the
    // nil update-rule gate, so malformed bodies win over the 403. A multipart
    // form was already parsed before the hook (see [`RecordReadBody`]).
    let (raw, uploads) = match body {
        RecordReadBody::Streamed(request) => match read_record_body(request, &collection).await {
            Ok(value) => value,
            Err(error) => return error.into_response(),
        },
        RecordReadBody::Parsed(raw, uploads) => (raw, uploads),
    };
    event.set_request_body(serde_json::to_vec(&raw).unwrap_or_default());
    if collection.update_rule.is_none() && !superuser {
        return only_superusers().into_response();
    }
    // Go's `recordUpdate` binds the submitted patch to `RequestInfo.Body`
    // before evaluating the update rule.
    let request_info = request_info.with_body(raw.clone());

    // PocketBase re-binds the form to the event record before submitting
    // (`form.SetRecord(e.Record)`, `apis/record_crud.go:520`), so fields a
    // request handler set on `event.record` before `next()` are part of the
    // patch that is validated and written.
    let mut raw = raw;
    if let Some(record) = event.record.as_ref() {
        record_hooks::apply_hook_record(&collection, &mut raw, record);
    }

    let outcome = Box::pin(update_record_with_rules_outcome(
        &app,
        UpdateContext {
            collection: collection.as_ref(),
            id: id.as_str(),
            data: raw,
            uploads,
            auth: auth.as_ref(),
            request: Some(&request_info),
            expand_spec: expand_spec.as_deref(),
            form_patch: true,
        },
    ))
    .await;

    match outcome {
        Ok(RecordWriteOutcome::Done(record)) => {
            let mut record = Box::pin(crate::record_visibility::visible_record(
                &app,
                &collection,
                &record,
                auth.as_ref(),
                Some(&request_info),
            ))
            .await;
            // PocketBase's `OnRecordEnrich` stage for the update response.
            if !app.hooks().on_record_enrich.is_empty()
                && let Err(error) = record_hooks::trigger_enrich(
                    &app,
                    &collection,
                    &mut record,
                    record_hooks::actor_from_auth(auth.as_ref()),
                    record_hooks::request_context(auth.as_ref(), Some(&request_info)),
                    record_hooks::ENRICH_RECORD_ERROR,
                )
                .await
            {
                return error.into_response();
            }
            Json(Value::Object(record)).into_response()
        }
        // A query-hook handler returned without `e.Next()`: no row was loaded
        // or written, so the request answers the un-written `200 OK`.
        Ok(RecordWriteOutcome::Skipped) => record_hooks::default_skipped_response(),
        Err(error) => error.into_response(),
    }
}

/// The outcome of a shared record pipeline whose query-hook chain decides.
///
/// PocketBase's `OnRecord{Update,Delete}Query` hooks run inside the shared
/// pipeline, before the row lookup (`apis/record_crud.go:480`/`:600`). Ferrobase
/// makes that lookup the chain's terminal element: a handler that calls
/// `event.next()` runs it, one that returns without it stops the chain before
/// anything is read. `Skipped` therefore means "the default read never ran", so
/// nothing was read, validated or written.
///
/// The HTTP defaults translate it into Go's un-written `200 OK` with an empty
/// body ([`record_hooks::default_skipped_response`]); the service-facing entry
/// points ([`update_record_with_rules`] / [`delete_record_with_rules`]) keep
/// their `Result` shape and report the normal `404` instead, because a library
/// caller has no empty response to receive.
#[derive(Debug)]
pub(crate) enum RecordWriteOutcome<T> {
    /// The pipeline ran; carries its normal result.
    Done(T),
    /// A query-hook handler stopped the chain before `next()`.
    Skipped,
}

/// Bundled inputs for the shared update pipeline
/// ([`update_record_with_rules`] / [`update_record_with_rules_outcome`]).
///
/// The HTTP default and [`crate::record_service::RecordService::save`] both
/// call the pipeline, so the struct keeps the signature within clippy's
/// argument budget without an allow. The field order mirrors the former
/// argument order, so the call site keeps its evaluation order.
pub(crate) struct UpdateContext<'a> {
    pub(crate) collection: &'a Collection,
    pub(crate) id: &'a str,
    pub(crate) data: Map<String, Value>,
    pub(crate) uploads: Vec<UploadPart>,
    pub(crate) auth: Option<&'a AuthContext>,
    pub(crate) request: Option<&'a RequestInfo>,
    pub(crate) expand_spec: Option<&'a str>,
    pub(crate) form_patch: bool,
}

/// Applies PocketBase's update pipeline to one existing record.
///
/// This is the shared core of the HTTP `PATCH
/// /api/collections/{collection}/records/{id}` handler and
/// [`crate::record_service::RecordService::save`]. It enforces the collection's
/// `updateRule` (a `nil` rule means "superusers only"), loads the existing row,
/// runs the form/preparation/validation steps and writes inside the same
/// transaction shape the HTTP handler used.
///
/// `form_patch` selects the HTTP form semantics: `prepare_input` (hidden-field
/// filtering for non-superusers) and the `field+`/`+field`/`field-` modifier
/// resolution against the existing row. The record service passes `false`
/// because a [`ferrobase_record::Record`] already holds prepared values and no
/// form keys.
///
/// The returned map is the stored row (plus `collectionId`/`collectionName`),
/// already expanded and broadcast, but **before** the per-viewer visibility
/// pass; the HTTP handler applies
/// [`crate::record_visibility::visible_record`] to keep the wire output
/// unchanged.
///
/// The `on_record_update*` hooks fire here (see [`crate::record_hooks`]): the
/// before slot after the query hook loaded the row (a missing/denied row keeps
/// the normal `404`) and after the submitted patch was loaded onto a copy of
/// that row (`form.Load` in PocketBase), so `event.record` is the merged record,
/// its `original()` is the old row and the fields the handler sets join the
/// values the validation and UPDATE are built from; the
/// success slot after the row is broadcast, and the error slot on every later
/// failure. Both HTTP and [`crate::record_service::RecordService`] callers get
/// the same trigger points and never fire twice.
///
/// A handler that stops the `on_record_update_query` chain before `next()`
/// skips the row lookup; this service-facing wrapper reports the normal `404`
/// (see [`RecordWriteOutcome`]), while the HTTP default uses
/// [`update_record_with_rules_outcome`] and answers the un-written `200 OK`.
pub(crate) async fn update_record_with_rules(
    app: &App,
    context: UpdateContext<'_>,
) -> Result<Map<String, Value>, ApiError> {
    match update_record_with_rules_outcome(app, context).await? {
        RecordWriteOutcome::Done(record) => Ok(record),
        RecordWriteOutcome::Skipped => Err(ApiError::not_found_row()),
    }
}

/// [`update_record_with_rules`] with the chain-stop outcome kept visible.
///
/// The HTTP default uses this entry so a handler that returns without
/// `on_record_update_query`'s `next()` can answer Go's un-written `200 OK`
/// instead of a `404`.
pub(crate) async fn update_record_with_rules_outcome(
    app: &App,
    context: UpdateContext<'_>,
) -> Result<RecordWriteOutcome<Map<String, Value>>, ApiError> {
    let UpdateContext {
        collection,
        id,
        data,
        mut uploads,
        auth,
        request,
        expand_spec,
        form_patch,
    } = context;
    let superuser = is_superuser(auth);
    // `nil` means "superusers only" (Go's priority-0 record update gate). The
    // HTTP handler already rejected this case before parsing the body; the
    // check stays here so the record service enforces the same rule.
    if collection.update_rule.is_none() && !superuser {
        return Err(only_superusers());
    }

    // PocketBase's `RecordUpsert.Load` reads the special auth form fields and
    // hashes every submitted password value before `Save` fires the hooks, so
    // the record-before payload below already carries the bcrypt hash. The
    // plain values stay in [`PasswordHashes`] for the form/schema checks.
    let mut data = data;
    let auth_form = take_auth_password_form(collection, &mut data);
    let hash_targets = submitted_password_fields(collection, &data);
    let passwords = hash_password_fields_for_hooks(collection, &mut data, &hash_targets);

    // PocketBase's `OnRecordUpdate` stage fires inside the model save, after
    // `FindRecordById` `form.Load(data)` merged the submitted patch into the
    // loaded row (`apis/record_crud.go:453-490`,
    // `forms/record_upsert.go:89`) and before validation. The trigger therefore
    // lives below, right after the shared update pipeline loaded the old row and
    // prepared the patch: the handler sees the merged record (unsubmitted fields
    // keep their stored values) and `Record::original()` is the old row, exactly
    // like Go's `e.Record.Original()`. A missing/denied row keeps PocketBase's
    // normal `404` and fires no before slot.
    //
    // The returned record carries the handler's mutations: PocketBase hands the
    // handler the same `*core.Record` the save persists
    // (`core/record_model.go:75-90`), so the fields are written back into the
    // values the write is built from and the mutated record is what the model
    // slots and the after-error event see.
    let hook_actor = record_hooks::actor_from_auth(auth);
    let hook_context = record_hooks::request_context(auth, request);
    let mut hook_record: Option<Record> = None;
    // Hoisted out of the async block so the after-success match below can hand
    // the pre-write row to `trigger_success` (PocketBase's `Original()`).
    let mut success_original: Option<Map<String, Value>> = None;

    // Set when the write transaction fires the after-error slots inside its
    // scope; the outer error branch then leaves them alone (fire once).
    let error_hooks_fired = Arc::new(AtomicBool::new(false));
    let updated: Result<RecordWriteOutcome<Map<String, Value>>, ApiError> = async {
        // PocketBase's `OnRecordUpdateQuery` stage: the row lookup is about to run.
        // The trigger lives in this shared pipeline, so the HTTP handler and
        // `RecordService::save` share it (the service path has no request and
        // uses the default context). The handler gets the real `SelectQuery`
        // (id predicate + update rule + LIMIT 1) and its field resolver; the
        // update rule is AND-ed into that query exactly like PocketBase's
        // `FindRecordById` `ruleFunc` (`apis/record_crud.go:457-479`), so a
        // handler cannot escape it by mutating the handle. The later
        // `record_satisfies_rule` check stays as the second gate. A handler
        // condition that matches no row follows `recordFetchError` and is
        // reported as the normal 404.
        //
        // The point read is the chain's terminal element
        // (`point_read_with_query_hook`): `next()` executes it with the query
        // the handler left; a handler that returns without `next()` stops the
        // chain before anything is read, so the whole update is skipped.
        let existing_record = if app.hooks().on_record_update_query.is_empty() {
            let statement = record_select_statement_with_condition(
                collection, id, None, None, None,
            )
            .map_err(|error| {
                tracing::warn!(%error, "load record query build failed");
                ApiError::internal("Something went wrong while processing your request.")
            })?;
            let collection_for_query = Arc::new(collection.clone());
            let existing = app
                .db()
                .with_conn_retry(move |conn| {
                    query_one(
                        conn,
                        &statement.sql,
                        &dbx_bind_values(&statement),
                        &collection_for_query,
                    )
                })
                .await;
            match existing {
                Ok(Some(record)) => record,
                Ok(None) => return Err(ApiError::not_found_row()),
                Err(error) => {
                    tracing::warn!(%error, "load record failed");
                    return Err(record_fetch_db_error(error));
                }
            }
        } else {
            let collections = app.collections();
            let (rule_sql, rule_params) = if superuser {
                (String::new(), Vec::new())
            } else {
                match rule_clause(
                    collection,
                    collections.as_slice(),
                    collection.update_rule.as_deref(),
                    auth,
                    request,
                ) {
                    Ok(clause) => clause,
                    Err(error) => return Err(ApiError::bad_request(error)),
                }
            };
            let rule = Some((rule_sql.as_str(), rule_params.as_slice()));
            match point_read_with_query_hook(
                app,
                &Arc::new(collection.clone()),
                id,
                rule,
                record_hooks::QueryAction::Update,
                auth,
                request,
            )
            .await?
            {
                None => return Ok(RecordWriteOutcome::Skipped),
                Some(Some(record)) => record,
                Some(None) => return Err(ApiError::not_found_row()),
            }
        };
        // The hydrated row is kept as the merge base for the auth preparation
        // below; its API map stays the view the rules/modifiers and the file
        // bookkeeping work on, and the SQL/response boundary stays a map.
        let existing = existing_record.to_api_map();
        // The success event's `Original()` view: the row exactly as loaded,
        // before the patch (and any before-hook mutation) is applied.
        success_original =
            (!app.hooks().on_record_update_success.is_empty()).then(|| existing.clone());

        if !superuser
            && let Some(rule) = collection
                .update_rule
                .as_deref()
                .filter(|rule| !rule.is_empty())
        {
            match record_satisfies_rule(app, collection, id, rule, auth, request).await {
                Ok(true) => {}
                Ok(false) => return Err(ApiError::not_found()),
                Err(error) => return Err(ApiError::bad_request(error)),
            }
        }

        let (raw, mut patch) = if form_patch {
            let raw = prepare_input(collection, data, superuser);
            if !superuser {
                uploads.retain(|part| !is_hidden_upload(collection, &part.field));
            }
            // Go resolves the `field+`/`+field`/`field-` form modifiers against
            // the already loaded record before the patch is applied.
            let patch = resolve_modifiers(collection, &existing, raw.clone());
            (raw, patch)
        } else {
            (data.clone(), data)
        };
        prepare_record_values(collection, &mut patch);

        let original_record = existing.clone();
        let submitted_id = patch.get("id").cloned();
        let existing_files = record_file_names(collection, &existing);

        // PocketBase's `form.Load(data)`: `OnRecordUpdate` observes the stored
        // row with the submitted patch applied. Cloning the loaded row keeps its
        // original snapshot, so `event.record.original()` is the old row exactly
        // like Go's `e.Record.Original()` and fields the patch does not mention
        // keep their stored values instead of the empty placeholders a
        // patch-only record exposed before.
        hook_record = record_hooks::merged_update_record(collection, &existing_record, &patch);
        if let Some(record) = hook_record.clone() {
            match Box::pin(record_hooks::trigger_before(
                app,
                RecordAction::Update,
                &collection.name,
                record,
                hook_actor.clone(),
                hook_context.clone(),
            ))
            .await
            {
                Ok(record) => {
                    // A before handler gets the very record the save persists
                    // (`core/record_model.go:75-90`), so fold its `Set(...)`
                    // back into the patch that is loaded onto the stored row
                    // below and reaches validation and the UPDATE. Only the
                    // handler's delta is applied: the event record already
                    // carries every stored field, and copying those back would
                    // make them look submitted (a password-type column would be
                    // re-hashed even though the client omitted it).
                    let base = hook_record
                        .as_ref()
                        .expect("update before record is the event base");
                    record_hooks::apply_hook_record_changes(collection, &mut patch, base, &record);
                    hook_record = Some(record);
                }
                Err(error) => {
                    // `trigger_before` already fired the record/model error
                    // slots with the handler-mutated event record; the outer
                    // error branch must not fire them a second time. The flag
                    // mirrors the write-transaction case below.
                    error_hooks_fired.store(true, Ordering::SeqCst);
                    return Err(error);
                }
            }
        }
        // PocketBase's `OnModelUpdate` is the root chain: its terminal default is
        // the rest of the save (`core/db.go:262-336`) — the auth merge, the create
        // rule, the `OnModelValidate` chain, the `OnModelUpdateExecute` chain and
        // the UPDATE. A handler that returns without `event.next()` writes nothing
        // and Go's `Save` still reports success, so the pipeline answers the record
        // the model chain carries.
        let model_failure = record_hooks::model_chain_failure();
        let model_snapshot: Arc<Mutex<Option<Record>>> = Arc::new(Mutex::new(None));
        let update_outcome: ChainResultSlot<RecordWriteOutcome<Map<String, Value>>> =
            Arc::new(Mutex::new(None));
        let body_app: App = app.clone();
        let body_collection = collection.clone();
        let body_id = id.to_owned();
        let body_auth = auth.cloned();
        let body_request = request.cloned();
        let body_expand_spec = expand_spec.map(str::to_owned);
        let body_actor = hook_actor.clone();
        let body_context = hook_context.clone();
        let body_existing_record = existing_record;
        let body_original_record = original_record;
        let body_patch = patch;
        let body_raw = raw;
        let body_uploads = uploads;
        let body_existing_files = existing_files;
        let body_submitted_id = submitted_id;
        let body_auth_form = auth_form;
        let body_passwords = passwords;
        let body_superuser = superuser;
        let body_hook_record = hook_record.clone();
        let body_hook_base = hook_record.clone();
        let body_fired = Arc::clone(&error_hooks_fired);
        let body_snapshot = Arc::clone(&model_snapshot);
        let update_body: BoxedApiFuture<RecordWriteOutcome<Map<String, Value>>> =
            Box::pin(async move {
                let app = &body_app;
                let collection = &body_collection;
                let id = body_id.as_str();
                let auth = body_auth.as_ref();
                let request = body_request.as_ref();
                let expand_spec = body_expand_spec.as_deref();
                let hook_actor = body_actor;
                let hook_context = body_context;
                let hook_record = body_hook_record;
                let error_hooks_fired = body_fired;
                let superuser = body_superuser;
                let existing_record = body_existing_record;
                let original_record = body_original_record;
                let mut patch = body_patch;
                let raw = body_raw;
                let uploads = body_uploads;
                let existing_files = body_existing_files;
                let submitted_id = body_submitted_id;
                let auth_form = body_auth_form;
                let passwords = body_passwords;
                // PocketBase hands `OnModelUpdate` the record `OnRecordUpdate` left, and
                // every later slot the same record; a handler's `Set(...)` before
                // `next()` reaches the patch this body loads onto the stored row. Only
                // the delta is applied: the event record already carries every stored
                // field, and copying those back would make them look submitted.
                if let Some(record) = body_snapshot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                    && let Some(base) = body_hook_base.as_ref()
                {
                    record_hooks::apply_hook_record_changes(collection, &mut patch, base, &record);
                }
                // `query_one` hides the auth `password`/`tokenKey` columns; load them
                // before the merge so Go's loaded-model values survive the
                // partial-update validation pass (the submitted values still win).
                let raw_auth =
                    if collection.collection_type == ferrobase_schema::CollectionType::Auth {
                        load_raw_auth_columns(app, collection, id)
                            .await
                            .ok()
                            .flatten()
                    } else {
                        None
                    };
                // The auth password/tokenKey preparation goes through the same
                // Record-aware merge as the internal update: the hydrated row is the
                // base, the prepared patch (already carrying the pre-hook bcrypt hash)
                // is loaded on top of it, the stored hidden columns are restored and
                // the storage map below is derived from the merged record. The plain
                // values are only restored for the schema min/max/bcrypt checks below.
                let AuthMergeOutcome {
                    data: mut merged,
                    raw_auth,
                    submitted_passwords,
                    previous_email,
                    ..
                } = merge_auth_record(collection, existing_record, patch, raw_auth, false);
                let existing_email = previous_email;
                populate_autodate_values(collection, &mut merged, false);

                // `RecordUpsert.Submit` validates the special password fields before the
                // record fields. `oldPassword` is only required for a self-service change:
                // superusers and records satisfying `manageRule` may set it directly.
                let has_manage_access = superuser
                    || Box::pin(auth_has_manage_access(app, collection, id, auth, request)).await;
                let password_form_errors = auth_password_form_errors(
                    collection,
                    &auth_form,
                    false,
                    has_manage_access,
                    raw_auth.as_ref().map(|raw| raw.password.as_str()),
                    &merged,
                    Some(&original_record),
                );
                if !password_form_errors.is_empty() {
                    return Err(ApiError::new(
                        StatusCode::BAD_REQUEST,
                        "Failed to update record.",
                        Value::Object(password_form_errors),
                    ));
                }

                let outcome = Box::pin(apply_uploads(
                    app,
                    UploadContext {
                        collection,
                        record_id: id,
                        raw: &raw,
                        data: &mut merged,
                        uploads,
                        existing_files: existing_files.as_slice(),
                        failure_message: "Failed to update record.",
                        new_record: false,
                    },
                ))
                .await?;
                let saved_files = outcome.saved;

                // PocketBase's `OnModelUpdate` terminal default owns the rest of
                // the save (`core/db.go:262-336`): the `OnModelValidate` chain —
                // whose own terminal default is the record/schema validation
                // pass — then the `OnModelUpdateExecute` chain, whose terminal
                // default is the UPDATE. Both stage bodies run inside
                // `event.next()`, so a handler observes the completed stage and
                // receives its error from `next().await?`.
                let stage = Arc::new(UpdateStageContext {
                    collection: Arc::new(collection.clone()),
                    id: id.to_owned(),
                    actor: hook_actor.clone(),
                    context: hook_context.clone(),
                    auth_form,
                    passwords,
                    submitted_passwords,
                    submitted_id,
                    existing_email,
                    upload_errors: outcome.errors,
                    raw_auth,
                });
                let state_cell: Arc<Mutex<Option<UpdateWriteState>>> =
                    Arc::new(Mutex::new(Some(UpdateWriteState {
                        merged,
                        saved_files,
                        token_key_rotated: false,
                        written: None,
                    })));
                // PocketBase's `OnModelValidate` chain.
                let validate_record = state_cell
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                    .and_then(|state| state.chain_record(collection));
                if let Some(record) = validate_record {
                    let validate_failure = record_hooks::model_chain_failure();
                    let cell = Arc::clone(&state_cell);
                    let terminal_failure = Arc::clone(&validate_failure);
                    let terminal_stage = Arc::clone(&stage);
                    let terminal_app = app.clone();
                    let run = Box::pin(record_hooks::trigger_model_validate_chain(
                        app,
                        RecordAction::Update,
                        record,
                        Arc::clone(&validate_failure),
                        move |event| {
                            let cell = Arc::clone(&cell);
                            let failure = Arc::clone(&terminal_failure);
                            let stage = Arc::clone(&terminal_stage);
                            let app = terminal_app.clone();
                            let snapshot = event.model.as_record().cloned();
                            Box::pin(async move {
                                let mut state = take_chain_state(&cell);
                                if let Some(record) = snapshot.as_ref() {
                                    state.apply_model_record(stage.collection.as_ref(), record);
                                }
                                let result =
                                    Box::pin(run_update_validation(&app, &stage, &mut state)).await;
                                // PocketBase shares the record with the model
                                // event: after the validate stage the handler's
                                // post-`next()` read sees the record-validate
                                // repair (a read before `next()` still sees the
                                // submitted snapshot).
                                if result.is_ok() {
                                    record_hooks::sync_model_event_record(
                                        event,
                                        state.chain_record(stage.collection.as_ref()),
                                    );
                                }
                                put_chain_state(&cell, state);
                                store_stage_result(&failure, result)
                            })
                        },
                    ))
                    .await;
                    let run = match run {
                        Ok(run) => run,
                        Err(error) => {
                            // A handler aborted before the default ran: the
                            // staged files were never cleaned up by a stage.
                            let state = take_chain_state(&state_cell);
                            cleanup_uploads(app, collection, id, &state.saved_files).await;
                            return Err(error);
                        }
                    };
                    // When the terminal ran, it already wrote the
                    // `OnRecordValidate` mutation into the storage map
                    // (`run_update_validation`), and the model event still
                    // carries the pre-validate snapshot: re-applying it here
                    // would undo a handler's repair before the UPDATE. Only a
                    // stopped chain needs the model record applied, exactly
                    // like the create path. A post-`next()` model mutation is
                    // deliberately not applied: in PocketBase `e.Next()` already
                    // ran the UPDATE (`core/db.go:375-385`), so it cannot reach
                    // the row.
                    if !run.ran_default {
                        let mut state = take_chain_state(&state_cell);
                        state.apply_model_record(collection, &run.record);
                        put_chain_state(&state_cell, state);
                    }
                }
                // The `OnModelUpdateExecute` chain and the UPDATE run inside one
                // transaction through a transaction-bound app view
                // (PocketBase's `e.App = txApp`), so a handler's `app.db()` writes
                // commit/roll back with this update. The post-commit work (file
                // cleanup, client detach, expand, broadcast) stays outside.
                let collection_for_tx = Arc::new(collection.clone());
                let id_for_tx = id.to_owned();
                let error_record = hook_record.clone();
                let fired_for_tx = Arc::clone(&error_hooks_fired);
                let state_for_tx = Arc::clone(&state_cell);
                let stage_for_tx = Arc::clone(&stage);
                let written = Box::pin(app.transaction_scoped(
                    move |tx_app| {
                        let collection = Arc::clone(&collection_for_tx);
                        let id = id_for_tx.clone();
                        let error_record = error_record.clone();
                        let fired = Arc::clone(&fired_for_tx);
                        let state_cell = Arc::clone(&state_for_tx);
                        let stage = Arc::clone(&stage_for_tx);
                        async move {
                            let result: Result<(), ApiError> = async {
                                let execute_record = state_cell
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .as_ref()
                                    .and_then(|state| state.chain_record(&collection));
                                let Some(record) = execute_record else {
                                    let mut state = take_chain_state(&state_cell);
                                    let result = Box::pin(run_update_execute(
                                        tx_app.as_ref(),
                                        &stage,
                                        &mut state,
                                    ))
                                    .await;
                                    put_chain_state(&state_cell, state);
                                    return result;
                                };
                                let execute_failure = record_hooks::model_chain_failure();
                                let cell = Arc::clone(&state_cell);
                                let terminal_failure = Arc::clone(&execute_failure);
                                let terminal_stage = Arc::clone(&stage);
                                let terminal_app = tx_app.as_ref().clone();
                                let run = Box::pin(record_hooks::trigger_model_execute_chain(
                                    tx_app.as_ref(),
                                    RecordAction::Update,
                                    record,
                                    Arc::clone(&execute_failure),
                                    move |event| {
                                        let cell = Arc::clone(&cell);
                                        let failure = Arc::clone(&terminal_failure);
                                        let stage = Arc::clone(&terminal_stage);
                                        let app = terminal_app.clone();
                                        let snapshot = event.model.as_record().cloned();
                                        Box::pin(async move {
                                            let mut state = take_chain_state(&cell);
                                            if let Some(record) = snapshot.as_ref() {
                                                state.apply_model_record(
                                                    stage.collection.as_ref(),
                                                    record,
                                                );
                                            }
                                            let result = Box::pin(run_update_execute(
                                                &app, &stage, &mut state,
                                            ))
                                            .await;
                                            put_chain_state(&cell, state);
                                            store_stage_result(&failure, result)
                                        })
                                    },
                                ))
                                .await;
                                let run = match run {
                                    Ok(run) => run,
                                    Err(error) => {
                                        let state = take_chain_state(&state_cell);
                                        cleanup_uploads(
                                            tx_app.as_ref(),
                                            &collection,
                                            &id,
                                            &state.saved_files,
                                        )
                                        .await;
                                        return Err(error);
                                    }
                                };
                                // PocketBase shares the record with the later
                                // slots; a post-`next()` mutation is applied
                                // but cannot change a statement that already
                                // ran.
                                let mut state = take_chain_state(&state_cell);
                                state.apply_model_record(&collection, &run.record);
                                if !run.ran_default {
                                    // A handler stopped the chain before the
                                    // UPDATE: answer the model record, write
                                    // nothing.
                                    let mut response = run.record.to_api_map();
                                    response
                                        .insert("collectionId".to_owned(), json!(collection.id));
                                    response.insert(
                                        "collectionName".to_owned(),
                                        json!(collection.name),
                                    );
                                    state.written = Some(response);
                                }
                                put_chain_state(&state_cell, state);
                                Ok(())
                            }
                            .await;
                            if let Err(error) = &result {
                                Box::pin(fire_write_error_hooks(
                                    tx_app.as_ref(),
                                    RecordAction::Update,
                                    &collection,
                                    error_record,
                                    stage.actor.clone(),
                                    stage.context.clone(),
                                    error,
                                ))
                                .await;
                                fired.store(true, Ordering::SeqCst);
                            }
                            result
                        }
                    },
                    |error| scoped_write_error("Failed to update record.", error),
                ))
                .await;

                match written {
                    Ok(()) => {
                        let mut state = take_chain_state(&state_cell);
                        let mut record = match state.written.take() {
                            Some(record) => record,
                            None => {
                                return Err(ApiError::internal(
                                    "Something went wrong while processing your request.",
                                ));
                            }
                        };
                        record.insert("collectionId".to_owned(), json!(collection.id));
                        record.insert("collectionName".to_owned(), json!(collection.name));
                        Box::pin(cleanup_replaced_files(
                            app,
                            collection,
                            id,
                            &existing_files,
                            &record,
                        ))
                        .await;
                        // Go's `OnModelAfterUpdateSuccess` auth hook runs before the
                        // broadcast hook: a rotated token key detaches the record's live
                        // clients, so they no longer receive auth-gated events.
                        if state.token_key_rotated {
                            unset_clients_auth_for_record(app, collection, id);
                        }
                        if let Some(spec) = expand_spec {
                            expand_record(app, collection, &mut record, spec, auth, request).await;
                        }
                        Box::pin(broadcast_record(
                            app,
                            collection,
                            &record,
                            ferrobase_realtime::RecordAction::Update,
                        ))
                        .await;
                        Ok(RecordWriteOutcome::Done(record))
                    }
                    Err(error) => Err(error),
                }
            });
        let update_body_cell = Arc::new(Mutex::new(Some(update_body)));
        let updated: Result<RecordWriteOutcome<Map<String, Value>>, ApiError> =
            if let Some(record) = hook_record.clone() {
                let terminal_body = Arc::clone(&update_body_cell);
                let terminal_outcome = Arc::clone(&update_outcome);
                let terminal_failure = Arc::clone(&model_failure);
                let terminal_snapshot = Arc::clone(&model_snapshot);
                let run = record_hooks::trigger_model_write_chain(
                    app,
                    RecordAction::Update,
                    record,
                    Arc::clone(&model_failure),
                    move |event| {
                        let body = Arc::clone(&terminal_body);
                        let outcome = Arc::clone(&terminal_outcome);
                        let failure = Arc::clone(&terminal_failure);
                        let snapshot = Arc::clone(&terminal_snapshot);
                        let model_record = event.model.as_record().cloned();
                        Box::pin(async move {
                            *snapshot
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) = model_record;
                            let body = body
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .take()
                                .expect("the update body runs once");
                            let result = body.await;
                            let chained = match &result {
                                Ok(_) => Ok(()),
                                Err(error) => {
                                    store_chain_failure(&failure, error);
                                    Err(record_hooks::api_error_to_core(error))
                                }
                            };
                            *outcome
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
                            chained
                        })
                    },
                )
                .await;
                match run {
                    Err(error) => Err(error),
                    Ok(run) => match take_chain_result(&update_outcome) {
                        Some(result) => result,
                        None => {
                            // Go's `Save` returned the handler's `nil`: no row was
                            // written, the endpoint answers the model record.
                            let mut response = run.record.to_api_map();
                            response.insert("collectionId".to_owned(), json!(collection.id));
                            response.insert("collectionName".to_owned(), json!(collection.name));
                            if let Some(spec) = expand_spec {
                                expand_record(app, collection, &mut response, spec, auth, request)
                                    .await;
                            }
                            broadcast_record(
                                app,
                                collection,
                                &response,
                                ferrobase_realtime::RecordAction::Update,
                            )
                            .await;
                            Ok(RecordWriteOutcome::Done(response))
                        }
                    },
                }
            } else {
                let body = update_body_cell
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                    .expect("the update body runs once");
                body.await
            };
        updated
    }
    .await;

    match updated {
        Ok(RecordWriteOutcome::Done(record)) => {
            if let Some(hook_record) = record_hooks::stored_record(collection, &record) {
                // Record success first, then the model after-success slot: the
                // record proxy sits at priority `-99` on the model chain
                // (`core/record_model.go:184`, `tools/hook/hook.go:98-100`). A
                // nested save defers both slots to the outer commit.
                fire_write_success(
                    app,
                    RecordAction::Update,
                    collection,
                    hook_record,
                    success_original,
                    hook_actor,
                    hook_context,
                )
                .await;
            }
            Ok(RecordWriteOutcome::Done(record))
        }
        // The query-hook chain stopped before the default read: nothing was
        // read, validated or written, so no success/error slot fires.
        Ok(RecordWriteOutcome::Skipped) => Ok(RecordWriteOutcome::Skipped),
        Err(error) => {
            // A pre-transaction failure (model before/validate, rule, lookup)
            // still fires the slots here on the pooled app; a write failure
            // already fired them inside the transaction with the scoped app.
            if !error_hooks_fired.load(Ordering::SeqCst) {
                fire_write_error_hooks(
                    app,
                    RecordAction::Update,
                    collection,
                    hook_record.take(),
                    hook_actor,
                    hook_context,
                    &error,
                )
                .await;
            }
            Err(error)
        }
    }
}

/// Mirrors one value the create pipeline fills into the storage map after the
/// `on_record_create` slot into the already-hydrated hook [`Record`].
///
/// The values covered are the forced `_superusers` `verified` flag, the
/// autodate fields and the hashed password fields. A field missing from the map
/// is a no-op, so callers can sync unconditionally.
fn sync_create_hook_record(record: &mut Option<Record>, data: &Map<String, Value>, field: &str) {
    let Some((record, value)) = record.as_mut().zip(data.get(field)) else {
        return;
    };
    record.set(field, value.clone());
}

/// What one record save's model-lifecycle chain produced.
///
/// PocketBase's `App.Save` returns the handler's own `nil` when a model
/// lifecycle handler stops the chain without `next()` (`core/db.go:262-336`):
/// the row is not written but the operation still reports success.
pub(crate) enum ModelSaveOutcome {
    /// The chain's terminal default ran; carries the row it wrote.
    Written(Map<String, Value>),
    /// A handler returned without `event.next()`: nothing was written and the
    /// event record carries the handler's view of the model.
    Skipped(Record),
}

/// A one-shot slot a model chain's terminal default stores its result in.
type ChainResultSlot<T> = Arc<Mutex<Option<Result<T, ApiError>>>>;

/// The boxed future a model chain default awaits (its output is the pipeline
/// value the terminal stores).
type BoxedApiFuture<T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, ApiError>> + Send>>;

/// Takes a chain terminal's state out of its one-shot slot.
///
/// A PocketBase chain terminal must be `'static`, so the state the default body
/// owns lives on an `Arc<Mutex<Option<_>>>` while the chain runs. `event.next()`
/// is one-shot, so a terminal runs at most once.
fn take_chain_state<T>(slot: &Arc<Mutex<Option<T>>>) -> T {
    slot.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
        .expect("a chain terminal runs once")
}

/// Puts a chain terminal's state back after its stage ran.
fn put_chain_state<T>(slot: &Arc<Mutex<Option<T>>>, state: T) {
    *slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(state);
}

/// Takes the result a chain terminal stored for its caller.
fn take_chain_result<T>(slot: &Arc<Mutex<Option<T>>>) -> Option<T> {
    slot.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

/// Takes the failure a chain terminal stored on the shared [`ModelChainFailure`].
fn take_chain_failure(failure: &record_hooks::ModelChainFailure) -> Option<ApiError> {
    take_chain_result(failure)
}

/// The mutable state PocketBase's `OnModelUpdate` default body owns.
///
/// The root chain's terminal default runs the validate and execute chains, and
/// those chains' terminals must be `'static`, so the storage map and the staged
/// uploads travel through a one-shot slot while the chain runs. PocketBase
/// shares one `*core.Record` across every slot, so each stage applies the model
/// it observed back to the map the SQL is built from.
struct UpdateWriteState {
    /// The values the UPDATE is built from (and the record the stages hydrate).
    merged: Map<String, Value>,
    /// Files staged by the upload pass; cleaned up on later failures.
    saved_files: Vec<(String, String)>,
    /// Whether the stored token key was replaced (password/email change or an
    /// execute handler's explicit change); drives the post-commit client detach.
    token_key_rotated: bool,
    /// The stored row (or the model record when the execute chain was stopped
    /// before the UPDATE), set by the execute stage.
    written: Option<Map<String, Value>>,
}

impl UpdateWriteState {
    /// Applies a model event's record to the storage map the SQL is built from.
    fn apply_model_record(&mut self, collection: &Collection, record: &Record) {
        record_hooks::apply_hook_record(collection, &mut self.merged, record);
    }

    /// Hydrates the record the current storage map represents.
    fn chain_record(&self, collection: &Collection) -> Option<Record> {
        record_hooks::submitted_record(collection, &self.merged)
    }
}

/// The immutable inputs the update pipeline's nested stage defaults own.
///
/// Bundled so the chain terminals stay `'static` and the stage functions keep a
/// readable argument list: the values are the ones the previous inline body
/// captured before the validate/execute stages ran.
struct UpdateStageContext {
    collection: Arc<Collection>,
    id: String,
    actor: Option<Actor>,
    context: RequestContext,
    auth_form: AuthPasswordForm,
    passwords: PasswordHashes,
    submitted_passwords: std::collections::BTreeSet<String>,
    submitted_id: Option<Value>,
    existing_email: Option<String>,
    /// Upload-pass field errors, merged into the schema pass.
    upload_errors: Vec<ferrobase_schema::ValidationError>,
    /// The stored hidden auth columns, used for the save-hook token rotation.
    raw_auth: Option<RawAuthColumns>,
}

/// Runs the update `OnModelValidate` default body.
///
/// PocketBase's `OnModelValidate` terminal default is the record validate proxy
/// (the per-field `ValidateValue` pass) and `RecordUpsert.Submit`'s schema
/// validation, followed by the save-hook password hashing
/// (`core/db.go:252-336`, `core/record_model.go:1414-1434`). Running it inside
/// `event.next()` means a post-`next()` handler observes the completed
/// validation and its error reaches `next().await?`; the token-key rotation
/// belongs to the execute stage (`onRecordSaveExecute`, priority 99).
async fn run_update_validation(
    app: &App,
    stage: &UpdateStageContext,
    state: &mut UpdateWriteState,
) -> Result<(), ApiError> {
    let collection = stage.collection.as_ref();
    let id = stage.id.as_str();
    // PocketBase's `OnRecordValidate` stage: immediately after `OnModelValidate`
    // and before the schema validation pass. The hook sees the bcrypt hash;
    // `restore_password_plaintext` below only affects the schema checks. A
    // handler mutation is applied to the values that are validated and written.
    if let Some(record) = state.chain_record(collection) {
        let record = match record_hooks::trigger_validate(
            app,
            RecordAction::Update,
            collection,
            record,
            stage.actor.clone(),
            stage.context.clone(),
        )
        .await
        {
            Ok(record) => record,
            Err(error) => {
                cleanup_uploads(app, collection, id, &state.saved_files).await;
                return Err(error);
            }
        };
        state.apply_model_record(collection, &record);
    }
    // The validate hook payload carries the bcrypt hash computed before the
    // hooks; the schema pass below still sees the plain value so Go's
    // min/max/bcrypt field errors stay readable.
    restore_password_plaintext(&mut state.merged, &stage.passwords);
    let mut schema_errors = collection.validate_record_values(&state.merged).err();
    // Go's `TextField.ValidateValue` rejects any PK change on an existing record
    // (`validation_pk_change`), including an empty/numeric/`null` id
    // (`PrepareValue` casts the raw value to string first).
    if let Some(submitted_id) = stage.submitted_id.as_ref()
        && cast_to_string(submitted_id) != id
    {
        let error = ferrobase_schema::ValidationError::new(
            "validation_pk_change",
            "The record primary key cannot be changed.",
        )
        .at("id");
        schema_errors.get_or_insert_with(Vec::new).insert(0, error);
    }
    let mut errors = schema_errors.unwrap_or_default();
    errors.extend(validate_storage_constraints(app, collection, &state.merged, Some(id)).await);
    if !stage.upload_errors.is_empty() {
        errors = combine_upload_errors(stage.upload_errors.clone(), Some(errors));
    }
    if !errors.is_empty() {
        cleanup_uploads(app, collection, id, &state.saved_files).await;
        return Err(validation_errors(errors, "Failed to update record."));
    }
    if let Err(error) = hash_password_fields_before_write(
        collection,
        &mut state.merged,
        &stage.submitted_passwords,
        &stage.passwords.hashes,
        "Failed to update record.",
    ) {
        cleanup_uploads(app, collection, id, &state.saved_files).await;
        return Err(error);
    }
    Ok(())
}

/// Runs the update `OnModelUpdateExecute` default body inside the write
/// transaction.
///
/// This is PocketBase's `OnRecordUpdateExecute` terminal (`onRecordSaveExecute`
/// at priority 99, `core/record_model.go:1443-1481`): the record execute slot,
/// the save-hook token-key rotation and the UPDATE. Running it inside
/// `event.next()` means a post-`next()` execute handler observes the stored row
/// and its error reaches `next().await?`.
async fn run_update_execute(
    tx_app: &App,
    stage: &UpdateStageContext,
    state: &mut UpdateWriteState,
) -> Result<(), ApiError> {
    let collection = stage.collection.as_ref();
    let id = stage.id.as_str();
    if let Some(record) = state.chain_record(collection) {
        // PocketBase's `OnRecordUpdateExecute`: the last hook before the UPDATE
        // SQL; handler mutations are persisted.
        let record = match record_hooks::trigger_execute(
            tx_app,
            RecordAction::Update,
            collection,
            record,
            stage.actor.clone(),
            stage.context.clone(),
        )
        .await
        {
            Ok(record) => record,
            Err(error) => {
                cleanup_uploads(tx_app, collection, id, &state.saved_files).await;
                return Err(error);
            }
        };
        state.apply_model_record(collection, &record);
    }
    // Go's `onRecordSaveExecute` (priority 99, after the user execute handlers):
    // rotate the token key whenever the password or the email changed, so
    // previously issued JWTs (REST and realtime) die. The condition mirrors
    // PocketBase's `lastSavedRecord.TokenKey() == e.Record.TokenKey()` guard
    // (`core/record_model.go:1443-1460`): the shared auth merge already rotated
    // the key for the pre-hook values, in which case the current key differs
    // from the stored one and must not be replaced again.
    if collection.collection_type == ferrobase_schema::CollectionType::Auth
        && let Some(raw) = stage.raw_auth.as_ref()
    {
        let password_changed = !stage.auth_form.password().is_empty();
        let email_changed =
            state.merged.get("email").and_then(Value::as_str) != stage.existing_email.as_deref();
        let key_unchanged = state
            .merged
            .get("tokenKey")
            .and_then(Value::as_str)
            .unwrap_or_default()
            == raw.token_key;
        if key_unchanged && (password_changed || email_changed) {
            state
                .merged
                .insert("tokenKey".to_owned(), json!(random_auth_token()));
        }
    }
    state.token_key_rotated = stage.raw_auth.as_ref().is_some_and(|raw| {
        state
            .merged
            .get("tokenKey")
            .and_then(Value::as_str)
            .unwrap_or_default()
            != raw.token_key
    });
    let statement = match update_statement(collection, &state.merged, id) {
        Ok(statement) => statement,
        Err(error) => {
            tracing::warn!(%error, "update record query build failed");
            cleanup_uploads(tx_app, collection, id, &state.saved_files).await;
            return Err(ApiError::internal(
                "Something went wrong while processing your request.",
            ));
        }
    };
    let values = dbx_bind_values(&statement);
    let sql = statement.sql;
    let collection_for_query = Arc::new(collection.clone());
    let id_for_query = id.to_owned();
    let result = tx_app
        .db()
        .with_write_transaction(move |conn| {
            conn.execute(&sql, params_from_iter(values.iter()))?;
            query_one_by_id(conn, &collection_for_query, &id_for_query)
        })
        .await;

    match result {
        Ok(Some(record)) => {
            // Go's token-key rotation hook runs after the record UPDATE and
            // deletes the pending OTPs through `app.Delete`
            // (`core/otp_model.go`), i.e. the model-delete slots fire inside
            // this same transaction.
            if state.token_key_rotated
                && let Err(error) =
                    delete_otps_for_record_model(tx_app, &collection.name, &collection.id, id).await
            {
                cleanup_uploads(tx_app, collection, id, &state.saved_files).await;
                return Err(error);
            }
            state.written = Some(record);
            Ok(())
        }
        Ok(None) => Err(ApiError::not_found()),
        Err(error) => {
            tracing::warn!(%error, "update record failed");
            if error.is_lock_error() {
                note_lock_contention();
            }
            cleanup_uploads(tx_app, collection, id, &state.saved_files).await;
            let unique_errors = normalize_unique_constraint_error(&error, collection);
            let failure = if unique_errors.is_empty() {
                ApiError::bad_request("Failed to update record.")
            } else {
                validation_errors(unique_errors, "Failed to update record.")
            };
            Err(crate::hook_errors::with_driver_error(failure, &error))
        }
    }
}

/// The state PocketBase's `OnModelCreate` default body owns for an internal
/// record create (see [`create_record_internal`]).
///
/// The model chain's terminal default must be `'static`, so the prepared values
/// live here and the storage map travels on an `Arc<Mutex<Option<_>>>` slot
/// while a nested chain (validate/execute) runs.
struct InternalCreateState {
    app: App,
    collection: Collection,
    data: Map<String, Value>,
    submitted_id: Option<String>,
    auth: Option<AuthContext>,
    request_info: RequestInfo,
    auth_form: AuthPasswordForm,
    passwords: PasswordHashes,
    submitted_passwords: std::collections::BTreeSet<String>,
    actor: Option<Actor>,
    context: RequestContext,
    error_record: Option<Record>,
    error_hooks_fired: Arc<AtomicBool>,
    /// The row the INSERT returned, once the execute stage wrote it.
    written: Option<Map<String, Value>>,
    /// The record the model chain carried last (the execute-stage default's
    /// final value), used for the response when a handler stopped the chain.
    event_record: Option<Record>,
}

impl InternalCreateState {
    /// Applies the model event's record to the storage map the SQL is built
    /// from.
    fn apply_model_record(&mut self, record: &Record) {
        record_hooks::apply_hook_record(&self.collection, &mut self.data, record);
    }

    /// Hydrates the record the current storage map represents.
    fn chain_record(&self) -> Option<Record> {
        record_hooks::submitted_record(&self.collection, &self.data)
    }

    /// The pre-write checks PocketBase runs inside `recordCreate`'s submit
    /// (`apis/record_crud.go:300-390`): the create rule, the auth password form
    /// and the request-size guard. Running them inside the chain default makes a
    /// failure fire the after-error slots exactly once, like every other save
    /// failure.
    async fn prepare(&self) -> Result<(), ApiError> {
        Box::pin(ensure_create_rule(
            &self.app,
            &self.collection,
            &self.data,
            self.submitted_id.as_deref(),
            self.auth.as_ref(),
            Some(&self.request_info),
        ))
        .await?;
        // Go's OAuth2 internal create runs the real `recordCreate` handler, so
        // the create-time password/confirmation rules apply here as well.
        let password_form_errors = auth_password_form_errors(
            &self.collection,
            &self.auth_form,
            true,
            false,
            None,
            &self.data,
            None,
        );
        if !password_form_errors.is_empty() {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "Failed to create record.",
                Value::Object(password_form_errors),
            ));
        }
        // Same create-rule dummy-export error as the HTTP create path.
        if !is_superuser(self.auth.as_ref())
            && let Some(password) = self
                .passwords
                .plaintext
                .get("password")
                .and_then(Value::as_str)
            && password.len() > ferrobase_auth::password::MAX_PASSWORD_BYTES
        {
            return Err(ApiError::bad_request("Failed to create record."));
        }
        Ok(())
    }

    /// PocketBase's one-off `OnModelCreate` default body.
    ///
    /// Runs inside the handler's `event.next()` (`core/db.go:262-336`): the
    /// `OnModelValidate` chain, the `OnModelCreateExecute` chain and the INSERT.
    /// Every failure returns to `next().await?` and the caller maps it back to
    /// the pipeline's [`ApiError`].
    async fn run_save(mut self) -> Result<ModelSaveOutcome, ApiError> {
        Box::pin(self.prepare()).await?;
        // The values the HTTP create pipeline fills after its own rule/password
        // checks: the forced superuser `verified` flag and the autodate fields.
        // The hook record mirrors them, like Go's shared `*core.Record`.
        force_superuser_verified(&self.collection, &mut self.data);
        sync_create_hook_record(&mut self.event_record, &self.data, "verified");
        populate_autodate_values(&self.collection, &mut self.data, true);
        for field in &self.collection.fields {
            if field.field_type == FieldType::Autodate {
                sync_create_hook_record(&mut self.event_record, &self.data, &field.name);
            }
        }
        self = Box::pin(run_internal_create_validate(self)).await?;
        self = Box::pin(run_internal_create_execute(self)).await?;
        match self.written {
            Some(row) => Ok(ModelSaveOutcome::Written(row)),
            None => Ok(ModelSaveOutcome::Skipped(
                self.event_record
                    .expect("the execute chain carries the model record"),
            )),
        }
    }
}

/// Runs PocketBase's `OnModelValidate` chain for an internal create.
///
/// The terminal default is the record validation pass (`OnRecordValidate` then
/// the schema/storage validation), so a handler that returns without
/// `event.next()` skips it and the save **continues** to the execute stage: Go's
/// `ValidateWithContext` returns the handler's `nil` and `create` proceeds
/// (`core/db.go:309-323`).
async fn run_internal_create_validate(
    state: InternalCreateState,
) -> Result<InternalCreateState, ApiError> {
    let Some(record) = record_hooks::submitted_record(&state.collection, &state.data) else {
        return Ok(state);
    };
    let app = state.app.clone();
    let failure = record_hooks::model_chain_failure();
    let cell = Arc::new(Mutex::new(Some(state)));
    let terminal_cell = Arc::clone(&cell);
    let terminal_failure = Arc::clone(&failure);
    let run = Box::pin(record_hooks::trigger_model_validate_chain(
        &app,
        RecordAction::Create,
        record,
        Arc::clone(&failure),
        move |event| {
            let cell = Arc::clone(&terminal_cell);
            let failure = Arc::clone(&terminal_failure);
            let snapshot = event.model.as_record().cloned();
            Box::pin(async move {
                let mut state = take_chain_state(&cell);
                if let Some(record) = snapshot.as_ref() {
                    state.apply_model_record(record);
                }
                let result = Box::pin(run_internal_create_validation(&mut state)).await;
                // PocketBase shares the record with the model event; the
                // service path needs the same write-back as the HTTP create
                // (see `run_create_validate`).
                if result.is_ok() {
                    record_hooks::sync_model_event_record(event, state.chain_record());
                }
                put_chain_state(&cell, state);
                store_stage_result(&failure, result)
            })
        },
    ))
    .await?;
    let mut state = take_chain_state(&cell);
    if let Some(error) = take_chain_failure(&failure) {
        return Err(error);
    }
    // When the chain ran, its terminal already applied the handler's model and
    // the `OnRecordValidate` mutation to the storage map; re-applying the
    // terminal's snapshot would clobber that pass. When a handler stopped the
    // chain, the final model is all the later stages must see.
    if !run.ran_default {
        state.apply_model_record(&run.record);
    }
    state.event_record = Some(run.record);
    Ok(state)
}

/// The `OnRecordValidate` + schema validation pass of an internal create.
async fn run_internal_create_validation(state: &mut InternalCreateState) -> Result<(), ApiError> {
    let InternalCreateState {
        app,
        collection,
        data,
        auth_form,
        passwords,
        submitted_passwords,
        actor,
        context,
        ..
    } = state;
    // PocketBase's `OnModelValidate` stage (see the HTTP create path).
    if let Some(record) = record_hooks::submitted_record(collection, data)
        && record_hooks::has_validate_hook(app)
    {
        // PocketBase's `OnRecordValidate` stage (see the HTTP create path);
        // a handler mutation is applied to the values written below.
        let record = record_hooks::trigger_validate(
            app,
            RecordAction::Create,
            collection,
            record,
            actor.clone(),
            context.clone(),
        )
        .await?;
        record_hooks::apply_hook_record(collection, data, &record);
    }
    // The validate hook already saw the bcrypt hash; restore the plain value
    // for the schema password checks only.
    restore_password_plaintext(data, passwords);
    let mut errors = collection
        .validate_record_values(data)
        .err()
        .unwrap_or_default();
    errors.extend(validate_storage_constraints(app, collection, data, None).await);
    if !errors.is_empty() {
        return Err(validation_errors(errors, "Failed to create record."));
    }
    hash_password_fields_before_write(
        collection,
        data,
        submitted_passwords,
        &passwords.hashes,
        "Failed to create record.",
    )?;
    let _ = auth_form;
    Ok(())
}

/// Runs PocketBase's `OnModelCreateExecute` chain and the INSERT inside the
/// write transaction (`core/db.go:283-336`).
async fn run_internal_create_execute(
    state: InternalCreateState,
) -> Result<InternalCreateState, ApiError> {
    let collection = state.collection.clone();
    let writer = state.app.clone();
    let fired = Arc::clone(&state.error_hooks_fired);
    let error_record = state.error_record.clone();
    let actor = state.actor.clone();
    let context = state.context.clone();
    let cell = Arc::new(Mutex::new(Some(state)));
    let transaction_cell = Arc::clone(&cell);
    let written = Box::pin(writer.transaction_scoped(
        move |tx_app| {
            let cell = Arc::clone(&transaction_cell);
            let fired = Arc::clone(&fired);
            let error_record = error_record.clone();
            let actor = actor.clone();
            let context = context.clone();
            let collection = collection.clone();
            async move {
                let result: Result<(), ApiError> = async {
                    let mut state = take_chain_state(&cell);
                    let Some(record) =
                        record_hooks::submitted_record(&state.collection, &state.data)
                    else {
                        let result =
                            Box::pin(insert_internal_create_row(&mut state, tx_app.as_ref())).await;
                        put_chain_state(&cell, state);
                        return result;
                    };
                    put_chain_state(&cell, state);
                    let failure = record_hooks::model_chain_failure();
                    let execute_app = tx_app.as_ref().clone();
                    let run = Box::pin(record_hooks::trigger_model_execute_chain(
                        tx_app.as_ref(),
                        RecordAction::Create,
                        record,
                        Arc::clone(&failure),
                        {
                            let cell = Arc::clone(&cell);
                            let failure = Arc::clone(&failure);
                            move |event| {
                                let cell = Arc::clone(&cell);
                                let failure = Arc::clone(&failure);
                                let execute_app = execute_app.clone();
                                let snapshot = event.model.as_record().cloned();
                                Box::pin(async move {
                                    let mut state = take_chain_state(&cell);
                                    if let Some(record) = snapshot.as_ref() {
                                        state.apply_model_record(record);
                                    }
                                    let result = Box::pin(run_internal_create_execute_stage(
                                        &mut state,
                                        &execute_app,
                                    ))
                                    .await;
                                    put_chain_state(&cell, state);
                                    store_stage_result(&failure, result)
                                })
                            }
                        },
                    ))
                    .await?;
                    if let Some(error) = take_chain_failure(&failure) {
                        return Err(error);
                    }
                    let mut state = take_chain_state(&cell);
                    // The execute terminal already applied the handler's
                    // model and the `OnRecordExecute` mutation to the storage
                    // map the SQL consumed; the success/response record is
                    // the value that write produced.
                    state.event_record = state.chain_record().or(Some(run.record));
                    put_chain_state(&cell, state);
                    Ok(())
                }
                .await;
                if let Err(error) = &result {
                    fire_write_error_hooks(
                        tx_app.as_ref(),
                        RecordAction::Create,
                        &collection,
                        error_record,
                        actor,
                        context,
                        error,
                    )
                    .await;
                    fired.store(true, Ordering::SeqCst);
                }
                result
            }
        },
        |error| scoped_write_error("Failed to create record.", error),
    ))
    .await;
    let state = take_chain_state(&cell);
    match written {
        Ok(()) => Ok(state),
        Err(error) => Err(error),
    }
}

/// The execute-stage default: the record execute slot and the INSERT.
async fn run_internal_create_execute_stage(
    state: &mut InternalCreateState,
    tx_app: &App,
) -> Result<(), ApiError> {
    if let Some(record) = record_hooks::submitted_record(&state.collection, &state.data) {
        // PocketBase's `OnRecordCreateExecute` stage (see the HTTP create path):
        // mutations are persisted by the INSERT below.
        let record = Box::pin(record_hooks::trigger_execute(
            tx_app,
            RecordAction::Create,
            &state.collection,
            record,
            state.actor.clone(),
            state.context.clone(),
        ))
        .await?;
        state.apply_model_record(&record);
    }
    Box::pin(insert_internal_create_row(state, tx_app)).await
}

/// The INSERT of an internal create (Go's `OnModelCreateExecute` terminal).
async fn insert_internal_create_row(
    state: &mut InternalCreateState,
    tx_app: &App,
) -> Result<(), ApiError> {
    let InternalCreateState {
        collection, data, ..
    } = state;
    let statement = insert_statement(collection, data).map_err(|error| {
        tracing::warn!(%error, "internal record create query build failed");
        ApiError::internal("Something went wrong while processing your request.")
    })?;
    let values = dbx_bind_values(&statement);
    let sql = statement.sql;
    // Go's `pbSuperusersRecordSaveExec` hook deletes the installer placeholder
    // as soon as a real superuser is created
    // (`core/record_model_superusers.go`). Doing it in the same write keeps
    // `_superusers` from ever exposing both accounts, even transiently.
    let delete_installer = collection.name == "_superusers"
        && data
            .get("email")
            .and_then(Value::as_str)
            .is_some_and(|email| !ferrobase_core::is_installer_email(email));
    let installer_cleanup = if delete_installer {
        match installer_cleanup_statement() {
            Ok(statement) => Some(statement),
            Err(error) => {
                tracing::warn!(%error, "internal installer cleanup build failed");
                return Err(ApiError::internal(
                    "Something went wrong while processing your request.",
                ));
            }
        }
    } else {
        None
    };
    let collection_for_query = Arc::new(collection.clone());
    let id_for_query = data
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let result = tx_app
        .db()
        .with_write_transaction(move |conn| {
            conn.execute(&sql, params_from_iter(values.iter()))?;
            if let Some((cleanup_sql, cleanup_values)) = installer_cleanup.as_ref() {
                conn.execute(cleanup_sql, params_from_iter(cleanup_values.iter()))?;
            }
            query_one_by_id(conn, &collection_for_query, &id_for_query)
        })
        .await;
    match result {
        Ok(Some(record)) => {
            state.written = Some(record);
            Ok(())
        }
        Ok(None) => Err(ApiError::internal(
            "Something went wrong while processing your request.",
        )),
        Err(error) => {
            tracing::warn!(%error, "internal record create failed");
            let unique_errors = normalize_unique_constraint_error(&error, collection);
            let failure = if unique_errors.is_empty() {
                ApiError::bad_request("Failed to create record.")
            } else {
                validation_errors(unique_errors, "Failed to create record.")
            };
            Err(crate::hook_errors::with_driver_error(failure, &error))
        }
    }
}

/// Stores a terminal default's failure on the chain's slot and returns it to
/// the handler's `event.next()` as the typed core error.
fn store_stage_result(
    failure: &record_hooks::ModelChainFailure,
    result: Result<(), ApiError>,
) -> Result<(), ferrobase_core::Error> {
    match result {
        Ok(()) => Ok(()),
        Err(error) => {
            store_chain_failure(failure, &error);
            Err(record_hooks::api_error_to_core(&error))
        }
    }
}

/// Stores the pipeline's exact [`ApiError`] on a chain failure slot.
fn store_chain_failure(failure: &record_hooks::ModelChainFailure, error: &ApiError) {
    *failure
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error.clone());
}

/// Creates a record without file uploads, as PocketBase's internal
/// `POST /api/collections/{collection}/records` request (used by the OAuth2
/// flow and other server-side writes).
///
/// Go's `processInternalRequest` runs the real `recordCreate` handler, so the
/// collection `createRule` is evaluated here exactly like a guest request in
/// the `oauth2` request context (no superuser bypass); `nil` still means
/// "superusers only". Field validation errors keep the regular
/// `Failed to create record.` envelope and the realtime `create` event is
/// broadcast.
///
/// The `on_record_create*` hooks fire here (see [`crate::record_hooks`]): the
/// before slot after the submitted data is prepared and has an id (the fields
/// it sets on `event.record` are written back into the values that are
/// validated and inserted), the success slot after the row is broadcast, and
/// the error slot on every later failure. The model slots run as PocketBase's
/// nested chains ([`record_hooks::trigger_model_chain`]): the root
/// `OnModelCreate` chain's default is the rest of the save. The HTTP create
/// handler wires the same trigger points into its own pipeline, so both paths
/// fire exactly once.
pub(crate) async fn create_record_internal(
    app: &App,
    collection: &Collection,
    mut data: Map<String, Value>,
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
) -> Result<Map<String, Value>, ApiError> {
    // `@request.body.*` sees the payload submitted to the internal request,
    // before any field preparation mutates it (Go binds `RequestInfo.Body` to
    // the same map the record is loaded from).
    let body = data.clone();
    sanitize_input(&mut data);
    prepare_record_values(collection, &mut data);
    let auth_form = take_auth_password_form(collection, &mut data);
    // `forms.RecordUpsert.Load` hashes the submitted password values before
    // `Save` fires the hooks; the merge below therefore carries the bcrypt
    // hash. The plain values are kept for the form/schema checks only.
    let hash_targets = submitted_password_fields(collection, &data);
    let passwords = hash_password_fields_for_hooks(collection, &mut data, &hash_targets);
    let submitted_id = data
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    if submitted_id.is_none() {
        data.insert("id".to_owned(), json!(generate_id(collection)));
    }
    // The shared Record-aware auth merge initializes the auth token key and
    // hands back the current record plus the submitted password fields; the
    // storage map below is derived from that same record.
    let AuthMergeOutcome {
        record,
        data: merged_data,
        submitted_passwords,
        ..
    } = merge_auth_record(
        collection,
        Record::new(Arc::new(collection.clone())),
        data,
        None,
        true,
    );
    let mut data = merged_data;

    let request_info = request
        .cloned()
        .unwrap_or_else(|| RequestInfo {
            context: REQUEST_CONTEXT_DEFAULT.to_owned(),
            ..RequestInfo::default()
        })
        .with_body(body);
    // PocketBase's `OnRecordCreate` stage for the internal create: the data is
    // prepared and has an id, but the create rule and validation have not run
    // yet. A hook error aborts before anything is written. The returned record
    // carries the handler's mutations (PocketBase persists the same
    // `*core.Record` the hook changed, `core/record_model.go:75-90`), so they
    // are written back into the values below and travel with the record the
    // later model slots see.
    let hook_actor = record_hooks::actor_from_auth(auth);
    let hook_context = record_hooks::request_context(auth, Some(&request_info));
    let mut hook_record = Some(record);
    if let Some(record) = hook_record.take() {
        match Box::pin(record_hooks::trigger_before(
            app,
            RecordAction::Create,
            &collection.name,
            record,
            hook_actor.clone(),
            hook_context.clone(),
        ))
        .await
        {
            Ok(record) => {
                record_hooks::apply_hook_record(collection, &mut data, &record);
                hook_record = Some(record);
            }
            Err(error) => return Err(error),
        }
    }
    // The error slot reports the record as submitted at the before stage
    // (before the pipeline fills autodates; the password is already the bcrypt
    // hash the hooks see), while the working record below stays in sync for the
    // later model hook stages.
    let error_record = hook_record.clone();

    // Set when the write transaction fires the after-error slots inside its
    // scope; the outer error branch then leaves them alone (fire once).
    let error_hooks_fired = Arc::new(AtomicBool::new(false));
    let state = InternalCreateState {
        app: app.clone(),
        collection: collection.clone(),
        data,
        submitted_id,
        auth: auth.cloned(),
        request_info,
        auth_form,
        passwords,
        submitted_passwords,
        actor: hook_actor.clone(),
        context: hook_context.clone(),
        error_record: error_record.clone(),
        error_hooks_fired: Arc::clone(&error_hooks_fired),
        written: None,
        event_record: hook_record.clone(),
    };
    // PocketBase's `OnModelCreate` is the root chain: its terminal default is
    // the rest of the save — validation, the execute slot and the INSERT
    // (`core/db.go:262-336`). A handler that returns without `event.next()`
    // writes nothing and Go's `Save` still reports success, so the operation
    // answers the model record.
    let created: Result<ModelSaveOutcome, ApiError> = if let Some(record) = hook_record {
        let failure = record_hooks::model_chain_failure();
        let cell: Arc<Mutex<Option<InternalCreateState>>> = Arc::new(Mutex::new(Some(state)));
        let outcome: Arc<Mutex<Option<Result<ModelSaveOutcome, ApiError>>>> =
            Arc::new(Mutex::new(None));
        let terminal_cell = Arc::clone(&cell);
        let terminal_failure = Arc::clone(&failure);
        let terminal_outcome = Arc::clone(&outcome);
        let run = Box::pin(record_hooks::trigger_model_write_chain(
            app,
            RecordAction::Create,
            record,
            Arc::clone(&failure),
            move |event| {
                let cell = Arc::clone(&terminal_cell);
                let failure = Arc::clone(&terminal_failure);
                let outcome = Arc::clone(&terminal_outcome);
                let snapshot = event.model.as_record().cloned();
                Box::pin(async move {
                    let mut state = take_chain_state(&cell);
                    if let Some(record) = snapshot.as_ref() {
                        state.apply_model_record(record);
                    }
                    let result = Box::pin(state.run_save()).await;
                    // PocketBase shares one `*core.Record` across the chain:
                    // publish the default's final model on the root event so a
                    // post-`next()` handler observes it.
                    if let Ok(ModelSaveOutcome::Skipped(record)) = &result {
                        event.model = ModelValue::Record(record.clone());
                    }
                    let chained = match &result {
                        Ok(_) => Ok(()),
                        Err(error) => {
                            store_chain_failure(&failure, error);
                            Err(record_hooks::api_error_to_core(error))
                        }
                    };
                    *outcome
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
                    chained
                })
            },
        ))
        .await;
        match run {
            Err(error) => Err(error),
            Ok(run) => match take_chain_result(&outcome) {
                Some(Ok(outcome)) => Ok(outcome),
                Some(Err(error)) => Err(error),
                // A handler returned before `next()`: the terminal default
                // never ran, nothing was written and `Save` reports success
                // with the model record the event carries.
                None => Ok(ModelSaveOutcome::Skipped(run.record)),
            },
        }
    } else {
        Box::pin(state.run_save()).await
    };

    match created {
        Ok(ModelSaveOutcome::Written(mut record)) => {
            record.insert("collectionId".to_owned(), json!(collection.id));
            record.insert("collectionName".to_owned(), json!(collection.name));
            Box::pin(broadcast_record(
                app,
                collection,
                &record,
                ferrobase_realtime::RecordAction::Create,
            ))
            .await;
            if let Some(hook_record) = record_hooks::stored_record(collection, &record) {
                // Record success first, then the model after-success slot: the
                // record proxy sits at priority `-99` on the model chain
                // (`core/record_model.go:112`, `tools/hook/hook.go:98-100`). A
                // nested save defers both slots to the outer commit.
                Box::pin(fire_write_success(
                    app,
                    RecordAction::Create,
                    collection,
                    hook_record,
                    None,
                    hook_actor,
                    hook_context,
                ))
                .await;
            }
            Ok(record)
        }
        Ok(ModelSaveOutcome::Skipped(record)) => {
            // Go's `Save` returned the handler's `nil`: the row was not written
            // but the operation reports success and the response carries the
            // record the model chain left (`apis/record_crud.go:370-390`).
            let mut response = record.to_api_map();
            response.insert("collectionId".to_owned(), json!(collection.id));
            response.insert("collectionName".to_owned(), json!(collection.name));
            Box::pin(broadcast_record(
                app,
                collection,
                &response,
                ferrobase_realtime::RecordAction::Create,
            ))
            .await;
            Box::pin(fire_write_success(
                app,
                RecordAction::Create,
                collection,
                record.clone(),
                None,
                hook_actor,
                hook_context,
            ))
            .await;
            Ok(response)
        }
        Err(error) => {
            // The error slot keeps the before-stage submitted record, exactly
            // like the HTTP create path's error slot. A write failure already
            // fired the slots inside the transaction with the scoped app.
            if !error_hooks_fired.load(Ordering::SeqCst) {
                Box::pin(fire_write_error_hooks(
                    app,
                    RecordAction::Create,
                    collection,
                    error_record,
                    hook_actor,
                    hook_context,
                    &error,
                ))
                .await;
            }
            Err(error)
        }
    }
}

/// Hidden auth columns needed to mirror Go's save hook
/// (`onRecordSaveExecute`): the stored password hash, token key and email are
/// compared with the values about to be written to decide whether `tokenKey`
/// must be rotated.
struct RawAuthColumns {
    password: String,
    token_key: String,
    email: String,
}

/// Reads the hidden auth columns of a record.
///
/// The column list and the id predicate are rendered by `SelectQuery`; the
/// values stay bound and the existing rusqlite decoder keeps the column order
/// (`password`, `tokenKey`, `email`).
fn raw_auth_columns_statement(
    collection: &Collection,
    id: &str,
) -> Result<SqlExpr, ferrobase_dbx::DbxError> {
    SelectQuery::new(&["password", "tokenKey", "email"])
        .from_table(collection.name.clone())
        .where_(HashExp::new(dbx_params([("id", json!(id))])))
        .to_sql()
}

async fn load_raw_auth_columns(
    app: &App,
    collection: &Collection,
    id: &str,
) -> Result<Option<RawAuthColumns>, ApiError> {
    let statement = raw_auth_columns_statement(collection, id).map_err(|error| {
        tracing::warn!(%error, "internal record auth columns query build failed");
        ApiError::internal("Something went wrong while processing your request.")
    })?;
    let values = dbx_bind_values(&statement);
    let sql = statement.sql;
    app.db()
        .with_conn_retry(move |conn| {
            conn.query_row(&sql, params_from_iter(values.iter()), |row| {
                Ok(RawAuthColumns {
                    password: row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    token_key: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    email: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                })
            })
            .map(Some)
            .or_else(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })
        })
        .await
        .map_err(|error| {
            tracing::warn!(%error, "internal record auth columns load failed");
            ApiError::internal("Something went wrong while processing your request.")
        })
}

/// The shared `onRecordSaveExecute` decision: the token key is refreshed only
/// when it was not changed explicitly and the stored password/email differs
/// from the current values.
fn token_key_needs_refresh(
    collection: &Collection,
    raw: &RawAuthColumns,
    current_key: &str,
    password: &str,
    email: &str,
) -> bool {
    collection.collection_type == ferrobase_schema::CollectionType::Auth
        && current_key == raw.token_key
        && (password != raw.password || email != raw.email)
}

/// Mirrors Go's `onRecordSaveExecute` token-key refresh on the merged
/// [`Record`].
///
/// When the stored `tokenKey` is unchanged and the password hash or email
/// differs from the persisted record, Go calls `RefreshTokenKey()`, which
/// invalidates every previously issued JWT for that record. An explicitly
/// submitted `tokenKey` is never overridden (Go compares the keys first).
/// [`merge_auth_record`] applies this to the merged record on update.
fn refresh_token_key_on_record(collection: &Collection, raw: &RawAuthColumns, record: &mut Record) {
    let current_key = record.get_str("tokenKey");
    let password = record.get_str("password");
    let email = record.get_str("email");

    if token_key_needs_refresh(collection, raw, &current_key, &password, &email) {
        record.set("tokenKey", random_auth_token());
    }
}

/// The special auth password/tokenKey merge shared by the internal create and
/// update paths.
///
/// The merge is Record-aware: the existing/hydrated [`Record`] is the base (the
/// persisted row for an update, an empty record for a create), the submitted
/// values are loaded on top of it, and the storage map consumed by the SQL,
/// params and response is derived from the resulting record. The returned raw
/// auth needs let the caller finish Go's save-hook work (the post-validation
/// token-key refresh and password hashing) without re-reading the record.
struct AuthMergeOutcome {
    /// Existing/hydrated record with the submitted values and the restored
    /// hidden auth columns.
    record: Record,
    /// Storage map derived from `record`; it is exactly the map the pipeline
    /// merged the submitted values into before.
    data: Map<String, Value>,
    /// Stored hidden auth columns, used for the save-hook rotation (update).
    raw_auth: Option<RawAuthColumns>,
    /// Password-type fields submitted by the client; hashed before the write.
    submitted_passwords: std::collections::BTreeSet<String>,
    /// Email before the merge (`onRecordSaveExecute` compares the new value).
    previous_email: Option<String>,
}

/// Merges the existing/hydrated record, the submitted values and the stored
/// hidden auth columns, mirroring `forms.RecordUpsert` + Go's
/// `onRecordSaveExecute` token-key refresh.
///
/// The caller has already run `prepare_record_values`, extracted the virtual
/// auth form fields and (on update) loaded `raw_auth`; the password value still
/// stays plain text here so the field validator sees it. Hashing and the
/// post-validation save-hook rotation happen after validation, in the caller.
fn merge_auth_record(
    collection: &Collection,
    mut record: Record,
    mut submitted: Map<String, Value>,
    raw_auth: Option<RawAuthColumns>,
    creating: bool,
) -> AuthMergeOutcome {
    let previous_email = record.get("email").as_str().map(str::to_owned);
    let persisted_id = record.id().to_owned();

    // `query_one` hides the auth `password`/`tokenKey` columns. Restore them so
    // the partial-update validation sees the stored record (Go loads the full
    // model); a submitted value still wins because the submitted map is loaded
    // after the restore.
    if let Some(raw) = &raw_auth {
        record.set("password", raw.password.clone());
        record.set("tokenKey", raw.token_key.clone());
    }

    // The virtual auth form keys were already peeled off by
    // `take_auth_password_form`; the storage merge still drops the API-only
    // keys and the autodate columns exactly like the old map merge.
    sanitize_input(&mut submitted);
    let submitted_passwords = submitted_password_fields(collection, &submitted);
    for (field, value) in submitted {
        record.set(field, value);
    }

    if creating {
        // Go's auth create always starts with a token key; the submitted value
        // wins when the client set one explicitly.
        if collection.collection_type == ferrobase_schema::CollectionType::Auth
            && record.get_str("tokenKey").is_empty()
        {
            record.set("tokenKey", random_auth_token());
        }
    } else if let Some(raw) = &raw_auth {
        refresh_token_key_on_record(collection, raw, &mut record);
    }

    if !creating && !persisted_id.is_empty() {
        // A submitted `id` must not retarget the update: the persisted id is
        // written and the PK-change validation compares the submitted value.
        record.set_id(persisted_id);
    }

    let mut data = update_merge_base(&record);
    // `update_statement` only writes the fields present in the map; `created`
    // and `updated` are owned by the autodate interceptor, exactly like the map
    // merge sanitized them before.
    sanitize_input(&mut data);

    AuthMergeOutcome {
        record,
        data,
        raw_auth,
        submitted_passwords,
        previous_email,
    }
}

/// Builds the storage map from the hydrated current [`Record`].
///
/// `query_one` decodes the stored row through [`Record::from_data`], which is
/// the single row hydration of the internal update pipeline: the record keeps
/// the loaded row as both its current values and its original snapshot.
/// [`merge_auth_record`] applies the submitted values and the auth merge on
/// top of it, and this helper derives the map the SQL/params/response consume
/// from the resulting record. The returned object is exactly the API map the
/// pipeline merged the patch into before, so the SQL parameters and the
/// response bytes are unchanged.
fn update_merge_base(existing: &Record) -> Map<String, Value> {
    existing.to_api_map()
}

/// Mirrors one value the internal update pipeline fills into the storage map
/// after the current-state slot into the already-hydrated hook [`Record`].
///
/// The values covered are the rotated `tokenKey` and the hashed password
/// fields, so the `on_model_update_execute` event carries the values that are
/// actually written. A field missing from the map is a no-op, so callers can
/// sync unconditionally.
fn sync_update_hook_record(record: &mut Option<Record>, data: &Map<String, Value>, field: &str) {
    let Some((record, value)) = record.as_mut().zip(data.get(field)) else {
        return;
    };
    record.set(field, value.clone());
}

/// Applies a partial update bypassing the collection CRUD rules and without
/// file uploads (the OAuth2 flow's record update path).
///
/// Go updates the existing record through `app.Save(record)`, so the model and
/// record update hooks fire here: `on_record_update` → `on_model_update` →
/// `on_model_validate` → `on_model_update_execute` → `on_model_after_update_success`
/// (or the matching after-error slots). The event record is the existing row
/// with the submitted patch applied, hydrated once and merged through the
/// shared Record-aware auth helper; the SQL parameters and the returned map
/// stay `Map<String, Value>`.
pub(crate) async fn update_record_internal(
    app: &App,
    collection: &Collection,
    id: &str,
    patch: Map<String, Value>,
) -> Result<Map<String, Value>, ApiError> {
    let statement = record_by_id_select(collection, id).map_err(|error| {
        tracing::warn!(%error, "internal record query build failed");
        ApiError::internal("Something went wrong while processing your request.")
    })?;
    let collection_for_query = Arc::new(collection.clone());
    let existing = app
        .db()
        .with_conn_retry(move |conn| {
            query_one(
                conn,
                &statement.sql,
                &dbx_bind_values(&statement),
                &collection_for_query,
            )
        })
        .await
        .map_err(|error| {
            tracing::warn!(%error, "internal record load failed");
            ApiError::internal("Something went wrong while processing your request.")
        })?;

    // The row is hydrated exactly once, by `query_one` above. Keep the
    // resulting record as the authoritative existing/current state for the
    // rest of the update instead of dropping it after the map conversion.
    let Some(existing_record) = existing else {
        return Err(ApiError::not_found());
    };
    let success_original =
        (!app.hooks().on_record_update_success.is_empty()).then(|| existing_record.to_api_map());

    // `query_one` hides the `password` and `tokenKey` columns of auth
    // collections. Load them before the merge so a partial update does not fail
    // the required-password check (the submitted values still win).
    let raw_auth = if collection.collection_type == ferrobase_schema::CollectionType::Auth {
        load_raw_auth_columns(app, collection, id)
            .await
            .ok()
            .flatten()
    } else {
        None
    };

    let mut patch = patch;
    let submitted_id = patch.get("id").cloned();
    prepare_record_values(collection, &mut patch);
    let auth_form = take_auth_password_form(collection, &mut patch);
    // `forms.RecordUpsert.Load` hashes the submitted password values before
    // `Save` fires the hooks; the merge below therefore carries the bcrypt
    // hash. The plain values are kept for the form/schema checks only.
    let hash_targets = submitted_password_fields(collection, &patch);
    let passwords = hash_password_fields_for_hooks(collection, &mut patch, &hash_targets);
    // The shared Record-aware auth merge owns the hidden-column restore, the
    // submitted-value merge and the pre-hook token-key refresh.
    let AuthMergeOutcome {
        record,
        data,
        raw_auth,
        submitted_passwords,
        previous_email,
    } = merge_auth_record(collection, existing_record, patch, raw_auth, false);
    let mut hook_record = Some(record);
    let mut merged = data;
    populate_autodate_values(collection, &mut merged, false);
    for field in &collection.fields {
        if field.field_type == FieldType::Autodate {
            sync_update_hook_record(&mut hook_record, &merged, &field.name);
        }
    }
    let existing_email = previous_email;

    // PocketBase's `app.Save` lifecycle for an internal update (the OAuth2 flow
    // writes the existing record model): the current record carries the
    // existing row plus the submitted patch and reaches every update hook. The
    // record slots are Go's Record-proxy counterparts of the model slots, so
    // Ferrobase fires both as separate events at the same points the HTTP
    // update path uses. The internal path has no HTTP request (Go's
    // `app.Save` runs with the default context), hence no actor.
    let hook_actor = record_hooks::actor_from_auth(None);
    let hook_context = record_hooks::request_context(None, None);
    if let Some(record) = hook_record.take() {
        match Box::pin(record_hooks::trigger_before(
            app,
            RecordAction::Update,
            &collection.name,
            record,
            hook_actor.clone(),
            hook_context.clone(),
        ))
        .await
        {
            Ok(record) => {
                // The handler's fields are written back into the storage map the
                // UPDATE is built from and are part of the record the model
                // slots and the after-error event observe (PocketBase persists
                // the very `*core.Record` the hook mutated,
                // `core/record_model.go:75-90`).
                record_hooks::apply_hook_record(collection, &mut merged, &record);
                hook_record = Some(record);
            }
            Err(error) => return Err(error),
        }
    }
    // The error slot reports the current record as it entered the hook
    // envelope (before the pipeline rotates the token key or hashes passwords),
    // while the working record stays in sync for the execute stage.
    let error_record = hook_record.clone();

    // Set when the write transaction fires the after-error slots inside its
    // scope; the outer error branch then leaves them alone (fire once).
    let error_hooks_fired = Arc::new(AtomicBool::new(false));
    // PocketBase's `OnModelUpdate` is the root chain: its terminal default is
    // the rest of the save (`core/db.go:262-336`) — the `OnModelValidate` chain,
    // the `OnModelUpdateExecute` chain and the UPDATE. A handler that returns
    // without `event.next()` writes nothing and Go's `Save` still reports
    // success.
    let model_failure = record_hooks::model_chain_failure();
    let model_snapshot: Arc<Mutex<Option<Record>>> = Arc::new(Mutex::new(None));
    let update_outcome: ChainResultSlot<Map<String, Value>> = Arc::new(Mutex::new(None));
    let body_app = app.clone();
    let body_collection = collection.clone();
    let body_id = id.to_owned();
    let body_merged = merged;
    let body_actor = hook_actor.clone();
    let body_context = hook_context.clone();
    let body_error_record = error_record.clone();
    let body_fired = Arc::clone(&error_hooks_fired);
    let body_raw_auth = raw_auth;
    let body_auth_form = auth_form;
    let body_passwords = passwords;
    let body_submitted_passwords = submitted_passwords;
    let body_submitted_id = submitted_id;
    let body_existing_email = existing_email;
    let body_snapshot = Arc::clone(&model_snapshot);
    let update_body: BoxedApiFuture<Map<String, Value>> = Box::pin(async move {
        let app = &body_app;
        let collection = &body_collection;
        let id = body_id.as_str();
        let mut merged = body_merged;
        let hook_actor = body_actor;
        let hook_context = body_context;
        let error_record = body_error_record;
        let error_hooks_fired = body_fired;
        let raw_auth = body_raw_auth;
        let auth_form = body_auth_form;
        let passwords = body_passwords;
        let submitted_passwords = body_submitted_passwords;
        let submitted_id = body_submitted_id;
        let existing_email = body_existing_email;
        // PocketBase hands `OnModelUpdate` the record `OnRecordUpdate` left and
        // every later slot the same record: a handler's `Set(...)` before
        // `next()` reaches the values the UPDATE is built from.
        if let Some(record) = body_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            record_hooks::apply_hook_record(collection, &mut merged, &record);
        }
        // PocketBase's `OnModelUpdate` terminal default owns the rest of the
        // save (`core/db.go:262-336`): the `OnModelValidate` chain (its terminal
        // default is the record/schema validation) followed by the
        // `OnModelUpdateExecute` chain (its terminal default is the UPDATE).
        // Both stage bodies run inside `event.next()`, so a handler observes the
        // completed stage and receives its error from `next().await?`.
        let stage = Arc::new(UpdateStageContext {
            collection: Arc::new(collection.clone()),
            id: id.to_owned(),
            actor: hook_actor.clone(),
            context: hook_context.clone(),
            auth_form,
            passwords,
            submitted_passwords,
            submitted_id,
            existing_email,
            upload_errors: Vec::new(),
            raw_auth,
        });
        let state_cell: Arc<Mutex<Option<UpdateWriteState>>> =
            Arc::new(Mutex::new(Some(UpdateWriteState {
                merged,
                saved_files: Vec::new(),
                token_key_rotated: false,
                written: None,
            })));
        let validate_record = state_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|state| state.chain_record(collection));
        if let Some(record) = validate_record {
            let validate_failure = record_hooks::model_chain_failure();
            let cell = Arc::clone(&state_cell);
            let terminal_failure = Arc::clone(&validate_failure);
            let terminal_stage = Arc::clone(&stage);
            let terminal_app = app.clone();
            let run = Box::pin(record_hooks::trigger_model_validate_chain(
                app,
                RecordAction::Update,
                record,
                Arc::clone(&validate_failure),
                move |event| {
                    let cell = Arc::clone(&cell);
                    let failure = Arc::clone(&terminal_failure);
                    let stage = Arc::clone(&terminal_stage);
                    let app = terminal_app.clone();
                    let snapshot = event.model.as_record().cloned();
                    Box::pin(async move {
                        let mut state = take_chain_state(&cell);
                        if let Some(record) = snapshot.as_ref() {
                            state.apply_model_record(stage.collection.as_ref(), record);
                        }
                        let result =
                            Box::pin(run_update_validation(&app, &stage, &mut state)).await;
                        // PocketBase shares the record with the model event; the
                        // service path needs the same post-validate write-back as
                        // the HTTP update (see `run_create_validate`).
                        if result.is_ok() {
                            record_hooks::sync_model_event_record(
                                event,
                                state.chain_record(stage.collection.as_ref()),
                            );
                        }
                        put_chain_state(&cell, state);
                        store_stage_result(&failure, result)
                    })
                },
            ))
            .await?;
            // When the terminal ran, it already wrote the `OnRecordValidate`
            // mutation into the storage map (`run_update_validation`), and the
            // model event still carries the pre-validate snapshot: re-applying
            // it here would undo a handler's repair before the UPDATE. Only a
            // stopped chain needs the model record applied, exactly like the
            // create path (`run_create_validation`). A post-`next()` model
            // mutation is deliberately not applied: in PocketBase `e.Next()`
            // already ran the UPDATE (`core/db.go:375-385`), so it cannot reach
            // the row (see `model_create_mutation_after_next_is_too_late`).
            if !run.ran_default {
                let mut state = take_chain_state(&state_cell);
                state.apply_model_record(collection, &run.record);
                put_chain_state(&state_cell, state);
            }
        }
        // PocketBase's `OnModelUpdateExecute`/`OnRecordUpdateExecute` stages and
        // the UPDATE run inside one transaction through a transaction-bound app
        // view (PocketBase's `e.App = txApp`), like the HTTP update path: a
        // handler's `event.app()` is the scoped app and its `app.db()` writes
        // commit/roll back with this update. The post-commit work (client
        // detach, broadcast) stays outside.
        let collection_for_tx = Arc::new(collection.clone());
        let error_record_for_tx = error_record.clone();
        let fired_for_tx = Arc::clone(&error_hooks_fired);
        let state_for_tx = Arc::clone(&state_cell);
        let stage_for_tx = Arc::clone(&stage);
        let written = Box::pin(app.transaction_scoped(
            move |tx_app| {
                let collection = Arc::clone(&collection_for_tx);
                let error_record = error_record_for_tx.clone();
                let fired = Arc::clone(&fired_for_tx);
                let state_cell = Arc::clone(&state_for_tx);
                let stage = Arc::clone(&stage_for_tx);
                async move {
                    let result: Result<(), ApiError> = async {
                        let execute_record = state_cell
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .as_ref()
                            .and_then(|state| state.chain_record(&collection));
                        let Some(record) = execute_record else {
                            let mut state = take_chain_state(&state_cell);
                            let result =
                                Box::pin(run_update_execute(tx_app.as_ref(), &stage, &mut state))
                                    .await;
                            put_chain_state(&state_cell, state);
                            return result;
                        };
                        let execute_failure = record_hooks::model_chain_failure();
                        let cell = Arc::clone(&state_cell);
                        let terminal_failure = Arc::clone(&execute_failure);
                        let terminal_stage = Arc::clone(&stage);
                        let terminal_app = tx_app.as_ref().clone();
                        let run = Box::pin(record_hooks::trigger_model_execute_chain(
                            tx_app.as_ref(),
                            RecordAction::Update,
                            record,
                            Arc::clone(&execute_failure),
                            move |event| {
                                let cell = Arc::clone(&cell);
                                let failure = Arc::clone(&terminal_failure);
                                let stage = Arc::clone(&terminal_stage);
                                let app = terminal_app.clone();
                                let snapshot = event.model.as_record().cloned();
                                Box::pin(async move {
                                    let mut state = take_chain_state(&cell);
                                    if let Some(record) = snapshot.as_ref() {
                                        state.apply_model_record(stage.collection.as_ref(), record);
                                    }
                                    let result =
                                        Box::pin(run_update_execute(&app, &stage, &mut state))
                                            .await;
                                    put_chain_state(&cell, state);
                                    store_stage_result(&failure, result)
                                })
                            },
                        ))
                        .await?;
                        // PocketBase shares the record with the later slots;
                        // a post-`next()` mutation is applied but cannot
                        // change a statement that already ran.
                        let mut state = take_chain_state(&state_cell);
                        state.apply_model_record(&collection, &run.record);
                        if !run.ran_default {
                            // A handler stopped the chain before the UPDATE:
                            // answer the record the model carries.
                            let mut response = run.record.to_api_map();
                            response.insert("collectionId".to_owned(), json!(collection.id));
                            response.insert("collectionName".to_owned(), json!(collection.name));
                            state.written = Some(response);
                        }
                        put_chain_state(&state_cell, state);
                        Ok(())
                    }
                    .await;
                    if let Err(error) = &result {
                        Box::pin(fire_write_error_hooks(
                            tx_app.as_ref(),
                            RecordAction::Update,
                            &collection,
                            error_record,
                            stage.actor.clone(),
                            stage.context.clone(),
                            error,
                        ))
                        .await;
                        fired.store(true, Ordering::SeqCst);
                    }
                    result
                }
            },
            |error| scoped_write_error("Failed to update record.", error),
        ))
        .await;

        match written {
            Ok(()) => {
                let mut state = take_chain_state(&state_cell);
                let Some(mut record) = state.written.take() else {
                    return Err(ApiError::internal(
                        "Something went wrong while processing your request.",
                    ));
                };
                record.insert("collectionId".to_owned(), json!(collection.id));
                record.insert("collectionName".to_owned(), json!(collection.name));
                if state.token_key_rotated {
                    unset_clients_auth_for_record(app, collection, id);
                }
                Box::pin(broadcast_record(
                    app,
                    collection,
                    &record,
                    ferrobase_realtime::RecordAction::Update,
                ))
                .await;
                Ok(record)
            }
            Err(error) => Err(error),
        }
    });
    let update_body_cell = Arc::new(Mutex::new(Some(update_body)));
    let updated: Result<Map<String, Value>, ApiError> = if let Some(record) = hook_record.clone() {
        let terminal_body = Arc::clone(&update_body_cell);
        let terminal_outcome = Arc::clone(&update_outcome);
        let terminal_failure = Arc::clone(&model_failure);
        let terminal_snapshot = Arc::clone(&model_snapshot);
        let run = Box::pin(record_hooks::trigger_model_write_chain(
            app,
            RecordAction::Update,
            record,
            Arc::clone(&model_failure),
            move |event| {
                let body = Arc::clone(&terminal_body);
                let outcome = Arc::clone(&terminal_outcome);
                let failure = Arc::clone(&terminal_failure);
                let snapshot = Arc::clone(&terminal_snapshot);
                let model_record = event.model.as_record().cloned();
                Box::pin(async move {
                    *snapshot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = model_record;
                    let body = body
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take()
                        .expect("the update body runs once");
                    let result = body.await;
                    let chained = match &result {
                        Ok(_) => Ok(()),
                        Err(error) => {
                            store_chain_failure(&failure, error);
                            Err(record_hooks::api_error_to_core(error))
                        }
                    };
                    *outcome
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
                    chained
                })
            },
        ))
        .await;
        match run {
            Err(error) => Err(error),
            Ok(run) => match take_chain_result(&update_outcome) {
                Some(result) => result,
                None => {
                    // Go's `Save` returned the handler's `nil`: no row was
                    // written, the endpoint answers the model record.
                    let mut response = run.record.to_api_map();
                    response.insert("collectionId".to_owned(), json!(collection.id));
                    response.insert("collectionName".to_owned(), json!(collection.name));
                    Box::pin(broadcast_record(
                        app,
                        collection,
                        &response,
                        ferrobase_realtime::RecordAction::Update,
                    ))
                    .await;
                    Ok(response)
                }
            },
        }
    } else {
        let body = update_body_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .expect("the update body runs once");
        body.await
    };

    match updated {
        Ok(record) => {
            // The success slots see the stored row, exactly like the HTTP
            // update path (this internal path has no expand step).
            if let Some(hook_record) = record_hooks::stored_record(collection, &record) {
                // Record success first, then the model after-success slot: the
                // record proxy sits at priority `-99` on the model chain
                // (`core/record_model.go:184`, `tools/hook/hook.go:98-100`). A
                // nested save defers both slots to the outer commit.
                Box::pin(fire_write_success(
                    app,
                    RecordAction::Update,
                    collection,
                    hook_record,
                    success_original,
                    hook_actor,
                    hook_context,
                ))
                .await;
            }
            Ok(record)
        }
        Err(error) => {
            // The error slots keep the current record as it entered the hook
            // envelope, mirroring the HTTP update path's before-stage record. A
            // write failure already fired the slots inside the transaction with
            // the scoped app.
            if !error_hooks_fired.load(Ordering::SeqCst) {
                Box::pin(fire_write_error_hooks(
                    app,
                    RecordAction::Update,
                    collection,
                    error_record,
                    hook_actor,
                    hook_context,
                    &error,
                ))
                .await;
            }
            Err(error)
        }
    }
}

/// Reports whether a record exists, used by the batch `PUT .../records` upsert
/// action to mirror PocketBase's `FindRecordById` probe.
///
/// Database errors are reported as "not found" because Go treats any lookup
/// error as the create branch.
///
/// The `SELECT 1 ... LIMIT 1` shape is owned by [`Query::exists`]: the literal
/// `1` cannot be expressed through `SelectQuery` (it would be quoted as a
/// column name), so the probe keeps the id bound in a `HashExp`.
fn record_exists_statement(
    collection: &Collection,
    id: &str,
) -> Result<SqlExpr, ferrobase_dbx::DbxError> {
    Query::exists(
        collection.name.clone(),
        HashExp::new(dbx_params([("id", json!(id))])),
    )
    .to_sql()
}

pub(crate) async fn record_exists(app: &App, collection: &Collection, id: &str) -> bool {
    let Ok(statement) = record_exists_statement(collection, id) else {
        return false;
    };
    let values = dbx_bind_values(&statement);
    let sql = statement.sql;
    app.db()
        .with_conn_retry(move |conn| {
            conn.query_row(&sql, params_from_iter(values.iter()), |_| Ok(()))
                .map(|_| true)
                .or_else(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => Ok(false),
                    other => Err(other),
                })
        })
        .await
        .unwrap_or(false)
}

async fn delete(
    State(app): State<Arc<App>>,
    collection: Arc<Collection>,
    id: String,
    request: Request,
) -> Response {
    // Go's `recordDelete` rejects view collections before the rule checks.
    if collection.is_view() {
        return ApiError::bad_request("Unsupported collection type.").into_response();
    }
    let auth = auth_context(&request);
    let request_info = RequestInfo::from_http(&request, REQUEST_CONTEXT_DEFAULT);
    // PocketBase's `OnRecordDeleteRequest` stage wraps the delete pipeline
    // (`apis/record_crud.go:622`): a handler that returns without `e.Next()`
    // answers the un-written empty `200` and no row is deleted.
    let event = record_hooks::request_event(
        &app,
        &collection,
        Some(Record::with_id(Arc::clone(&collection), id.clone())),
        auth.as_ref(),
        Some(&request_info),
    );
    let default_app = Arc::clone(&app);
    record_hooks::trigger_request_chain(
        &app,
        record_hooks::RequestAction::Delete,
        event,
        move |event| {
            Box::pin(async move {
                let response =
                    delete_default(default_app, collection, id, auth, request_info).await;
                event.set_response(response);
                Ok(())
            })
        },
    )
    .await
}

/// The default work of a `DELETE /api/collections/{collection}/records/{id}`
/// request.
///
/// PocketBase's `recordDelete` body (`apis/record_crud.go:596`), run as the
/// terminal element of the [`record_hooks::trigger_request_chain`] chain: the
/// shared [`delete_record_with_rules_outcome`] pipeline enforces the rule, loads
/// and deletes the row and fires the model/record slots.
async fn delete_default(
    app: Arc<App>,
    collection: Arc<Collection>,
    id: String,
    auth: Option<AuthContext>,
    request_info: RequestInfo,
) -> Response {
    if collection.delete_rule.is_none() && !is_superuser(auth.as_ref()) {
        return only_superusers().into_response();
    }

    match Box::pin(delete_record_with_rules_outcome(
        &app,
        &collection,
        &id,
        auth.as_ref(),
        Some(&request_info),
    ))
    .await
    {
        Ok(RecordWriteOutcome::Done(())) => StatusCode::NO_CONTENT.into_response(),
        // A query-hook handler returned without `e.Next()`: no row was loaded
        // or deleted, so the request answers the un-written `200 OK`.
        Ok(RecordWriteOutcome::Skipped) => record_hooks::default_skipped_response(),
        Err(error) => error.into_response(),
    }
}

/// Applies PocketBase's delete pipeline to one record.
///
/// This is the shared core of the HTTP `DELETE
/// /api/collections/{collection}/records/{id}` handler and
/// [`crate::record_service::RecordService::delete`]. It enforces the
/// collection's `deleteRule` (a `nil` rule means "superusers only"), maps a
/// failed rule to Go's `recordFetchError` 404 distinction, loads the row and
/// runs the existing cascade delete path with the same transaction scope,
/// lock-retry schedule and realtime effect dispatch as the HTTP handler.
///
/// The HTTP handler keeps its early `nil`-rule gate and the `is_view` check so
/// the wire ordering (403 before any lookup) stays byte-identical; the
/// duplicate checks here make the service enforce the same contract.
///
/// The `on_record_delete*` hooks fire here (see [`crate::record_hooks`]): the
/// before slot after the local gates and before the delete rule check (a delete
/// writes no row, so the fields it sets on `event.record` only reach the later
/// delete events, not the cascade), the
/// success slot after the delete chain returned and the realtime effects were
/// dispatched, and the error slot on every later failure. Both HTTP and
/// [`crate::record_service::RecordService`] callers share this trigger point.
///
/// The delete unit itself runs as PocketBase's nested **chains**
/// (`on_model_delete_execute` → `on_record_delete_execute` → row delete +
/// cascade, see [`crate::record_hooks`]). A handler that returns without
/// `next()` on either chain skips the unit: the row survives and the pipeline
/// still reports success, so the endpoint answers its normal `204` while the
/// success slots fire exactly like Go's `App.Delete` does when the chain stops.
///
/// A handler that stops the `on_record_delete_query` chain before `next()`
/// skips the row lookup; this service-facing wrapper reports the normal `404`
/// (see [`RecordWriteOutcome`]), while the HTTP default uses
/// [`delete_record_with_rules_outcome`] and answers the un-written `200 OK`.
pub(crate) async fn delete_record_with_rules(
    app: &App,
    collection: &Collection,
    id: &str,
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
) -> Result<(), ApiError> {
    match delete_record_with_rules_outcome(app, collection, id, auth, request).await? {
        RecordWriteOutcome::Done(()) => Ok(()),
        RecordWriteOutcome::Skipped => Err(ApiError::not_found_row()),
    }
}

/// [`delete_record_with_rules`] with the chain-stop outcome kept visible.
///
/// The HTTP default uses this entry so a handler that returns without
/// `on_record_delete_query`'s `next()` can answer Go's un-written `200 OK`
/// instead of a `404`.
pub(crate) async fn delete_record_with_rules_outcome(
    app: &App,
    collection: &Collection,
    id: &str,
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
) -> Result<RecordWriteOutcome<()>, ApiError> {
    if collection.is_view() {
        return Err(ApiError::bad_request("Unsupported collection type."));
    }
    if collection.delete_rule.is_none() && !is_superuser(auth) {
        return Err(only_superusers());
    }

    // PocketBase's `OnRecordDelete` stage: fires after the local gates and
    // before the delete rule check. Only the target id is known here (the rule
    // is evaluated before the row is loaded), so the before/error event carries
    // that id; it is replaced with the stored row as soon as it is loaded and
    // the handler's fields are layered back on top then.
    let hook_actor = record_hooks::actor_from_auth(auth);
    let hook_context = record_hooks::request_context(auth, request);
    let mut hook_record =
        ferrobase_record::Record::with_id(Arc::new(collection.clone()), id.to_owned());
    // PocketBase's `OnRecordDelete` gives the handler the record the model
    // delete uses (`core/record_model.go:75-90`), so a mutation made here stays
    // on the record every later delete event sees. A delete writes no row: the
    // mutation reaches the model/record delete execute, success and error events
    // and never the relation cascade, which deletes the row it loaded.
    let before_record = Box::pin(record_hooks::trigger_before(
        app,
        RecordAction::Delete,
        &collection.name,
        hook_record,
        hook_actor.clone(),
        hook_context.clone(),
    ))
    .await?;
    hook_record = before_record.clone();

    // Set when the delete transaction fires the after-error slots inside its
    // scope; the outer error branch then leaves them alone (see the delete
    // pipeline's "fire once" contract).
    let error_hooks_fired = Arc::new(AtomicBool::new(false));
    // PocketBase's `OnModelDelete` is the root chain: its terminal default is
    // the delete rule check, the `OnRecordDeleteQuery` row load, the
    // `OnModelDeleteExecute` chain and the row DELETE (`core/db.go:117-178`). A
    // handler that returns without `event.next()` skips the delete while
    // `App.Delete` still reports success (`apis/record_crud.go:640-642`).
    let model_failure = record_hooks::model_chain_failure();
    let model_snapshot: Arc<Mutex<Option<Record>>> = Arc::new(Mutex::new(None));
    let delete_outcome: ChainResultSlot<(RecordWriteOutcome<()>, Record)> =
        Arc::new(Mutex::new(None));
    let body_app = app.clone();
    let body_collection = collection.clone();
    let body_id = id.to_owned();
    let body_auth = auth.cloned();
    let body_request = request.cloned();
    let body_hook_record = hook_record.clone();
    let body_before = before_record;
    let body_actor = hook_actor.clone();
    let body_context = hook_context.clone();
    let body_fired = Arc::clone(&error_hooks_fired);
    let body_snapshot = Arc::clone(&model_snapshot);
    // The after-success event exposes the row as loaded (PocketBase's
    // `e.Record.Original()`), before any before-hook mutation. The load happens
    // inside the body future, so the map travels out through a one-shot slot.
    let success_original_slot: Arc<Mutex<Option<Map<String, Value>>>> = Arc::new(Mutex::new(None));
    let success_original_body = Arc::clone(&success_original_slot);
    let delete_body: BoxedApiFuture<(RecordWriteOutcome<()>, Record)> = Box::pin(async move {
        let app = &body_app;
        let collection = &body_collection;
        let id = body_id.as_str();
        let auth = body_auth.as_ref();
        let request = body_request.as_ref();
        let mut hook_record = body_hook_record;
        let before_record = body_before;
        let hook_actor = body_actor;
        let hook_context = body_context;
        let error_hooks_fired = body_fired;
        // PocketBase hands every delete slot the same model record: a mutation
        // an `OnModelDelete` handler made before `next()` travels with the later
        // delete events and the success slots.
        if let Some(record) = body_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            hook_record = record;
        }
        if !is_superuser(auth)
            && let Some(rule) = collection
                .delete_rule
                .as_deref()
                .filter(|rule| !rule.is_empty())
        {
            match record_satisfies_rule(app, collection, id, rule, auth, request).await {
                Ok(true) => {}
                // Go loads the record with the rule as a query filter, so the raw
                // error still distinguishes "row missing" (`sql.ErrNoRows`) from
                // "row exists but is not deletable" (nil raw data).
                Ok(false) => {
                    return Err(if record_exists(app, collection, id).await {
                        ApiError::not_found()
                    } else {
                        ApiError::not_found_row()
                    });
                }
                Err(error) => return Err(ApiError::bad_request(error)),
            }
        }

        // PocketBase's `OnRecordDeleteQuery` stage: the delete rule was evaluated
        // and the row lookup is about to run. The trigger lives in this shared
        // pipeline, so the HTTP handler and `RecordService::delete` share it
        // (the service path has no request and uses the default context). The
        // handler gets the real `SelectQuery` (id predicate + delete rule +
        // LIMIT 1) and its field resolver; the delete rule is AND-ed into that
        // query exactly like PocketBase's `FindRecordById` `ruleFunc`
        // (`apis/record_crud.go:580-601`), so a handler cannot escape it by
        // mutating the handle. The `record_satisfies_rule` check above stays as
        // the first gate. A handler condition that matches no row follows
        // `recordFetchError` and is reported as the normal 404.
        //
        // The point read is the chain's terminal element
        // (`point_read_with_query_hook`): `next()` executes it with the query
        // the handler left; a handler that returns without `next()` stops the
        // chain before anything is read, so the whole delete is skipped.
        let existing = if app.hooks().on_record_delete_query.is_empty() {
            let statement = record_select_statement_with_condition(
                collection, id, None, None, None,
            )
            .map_err(|error| {
                tracing::warn!(%error, "load record for delete query build failed");
                ApiError::internal("Something went wrong while processing your request.")
            })?;
            let collection_for_query = Arc::new(collection.clone());
            let existing = app
                .db()
                .with_conn_retry(move |conn| {
                    query_one(
                        conn,
                        &statement.sql,
                        &dbx_bind_values(&statement),
                        &collection_for_query,
                    )
                })
                .await;
            match existing {
                Ok(Some(record)) => record.to_api_map(),
                Ok(None) => return Err(ApiError::not_found_row()),
                Err(error) => {
                    tracing::warn!(%error, "load record for delete failed");
                    return Err(record_fetch_db_error(error));
                }
            }
        } else {
            let collections = app.collections();
            let (rule_sql, rule_params) = if is_superuser(auth) {
                (String::new(), Vec::new())
            } else {
                match rule_clause(
                    collection,
                    collections.as_slice(),
                    collection.delete_rule.as_deref(),
                    auth,
                    request,
                ) {
                    Ok(clause) => clause,
                    Err(error) => return Err(ApiError::bad_request(error)),
                }
            };
            let rule = Some((rule_sql.as_str(), rule_params.as_slice()));
            match point_read_with_query_hook(
                app,
                &Arc::new(collection.clone()),
                id,
                rule,
                record_hooks::QueryAction::Delete,
                auth,
                request,
            )
            .await?
            {
                None => return Ok((RecordWriteOutcome::Skipped, hook_record)),
                Some(Some(record)) => record.to_api_map(),
                Some(None) => return Err(ApiError::not_found_row()),
            }
        };
        // From here on the stored row is known, so the success and late error
        // events see the full record instead of just its id. The before slot's
        // mutation is layered on top: PocketBase gives every delete event the
        // same `*core.Record`, and the before event here started from the
        // id-only record, so the fields it carries are exactly the ones the
        // handler set. The cascade below keeps using `existing` — a delete
        // removes the row it loaded, whatever the hooks changed on the event.
        if !app.hooks().on_record_delete_success.is_empty() {
            *success_original_body
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(existing.clone());
        }
        let mut hook_row = existing.clone();
        record_hooks::apply_hook_record(collection, &mut hook_row, &before_record);
        if let Some(record) = record_hooks::stored_record(collection, &hook_row) {
            hook_record = record;
        }
        // PocketBase nests the delete unit inside two chains
        // (`core/db.go:117-129`, `core/record_model.go:436-448`):
        // `OnModelDeleteExecute`'s terminal default triggers the
        // `OnRecordDeleteExecute` chain, whose terminal default is the row
        // `DELETE` plus `cascadeRecordDelete`. A handler that returns without
        // `next()` skips that default, so the row survives while `App.Delete`
        // still reports success (the endpoint answers its normal `204`,
        // `apis/record_crud.go:640-642`). Both defaults share
        // `error_hooks_fired`/`DeleteErrorContext` so the after-error slots still
        // fire exactly once, from the transaction that owns the failure.
        //
        // The chain hooks speak `ferrobase_core::Error`, while a delete failure
        // is an [`ApiError`] that must keep its status, envelope and driver text.
        // The default body therefore stores the failure in a one-shot slot and
        // returns `Ok(())` (the same shape as the point-read query chain, see
        // [`point_read_with_query_hook`]); the slot is read after the chains and
        // its error wins over the chain's own success.
        let delete_failure: Arc<Mutex<Option<ApiError>>> = Arc::new(Mutex::new(None));
        let delete_error = DeleteErrorContext {
            record: Some(hook_record.clone()),
            actor: hook_actor.clone(),
            context: hook_context.clone(),
        };
        let body_app = app.clone();
        let body_collection = collection.clone();
        let body_existing = existing;
        let body_record = hook_record.clone();
        let body_actor = hook_actor.clone();
        let body_context = hook_context.clone();
        let body_error = delete_error.clone();
        let body_fired = Arc::clone(&error_hooks_fired);
        let body_failure = Arc::clone(&delete_failure);
        let chained_record = Box::pin(record_hooks::trigger_model_delete_execute(
            app,
            hook_record.clone(),
            move |event| {
                let app = body_app.clone();
                let collection = body_collection.clone();
                let existing = body_existing.clone();
                let record = body_record.clone();
                let actor = body_actor.clone();
                let context = body_context.clone();
                let error = body_error.clone();
                let fired = Arc::clone(&body_fired);
                let failure = Arc::clone(&body_failure);
                Box::pin(async move {
                    // A model handler that called `next()` may have rewritten the
                    // model; the record slot sees the same value (PocketBase
                    // shares one `*core.Record` across both event families).
                    let record = event.model.as_record().cloned().unwrap_or(record);
                    let app_for_default = app.clone();
                    let collection_for_default = collection.clone();
                    let existing_for_default = existing.clone();
                    let error_for_default = error.clone();
                    let fired_for_default = Arc::clone(&fired);
                    let failure_for_default = Arc::clone(&failure);
                    let chained = Box::pin(record_hooks::trigger_delete_execute(
                        &app,
                        &collection,
                        record,
                        actor,
                        context,
                        move |_event| {
                            let app = app_for_default.clone();
                            let collection = collection_for_default.clone();
                            let existing = existing_for_default.clone();
                            let error = error_for_default.clone();
                            let fired = Arc::clone(&fired_for_default);
                            let failure = Arc::clone(&failure_for_default);
                            Box::pin(async move {
                                if let Err(error) = Box::pin(run_delete_unit(
                                    &app,
                                    &collection,
                                    &existing,
                                    error,
                                    &fired,
                                ))
                                .await
                                {
                                    *failure
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                        Some(error);
                                }
                                Ok(())
                            })
                        },
                    ))
                    .await;
                    let record = match chained {
                        Ok(record) => record,
                        // A record-hook abort keeps its mapped envelope and skips
                        // the record hand-back (the model event keeps the loaded
                        // record).
                        Err(error) => {
                            *failure
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error);
                            return Ok(());
                        }
                    };
                    // PocketBase hands the record and model delete execute slots
                    // the same `*core.Record`: a record-handler mutation reaches
                    // the model event (and the success slot that reads it) too.
                    event.model = ModelValue::Record(record);
                    Ok(())
                })
            },
        ));
        hook_record = match chained_record.await {
            Ok(record) => record,
            // A model-hook abort: the chain's mapped envelope wins over the
            // default body's own failure (Go keeps the handler's error).
            Err(error) => return Err(error),
        };
        if let Some(error) = delete_failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            return Err(error);
        }
        Ok((RecordWriteOutcome::Done(()), hook_record))
    });
    let delete_body_cell = Arc::new(Mutex::new(Some(delete_body)));
    let deleted: Result<RecordWriteOutcome<()>, ApiError> = {
        let terminal_body = Arc::clone(&delete_body_cell);
        let terminal_outcome = Arc::clone(&delete_outcome);
        let terminal_failure = Arc::clone(&model_failure);
        let terminal_snapshot = Arc::clone(&model_snapshot);
        let run = Box::pin(record_hooks::trigger_model_write_chain(
            app,
            RecordAction::Delete,
            hook_record.clone(),
            Arc::clone(&model_failure),
            move |event| {
                let body = Arc::clone(&terminal_body);
                let outcome = Arc::clone(&terminal_outcome);
                let failure = Arc::clone(&terminal_failure);
                let snapshot = Arc::clone(&terminal_snapshot);
                let model_record = event.model.as_record().cloned();
                Box::pin(async move {
                    *snapshot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = model_record;
                    let body = body
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take()
                        .expect("the delete body runs once");
                    let result = body.await;
                    let chained = match &result {
                        Ok(_) => Ok(()),
                        Err(error) => {
                            store_chain_failure(&failure, error);
                            Err(record_hooks::api_error_to_core(error))
                        }
                    };
                    *outcome
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
                    chained
                })
            },
        ))
        .await;
        match run {
            Err(error) => Err(error),
            Ok(run) => match take_chain_result(&delete_outcome) {
                Some(result) => {
                    if let Ok((_, record)) = &result {
                        hook_record = record.clone();
                    }
                    result.map(|(outcome, _)| outcome)
                }
                None => {
                    // Go's `App.Delete` returned the handler's `nil`: the row
                    // survives and the endpoint answers its normal `204`.
                    hook_record = run.record;
                    Ok(RecordWriteOutcome::Done(()))
                }
            },
        }
    };

    match deleted {
        Ok(RecordWriteOutcome::Done(())) => {
            // Record success first, then the model after-success slot: the
            // record proxy sits at priority `-99` on the model chain
            // (`core/record_model.go:256`, `tools/hook/hook.go:98-100`). A
            // nested delete defers both slots to the outer commit.
            let success_original = success_original_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            Box::pin(fire_write_success(
                app,
                RecordAction::Delete,
                collection,
                hook_record,
                success_original,
                hook_actor,
                hook_context,
            ))
            .await;
            Ok(RecordWriteOutcome::Done(()))
        }
        // The query-hook chain stopped before the default read: nothing was
        // read or deleted, so no success/error slot fires.
        Ok(RecordWriteOutcome::Skipped) => Ok(RecordWriteOutcome::Skipped),
        Err(error) => {
            // A pre-transaction failure (model before/execute, rule, lookup)
            // still fires the slots here on the pooled app; a cascade failure
            // already fired them inside the delete transaction with the scoped
            // app.
            if !error_hooks_fired.load(Ordering::SeqCst) {
                Box::pin(fire_write_error_hooks(
                    app,
                    RecordAction::Delete,
                    collection,
                    Some(hook_record),
                    hook_actor,
                    hook_context,
                    &error,
                ))
                .await;
            }
            Err(error)
        }
    }
}

/// Runs the delete unit: the row `DELETE`, its relation cascade and the
/// realtime dispatch.
///
/// This is the terminal default of the nested delete chains (see
/// [`delete_record_with_rules_outcome`]): PocketBase's `onRecordDeleteExecute`
/// runs the row delete and the relation cascade inside one transaction
/// (`core/record_model.go:1490-1513`), and `on_model_delete_execute` handlers
/// reach it only through `e.Next()`. A handler that returns without `next()`
/// therefore skips this body and the row survives.
///
/// A batch item already runs in the batch transaction (and buffers its realtime
/// effects there), so only a standalone DELETE opens its own scope. A busy/locked
/// failure retries the whole unit with PocketBase's `execLockRetry` schedule: the
/// failed scope is rolled back before the backoff, so nothing is half-deleted.
async fn run_delete_unit(
    app: &App,
    collection: &Collection,
    existing: &Map<String, Value>,
    error_context: DeleteErrorContext,
    error_hooks_fired: &Arc<AtomicBool>,
) -> Result<(), ApiError> {
    let in_scope = app.db().in_transaction_scope();
    // The after-error slots fire inside the delete transaction, before the
    // rollback decision, with the scoped app: a handler sees the uncommitted
    // cascade (the row is already gone) while the transaction is still open. The
    // flag stops the outer error branch from firing the same slots again.
    let mut attempt = 0;
    let outcome = loop {
        let will_retry = !in_scope && attempt < LOCK_RETRY_MAX_ATTEMPTS;
        let result = Box::pin(delete_in_transaction(
            app,
            collection,
            existing,
            error_context.clone(),
            error_hooks_fired,
            will_retry,
        ))
        .await;
        match result {
            Ok(effects) => break Ok(effects),
            Err(error) => {
                // A nested batch transaction is retried by the batch owner, so
                // only a standalone delete owns its retry budget.
                if will_retry && error.is_lock_error() {
                    attempt += 1;
                    tokio::time::sleep(ferrobase_db::lock_retry_delay(attempt)).await;
                    continue;
                }
                break Err(error);
            }
        }
    };

    let effects = match outcome {
        Ok(effects) => effects,
        Err(error) => {
            // Go maps every delete/cascade error to the same 400 envelope.
            if error.is_lock_error() {
                note_lock_contention();
            }
            tracing::warn!(%error, "delete record failed");
            return Err(delete_failure(&error));
        }
    };

    // Every effect is deferred when the delete joined the batch transaction or a
    // nested app-owned transaction: the batch queue flushes after its commit,
    // the transaction completion runs in registration order on commit and is
    // dropped on rollback.
    for effect in effects {
        dispatch_or_apply_realtime_effect(app, effect).await;
    }
    Ok(())
}

/// The `400 Failed to delete record. ...` envelope for a cascade failure.
fn delete_failure(error: &crate::cascade::CascadeError) -> ApiError {
    crate::hook_errors::with_driver_error(ApiError::bad_request(DELETE_FAILED_MESSAGE), error)
}

/// The hook payload a failed delete reports through the after-error slots.
///
/// Bundled so the write helper's signature stays within clippy's argument
/// budget; it is cloned for every retry attempt.
#[derive(Clone)]
struct DeleteErrorContext {
    /// The record the delete attempted (the stored row once it was loaded).
    record: Option<Record>,
    /// Authenticated actor, `None` for an anonymous caller.
    actor: Option<Actor>,
    /// Request metadata for the record error event.
    context: RequestContext,
}

/// Runs one DELETE unit (the row and its relation cascade) inside a
/// transaction-bound app view.
///
/// A standalone `DELETE` opens its own `BEGIN IMMEDIATE` scope; inside
/// `POST /api/batch` the call joins the batch transaction instead (the ambient
/// scope already routes the task's database calls). Either way the app handed
/// to the cascade is [`App::is_transactional`], so the after-error slots fire
/// **inside** that transaction, before the rollback decision
/// (`core/db.go:337-372`): a handler sees the uncommitted cascade (the row is
/// already deleted) and can compensate in the same unit of work.
///
/// A retryable lock failure is not a terminal failure — the caller owns the
/// whole-unit retry loop — so the slots stay silent on that attempt.
async fn delete_in_transaction(
    app: &App,
    collection: &Collection,
    existing: &Map<String, Value>,
    error_context: DeleteErrorContext,
    error_hooks_fired: &Arc<AtomicBool>,
    retry_budget_left: bool,
) -> Result<Vec<RealtimeEffect>, crate::cascade::CascadeError> {
    let fired = Arc::clone(error_hooks_fired);
    // The delete handler already owns the whole-unit retry loop (`attempt` in
    // `run_delete_unit`), so the scope start must not retry the
    // BEGIN on its own: a busy lock has to reach that loop immediately, exactly
    // like the pre-ticket `begin_transaction_scope` call did.
    Box::pin(app.transaction_scoped_with_begin_retries(
        |tx_app| async move {
            match Box::pin(crate::cascade::delete_record(
                tx_app.as_ref(),
                collection,
                existing,
            ))
            .await
            {
                Ok(effects) => Ok(effects),
                Err(error) => {
                    // A retryable lock error is replayed by the caller, so the
                    // operation is not reported as failed yet.
                    if !(retry_budget_left && error.is_lock_error()) {
                        let failure = delete_failure(&error);
                        Box::pin(fire_write_error_hooks(
                            tx_app.as_ref(),
                            RecordAction::Delete,
                            collection,
                            error_context.record,
                            error_context.actor,
                            error_context.context,
                            &failure,
                        ))
                        .await;
                        fired.store(true, Ordering::SeqCst);
                    }
                    Err(error)
                }
            }
        },
        |error| {
            tracing::warn!(%error, "delete transaction failed");
            crate::cascade::CascadeError::from(error)
        },
        0,
    ))
    .await
}

fn require_rule(
    collection: &Collection,
    rule: Option<&str>,
    auth: Option<&AuthContext>,
) -> Result<(), ApiError> {
    if is_superuser(auth) {
        return Ok(());
    }
    if rule.is_none() {
        return Err(only_superusers());
    }
    let _ = collection;
    Ok(())
}

fn only_superusers() -> ApiError {
    ApiError::forbidden("Only superusers can perform this action.")
}

/// Enforces the collection `createRule` before a record is inserted.
///
/// This is Go's `recordCreate` create-rule block: it runs for every
/// non-superuser once the submitted data has been loaded into the record, and
/// only when the rule is non-empty (`nil` is the "superusers only" gate handled
/// by the caller, `""` means public). The rule is evaluated against a one-row
/// export of the submitted record — Go's `WITH <dummy> AS (SELECT ...)` — so
/// `@request.*` macros, relation paths and `@collection.*` joins resolve
/// exactly like the list/view rules. A failing (or unbuildable) rule is
/// PocketBase's `400 {"data":{},"message":"Failed to create record."}`.
async fn ensure_create_rule(
    app: &App,
    collection: &Collection,
    data: &Map<String, Value>,
    submitted_id: Option<&str>,
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
) -> Result<(), ApiError> {
    if is_superuser(auth) {
        return Ok(());
    }
    let Some(rule) = collection.create_rule.as_deref() else {
        return Err(only_superusers());
    };
    if rule.is_empty() {
        return Ok(());
    }

    let collections = app.collections();
    let (rule_sql, rule_values) =
        compile_expression(collection, collections.as_slice(), rule, auth, request).map_err(
            |error| {
                // Go wraps the build error in a `BadRequestError` whose detail is
                // never exposed to the client.
                tracing::warn!(%error, "create rule build failed");
                ApiError::bad_request("Failed to create record.")
            },
        )?;

    let statement = create_rule_dummy_row(collection, data, submitted_id, &rule_sql, &rule_values)
        .map_err(|error| {
            tracing::warn!(%error, "create rule query build failed");
            ApiError::bad_request("Failed to create record.")
        })?;
    let values = dbx_bind_values(&statement);
    let sql = statement.sql;
    let matched = app
        .db()
        .with_conn_retry(move |conn| {
            conn.query_row(&sql, params_from_iter(values.iter()), |row| {
                row.get::<_, i64>(0)
            })
        })
        .await
        .map_err(|error| {
            tracing::warn!(%error, "create rule query failed");
            ApiError::bad_request("Failed to create record.")
        })?;

    if matched > 0 {
        Ok(())
    } else {
        Err(ApiError::bad_request("Failed to create record."))
    }
}

/// Builds Go's dummy create-rule row (`WITH <collection> AS (SELECT ...)`).
///
/// Go exports the loaded record (`Record.DBExport`) into a one-row CTE before
/// the insert, so the rule sees the submitted values and `NULL` for fields that
/// were not submitted. Two values are forced like in `recordCreate`: a missing
/// record id becomes `__temp_id__<random>` and the auth `verified` flag is
/// unset so a create rule cannot be satisfied by manage-access flags.
///
/// The renderer keeps the exact bind order the raw statement had: every field
/// value first (in collection field order), then the rule fragment through
/// [`RawExpr`] so its anonymous `?` placeholders continue the same `?N`
/// sequence. [`Query::count_row`] owns the derived-row and `COUNT(*)` skeleton;
/// only trusted identifiers are interpolated.
fn create_rule_dummy_row(
    collection: &Collection,
    data: &Map<String, Value>,
    submitted_id: Option<&str>,
    rule_sql: &str,
    rule_values: &[SqlValue],
) -> Result<SqlExpr, ferrobase_dbx::DbxError> {
    let is_auth = collection.collection_type == ferrobase_schema::CollectionType::Auth;
    let mut columns = Vec::with_capacity(collection.fields.len());
    for field in &collection.fields {
        let value = if field.name == "id" {
            submitted_id.map_or_else(
                || {
                    Value::String(format!(
                        "__temp_id__{}",
                        ferrobase_auth::random::random_string(6)
                    ))
                },
                |id| Value::String(id.to_owned()),
            )
        } else if field.name == "verified" && is_auth {
            Value::Bool(false)
        } else {
            data.get(&field.name).cloned().unwrap_or(Value::Null)
        };
        columns.push((
            field.name.clone(),
            sql_value_to_json(&field_to_sql(field, value)),
        ));
    }
    Query::count_row(
        collection.name.clone(),
        columns,
        RawExpr::new(
            rule_sql.to_owned(),
            rule_values.iter().map(sql_value_to_json).collect(),
        ),
    )
    .to_sql()
}

pub(crate) async fn record_satisfies_rule(
    app: &App,
    collection: &Collection,
    id: &str,
    rule: &str,
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
) -> Result<bool, String> {
    let collections = app.collections();
    let (rule_sql, values) =
        compile_expression(collection, collections.as_slice(), rule, auth, request)?;
    record_satisfies_expression(app, collection, id, &rule_sql, values).await
}

/// `SELECT id ... WHERE (<manageRule>) AND id IN (...)`.
///
/// The rule fragment is a `RawExpr` so its `?` placeholders start the bind
/// sequence; `is_in` continues it with one bound id per requested record.
fn managed_record_ids_statement(
    collection: &Collection,
    rule_sql: &str,
    rule_values: &[SqlValue],
    ids: &[String],
) -> Result<SqlExpr, ferrobase_dbx::DbxError> {
    let expression = And::new(vec![
        Box::new(RawExpr::new(
            format!("({rule_sql})"),
            rule_values.iter().map(sql_value_to_json).collect(),
        )),
        Box::new(is_in(
            "id",
            ids.iter().cloned().map(Value::String).collect(),
        )),
    ]);
    SelectQuery::new(&["id"])
        .from_table(collection.name.clone())
        .where_(expression)
        .to_sql()
}

/// Evaluates the auth collection `manageRule` for a batch of record ids.
///
/// Mirrors the single query `autoResolveRecordsFlags` runs to decide which
/// records a manager may see with their email (Go selects the managed ids in
/// one pass). An absent/empty manage rule manages nothing.
pub(crate) async fn managed_record_ids(
    app: &App,
    collection: &Collection,
    ids: &[String],
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
) -> Result<std::collections::HashSet<String>, String> {
    let rule = collection
        .options
        .as_auth()
        .ok()
        .and_then(|options| options.manage_rule.clone())
        .filter(|rule| !rule.is_empty());

    let Some(rule) = rule else {
        return Ok(std::collections::HashSet::new());
    };
    if ids.is_empty() {
        return Ok(std::collections::HashSet::new());
    }

    let collections = app.collections();
    let (rule_sql, rule_values) =
        compile_expression(collection, collections.as_slice(), &rule, auth, request)?;
    let statement = managed_record_ids_statement(collection, &rule_sql, &rule_values, ids)
        .map_err(|error| error.to_string())?;
    let values = dbx_bind_values(&statement);
    let sql = statement.sql;

    app.db()
        .with_conn_retry(move |conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(values.iter()), |row| {
                row.get::<_, String>(0)
            })?;
            rows.collect()
        })
        .await
        .map_err(|error| error.to_string())
}

/// Evaluates a subscription collection rule against the record row with the
/// subscription's mock request data (`@request.headers.*`, `@request.query.*`,
/// `@request.method = "GET"` and `@request.context = "realtime"`).
async fn record_satisfies_rule_with_options(
    app: &App,
    collection: &Collection,
    id: &str,
    rule: &str,
    auth: Option<&AuthContext>,
    options: &ferrobase_realtime::SubscriptionOptions,
) -> Result<bool, String> {
    let collections = app.collections();
    let request_info = RequestInfo::from_subscription(options);
    let (rule_sql, values) = compile_expression(
        collection,
        collections.as_slice(),
        rule,
        auth,
        Some(&request_info),
    )?;
    record_satisfies_expression(app, collection, id, &rule_sql, values).await
}

/// Evaluates a subscription `?filter=` against the record row.
///
/// This is Go's `realtimeCanAccessRecord` filter branch: the filter is compiled
/// with the same resolver as the collection rules and AND-ed with the record id
/// lookup, so `@request.auth.*` macros see the subscription client's auth and
/// `@request.headers.*` sees the subscription options.
///
/// Unlike collection rules, the subscription filter is always built with
/// `allowHiddenFields=false` (`core.NewRecordFieldResolver(..., false)` in
/// `realtimeCanAccessRecord`): a hidden field reference or a join to a
/// collection without a `listRule` fails the compilation, so the event is
/// denied for guests and superusers alike. This matches the REST client
/// `?filter=`/`?sort=` gating, except that the realtime branch drops the event
/// instead of returning the 400 envelope.
async fn record_satisfies_filter(
    app: &App,
    collection: &Collection,
    id: &str,
    filter: &str,
    auth: Option<&AuthContext>,
    options: &ferrobase_realtime::SubscriptionOptions,
) -> Result<bool, String> {
    let collections = app.collections();
    let request_info = RequestInfo::from_subscription(options);
    let (filter_sql, values) = compile_with_options(
        collection,
        collections.as_slice(),
        filter,
        auth,
        Some(&request_info),
        REQUEST_CONTEXT_REALTIME,
        false,
    )
    .map_err(|error| error.to_string())?;
    record_satisfies_expression(app, collection, id, &filter_sql, values).await
}

/// `SELECT COUNT(*) ... WHERE id = ?1 AND (<rule or filter>)`.
///
/// `SelectQuery::to_count_sql` owns the aggregate skeleton. The predicate is
/// the id `HashExp` followed by the rule/filter `RawExpr`, which keeps the
/// original bind order (id first, then rule values).
fn record_satisfies_statement(
    collection: &Collection,
    id: &str,
    expression_sql: &str,
    values: &[SqlValue],
) -> Result<SqlExpr, ferrobase_dbx::DbxError> {
    SelectQuery::new(&["*"])
        .from_table(collection.name.clone())
        .where_(And::new(vec![
            Box::new(HashExp::new(dbx_params([("id", json!(id))]))),
            Box::new(RawExpr::new(
                format!("({expression_sql})"),
                values.iter().map(sql_value_to_json).collect(),
            )),
        ]))
        .to_count_sql()
}

async fn record_satisfies_expression(
    app: &App,
    collection: &Collection,
    id: &str,
    expression_sql: &str,
    values: Vec<SqlValue>,
) -> Result<bool, String> {
    let statement = record_satisfies_statement(collection, id, expression_sql, &values)
        .map_err(|error| error.to_string())?;
    let values = dbx_bind_values(&statement);
    let sql = statement.sql;
    app.db()
        .with_conn_retry(move |conn| {
            conn.query_row(&sql, params_from_iter(values.iter()), |row| {
                row.get::<_, i64>(0)
            })
        })
        .await
        .map(|count| count > 0)
        .map_err(|err| err.to_string())
}

fn compile_rule(
    collection: &Collection,
    collections: &[Collection],
    rule: &str,
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
) -> Result<(String, Vec<SqlValue>), String> {
    compile_expression(collection, collections, rule, auth, request)
}

/// Validates a collection API rule / auth option rule.
///
/// Mirrors PocketBase's `collectionValidator.checkRule`: the rule is parsed and
/// resolved against the collection schema (including hidden fields), so a typo
/// such as `bad &&` or an unknown column is rejected on save instead of
/// producing broken record endpoints later.
pub(crate) fn validate_rule(
    collection: &Collection,
    collections: &[Collection],
    rule: &str,
) -> Result<(), String> {
    compile_with_options(
        collection,
        collections,
        rule,
        None,
        None,
        REQUEST_CONTEXT_DEFAULT,
        true,
    )
    .map(|_| ())
    .map_err(|error| go_rule_error(&error))
}

/// Renders a rule parse/resolve error the way Go's `fexpr` parser does.
///
/// Go's parser exposes the raw error verbatim inside
/// `collectionValidator.checkRule`'s `Invalid rule. Raw error: ...` message;
/// Ferrobase's parser reports the same situations with an extra byte offset,
/// which [`FilterError::go_message`] strips.
fn go_rule_error(error: &FilterError) -> String {
    error.go_message()
}

/// Compiles a rule or `?filter=` expression with the schema-aware resolver.
///
/// Relation paths (`author.name`), back relations (`comments_via_post.text`),
/// `@collection.*` joins and `@request.auth.*` relation paths are compiled to
/// correlated `EXISTS` subqueries, so the surrounding query needs no extra
/// joins and returns no duplicate rows.
///
/// The request's `context` is bound to `@request.context` (`"default"` for
/// normal API requests, `"expand"` for relation expansion and `"realtime"` for
/// subscriptions). Collection rules always allow hidden fields.
fn compile_expression(
    collection: &Collection,
    collections: &[Collection],
    expression: &str,
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
) -> Result<(String, Vec<SqlValue>), String> {
    let context = request.map_or(REQUEST_CONTEXT_DEFAULT, |info| info.context.as_str());
    compile_with_options(
        collection,
        collections,
        expression,
        auth,
        request,
        context,
        true,
    )
    .map_err(|error| error.to_string())
}

/// Compiles a client `?filter=` parameter.
///
/// Go constructs the resolver with `allowHiddenFields=true` for rules and then
/// calls `SetAllowHiddenFields(requestInfo.HasSuperuserAuth())` right before
/// parsing `?filter=`/`?sort=`. A hidden field therefore makes the whole
/// request fail with the generic 400 envelope (the resolver detail is never
/// exposed).
fn compile_client_filter(
    collection: &Collection,
    collections: &[Collection],
    expression: &str,
    auth: Option<&AuthContext>,
    request: &RequestInfo,
    allow_hidden_fields: bool,
) -> Result<(String, Vec<SqlValue>), ApiError> {
    compile_with_options(
        collection,
        collections,
        expression,
        auth,
        Some(request),
        REQUEST_CONTEXT_DEFAULT,
        allow_hidden_fields,
    )
    .map_err(client_filter_error)
}

/// Maps a client `?filter=` compilation error to Go's response envelope.
///
/// Go wraps every `searchProvider.Parse`/`Exec` error with
/// `BadRequestError("", err)`; the empty message is normalized to the generic
/// text and `safeErrorsData` serializes the wrapped error as `{}`, so the
/// parser detail never reaches the client. The request log still records
/// `apiErr.RawData()` — the raw error text — as the `details` attribute.
fn client_filter_error(error: FilterError) -> ApiError {
    ApiError::bad_request(GENERIC_BAD_REQUEST).with_raw_data(Value::String(error.go_message()))
}

/// A compiled client `?sort=` clause.
struct ClientSort {
    /// Trusted resolver `ORDER BY` terms, in call order. `ListQuery` renders
    /// them verbatim because they are not always plain column names
    /// (`RANDOM()`, `"_rowid_" ASC`, `"alias"."column" ASC`).
    order_by: Vec<String>,
    joins: Vec<RelationJoin>,
    /// Joined-collection `listRule`s registered by dotted sort paths. Go's
    /// `RecordFieldResolver.UpdateQuery` ANDs them into the same query that
    /// carries the joins, so they also narrow the count query.
    constraints: Vec<RelationConstraint>,
}

impl ClientSort {
    /// The resolver joins as dbx join steps, so the list statement owns the
    /// `LEFT JOIN` rendering instead of the API crate.
    fn dbx_joins(&self) -> impl Iterator<Item = Join> + '_ {
        self.joins
            .iter()
            .map(|join| Join::new(join.table.clone(), join.alias.clone(), join.on.clone()))
    }
}

/// Builds the record-list page/count statement.
///
/// Dotted relation sorts append the resolver's `LEFT JOIN`s, exactly like Go's
/// `RecordFieldResolver.UpdateQuery`. The base table is selected explicitly so
/// joined columns never leak into the serialized record.
///
/// Any join (single relation, multi relation, back relation, `@collection`)
/// makes Go call `updateQueryWithDeduplicateConstraint`, turning the page query
/// into `SELECT DISTINCT base.* ... ORDER BY joined.field`. That is not
/// cosmetic: a multi-valued relation or back-relation join produces one row per
/// related record, so without DISTINCT a page is padded with duplicates of
/// earlier base records while other base records are pushed past the LIMIT and
/// never returned on any page at all.
///
/// The sort key SQLite derives from the deduplicated row is Go's contract as
/// well (a forward multi-relation orders by the first related record, i.e. the
/// first id of the stored relation array; a back-relation orders by the
/// aggregated related value), so reproducing the exact DISTINCT shape is what
/// keeps ASC/DESC, multi-key and cross-page order identical.
///
/// [`ListQuery`] renders the structural pieces (base projection, DISTINCT,
/// resolver joins, raw ORDER BY) and numbers the filter values before the bound
/// `LIMIT`/`OFFSET`, so every value still reaches SQLite as a parameter.
fn list_statement(
    collection: &Collection,
    sort: &ClientSort,
    filter: Option<Box<dyn Expression>>,
    per_page: usize,
    offset: usize,
) -> ListQuery {
    let mut query = ListQuery::new(collection.name.clone())
        .with_distinct(!sort.joins.is_empty())
        .joins(sort.dbx_joins())
        .order_by_terms(sort.order_by.iter().cloned())
        .limit(per_page)
        .offset(offset);
    if let Some(filter) = filter {
        query = query.where_(filter);
    }
    query
}

/// The page/count renderers a record list needs from its query shape.
///
/// The default path keeps the [`ListQuery`] wrapper; the hook path hands the
/// endpoint a [`SelectQuery`] handle. Both render through the same dbx code, so
/// this trait lets the endpoint render either without duplicating the error
/// mapping.
trait ListStatements {
    fn render_page(&self) -> ferrobase_dbx::Result<SqlExpr>;
    fn render_count(&self) -> ferrobase_dbx::Result<SqlExpr>;
}

impl ListStatements for ListQuery {
    fn render_page(&self) -> ferrobase_dbx::Result<SqlExpr> {
        self.to_sql()
    }

    fn render_count(&self) -> ferrobase_dbx::Result<SqlExpr> {
        self.to_count_sql()
    }
}

impl ListStatements for SelectQuery {
    fn render_page(&self) -> ferrobase_dbx::Result<SqlExpr> {
        self.to_sql()
    }

    fn render_count(&self) -> ferrobase_dbx::Result<SqlExpr> {
        self.to_count_sql()
    }
}

/// A rendered list statement: SQL text plus its bound values.
type RenderedStatement = (String, Vec<SqlValue>);

/// The materialised page a chained list-query read produced.
///
/// The chained default executes the page and count statements itself, so the
/// response facets (the normalized provider `page`/`perPage`, or the handle's
/// own window when a handler wrote it) and `totalItems` are captured with the
/// rows: a handler that keeps editing the event after `next()` cannot change
/// what already ran.
struct ListQueryRead {
    /// Rows the page statement returned, hydrated against the collection.
    items: Vec<Record>,
    /// `totalItems`, or `-1` when the count statement was skipped
    /// (`?skipTotal=1`, PocketBase's sentinel).
    total: i64,
    /// Response `page`: the normalized provider page, or the handle's encoded
    /// page when a handler changed the query's `LIMIT`/`OFFSET`.
    page: usize,
    /// Response `perPage`: the normalized provider page size, or the handle's
    /// encoded page size when a handler changed the query's `LIMIT`/`OFFSET`.
    per_page: usize,
}

/// Executes a rendered page/count pair and materialises the page rows.
///
/// Shared by the chained default (which runs it inside `next()`) and the
/// no-hook path (which runs it right after building the query), so both keep the
/// same SQL, the same count-then-page order and the same error envelopes.
async fn read_list_page(
    app: &App,
    collection: &Collection,
    statements: (RenderedStatement, RenderedStatement),
    skip_total: bool,
    page: usize,
    per_page: usize,
) -> Result<ListQueryRead, ApiError> {
    let ((select_sql, page_values), (count_sql, count_values)) = statements;
    let collection_for_query = Arc::new(collection.clone());
    let result = app
        .db()
        .with_conn_retry(move |conn| {
            let total: i64 = if skip_total {
                -1
            } else {
                conn.query_row(&count_sql, params_from_iter(count_values.iter()), |row| {
                    row.get(0)
                })?
            };
            let items = query_records(conn, &select_sql, &page_values, &collection_for_query)?;
            Ok((total, items))
        })
        .await;
    match result {
        Ok((total, items)) => Ok(ListQueryRead {
            items,
            total,
            page,
            per_page,
        }),
        Err(error) => {
            tracing::warn!(%error, "list records failed");
            // Go's list handler wraps the provider error with
            // `e.BadRequestError("", err)`: a query-timeout cancellation and
            // the phantom-cache collection's missing table are both 400 with
            // the generic message (the raw error goes to the log).
            if error.is_query_timeout() || error.is_missing_table() {
                return Err(ApiError::bad_request(GENERIC_BAD_REQUEST)
                    .with_raw_data(json!(error.to_string())));
            }
            Err(ApiError::internal(
                "Something went wrong while processing your request.",
            ))
        }
    }
}

/// Renders the list page and count statements, mapping a dbx build failure to
/// the generic `500` envelope.
fn render_list_statements<Q: ListStatements>(
    query: &Q,
) -> Result<(RenderedStatement, RenderedStatement), ApiError> {
    let (select_sql, page_values) = match query.render_page() {
        Ok(expression) => {
            let values = dbx_bind_values(&expression);
            (expression.sql, values)
        }
        Err(error) => {
            tracing::warn!(%error, "list select build failed");
            return Err(ApiError::internal(
                "Something went wrong while processing your request.",
            ));
        }
    };
    // Go's provider counts `COUNT(DISTINCT table.id)`; this keeps `totalItems`
    // stable when a multi-value relation sort duplicates rows. The sort joins
    // are included because a sort-path `listRule` constraint in the filter
    // references their aliases (Go's count query is a clone of the data query
    // before pagination, so it carries the same joins).
    let (count_sql, count_values) = match query.render_count() {
        Ok(expression) => {
            let values = dbx_bind_values(&expression);
            (expression.sql, values)
        }
        Err(error) => {
            tracing::warn!(%error, "list count build failed");
            return Err(ApiError::internal(
                "Something went wrong while processing your request.",
            ));
        }
    };
    Ok(((select_sql, page_values), (count_sql, count_values)))
}

/// Builds the owned field resolver the list-query hook exposes as
/// `e.Query.Resolver()`.
///
/// Mirrors the resolver the endpoint builds for a client filter: same auth,
/// request context and hidden-field gate, so a handler's dotted path or
/// `@request.*` macro resolves to the same SQL it would in `?filter=`.
fn list_query_resolver(
    collection: &Arc<Collection>,
    collections: &Arc<Vec<Collection>>,
    auth: Option<&AuthContext>,
    request: &RequestInfo,
) -> OwnedRecordFilterResolver {
    let filter_auth = auth.map(|auth| FilterAuth {
        collection_id: auth.record.collection_id.clone(),
        record_id: auth.record.id.clone(),
    });
    let mut resolver = OwnedRecordFilterResolver::owned(
        Arc::clone(collection),
        Arc::clone(collections),
        filter_auth,
    )
    .with_context(REQUEST_CONTEXT_DEFAULT)
    .with_allow_hidden_fields(is_superuser(auth))
    .with_request(
        request.method.clone(),
        request.headers.clone(),
        request.query.clone(),
    );
    if let Some(body) = request.body.clone() {
        resolver = resolver.with_body(body);
    }
    resolver
}

/// Normalizes the event's page like PocketBase's `search.Provider.Exec`.
///
/// Go's provider normalizes once, right before it builds the statement:
/// `page <= 0` becomes 1 (`tools/search/provider.go:297-300`).
fn provider_page(page: i64) -> usize {
    usize::try_from(page)
        .ok()
        .filter(|page| *page > 0)
        .unwrap_or(DEFAULT_PAGE)
}

/// Normalizes the event's page size like PocketBase's `search.Provider.Exec`.
///
/// `perPage <= 0` becomes `DefaultPerPage` (30) and a value above
/// `MaxPerPage` is clamped to it (`tools/search/provider.go:302-307`); the same
/// values are the statement's `LIMIT` and the response's `perPage`.
fn provider_per_page(per_page: i64) -> usize {
    match usize::try_from(per_page) {
        Ok(per_page) if per_page > 0 => per_page.min(MAX_PER_PAGE),
        _ => DEFAULT_PER_PAGE,
    }
}

/// Encodes the response `page`/`perPage` from a query handle whose window a
/// handler wrote directly.
///
/// This is the Ferrobase-only escape hatch over PocketBase's provider view:
/// PocketBase's `e.Query` carries no paging (its `search.Provider.Exec` applies
/// `LIMIT`/`OFFSET` from `page`/`perPage` *after* the event), while Ferrobase
/// hands the endpoint's real statement to the handler. When a handler calls
/// `query_mut().limit(..)`/`.offset(..)`, the statement it wrote is the source
/// of truth and the response reports the window that statement encodes:
/// `perPage` is the handle's `LIMIT` (never above `search.MaxPerPage`; a handle
/// without a positive limit falls back to the event's provider page size) and
/// `page` is `OFFSET / LIMIT + 1`. The caller snaps the executed query to the
/// derived pair so the response and the statement agree.
fn handle_paging(query: &SelectQuery, provider_per_page: usize) -> (usize, usize) {
    let per_page = query
        .limit_value()
        .filter(|limit| *limit > 0)
        .map_or(provider_per_page, |limit| limit.min(MAX_PER_PAGE));
    let page = query
        .offset_value()
        .map_or(DEFAULT_PAGE, |offset| offset / per_page + 1);
    (page, per_page)
}

/// Builds the `ORDER BY` clause for a client `?sort=` parameter.
///
/// Mirrors Go's `search.ParseSortFromString` + `SortField.BuildExpr`:
/// `@random` and `@rowid` are special keys, every other entry is resolved with
/// the same field resolver that parsed the filter. An empty name (`sort=,`,
/// `sort=-`), an unknown field, a hidden field for a non-superuser, a macro or
/// any other non-column identifier (`@now`, `when.foo`) makes Go return the
/// generic 400 envelope; the parser/resolver detail is never exposed.
///
/// Dotted relation paths (`author.name`) and JSON/geoPoint paths (`data.x`)
/// resolve like Go: the field expression is ordered and the relation joins are
/// returned so the caller can append them to its query, deduplicated by alias
/// across the whole multi-field sort.
fn client_sort(
    collection: &Collection,
    collections: &[Collection],
    sort: Option<&str>,
    superuser: bool,
) -> Result<ClientSort, ApiError> {
    let Some(raw) = sort.filter(|value| !value.is_empty()) else {
        // Go's `Provider.Parse` skips empty `sort` params and leaves the query
        // without an ORDER BY, so SQLite returns the natural rowid order.
        return Ok(ClientSort {
            order_by: default_record_sort(collection),
            joins: Vec::new(),
            constraints: Vec::new(),
        });
    };

    let compiler = FilterCompiler::new(collections, collection).with_allow_hidden_fields(superuser);
    let mut parts = Vec::with_capacity(raw.split(',').count());
    let mut joins: Vec<RelationJoin> = Vec::new();
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut constraints: Vec<RelationConstraint> = Vec::new();
    let mut constraint_seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    // A multiple/back-relation sort key is read from one representative joined
    // row of a `SELECT DISTINCT base.*` query. When several base records tie on
    // that key SQLite would fall back to its own row order, which is a plan
    // artifact: it can change between page queries and then a record repeats on
    // one page and disappears from another. Appending the base `id` gives the
    // order a total key and keeps pagination exact. The client's own keys and
    // directions are never rewritten, and an explicit `id`/`@rowid`/`@random`
    // key already orders every row uniquely.
    let mut multi_value_sort = false;
    let mut has_unique_key = false;

    for field in raw.split(',') {
        let field = field.trim();
        let (descending, name) = if let Some(name) = field.strip_prefix('-') {
            (true, name)
        } else {
            (false, field.strip_prefix('+').unwrap_or(field))
        };
        if name.is_empty() {
            // Go's `SortField.BuildExpr` reports `invalid sort field ""` for
            // the empty name produced by a bare `-`/`+` field.
            return Err(ApiError::bad_request(GENERIC_BAD_REQUEST)
                .with_raw_data(Value::String(format!("invalid sort field {name:?}"))));
        }
        let direction = if descending { "DESC" } else { "ASC" };
        match name {
            "@random" => {
                parts.push("RANDOM()".to_owned());
                has_unique_key = true;
            }
            "@rowid" => {
                parts.push(format!("\"_rowid_\" {direction}"));
                has_unique_key = true;
            }
            _ => {
                let resolved = compiler.resolve_sort(name).map_err(|_| {
                    ApiError::bad_request(GENERIC_BAD_REQUEST)
                        .with_raw_data(Value::String(format!("invalid sort field {name:?}")))
                })?;
                multi_value_sort |= resolved.multi_value;
                if name == "id" {
                    has_unique_key = true;
                }
                for join in resolved.joins {
                    // Go's `registerJoin` replaces same-alias joins; keeping
                    // the first registration preserves the shared path.
                    if seen.insert(join.alias.clone()) {
                        joins.push(join);
                    }
                }
                for constraint in resolved.constraints {
                    if constraint_seen.insert(constraint.alias.clone()) {
                        constraints.push(constraint);
                    }
                }
                parts.push(format!("{} {direction}", resolved.sql));
            }
        }
    }

    if multi_value_sort && !has_unique_key {
        parts.push(format!(
            "{}.{} ASC",
            quote_order_identifier(&collection.name),
            quote_order_identifier("id")
        ));
    }

    Ok(ClientSort {
        order_by: parts,
        joins,
        constraints,
    })
}

/// Parses the sort a query hook set through `set_sort` (the approximation of
/// PocketBase's `SelectQuery.OrderBy`).
///
/// The value is server-side: it is not a client `?sort=` parameter, so hidden
/// fields stay allowed, exactly like a rule expression. Everything else follows
/// the client path (`-created,title` syntax, `@random`/`@rowid`, resolver
/// joins/constraints); an empty string clears the ordering and a parse/resolve
/// failure uses the same generic `400` envelope as a client sort.
fn parse_hook_sort(app: &App, collection: &Collection, sort: &str) -> Result<ClientSort, ApiError> {
    let collections = app.collections();
    client_sort(collection, collections.as_slice(), Some(sort), true)
}

/// Default record list order when no `sort` is requested.
///
/// Go leaves the search query without an `ORDER BY`, so a table scan returns
/// rows in insertion (`_rowid_`) order. Views have no `_rowid_`; Go's view
/// query also has no default order, so it is left to SQLite there as well.
fn default_record_sort(collection: &Collection) -> Vec<String> {
    if collection.is_view() {
        Vec::new()
    } else {
        vec!["\"_rowid_\" ASC".to_owned()]
    }
}

/// Shared resolver construction for rules and client filters.
fn compile_with_options(
    collection: &Collection,
    collections: &[Collection],
    expression: &str,
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
    request_context: &str,
    allow_hidden_fields: bool,
) -> Result<(String, Vec<SqlValue>), FilterError> {
    let auth = auth.map(|auth| FilterAuth {
        collection_id: auth.record.collection_id.clone(),
        record_id: auth.record.id.clone(),
    });
    let mut compiler = FilterCompiler::new(collections, collection)
        .with_auth(auth)
        .with_context(request_context)
        .with_allow_hidden_fields(allow_hidden_fields);
    if let Some(request) = request {
        compiler = compiler.with_request(
            request.method.clone(),
            request.headers.clone(),
            request.query.clone(),
        );
        if let Some(body) = request.body.clone() {
            compiler = compiler.with_body(body);
        }
    }
    let compiled = compiler.compile(expression)?;
    Ok((
        compiled.sql,
        compiled.params.into_iter().map(json_to_sql).collect(),
    ))
}

fn rule_clause(
    collection: &Collection,
    collections: &[Collection],
    rule: Option<&str>,
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
) -> Result<(String, Vec<SqlValue>), String> {
    match rule {
        None => Ok((String::new(), Vec::new())),
        Some("") => Ok((String::new(), Vec::new())),
        Some(rule) => compile_expression(collection, collections, rule, auth, request),
    }
}

fn auth_context(request: &Request) -> Option<AuthContext> {
    request.extensions().get::<AuthContext>().cloned()
}

fn is_superuser(auth: Option<&AuthContext>) -> bool {
    auth.is_some_and(|auth| auth.record.is_superuser())
}

fn query_records(
    conn: &Connection,
    sql: &str,
    values: &[SqlValue],
    collection: &Collection,
) -> rusqlite::Result<Vec<Record>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params_from_iter(values.iter()), |row| {
        row_to_record(collection, row)
    })?;
    rows.collect()
}

pub(crate) fn query_one(
    conn: &Connection,
    sql: &str,
    values: &[SqlValue],
    collection: &Collection,
) -> rusqlite::Result<Option<Record>> {
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query(params_from_iter(values.iter()))?;
    rows.next()?
        .map(|row| row_to_record(collection, row))
        .transpose()
}

/// Runs a point read and serializes the hydrated record to the API JSON map.
///
/// Callers that are not the record read endpoints still consume plain maps
/// (auth lookups, file/view probes); they share this adapter so the hydrating
/// [`query_one`] stays the single row-decoding path.
pub(crate) fn query_one_map(
    conn: &Connection,
    sql: &str,
    values: &[SqlValue],
    collection: &Collection,
) -> rusqlite::Result<Option<Map<String, Value>>> {
    query_one(conn, sql, values, collection).map(|record| record.map(|record| record.to_api_map()))
}

/// Combine the rule and client-filter fragments of the list endpoint.
///
/// Each fragment already uses `ferrobase-filter`'s anonymous `?` placeholders;
/// composing them through [`And`] rebases them into one `?1..?N` sequence while
/// preserving rule-before-filter parameter order. `None` means no WHERE clause.
/// The expression is rendered once here to validate it at the filter stage and
/// then handed to [`ListQuery`], which renders the page and the count.
fn combine_filter_clauses(
    clauses: Vec<RawExpr>,
) -> Result<Option<Box<dyn Expression>>, ferrobase_dbx::DbxError> {
    if clauses.is_empty() {
        return Ok(None);
    }
    let expressions: Vec<Box<dyn Expression>> = clauses
        .into_iter()
        .map(|clause| Box::new(clause) as Box<dyn Expression>)
        .collect();
    let expression = And::new(expressions);
    expression.to_sql()?;
    Ok(Some(Box::new(expression)))
}

/// Build the point-read statement Go's `FindRecordById` issues:
/// `SELECT * FROM "table" WHERE "id" = ?1`, optionally narrowed by a rule.
///
/// dbx renders the SQL and numbers the placeholders; [`dbx_bind_values`]
/// converts the bound values back into the rusqlite values the existing row
/// hydration path consumes. This keeps the repo's row decoding (geoPoint
/// parsing, auth column hiding, multi-value JSON parsing) unchanged while the
/// statement itself comes from the builder.
fn record_select_statement(
    collection: &Collection,
    id: &str,
    rule: Option<(&str, &[SqlValue])>,
) -> Result<SqlExpr, ferrobase_dbx::DbxError> {
    record_select_statement_with_condition(collection, id, rule, None, None)
}

/// Builds the point-read statement with an extra query-hook condition and sort.
///
/// `condition` is the expression an `OnRecord{View,Update,Delete}Query` handler
/// appended through `and_where`/`or_where`; it is AND-ed into the same
/// `SelectQuery` after the id predicate and the optional rule fragment, so the
/// anonymous `?` placeholders are rebased into one bind sequence by dbx.
/// `sort` is the handler's `set_sort` value parsed with the same resolver as a
/// client `?sort=`; its trusted terms are appended as `ORDER BY`, mirroring
/// PocketBase's `SelectQuery.OrderBy`. The id predicate still selects at most
/// one row, so the clause cannot change which row (or 404) the operation gets.
fn record_select_statement_with_condition(
    collection: &Collection,
    id: &str,
    rule: Option<(&str, &[SqlValue])>,
    condition: Option<&RawExpr>,
    sort: Option<&ClientSort>,
) -> Result<SqlExpr, ferrobase_dbx::DbxError> {
    let mut query = SelectQuery::new(&["*"])
        .from_table(collection.name.clone())
        .where_(HashExp::new(dbx_params([("id", json!(id))])));
    if let Some((sql, params)) = rule.filter(|(sql, _)| !sql.is_empty()) {
        query = query.and_where(RawExpr::new(
            format!("({sql})"),
            params.iter().map(sql_value_to_json).collect(),
        ));
    }
    if let Some(condition) = condition {
        query = query.and_where(condition.clone());
    }
    if let Some(sort) = sort {
        for term in &sort.order_by {
            query = query.order_by(term.clone());
        }
    }
    query.to_sql()
}

/// Builds the point-read [`SelectQuery`] the single-record query hook receives
/// (PocketBase's `e.Query`).
///
/// The shape is the one Go's `FindRecordById` runs, but held as a live handle:
/// the `id` predicate, the optional collection rule fragment, `SELECT
/// "table".*` (joined columns never leak into the hydrated record) and
/// `LIMIT 1 OFFSET 0`. The rule is part of the query, so a handler that mutates
/// the handle cannot escape it.
fn point_read_query(
    collection: &Collection,
    id: &str,
    rule: Option<(&str, &[SqlValue])>,
) -> SelectQuery {
    let mut query = SelectQuery::select_all_from(collection.name.clone())
        .where_(HashExp::new(dbx_params([("id", json!(id))])))
        .limit(1)
        .offset(0);
    if let Some((sql, params)) = rule.filter(|(sql, _)| !sql.is_empty()) {
        query = query.and_where(RawExpr::new(
            format!("({sql})"),
            params.iter().map(sql_value_to_json).collect(),
        ));
    }
    query
}

/// Builds the owned field resolver the single-record query hook exposes as
/// `e.Query.Resolver()`.
///
/// Mirrors [`list_query_resolver`] for the auth/request context, so a handler's
/// dotted path or `@request.*` macro resolves to the same SQL it would in
/// `?filter=`. Accepts the service path's missing request (PocketBase's default
/// context).
///
/// `allow_hidden_fields` is always `true`, unlike the list resolver's
/// `is_superuser` gate: PocketBase builds the single-record query resolver with
/// `core.NewRecordFieldResolver(e.App, collection, requestInfo, true)`
/// (`apis/record_crud.go:192`, same at `:457`/`:583`), so a query-hook handler
/// may resolve hidden/system columns for view, update and delete alike. The
/// client-visible `?filter=`/`?sort=` gate is enforced by the endpoint's own
/// parser, not by this hook resolver.
fn point_read_resolver(
    collection: &Collection,
    collections: &Arc<Vec<Collection>>,
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
) -> OwnedRecordFilterResolver {
    let filter_auth = auth.map(|auth| FilterAuth {
        collection_id: auth.record.collection_id.clone(),
        record_id: auth.record.id.clone(),
    });
    let mut resolver = OwnedRecordFilterResolver::owned(
        Arc::new(collection.clone()),
        Arc::clone(collections),
        filter_auth,
    )
    .with_context(request.map_or(REQUEST_CONTEXT_DEFAULT, |info| info.context.as_str()))
    .with_allow_hidden_fields(true);
    if let Some(info) = request {
        resolver = resolver.with_request(
            info.method.clone(),
            info.headers.clone(),
            info.query.clone(),
        );
        if let Some(body) = info.body.clone() {
            resolver = resolver.with_body(body);
        }
    }
    resolver
}

/// Builds the statement a single-record endpoint executes after the query hook.
///
/// `before_hook` is the [`SelectQuery::to_sql`] fingerprint of the query the
/// endpoint built before firing the hook. When the handler left that handle
/// untouched, [`record_select_statement_with_condition`] renders the statement
/// instead — the same SQL a no-hook request renders, plus the collection rule
/// every single-record path ANDs into its built query — so the legacy
/// condition/sort facets keep their meaning unchanged. When the handle changed
/// it is authoritative (PocketBase's live `e.Query`): the legacy condition is
/// still AND-ed in and the legacy sort is ignored, because the handle owns the
/// ordering. A handler condition that matches no row yields the operation's
/// normal `404` path.
///
/// `collections` is the resolver snapshot the legacy sort parses against
/// (`parse_hook_sort`), passed in so the chained default can stay `'static`
/// instead of borrowing the app.
fn point_read_statement_after_hook(
    collection: &Collection,
    id: &str,
    rule: Option<(&str, &[SqlValue])>,
    changes: record_hooks::QueryHookResult,
    before_hook: Option<SqlExpr>,
    collections: &[Collection],
) -> Result<SqlExpr, ApiError> {
    let mut query = changes.query;
    if query.to_sql().ok() != before_hook {
        if let Some(condition) = changes.condition {
            query = query.and_where(condition);
        }
        return query.to_sql().map_err(|error| {
            tracing::warn!(%error, "record query hook statement build failed");
            ApiError::internal("Something went wrong while processing your request.")
        });
    }
    let query_sort = match changes.sort.as_deref() {
        Some(sort_value) => Some(client_sort(
            collection,
            collections,
            Some(sort_value),
            true,
        )?),
        None => None,
    };
    record_select_statement_with_condition(
        collection,
        id,
        rule,
        changes.condition.as_ref(),
        query_sort.as_ref(),
    )
    .map_err(|error| {
        tracing::warn!(%error, "record query hook statement build failed");
        ApiError::internal("Something went wrong while processing your request.")
    })
}

/// One-shot slot the chained point-read default publishes its outcome to.
///
/// `None` (the slot was never filled) means the handler stopped the chain
/// before `next()`, so nothing was read; `Some(Ok(record))` / `Some(Err(error))`
/// is the default read's result.
type QueryReadSlot = Arc<Mutex<Option<Result<Option<Record>, ApiError>>>>;

/// Runs one single-record query hook as a chain and executes its default read.
///
/// PocketBase triggers `OnRecord{View,Update,Delete}Query` before its own
/// `FindRecordById` (`apis/record_crud.go:208`/`:480`); Ferrobase runs the point
/// read as the chain's terminal element ([`record_hooks::trigger_query`]), so a
/// handler's `next()` executes it with the query the handler left on the event.
/// The read needs owned inputs (the chained default is `'static`), so it captures
/// a clone of the clonable database handle and the collection snapshot rather
/// than borrowing the app.
///
/// Returns:
///
/// - `Ok(None)` when no handler reached `next()`: nothing was read, and the HTTP
///   caller answers Go's un-written `200 OK` with an empty body;
/// - `Ok(Some(record))` after the default read ran. `record` is `None` when the
///   executed query matched no row, which every caller maps to the operation's
///   normal `404`.
async fn point_read_with_query_hook(
    app: &App,
    collection: &Arc<Collection>,
    id: &str,
    rule: Option<(&str, &[SqlValue])>,
    action: record_hooks::QueryAction,
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
) -> Result<Option<Option<Record>>, ApiError> {
    let query = point_read_query(collection, id, rule);
    let before_hook = query.to_sql().ok();
    let collections = app.collections();
    let resolver = point_read_resolver(collection, &collections, auth, request);
    let actor = record_hooks::actor_from_auth(auth);
    let context = record_hooks::request_context(auth, request);

    // One-shot result slot: `None` means the chain stopped before the read ran;
    // `Some(Ok(record))` / `Some(Err(error))` is the default read's outcome.
    let slot: QueryReadSlot = Arc::new(Mutex::new(None));
    let default_slot = Arc::clone(&slot);
    let db = app.db().clone();
    let default_collection = Arc::clone(collection);
    let default_id = id.to_owned();
    let rule_sql = rule.map(|(sql, _)| sql.to_owned());
    let rule_params = rule.map(|(_, params)| params.to_vec());

    record_hooks::trigger_query(
        app,
        action,
        record_hooks::RecordQueryHookInput {
            collection: collection.as_ref(),
            query,
            resolver,
            actor,
            context,
            hook_request: request.and_then(|info| info.hook_request.clone()),
        },
        move |event| {
            let slot = Arc::clone(&default_slot);
            let db = db.clone();
            let collections = Arc::clone(&collections);
            let collection = Arc::clone(&default_collection);
            let id = default_id;
            let rule_sql = rule_sql;
            let rule_params = rule_params;
            Box::pin(async move {
                let rule = rule_sql.as_deref().zip(rule_params.as_deref());
                // The default read takes the event's query at `next()` time, so
                // a post-`next()` handler mutation cannot change the read.
                let changes = record_hooks::QueryHookResult::take_from(event);
                let outcome = match point_read_statement_after_hook(
                    &collection,
                    &id,
                    rule,
                    changes,
                    before_hook,
                    collections.as_slice(),
                ) {
                    Ok(statement) => {
                        let collection_for_query = Arc::new(collection.as_ref().clone());
                        db.with_conn_retry(move |conn| {
                            query_one(
                                conn,
                                &statement.sql,
                                &dbx_bind_values(&statement),
                                &collection_for_query,
                            )
                        })
                        .await
                        .map_err(record_fetch_db_error)
                    }
                    Err(error) => Err(error),
                };
                *slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(outcome);
                Ok(())
            })
        },
    )
    .await?;

    let outcome = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    outcome.transpose()
}

/// Plain `WHERE id = ?1` point read used by update/delete/cascade probes.
fn record_by_id_select(
    collection: &Collection,
    id: &str,
) -> Result<SqlExpr, ferrobase_dbx::DbxError> {
    record_select_statement(collection, id, None)
}

/// Convert a rusqlite value into the JSON shape dbx binds.
///
/// Filters produce their parameters as JSON and are stored as [`SqlValue`];
/// this reverses that step so the fragment can re-enter [`RawExpr`]/[`Query`]
/// without losing numbers, strings or NULL.
pub(crate) fn sql_value_to_json(value: &SqlValue) -> Value {
    match value {
        SqlValue::Null => Value::Null,
        SqlValue::Integer(integer) => json!(integer),
        SqlValue::Real(real) => json!(real),
        SqlValue::Text(text) => json!(text),
        SqlValue::Blob(bytes) => Value::Array(bytes.iter().copied().map(Value::from).collect()),
    }
}

/// Convert a rendered dbx statement's bound values back into rusqlite values.
///
/// Mirrors dbx's own bind conversion (`to_sql_value`) so `true`/`false` become
/// SQLite integers again and numbers keep their integer/real shape.
pub(crate) fn dbx_bind_values(expression: &SqlExpr) -> Vec<SqlValue> {
    expression.params.iter().cloned().map(json_to_sql).collect()
}

/// Adapt a dbx statement-build failure to the rusqlite error channel used by
/// the helpers that execute inside a `with_conn` closure.
fn dbx_to_rusqlite_error(error: ferrobase_dbx::DbxError) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(error))
}

pub(crate) fn query_one_by_id(
    conn: &Connection,
    collection: &Collection,
    id: &str,
) -> rusqlite::Result<Option<Map<String, Value>>> {
    let statement = record_by_id_select(collection, id)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    query_one_map(
        conn,
        &statement.sql,
        &dbx_bind_values(&statement),
        collection,
    )
}

#[cfg(test)]
mod t06a_query_tests {
    use super::*;

    #[test]
    fn filter_clauses_are_rebased_into_one_bind_sequence() {
        let clauses = vec![
            RawExpr::new("(status = ?)", vec![json!("active")]),
            RawExpr::new(
                "(title LIKE ? OR note LIKE ?)",
                vec![json!("%Rust%"), json!("%dbx%")],
            ),
        ];

        let expression = combine_filter_clauses(clauses)
            .expect("compose list filters")
            .expect("a where clause")
            .to_sql()
            .expect("render filters");

        assert_eq!(
            expression.sql,
            "((status = ?1) AND (title LIKE ?2 OR note LIKE ?3))"
        );
        assert_eq!(
            dbx_bind_values(&expression),
            vec![
                SqlValue::Text("active".to_owned()),
                SqlValue::Text("%Rust%".to_owned()),
                SqlValue::Text("%dbx%".to_owned()),
            ]
        );
    }

    #[test]
    fn no_filter_clauses_produce_no_where_clause() {
        assert!(combine_filter_clauses(Vec::new()).unwrap().is_none());
    }

    #[test]
    fn malformed_filter_keeps_the_raw_expression_error_text() {
        let error = match combine_filter_clauses(vec![RawExpr::new(
            "status = ? AND owner = ?",
            vec![json!("active")],
        )]) {
            Err(error) => error,
            Ok(_) => panic!("placeholder/param mismatch must be rejected"),
        };

        assert_eq!(
            error.to_string(),
            "raw expression has 2 `?` placeholders but 1 values"
        );
    }

    #[test]
    fn point_read_binds_the_record_id() {
        let collection = Collection::new_base("posts");

        let expression = record_by_id_select(&collection, "rec1").expect("point read");

        assert_eq!(expression.sql, r#"SELECT * FROM "posts" WHERE "id" = ?1"#);
        assert_eq!(
            dbx_bind_values(&expression),
            vec![SqlValue::Text("rec1".to_owned())]
        );
    }

    #[test]
    fn view_rule_continues_the_point_read_bind_order() {
        let collection = Collection::new_base("posts");
        let rule_params = [SqlValue::Text("user1".to_owned())];

        let expression =
            record_select_statement(&collection, "rec1", Some(("owner = ?", &rule_params)))
                .expect("point read with rule");

        assert_eq!(
            expression.sql,
            r#"SELECT * FROM "posts" WHERE "id" = ?1 AND (owner = ?2)"#
        );
        assert_eq!(
            dbx_bind_values(&expression),
            vec![
                SqlValue::Text("rec1".to_owned()),
                SqlValue::Text("user1".to_owned()),
            ]
        );
    }

    #[test]
    fn empty_rule_keeps_the_plain_point_read() {
        let collection = Collection::new_base("posts");

        let expression = record_select_statement(&collection, "rec1", Some(("", &[])))
            .expect("point read without rule");

        assert_eq!(expression.sql, r#"SELECT * FROM "posts" WHERE "id" = ?1"#);
    }

    #[test]
    fn filter_values_round_trip_through_the_json_bind_shape() {
        let values = [
            SqlValue::Null,
            SqlValue::Integer(7),
            SqlValue::Real(1.5),
            SqlValue::Text("x".to_owned()),
        ];
        let expression = SqlExpr::new(
            "a = ?1 AND b = ?2 AND c = ?3 AND d = ?4",
            values.iter().map(sql_value_to_json).collect(),
        );

        assert_eq!(dbx_bind_values(&expression), values);
    }

    #[test]
    fn auth_columns_select_binds_the_record_id() {
        let collection = Collection::new_base("users");

        let expression = raw_auth_columns_statement(&collection, "u1").expect("auth columns");

        assert_eq!(
            expression.sql,
            r#"SELECT "password", "tokenKey", "email" FROM "users" WHERE "id" = ?1"#
        );
        assert_eq!(
            dbx_bind_values(&expression),
            vec![SqlValue::Text("u1".to_owned())]
        );
    }

    #[test]
    fn record_exists_probe_binds_the_record_id() {
        let collection = Collection::new_base("posts");

        let expression = record_exists_statement(&collection, "rec1").expect("existence probe");

        assert_eq!(
            expression.sql,
            r#"SELECT 1 FROM "posts" WHERE "id" = ?1 LIMIT 1"#
        );
        assert_eq!(
            dbx_bind_values(&expression),
            vec![SqlValue::Text("rec1".to_owned())]
        );
    }

    #[test]
    fn list_page_and_count_keep_the_resolver_joins_order_and_paging_bind_order() {
        let collection = Collection::new_base("posts");
        let sort = ClientSort {
            order_by: vec![r#""posts_author"."name" ASC"#.to_owned()],
            joins: vec![RelationJoin::new(
                r#""authors""#,
                "posts_author",
                r#""posts_author"."id" = "posts"."author""#,
            )],
            constraints: Vec::new(),
        };
        let filter: Box<dyn Expression> =
            Box::new(RawExpr::new("(status = ?)", vec![json!("active")]));

        let query = list_statement(&collection, &sort, Some(filter), 30, 60);

        let page = query.to_sql().expect("list page");
        assert_eq!(
            page.sql,
            r#"SELECT DISTINCT "posts".* FROM "posts" LEFT JOIN "authors" AS "posts_author" ON "posts_author"."id" = "posts"."author" WHERE (status = ?1) ORDER BY "posts_author"."name" ASC LIMIT ?2 OFFSET ?3"#
        );
        assert_eq!(
            dbx_bind_values(&page),
            vec![
                SqlValue::Text("active".to_owned()),
                SqlValue::Integer(30),
                SqlValue::Integer(60),
            ]
        );

        let count = query.to_count_sql().expect("list count");
        assert_eq!(
            count.sql,
            r#"SELECT COUNT(DISTINCT "posts".id) FROM "posts" LEFT JOIN "authors" AS "posts_author" ON "posts_author"."id" = "posts"."author" WHERE (status = ?1)"#
        );
        assert_eq!(
            dbx_bind_values(&count),
            vec![SqlValue::Text("active".to_owned())]
        );
    }

    #[test]
    fn list_without_joins_keeps_the_default_rowid_order() {
        let collection = Collection::new_base("posts");
        let sort = ClientSort {
            order_by: default_record_sort(&collection),
            joins: Vec::new(),
            constraints: Vec::new(),
        };

        let query = list_statement(&collection, &sort, None, 30, 0);

        assert_eq!(
            query.to_sql().expect("list page").sql,
            r#"SELECT "posts".* FROM "posts" ORDER BY "_rowid_" ASC LIMIT ?1 OFFSET ?2"#
        );
        assert_eq!(
            query.to_count_sql().expect("list count").sql,
            r#"SELECT COUNT(DISTINCT "posts".id) FROM "posts""#
        );
    }

    #[test]
    fn multi_relation_sort_appends_the_base_id_tiebreaker() {
        let mut authors = Collection::new_base("tie_authors");
        authors.add_field(Field::text("name"));
        authors.list_rule = Some(String::new());
        authors.prepare_for_save();
        let mut tags = Collection::new_base("tie_tags");
        tags.add_field(Field::text("label"));
        tags.add_field(Field::number("weight"));
        tags.list_rule = Some(String::new());
        tags.prepare_for_save();
        let mut posts = Collection::new_base("tie_posts");
        posts.add_field(Field::text("title"));
        posts.add_field(Field::select("labels", ["red", "green", "blue"], 3));
        posts.add_field(Field::relation("author", &authors.id, 1));
        posts.add_field(Field::relation("tags", &tags.id, 5));
        posts.prepare_for_save();
        let collections = vec![authors, tags, posts];
        let posts = &collections[2];

        // A multiple relation (or a back relation/`:each` fan-out) gives one
        // base record several joined rows; the base `id` is appended exactly
        // once so the user's keys, order and directions stay intact and the
        // `DISTINCT` page order has a total key.
        for (raw, expected) in [
            (
                "tags.label",
                vec![r#""tie_posts_tags"."label" ASC"#, r#""tie_posts"."id" ASC"#],
            ),
            (
                "-tags.weight",
                vec![
                    r#""tie_posts_tags"."weight" DESC"#,
                    r#""tie_posts"."id" ASC"#,
                ],
            ),
            (
                "labels:each",
                vec![r#""__sort_each_0".value ASC"#, r#""tie_posts"."id" ASC"#],
            ),
            // An explicit `id` (either direction) is already unique: do not
            // append a second, conflicting id key.
            (
                "tags.label,id",
                vec![r#""tie_posts_tags"."label" ASC"#, r#""tie_posts"."id" ASC"#],
            ),
            (
                "tags.label,-id",
                vec![
                    r#""tie_posts_tags"."label" ASC"#,
                    r#""tie_posts"."id" DESC"#,
                ],
            ),
            // `@rowid`/`@random` already order every base record uniquely.
            (
                "tags.label,@rowid",
                vec![r#""tie_posts_tags"."label" ASC"#, r#""_rowid_" ASC"#],
            ),
            ("@random", vec!["RANDOM()"]),
            // Single-valued relations produce exactly one joined row, so Go's
            // exact ORDER BY is preserved (ties keep SQLite's row order).
            ("author.name", vec![r#""tie_posts_author"."name" ASC"#]),
            // Plain and multi-select columns never join, so they are untouched.
            ("title", vec![r#""tie_posts"."title" ASC"#]),
            ("labels", vec![r#""tie_posts"."labels" ASC"#]),
        ] {
            let sort = client_sort(posts, &collections, Some(raw), false)
                .unwrap_or_else(|_| panic!("{raw} must compile"));
            assert_eq!(sort.order_by, expected, "{raw}");
        }
    }

    #[test]
    fn installer_cleanup_binds_the_installer_email_on_the_builtin_collection() {
        let (sql, values) = installer_cleanup_statement().expect("installer cleanup");

        assert_eq!(sql, r#"DELETE FROM "_superusers" WHERE "email" = ?1"#);
        assert_eq!(
            values,
            vec![SqlValue::Text(
                ferrobase_core::DEFAULT_INSTALLER_EMAIL.to_owned()
            )]
        );
    }

    #[test]
    fn insert_builder_binds_every_field_and_keeps_geo_storage_text() {
        let mut collection = Collection::new_base("posts");
        collection.fields = vec![
            Field::text("id"),
            Field::text("title"),
            Field::geo_point("location"),
        ];
        let mut data = Map::new();
        data.insert("id".to_owned(), json!("rec1"));
        data.insert("title".to_owned(), json!("Hello"));
        data.insert("location".to_owned(), json!({"lon": 1.5, "lat": -2.0}));
        let location = GeoPoint::from_input(&json!({"lon": 1.5, "lat": -2.0})).storage_text();

        let expression = insert_statement(&collection, &data).expect("insert statement");

        assert_eq!(
            expression.sql,
            r#"INSERT INTO "posts" ("id", "location", "title") VALUES (?1, ?2, ?3)"#
        );
        assert_eq!(
            dbx_bind_values(&expression),
            vec![
                SqlValue::Text("rec1".to_owned()),
                SqlValue::Text(location),
                SqlValue::Text("Hello".to_owned()),
            ]
        );
    }

    #[test]
    fn update_builder_binds_set_values_before_the_id() {
        let mut collection = Collection::new_base("posts");
        collection.fields = vec![Field::text("id"), Field::text("title")];
        let mut data = Map::new();
        data.insert("id".to_owned(), json!("rec1"));
        data.insert("title".to_owned(), json!("New title"));

        let expression = update_statement(&collection, &data, "rec1").expect("update statement");

        assert_eq!(
            expression.sql,
            r#"UPDATE "posts" SET "title" = ?1 WHERE "id" = ?2"#
        );
        assert_eq!(
            dbx_bind_values(&expression),
            vec![
                SqlValue::Text("New title".to_owned()),
                SqlValue::Text("rec1".to_owned()),
            ]
        );
    }

    #[test]
    fn update_without_changed_fields_keeps_the_noop_fallback() {
        let mut collection = Collection::new_base("posts");
        collection.fields = vec![Field::text("id"), Field::text("title")];
        let mut data = Map::new();
        data.insert("id".to_owned(), json!("rec1"));

        let expression = update_statement(&collection, &data, "rec1").expect("no-op update");

        assert_eq!(
            expression.sql,
            r#"UPDATE "posts" SET id = id WHERE id = ?1"#
        );
        assert_eq!(
            dbx_bind_values(&expression),
            vec![SqlValue::Text("rec1".to_owned())]
        );
    }

    #[test]
    fn create_rule_dummy_row_continues_into_the_rule_bind_order() {
        let mut collection = Collection::new_base("posts");
        collection.fields = vec![Field::text("id"), Field::text("title")];
        let mut data = Map::new();
        data.insert("id".to_owned(), json!("rec1"));
        data.insert("title".to_owned(), json!("Hello"));

        let expression = create_rule_dummy_row(
            &collection,
            &data,
            Some("rec1"),
            "owner = ?",
            &[SqlValue::Text("u1".to_owned())],
        )
        .expect("create rule probe");

        assert_eq!(
            expression.sql,
            r#"SELECT COUNT(*) FROM (SELECT ?1 AS "id", ?2 AS "title") AS "posts" WHERE (owner = ?3)"#
        );
        assert_eq!(
            dbx_bind_values(&expression),
            vec![
                SqlValue::Text("rec1".to_owned()),
                SqlValue::Text("Hello".to_owned()),
                SqlValue::Text("u1".to_owned()),
            ]
        );
    }

    #[test]
    fn managed_ids_and_rule_share_one_bind_sequence() {
        let collection = Collection::new_base("users");

        let expression = managed_record_ids_statement(
            &collection,
            "owner = ?",
            &[SqlValue::Text("u1".to_owned())],
            &["a".to_owned(), "b".to_owned()],
        )
        .expect("managed ids statement");

        assert_eq!(
            expression.sql,
            r#"SELECT "id" FROM "users" WHERE ((owner = ?1) AND "id" IN (?2, ?3))"#
        );
        assert_eq!(
            dbx_bind_values(&expression),
            vec![
                SqlValue::Text("u1".to_owned()),
                SqlValue::Text("a".to_owned()),
                SqlValue::Text("b".to_owned()),
            ]
        );
    }

    #[test]
    fn record_satisfies_count_binds_the_id_before_the_rule() {
        let collection = Collection::new_base("users");

        let expression = record_satisfies_statement(
            &collection,
            "rec1",
            "owner = ?",
            &[SqlValue::Text("u1".to_owned())],
        )
        .expect("rule probe");

        assert_eq!(
            expression.sql,
            r#"SELECT COUNT(*) FROM "users" WHERE ("id" = ?1 AND (owner = ?2))"#
        );
        assert_eq!(
            dbx_bind_values(&expression),
            vec![
                SqlValue::Text("rec1".to_owned()),
                SqlValue::Text("u1".to_owned()),
            ]
        );
    }

    #[test]
    fn unique_probe_binds_the_value_and_the_excluded_id() {
        let expression = unique_value_count_statement(
            "users",
            "email",
            &SqlValue::Text("a@example.com".to_owned()),
            Some("rec1"),
        )
        .expect("unique probe");

        assert_eq!(
            expression.sql,
            r#"SELECT COUNT(*) FROM "users" WHERE ("email" = ?1 AND id != ?2)"#
        );
        assert_eq!(
            dbx_bind_values(&expression),
            vec![
                SqlValue::Text("a@example.com".to_owned()),
                SqlValue::Text("rec1".to_owned()),
            ]
        );
    }

    #[test]
    fn back_relation_probe_uses_json_each_for_multi_fields() {
        let collection = Collection::new_base("comments");
        let single = Field::text("parent");
        let multiple = Field::relation("refs", "targets", 2);

        let single_sql = back_relation_statement(&collection, &single, "p1").expect("single");
        let multi_sql = back_relation_statement(&collection, &multiple, "p1").expect("multi");

        assert_eq!(
            single_sql.sql,
            r#"SELECT "id" FROM "comments" WHERE "parent" = ?1 LIMIT ?2"#
        );
        assert_eq!(
            multi_sql.sql,
            r#"SELECT "id" FROM "comments" WHERE EXISTS (SELECT 1 FROM json_each("comments"."refs") WHERE value = ?1) LIMIT ?2"#
        );
        assert_eq!(
            dbx_bind_values(&single_sql),
            vec![SqlValue::Text("p1".to_owned()), SqlValue::Integer(1000),]
        );
        assert_eq!(dbx_bind_values(&single_sql), dbx_bind_values(&multi_sql));
    }

    #[test]
    fn expand_fetch_puts_the_view_rule_before_the_id_list() {
        let collection = Collection::new_base("comments");
        let rule = [SqlValue::Text("u1".to_owned())];

        let expression = expand_records_statement(
            &collection,
            Some(("owner = ?", &rule)),
            &["a".to_owned(), "b".to_owned()],
        )
        .expect("expand statement");

        assert_eq!(
            expression.sql,
            r#"SELECT * FROM "comments" WHERE ((owner = ?1) AND "id" IN (?2, ?3))"#
        );
        assert_eq!(
            dbx_bind_values(&expression),
            vec![
                SqlValue::Text("u1".to_owned()),
                SqlValue::Text("a".to_owned()),
                SqlValue::Text("b".to_owned()),
            ]
        );
    }
}

pub(crate) fn row_to_record(
    collection: &Collection,
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Record> {
    let mut record = Map::new();
    let columns = row.as_ref().column_count();
    for index in 0..columns {
        let name = row.as_ref().column_name(index)?.to_owned();
        if matches!(
            collection.collection_type,
            ferrobase_schema::CollectionType::Auth
        ) && matches!(name.as_str(), "password" | "tokenKey")
        {
            continue;
        }
        let field = collection.field(&name);
        let is_geo_point = field.is_some_and(|field| field.field_type == FieldType::GeoPoint);
        let value = match row.get_ref(index)? {
            // Go's record loader calls `Field.PrepareValue(nil)` for NULL
            // columns, which yields the zero point (not JSON null).
            ValueRef::Null if is_geo_point => GeoPoint::ZERO.to_json(),
            ValueRef::Null => Value::Null,
            ValueRef::Integer(value) => {
                if field.is_some_and(|f| f.field_type == FieldType::Bool) {
                    Value::Bool(value != 0)
                } else {
                    json!(value)
                }
            }
            ValueRef::Real(value) => json!(value),
            ValueRef::Text(bytes) => {
                let text = String::from_utf8_lossy(bytes).into_owned();
                if is_geo_point {
                    // Go's `types.GeoPoint.Scan` parses the column text and a
                    // record load propagates a malformed value as an error.
                    GeoPoint::from_json_text(&text)
                        .ok_or_else(|| invalid_geo_point_error(index, &text))?
                        .to_json()
                } else {
                    let parse_json = field.is_some_and(|f| {
                        f.field_type == FieldType::Json
                            || matches!(
                                f.field_type,
                                FieldType::Select | FieldType::Relation | FieldType::File
                            ) && is_multi_field(f)
                    });
                    if parse_json {
                        serde_json::from_str(&text).unwrap_or(Value::String(text))
                    } else {
                        Value::String(text)
                    }
                }
            }
            // A BLOB geoPoint value is still scanned as JSON text by Go's
            // `types.GeoPoint.Scan([]byte)` branch.
            ValueRef::Blob(bytes) if is_geo_point => {
                let text = String::from_utf8_lossy(bytes).into_owned();
                GeoPoint::from_json_text(&text)
                    .ok_or_else(|| invalid_geo_point_error(index, &text))?
                    .to_json()
            }
            ValueRef::Blob(_) => Value::Null,
        };
        record.insert(name, value);
    }
    // Hand the decoded row to the authoritative model: schema-backed columns
    // land in `data`, unknown columns in `custom`, and `id`/`expand` keep
    // their special handling. The HTTP endpoints call `to_api_map` at the
    // boundary to reproduce this exact JSON object.
    Record::from_data(Arc::new(collection.clone()), record).map_err(hydration_error)
}

/// Converts a record-model hydration failure into the rusqlite error channel
/// the row mappers return.
fn hydration_error(error: RecordError) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
}

/// Builds the SQL conversion error a malformed stored `geoPoint` produces.
///
/// Go's `newRecordFromNullStringMap` returns the `types.GeoPoint.Scan` error,
/// which surfaces as an internal server error instead of a validation error.
fn invalid_geo_point_error(index: usize, text: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        index,
        rusqlite::types::Type::Text,
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid stored geoPoint value {text:?}"),
        )),
    )
}

fn is_multi_field(field: &Field) -> bool {
    match field.field_type {
        FieldType::Select => field
            .as_select()
            .is_ok_and(|options| options.max_select > 1),
        FieldType::Relation => field
            .as_relation()
            .is_ok_and(|options| options.max_select > 1),
        FieldType::File => field.as_file().is_ok_and(|options| options.max_select > 1),
        _ => false,
    }
}

fn insert_fields<'a>(collection: &'a Collection, data: &Map<String, Value>) -> Vec<&'a Field> {
    collection
        .fields
        .iter()
        .filter(|field| data.contains_key(&field.name))
        .collect()
}

/// Builds the `INSERT` through `dbx.Builder`.
///
/// `Params` is a sorted map, so the column list (and the matching `?N` order)
/// is deterministic. Values still pass through [`field_to_sql`] first, keeping
/// the exact geoPoint storage text and numeric shape Go writes.
fn insert_statement(
    collection: &Collection,
    data: &Map<String, Value>,
) -> Result<SqlExpr, ferrobase_dbx::DbxError> {
    let mut fields = ferrobase_dbx::Params::new();
    for field in insert_fields(collection, data) {
        fields.insert(
            field.name.clone(),
            sql_value_to_json(&field_to_sql(
                field,
                data.get(&field.name).cloned().unwrap_or(Value::Null),
            )),
        );
    }
    SqliteBuilder::new()
        .insert(&collection.name, fields)
        .to_sql()
}

/// Builds the `UPDATE` through `dbx.Builder`.
///
/// The no-op case (a partial update that only touches the primary key) cannot
/// be expressed with `Builder::update`, which rejects empty params;
/// [`Query::record_no_op_update`] owns that record-model skeleton with the id
/// bound.
fn update_statement(
    collection: &Collection,
    data: &Map<String, Value>,
    id: &str,
) -> Result<SqlExpr, ferrobase_dbx::DbxError> {
    let mut fields = ferrobase_dbx::Params::new();
    for field in &collection.fields {
        if field.name == "id" || !data.contains_key(&field.name) {
            continue;
        }
        fields.insert(
            field.name.clone(),
            sql_value_to_json(&field_to_sql(
                field,
                data.get(&field.name).cloned().unwrap_or(Value::Null),
            )),
        );
    }
    if fields.is_empty() {
        return Query::record_no_op_update(&collection.name, json!(id)).to_sql();
    }
    SqliteBuilder::new()
        .update(
            &collection.name,
            fields,
            Some(Box::new(HashExp::new(dbx_params([("id", json!(id))])))),
        )
        .to_sql()
}

/// Go's `pbSuperusersRecordSaveExec` installer placeholder cleanup.
///
/// This is the deliberate two-statement installer write: the record INSERT
/// creates the first real superuser and, in the same write transaction, this
/// DELETE removes the fixed installer placeholder row, so `_superusers` never
/// exposes both accounts even transiently (`core/record_model_superusers.go`).
/// Both statements must stay in one transaction; only the email is bound and
/// `_superusers` is the fixed built-in collection name.
fn installer_cleanup_statement() -> Result<(String, Vec<SqlValue>), ferrobase_dbx::DbxError> {
    let statement = SqliteBuilder::new()
        .delete(
            SUPERUSERS_COLLECTION,
            Some(Box::new(HashExp::new(dbx_params([(
                "email",
                json!(ferrobase_core::DEFAULT_INSTALLER_EMAIL),
            )])))),
        )
        .to_sql()?;
    let values = dbx_bind_values(&statement);
    Ok((statement.sql, values))
}

/// Converts a field value into the exact SQLite representation Go writes.
///
/// GeoPoints are always re-serialized through [`GeoPoint::storage_text`], so
/// the column text is byte-identical to Go (`{"lon":..,"lat":..}`, Go float
/// formatting) even when the request used a JSON string or old Rust rows used
/// the reversed member order. Invalid request values collapse to the zero
/// point exactly like Go's `Record.SetIfFieldExists`.
fn field_to_sql(field: &Field, value: Value) -> SqlValue {
    if field.field_type == FieldType::GeoPoint {
        SqlValue::Text(GeoPoint::from_input(&value).storage_text())
    } else {
        json_to_sql(value)
    }
}

pub(crate) fn json_to_sql(value: Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::Bool(value) => SqlValue::Integer(i64::from(value)),
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                SqlValue::Integer(int)
            } else {
                SqlValue::Real(number.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(value) => SqlValue::Text(value),
        Value::Array(_) | Value::Object(_) => SqlValue::Text(value.to_string()),
    }
}

/// `SELECT COUNT(*) ... WHERE <field> = ?[ AND id != ?]` unique probe.
///
/// `SelectQuery::to_count_sql` owns the table quoting and aggregate skeleton;
/// the probed value and the excluded id are dbx bindings.
fn unique_value_count_statement(
    table: &str,
    field: &str,
    value: &SqlValue,
    exclude_id: Option<&str>,
) -> Result<SqlExpr, ferrobase_dbx::DbxError> {
    let mut terms: Vec<Box<dyn Expression>> = vec![Box::new(HashExp::new(dbx_params([(
        field,
        sql_value_to_json(value),
    )])))];
    if let Some(id) = exclude_id {
        terms.push(Box::new(RawExpr::new("id != ?", vec![json!(id)])));
    }
    SelectQuery::new(&["*"])
        .from_table(table.to_owned())
        .where_(And::new(terms))
        .to_count_sql()
}

async fn validate_storage_constraints(
    app: &App,
    collection: &Collection,
    data: &Map<String, Value>,
    exclude_id: Option<&str>,
) -> Vec<ferrobase_schema::ValidationError> {
    let unique_fields: Vec<String> = collection
        .unique_field_names()
        .into_iter()
        // PocketBase's uniqueness for a partial unique index applies only to
        // rows matching the index `WHERE` predicate, so the app-level equality
        // probe cannot decide it. Let SQLite answer (and normalize the
        // constraint error like Go's `NormalizeUniqueIndexError`) instead of
        // rejecting rows the index does not cover.
        .filter(|field| collection.has_full_unique_index_for(field))
        .collect();
    let mut relations: Vec<(String, String)> = Vec::new();
    for field in &collection.fields {
        if field.field_type != FieldType::Relation {
            continue;
        }
        if let Ok(options) = field.as_relation()
            && let Some(target) = app.collection(&options.collection_id)
        {
            relations.push((field.name.clone(), target.name.clone()));
        }
    }
    if unique_fields.is_empty() && relations.is_empty() {
        return Vec::new();
    }

    let table = collection.name.clone();
    // A unique index on a `geoPoint` column compares the canonical JSON text,
    // so the probe value must use the same representation as the stored rows.
    let geo_fields: std::collections::HashSet<String> = collection
        .fields
        .iter()
        .filter(|field| field.field_type == FieldType::GeoPoint)
        .map(|field| field.name.clone())
        .collect();
    let data = data.clone();
    let exclude_id = exclude_id.map(str::to_owned);
    app.db()
        .with_conn_retry(move |conn| {
            let mut errors = Vec::new();

            for field in &unique_fields {
                let Some(value) = data.get(field) else {
                    continue;
                };
                if value.is_null() || value.as_str() == Some("") {
                    continue;
                }
                let unique_value = if geo_fields.contains(field) {
                    SqlValue::Text(GeoPoint::from_input(value).storage_text())
                } else {
                    json_to_sql(value.clone())
                };
                // The equality and optional `id !=` predicates are dbx
                // expressions rendered into `SelectQuery::to_count_sql`, so
                // the probe value and the excluded id stay bound.
                let statement = unique_value_count_statement(
                    &table,
                    field,
                    &unique_value,
                    exclude_id.as_deref(),
                )
                .map_err(dbx_to_rusqlite_error)?;
                let count: i64 = conn.query_row(
                    &statement.sql,
                    params_from_iter(dbx_bind_values(&statement).iter()),
                    |row| row.get(0),
                )?;
                if count > 0 {
                    errors.push(
                        ferrobase_schema::ValidationError::new(
                            "validation_not_unique",
                            "Value must be unique.",
                        )
                        .at(field.as_str()),
                    );
                }
            }

            for (field, target_table) in &relations {
                let Some(value) = data.get(field) else {
                    continue;
                };
                let ids: Vec<String> = match value {
                    Value::String(id) if !id.is_empty() => vec![id.clone()],
                    Value::Array(items) => items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_owned))
                        .filter(|id| !id.is_empty())
                        .collect(),
                    _ => Vec::new(),
                };
                if ids.is_empty() {
                    continue;
                }
                let exists =
                    ferrobase_schema::relation_ids_exist(conn, target_table, &ids).unwrap_or(false);
                if !exists {
                    errors.push(
                        ferrobase_schema::ValidationError::new(
                            "validation_missing_rel_records",
                            "Failed to find all relation records with the provided ids.",
                        )
                        .at(field.as_str()),
                    );
                }
            }

            Ok(errors)
        })
        .await
        .unwrap_or_default()
}

/// Converts a SQLite unique-constraint failure into PocketBase's per-field
/// `validation_not_unique` errors, mirroring Go's `NormalizeUniqueIndexError`.
///
/// Go lets the database enforce uniqueness (there is no app-level pre-check for
/// unique values) and then rewrites a `UNIQUE constraint failed: table.field`
/// error into `{"<field>": {"code": "validation_not_unique", ...}}`. Ferrobase
/// keeps its pre-check for full unique indexes, but the database is still the
/// authority for the cases the probe skips (empty values and partial indexes),
/// so those failures are normalized the same way here.
fn normalize_unique_constraint_error(
    error: &ferrobase_db::Error,
    collection: &Collection,
) -> Vec<ferrobase_schema::ValidationError> {
    let message = error.to_string().to_ascii_lowercase();
    if !message.contains("unique constraint failed") {
        return Vec::new();
    }

    // Go replaces the separating commas with spaces and pads the message so
    // that `" <table>.<field> "` cannot match a longer table/field name.
    let normalized = format!("{} ", message.trim().replace(',', " "));
    collection
        .fields
        .iter()
        .filter(|field| {
            normalized.contains(&format!(
                " {}.{} ",
                collection.name.to_ascii_lowercase(),
                field.name.to_ascii_lowercase()
            ))
        })
        .map(|field| {
            ferrobase_schema::ValidationError::new("validation_not_unique", "Value must be unique.")
                .at(&field.name)
        })
        .collect()
}

/// Returns the stored `(field name, file name)` pairs of a record.
fn record_file_names(
    collection: &Collection,
    record: &Map<String, Value>,
) -> Vec<(String, String)> {
    let mut names = Vec::new();
    for field in &collection.fields {
        if field.field_type != FieldType::File {
            continue;
        }
        match record.get(&field.name) {
            Some(Value::String(name)) if !name.is_empty() => {
                names.push((field.name.clone(), name.clone()));
            }
            Some(Value::Array(values)) => {
                for value in values {
                    if let Some(name) = value.as_str().filter(|name| !name.is_empty()) {
                        names.push((field.name.clone(), name.to_owned()));
                    }
                }
            }
            _ => {}
        }
    }
    names
}

pub(crate) async fn cleanup_record_files(app: &App, collection: &Collection, record_id: &str) {
    if let Ok(storage) = app.async_storage() {
        let _ = storage
            .delete_record_dir(collection.id.clone(), record_id.to_owned())
            .await;
    }
}

async fn cleanup_replaced_files(
    app: &App,
    collection: &Collection,
    record_id: &str,
    before: &[(String, String)],
    after: &Map<String, Value>,
) {
    let after = record_file_names(collection, after);
    let removed: Vec<&(String, String)> =
        before.iter().filter(|name| !after.contains(name)).collect();
    if removed.is_empty() {
        return;
    }
    if let Ok(storage) = app.async_storage() {
        for (_, name) in removed {
            let _ = storage
                .delete(collection.id.clone(), record_id.to_owned(), name.clone())
                .await;
        }
    }
}

/// The special auth password fields of Go's `forms.RecordUpsert`.
///
/// `passwordConfirm` and `oldPassword` are virtual fields: they are validated
/// and then dropped, they are never part of the record schema.
#[derive(Debug, Default, Clone)]
struct AuthPasswordForm {
    password: Option<String>,
    password_confirm: Option<String>,
    old_password: Option<String>,
}

impl AuthPasswordForm {
    fn password(&self) -> &str {
        self.password.as_deref().unwrap_or_default()
    }

    fn password_confirm(&self) -> &str {
        self.password_confirm.as_deref().unwrap_or_default()
    }

    fn old_password(&self) -> &str {
        self.old_password.as_deref().unwrap_or_default()
    }
}

/// Extracts the auth password form values and removes the virtual fields.
///
/// Mirrors `RecordUpsert.Load`: only AUTH collections treat the three keys
/// specially; other collections simply discard `passwordConfirm`.
fn take_auth_password_form(
    collection: &Collection,
    data: &mut Map<String, Value>,
) -> AuthPasswordForm {
    // Go only excludes `passwordConfirm`/`oldPassword` from `RecordUpsert.Load`
    // for auth collections. On a base collection they are regular (possibly
    // schema) fields and must reach the record like any other key.
    if collection.collection_type != ferrobase_schema::CollectionType::Auth {
        return AuthPasswordForm::default();
    }

    let password = data.get("password").map(cast_string);
    let password_confirm = data.get("passwordConfirm").map(cast_string);
    let old_password = data.get("oldPassword").map(cast_string);
    data.remove("passwordConfirm");
    data.remove("oldPassword");

    AuthPasswordForm {
        password,
        password_confirm,
        old_password,
    }
}

/// `spf13/cast.ToString` for the values the form binder hands to Go.
fn cast_string(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        Value::Bool(value) => value.to_string(),
        _ => String::new(),
    }
}

fn validation_item(code: &str, message: &str) -> Value {
    json!({ "code": code, "message": message })
}

/// `forms.RecordUpsert.validateFormFields` for the auth password fields.
///
/// Go requires `passwordConfirm` on every auth create, requires it to equal
/// `password`, and requires (and verifies) `oldPassword` on a self-service
/// password change. Superuser/manage-rule writes skip the old-password check.
fn auth_password_form_errors(
    collection: &Collection,
    form: &AuthPasswordForm,
    creating: bool,
    has_manage_access: bool,
    original_hash: Option<&str>,
    submitted: &Map<String, Value>,
    original: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let mut errors = Map::new();
    if collection.collection_type != ferrobase_schema::CollectionType::Auth {
        return errors;
    }

    let password = form.password();
    let confirm = form.password_confirm();
    let old_password = form.old_password();

    if password.is_empty() && (creating || !confirm.is_empty() || !old_password.is_empty()) {
        errors.insert(
            "password".to_owned(),
            validation_item("validation_required", "Cannot be blank."),
        );
    }

    if confirm.is_empty() {
        if creating || !password.is_empty() || !old_password.is_empty() {
            errors.insert(
                "passwordConfirm".to_owned(),
                validation_item("validation_required", "Cannot be blank."),
            );
        }
    } else if confirm != password {
        errors.insert(
            "passwordConfirm".to_owned(),
            validation_item("validation_values_mismatch", "Values don't match."),
        );
    }

    // Go's form also rejects direct `email`/`verified` changes without manage
    // access (`validators.Equal(original.Email/Verified)`); otherwise a record
    // could self-verify and bypass a `verified = true` authRule.
    let resolved_email = submitted
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let original_email = original
        .and_then(|record| record.get("email"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !creating && !has_manage_access && resolved_email != original_email {
        errors.insert(
            "email".to_owned(),
            validation_item("validation_values_mismatch", "Values don't match."),
        );
    }
    let resolved_verified = submitted
        .get("verified")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let original_verified = original
        .and_then(|record| record.get("verified"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !has_manage_access && resolved_verified != original_verified {
        errors.insert(
            "verified".to_owned(),
            validation_item("validation_values_mismatch", "Values don't match."),
        );
    }

    if !creating && !has_manage_access && (!password.is_empty() || !confirm.is_empty()) {
        if old_password.is_empty() {
            errors.insert(
                "oldPassword".to_owned(),
                validation_item("validation_required", "Cannot be blank."),
            );
        } else if !original_hash
            .is_some_and(|hash| ferrobase_auth::password::verify_password(old_password, hash))
        {
            errors.insert(
                "oldPassword".to_owned(),
                validation_item(
                    "validation_invalid_old_password",
                    "Missing or invalid old password.",
                ),
            );
        }
    }

    errors
}

/// Returns `true` when the request may manage the target auth record
/// (`hasAuthManageAccess`: a superuser or a record satisfying `manageRule`).
async fn auth_has_manage_access(
    app: &App,
    collection: &Collection,
    record_id: &str,
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
) -> bool {
    if is_superuser(auth) {
        return true;
    }
    let Some(rule) = collection
        .options
        .as_auth()
        .ok()
        .and_then(|options| options.manage_rule.clone())
        .filter(|rule| !rule.is_empty())
    else {
        return false;
    };
    if auth.is_none() {
        return false;
    }
    match record_satisfies_rule(app, collection, record_id, &rule, auth, request).await {
        Ok(allowed) => allowed,
        Err(error) => {
            tracing::warn!(%error, "auth manageRule evaluation failed");
            false
        }
    }
}

/// Superusers are always verified (Go `_superusers` record save hook).
fn force_superuser_verified(collection: &Collection, data: &mut Map<String, Value>) {
    if collection.name == SUPERUSERS_COLLECTION {
        data.insert("verified".to_owned(), json!(true));
    }
}

/// Names of the submitted values that belong to a `password`-type field.
///
/// Only *client-submitted* values are hashed: a partial update restores the
/// existing (already hashed) column value for every field the client did not
/// send, and hashing it again would corrupt the record.
fn submitted_password_fields(
    collection: &Collection,
    source: &Map<String, Value>,
) -> std::collections::BTreeSet<String> {
    collection
        .fields
        .iter()
        .filter(|field| field.field_type == FieldType::Password)
        .filter(|field| {
            source
                .get(&field.name)
                .map(|value| !cast_string(value).is_empty())
                .unwrap_or(false)
        })
        .map(|field| field.name.clone())
        .collect()
}

/// The bcrypt hashes computed once before the record/model hook payloads plus
/// the submitted plain values kept only for the form/field validation pass.
///
/// `forms.RecordUpsert.Load` calls `PasswordField.setValue`, which hashes the
/// plain value while the record is loaded, so PocketBase's `OnRecord*` /
/// `OnModel*` hooks (fired from `Save`) and the field validators observe the
/// bcrypt hash. Ferrobase keeps the storage map plain through the schema pass
/// so the min/max/bcrypt errors stay readable, hence this snapshot: callers
/// restore `plaintext` before validation and re-apply `hashes` before the
/// write, so the value the hooks saw is exactly the one persisted.
#[derive(Debug, Default)]
struct PasswordHashes {
    plaintext: Map<String, Value>,
    hashes: Map<String, Value>,
}

/// Hashes every submitted `password`-type value once, before the hook payloads.
///
/// Go's `PasswordField.setValue` hashes any value set on a `password` field,
/// regardless of the collection type or field name; the hash is what the
/// before/validate hooks and the storage layer see. A hash error leaves the
/// plain value in place: the schema validator reports Go's bcrypt error and
/// [`hash_password_fields_before_write`] aborts before the write.
fn hash_password_fields_for_hooks(
    collection: &Collection,
    data: &mut Map<String, Value>,
    submitted: &std::collections::BTreeSet<String>,
) -> PasswordHashes {
    let mut outcome = PasswordHashes::default();
    for field in &collection.fields {
        if field.field_type != FieldType::Password || !submitted.contains(&field.name) {
            continue;
        }
        let Some(value) = data.get(&field.name).map(cast_string) else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        outcome
            .plaintext
            .insert(field.name.clone(), Value::String(value.clone()));
        if let Ok(hash) = ferrobase_auth::password::hash_password(&value) {
            data.insert(field.name.clone(), Value::String(hash.clone()));
            outcome
                .hashes
                .insert(field.name.clone(), Value::String(hash));
        }
    }
    outcome
}

/// Restores the submitted plain values for the schema password checks.
fn restore_password_plaintext(data: &mut Map<String, Value>, passwords: &PasswordHashes) {
    for (field, value) in &passwords.plaintext {
        data.insert(field.clone(), value.clone());
    }
}

/// Applies the hashes computed before the hooks and keeps the write-time
/// hashing fallback for a value the pre-hook pass left as plain text.
///
/// Go's `PasswordField.setValue` hashes any value set on a `password` field,
/// regardless of the collection type or field name. Ferrobase used to hash only
/// the auth `password` column, so custom password fields on base/auth
/// collections were stored as plain text (finding F6).
///
/// A hash error aborts the request before the write (blocker AUTH-05), and the
/// per-field validation error keeps the regular PocketBase envelope.
fn hash_password_fields_before_write(
    collection: &Collection,
    data: &mut Map<String, Value>,
    submitted: &std::collections::BTreeSet<String>,
    prehashed: &Map<String, Value>,
    message: &str,
) -> Result<(), ApiError> {
    let mut errors = Map::new();
    for field in &collection.fields {
        if field.field_type != FieldType::Password || !submitted.contains(&field.name) {
            continue;
        }
        // Reuse the exact hash the hooks saw instead of hashing the value a
        // second time (bcrypt salts differ, so a second pass would break
        // `hook payload == stored row`).
        if let Some(hash) = prehashed.get(&field.name) {
            data.insert(field.name.clone(), hash.clone());
            continue;
        }
        let Some(value) = data.get(&field.name).map(cast_string) else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        match ferrobase_auth::password::hash_password(&value) {
            Ok(hash) => {
                data.insert(field.name.clone(), Value::String(hash));
            }
            Err(_) => {
                errors.insert(
                    field.name.clone(),
                    validation_item("validation_invalid_value", "Invalid value."),
                );
            }
        }
    }
    if errors.is_empty() {
        return Ok(());
    }
    tracing::warn!("refusing to persist an unhashed password field");
    Err(ApiError::new(
        StatusCode::BAD_REQUEST,
        message,
        Value::Object(errors),
    ))
}

fn random_auth_token() -> String {
    ferrobase_auth::random::random_string_with_alphabet(
        50,
        "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789",
    )
    .unwrap_or_default()
}

/// Replaces explicit JSON `null` values with PocketBase's zero value for the
/// field type, mirroring Go's `Record.Load` (which never stores NULL columns).
///
/// Production paths now use [`prepare_record_values`] (which also coerces
/// non-null values); this narrower helper is kept for the unit test that pins
/// the null mapping.
#[cfg(test)]
fn coerce_null_values(collection: &Collection, data: &mut Map<String, Value>) {
    for (name, value) in data.iter_mut() {
        let Some(field) = collection.field(name) else {
            continue;
        };
        // Go's `types.ParseBool` accepts the JSON strings "true"/"false"/"1"/"0".
        if field.field_type == FieldType::Bool
            && let Some(text) = value.as_str()
            && matches!(text, "true" | "false" | "1" | "0")
        {
            *value = json!(text == "true" || text == "1");
            continue;
        }
        if !value.is_null() {
            continue;
        }
        *value = match field.field_type {
            FieldType::Text
            | FieldType::Email
            | FieldType::Url
            | FieldType::Editor
            | FieldType::Date
            | FieldType::Password => json!(""),
            FieldType::Number => json!(0),
            FieldType::Bool => json!(false),
            // Go's single-value select/relation/file fields normalize to `""`
            // (`Field.DriverValue`), while multi-value ones serialize `[]`.
            FieldType::Select | FieldType::File | FieldType::Relation => {
                if field.is_multiple() {
                    json!([])
                } else {
                    json!("")
                }
            }
            // Go's `PrepareValue(nil)` for a geoPoint is the zero point, not
            // `null` (and the column is NOT NULL).
            FieldType::GeoPoint => GeoPoint::ZERO.to_json(),
            _ => continue,
        };
    }
}

fn sanitize_input(data: &mut Map<String, Value>) {
    data.remove("collectionId");
    data.remove("collectionName");
    data.remove("created");
    data.remove("updated");
    data.remove("expand");
}

pub(crate) fn generate_id(_collection: &Collection) -> String {
    use ferrobase_auth::random::random_string_with_alphabet;
    let mut id = random_string_with_alphabet(15, "abcdefghijklmnopqrstuvwxyz0123456789")
        .unwrap_or_else(|_| "abcdefghijklmno".to_owned());
    id.truncate(15);
    while id.len() < 15 {
        id.push('0');
    }
    id
}

pub(crate) fn now_timestamp() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%d %H:%M:%S%.3fZ")
        .to_string()
}

fn query_param(request: &Request, name: &str) -> Option<String> {
    let query = request.uri().query()?;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if decode(key) == name {
            return Some(decode(value));
        }
    }
    None
}

fn param<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a String> {
    pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

/// Parses `?page=` / `?perPage=` exactly like Go's `search.Provider.Parse`.
///
/// `strconv.Atoi` errors abort the request with the generic 400 envelope before
/// the hook fires. The returned values are the **raw** provider values, not the
/// normalized ones: `None` when the parameter is absent or empty (the provider
/// keeps its `NewProvider` default then) and otherwise the parsed number
/// untouched (`?page=0` is `0`, `?perPage=5000` is `5000`, `?page=-3` is `-3`).
/// That is what `e.Page()`/`e.PerPage()` expose to handlers; the endpoint
/// normalizes the values with [`provider_page`]/[`provider_per_page`] when it
/// builds `LIMIT`/`OFFSET`, like `search.Provider.Exec`.
fn parse_paging(params: &[(String, String)]) -> Result<(Option<i64>, Option<i64>), ApiError> {
    let parse = |name: &str| -> Result<Option<i64>, ApiError> {
        match param(params, name).map(String::as_str) {
            None | Some("") => Ok(None),
            Some(raw) => raw
                .parse::<i64>()
                .map(Some)
                .map_err(|_| ApiError::bad_request(GENERIC_BAD_REQUEST)),
        }
    };

    Ok((parse("page")?, parse("perPage")?))
}

/// Go's `search.MaxFilterLength`.
const MAX_FILTER_LENGTH: usize = 3500;

/// Parses `skipTotal` like Go's `strconv.ParseBool`.
fn go_parse_bool(raw: Option<&String>) -> Result<bool, ()> {
    match raw.map(String::as_str) {
        None | Some("") => Ok(false),
        Some(value) => match value {
            "1" | "t" | "T" | "TRUE" | "true" | "True" => Ok(true),
            "0" | "f" | "F" | "FALSE" | "false" | "False" => Ok(false),
            _ => Err(()),
        },
    }
}

/// Normalizes a client `?filter=` value like PocketBase's `fexpr` scanner.
///
/// The scanner treats a NUL rune as `eof`: inside an identifier or number it
/// ends the token and scanning continues after it, while elsewhere it stops the
/// input. Inside quoted text a NUL makes the text unterminated. This reproduces
/// Go's observed 200 (truncated/terminated) and 400 (leading NUL/in-string NUL)
/// behavior.
fn normalize_client_filter(raw: &str) -> Result<String, ApiError> {
    if raw.len() > MAX_FILTER_LENGTH {
        return Err(ApiError::bad_request(GENERIC_BAD_REQUEST));
    }
    let mut out = String::with_capacity(raw.len());
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut previous: Option<char> = None;
    for ch in raw.chars() {
        if let Some(delimiter) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == delimiter {
                quote = None;
            } else if ch == '\0' {
                return Err(ApiError::bad_request(GENERIC_BAD_REQUEST));
            }
            out.push(ch);
            previous = Some(ch);
            continue;
        }
        match ch {
            '\'' | '"' | '`' => {
                quote = Some(ch);
                out.push(ch);
            }
            '\0' => {
                let terminates_identifier = previous.is_some_and(|previous| {
                    previous.is_ascii_alphanumeric() || matches!(previous, '_' | '.' | ':' | '#')
                });
                if terminates_identifier {
                    out.push(' ');
                } else {
                    break;
                }
            }
            _ => out.push(ch),
        }
        previous = Some(ch);
    }
    Ok(out)
}

fn query_pairs(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            (decode(key), decode(value))
        })
        .collect()
}

fn decode(value: &str) -> String {
    let value = value.replace('+', " ");
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2]))
        {
            out.push(high * 16 + low);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Merges PocketBase's per-field file validation errors with the regular schema
/// validation errors, honoring the priority order of a single
/// `FileField.ValidateValue` pass:
///
/// `validation_invalid_file` > the schema checks (`validation_too_many_files`,
/// `validation_required`, ...) > `validation_file_size_limit` /
/// `validation_invalid_mime_type`.
fn combine_upload_errors(
    upload_errors: Vec<ferrobase_schema::ValidationError>,
    schema_errors: Option<Vec<ferrobase_schema::ValidationError>>,
) -> Vec<ferrobase_schema::ValidationError> {
    let mut combined = schema_errors.unwrap_or_default();
    for error in upload_errors
        .iter()
        .filter(|error| error.code == "validation_invalid_file")
    {
        combined.retain(|item| item.path != error.path);
        combined.push(error.clone());
    }
    for error in upload_errors
        .into_iter()
        .filter(|error| error.code != "validation_invalid_file")
    {
        if !combined.iter().any(|item| item.path == error.path) {
            combined.push(error);
        }
    }
    combined
}

pub(crate) fn validation_errors(
    errors: Vec<ferrobase_schema::ValidationError>,
    message: &str,
) -> ApiError {
    let mut data = Map::new();
    let mut raw_details = Map::new();
    for error in &errors {
        if !error.path.is_empty() {
            data.insert(error.path.clone(), error.to_json());
            // Go logs the raw `validation.Error.Error()` text. Most messages
            // are the inverse-sentenized API text, but field types such as
            // `password` carry their own casing/formatting.
            raw_details.insert(
                error.path.clone(),
                match error.go_raw_message() {
                    Some(raw) => Value::String(raw.to_owned()),
                    None => crate::error::flatten_validation_details(&error.to_json()),
                },
            );
        }
    }
    let api_error = ApiError::new(StatusCode::BAD_REQUEST, message, Value::Object(data));
    if raw_details.is_empty() {
        api_error
    } else {
        api_error.with_raw_data(Value::Object(raw_details))
    }
}

/// The collection rule PocketBase applies to a record broadcast prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BroadcastRule {
    /// `<collection>/<recordId>` topics use the collection **view** rule.
    View,
    /// `<collection>/*` and the deprecated `<collection>` topics use the
    /// collection **list** rule.
    List,
}

impl BroadcastRule {
    fn sql(self, collection: &Collection) -> Option<&str> {
        match self {
            Self::View => collection.view_rule.as_deref(),
            Self::List => collection.list_rule.as_deref(),
        }
    }
}

/// Go's six `subscriptionRuleMap` entries with the rule each one must check.
///
/// Reuses the topic helpers from `ferrobase-realtime` instead of rebuilding the
/// grammar. A collection id equal to its name collapses to three entries (Go
/// uses a map keyed by the prefix, and all entries of one prefix use the same
/// rule).
fn broadcast_prefixes(collection: &Collection, record_id: &str) -> Vec<(String, BroadcastRule)> {
    use ferrobase_realtime::topic::{
        collection_topic_prefix, record_topic_prefix, record_wildcard_topic_prefix,
    };

    let mut prefixes = Vec::with_capacity(6);
    for target in [collection.name.as_str(), collection.id.as_str()] {
        prefixes.push((record_topic_prefix(target, record_id), BroadcastRule::View));
        prefixes.push((record_wildcard_topic_prefix(target), BroadcastRule::List));
        prefixes.push((collection_topic_prefix(target), BroadcastRule::List));
    }

    let mut seen = std::collections::HashSet::new();
    prefixes.retain(|(prefix, _)| seen.insert(prefix.clone()));
    prefixes
}

/// One access-checked, shaped record event waiting to be sent.
pub(crate) struct PendingRecordEvent {
    pub(crate) client: Arc<ferrobase_realtime::Client>,
    pub(crate) message: ferrobase_realtime::Message,
}

tokio::task_local! {
    /// Realtime side effects buffered while a database transaction is open.
    ///
    /// PocketBase runs its `OnModelAfter*Success` hooks through
    /// `txInfo.OnComplete`, i.e. only after the surrounding transaction
    /// committed. A rolled-back `POST /api/batch` therefore emits no realtime
    /// events and leaves the live client auth untouched. The batch endpoint
    /// installs this queue around its transaction and either flushes it after
    /// a successful commit or drops it on rollback.
    static REALTIME_EFFECTS: Arc<RealtimeEffectQueue>;
}

/// A record broadcast deferred to transaction commit.
///
/// Rules and payloads are evaluated at flush time so the committed database
/// state and the post-commit client auth are observed (like Go's deferred
/// after-success hooks).
pub(crate) struct DeferredRecord {
    pub(crate) collection: Collection,
    pub(crate) record: Map<String, Value>,
    pub(crate) action: ferrobase_realtime::RecordAction,
}

/// A realtime side effect that must happen after the enclosing transaction.
pub(crate) enum RealtimeEffect {
    /// A record broadcast deferred until the transaction commits.
    Record(Box<DeferredRecord>),
    /// An already prepared broadcast (the delete handler must prepare before
    /// `DELETE`, while the row still exists, then send only on success).
    Send(Vec<PendingRecordEvent>),
    /// Clears the auth of the clients bound to one auth record.
    UnsetAuthRecord { collection_id: String, id: String },
    /// Clears the auth of every client bound to a collection's auth records.
    UnsetAuthCollection { collection_id: String },
    /// Deletes the storage directory of a deleted record after commit.
    ///
    /// Go's filesystem hook runs from `OnModelAfterDeleteSuccess`, which is
    /// deferred to transaction completion, so a rolled-back batch keeps the
    /// files of a deleted (and then restored) record.
    CleanupRecordFiles {
        collection: Collection,
        record_id: String,
    },
}

/// Buffers [`RealtimeEffect`]s for one transaction scope.
#[derive(Default)]
pub(crate) struct RealtimeEffectQueue {
    effects: std::sync::Mutex<Vec<RealtimeEffect>>,
}

impl RealtimeEffectQueue {
    /// Creates an empty queue.
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Runs `future` with every realtime side effect routed into this queue.
    pub(crate) async fn scope<F>(self: &Arc<Self>, future: F) -> F::Output
    where
        F: std::future::Future,
    {
        REALTIME_EFFECTS.scope(Arc::clone(self), future).await
    }

    /// Applies the buffered effects in insertion order (transaction committed).
    pub(crate) async fn flush(&self, app: &App) {
        for effect in self.take() {
            apply_realtime_effect(app, effect).await;
        }
    }

    /// Drops the buffered effects (transaction rolled back).
    pub(crate) fn discard(&self) {
        self.take();
    }

    fn push(&self, effect: RealtimeEffect) {
        self.effects
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(effect);
    }

    fn take(&self) -> Vec<RealtimeEffect> {
        std::mem::take(
            &mut *self
                .effects
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }
}

/// Reports whether a [`RealtimeEffectQueue`] is installed in the current task.
pub(crate) fn realtime_effects_active() -> bool {
    REALTIME_EFFECTS.try_with(|_| ()).is_ok()
}

/// Registers `effect` to run when the **outermost** transaction `app` is bound
/// to commits, and to be dropped when it rolls back.
///
/// The caller must have checked [`App::is_transactional`] and
/// [`App::tx_scope`]: those are exactly the filter
/// [`App::defer_transaction_completion`] applies, so a live app-owned
/// transaction always accepts the callback. PocketBase runs its realtime
/// broadcast/client-detach hooks from `txInfo.OnComplete` (`core/db.go:337-372`),
/// so a write nested in a surrounding transaction must not reach subscribers
/// before that transaction commits.
fn defer_realtime_effect_to_commit(app: &App, effect: RealtimeEffect) -> bool {
    let view = app.clone();
    app.defer_transaction_completion(Box::new(move |outcome| {
        Box::pin(async move {
            if outcome == TransactionOutcome::Committed {
                apply_realtime_effect(&view, effect).await;
            }
        })
    }))
}

/// Applies a side effect immediately, buffers it for the batch transaction, or
/// defers it to the outermost commit of a nested transaction.
async fn dispatch_or_apply_realtime_effect(app: &App, effect: RealtimeEffect) {
    if realtime_effects_active() {
        // The batch endpoint already owns an effect queue and flushes it after
        // its own commit (or drops it on rollback). Queueing here must not be
        // nested inside a second deferral.
        dispatch_realtime_effect(app, effect);
        return;
    }
    if app.is_transactional() && app.tx_scope().is_some() {
        let deferred = defer_realtime_effect_to_commit(app, effect);
        debug_assert!(deferred, "a live app-owned transaction accepts completions");
        return;
    }
    apply_realtime_effect(app, effect).await;
}

/// Applies a side effect immediately, buffers it for the batch transaction, or
/// defers it to the outermost commit of a nested transaction.
///
/// The synchronous variant used by client-detach effects, which are applied
/// without any async preparation.
pub(crate) fn dispatch_realtime_effect(app: &App, effect: RealtimeEffect) {
    let mut pending = Some(effect);
    let queued = REALTIME_EFFECTS
        .try_with(|queue| {
            queue.push(pending.take().expect("realtime effect"));
        })
        .is_ok();

    if queued {
        return;
    }
    let Some(effect) = pending else {
        return;
    };
    if app.is_transactional() && app.tx_scope().is_some() {
        // Nested in an app-owned transaction: the detach waits for the
        // outermost commit and never happens on rollback.
        let deferred = defer_realtime_effect_to_commit(app, effect);
        debug_assert!(deferred, "a live app-owned transaction accepts completions");
        return;
    }
    // Outside a transaction the effect is applied synchronously; record
    // broadcasts still need the async preparation step, so they go through
    // `dispatch_or_apply_realtime_effect` instead.
    apply_realtime_effect_now(app, effect);
}

/// Synchronous part of [`apply_realtime_effect`] for non-transactional paths.
fn apply_realtime_effect_now(app: &App, effect: RealtimeEffect) {
    match effect {
        // `Send` effects carry prepared realtime messages. They are enqueued
        // through `apply_realtime_effect` (which also runs the async record
        // preparation); the synchronous dispatcher is only used for auth/file
        // effects.
        RealtimeEffect::Send(_) => {
            debug_assert!(
                false,
                "realtime Send effect reached the synchronous dispatcher"
            );
            tracing::error!("realtime Send effect reached the synchronous dispatcher");
        }
        RealtimeEffect::UnsetAuthRecord { collection_id, id } => {
            app.realtime_broker()
                .unset_auth_by_record(&collection_id, &id);
        }
        RealtimeEffect::UnsetAuthCollection { collection_id } => {
            app.realtime_broker()
                .unset_auth_by_collection(&collection_id);
        }
        // Record broadcasts are never dispatched synchronously; `broadcast_record`
        // prepares them before calling this helper.
        RealtimeEffect::Record(_) => {}
        // Files are only removed from the async flush, never from the
        // synchronous dispatcher (a transaction is always open when it is used).
        RealtimeEffect::CleanupRecordFiles { .. } => {}
    }
}

/// Async application used by [`RealtimeEffectQueue::flush`].
pub(crate) async fn apply_realtime_effect(app: &App, effect: RealtimeEffect) {
    match effect {
        RealtimeEffect::Record(deferred) => {
            let pending = prepare_record_broadcast(
                app,
                &deferred.collection,
                &deferred.record,
                deferred.action,
            )
            .await;
            send_record_events(app, pending);
        }
        // Prepared record messages (delete dry-cache), enqueued fire-and-forget
        // like every other record broadcast.
        RealtimeEffect::Send(pending) => send_record_events(app, pending),
        RealtimeEffect::CleanupRecordFiles {
            collection,
            record_id,
        } => cleanup_record_files(app, &collection, &record_id).await,
        other => apply_realtime_effect_now(app, other),
    }
}

/// Clears the realtime auth of the clients bound to an auth record.
///
/// Mirrors Go's `realtimeUpdateClientsAuth` / `realtimeUnsetClientsAuthByRecordModelOrProxy`
/// (token key rotation and auth record deletion). Non-auth collections are
/// ignored.
pub(crate) fn unset_clients_auth_for_record(app: &App, collection: &Collection, id: &str) {
    if collection.collection_type != ferrobase_schema::CollectionType::Auth {
        return;
    }
    dispatch_realtime_effect(
        app,
        RealtimeEffect::UnsetAuthRecord {
            collection_id: collection.id.clone(),
            id: id.to_owned(),
        },
    );
}

/// Deletes every pending `_otps` row of an auth record inside an existing
/// transaction.
///
/// Mirrors Go's `DeleteAllOTPsByRecord` hook (`core/otp_model.go`), which runs
/// whenever `tokenKey` changes to minimize token/OTP hijacking (finding F4).
pub(crate) fn delete_otps_for_record_conn(
    conn: &rusqlite::Connection,
    collection_id: &str,
    record_id: &str,
) -> rusqlite::Result<usize> {
    let statement = SqliteBuilder::new()
        .delete(
            "_otps",
            Some(Box::new(HashExp::new(dbx_params([
                ("collectionRef", json!(collection_id)),
                ("recordRef", json!(record_id)),
            ])))),
        )
        .to_sql()
        .map_err(dbx_to_rusqlite_error)?;
    conn.execute(
        &statement.sql,
        params_from_iter(dbx_bind_values(&statement).iter()),
    )
}

/// Selects the pending OTP rows of one record in PocketBase's order
/// (`core/otp_query.go:11-23`: `created DESC`).
const OTP_ROWS_BY_RECORD_SQL: &str = "SELECT `id`, `collectionRef`, `recordRef`, `password`, `sentTo`, `created`, `updated` FROM `_otps` WHERE `collectionRef` = ?1 AND `recordRef` = ?2 ORDER BY `created` DESC";

/// Deletes every pending `_otps` row of an auth record through the model-delete
/// slot.
///
/// PocketBase's token-key rotation hook runs *after* the record UPDATE and calls
/// `DeleteAllOTPsByRecord`, which loads the OTP models and calls `app.Delete` on
/// each (`core/otp_model.go:122-153`, `core/otp_query.go:62-78`), so every
/// `OnModelDelete*` slot fires once per `_otps` row. The caller is already
/// inside the record update's `transaction_scoped`, so the deletes and a
/// rejected hook roll back with the UPDATE.
async fn delete_otps_for_record_model(
    app: &App,
    collection_name: &str,
    collection_id: &str,
    record_id: &str,
) -> Result<(), ApiError> {
    let rows = load_otp_rows(app, collection_id, record_id).await?;
    for row in rows {
        let otp_id = row
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let write_app = app.clone();
        app.write_other_model(
            ferrobase_auth::COLLECTION_NAME_OTPS,
            row,
            ModelAction::Delete,
            move || {
                let app = write_app;
                async move {
                    app.db()
                        .with_write_transaction(move |conn| {
                            conn.execute("DELETE FROM `_otps` WHERE `id` = ?1", [otp_id.as_str()])
                        })
                        .await
                        .map(|_| ())
                        .map_err(ferrobase_core::Error::from)
                }
            },
        )
        .await
        .map_err(|error| otps_delete_model_error(collection_name, record_id, &error))?;
    }
    Ok(())
}

/// Loads the OTP rows the delete hooks observe, as the model JSON PocketBase
/// exposes through `event.Model` (all `_otps` columns are text).
async fn load_otp_rows(
    app: &App,
    collection_id: &str,
    record_id: &str,
) -> Result<Vec<Value>, ApiError> {
    let collection_id = collection_id.to_owned();
    let record_id = record_id.to_owned();
    app.db()
        .with_conn(move |conn| {
            let mut statement = conn.prepare(OTP_ROWS_BY_RECORD_SQL)?;
            let rows =
                statement.query_map([collection_id.as_str(), record_id.as_str()], |row| {
                    let mut value = Map::new();
                    for (index, field) in [
                        "id",
                        "collectionRef",
                        "recordRef",
                        "password",
                        "sentTo",
                        "created",
                        "updated",
                    ]
                    .iter()
                    .enumerate()
                    {
                        value.insert((*field).to_owned(), Value::String(row.get(index)?));
                    }
                    Ok(Value::Object(value))
                })?;
            rows.collect()
        })
        .await
        .map_err(|error| {
            tracing::warn!(%error, "load record otps failed");
            ApiError::internal(crate::hook_errors::GENERIC_HOOK_MESSAGE)
        })
}

/// Renders a rejected `_otps` model delete as PocketBase's token-key rotation
/// failure.
///
/// PB's `OnRecordUpdateExecute` handler wraps the delete error with
/// `[<collection>] failed to delete all previous OTPs for record "<id>": <err>`
/// (`core/otp_model.go:136-148`), and the update handler then answers the
/// record-update envelope (`apis/record_crud.go:521`).
fn otps_delete_model_error(
    collection_name: &str,
    record_id: &str,
    error: &ferrobase_core::Error,
) -> ApiError {
    use crate::hook_errors::{HookStage, hook_error, hook_error_text, with_driver_error};

    match error {
        ferrobase_core::Error::Db(_) => with_driver_error(
            ApiError::bad_request(crate::hook_errors::record_hook_message(
                RecordAction::Update,
            )),
            error,
        ),
        ferrobase_core::Error::Api { .. } => {
            hook_error(HookStage::Record(RecordAction::Update), error)
        }
        other => {
            let message = format!(
                "[{collection_name}] failed to delete all previous OTPs for record \"{record_id}\": {}",
                hook_error_text(other)
            );
            hook_error(
                HookStage::Record(RecordAction::Update),
                &ferrobase_core::Error::Hook(message),
            )
        }
    }
}

/// Clears the realtime auth of every client authenticated against a collection.
///
/// Mirrors Go's `realtimeUnsetClientsAuthByCollection` (auth secret rotation or
/// auth collection deletion).
pub(crate) fn unset_clients_auth_for_collection(app: &App, collection: &Collection) {
    if collection.collection_type != ferrobase_schema::CollectionType::Auth {
        return;
    }
    dispatch_realtime_effect(
        app,
        RealtimeEffect::UnsetAuthCollection {
            collection_id: collection.id.clone(),
        },
    );
}

/// Broadcasts a record event to every eligible subscription.
///
/// The whole effect (including the access-check preparation, which reads the
/// committed database and the post-commit client auth) is deferred when the
/// write runs inside the batch transaction or a nested app-owned transaction.
async fn broadcast_record(
    app: &App,
    collection: &Collection,
    record: &Map<String, Value>,
    action: ferrobase_realtime::RecordAction,
) {
    dispatch_or_apply_realtime_effect(
        app,
        RealtimeEffect::Record(Box::new(DeferredRecord {
            collection: collection.clone(),
            record: record.clone(),
            action,
        })),
    )
    .await;
}

/// Evaluates rules and builds the per-client messages without sending them.
///
/// The delete handler uses this before `DELETE` so the access checks (and
/// `expand` lookups) still see the record, then sends only if the delete
/// succeeded, matching PocketBase's delete dry-cache.
pub(crate) async fn prepare_record_broadcast(
    app: &App,
    collection: &Collection,
    record: &Map<String, Value>,
    action: ferrobase_realtime::RecordAction,
) -> Vec<PendingRecordEvent> {
    let broker = app.realtime_broker();
    let clients = broker.clients_vec();
    if clients.is_empty() {
        return Vec::new();
    }

    let record_id = record.get("id").and_then(Value::as_str).unwrap_or_default();
    let prefixes = broadcast_prefixes(collection, record_id);

    // Auth is identical for every subscription of one client, so resolve it
    // once (Go reads the `auth` store key on each prefix check). The auth
    // identity is the only source of truth: a stale metadata flag must never
    // be able to promote a guest to superuser.
    let clients: Vec<_> = clients
        .into_iter()
        .map(|client| {
            let auth = client_auth_context(app, &client);
            let is_superuser = auth.as_ref().is_some_and(|auth| auth.record.is_superuser());
            (client, auth, is_superuser)
        })
        .collect();

    let mut pending = Vec::new();

    for (prefix, rule) in prefixes {
        for (client, auth, is_superuser) in &clients {
            let mut subscriptions: Vec<_> = client
                .subscriptions_matching(&[prefix.as_str()])
                .into_iter()
                .collect();
            if subscriptions.is_empty() {
                continue;
            }
            // Go map iteration is unordered; sort for deterministic delivery.
            subscriptions.sort_by(|left, right| left.0.cmp(&right.0));

            for (subscription, options) in subscriptions {
                if !subscription_can_access(
                    app,
                    collection,
                    record,
                    rule,
                    &options,
                    auth.as_ref(),
                    *is_superuser,
                )
                .await
                {
                    continue;
                }

                let data =
                    subscription_record_data(app, collection, record, &options, auth.as_ref())
                        .await;
                let Ok(message) =
                    ferrobase_realtime::Message::record(subscription.as_str(), action, data)
                else {
                    continue;
                };
                pending.push(PendingRecordEvent {
                    client: Arc::clone(client),
                    message,
                });
            }
        }
    }

    pending
}

/// Enqueues prepared events fire-and-forget, like PocketBase's
/// `routine.FireAndForget(func() { client.Send(message) })`.
///
/// Every message is appended to its client's unbounded outbox (see
/// [`ferrobase_realtime::Client::send`]) and the mutation returns immediately:
/// a stalled SSE consumer cannot delay it or another client. Message order is
/// preserved per client by the connection task, which is the single consumer of
/// the outbox. Only a connection that is already gone reports `failed`.
fn send_record_events(app: &App, pending: Vec<PendingRecordEvent>) {
    if pending.is_empty() {
        return;
    }

    let report = app.realtime_broker().deliver_many(
        pending
            .into_iter()
            .map(|event| (event.client, event.message)),
    );

    if report.failed > 0 {
        tracing::warn!(
            delivered = report.delivered,
            failed = report.failed,
            "realtime record delivery missed a disconnected client"
        );
    }
}

/// Rebuilds the client's [`AuthContext`] from the data bound by
/// `GET/POST /api/realtime`.
fn client_auth_context(app: &App, client: &ferrobase_realtime::Client) -> Option<AuthContext> {
    let identity = client.auth_identity()?;
    let collection_name = app
        .collection(&identity.collection_id)
        .map(|collection| collection.name.clone())
        .unwrap_or_default();

    Some(AuthContext {
        record: crate::auth::AuthRecord {
            id: identity.id,
            collection_id: identity.collection_id,
            collection_name,
        },
        token: String::new(),
    })
}

/// Go's `realtimeCanAccessRecord`: the access rule (view for record topics,
/// list for wildcard topics) plus the per-subscription `?filter=` query option.
///
/// Superusers bypass the collection rule but not their own subscription filter,
/// matching `CanAccessRecord` + the filter branch of `realtimeCanAccessRecord`.
async fn subscription_can_access(
    app: &App,
    collection: &Collection,
    record: &Map<String, Value>,
    rule: BroadcastRule,
    options: &ferrobase_realtime::SubscriptionOptions,
    auth: Option<&AuthContext>,
    is_superuser: bool,
) -> bool {
    let record_id = record.get("id").and_then(Value::as_str).unwrap_or_default();

    if !is_superuser {
        match rule.sql(collection) {
            // `nil` rule: only superusers can access the collection.
            None => return false,
            // Empty rule: public.
            Some("") => {}
            Some(rule_sql) => {
                if !record_satisfies_rule_with_options(
                    app, collection, record_id, rule_sql, auth, options,
                )
                .await
                .unwrap_or(false)
                {
                    return false;
                }
            }
        }
    }

    let filter = options
        .query
        .get("filter")
        .map(String::as_str)
        .unwrap_or_default();
    if filter.is_empty() {
        return true;
    }

    // Go's `checkForSuperuserOnlyRuleFields`: a non-superuser filter may not
    // reference the superuser-only request macros. Invalid filters deny the
    // event (never the whole broadcast).
    if !is_superuser && has_superuser_only_rule_fields(options) {
        return false;
    }

    record_satisfies_filter(app, collection, record_id, filter, auth, options)
        .await
        .unwrap_or(false)
}

/// Go's `checkForSuperuserOnlyRuleFields` for subscription query options.
///
/// Go checks the `filter` and `sort` query params; subscriptions never use a
/// sort, but checking it keeps the behavior identical for any extra option the
/// SDK might forward.
fn has_superuser_only_rule_fields(options: &ferrobase_realtime::SubscriptionOptions) -> bool {
    const SUPERUSER_ONLY: [&str; 2] = ["@collection.", "@request."];

    ["filter", "sort"].iter().any(|param| {
        options
            .query
            .get(*param)
            .is_some_and(|value| SUPERUSER_ONLY.iter().any(|field| value.contains(field)))
    })
}

/// Builds the per-subscription record payload: expand first, then `fields`.
///
/// The starting copy mirrors Go's `record.Fresh()`: any `expand` inherited from
/// the HTTP request that triggered the broadcast is dropped before applying the
/// subscription's own `?expand=` option.
async fn subscription_record_data(
    app: &App,
    collection: &Collection,
    record: &Map<String, Value>,
    options: &ferrobase_realtime::SubscriptionOptions,
    auth: Option<&AuthContext>,
) -> Value {
    let mut record = record.clone();
    record.remove("expand");
    // Realtime rules/filters/expansion see the subscription's mock request
    // (`GET`, headers and query options, `context = "realtime"`).
    let request_info = RequestInfo::from_subscription(options);

    if let Some(expand) = options.query.get("expand").filter(|spec| !spec.is_empty()) {
        // Subscription expansion enforces the target view rule against the
        // subscription client's auth, exactly like HTTP request expansion.
        expand_record(
            app,
            collection,
            &mut record,
            expand,
            auth,
            Some(&request_info),
        )
        .await;
    }

    // Apply the same hidden-field/emailVisibility rules as the HTTP record
    // endpoints. The subscription's auth decides what this client may see, so
    // a hidden field or another user's email can never leak through SSE.
    let record = crate::record_visibility::visible_record(
        app,
        collection,
        &record,
        auth,
        Some(&request_info),
    )
    .await;
    let value = Value::Object(record);

    match options.query.get("fields").filter(|spec| !spec.is_empty()) {
        // On a picker error PocketBase logs and keeps the whole record.
        Some(fields) => crate::pick_fields::pick_fields(&value, fields).unwrap_or(value),
        None => value,
    }
}

/// Go's `maxNestedRels` (`core/record_field_resolver_runner.go`): the maximum
/// expansion depth; deeper path segments are silently ignored.
const MAX_NESTED_RELS: usize = 6;

pub(crate) async fn expand_record(
    app: &App,
    collection: &Collection,
    record: &mut Map<String, Value>,
    spec: &str,
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
) {
    expand_record_inner(app, collection, record, spec, auth, request, None).await;
}

/// Expands a batch of records from the same collection.
///
/// Go's `ExpandRecords` resolves an invalid nested path once for the whole
/// batch: if any record has a related row, the recursion fails and *no* record
/// initializes its `expand` store; if the batch has no related rows at all,
/// every record still gets `"expand":{}`. A per-record decision (as used by the
/// single-record endpoints) cannot reproduce that mix.
pub(crate) async fn expand_record_batch(
    app: &App,
    collection: &Collection,
    records: &mut [Map<String, Value>],
    spec: &str,
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
) {
    let mut flags = std::collections::HashMap::new();
    for path in normalize_expands(spec) {
        if validate_expand_path(app, collection, &path).is_ok() {
            continue;
        }
        let first = path.split('.').next().unwrap_or(path.as_str());
        let Ok(target) = resolve_expand_target(app, collection, first) else {
            continue;
        };
        let mut has_relation = false;
        for record in records.iter() {
            if let Some(back_field_name) = target.back_relation.as_deref() {
                let Some(back_field) = target.target.field(back_field_name) else {
                    has_relation = true;
                    break;
                };
                let parent_id = record.get("id").and_then(Value::as_str).unwrap_or_default();
                let related = if parent_id.is_empty() {
                    Vec::new()
                } else {
                    back_relation_ids(app, &target.target, back_field, parent_id)
                        .await
                        .unwrap_or_default()
                };
                if !related.is_empty() {
                    has_relation = true;
                    break;
                }
            } else if !relation_ids(record.get(first)).is_empty() {
                has_relation = true;
                break;
            }
        }
        flags.insert(path, has_relation);
    }
    for record in records.iter_mut() {
        expand_record_inner(app, collection, record, spec, auth, request, Some(&flags)).await;
    }
}

async fn expand_record_inner(
    app: &App,
    collection: &Collection,
    record: &mut Map<String, Value>,
    spec: &str,
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
    invalid_nested_flags: Option<&std::collections::HashMap<String, bool>>,
) {
    // Go's `expandFetch` evaluates the target view rules with a shallow clone
    // of the request info whose context is `"expand"`.
    let request = request.map(|info| info.in_context(REQUEST_CONTEXT_EXPAND));
    for path in normalize_expands(spec) {
        // Go resolves the first segment before recursing into the nested path.
        // A fully unknown first segment fails for every record; a valid first
        // segment with an invalid nested path only initializes `expand` when
        // the recursion sees zero related rows (handled below).
        if let Err(error) = validate_expand_path(app, collection, &path) {
            tracing::warn!(%error, path = %path, "invalid expand path");
            // Go resolves the first path segment before recursing into the
            // rest. When only a nested segment is invalid, the outer relation
            // still initializes the `expand` store for records whose first
            // relation is empty (the nested recursion sees zero records and
            // returns nil); records with related rows fail before
            // `SetExpand`, so they keep no `expand` key. A fully unknown first
            // segment fails for every record.
            let first = path.split('.').next().unwrap_or(path.as_str());
            if let Some(has_relation) = invalid_nested_flags.and_then(|flags| flags.get(&path)) {
                if !*has_relation {
                    ensure_expand(record);
                }
                continue;
            }
            if let Ok(target) = resolve_expand_target(app, collection, first) {
                let empty = if let Some(back_field_name) = target.back_relation.as_deref() {
                    match target.target.field(back_field_name) {
                        Some(back_field) => {
                            let parent_id =
                                record.get("id").and_then(Value::as_str).unwrap_or_default();
                            if parent_id.is_empty() {
                                true
                            } else {
                                back_relation_ids(app, &target.target, back_field, parent_id)
                                    .await
                                    .map(|ids| ids.is_empty())
                                    .unwrap_or(true)
                            }
                        }
                        None => true,
                    }
                } else {
                    relation_ids(record.get(first)).is_empty()
                };
                if empty {
                    ensure_expand(record);
                }
            }
            continue;
        }
        if let Err(error) =
            expand_path(app, collection, record, &path, auth, request.as_ref(), 1).await
        {
            // Go records the failed expand and leaves the relation out of the
            // `expand` payload (a failed view-rule check must never leak the
            // target records).
            tracing::warn!(%error, path = %path, "failed to expand relation");
        }
    }
}

/// Go's `normalizeExpands`: strips spaces and edge dots, drops empty segments,
/// merges self-containing paths (`a.b.c` wins over `a.b`) and de-duplicates.
fn normalize_expands(spec: &str) -> Vec<String> {
    let mut normalized = Vec::new();
    for candidate in spec.split(',') {
        let candidate = candidate.replace(' ', "");
        let candidate = candidate.trim_matches('.');
        if !candidate.is_empty() {
            normalized.push(candidate.to_owned());
        }
    }

    let mut result: Vec<String> = Vec::new();
    for (index, path) in normalized.iter().enumerate() {
        let contained = normalized
            .iter()
            .enumerate()
            .any(|(other, candidate)| other != index && candidate.starts_with(&format!("{path}.")));
        if !contained && !result.contains(path) {
            result.push(path.clone());
        }
    }
    result
}

/// Returns the `(collection, field)` parts of a back relation field name
/// (`<collection>_via_<relationField>`, Go's `indirectExpandRegex`).
///
/// Collection ids contain underscores, hence the split is anchored on the last
/// `_via_` (Go's greedy `(\w+)` first group behaves the same way).
fn parse_back_relation_field(name: &str) -> Option<(&str, &str)> {
    fn is_word(value: &str) -> bool {
        !value.is_empty()
            && value
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    }

    let (collection, field) = name.rsplit_once("_via_")?;
    (is_word(collection) && is_word(field)).then_some((collection, field))
}

/// Ensures the record has an `expand` member (Go's `SetExpand(nil)`), so a
/// requested expansion always serializes as `"expand":{}` when empty.
fn ensure_expand(record: &mut Map<String, Value>) {
    record
        .entry("expand".to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
}

/// Extracts the relation id(s) of a stored relation field value, in order.
fn relation_ids(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(id)) if !id.is_empty() => vec![id.clone()],
        Some(Value::Array(values)) => values
            .iter()
            .filter_map(|value| value.as_str().map(str::to_owned))
            .filter(|id| !id.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

/// `SELECT id ... WHERE <back field matches parent> LIMIT 1000`.
///
/// The back field can be a single text column or a JSON array depending on its
/// `maxSelect`; Go uses `json_each` for multiple relations. The dbx
/// [`json_each_exists`] expression owns that set-returning subquery with the
/// parent id bound. Single-value relations use the equality `HashExp` so the
/// column is quoted by the builder.
fn back_relation_statement(
    back_collection: &Collection,
    back_field: &Field,
    parent_id: &str,
) -> Result<SqlExpr, ferrobase_dbx::DbxError> {
    let predicate: Box<dyn Expression> = if is_multi_field(back_field) {
        Box::new(json_each_exists(
            &back_collection.name,
            &back_field.name,
            json!(parent_id),
        ))
    } else {
        Box::new(HashExp::new(dbx_params([(
            back_field.name.as_str(),
            json!(parent_id),
        )])))
    };
    SelectQuery::new(&["id"])
        .from_table(back_collection.name.clone())
        .where_(predicate)
        .limit(1000)
        .to_sql()
}

/// Back relation record ids for one parent record (Go's `expandRecords`
/// indirect relation preparation query).
async fn back_relation_ids(
    app: &App,
    back_collection: &Collection,
    back_field: &Field,
    parent_id: &str,
) -> Result<Vec<String>, String> {
    let statement = back_relation_statement(back_collection, back_field, parent_id)
        .map_err(|error| error.to_string())?;
    let values = dbx_bind_values(&statement);
    let sql = statement.sql;
    app.db()
        .with_conn_retry(move |conn| {
            let mut statement = conn.prepare(&sql)?;
            let ids = statement
                .query_map(params_from_iter(values.iter()), |row| {
                    row.get::<_, String>(0)
                })?
                .collect::<rusqlite::Result<Vec<String>>>()?;
            Ok(ids)
        })
        .await
        .map_err(|error| error.to_string())
}

/// Resolved target of one `expand` path segment.
struct ExpandTarget {
    target: Arc<Collection>,
    multiple: bool,
    back_relation: Option<String>,
}

/// Resolves a single `expand` path segment against a collection.
///
/// Go resolves a back relation (`comments_via_post`) when no direct field
/// matches: the prefix names the related collection (by name or id) and the
/// suffix its relation field, which must point back to the current collection.
fn resolve_expand_target(
    app: &App,
    collection: &Collection,
    field_name: &str,
) -> Result<ExpandTarget, String> {
    if let Some(field) = collection.field(field_name) {
        if field.field_type != FieldType::Relation {
            return Err(format!(
                "field {field_name:?} in collection {:?} is not a relation",
                collection.name
            ));
        }
        let options = field
            .as_relation()
            .map_err(|_| format!("invalid relation field {field_name:?}"))?;
        let target = app.collection(&options.collection_id).ok_or_else(|| {
            format!(
                "couldn't find related collection {:?} for field {field_name:?}",
                options.collection_id
            )
        })?;
        return Ok(ExpandTarget {
            target,
            multiple: options.max_select > 1,
            back_relation: None,
        });
    }

    let (back_collection_name, back_field_name) = parse_back_relation_field(field_name)
        .ok_or_else(|| {
            format!(
                "couldn't find relation field {field_name:?} in collection {:?}",
                collection.name
            )
        })?;
    let back_collection = app
        .collection(back_collection_name)
        .ok_or_else(|| format!("couldn't find back-related collection {back_collection_name:?}"))?;
    let back_field = back_collection.field(back_field_name).ok_or_else(|| {
        format!(
            "couldn't find back-relation field {back_field_name:?} in collection {:?}",
            back_collection.name
        )
    })?;
    if back_field.field_type != FieldType::Relation {
        return Err(format!(
            "back relation field {back_field_name:?} in collection {:?} is not a relation",
            back_collection.name
        ));
    }
    let back_options = back_field
        .as_relation()
        .map_err(|_| format!("invalid back relation field {back_field_name:?}"))?;
    if back_options.collection_id != collection.id {
        return Err(format!(
            "invalid collection reference of back relation field {back_field_name:?}"
        ));
    }
    // Go expands back relations as a list unless the back field has a
    // single-column unique index (then at most one record can match).
    let multiple =
        find_single_column_unique_index(&back_collection.indexes, back_field_name).is_none();
    let back_relation = Some(back_field.name.clone());
    Ok(ExpandTarget {
        target: back_collection,
        multiple,
        back_relation,
    })
}

/// `SELECT * FROM target WHERE [view rule AND] id IN (...)`.
///
/// The view rule enters as a `RawExpr` first, then `is_in` appends one bound
/// placeholder per relation id; dbx rebases both into a single `?1..?N`
/// sequence.
fn expand_records_statement(
    target: &Collection,
    view_rule: Option<(&str, &[SqlValue])>,
    ids: &[String],
) -> Result<SqlExpr, ferrobase_dbx::DbxError> {
    let mut terms: Vec<Box<dyn Expression>> = Vec::new();
    if let Some((rule_sql, rule_params)) = view_rule {
        terms.push(Box::new(RawExpr::new(
            format!("({rule_sql})"),
            rule_params.iter().map(sql_value_to_json).collect(),
        )));
    }
    terms.push(Box::new(is_in(
        "id",
        ids.iter().cloned().map(Value::String).collect(),
    )));
    SelectQuery::new(&["*"])
        .from_table(target.name.clone())
        .where_(And::new(terms))
        .to_sql()
}

/// Schema-walks an expand path once before any record is touched.
///
/// Go's `ExpandRecords` resolves the whole path up-front, so a nested path on
/// a non-relation (`author.email`) fails before `Record.SetExpand` is called
/// and the response omits the `expand` key entirely. Returning `Err` here lets
/// [`expand_record`] skip the path instead of emitting `"expand":{}` for the
/// records that have no relation ids.
fn validate_expand_path(app: &App, collection: &Collection, path: &str) -> Result<(), String> {
    let mut current = collection.clone();
    for (index, segment) in path.split('.').enumerate() {
        // Go's `maxNestedRels`: deeper segments are silently ignored.
        if index + 1 > MAX_NESTED_RELS {
            return Ok(());
        }
        let resolved = resolve_expand_target(app, &current, segment)?;
        current = resolved.target.as_ref().clone();
    }
    Ok(())
}

/// Expands one normalized relation path, recursing into the remaining path.
async fn expand_path(
    app: &App,
    collection: &Collection,
    record: &mut Map<String, Value>,
    path: &str,
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
    recursion_level: usize,
) -> Result<(), String> {
    if path.is_empty() || recursion_level > MAX_NESTED_RELS {
        return Ok(());
    }

    let (field_name, nested) = match path.split_once('.') {
        Some((field, rest)) => (field, Some(rest)),
        None => (path, None),
    };

    let ExpandTarget {
        target,
        multiple,
        back_relation,
    } = resolve_expand_target(app, collection, field_name)?;

    // Go's `expandFetch`: superusers bypass the target view rule; a nil rule
    // denies everyone else; an empty rule is public; otherwise the rule is
    // AND-ed into the target query.
    let view_rule = expand_view_rule(&target, app.collections().as_slice(), auth, request)?;

    let mut ids = match &back_relation {
        Some(back_field_name) => {
            let parent_id = record.get("id").and_then(Value::as_str).unwrap_or_default();
            if parent_id.is_empty() {
                Vec::new()
            } else {
                let back_field = target
                    .field(back_field_name)
                    .ok_or_else(|| format!("missing back relation field {back_field_name:?}"))?;
                back_relation_ids(app, &target, back_field, parent_id).await?
            }
        }
        None => relation_ids(record.get(field_name)),
    };
    // Preserve the relation order while fetching every id once.
    let mut seen = std::collections::HashSet::new();
    ids.retain(|id| seen.insert(id.clone()));
    let ids = ids;

    let mut rows: Vec<Map<String, Value>> = Vec::new();
    if !ids.is_empty() {
        let target_for_query = Arc::clone(&target);
        let statement = expand_records_statement(
            &target_for_query,
            view_rule
                .as_ref()
                .map(|(sql, params)| (sql.as_str(), params.as_slice())),
            &ids,
        )
        .map_err(|error| error.to_string())?;
        let values = dbx_bind_values(&statement);
        let sql = statement.sql;
        rows = app
            .db()
            .with_conn_retry(move |conn| -> rusqlite::Result<Vec<Map<String, Value>>> {
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(params_from_iter(values.iter()), |row| {
                    row_to_record(&target_for_query, row)
                })?;
                rows.map(|row| row.map(|record| record.to_api_map()))
                    .collect()
            })
            .await
            .map_err(|error| error.to_string())?;
    }

    // Go expands the remaining path on the fetched records before attaching
    // them, so a nested failure omits the whole top-level expansion.
    if let Some(nested) = nested {
        for row in &mut rows {
            Box::pin(expand_path(
                app,
                &target,
                row,
                nested,
                auth,
                request,
                recursion_level + 1,
            ))
            .await?;
        }
    }

    // Hide the expanded collection's hidden fields / non-visible emails from
    // the viewer before attaching the records (Go's `expandFetch` calls
    // `autoResolveRecordsFlags` and serializes each expanded record with the
    // request's auth).
    let mut by_id: std::collections::HashMap<String, Map<String, Value>> =
        std::collections::HashMap::with_capacity(rows.len());
    for mut row in rows {
        let Some(id) = row.get("id").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        row.insert("collectionId".to_owned(), json!(target.id));
        row.insert("collectionName".to_owned(), json!(target.name));
        let row = crate::record_visibility::visible_record(app, &target, &row, auth, request).await;
        by_id.insert(id, row);
    }

    let mut children = Vec::new();
    for id in &ids {
        if let Some(child) = by_id.remove(id) {
            children.push(Value::Object(child));
        }
    }
    if children.is_empty() {
        // Go initializes the record's expand store even when nothing was
        // resolved (denied by the target `viewRule`, empty relation), so the
        // serialized record contains `"expand":{}` rather than omitting it.
        record
            .entry("expand".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        return Ok(());
    }

    let incoming = if multiple {
        Value::Array(children)
    } else {
        children.into_iter().next().unwrap_or(Value::Null)
    };
    merge_record_expand(record, field_name, incoming);

    // Go initializes `expand` for every processed record, even when nothing
    // was expanded, so the response always carries `"expand":{}` for a
    // successful expansion path.
    ensure_expand(record);
    Ok(())
}

/// Applies the target collection view rule to an expansion fetch.
fn expand_view_rule(
    target: &Collection,
    collections: &[Collection],
    auth: Option<&AuthContext>,
    request: Option<&RequestInfo>,
) -> Result<Option<(String, Vec<SqlValue>)>, String> {
    if auth.is_some_and(|auth| auth.record.is_superuser()) {
        return Ok(None);
    }
    match target.view_rule.as_deref() {
        None => Err(format!(
            "only superusers can view collection {:?} records",
            target.name
        )),
        Some("") => Ok(None),
        Some(rule) => {
            // Even without an HTTP request the expansion still runs in the
            // `"expand"` context (Go clones the request info and overrides the
            // context).
            let fallback = RequestInfo {
                context: REQUEST_CONTEXT_EXPAND.to_owned(),
                ..RequestInfo::default()
            };
            let request = request.unwrap_or(&fallback);
            compile_expression(target, collections, rule, auth, Some(request)).map(Some)
        }
    }
}

/// Inserts an expansion while preserving previously expanded branches.
///
/// Expanding `a.b` and `a.c` runs two passes; the second pass must keep `b`
/// (Go's `Record.MergeExpand`).
fn merge_record_expand(record: &mut Map<String, Value>, field: &str, incoming: Value) {
    let expand = record
        .entry("expand".to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(expanded) = expand.as_object_mut() else {
        return;
    };
    let merged = match expanded.get(field) {
        Some(existing) => merge_expand_value(existing, &incoming),
        None => incoming,
    };
    expanded.insert(field.to_owned(), merged);
}

fn merge_expand_value(existing: &Value, incoming: &Value) -> Value {
    match (existing, incoming) {
        (Value::Object(old), Value::Object(new)) => match (old.get("id"), new.get("id")) {
            (Some(old_id), Some(new_id)) if old_id == new_id => {
                let mut merged = new.clone();
                if let Some(old_expand) = old.get("expand").and_then(Value::as_object) {
                    let entry = merged
                        .entry("expand")
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(new_expand) = entry.as_object_mut() {
                        for (key, value) in old_expand {
                            let merged_value = match new_expand.get(key) {
                                Some(current) => merge_expand_value(value, current),
                                None => value.clone(),
                            };
                            new_expand.insert(key.clone(), merged_value);
                        }
                    }
                }
                Value::Object(merged)
            }
            _ => incoming.clone(),
        },
        (Value::Array(old), Value::Array(new)) => {
            let mut merged = new.clone();
            for old_item in old {
                let Some(old_id) = old_item.get("id") else {
                    merged.push(old_item.clone());
                    continue;
                };
                match merged
                    .iter_mut()
                    .find(|item| item.get("id").is_some() && item.get("id") == Some(old_id))
                {
                    Some(new_item) => *new_item = merge_expand_value(old_item, new_item),
                    None => merged.push(old_item.clone()),
                }
            }
            Value::Array(merged)
        }
        _ => incoming.clone(),
    }
}

pub(crate) struct UploadPart {
    pub(crate) field: String,
    pub(crate) upload: ferrobase_files::Upload,
}

/// Describes one parsed multipart part for the request-hook snapshot.
///
/// Mirrors `filesystem.NewFileFromMultipart` (`tools/filesystem/file.go:81-90`),
/// which PocketBase's `e.FindUploadedFiles(field)` returns: the name is the
/// content-normalized filename (`File.Name`), the field is the multipart key
/// (`Request.MultipartForm.File[field]`) and the type is the client-declared
/// part type, falling back to the bytes-detected one.
fn hook_upload_descriptor(part: &UploadPart) -> UploadDescriptor {
    let upload = &part.upload;
    UploadDescriptor {
        name: ferrobase_files::normalize_filename_with_content(
            &upload.original_name,
            &upload.bytes,
        ),
        field: Some(part.field.clone()),
        size: upload.bytes.len() as u64,
        mime: upload
            .content_type
            .clone()
            .unwrap_or_else(|| ferrobase_files::mime::detect_content_type(&upload.bytes)),
        temp_path: None,
    }
}

async fn read_record_body(
    request: Request,
    collection: &Collection,
) -> Result<(Map<String, Value>, Vec<UploadPart>), ApiError> {
    let invalid_format =
        || ApiError::bad_request("Failed to load the submitted data due to invalid formatting.");

    // `BindBody` equivalents: JSON by default, `multipart/form-data` for
    // uploads and `application/x-www-form-urlencoded` for HTML forms/SDKs
    // (`Request.ParseForm`).
    let is_multipart = crate::request_body::is_multipart(&request);
    let is_urlencoded = crate::request_body::is_urlencoded(&request);
    if !is_multipart && !is_urlencoded {
        // Go's `BindBody`: any content type other than JSON/XML/form is
        // rejected with `Unsupported Content-Type.` instead of being parsed as
        // JSON. A zero-length body returns early with an empty map.
        let content_type = request
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let body = to_bytes(
            request.into_body(),
            crate::body_limit::collection_body_limit(collection),
        )
        .await
        .map_err(|_| ApiError::bad_request(GENERIC_BAD_REQUEST))?;
        if body.is_empty() {
            return Ok((Map::new(), Vec::new()));
        }
        if !content_type.starts_with("application/json") {
            if content_type.starts_with("text/xml") || content_type.starts_with("application/xml") {
                // The record handlers have no XML form; Go's decoder fails on
                // the map target and reports the generic bad request.
                return Err(ApiError::bad_request(GENERIC_BAD_REQUEST));
            }
            return Err(ApiError::bad_request("Unsupported Content-Type."));
        }
        let value: Value = serde_json::from_slice(&body)
            .map_err(|_| ApiError::bad_request(GENERIC_BAD_REQUEST))?;
        let object = value
            .as_object()
            .cloned()
            .ok_or_else(|| ApiError::bad_request(GENERIC_BAD_REQUEST))?;
        return Ok((object, Vec::new()));
    }

    if is_urlencoded {
        let body = to_bytes(
            request.into_body(),
            crate::body_limit::collection_body_limit(collection),
        )
        .await
        .map_err(|_| invalid_format())?;
        let (mut data, json_payload) = parse_urlencoded_record_body(collection, &body)?;
        if let Some(payload) = json_payload {
            for (key, value) in payload {
                data.insert(key, value);
            }
        }
        return Ok((data, Vec::new()));
    }

    let mut multipart = Multipart::from_request(request, &()).await.map_err(|_| {
        ApiError::bad_request("Failed to load the submitted data due to invalid formatting.")
    })?;
    let mut data = Map::new();
    let mut uploads = Vec::new();
    let mut json_payload: Option<Map<String, Value>> = None;

    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|_| ApiError::bad_request(GENERIC_BAD_REQUEST))?
    {
        let Some(name) = field.name().map(str::to_owned) else {
            continue;
        };
        if let Some(filename) = field.file_name().map(str::to_owned)
            && !filename.is_empty()
        {
            // Go's `mime/multipart.Part.FileName()` applies `filepath.Base`
            // while parsing the form, before `filesystem.NewFileFromMultipart`
            // normalizes the name. Do the same here so a crafted
            // `filename="../../evil.png"` is stored as `evil_<rand>.png` and
            // never leaks a path into the generated name or `.attrs`.
            let filename = ferrobase_files::name::filepath_base(&filename).to_owned();
            let content_type = field.content_type().map(str::to_owned);
            // Read the part straight into the buffer `Upload` owns instead of
            // going through `Field::bytes` + `to_vec` (one copy instead of two).
            let bytes = crate::request_body::read_multipart_field_bytes(&mut field)
                .await
                .map_err(|_| ApiError::bad_request(GENERIC_BAD_REQUEST))?;
            let upload = ferrobase_files::Upload::new(bytes, filename);
            let upload = if let Some(content_type) = content_type {
                upload.with_content_type(content_type)
            } else {
                upload
            };
            uploads.push(UploadPart {
                field: name,
                upload,
            });
            continue;
        }
        let text = field
            .text()
            .await
            .map_err(|_| ApiError::bad_request(GENERIC_BAD_REQUEST))?;
        if name == JSON_PAYLOAD_KEY {
            // Go's `router.UnmarshalRequestData` scans a serialized json value
            // under `@jsonPayload` without normalization.
            match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(object)) => json_payload = Some(object),
                _ => {
                    return Err(ApiError::bad_request(GENERIC_BAD_REQUEST));
                }
            }
            continue;
        }
        let value = multipart_value(collection, &name, &text);
        insert_or_append(&mut data, &name, value);
    }

    // The serialized payload is applied last, matching Go's binder where the
    // `@jsonPayload` values win over the plain form fields.
    if let Some(payload) = json_payload {
        for (key, value) in payload {
            data.insert(key, value);
        }
    }

    Ok((data, uploads))
}

/// Parses a `application/x-www-form-urlencoded` record body the same way the
/// multipart reader does: repeated keys accumulate and each value is coerced
/// against the collection field type, with `@jsonPayload` decoded last.
/// Parsed `application/x-www-form-urlencoded` record body: field values plus
/// the optional decoded `@jsonPayload` object.
type UrlencodedRecordBody = (Map<String, Value>, Option<Map<String, Value>>);

fn parse_urlencoded_record_body(
    collection: &Collection,
    body: &[u8],
) -> Result<UrlencodedRecordBody, ApiError> {
    let invalid_format =
        || ApiError::bad_request("Failed to load the submitted data due to invalid formatting.");
    let mut data = Map::new();
    let mut json_payload = None;
    for (name, text) in crate::request_body::parse_urlencoded_pairs(body) {
        if name == JSON_PAYLOAD_KEY {
            match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(object)) => json_payload = Some(object),
                _ => return Err(invalid_format()),
            }
            continue;
        }
        let value = multipart_value(collection, &name, &text);
        insert_or_append(&mut data, &name, value);
    }
    Ok((data, json_payload))
}

fn multipart_value(collection: &Collection, name: &str, text: &str) -> Value {
    let field = collection.field(name);
    if let Some(field) = field {
        if field.field_type == FieldType::Number {
            if let Ok(value) = text.parse::<i64>() {
                return json!(value);
            }
            if let Ok(value) = text.parse::<f64>() {
                return json!(value);
            }
            // Go's multipart form coercion leaves an unparsable number at its
            // zero value instead of rejecting the request.
            return json!(0);
        }
        if field.field_type == FieldType::Bool {
            return json!(text == "true" || text == "1");
        }
        if (field.field_type == FieldType::Json || is_multi_field(field))
            && let Ok(value) = serde_json::from_str::<Value>(text)
        {
            return value;
        }
    }
    Value::String(text.to_owned())
}

fn insert_or_append(data: &mut Map<String, Value>, name: &str, value: Value) {
    match data.get_mut(name) {
        Some(Value::Array(values)) => values.push(value),
        Some(existing) => {
            let previous = existing.take();
            *existing = Value::Array(vec![previous, value]);
        }
        None => {
            data.insert(name.to_owned(), value);
        }
    }
}

/// Sanitizes the client input and removes the hidden schema fields from it
/// unless the request has superuser auth.
///
/// Mirrors the tail of Go's `apis.recordDataFromRequest`:
///
/// ```go
/// // unset hidden fields for non-superusers
/// if !info.HasSuperuserAuth() {
///     for _, f := range record.Collection().Fields {
///         if f.GetHidden() {
///             if isAuth && f.GetName() == core.FieldNamePassword {
///                 continue
///             }
///             delete(result, f.GetName())
///         }
///     }
/// }
/// ```
///
/// The auth `password` field stays exempt so regular signup/auth flows keep
/// working.
fn prepare_input(
    collection: &Collection,
    mut data: Map<String, Value>,
    superuser: bool,
) -> Map<String, Value> {
    sanitize_input(&mut data);
    if superuser {
        return data;
    }

    let is_auth = collection.is_auth();
    for field in &collection.fields {
        if !field.hidden {
            continue;
        }
        if is_auth && field.name == "password" {
            continue;
        }
        let name = field.name.as_str();
        data.remove(name);
        data.remove(&format!("{name}+"));
        data.remove(&format!("+{name}"));
        data.remove(&format!("{name}-"));
    }
    data
}

/// The setters a schema field exposes through the `field+`/`+field`/`field-`
/// form modifiers.
///
/// Mirrors Go's `SetterFinder` implementations (`core/field_file.go`,
/// `core/field_select.go`, `core/field_relation.go`, `core/field_number.go`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldModifier {
    /// The plain field key (`SetIfFieldExists` direct match).
    Set,
    Prepend,
    Append,
    Subtract,
    Add,
    SubtractNumber,
}

/// Finds the field setter matching `key`, exactly like Go's
/// `Record.SetIfFieldExists` (schema field order, first match wins).
fn field_modifier<'a>(collection: &'a Collection, key: &str) -> Option<(&'a Field, FieldModifier)> {
    for field in &collection.fields {
        let name = field.name.as_str();
        if key == name {
            return Some((field, FieldModifier::Set));
        }
        match field.field_type {
            FieldType::File | FieldType::Select | FieldType::Relation => {
                if key.strip_prefix('+') == Some(name) {
                    return Some((field, FieldModifier::Prepend));
                }
                if key.strip_suffix('+') == Some(name) {
                    return Some((field, FieldModifier::Append));
                }
                if key.strip_suffix('-') == Some(name) {
                    return Some((field, FieldModifier::Subtract));
                }
            }
            FieldType::Number => {
                if key.strip_suffix('+') == Some(name) {
                    return Some((field, FieldModifier::Add));
                }
                if key.strip_suffix('-') == Some(name) {
                    return Some((field, FieldModifier::SubtractNumber));
                }
            }
            _ => {}
        }
    }
    None
}

/// Casts a raw field value to a list of non-empty strings (a single string is
/// a one element list; arrays keep their string items).
///
/// Like Go's `list.ToUniqueStringSlice`, a string that contains a JSON array
/// is decoded as such (multipart modifier keys such as `items-` are bound as
/// plain strings, so this is how a JSON list value reaches the setter).
fn string_list(value: Option<&Value>) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    match value {
        Value::String(value) if !value.is_empty() => {
            if value.contains('[')
                && let Ok(Value::Array(items)) = serde_json::from_str::<Value>(value)
            {
                return items
                    .iter()
                    .filter_map(|item| item.as_str())
                    .filter(|item| !item.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
            vec![value.clone()]
        }
        Value::Array(items) => items
            .iter()
            .filter_map(|item| item.as_str())
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// Stores a multi-value field the way Go does: a JSON array when `maxSelect`
/// allows multiple values, otherwise the last selected string.
fn normalize_multi_value(field: &Field, values: Vec<String>) -> Value {
    let mut unique: Vec<String> = Vec::with_capacity(values.len());
    for value in values {
        if value.is_empty() || unique.contains(&value) {
            continue;
        }
        unique.push(value);
    }

    if field.is_multiple() {
        Value::Array(unique.into_iter().map(Value::String).collect())
    } else {
        Value::String(unique.pop().unwrap_or_default())
    }
}

fn number_value(value: &Value) -> f64 {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
        .unwrap_or(0.0)
}

/// Applies Go's per-field `Field.PrepareValue` to every schema field value.
///
/// Go's `Record.Load`/`Record.Set` runs `PrepareValue` before validation, so a
/// submitted JSON value is coerced first and validated second: a number field
/// receiving `"abc"` becomes `0` (not `validation_unsupported_value_type`), a
/// date field receiving `123` becomes the zero date, and a single file field
/// receiving `[]` becomes `""`.
fn prepare_record_values(collection: &Collection, data: &mut Map<String, Value>) {
    for field in &collection.fields {
        let Some(value) = data.get(&field.name).cloned() else {
            continue;
        };
        if field.field_type == FieldType::Autodate {
            // Go's `AutodateField.FindSetter` returns a noop setter; the
            // interceptor fills the value on create/update instead.
            data.remove(&field.name);
            continue;
        }
        let prepared = prepare_field_value(field, &value);
        data.insert(field.name.clone(), prepared);
    }
}

/// `Field.PrepareValue` for one field type.
fn prepare_field_value(field: &Field, value: &Value) -> Value {
    match field.field_type {
        FieldType::Text
        | FieldType::Email
        | FieldType::Url
        | FieldType::Editor
        | FieldType::Password => Value::String(cast_to_string(value)),
        FieldType::Number => number_json_value(cast_to_f64(value)),
        FieldType::Bool => Value::Bool(cast_to_bool(value)),
        FieldType::Date => Value::String(datetime_string(value)),
        FieldType::Autodate => value.clone(),
        FieldType::Select | FieldType::File | FieldType::Relation => {
            let values = unique_string_slice(value);
            if field.is_multiple() {
                Value::Array(values.into_iter().map(Value::String).collect())
            } else {
                Value::String(values.last().cloned().unwrap_or_default())
            }
        }
        FieldType::Json => prepare_json_value(value),
        FieldType::GeoPoint => GeoPoint::from_input(value).to_json(),
    }
}

/// Fills the `onCreate`/`onUpdate` autodate fields with the current UTC
/// timestamp, exactly like Go's `AutodateField.Intercept`.
fn populate_autodate_values(
    collection: &Collection,
    data: &mut Map<String, Value>,
    creating: bool,
) {
    let now = now_timestamp();
    for field in &collection.fields {
        if field.field_type != FieldType::Autodate {
            continue;
        }
        let Ok(options) = field.as_autodate() else {
            continue;
        };
        let set = if creating {
            options.on_create
        } else {
            options.on_update
        };
        if set {
            data.insert(field.name.clone(), json!(now));
        }
    }
}

/// `spf13/cast.ToString` for the JSON values a request can carry.
fn cast_to_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(value) => value.clone(),
        Value::Bool(value) => value.to_string(),
        Value::Number(number) => go_number_string(number),
        // cast.ToString returns "" when the value cannot be converted.
        Value::Array(_) | Value::Object(_) => String::new(),
    }
}

/// `spf13/cast.ToString` for a JSON number (`strconv.FormatFloat(..., 'f', -1, 64)`).
fn go_number_string(number: &serde_json::Number) -> String {
    if let Some(value) = number.as_i64() {
        return value.to_string();
    }
    if let Some(value) = number.as_u64() {
        return value.to_string();
    }
    let Some(value) = number.as_f64() else {
        return String::new();
    };
    go_float_string(value)
}

/// Go's `strconv.FormatFloat(value, 'f', -1, 64)`: shortest decimal
/// representation without an exponent.
fn go_float_string(value: f64) -> String {
    if !value.is_finite() {
        return String::new();
    }
    if value == value.trunc() && value.abs() <= 9_007_199_254_740_992.0 {
        return format!("{}", value as i64);
    }
    let mut text = format!("{value}");
    if let Some((mantissa, exponent)) = text.split_once(['e', 'E'])
        && let Ok(exponent) = exponent.parse::<i32>()
    {
        let negative = mantissa.starts_with('-');
        let mantissa = mantissa.trim_start_matches('-');
        let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        let digits: String = format!("{integer}{fraction}");
        let point = integer.len() as i32 + exponent;
        let mut expanded = if point <= 0 {
            format!("0.{}{}", "0".repeat((-point) as usize), digits)
        } else if point as usize >= digits.len() {
            format!("{}{}", digits, "0".repeat(point as usize - digits.len()))
        } else {
            format!(
                "{}.{}",
                &digits[..point as usize],
                &digits[point as usize..]
            )
        };
        while expanded.ends_with('0') && expanded.contains('.') {
            expanded.pop();
        }
        if expanded.ends_with('.') {
            expanded.pop();
        }
        text = if negative {
            format!("-{expanded}")
        } else {
            expanded
        };
    }
    text
}

/// `spf13/cast.ToBool`.
fn cast_to_bool(value: &Value) -> bool {
    match value {
        Value::Bool(value) => *value,
        Value::Null => false,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => {
            matches!(value.as_str(), "1" | "t" | "T" | "TRUE" | "true" | "True")
        }
        Value::Array(_) | Value::Object(_) => false,
    }
}

/// `spf13/cast.ToFloat64`: strings are parsed, everything unsupported is `0`.
fn cast_to_f64(value: &Value) -> f64 {
    match value {
        Value::Null => 0.0,
        Value::Bool(value) => {
            if *value {
                1.0
            } else {
                0.0
            }
        }
        Value::Number(number) => number.as_f64().unwrap_or(0.0),
        Value::String(value) => {
            if value.is_empty() {
                0.0
            } else {
                value.parse::<f64>().unwrap_or(0.0)
            }
        }
        Value::Array(_) | Value::Object(_) => 0.0,
    }
}

/// Serializes a `number` field value like Go's `encoding/json` (whole floats
/// stay integers on the wire).
fn number_json_value(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_992.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// Go's `types.DateTime` serialization: the zero value is `""`, everything
/// else is the UTC date with millisecond precision.
fn datetime_string(value: &Value) -> String {
    let text = match value {
        Value::String(value) => value.clone(),
        other => cast_to_string(other),
    };
    if text.is_empty() {
        return String::new();
    }
    parse_go_datetime(&text)
        .map(|value| {
            value
                .with_timezone(&chrono::Utc)
                .format("%Y-%m-%d %H:%M:%S%.3fZ")
                .to_string()
        })
        .unwrap_or_default()
}

/// `types.DateTime.Scan`'s supported string layouts.
fn parse_go_datetime(text: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};

    if let Ok(value) = DateTime::parse_from_rfc3339(text) {
        return Some(value.with_timezone(&Utc));
    }
    for format in [
        "%Y-%m-%d %H:%M:%S%.fZ",
        "%Y-%m-%dT%H:%M:%S%.fZ",
        "%Y-%m-%d %H:%M:%S%.f %z",
        "%Y-%m-%dT%H:%M:%S%.f%z",
        "%Y-%m-%d %H:%M:%S %z",
        "%Y-%m-%dT%H:%M:%S%z",
    ] {
        if let Ok(value) = DateTime::parse_from_str(text, format) {
            return Some(value.with_timezone(&Utc));
        }
    }
    for format in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(value) = NaiveDateTime::parse_from_str(text, format) {
            return Some(Utc.from_utc_datetime(&value));
        }
    }
    if let Ok(value) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return Some(Utc.from_utc_datetime(&value.and_hms_opt(0, 0, 0)?));
    }
    None
}

/// `list.ToUniqueStringSlice`: coerces a submitted value to a list of non-zero
/// unique strings.
fn unique_string_slice(value: &Value) -> Vec<String> {
    let raw = match value {
        Value::Null => Vec::new(),
        Value::String(value) if value.is_empty() => Vec::new(),
        Value::String(value) => {
            if value.contains('[') {
                match serde_json::from_str::<Value>(value) {
                    Ok(Value::Array(items)) if items.iter().all(|item| item.as_str().is_some()) => {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    }
                    // A JSON encoded array that is not a `[]string` (or is
                    // invalid) is kept as the original single string.
                    _ => vec![value.clone()],
                }
            } else {
                vec![value.clone()]
            }
        }
        Value::Array(items) => {
            let mut result = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::Array(_) | Value::Object(_) => return Vec::new(),
                    other => result.push(cast_to_string(other)),
                }
            }
            result
        }
        other => vec![cast_to_string(other)],
    };

    let mut unique = Vec::with_capacity(raw.len());
    for item in raw {
        if item.is_empty() || unique.contains(&item) {
            continue;
        }
        unique.push(item);
    }
    unique
}

/// Go's `JSONField.PrepareValue`: string values are normalized to JSON the way
/// the dashboard/multipart binders send them.
fn prepare_json_value(value: &Value) -> Value {
    let Value::String(text) = value else {
        return value.clone();
    };
    if text.is_empty() {
        return Value::String(String::new());
    }
    match text.as_str() {
        "null" => return Value::Null,
        "true" => return Value::Bool(true),
        "false" => return Value::Bool(false),
        _ => {}
    }
    let first = text.as_bytes()[0];
    if matches!(first, b'0'..=b'9' | b'-' | b'"' | b'[' | b'{')
        && let Ok(parsed) = serde_json::from_str::<Value>(text)
    {
        return parsed;
    }
    Value::String(text.clone())
}

/// Resolves PocketBase form modifiers (`field+`, `+field`, `field-`) against
/// the current record values.
///
/// Mirrors `core.Record.ReplaceModifiers`: the keys are applied shortest
/// first (Go explains that the map iteration order is not guaranteed and this
/// keeps the behavior reproducible), the modifier keys are removed and the
/// resolved value is stored under the plain field name.
fn resolve_modifiers(
    collection: &Collection,
    base: &Map<String, Value>,
    values: Map<String, Value>,
) -> Map<String, Value> {
    if values.is_empty() {
        return values;
    }

    let mut result = values;
    let mut current = base.clone();
    let mut keys: Vec<String> = result.keys().cloned().collect();
    keys.sort_by_key(|key| key.len());

    for key in keys {
        let Some((field, modifier)) = field_modifier(collection, &key) else {
            continue;
        };
        let Some(value) = result.get(&key).cloned() else {
            continue;
        };
        let name = field.name.clone();

        if modifier == FieldModifier::Set {
            // Go's `AutodateField` exposes a noop setter, so a client-supplied
            // autodate value is ignored (the interceptor fills it on save).
            if field.field_type == FieldType::Autodate {
                continue;
            }
            let value = prepare_field_value(field, &value);
            current.insert(name, value);
            continue;
        }

        let current_value = current.get(&name).cloned().unwrap_or(Value::Null);
        let resolved = match modifier {
            FieldModifier::Prepend => {
                let mut next = string_list(Some(&value));
                next.extend(string_list(Some(&current_value)));
                normalize_multi_value(field, next)
            }
            FieldModifier::Append => {
                let mut next = string_list(Some(&current_value));
                next.extend(string_list(Some(&value)));
                normalize_multi_value(field, next)
            }
            FieldModifier::Subtract => {
                let removed = string_list(Some(&value));
                let next: Vec<String> = string_list(Some(&current_value))
                    .into_iter()
                    .filter(|item| !removed.contains(item))
                    .collect();
                normalize_multi_value(field, next)
            }
            FieldModifier::Add => {
                json!(number_value(&current_value) + number_value(&value))
            }
            FieldModifier::SubtractNumber => {
                json!(number_value(&current_value) - number_value(&value))
            }
            FieldModifier::Set => unreachable!("plain setters are handled above"),
        };

        result.remove(&key);
        current.insert(name.clone(), resolved.clone());
        result.insert(name, resolved);
    }

    result
}

/// Returns the file field a multipart file part targets.
///
/// Go's `extractUploadedFiles` accepts the plain field name plus the
/// `+field`/`field+` modifiers (it never reads `field-` as a file upload).
fn upload_target_field<'a>(collection: &'a Collection, name: &str) -> Option<&'a Field> {
    for field in &collection.fields {
        if field.field_type != FieldType::File {
            continue;
        }
        let field_name = field.name.as_str();
        if name == field_name
            || name.strip_prefix('+') == Some(field_name)
            || name.strip_suffix('+') == Some(field_name)
        {
            return Some(field);
        }
    }
    None
}

fn is_hidden_upload(collection: &Collection, name: &str) -> bool {
    upload_target_field(collection, name).is_some_and(|field| field.hidden)
}

/// A single multipart file part that survived PocketBase's modifier/normalize
/// pass and is therefore going to be stored.
struct UploadCandidate {
    /// Unique placeholder inserted into the simulated record value so the
    /// selection pass can run before any byte is written.
    placeholder: String,
    /// Canonical field name the part was submitted for.
    field: String,
    /// Pending upload.
    upload: ferrobase_files::Upload,
}

/// Result of [`apply_uploads`]: the files that were stored and the
/// PocketBase-shaped validation errors that prevented storing.
pub(crate) struct UploadOutcome {
    /// Stored `(field name, generated file name)` pairs.
    pub(crate) saved: Vec<(String, String)>,
    /// Field validation errors (`validation_invalid_file`,
    /// `validation_invalid_mime_type`, `validation_file_size_limit`).
    pub(crate) errors: Vec<ferrobase_schema::ValidationError>,
}

/// Bundled inputs for [`apply_uploads`].
///
/// The create path (HTTP and [`crate::record_service::RecordService`]) and the
/// update pipeline both resolve uploads here, so the struct keeps the signature
/// within clippy's argument budget without an allow. The field order mirrors
/// the former argument order.
pub(crate) struct UploadContext<'a> {
    pub(crate) collection: &'a Collection,
    pub(crate) record_id: &'a str,
    pub(crate) raw: &'a Map<String, Value>,
    pub(crate) data: &'a mut Map<String, Value>,
    pub(crate) uploads: Vec<UploadPart>,
    pub(crate) existing_files: &'a [(String, String)],
    pub(crate) failure_message: &'a str,
    pub(crate) new_record: bool,
}

/// Resolves the submitted file parts against the record value, validates them
/// like PocketBase's `FileField.ValidateValue`, and stores only the parts that
/// survive the `field+`/`+field`/`field-` modifiers and the single-value "last
/// one wins" normalization.
///
/// This is the fix for the storage-leak class of bugs: PocketBase validates and
/// normalizes the `*filesystem.File` values **before** uploading, so a discarded
/// part is never written. Ferrobase uses opaque placeholders for the same
/// simulation and only calls [`ferrobase_files::Storage::save`] for the selected
/// parts, so there is nothing to clean up on the success path (and validation
/// failures never write anything at all).
pub(crate) async fn apply_uploads(
    app: &App,
    context: UploadContext<'_>,
) -> Result<UploadOutcome, ApiError> {
    let UploadContext {
        collection,
        record_id,
        raw,
        data,
        uploads,
        existing_files,
        failure_message,
        new_record,
    } = context;
    // Group the parts by their raw form key like Go's `FindUploadedFiles`,
    // which returns one file list per key (repeated keys are not separate
    // fields). Keys are then applied shortest first, matching
    // `Record.ReplaceModifiers`.
    let nonce = format!(
        "{}-{}",
        std::process::id(),
        ferrobase_files::random_string(8)
    );
    let mut candidates: Vec<UploadCandidate> = Vec::new();
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    for part in uploads {
        let Some(field) = upload_target_field(collection, &part.field) else {
            continue;
        };
        let index = candidates.len();
        candidates.push(UploadCandidate {
            placeholder: format!("\u{0}fb-upload-{nonce}-{index}"),
            field: field.name.clone(),
            upload: part.upload,
        });
        match groups.iter_mut().find(|(key, _)| key == &part.field) {
            Some((_, indexes)) => indexes.push(index),
            None => groups.push((part.field.clone(), vec![index])),
        }
    }
    groups.sort_by_key(|(key, _)| key.len());

    // Simulate the resolved record values with placeholders instead of files.
    let mut values = data.clone();
    for (key, indexes) in &groups {
        let Some(field) = upload_target_field(collection, key) else {
            continue;
        };
        let field_name = field.name.clone();
        let modifier = if key.strip_prefix('+') == Some(field_name.as_str()) {
            FieldModifier::Prepend
        } else if key.strip_suffix('+') == Some(field_name.as_str()) {
            FieldModifier::Append
        } else {
            FieldModifier::Set
        };
        let submitted: Vec<String> = indexes
            .iter()
            .map(|index| candidates[*index].placeholder.clone())
            .collect();

        let resolved = match modifier {
            FieldModifier::Set => {
                // A plain file upload replaces the stored file list. Go only
                // merges the submitted *body* value for the same key (not the
                // existing record files) to avoid accidental deletions when
                // the multipart body also repeats plain file names.
                let mut names = if raw.contains_key(&field_name) {
                    string_list(raw.get(&field_name))
                } else {
                    Vec::new()
                };
                names.extend(submitted);
                normalize_multi_value(field, names)
            }
            FieldModifier::Prepend => {
                let mut names = submitted;
                names.extend(string_list(values.get(&field_name)));
                normalize_multi_value(field, names)
            }
            FieldModifier::Append => {
                let mut names = string_list(values.get(&field_name));
                names.extend(submitted);
                normalize_multi_value(field, names)
            }
            _ => unreachable!("file uploads only support set/append/prepend"),
        };

        values.insert(field_name, resolved);
    }

    // Only the placeholders still present in the final value are uploaded.
    let mut selected: Vec<usize> = Vec::new();
    for field in &collection.fields {
        if field.field_type != FieldType::File {
            continue;
        }
        for name in string_list(values.get(&field.name)) {
            if let Some(index) = candidates
                .iter()
                .position(|candidate| candidate.placeholder == name)
                && !selected.contains(&index)
            {
                selected.push(index);
            }
        }
    }

    let mut errors =
        invalid_file_name_errors(collection, &values, existing_files, &candidates, &selected);
    errors.extend(upload_value_errors(collection, &candidates, &selected));
    if !errors.is_empty() {
        // PocketBase validates the `*filesystem.File` objects before uploading
        // them, so nothing is written when a field fails validation.
        return Ok(UploadOutcome {
            saved: Vec::new(),
            errors,
        });
    }

    if selected.is_empty() {
        return Ok(UploadOutcome {
            saved: Vec::new(),
            errors,
        });
    }

    let storage = app
        .async_storage()
        .map_err(|_| ApiError::internal("Failed to save file."))?;
    let mut saved: Vec<(String, String)> = Vec::new();
    let mut renames: Vec<(String, String)> = Vec::new();
    for index in selected {
        // Move the upload out of the candidate instead of cloning it: a clone
        // copies the whole file body (1 MiB and up) for every stored field.
        let candidate = &mut candidates[index];
        let Some(field) = collection.field(&candidate.field) else {
            continue;
        };
        let Ok(options) = field.as_file() else {
            continue;
        };
        let max_size = if options.max_size > 0 {
            options.max_size
        } else {
            ferrobase_files::DEFAULT_MAX_FILE_SIZE
        };
        let save_options = ferrobase_files::SaveOptions {
            max_size: Some(max_size),
            allowed_mime_types: options.mime_types.clone().unwrap_or_default(),
        };
        let placeholder = candidate.placeholder.clone();
        let field_name = candidate.field.clone();
        let upload = std::mem::replace(
            &mut candidate.upload,
            ferrobase_files::Upload::new(Vec::new(), String::new()),
        );
        match storage
            .save(
                collection.id.clone(),
                record_id.to_owned(),
                upload,
                save_options,
            )
            .await
        {
            Ok(stored) => {
                renames.push((placeholder, stored.name.clone()));
                saved.push((field_name, stored.name));
            }
            Err(error) => {
                cleanup_uploads(app, collection, record_id, &saved).await;
                if new_record {
                    cleanup_empty_record_dirs(app, collection, record_id).await;
                }
                tracing::warn!(%error, "file upload rejected");
                // Go's `recordCreate`/`recordUpdate` wrap any `Submit` error
                // that is not already an API error in their generic
                // "Failed to create/update record." envelope.
                return Err(ApiError::bad_request(failure_message));
            }
        }
    }

    // Commit the selected uploads to the record value.
    for value in values.values_mut() {
        *value = replace_placeholders(value, &renames);
    }
    *data = values;

    Ok(UploadOutcome {
        saved,
        errors: Vec::new(),
    })
}

/// Replaces the placeholder tokens of a value with the generated file names.
fn replace_placeholders(value: &Value, renames: &[(String, String)]) -> Value {
    match value {
        Value::String(name) => {
            let renamed = renames
                .iter()
                .find(|(placeholder, _)| placeholder == name)
                .map(|(_, renamed)| renamed.clone())
                .unwrap_or_else(|| name.clone());
            Value::String(renamed)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| replace_placeholders(item, renames))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Collects PocketBase's `validation_invalid_file` errors: a plain filename is
/// only accepted when it is one of the record's existing files (update) or a
/// file uploaded by this request.
fn invalid_file_name_errors(
    collection: &Collection,
    values: &Map<String, Value>,
    existing_files: &[(String, String)],
    candidates: &[UploadCandidate],
    selected: &[usize],
) -> Vec<ferrobase_schema::ValidationError> {
    let mut errors = Vec::new();
    for field in &collection.fields {
        if field.field_type != FieldType::File {
            continue;
        }
        let existing: Vec<&str> = existing_files
            .iter()
            .filter(|(name, _)| name == &field.name)
            .map(|(_, file)| file.as_str())
            .collect();
        let uploaded: Vec<&str> = selected
            .iter()
            .filter(|index| candidates[**index].field == field.name)
            .map(|index| candidates[*index].placeholder.as_str())
            .collect();

        let mut invalid: Vec<String> = Vec::new();
        for name in string_list(values.get(&field.name)) {
            if name.is_empty()
                || existing.contains(&name.as_str())
                || uploaded.contains(&name.as_str())
            {
                continue;
            }
            let truncated = cut_str_bytes(&name, 250);
            invalid.push(truncated);
        }
        if invalid.is_empty() {
            continue;
        }
        errors.push(
            ferrobase_schema::ValidationError::new(
                "validation_invalid_file",
                format!("Invalid new files: [{}].", invalid.join(" ")),
            )
            .at(field.name.clone())
            .with_params([("invalidFiles", json!(invalid))]),
        );
    }
    errors
}

/// Validates the selected uploads against the field's size and mime rules and
/// returns PocketBase's per-field errors.
fn upload_value_errors(
    collection: &Collection,
    candidates: &[UploadCandidate],
    selected: &[usize],
) -> Vec<ferrobase_schema::ValidationError> {
    let mut errors: Vec<ferrobase_schema::ValidationError> = Vec::new();
    for index in selected {
        let candidate = &candidates[*index];
        let Some(field) = collection.field(&candidate.field) else {
            continue;
        };
        let Ok(options) = field.as_file() else {
            continue;
        };
        if errors.iter().any(|error| error.path == field.name) {
            continue;
        }
        let max_size = if options.max_size > 0 {
            options.max_size
        } else {
            ferrobase_files::DEFAULT_MAX_FILE_SIZE
        };
        let size = candidate.upload.size();
        if size > max_size {
            errors.push(
                ferrobase_schema::ValidationError::new(
                    "validation_file_size_limit",
                    format!(
                        "Failed to upload {} - the maximum allowed file size is {max_size} bytes.",
                        cut_upload_name(&candidate.upload.original_name)
                    ),
                )
                .at(field.name.clone())
                .with_params([
                    (
                        "file",
                        json!(cut_upload_name(&candidate.upload.original_name)),
                    ),
                    ("maxSize", json!(max_size)),
                ]),
            );
            continue;
        }
        let allowed = options.mime_types.clone().unwrap_or_default();
        if allowed.is_empty() {
            continue;
        }
        let content_type = ferrobase_files::effective_content_type(&candidate.upload);
        if ferrobase_files::mime::mime_allowed(&content_type, &allowed) {
            continue;
        }
        let generated = ferrobase_files::normalize_filename_with_content(
            &candidate.upload.original_name,
            &candidate.upload.bytes,
        );
        errors.push(
            ferrobase_schema::ValidationError::new(
                "validation_invalid_mime_type",
                format!(
                    "\"{generated}\" mime type must be one of: {}.",
                    allowed.join(", ")
                ),
            )
            .at(field.name.clone()),
        );
    }
    errors
}

/// Go's `cutStr(originalName, 300)`: truncate to 300 bytes and append `...`.
fn cut_upload_name(name: &str) -> String {
    if name.len() <= 300 {
        return name.to_owned();
    }
    format!("{}...", cut_str_bytes(name, 300))
}

/// Truncates `value` to at most `max_bytes` bytes without splitting a UTF-8
/// code point (Go slices raw bytes; a Rust `&str` slice must stay on a
/// boundary).
fn cut_str_bytes(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

/// Go's per-file-field empty-directory cleanup after a failed create.
///
/// `FileField.Intercept` runs `deleteEmptyRecordDir` for every file field of
/// the collection when a create fails: it lists the record prefix with
/// `ListObjectsV2` and, when the listing is empty, deletes the directory marker
/// (`fsys.Delete(dir)`). That is observable on S3 — one list + delete pair per
/// file field — and it is what removes a record directory whose only upload
/// was aborted, so no empty prefix is left behind.
async fn cleanup_empty_record_dirs(app: &App, collection: &Collection, record_id: &str) {
    let Ok(storage) = app.async_storage() else {
        return;
    };
    for field in &collection.fields {
        if field.field_type != FieldType::File {
            continue;
        }
        let _ = storage
            .delete_empty_record_dir(collection.id.clone(), record_id.to_owned())
            .await;
    }
}

/// Maps the driver error of a failed `BEGIN`/`COMMIT` in
/// [`App::transaction_scoped`] to the write pipeline's failure envelope.
///
/// The record pipelines open their transaction around the execute hooks and the
/// write, so a transaction that cannot even start (or commit) has to answer the
/// operation's own `400 Failed to ... record.` response, exactly like the write
/// itself does when SQLite reports the lock. The driver text stays as the log
/// `details` (`with_driver_error`), and a lock failure feeds the same
/// contention flag the retry loop consults.
fn scoped_write_error(message: &'static str, error: ferrobase_db::Error) -> ApiError {
    if error.is_lock_error() {
        note_lock_contention();
    }
    crate::hook_errors::with_driver_error(ApiError::bad_request(message), &error)
}

/// Fires PocketBase's record then model after-error slots for a failed write.
///
/// The app view decides where the events land: the record pipelines call this
/// **inside** [`App::transaction_scoped`] with the transaction-bound view, so
/// `event.app()` reports [`App::is_transactional`] and a handler can inspect
/// (or compensate for) the uncommitted state before the rollback decision
/// (`core/db.go:337-372`). Failures that happen before the transaction opens
/// (before/validate/rule stages) call the same helper with the pooled app.
///
/// Handler errors on either slot are logged only by
/// [`record_hooks::trigger_model_error`]/[`record_hooks::trigger_error`], so
/// the original failure is never replaced by a hook error.
async fn fire_write_error_hooks(
    app: &App,
    action: RecordAction,
    collection: &Collection,
    record: Option<Record>,
    actor: Option<Actor>,
    context: RequestContext,
    error: &ApiError,
) {
    let Some(record) = record else {
        return;
    };
    // PocketBase's `-99` record proxy is a handler *on the model error chain*
    // (`core/record_model.go:130-142`): handlers at the default priority (0)
    // therefore observe the record error slot before the model one. Fire the
    // record slot first so the two domains keep that observable order.
    record_hooks::trigger_error(
        app,
        action,
        &collection.name,
        record.clone(),
        actor,
        context,
        error,
    )
    .await;
    record_hooks::trigger_model_error(app, action, record, error).await;
}

/// The failure a deferred after-success slot reports when its transaction
/// rolled back.
///
/// PocketBase hands `OnModelAfter*Error` the transaction error itself
/// (`core/db.go:337-372`); [`App::transaction_scoped`] is generic over the
/// caller's error type and cannot stringify it, so the deferred slot reports
/// this rollback envelope instead of silently dropping the failure.
fn transaction_rollback_failure() -> ApiError {
    ApiError::bad_request(TRANSACTION_ROLLED_BACK)
}

/// Fires — or defers to the outermost transaction — the record and model
/// after-success slots of one write.
///
/// PocketBase runs `OnModelAfter*Success` through `txInfo.OnComplete`
/// (`core/db.go:337-372`): when the save is nested inside a surrounding
/// transaction the success slots wait for the outermost commit, and the same
/// deferred handler fires the after-error slots when that transaction rolls
/// back. A standalone save (no surrounding transaction) fires them inline,
/// exactly as before.
async fn fire_write_success(
    app: &App,
    action: RecordAction,
    collection: &Collection,
    record: Record,
    original: Option<Map<String, Value>>,
    actor: Option<Actor>,
    context: RequestContext,
) {
    let deferred_app = app.clone();
    let deferred_collection = collection.clone();
    let deferred_record = record.clone();
    let deferred_original = original.clone();
    let deferred_actor = actor.clone();
    let deferred_context = context.clone();
    let deferred = app.defer_transaction_completion(Box::new(move |outcome| {
        Box::pin(async move {
            match outcome {
                TransactionOutcome::Committed => {
                    // Record success first, then the model after-success slot:
                    // the record proxy sits at priority `-99` on the model chain
                    // (`core/record_model.go:184`, `tools/hook/hook.go:98-100`).
                    record_hooks::trigger_success(
                        &deferred_app,
                        action,
                        &deferred_collection,
                        deferred_record.clone(),
                        deferred_original.clone(),
                        deferred_actor.clone(),
                        deferred_context.clone(),
                    )
                    .await;
                    record_hooks::trigger_model_success(&deferred_app, action, deferred_record)
                        .await;
                }
                TransactionOutcome::RolledBack => {
                    fire_write_error_hooks(
                        &deferred_app,
                        action,
                        &deferred_collection,
                        Some(deferred_record),
                        deferred_actor,
                        deferred_context,
                        &transaction_rollback_failure(),
                    )
                    .await;
                }
            }
        })
    }));
    if deferred {
        return;
    }
    record_hooks::trigger_success(
        app,
        action,
        collection,
        record.clone(),
        original,
        actor.clone(),
        context.clone(),
    )
    .await;
    record_hooks::trigger_model_success(app, action, record).await;
}

/// Cleanup for a failed record create: removes the files the request managed
/// to upload and then mirrors Go's per-file-field empty-directory cleanup.
pub(crate) async fn cleanup_failed_create(
    app: &App,
    collection: &Collection,
    record_id: &str,
    saved: &[(String, String)],
) {
    cleanup_uploads(app, collection, record_id, saved).await;
    cleanup_empty_record_dirs(app, collection, record_id).await;
}

pub(crate) async fn cleanup_uploads(
    app: &App,
    collection: &Collection,
    record_id: &str,
    saved: &[(String, String)],
) {
    if saved.is_empty() {
        return;
    }
    let Ok(storage) = app.async_storage() else {
        return;
    };
    for (_, name) in saved {
        let _ = storage
            .delete(collection.id.clone(), record_id.to_owned(), name.clone())
            .await;
    }
}

#[cfg(test)]
mod realtime_tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use ferrobase_realtime::{AuthIdentity, Client, Message, RecordAction};
    use ferrobase_schema::Field;
    use tokio::sync::mpsc;

    use super::*;

    /// Bootstraps a throw-away app in a unique temp directory.
    async fn test_app() -> App {
        static NEXT: AtomicU64 = AtomicU64::new(0);

        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-api-records-realtime-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            id
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap app");
        app
    }

    fn base_collection(name: &str, fields: Vec<Field>) -> Collection {
        let mut collection = Collection::new_base(name);
        for field in fields {
            collection.add_field(field);
        }
        collection
    }

    #[test]
    fn null_field_values_coerce_to_pocketbase_zero_values() {
        let collection = base_collection(
            "compat_null",
            vec![
                Field::text("title"),
                Field::number("count"),
                Field::bool("flag"),
                Field::select("status", ["a", "b"], 1),
                Field::select("tags", ["a", "b"], 2),
                Field::relation("owner", "_pb_users_auth_", 1),
                Field::relation("members", "_pb_users_auth_", 2),
                Field::file("doc", 1024),
                Field::file("files", 1024).with_option("maxSelect", json!(2)),
            ],
        );
        let mut data = Map::new();
        for name in [
            "title", "count", "flag", "status", "tags", "owner", "members", "doc", "files",
        ] {
            data.insert(name.to_owned(), Value::Null);
        }
        data.insert("unknown".to_owned(), Value::Null);

        coerce_null_values(&collection, &mut data);

        assert_eq!(data["title"], json!(""));
        assert_eq!(data["count"], json!(0));
        assert_eq!(data["flag"], json!(false));
        // Go-observed: single-value select/relation/file normalize to `""`,
        // multi-value ones to `[]` (PATCH `{"status":null}` -> `"status":""`).
        assert_eq!(data["status"], json!(""));
        assert_eq!(data["tags"], json!([]));
        assert_eq!(data["owner"], json!(""));
        assert_eq!(data["members"], json!([]));
        assert_eq!(data["doc"], json!(""));
        assert_eq!(data["files"], json!([]));
        // Unknown/virtual keys (e.g. `passwordConfirm`) are left untouched.
        assert_eq!(data["unknown"], Value::Null);
    }

    async fn save_collection(app: &App, mut collection: Collection) -> Collection {
        app.save_collection(&mut collection, None)
            .await
            .expect("save collection");
        collection
    }

    /// Inserts a record directly (no HTTP) and returns it with the
    /// `collectionId`/`collectionName` helpers the API adds before broadcasting.
    async fn insert_record(app: &App, collection: &Collection, data: Value) -> Map<String, Value> {
        let data = data.as_object().cloned().expect("object record");
        let statement = insert_statement(collection, &data).expect("insert statement");
        let values = dbx_bind_values(&statement);
        let sql = statement.sql;
        let collection_for_query = Arc::new(collection.clone());
        let collection_id = collection.id.clone();
        let collection_name = collection.name.clone();
        let id = data
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();

        let mut record = app
            .db()
            .with_write(move |conn| {
                conn.execute(&sql, params_from_iter(values.iter()))?;
                query_one_by_id(conn, &collection_for_query, &id)
            })
            .await
            .expect("insert record")
            .expect("inserted record");

        record.insert("collectionId".to_owned(), json!(collection_id));
        record.insert("collectionName".to_owned(), json!(collection_name));
        record
    }

    /// Counts all rows of a collection table (used to prove a denied create
    /// never inserted a record).
    async fn count_rows(app: &App, collection: &str) -> i64 {
        let table = quote_identifier(collection);
        app.db()
            .with_conn(move |conn| {
                conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
            })
            .await
            .expect("count records")
    }

    struct TestClient {
        client: Arc<Client>,
        receiver: mpsc::UnboundedReceiver<Message>,
    }

    impl TestClient {
        fn drain(&mut self) -> Vec<(String, Value)> {
            let mut messages = Vec::new();
            while let Ok(message) = self.receiver.try_recv() {
                let data = serde_json::from_slice(&message.data).expect("record payload json");
                messages.push((message.name.clone(), data));
            }
            messages
        }
    }

    fn register_client(app: &App, subscriptions: &[String]) -> TestClient {
        let client = Client::new().shared();
        client.subscribe(subscriptions.iter().map(String::as_str));
        let receiver = client.take_receiver().expect("receiver");
        app.realtime_broker().register(Arc::clone(&client));
        TestClient { client, receiver }
    }

    fn options_subscription(topic: &str, query: Value) -> String {
        format!("{topic}?options={}", json!({ "query": query }))
    }

    /// Binds an auth identity to a test client, like a successful authenticated
    /// `POST /api/realtime`.
    fn authenticate(client: &Client, collection_id: &str, id: &str) {
        client.set_auth(Some(AuthIdentity::new(collection_id, id)));
    }

    fn authenticate_superuser(client: &Client) {
        authenticate(client, "_superusers", "superuser_record");
    }

    /// Seeds an auth record with the given visibility flag and extra fields,
    /// then returns a signed auth token for it.
    ///
    /// Bypasses HTTP on purpose: the token is generated exactly like
    /// `jwt::auth_claims` + the collection `authToken.secret` + the record
    /// `tokenKey`, which is what `auth::load_record` verifies.
    async fn seed_auth_record_full(
        app: &App,
        collection: &Collection,
        id: &str,
        email: &str,
        email_visibility: bool,
        extra: Value,
    ) -> String {
        let token_key = format!("tokenkey_{id}");
        let mut data = json!({
            "id": id,
            "email": email,
            "emailVisibility": email_visibility,
            "verified": true,
            "tokenKey": token_key,
            "password": "",
            "created": now_timestamp(),
            "updated": now_timestamp(),
        });
        if let Some(extra) = extra.as_object() {
            for (key, value) in extra {
                data[key] = value.clone();
            }
        }
        insert_record(app, collection, data).await;

        let secret = collection
            .options
            .as_auth()
            .expect("auth collection options")
            .auth_token
            .secret
            .clone();
        let claims = ferrobase_auth::jwt::auth_claims(id.to_owned(), collection.id.clone());
        ferrobase_auth::jwt::sign_for(
            claims,
            &format!("{token_key}{secret}"),
            std::time::Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .expect("sign auth token")
    }

    async fn seed_auth_record(
        app: &App,
        collection: &Collection,
        id: &str,
        email: &str,
        email_visibility: bool,
    ) -> String {
        seed_auth_record_full(app, collection, id, email, email_visibility, json!({})).await
    }

    async fn superuser_token(app: &App, id: &str) -> String {
        let superusers = app
            .collection("_superusers")
            .expect("superusers collection");
        seed_auth_record(app, &superusers, id, &format!("{id}@example.com"), false).await
    }

    fn get_request(
        uri: String,
        authorization: Option<&str>,
    ) -> axum::http::Request<axum::body::Body> {
        let mut builder = axum::http::Request::builder().uri(uri);
        if let Some(token) = authorization {
            builder = builder.header(axum::http::header::AUTHORIZATION, token);
        }
        builder.body(axum::body::Body::empty()).expect("request")
    }

    async fn json_response(response: axum::response::Response) -> Value {
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        serde_json::from_slice(&body).expect("response json")
    }

    fn item_by_id<'a>(items: &'a [Value], id: &str) -> &'a Value {
        items
            .iter()
            .find(|item| item["id"] == id)
            .unwrap_or_else(|| panic!("missing item {id} in {items:?}"))
    }

    fn has_key(value: &Value, key: &str) -> bool {
        value.get(key).is_some()
    }

    /// A valid 1x1 transparent PNG so the stored files get a stable mime type.
    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    const MULTIPART_BOUNDARY: &str = "ferrobase-field-marker-boundary";

    fn multipart_body(fields: &[(&str, &str)], files: &[(&str, &str, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        for (name, value) in fields {
            body.extend_from_slice(
                format!(
                    "--{MULTIPART_BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n"
                )
                .as_bytes(),
            );
            body.extend_from_slice(value.as_bytes());
            body.extend_from_slice(b"\r\n");
        }
        for (name, filename, content) in files {
            body.extend_from_slice(
                format!(
                    "--{MULTIPART_BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
                )
                .as_bytes(),
            );
            body.extend_from_slice(content);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{MULTIPART_BOUNDARY}--\r\n").as_bytes());
        body
    }

    fn multipart_request(
        method: &str,
        uri: &str,
        fields: &[(&str, &str)],
        files: &[(&str, &str, &[u8])],
        authorization: Option<&str>,
    ) -> axum::http::Request<axum::body::Body> {
        let body = multipart_body(fields, files);
        let mut builder = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header(
                axum::http::header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={MULTIPART_BOUNDARY}"),
            );
        if let Some(token) = authorization {
            builder = builder.header(axum::http::header::AUTHORIZATION, token);
        }
        builder
            .body(axum::body::Body::from(body))
            .expect("multipart request")
    }

    fn json_request(
        method: &str,
        uri: &str,
        body: Value,
        authorization: Option<&str>,
    ) -> axum::http::Request<axum::body::Body> {
        let mut builder = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header(axum::http::header::CONTENT_TYPE, "application/json");
        if let Some(token) = authorization {
            builder = builder.header(axum::http::header::AUTHORIZATION, token);
        }
        builder
            .body(axum::body::Body::from(body.to_string()))
            .expect("json request")
    }

    async fn send(
        router: &axum::Router,
        request: axum::http::Request<axum::body::Body>,
    ) -> (StatusCode, Value) {
        use tower::ServiceExt;
        let response = router.clone().oneshot(request).await.expect("request");
        let status = response.status();
        (status, json_response(response).await)
    }

    /// Sends a request and returns the status, body and the `details` value the
    /// request logger would store (Go's `ApiError.RawData()`).
    async fn send_with_details(
        router: &axum::Router,
        request: axum::http::Request<axum::body::Body>,
    ) -> (StatusCode, Value, Value) {
        use tower::ServiceExt;
        let response = router.clone().oneshot(request).await.expect("request");
        let details = response
            .extensions()
            .get::<crate::error::ErrorLogData>()
            .map(|log| log.details.clone())
            .unwrap_or(Value::Null);
        let status = response.status();
        (status, json_response(response).await, details)
    }

    async fn request_status(
        router: &axum::Router,
        request: axum::http::Request<axum::body::Body>,
    ) -> StatusCode {
        use tower::ServiceExt;
        router
            .clone()
            .oneshot(request)
            .await
            .expect("request")
            .status()
    }

    /// Opens an SSE connection and returns its client id plus the live body
    /// (which must stay alive for the connection to remain registered).
    async fn connect_realtime(router: &axum::Router, token: &str) -> (String, axum::body::Body) {
        use http_body_util::BodyExt;
        use tower::ServiceExt;
        let response = router
            .clone()
            .oneshot(get_request("/api/realtime".to_owned(), Some(token)))
            .await
            .expect("connect request");
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        let frame = tokio::time::timeout(std::time::Duration::from_secs(1), body.frame())
            .await
            .expect("PB_CONNECT frame timeout")
            .expect("frame")
            .expect("frame data");
        let frame = String::from_utf8_lossy(&frame.into_data().expect("frame bytes")).into_owned();
        let client_id = frame
            .split("{\"clientId\":\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("client id")
            .to_owned();
        (client_id, body)
    }

    /// `POST /api/realtime`, returning the raw status (204 has no JSON body).
    async fn subscribe_status(
        router: &axum::Router,
        token: &str,
        client_id: &str,
        subscriptions: &[&str],
    ) -> StatusCode {
        request_status(
            router,
            json_request(
                "POST",
                "/api/realtime",
                json!({"clientId": client_id, "subscriptions": subscriptions}),
                Some(token),
            ),
        )
        .await
    }

    async fn assert_storage_file(
        app: &App,
        collection_id: &str,
        record_id: &str,
        name: &str,
        expected: bool,
    ) {
        let storage = app.async_storage().expect("storage");
        let exists = storage
            .exists(
                collection_id.to_owned(),
                record_id.to_owned(),
                name.to_owned(),
            )
            .await
            .expect("storage exists");
        assert_eq!(exists, expected, "storage existence mismatch for {name}");
    }

    fn stored_names(value: &Value) -> Vec<String> {
        value
            .as_array()
            .expect("file array")
            .iter()
            .map(|item| item.as_str().expect("file name").to_owned())
            .collect()
    }

    #[tokio::test]
    async fn wildcard_uses_list_rule_and_specific_id_uses_view_rule() {
        let app = test_app().await;

        let mut notes = base_collection(
            "notes",
            vec![Field::text("title"), Field::bool("published")],
        );
        notes.list_rule = Some("published = false".to_owned());
        notes.view_rule = Some("published = true".to_owned());
        let notes = save_collection(&app, notes).await;

        let published = insert_record(
            &app,
            &notes,
            json!({"id": "rec_published_01", "title": "public", "published": true}),
        )
        .await;
        let draft = insert_record(
            &app,
            &notes,
            json!({"id": "rec_draft_000001", "title": "draft", "published": false}),
        )
        .await;

        let published_id = published["id"].as_str().expect("id").to_owned();
        let draft_id = draft["id"].as_str().expect("id").to_owned();

        let mut wildcard = register_client(&app, &["notes/*".to_owned()]);
        let mut published_topic = register_client(&app, &[format!("notes/{published_id}")]);
        let mut draft_topic = register_client(&app, &[format!("notes/{draft_id}")]);

        // List rule denies the published record for `notes/*`; the view rule
        // allows the exact-record topic.
        broadcast_record(&app, &notes, &published, RecordAction::Create).await;

        assert!(
            wildcard.drain().is_empty(),
            "wildcard topics must apply the list rule"
        );
        let messages = published_topic.drain();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].0, format!("notes/{published_id}"));
        assert_eq!(messages[0].1["action"], "create");
        assert_eq!(messages[0].1["record"]["title"], "public");
        assert!(
            draft_topic.drain().is_empty(),
            "specific-id topics must not receive other records"
        );

        // The inverse: the list rule allows the draft for `notes/*`, the view
        // rule denies it for its exact-record topic.
        broadcast_record(&app, &notes, &draft, RecordAction::Update).await;

        let messages = wildcard.drain();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].0, "notes/*");
        assert_eq!(messages[0].1["action"], "update");
        assert_eq!(messages[0].1["record"]["title"], "draft");
        assert!(
            published_topic.drain().is_empty(),
            "the other record topic must not match"
        );
        assert!(
            draft_topic.drain().is_empty(),
            "the view rule must deny the draft record topic as well"
        );
    }

    #[tokio::test]
    async fn sse_subscription_options_are_applied_end_to_end() {
        use axum::body::Body;
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let app = test_app().await;

        let mut feed = base_collection("sse_feed", vec![Field::text("title")]);
        feed.list_rule = Some(String::new());
        feed.view_rule = Some(String::new());
        let feed = save_collection(&app, feed).await;

        let keep = insert_record(
            &app,
            &feed,
            json!({"id": "sse_keep_000001", "title": "keep"}),
        )
        .await;
        let drop = insert_record(
            &app,
            &feed,
            json!({"id": "sse_drop_000001", "title": "drop"}),
        )
        .await;

        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));

        // 1. Open the SSE connection and capture the PB_CONNECT client id.
        let response = router
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/realtime")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();

        let first = tokio::time::timeout(std::time::Duration::from_secs(1), body.frame())
            .await
            .expect("PB_CONNECT frame timeout")
            .expect("frame")
            .unwrap();
        let first = String::from_utf8_lossy(&first.into_data().unwrap()).into_owned();
        assert!(first.contains("\nevent:PB_CONNECT\ndata:{\"clientId\":\""));
        let client_id = first
            .split("{\"clientId\":\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("client id")
            .to_owned();

        // 2. Subscribe through the HTTP endpoint with filter + fields options.
        let subscription = format!(
            "sse_feed/*?options={}",
            json!({"query": {"filter": "title = 'keep'", "fields": "id,title"}})
        );
        let response = router
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/realtime")
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({"clientId": client_id, "subscriptions": [subscription]}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        // 3. The matching record arrives with the shaped payload and the raw
        //    subscription as the SSE event name.
        broadcast_record(&app, &feed, &keep, RecordAction::Create).await;
        let frame = tokio::time::timeout(std::time::Duration::from_secs(1), body.frame())
            .await
            .expect("record frame timeout")
            .expect("frame")
            .unwrap();
        let frame = String::from_utf8_lossy(&frame.into_data().unwrap()).into_owned();
        assert!(
            frame.contains(&format!("event:{subscription}\n")),
            "{frame}"
        );
        assert!(
            frame.contains(
                r#"data:{"record":{"id":"sse_keep_000001","title":"keep"},"action":"create"}"#
            ),
            "{frame}"
        );

        // 4. A record rejected by the subscription filter produces no frame.
        broadcast_record(&app, &feed, &drop, RecordAction::Create).await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(150), body.frame())
                .await
                .is_err(),
            "filtered record must not produce an SSE frame"
        );
    }

    #[tokio::test]
    async fn delete_broadcast_evaluates_rules_before_deletion() {
        use tower::ServiceExt;

        let app = test_app().await;

        let mut notes = base_collection("deleted_notes", vec![Field::text("title")]);
        // The view/list rules match the record's pre-delete state only; the
        // delete event must still be delivered (Go's dry cache).
        notes.list_rule = Some("title = 'gone'".to_owned());
        notes.view_rule = Some("title = 'gone'".to_owned());
        notes.delete_rule = Some(String::new());
        let notes = save_collection(&app, notes).await;

        let matching = insert_record(
            &app,
            &notes,
            json!({"id": "gone_record_0001", "title": "gone"}),
        )
        .await;
        let hidden = insert_record(
            &app,
            &notes,
            json!({"id": "hidden_record_01", "title": "hidden"}),
        )
        .await;

        let matching_topic = format!("deleted_notes/{}", matching["id"].as_str().expect("id"));
        let hidden_topic = format!("deleted_notes/{}", hidden["id"].as_str().expect("id"));
        let mut matching_client = register_client(&app, &[matching_topic]);
        let mut hidden_client = register_client(&app, &[hidden_topic]);

        let router = crate::router(Arc::new(app));

        for (id, status) in [
            (matching["id"].as_str().expect("id"), 204),
            (hidden["id"].as_str().expect("id"), 204),
        ] {
            let response = router
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method("DELETE")
                        .uri(format!("/api/collections/deleted_notes/records/{id}"))
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), status);
        }

        let messages = matching_client.drain();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].1["action"], "delete");
        assert_eq!(messages[0].1["record"]["title"], "gone");
        assert!(hidden_client.drain().is_empty());
    }

    #[tokio::test]
    async fn subscription_filter_excludes_events() {
        let app = test_app().await;

        let mut feed = base_collection("feed", vec![Field::text("title")]);
        feed.list_rule = Some(String::new());
        feed.view_rule = Some(String::new());
        let feed = save_collection(&app, feed).await;

        let keep = insert_record(
            &app,
            &feed,
            json!({"id": "feed_keep_000001", "title": "keep"}),
        )
        .await;
        let drop = insert_record(
            &app,
            &feed,
            json!({"id": "feed_drop_000001", "title": "drop"}),
        )
        .await;

        let subscription = options_subscription("feed/*", json!({"filter": "title = 'keep'"}));
        let mut client = register_client(&app, std::slice::from_ref(&subscription));

        broadcast_record(&app, &feed, &keep, RecordAction::Create).await;
        let messages = client.drain();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].0, subscription);
        assert_eq!(messages[0].1["record"]["id"], "feed_keep_000001");

        broadcast_record(&app, &feed, &drop, RecordAction::Create).await;
        assert!(
            client.drain().is_empty(),
            "records not matching the subscription filter must not be delivered"
        );
    }

    #[tokio::test]
    async fn subscription_filter_denies_invalid_or_superuser_only_expressions() {
        let app = test_app().await;

        let mut feed = base_collection("feed_guarded", vec![Field::text("title")]);
        feed.list_rule = Some(String::new());
        feed.view_rule = Some(String::new());
        let feed = save_collection(&app, feed).await;
        let record = insert_record(
            &app,
            &feed,
            json!({"id": "feed_guarded_001", "title": "keep"}),
        )
        .await;

        let invalid = options_subscription("feed_guarded/*", json!({"filter": "title = ("}));
        let restricted = options_subscription(
            "feed_guarded/*",
            json!({"filter": "@request.auth.id != ''"}),
        );
        let mut invalid_client = register_client(&app, &[invalid]);
        let mut restricted_client = register_client(&app, &[restricted]);

        broadcast_record(&app, &feed, &record, RecordAction::Create).await;

        assert!(invalid_client.drain().is_empty());
        assert!(restricted_client.drain().is_empty());

        // A superuser is allowed to use `@request.*` in the subscription filter.
        let mut superuser_client = register_client(
            &app,
            &[options_subscription(
                "feed_guarded/*",
                json!({"filter": "@request.auth.id != ''"}),
            )],
        );
        authenticate_superuser(&superuser_client.client);
        broadcast_record(&app, &feed, &record, RecordAction::Create).await;
        assert_eq!(superuser_client.drain().len(), 1);
    }

    /// B1: changing an auth record's password rotates `tokenKey` (Go's
    /// `onRecordSaveExecute`), which invalidates every previously issued JWT on
    /// REST, on a new SSE connection and on `POST /api/realtime`, and detaches
    /// the live subscriber.
    #[tokio::test]
    async fn password_change_rotates_token_key_and_revokes_old_token() {
        let app = test_app().await;
        let superuser_token = superuser_token(&app, "su_revoke_01").await;

        let mut members = Collection::new_auth("revoke_members");
        members.list_rule = Some(String::new());
        members.view_rule = Some(String::new());
        let members = save_collection(&app, members).await;
        let user_id = "revokeuser00001";
        let old_token =
            seed_auth_record(&app, &members, user_id, "revoke@example.com", false).await;

        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));

        assert_eq!(
            request_status(
                &router,
                get_request(
                    "/api/collections/revoke_members/records".to_owned(),
                    Some(&old_token)
                )
            )
            .await,
            StatusCode::OK
        );

        let (client_id, live_body) = connect_realtime(&router, &old_token).await;
        assert_eq!(
            subscribe_status(&router, &old_token, &client_id, &["revoke_members/*"]).await,
            StatusCode::NO_CONTENT
        );

        // A pending OTP must be deleted by the token-key rotation (F4).
        let otp_collection_id = members.id.clone();
        let otp_record_id = user_id.to_owned();
        let otp_now = now_timestamp();
        app.db()
            .with_write(move |conn| {
                conn.execute(
                    "INSERT INTO `_otps`
                        (id, collectionRef, recordRef, password, sentTo, created, updated)
                     VALUES ('otp_revoke_0001', ?1, ?2, '', '', ?3, ?3)",
                    rusqlite::params![otp_collection_id, otp_record_id, otp_now],
                )?;
                Ok(())
            })
            .await
            .expect("seed otp");

        let (status, body) = send(
            &router,
            json_request(
                "PATCH",
                &format!("/api/collections/revoke_members/records/{user_id}"),
                json!({"password": "NewPass123!!", "passwordConfirm": "NewPass123!!"}),
                Some(&superuser_token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let stored_key: String = app
            .db()
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT tokenKey FROM `revoke_members` WHERE id = ?1",
                    [user_id],
                    |row| row.get(0),
                )
            })
            .await
            .expect("stored token key");
        assert_ne!(
            stored_key,
            format!("tokenkey_{user_id}"),
            "a password change must rotate the record token key"
        );
        let remaining_otps: i64 = app
            .db()
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM `_otps` WHERE recordRef = ?1",
                    [user_id],
                    |row| row.get(0),
                )
            })
            .await
            .expect("otp count");
        assert_eq!(
            remaining_otps, 0,
            "rotating tokenKey must delete the record's pending OTPs (F4)"
        );

        // REST rejects the revoked JWT.
        assert_eq!(
            request_status(
                &router,
                get_request(
                    "/api/collections/revoke_members/records".to_owned(),
                    Some(&old_token)
                )
            )
            .await,
            StatusCode::UNAUTHORIZED
        );
        // A new SSE connection is rejected too.
        assert_eq!(
            request_status(
                &router,
                get_request("/api/realtime".to_owned(), Some(&old_token))
            )
            .await,
            StatusCode::UNAUTHORIZED
        );
        // So is re-subscribing the still-open connection.
        assert_eq!(
            subscribe_status(&router, &old_token, &client_id, &["revoke_members/*"]).await,
            StatusCode::UNAUTHORIZED
        );

        // The live connection itself lost its auth identity.
        let live_client = app
            .realtime_broker()
            .client_by_id(&client_id)
            .expect("live client");
        assert!(
            live_client.auth_identity().is_none(),
            "a rotated token key must detach the live realtime client"
        );
        drop(live_body);
    }

    /// Finding F6: `password`-type fields were only hashed for the auth
    /// `password` column. Every password-type value (any collection, any field
    /// name) must be bcrypt-hashed on write and never serialized back.
    #[tokio::test]
    async fn password_type_fields_are_hashed_on_create_and_update() {
        let app = test_app().await;
        let superuser_token = superuser_token(&app, "su_password_field").await;

        let mut collection = Collection::new_base("secret_store");
        collection.create_rule = Some(String::new());
        collection.list_rule = Some(String::new());
        collection.view_rule = Some(String::new());
        collection.update_rule = Some(String::new());
        collection.add_field(Field::password("secret"));
        let collection = save_collection(&app, collection).await;
        let table = collection.name.clone();

        let app = Arc::new(app);
        let router = crate::router::router(Arc::clone(&app));

        let (status, body) = send(
            &router,
            json_request(
                "POST",
                "/api/collections/secret_store/records",
                json!({"secret": "plain-one"}),
                Some(&superuser_token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["secret"], json!(""), "the hash must never be exported");
        let record_id = body["id"].as_str().expect("record id").to_owned();

        let stored: String = app
            .db()
            .with_conn({
                let table = table.clone();
                let record_id = record_id.clone();
                move |conn| {
                    conn.query_row(
                        &format!("SELECT `secret` FROM `{table}` WHERE id = ?1"),
                        [record_id],
                        |row| row.get(0),
                    )
                }
            })
            .await
            .expect("stored password");
        assert!(
            stored.starts_with("$2"),
            "password fields must be bcrypt hashes, got {stored:?}"
        );
        assert!(ferrobase_auth::password::verify_password(
            "plain-one",
            &stored
        ));

        let (status, body) = send(
            &router,
            json_request(
                "PATCH",
                &format!("/api/collections/secret_store/records/{record_id}"),
                json!({"secret": "plain-two"}),
                Some(&superuser_token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["secret"], json!(""));

        let updated: String = app
            .db()
            .with_conn({
                let table = table.clone();
                let record_id = record_id.clone();
                move |conn| {
                    conn.query_row(
                        &format!("SELECT `secret` FROM `{table}` WHERE id = ?1"),
                        [record_id],
                        |row| row.get(0),
                    )
                }
            })
            .await
            .expect("updated password");
        assert_ne!(updated, stored, "a new value must be hashed again");
        assert!(ferrobase_auth::password::verify_password(
            "plain-two",
            &updated
        ));
        assert!(!ferrobase_auth::password::verify_password(
            "plain-one",
            &updated
        ));

        // A PATCH that omits the field keeps the stored hash untouched.
        let (status, body) = send(
            &router,
            json_request(
                "PATCH",
                &format!("/api/collections/secret_store/records/{record_id}"),
                json!({"id": record_id}),
                Some(&superuser_token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let untouched: String = app
            .db()
            .with_conn({
                let table = table.clone();
                move |conn| {
                    conn.query_row(
                        &format!("SELECT `secret` FROM `{table}` WHERE id = ?1"),
                        [record_id],
                        |row| row.get(0),
                    )
                }
            })
            .await
            .expect("untouched password");
        assert_eq!(
            untouched, updated,
            "omitted password fields must not re-hash"
        );
    }

    #[test]
    fn token_key_rotation_matches_go_save_hook() {
        let collection = Collection::new_auth("rotation_members");
        let raw = RawAuthColumns {
            password: "$2b$12$storedhash".to_owned(),
            token_key: "stored_token_key".to_owned(),
            email: "member@example.com".to_owned(),
        };
        let record_with = |fields: Value| {
            let mut record = Record::new(Arc::new(collection.clone()));
            record
                .load(fields.as_object().cloned().expect("object"))
                .expect("load record");
            record
        };

        // Password change -> rotation.
        let mut record = record_with(json!({
            "password": "$2b$12$newhash",
            "tokenKey": "stored_token_key",
            "email": "member@example.com",
        }));
        refresh_token_key_on_record(&collection, &raw, &mut record);
        assert_ne!(record.get_str("tokenKey"), "stored_token_key");

        // Email change -> rotation.
        let mut record = record_with(json!({
            "password": "$2b$12$storedhash",
            "tokenKey": "stored_token_key",
            "email": "changed@example.com",
        }));
        refresh_token_key_on_record(&collection, &raw, &mut record);
        assert_ne!(record.get_str("tokenKey"), "stored_token_key");

        // No password/email change -> the token key is kept.
        let mut record = record_with(json!({
            "password": "$2b$12$storedhash",
            "tokenKey": "stored_token_key",
            "email": "member@example.com",
            "verified": true,
        }));
        refresh_token_key_on_record(&collection, &raw, &mut record);
        assert_eq!(record.get_str("tokenKey"), "stored_token_key");

        // An explicitly submitted token key is not overridden (Go compares the
        // keys before refreshing).
        let mut record = record_with(json!({
            "password": "$2b$12$newhash",
            "tokenKey": "explicit_new_key",
            "email": "member@example.com",
        }));
        refresh_token_key_on_record(&collection, &raw, &mut record);
        assert_eq!(record.get_str("tokenKey"), "explicit_new_key");
    }

    /// M1: deleting an auth record clears the realtime auth of its live
    /// connection, so later auth-gated events are not delivered (Go's
    /// `OnModelAfterDeleteSuccess` + `realtimeUnsetClientsAuthByRecordModelOrProxy`).
    #[tokio::test]
    async fn deleting_an_auth_record_detaches_realtime_auth() {
        use axum::body::Body;

        let app = test_app().await;
        let superuser_token = superuser_token(&app, "su_m1_delete").await;

        let mut members = Collection::new_auth("m1_members");
        members.list_rule = Some(String::new());
        members.view_rule = Some(String::new());
        let members = save_collection(&app, members).await;
        let user_id = "m1user000000001";
        seed_auth_record(&app, &members, user_id, "m1@example.com", false).await;

        let inbox = save_collection(&app, {
            let mut collection = base_collection("m1_inbox", vec![Field::text("title")]);
            collection.list_rule = Some("@request.auth.id != ''".to_owned());
            collection.view_rule = Some("@request.auth.id != ''".to_owned());
            collection
        })
        .await;

        let mut client = register_client(&app, &["m1_inbox/*".to_owned()]);
        authenticate(&client.client, &members.id, user_id);

        // Sanity: while authenticated the gated event is delivered.
        let before = insert_record(
            &app,
            &inbox,
            json!({"id": "m1_inbox_rec_01", "title": "before"}),
        )
        .await;
        broadcast_record(&app, &inbox, &before, RecordAction::Create).await;
        assert_eq!(client.drain().len(), 1);

        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let status = request_status(
            &router,
            axum::http::Request::builder()
                .method("DELETE")
                .uri(format!("/api/collections/m1_members/records/{user_id}"))
                .header(axum::http::header::AUTHORIZATION, superuser_token)
                .body(Body::empty())
                .expect("delete request"),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let live_client = app
            .realtime_broker()
            .client_by_id(client.client.id())
            .expect("live client");
        assert!(
            live_client.auth_identity().is_none(),
            "deleting the auth record must clear the live client auth"
        );

        // A subsequent gated event must not reach the deprovisioned client.
        let after = insert_record(
            &app,
            &inbox,
            json!({"id": "m1_inbox_rec_02", "title": "after"}),
        )
        .await;
        broadcast_record(&app, &inbox, &after, RecordAction::Create).await;
        assert!(
            client.drain().is_empty(),
            "auth-gated events must not reach a client whose auth record was deleted"
        );
    }

    #[tokio::test]
    async fn subscription_filters_reject_hidden_fields_even_for_superusers() {
        let app = test_app().await;

        let feed = save_collection(&app, {
            let mut collection = base_collection(
                "filter_hidden_feed",
                vec![
                    Field::text("title"),
                    Field::text("secret").with_hidden(true),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let show = insert_record(
            &app,
            &feed,
            json!({"id": "filter_hidden_01", "title": "show", "secret": "classified"}),
        )
        .await;

        // Go's `realtimeCanAccessRecord` builds the subscription filter
        // resolver with `allowHiddenFields=false` (unconditionally), so hidden
        // fields are rejected for guests and superusers alike.
        let hidden_filter = options_subscription(
            "filter_hidden_feed/*",
            json!({"filter": "secret = 'classified'"}),
        );
        let mut guest = register_client(&app, std::slice::from_ref(&hidden_filter));
        let mut superuser = register_client(&app, std::slice::from_ref(&hidden_filter));
        authenticate_superuser(&superuser.client);

        broadcast_record(&app, &feed, &show, RecordAction::Create).await;
        assert!(
            guest.drain().is_empty(),
            "guest subscription filters must not reference hidden fields"
        );
        assert!(
            superuser.drain().is_empty(),
            "superuser subscription filters must not reference hidden fields either"
        );

        // A filter on a visible field keeps working.
        let title_filter =
            options_subscription("filter_hidden_feed/*", json!({"filter": "title = 'show'"}));
        let mut visible = register_client(&app, &[title_filter]);
        broadcast_record(&app, &feed, &show, RecordAction::Create).await;
        assert_eq!(visible.drain().len(), 1);
    }

    #[tokio::test]
    async fn subscription_rules_still_allow_hidden_fields() {
        let app = test_app().await;

        // The collection rule is compiled with `allowHiddenFields=true`, unlike
        // the subscription `?filter=`, so it may gate on the hidden field.
        let feed = save_collection(&app, {
            let mut collection = base_collection(
                "filter_rule_hidden",
                vec![
                    Field::text("title"),
                    Field::text("secret").with_hidden(true),
                ],
            );
            collection.list_rule = Some("secret = 'classified'".to_owned());
            collection.view_rule = Some("secret = 'classified'".to_owned());
            collection
        })
        .await;
        let show = insert_record(
            &app,
            &feed,
            json!({"id": "filter_rule_show", "title": "show", "secret": "classified"}),
        )
        .await;
        let hide = insert_record(
            &app,
            &feed,
            json!({"id": "filter_rule_hide", "title": "hide", "secret": "other"}),
        )
        .await;

        let mut guest = register_client(&app, &["filter_rule_hidden/*".to_owned()]);
        broadcast_record(&app, &feed, &show, RecordAction::Create).await;
        assert_eq!(guest.drain().len(), 1);
        broadcast_record(&app, &feed, &hide, RecordAction::Create).await;
        assert!(
            guest.drain().is_empty(),
            "the rule must still reject records whose hidden field does not match"
        );
    }

    #[tokio::test]
    async fn subscription_filters_gate_joins_without_a_list_rule() {
        let app = test_app().await;

        let mut private_authors = save_collection(&app, {
            let collection = base_collection("filter_join_authors", vec![Field::text("name")]);
            // `nil` list/view rules: superusers only.
            collection
        })
        .await;
        let posts = save_collection(&app, {
            let mut collection = base_collection(
                "filter_join_posts",
                vec![
                    Field::text("title"),
                    Field::relation("author", &private_authors.id, 1),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        insert_record(
            &app,
            &private_authors,
            json!({"id": "filter_join_author", "name": "Priv"}),
        )
        .await;
        let post = insert_record(
            &app,
            &posts,
            json!({
                "id": "filter_join_post",
                "title": "joined",
                "author": "filter_join_author",
            }),
        )
        .await;

        // Same resolver gate as a client `?filter=`: a relation whose joined
        // collection has a nil listRule fails to compile, so the event is
        // dropped for guests and superusers (the realtime resolver also uses
        // allowHiddenFields=false for superusers).
        let subscription = options_subscription(
            "filter_join_posts/*",
            json!({"filter": "author.name = 'Priv'"}),
        );
        let mut guest = register_client(&app, std::slice::from_ref(&subscription));
        let mut superuser = register_client(&app, std::slice::from_ref(&subscription));
        authenticate_superuser(&superuser.client);

        broadcast_record(&app, &posts, &post, RecordAction::Create).await;
        assert!(
            guest.drain().is_empty(),
            "nil listRule joins are rejected for guest subscription filters"
        );
        assert!(
            superuser.drain().is_empty(),
            "nil listRule joins are rejected for superuser subscription filters too"
        );

        // Once the joined collection has a defined (empty/public) listRule, the
        // same filter compiles and both clients receive the event.
        private_authors.list_rule = Some(String::new());
        private_authors.view_rule = Some(String::new());
        let private_authors_old = private_authors.clone();
        app.save_collection(&mut private_authors, Some(&private_authors_old))
            .await
            .expect("save public author rules");

        broadcast_record(&app, &posts, &post, RecordAction::Create).await;
        assert_eq!(guest.drain().len(), 1);
        assert_eq!(superuser.drain().len(), 1);
    }

    #[tokio::test]
    async fn superuser_bypasses_rules_but_not_own_filter() {
        let app = test_app().await;

        let mut secret = base_collection("secret", vec![Field::text("title")]);
        // `nil` list/view rules: only superusers may read the collection.
        secret.list_rule = None;
        secret.view_rule = None;
        let secret = save_collection(&app, secret).await;

        let allowed = insert_record(
            &app,
            &secret,
            json!({"id": "secret_allowed_1", "title": "show"}),
        )
        .await;
        let hidden = insert_record(
            &app,
            &secret,
            json!({"id": "secret_hidden__1", "title": "hide"}),
        )
        .await;

        let mut guest = register_client(&app, &["secret/*".to_owned()]);
        let mut superuser = register_client(&app, &["secret/*".to_owned()]);
        authenticate_superuser(&superuser.client);

        broadcast_record(&app, &secret, &allowed, RecordAction::Create).await;
        assert!(guest.drain().is_empty());
        assert_eq!(superuser.drain().len(), 1);

        // The subscription filter still applies to superusers.
        let mut filtered = register_client(
            &app,
            &[options_subscription(
                "secret/*",
                json!({"filter": "title = 'show'"}),
            )],
        );
        authenticate_superuser(&filtered.client);

        broadcast_record(&app, &secret, &hidden, RecordAction::Create).await;
        assert!(filtered.drain().is_empty());
        assert_eq!(superuser.drain().len(), 1);
    }

    #[tokio::test]
    async fn subscription_rules_evaluate_client_auth() {
        let app = test_app().await;

        let mut inbox = base_collection("inbox", vec![Field::text("title")]);
        inbox.list_rule = Some("@request.auth.id != ''".to_owned());
        inbox.view_rule = Some("@request.auth.id != ''".to_owned());
        let inbox = save_collection(&app, inbox).await;
        let record = insert_record(
            &app,
            &inbox,
            json!({"id": "inbox_record_001", "title": "hi"}),
        )
        .await;

        let mut guest = register_client(&app, &["inbox/*".to_owned()]);
        let mut authenticated = register_client(&app, &["inbox/*".to_owned()]);
        authenticate(&authenticated.client, "users_collection", "user_record_001");

        broadcast_record(&app, &inbox, &record, RecordAction::Create).await;

        assert!(guest.drain().is_empty());
        assert_eq!(authenticated.drain().len(), 1);
    }

    #[tokio::test]
    async fn subscription_expand_and_fields_shape_the_record() {
        let app = test_app().await;

        let authors = save_collection(&app, {
            let mut collection = base_collection("authors", vec![Field::text("name")]);
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;

        let articles = save_collection(&app, {
            let mut collection = base_collection(
                "articles",
                vec![
                    Field::text("title"),
                    Field::relation("author", authors.id.clone(), 1),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;

        insert_record(
            &app,
            &authors,
            json!({"id": "author_record_01", "name": "Alice"}),
        )
        .await;
        let article = insert_record(
            &app,
            &articles,
            json!({
                "id": "article_record_1",
                "title": "Hello",
                "author": "author_record_01"
            }),
        )
        .await;

        let shaped = options_subscription(
            "articles/*",
            json!({"expand": "author", "fields": "id,title,expand.author.name"}),
        );
        let expanded = options_subscription("articles/*", json!({"expand": "author"}));

        let mut shaped_client = register_client(&app, std::slice::from_ref(&shaped));
        let mut expanded_client = register_client(&app, &[expanded]);

        broadcast_record(&app, &articles, &article, RecordAction::Create).await;

        let messages = shaped_client.drain();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].0, shaped);
        assert_eq!(
            messages[0].1,
            json!({
                "record": {
                    "id": "article_record_1",
                    "title": "Hello",
                    "expand": {"author": {"name": "Alice"}}
                },
                "action": "create"
            })
        );

        let messages = expanded_client.drain();
        assert_eq!(messages.len(), 1);
        let record = &messages[0].1["record"];
        assert_eq!(record["title"], "Hello");
        assert_eq!(record["expand"]["author"]["id"], "author_record_01");
        assert_eq!(record["expand"]["author"]["name"], "Alice");
        assert_eq!(record["expand"]["author"]["collectionName"], "authors");
    }

    fn test_auth(collection: &Collection, id: &str) -> AuthContext {
        AuthContext {
            record: crate::auth::AuthRecord {
                id: id.to_owned(),
                collection_id: collection.id.clone(),
                collection_name: collection.name.clone(),
            },
            token: String::new(),
        }
    }

    fn superuser_auth() -> AuthContext {
        AuthContext {
            record: crate::auth::AuthRecord {
                id: "superuser_record".to_owned(),
                collection_id: "_superusers".to_owned(),
                collection_name: "_superusers".to_owned(),
            },
            token: String::new(),
        }
    }

    fn expanded_author(record: &Map<String, Value>) -> Option<&Value> {
        record.get("expand").and_then(|expand| expand.get("author"))
    }

    #[tokio::test]
    async fn expand_enforces_target_view_rule() {
        let app = test_app().await;

        let authors = save_collection(&app, {
            let mut collection = base_collection("expand_rule_authors", vec![Field::text("name")]);
            collection.list_rule = Some(String::new());
            collection.view_rule = Some("name = 'Alice'".to_owned());
            collection
        })
        .await;
        let articles = save_collection(&app, {
            let mut collection = base_collection(
                "expand_rule_articles",
                vec![
                    Field::text("title"),
                    Field::relation("author", authors.id.clone(), 1),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;

        insert_record(
            &app,
            &authors,
            json!({"id": "expand_alice_01", "name": "Alice"}),
        )
        .await;
        insert_record(
            &app,
            &authors,
            json!({"id": "expand_bob_0001", "name": "Bob"}),
        )
        .await;

        let mut allowed = insert_record(
            &app,
            &articles,
            json!({"id": "expand_art_ok_1", "title": "visible", "author": "expand_alice_01"}),
        )
        .await;
        let mut denied = insert_record(
            &app,
            &articles,
            json!({"id": "expand_art_no_1", "title": "hidden", "author": "expand_bob_0001"}),
        )
        .await;

        expand_record(&app, &articles, &mut allowed, "author", None, None).await;
        assert_eq!(allowed["author"], "expand_alice_01", "the raw id is kept");
        let author = expanded_author(&allowed).expect("allowed author expansion");
        assert_eq!(author["id"], "expand_alice_01");
        assert_eq!(author["name"], "Alice");
        assert_eq!(author["collectionName"], "expand_rule_authors");

        expand_record(&app, &articles, &mut denied, "author", None, None).await;
        assert!(
            expanded_author(&denied).is_none(),
            "a record the target view rule rejects must not be expanded: {denied:?}"
        );
    }

    #[tokio::test]
    async fn expand_view_rule_runs_in_expand_context() {
        let app = test_app().await;

        let authors = save_collection(&app, {
            let mut collection = base_collection("expand_ctx_authors", vec![Field::text("name")]);
            collection.list_rule = Some(String::new());
            collection.view_rule = Some("@request.context = 'expand'".to_owned());
            collection
        })
        .await;
        let articles = save_collection(&app, {
            let mut collection = base_collection(
                "expand_ctx_articles",
                vec![
                    Field::text("title"),
                    Field::relation("author", authors.id.clone(), 1),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;

        insert_record(
            &app,
            &authors,
            json!({"id": "expand_ctx_auth1", "name": "Context"}),
        )
        .await;
        let mut article = insert_record(
            &app,
            &articles,
            json!({"id": "expand_ctx_art1", "title": "Context", "author": "expand_ctx_auth1"}),
        )
        .await;

        expand_record(&app, &articles, &mut article, "author", None, None).await;
        assert_eq!(article["expand"]["author"]["name"], "Context");

        // The same rule evaluated outside expansion sees the default context.
        let allowed = record_satisfies_rule(
            &app,
            &authors,
            "expand_ctx_auth1",
            "@request.context = 'expand'",
            None,
            None,
        )
        .await
        .expect("evaluate rule");
        assert!(!allowed);
    }

    #[tokio::test]
    async fn expand_view_rules_follow_auth_and_superuser_bypass() {
        let app = test_app().await;

        let members = save_collection(&app, {
            let mut collection = base_collection("expand_members", vec![Field::text("name")]);
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let gated = save_collection(&app, {
            let mut collection = base_collection("expand_gated", vec![Field::text("name")]);
            collection.list_rule = Some(String::new());
            collection.view_rule = Some("@request.auth.id != ''".to_owned());
            collection
        })
        .await;
        let private = save_collection(&app, {
            let mut collection = base_collection("expand_private", vec![Field::text("name")]);
            // nil view rule: only superusers may read it.
            collection.list_rule = Some(String::new());
            collection.view_rule = None;
            collection
        })
        .await;
        let articles = save_collection(&app, {
            let mut collection = base_collection(
                "expand_auth_articles",
                vec![
                    Field::text("title"),
                    Field::relation("gated_author", gated.id.clone(), 1),
                    Field::relation("private_author", private.id.clone(), 1),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;

        insert_record(
            &app,
            &gated,
            json!({"id": "expand_gated_001", "name": "Gated"}),
        )
        .await;
        insert_record(
            &app,
            &private,
            json!({"id": "expand_priv_001", "name": "Secret"}),
        )
        .await;
        let article = insert_record(
            &app,
            &articles,
            json!({
                "id": "expand_auth_art1",
                "title": "Hello",
                "gated_author": "expand_gated_001",
                "private_author": "expand_priv_001"
            }),
        )
        .await;
        let member = test_auth(&members, "expand_member_01");

        let mut guest = article.clone();
        expand_record(
            &app,
            &articles,
            &mut guest,
            "gated_author,private_author",
            None,
            None,
        )
        .await;
        assert!(
            guest
                .get("expand")
                .and_then(|expand| expand.get("gated_author"))
                .is_none(),
            "a rule depending on @request.auth must deny guests: {guest:?}"
        );
        assert!(
            guest
                .get("expand")
                .and_then(|expand| expand.get("private_author"))
                .is_none(),
            "a nil rule must deny guests: {guest:?}"
        );

        let mut user = article.clone();
        expand_record(
            &app,
            &articles,
            &mut user,
            "gated_author,private_author",
            Some(&member),
            None,
        )
        .await;
        assert_eq!(user["expand"]["gated_author"]["name"], "Gated");
        assert!(
            user["expand"].get("private_author").is_none(),
            "a nil rule still denies non-superusers: {user:?}"
        );

        let mut superuser = article.clone();
        expand_record(
            &app,
            &articles,
            &mut superuser,
            "gated_author,private_author",
            Some(&superuser_auth()),
            None,
        )
        .await;
        assert_eq!(superuser["expand"]["gated_author"]["name"], "Gated");
        assert_eq!(superuser["expand"]["private_author"]["name"], "Secret");
    }

    #[tokio::test]
    async fn expand_supports_nested_and_multi_level_paths() {
        let app = test_app().await;

        let profiles = save_collection(&app, {
            let mut collection = base_collection("expand_profiles", vec![Field::text("bio")]);
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let members = save_collection(&app, {
            let mut collection = base_collection("expand_comment_users", vec![Field::text("name")]);
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let authors = save_collection(&app, {
            let mut collection = base_collection(
                "expand_nested_authors",
                vec![
                    Field::text("name"),
                    Field::relation("profile", profiles.id.clone(), 1),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let comments = save_collection(&app, {
            let mut collection = base_collection(
                "expand_comments",
                vec![
                    Field::text("text"),
                    Field::relation("user", members.id.clone(), 1),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let articles = save_collection(&app, {
            let mut collection = base_collection(
                "expand_nested_articles",
                vec![
                    Field::text("title"),
                    Field::relation("author", authors.id.clone(), 1),
                    Field::relation("comments", comments.id.clone(), 20),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;

        insert_record(
            &app,
            &profiles,
            json!({"id": "expand_profile_1", "bio": "Rustacean"}),
        )
        .await;
        insert_record(
            &app,
            &members,
            json!({"id": "expand_comment_u1", "name": "Bob"}),
        )
        .await;
        insert_record(
            &app,
            &authors,
            json!({
                "id": "expand_nested_au1",
                "name": "Alice",
                "profile": "expand_profile_1"
            }),
        )
        .await;
        insert_record(
            &app,
            &comments,
            json!({
                "id": "expand_comment_01",
                "text": "first",
                "user": "expand_comment_u1"
            }),
        )
        .await;
        insert_record(
            &app,
            &comments,
            json!({
                "id": "expand_comment_02",
                "text": "second",
                "user": "expand_comment_u1"
            }),
        )
        .await;
        let article = insert_record(
            &app,
            &articles,
            json!({
                "id": "expand_nested_art1",
                "title": "Nested",
                "author": "expand_nested_au1",
                "comments": ["expand_comment_01", "expand_comment_02"]
            }),
        )
        .await;

        let mut record = article.clone();
        expand_record(
            &app,
            &articles,
            &mut record,
            "author.profile,comments.user",
            None,
            None,
        )
        .await;

        assert_eq!(record["expand"]["author"]["name"], "Alice");
        assert_eq!(
            record["expand"]["author"]["expand"]["profile"]["bio"],
            "Rustacean"
        );
        let comments = record["expand"]["comments"]
            .as_array()
            .expect("expanded comments array");
        assert_eq!(comments.len(), 2);
        for comment in comments {
            assert_eq!(comment["expand"]["user"]["name"], "Bob");
            assert_eq!(comment["collectionName"], "expand_comments");
        }

        // Go's normalizeExpands merges `author` into `author.profile`, so the
        // less specific path must not wipe the nested branch.
        let mut merged = article.clone();
        expand_record(
            &app,
            &articles,
            &mut merged,
            "author,author.profile",
            None,
            None,
        )
        .await;
        assert_eq!(
            merged["expand"]["author"]["expand"]["profile"]["bio"],
            "Rustacean"
        );
    }

    #[tokio::test]
    async fn expand_depth_is_capped_and_cycles_terminate() {
        let app = test_app().await;

        let mut categories = base_collection("expand_categories", vec![Field::text("title")]);
        categories.list_rule = Some(String::new());
        categories.view_rule = Some(String::new());
        let categories_id = categories.id.clone();
        categories.add_field(Field::relation("parent", categories_id, 1));
        let categories = save_collection(&app, categories).await;

        let root = insert_record(
            &app,
            &categories,
            json!({"id": "expand_cat_00", "title": "0", "parent": "expand_cat_01"}),
        )
        .await;
        for number in 1..=8 {
            let mut data = json!({
                "id": format!("expand_cat_{number:02}"),
                "title": number.to_string()
            });
            if number < 8 {
                data["parent"] = json!(format!("expand_cat_{:02}", number + 1));
            }
            insert_record(&app, &categories, data).await;
        }

        // A self-relation expanded far past Go's max depth must not recurse
        // forever (the 50-segment spec is truncated at depth 6).
        let spec = vec!["parent"; 50].join(".");
        let mut record = root;
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            expand_record(&app, &categories, &mut record, &spec, None, None),
        )
        .await
        .expect("a cyclic expand spec must terminate");

        let mut node = record
            .get("expand")
            .and_then(|expand| expand.get("parent"))
            .expect("first parent");
        for depth in 1..=6 {
            assert_eq!(node["id"], json!(format!("expand_cat_{depth:02}")));
            if depth < 6 {
                node = node
                    .get("expand")
                    .and_then(|expand| expand.get("parent"))
                    .expect("nested parent");
            }
        }
        assert!(
            node.get("expand").is_none(),
            "expansion must stop at maxNestedRels (6): {node:?}"
        );
    }

    #[tokio::test]
    async fn realtime_expand_respects_target_view_rule() {
        let app = test_app().await;

        let authors = save_collection(&app, {
            let mut collection =
                base_collection("realtime_rule_authors", vec![Field::text("name")]);
            collection.list_rule = Some(String::new());
            collection.view_rule = Some("name = 'Alice'".to_owned());
            collection
        })
        .await;
        let articles = save_collection(&app, {
            let mut collection = base_collection(
                "realtime_rule_articles",
                vec![
                    Field::text("title"),
                    Field::relation("author", authors.id.clone(), 1),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let private_authors = save_collection(&app, {
            let mut collection =
                base_collection("realtime_private_authors", vec![Field::text("name")]);
            collection.list_rule = Some(String::new());
            collection.view_rule = None;
            collection
        })
        .await;
        let private_articles = save_collection(&app, {
            let mut collection = base_collection(
                "realtime_private_articles",
                vec![
                    Field::text("title"),
                    Field::relation("author", private_authors.id.clone(), 1),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;

        insert_record(
            &app,
            &authors,
            json!({"id": "rt_alice_record", "name": "Alice"}),
        )
        .await;
        insert_record(
            &app,
            &authors,
            json!({"id": "rt_bob_record_1", "name": "Bob"}),
        )
        .await;
        insert_record(
            &app,
            &private_authors,
            json!({"id": "rt_secret_author", "name": "Secret"}),
        )
        .await;

        let allowed = insert_record(
            &app,
            &articles,
            json!({"id": "rt_article_ok_1", "title": "visible", "author": "rt_alice_record"}),
        )
        .await;
        let denied = insert_record(
            &app,
            &articles,
            json!({"id": "rt_article_no_1", "title": "hidden", "author": "rt_bob_record_1"}),
        )
        .await;
        let private = insert_record(
            &app,
            &private_articles,
            json!({"id": "rt_private_art1", "title": "secret", "author": "rt_secret_author"}),
        )
        .await;

        let subscription =
            options_subscription("realtime_rule_articles/*", json!({"expand": "author"}));
        let private_subscription =
            options_subscription("realtime_private_articles/*", json!({"expand": "author"}));

        let mut guest = register_client(&app, std::slice::from_ref(&subscription));
        let mut superuser = register_client(&app, std::slice::from_ref(&private_subscription));
        authenticate_superuser(&superuser.client);

        broadcast_record(&app, &articles, &allowed, RecordAction::Create).await;
        let messages = guest.drain();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].1["record"]["expand"]["author"]["name"], "Alice");

        broadcast_record(&app, &articles, &denied, RecordAction::Create).await;
        let messages = guest.drain();
        assert_eq!(messages.len(), 1);
        assert!(
            messages[0].1["record"]["expand"].get("author").is_none(),
            "realtime expansion must omit records rejected by the view rule"
        );
        assert_eq!(
            messages[0].1["record"]["expand"],
            json!({}),
            "Go initializes the expand store even when nothing can be expanded"
        );

        // An empty relation also yields an empty expand object (not a missing
        // key) in Go.
        let empty_relation = insert_record(
            &app,
            &articles,
            json!({"id": "rt_article_empty", "title": "no author", "author": ""}),
        )
        .await;
        broadcast_record(&app, &articles, &empty_relation, RecordAction::Create).await;
        let messages = guest.drain();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].1["record"]["expand"], json!({}));

        // Guest: the target collection has a nil view rule, so only
        // superusers may see it.
        let mut private_guest = register_client(&app, std::slice::from_ref(&private_subscription));
        broadcast_record(&app, &private_articles, &private, RecordAction::Create).await;
        let messages = private_guest.drain();
        assert_eq!(messages.len(), 1);
        assert!(
            messages[0].1["record"]["expand"].get("author").is_none(),
            "nil target view rule must not leak to a guest subscription"
        );

        // The superuser client subscribed to the same broadcast: it bypasses
        // the target view rule and receives the expansion.
        let messages = superuser.drain();
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].1["record"]["expand"]["author"]["name"],
            "Secret"
        );
    }

    #[tokio::test]
    async fn http_expand_enforces_target_view_rule() {
        use axum::body::Body;
        use tower::ServiceExt;

        let app = test_app().await;

        app.db()
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO `_superusers`
                        (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                     VALUES ('su_expand', '', 'tokenkey_expand', 'su@example.com', 0, 1,
                             '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                    [],
                )?;
                Ok(())
            })
            .await
            .expect("seed superuser");
        let superusers = app
            .collection("_superusers")
            .expect("superusers collection");
        let secret = superusers
            .options
            .as_auth()
            .expect("auth options")
            .auth_token
            .secret
            .clone();
        let claims = ferrobase_auth::jwt::auth_claims("su_expand", superusers.id.clone());
        let token = ferrobase_auth::jwt::sign_for(
            claims,
            &format!("tokenkey_expand{secret}"),
            std::time::Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .expect("sign superuser token");

        let authors = save_collection(&app, {
            let mut collection = base_collection("http_expand_authors", vec![Field::text("name")]);
            collection.list_rule = Some(String::new());
            // nil view rule: only superusers may view the expanded records.
            collection.view_rule = None;
            collection
        })
        .await;
        let articles = save_collection(&app, {
            let mut collection = base_collection(
                "http_expand_articles",
                vec![
                    Field::text("title"),
                    Field::relation("author", authors.id.clone(), 1),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;

        insert_record(
            &app,
            &authors,
            json!({"id": "http_expand_auth", "name": "Secret"}),
        )
        .await;
        insert_record(
            &app,
            &articles,
            json!({"id": "http_expand_art1", "title": "Hello", "author": "http_expand_auth"}),
        )
        .await;

        let router = crate::router(std::sync::Arc::new(app));

        let get = |uri: String, authorization: Option<&str>| {
            let mut builder = axum::http::Request::builder().uri(uri);
            if let Some(token) = authorization {
                builder = builder.header(axum::http::header::AUTHORIZATION, token);
            }
            builder.body(Body::empty()).unwrap()
        };

        // Guest single-record view: the record itself is public but the
        // expanded author must be omitted.
        let response = router
            .clone()
            .oneshot(get(
                "/api/collections/http_expand_articles/records/http_expand_art1?expand=author"
                    .to_owned(),
                None,
            ))
            .await
            .expect("guest view request");
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("guest body");
        let guest: Value = serde_json::from_slice(&body).expect("guest json");
        assert!(
            guest["expand"].get("author").is_none(),
            "guest response must not leak the expanded record: {guest:?}"
        );

        // Superuser sees the expansion.
        let response = router
            .clone()
            .oneshot(get(
                "/api/collections/http_expand_articles/records/http_expand_art1?expand=author"
                    .to_owned(),
                Some(&token),
            ))
            .await
            .expect("superuser view request");
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("superuser body");
        let superuser: Value = serde_json::from_slice(&body).expect("superuser json");
        assert_eq!(superuser["expand"]["author"]["name"], "Secret");

        // The list endpoint uses the same enforcement.
        let response = router
            .oneshot(get(
                "/api/collections/http_expand_articles/records?expand=author&perPage=1".to_owned(),
                None,
            ))
            .await
            .expect("guest list request");
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("guest list body");
        let list: Value = serde_json::from_slice(&body).expect("guest list json");
        assert!(
            list["items"][0]["expand"].get("author").is_none(),
            "guest list must not leak the expanded record: {list:?}"
        );
    }
    #[tokio::test]
    async fn http_expand_back_relations_list_single_nested_and_multi_value() {
        use tower::ServiceExt;

        let app = test_app().await;

        let authors = save_collection(&app, {
            let mut collection = base_collection("backrel_authors", vec![Field::text("name")]);
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let posts = save_collection(&app, {
            let mut collection = base_collection("backrel_posts", vec![Field::text("title")]);
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let _comments = save_collection(&app, {
            let mut collection = base_collection(
                "backrel_comments",
                vec![
                    Field::relation("post", posts.id.clone(), 1),
                    Field::text("body"),
                    Field::relation("author", authors.id.clone(), 1),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        // A multi-value relation field still yields a list through its back
        // relation.
        let _reactions = save_collection(&app, {
            let mut collection = base_collection(
                "backrel_reactions",
                vec![
                    Field::relation("posts", posts.id.clone(), 3),
                    Field::text("kind"),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        // A single-column unique index turns the back relation into one object.
        let profiles = save_collection(&app, {
            let mut collection = base_collection(
                "backrel_profiles",
                vec![
                    Field::relation("post_ref", posts.id.clone(), 1),
                    Field::text("label"),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection.indexes = vec![format!(
                "CREATE UNIQUE INDEX idx_backrel_profiles_post ON {} (post_ref)",
                collection.name
            )];
            collection
        })
        .await;

        insert_record(
            &app,
            &authors,
            json!({"id": "backrel_ada_01", "name": "Ada"}),
        )
        .await;
        insert_record(
            &app,
            &posts,
            json!({"id": "backrel_post_1", "title": "Alpha"}),
        )
        .await;
        insert_record(
            &app,
            &posts,
            json!({"id": "backrel_post_2", "title": "Beta"}),
        )
        .await;
        insert_record(
            &app,
            &posts,
            json!({"id": "backrel_post_3", "title": "Gamma"}),
        )
        .await;
        insert_record(
            &app,
            &_comments,
            json!({"id": "backrel_comment_1", "post": "backrel_post_1", "body": "first",
                   "author": "backrel_ada_01"}),
        )
        .await;
        insert_record(
            &app,
            &_comments,
            json!({"id": "backrel_comment_2", "post": "backrel_post_1", "body": "second"}),
        )
        .await;
        insert_record(
            &app,
            &_comments,
            json!({"id": "backrel_comment_3", "post": "backrel_post_2", "body": "third"}),
        )
        .await;
        insert_record(
            &app,
            &_reactions,
            json!({"id": "backrel_reaction_1", "posts": ["backrel_post_1", "backrel_post_2"],
                   "kind": "like"}),
        )
        .await;
        insert_record(
            &app,
            &profiles,
            json!({"id": "backrel_profile_1", "post_ref": "backrel_post_1", "label": "one"}),
        )
        .await;

        let router = crate::router(Arc::new(app));
        let get = async |uri: String| {
            router
                .clone()
                .oneshot(get_request(uri, None))
                .await
                .expect("request")
        };

        // Single record: the comments are listed in insertion order.
        let record = json_response(
            get("/api/collections/backrel_posts/records/backrel_post_1?expand=backrel_comments_via_post".to_owned())
                .await,
        )
        .await;
        let expanded = record["expand"]["backrel_comments_via_post"]
            .as_array()
            .expect("back relation array");
        assert_eq!(expanded.len(), 2, "{record:?}");
        assert_eq!(expanded[0]["body"], "first");
        assert_eq!(expanded[1]["body"], "second");
        assert_eq!(expanded[0]["collectionName"], "backrel_comments");
        assert_eq!(expanded[0]["post"], "backrel_post_1");

        // Nested path: the existing author is expanded while the empty one
        // still serializes an empty `expand` object.
        let nested = json_response(
            get("/api/collections/backrel_posts/records/backrel_post_1?expand=backrel_comments_via_post.author".to_owned())
                .await,
        )
        .await;
        let expanded = nested["expand"]["backrel_comments_via_post"]
            .as_array()
            .expect("nested back relation array");
        assert_eq!(expanded[0]["expand"]["author"]["name"], "Ada");
        assert_eq!(expanded[1]["expand"], json!({}), "{nested:?}");

        // List endpoint: every record expands its own back relations and a
        // record without matches still carries `"expand":{}`.
        let list = json_response(
            get("/api/collections/backrel_posts/records?expand=backrel_comments_via_post&sort=title".to_owned())
                .await,
        )
        .await;
        let items = list["items"].as_array().expect("items");
        assert_eq!(
            item_by_id(items, "backrel_post_1")["expand"]["backrel_comments_via_post"]
                .as_array()
                .expect("alpha comments")
                .len(),
            2
        );
        assert_eq!(
            item_by_id(items, "backrel_post_2")["expand"]["backrel_comments_via_post"]
                .as_array()
                .expect("beta comments")
                .len(),
            1
        );
        assert_eq!(
            item_by_id(items, "backrel_post_3")["expand"],
            json!({}),
            "{list:?}"
        );

        // Multi-value back relation.
        let multi = json_response(
            get("/api/collections/backrel_posts/records/backrel_post_1?expand=backrel_reactions_via_posts".to_owned())
                .await,
        )
        .await;
        let reactions = multi["expand"]["backrel_reactions_via_posts"]
            .as_array()
            .expect("multi back relation array");
        assert_eq!(reactions.len(), 1);
        assert_eq!(reactions[0]["kind"], "like");

        // Unique single-column index -> a single object, not a list.
        let single = json_response(
            get("/api/collections/backrel_posts/records/backrel_post_1?expand=backrel_profiles_via_post_ref".to_owned())
                .await,
        )
        .await;
        assert_eq!(
            single["expand"]["backrel_profiles_via_post_ref"]["label"],
            "one"
        );

        // No matching back-relation record still emits an empty expand object.
        let empty = json_response(
            get("/api/collections/backrel_posts/records/backrel_post_2?expand=backrel_profiles_via_post_ref".to_owned())
                .await,
        )
        .await;
        assert_eq!(empty["expand"], json!({}), "{empty:?}");

        // An unknown back relation must not leak a partial expand member.
        let unknown = json_response(
            get("/api/collections/backrel_posts/records/backrel_post_1?expand=backrel_comments_via_nope".to_owned())
                .await,
        )
        .await;
        assert!(
            !has_key(&unknown, "expand"),
            "expand must be omitted: {unknown:?}"
        );
    }

    #[tokio::test]
    async fn http_expand_back_relation_enforces_target_view_rule() {
        use tower::ServiceExt;

        let app = test_app().await;

        let posts = save_collection(&app, {
            let mut collection = base_collection("backrel_rule_posts", vec![Field::text("title")]);
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let comments = save_collection(&app, {
            let mut collection = base_collection(
                "backrel_rule_comments",
                vec![
                    Field::relation("post", posts.id.clone(), 1),
                    Field::text("body"),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some("body = 'visible'".to_owned());
            collection
        })
        .await;
        let private_comments = save_collection(&app, {
            let mut collection = base_collection(
                "backrel_private_comments",
                vec![
                    Field::relation("post", posts.id.clone(), 1),
                    Field::text("body"),
                ],
            );
            collection.list_rule = Some(String::new());
            // nil view rule: only superusers may expand it.
            collection.view_rule = None;
            collection
        })
        .await;

        insert_record(
            &app,
            &posts,
            json!({"id": "backrel_rule_post", "title": "Rules"}),
        )
        .await;
        insert_record(
            &app,
            &comments,
            json!({"id": "backrel_rule_visible", "post": "backrel_rule_post", "body": "visible"}),
        )
        .await;
        insert_record(
            &app,
            &comments,
            json!({"id": "backrel_rule_hidden", "post": "backrel_rule_post", "body": "hidden"}),
        )
        .await;
        insert_record(
            &app,
            &private_comments,
            json!({"id": "backrel_priv_comment", "post": "backrel_rule_post", "body": "secret"}),
        )
        .await;

        let superuser = superuser_token(&app, "su_backrel").await;
        let router = crate::router(Arc::new(app));

        // Partial rule: only the visible comment is expanded.
        let response = router
            .clone()
            .oneshot(get_request(
                "/api/collections/backrel_rule_posts/records/backrel_rule_post?expand=backrel_rule_comments_via_post"
                    .to_owned(),
                None,
            ))
            .await
            .expect("guest request");
        assert_eq!(response.status(), StatusCode::OK);
        let guest = json_response(response).await;
        let expanded = guest["expand"]["backrel_rule_comments_via_post"]
            .as_array()
            .expect("visible comments");
        assert_eq!(expanded.len(), 1, "{guest:?}");
        assert_eq!(expanded[0]["body"], "visible");

        // Nil rule: the whole back-relation fetch is denied, so Go omits the
        // expand member instead of returning an empty object.
        let response = router
            .clone()
            .oneshot(get_request(
                "/api/collections/backrel_rule_posts/records/backrel_rule_post?expand=backrel_private_comments_via_post"
                    .to_owned(),
                None,
            ))
            .await
            .expect("guest private request");
        let guest = json_response(response).await;
        assert!(
            !has_key(&guest, "expand"),
            "denied back relation must omit expand: {guest:?}"
        );

        // Superusers bypass the target view rule.
        let response = router
            .oneshot(get_request(
                "/api/collections/backrel_rule_posts/records/backrel_rule_post?expand=backrel_private_comments_via_post"
                    .to_owned(),
                Some(&superuser),
            ))
            .await
            .expect("superuser request");
        let superuser_body = json_response(response).await;
        assert_eq!(
            superuser_body["expand"]["backrel_private_comments_via_post"][0]["body"],
            "secret"
        );
    }

    #[tokio::test]
    async fn hidden_fields_are_omitted_for_guests_and_users_but_visible_to_superusers() {
        use tower::ServiceExt;

        let app = test_app().await;

        let vault = save_collection(&app, {
            let mut collection = base_collection(
                "visibility_vault",
                vec![
                    Field::text("title"),
                    Field::text("secret").with_hidden(true),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        insert_record(
            &app,
            &vault,
            json!({
                "id": "vault_record_001",
                "title": "public",
                "secret": "classified",
            }),
        )
        .await;

        let members = save_collection(&app, Collection::new_auth("visibility_members")).await;
        let user_token = seed_auth_record(
            &app,
            &members,
            "visibility_user1",
            "user@example.com",
            false,
        )
        .await;
        let super_token = superuser_token(&app, "super_visibility").await;

        let router = crate::router(Arc::new(app));

        for (label, token, expect_secret) in [
            ("guest", None, false),
            ("regular-user", Some(user_token.as_str()), false),
            ("superuser", Some(super_token.as_str()), true),
        ] {
            let response = router
                .clone()
                .oneshot(get_request(
                    "/api/collections/visibility_vault/records/vault_record_001".to_owned(),
                    token,
                ))
                .await
                .expect("view request");
            assert_eq!(response.status(), StatusCode::OK, "{label}");
            let record = json_response(response).await;
            assert_eq!(record["title"], "public", "{label}");
            assert_eq!(
                has_key(&record, "secret"),
                expect_secret,
                "hidden field visibility mismatch for {label}: {record:?}"
            );
        }

        // The list endpoint applies the same rules.
        for (label, token, expect_secret) in [
            ("guest", None, false),
            ("regular-user", Some(user_token.as_str()), false),
            ("superuser", Some(super_token.as_str()), true),
        ] {
            let response = router
                .clone()
                .oneshot(get_request(
                    "/api/collections/visibility_vault/records".to_owned(),
                    token,
                ))
                .await
                .expect("list request");
            assert_eq!(response.status(), StatusCode::OK, "{label}");
            let list = json_response(response).await;
            let item = item_by_id(
                list["items"].as_array().expect("items array"),
                "vault_record_001",
            );
            assert_eq!(
                has_key(item, "secret"),
                expect_secret,
                "hidden list field visibility mismatch for {label}: {item:?}"
            );
        }
    }

    #[tokio::test]
    async fn auth_email_visibility_matrix_on_rest_responses() {
        use tower::ServiceExt;

        let app = test_app().await;

        let members = save_collection(&app, {
            let mut collection = Collection::new_auth("visibility_users");
            collection.add_field(Field::text("role").with_hidden(true));
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;

        let alice_token = seed_auth_record_full(
            &app,
            &members,
            "visibility_alice",
            "alice@example.com",
            false,
            json!({"role": "admin"}),
        )
        .await;
        seed_auth_record_full(
            &app,
            &members,
            "visibility_bobby",
            "bob@example.com",
            true,
            json!({"role": "editor"}),
        )
        .await;
        seed_auth_record_full(
            &app,
            &members,
            "visibility_carol",
            "carol@example.com",
            false,
            json!({"role": "viewer"}),
        )
        .await;
        let super_token = superuser_token(&app, "super_email_vis").await;

        let router = crate::router(Arc::new(app));

        let list_as = |token: Option<&str>| {
            let router = router.clone();
            let token = token.map(str::to_owned);
            async move {
                let response = router
                    .oneshot(get_request(
                        "/api/collections/visibility_users/records?perPage=50".to_owned(),
                        token.as_deref(),
                    ))
                    .await
                    .expect("list request");
                assert_eq!(response.status(), StatusCode::OK);
                json_response(response).await
            }
        };

        // Guest: only `emailVisibility=true` exposes the email.
        let guest = list_as(None).await;
        let guest_items = guest["items"].as_array().expect("guest items");
        assert!(!has_key(
            item_by_id(guest_items, "visibility_alice"),
            "email"
        ));
        assert!(has_key(
            item_by_id(guest_items, "visibility_bobby"),
            "email"
        ));
        assert!(!has_key(
            item_by_id(guest_items, "visibility_carol"),
            "email"
        ));
        for item in guest_items {
            assert!(
                !has_key(item, "role"),
                "hidden role leaked to a guest: {item:?}"
            );
            assert!(has_key(item, "emailVisibility"));
            assert!(!has_key(item, "password"));
            assert!(!has_key(item, "tokenKey"));
        }

        // Alice: own email + public email, other private emails still hidden.
        let alice = list_as(Some(&alice_token)).await;
        let alice_items = alice["items"].as_array().expect("alice items");
        assert!(has_key(
            item_by_id(alice_items, "visibility_alice"),
            "email"
        ));
        assert!(has_key(
            item_by_id(alice_items, "visibility_bobby"),
            "email"
        ));
        assert!(!has_key(
            item_by_id(alice_items, "visibility_carol"),
            "email"
        ));
        for item in alice_items {
            assert!(
                !has_key(item, "role"),
                "hidden role leaked to a user: {item:?}"
            );
        }

        // Superuser: every email and hidden field is exported.
        let superuser = list_as(Some(&super_token)).await;
        let super_items = superuser["items"].as_array().expect("superuser items");
        for id in ["visibility_alice", "visibility_bobby", "visibility_carol"] {
            let item = item_by_id(super_items, id);
            assert!(has_key(item, "email"), "superuser missing email for {id}");
            assert!(
                has_key(item, "role"),
                "superuser missing hidden role for {id}"
            );
            assert!(!has_key(item, "password"));
            assert!(!has_key(item, "tokenKey"));
        }

        // Single-record view of the owner keeps the owner's email.
        let response = router
            .clone()
            .oneshot(get_request(
                "/api/collections/visibility_users/records/visibility_alice".to_owned(),
                Some(&alice_token),
            ))
            .await
            .expect("owner view request");
        assert_eq!(response.status(), StatusCode::OK);
        let own = json_response(response).await;
        assert_eq!(own["email"], "alice@example.com");
        assert!(
            !has_key(&own, "role"),
            "hidden role leaked to its owner: {own:?}"
        );
    }

    #[tokio::test]
    async fn manage_rule_grants_email_visibility_but_not_hidden_fields() {
        use tower::ServiceExt;

        let app = test_app().await;

        let members = save_collection(&app, {
            let mut collection = Collection::new_auth("managed_users");
            collection.add_field(Field::text("role").with_hidden(true));
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
                .options
                .as_auth_mut()
                .expect("auth options")
                .manage_rule = Some("@request.auth.id != ''".to_owned());
            collection
        })
        .await;

        let manager_token = seed_auth_record(
            &app,
            &members,
            "managed_manager",
            "manager@example.com",
            false,
        )
        .await;
        seed_auth_record_full(
            &app,
            &members,
            "managed_target",
            "target@example.com",
            false,
            json!({"role": "secret"}),
        )
        .await;

        let router = crate::router(Arc::new(app));
        let response = router
            .oneshot(get_request(
                "/api/collections/managed_users/records/managed_target".to_owned(),
                Some(&manager_token),
            ))
            .await
            .expect("manager view request");
        assert_eq!(response.status(), StatusCode::OK);
        let record = json_response(response).await;
        assert_eq!(record["email"], "target@example.com");
        assert!(
            !has_key(&record, "role"),
            "manageRule must not unhide hidden fields: {record:?}"
        );
    }

    #[tokio::test]
    async fn realtime_events_apply_hidden_and_email_visibility() {
        let app = test_app().await;

        let members = save_collection(&app, {
            let mut collection = Collection::new_auth("rt_visibility_users");
            collection.add_field(Field::text("role").with_hidden(true));
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;

        let alice = insert_record(
            &app,
            &members,
            json!({
                "id": "rt_visibility_alice",
                "email": "alice@example.com",
                "emailVisibility": false,
                "verified": true,
                "role": "admin",
                "tokenKey": "tokenkey_alice",
                "password": "",
                "created": now_timestamp(),
                "updated": now_timestamp(),
            }),
        )
        .await;
        let bob = insert_record(
            &app,
            &members,
            json!({
                "id": "rt_visibility_bobby",
                "email": "bob@example.com",
                "emailVisibility": true,
                "verified": true,
                "role": "editor",
                "tokenKey": "tokenkey_bobby",
                "password": "",
                "created": now_timestamp(),
                "updated": now_timestamp(),
            }),
        )
        .await;

        let mut guest = register_client(&app, &["rt_visibility_users/*".to_owned()]);
        let mut owner = register_client(&app, &["rt_visibility_users/*".to_owned()]);
        authenticate(&owner.client, &members.id, "rt_visibility_alice");
        let mut superuser = register_client(&app, &["rt_visibility_users/*".to_owned()]);
        authenticate_superuser(&superuser.client);

        broadcast_record(&app, &members, &alice, RecordAction::Create).await;

        let guest_messages = guest.drain();
        assert_eq!(guest_messages.len(), 1);
        let guest_record = &guest_messages[0].1["record"];
        assert!(!has_key(guest_record, "email"), "{guest_record:?}");
        assert!(!has_key(guest_record, "role"), "{guest_record:?}");
        assert!(!has_key(guest_record, "password"));
        assert!(!has_key(guest_record, "tokenKey"));
        assert!(has_key(guest_record, "emailVisibility"));

        let owner_messages = owner.drain();
        assert_eq!(owner_messages.len(), 1);
        let owner_record = &owner_messages[0].1["record"];
        assert_eq!(owner_record["email"], "alice@example.com");
        assert!(!has_key(owner_record, "role"), "{owner_record:?}");

        let super_messages = superuser.drain();
        assert_eq!(super_messages.len(), 1);
        let super_record = &super_messages[0].1["record"];
        assert_eq!(super_record["email"], "alice@example.com");
        assert_eq!(super_record["role"], "admin");
        assert!(!has_key(super_record, "password"));
        assert!(!has_key(super_record, "tokenKey"));

        // `emailVisibility=true` exposes the email to guests, but hidden
        // fields stay hidden.
        broadcast_record(&app, &members, &bob, RecordAction::Create).await;
        let guest_messages = guest.drain();
        assert_eq!(guest_messages.len(), 1);
        let guest_record = &guest_messages[0].1["record"];
        assert_eq!(guest_record["email"], "bob@example.com");
        assert!(!has_key(guest_record, "role"), "{guest_record:?}");
    }

    /// W19: PocketBase dispatches realtime broadcasts fire-and-forget, so a
    /// stalled SSE consumer can never delay a record mutation. The broker's
    /// per-client unbounded outbox queues every event while the receiver is not
    /// polled - more events than the retired 64-slot buffer - and the consumer
    /// then drains them all in creation order.
    #[tokio::test]
    async fn stalled_realtime_consumer_does_not_block_record_mutations() {
        const EVENTS: usize = 80;

        let app = test_app().await;
        save_collection(&app, {
            let mut collection = base_collection("slow_consumer_posts", vec![Field::text("title")]);
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection.create_rule = Some(String::new());
            collection
        })
        .await;

        let mut client = register_client(&app, &["slow_consumer_posts/*".to_owned()]);
        let router = crate::router(Arc::new(app));

        // The receiver is never polled during the mutation loop: each create
        // must still complete. The timeout turns the old 64-slot backpressure
        // hang into a failure instead of a hanging test.
        tokio::time::timeout(Duration::from_secs(30), async {
            for index in 0..EVENTS {
                let (status, body) = send(
                    &router,
                    json_request(
                        "POST",
                        "/api/collections/slow_consumer_posts/records",
                        json!({"title": format!("event-{index}")}),
                        None,
                    ),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{body:?}");
                assert_eq!(body["title"], format!("event-{index}"));
            }
        })
        .await
        .expect("a stalled realtime consumer must not block a record mutation");

        assert_eq!(
            client.receiver.len(),
            EVENTS,
            "every mutation must queue its event for the stalled consumer"
        );
        let events = client.drain();
        assert_eq!(events.len(), EVENTS, "no queued event may be lost");
        for (index, (name, data)) in events.iter().enumerate() {
            assert_eq!(name, "slow_consumer_posts/*");
            assert_eq!(data["action"], json!("create"));
            assert_eq!(data["record"]["title"], format!("event-{index}"));
        }
    }

    #[tokio::test]
    async fn subscription_headers_bind_request_header_rule_macros() {
        let app = test_app().await;

        let gate = save_collection(&app, {
            let mut collection = base_collection("header_gate", vec![Field::text("title")]);
            collection.list_rule = Some("@request.headers.x_token = 'let-me-in'".to_owned());
            collection.view_rule = Some("@request.headers.x_token = 'let-me-in'".to_owned());
            collection
        })
        .await;
        let record = insert_record(
            &app,
            &gate,
            json!({"id": "header_gate_001", "title": "guarded"}),
        )
        .await;

        let allowed = format!(
            "header_gate/*?options={}",
            json!({"headers": {"X-Token": "let-me-in"}})
        );
        let denied = format!(
            "header_gate/*?options={}",
            json!({"headers": {"X-Token": "nope"}})
        );

        let mut allowed_client = register_client(&app, std::slice::from_ref(&allowed));
        let mut denied_client = register_client(&app, std::slice::from_ref(&denied));
        let mut no_header_client = register_client(&app, &["header_gate/*".to_owned()]);

        broadcast_record(&app, &gate, &record, RecordAction::Create).await;

        let messages = allowed_client.drain();
        assert_eq!(
            messages.len(),
            1,
            "a matching x_token header must satisfy the rule"
        );
        assert_eq!(messages[0].0, allowed);
        assert_eq!(messages[0].1["record"]["title"], "guarded");

        assert!(
            denied_client.drain().is_empty(),
            "a mismatching x_token header must deny the rule"
        );
        assert!(
            no_header_client.drain().is_empty(),
            "a missing x_token header must deny the rule"
        );
    }

    #[tokio::test]
    async fn resubscribe_rejects_same_id_from_another_auth_collection() {
        use axum::body::Body;
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let app = test_app().await;

        let first = save_collection(&app, Collection::new_auth("rt_auth_first")).await;
        let second = save_collection(&app, Collection::new_auth("rt_auth_second")).await;
        let first_token =
            seed_auth_record(&app, &first, "shared_record_01", "first@example.com", false).await;
        let second_token = seed_auth_record(
            &app,
            &second,
            "shared_record_01",
            "second@example.com",
            false,
        )
        .await;

        let router = crate::router(Arc::new(app));

        // 1. Open the SSE connection authenticated as the first collection's
        //    record and capture the PB_CONNECT client id.
        let response = router
            .clone()
            .oneshot(get_request("/api/realtime".to_owned(), Some(&first_token)))
            .await
            .expect("connect request");
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        let frame = tokio::time::timeout(std::time::Duration::from_secs(1), body.frame())
            .await
            .expect("PB_CONNECT frame timeout")
            .expect("frame")
            .expect("frame data");
        let frame = String::from_utf8_lossy(&frame.into_data().expect("frame bytes")).into_owned();
        let client_id = frame
            .split("{\"clientId\":\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("client id")
            .to_owned();

        // 2. The first subscription stores the request auth on the client
        //    (Go stores it in `realtimeSetSubscriptions`, not on connect).
        let subscribe = |token: String, client_id: String| {
            let router = router.clone();
            async move {
                router
                    .oneshot(
                        axum::http::Request::builder()
                            .method("POST")
                            .uri("/api/realtime")
                            .header(axum::http::header::CONTENT_TYPE, "application/json")
                            .header(axum::http::header::AUTHORIZATION, token)
                            .body(Body::from(
                                json!({
                                    "clientId": client_id,
                                    "subscriptions": ["rt_auth_first/*"],
                                })
                                .to_string(),
                            ))
                            .expect("subscribe request"),
                    )
                    .await
                    .expect("subscribe response")
            }
        };

        let response = subscribe(first_token.clone(), client_id.clone()).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        // 3. Re-subscribe with a record from another auth collection that has
        //    the same id: Go's `isSameAuth` compares the collection id too, so
        //    this must be rejected as an auth change.
        let response = subscribe(second_token, client_id.clone()).await;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "same record id in another auth collection must not pass isSameAuth"
        );
        let error = json_response(response).await;
        assert_eq!(
            error["message"],
            "The current and the previous request authorization don't match."
        );

        // 4. The same auth can re-subscribe.
        let response = subscribe(first_token, client_id).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        // Keep the SSE body alive until here so the client stays registered.
        drop(body);
    }

    async fn file_marker_collection(app: &App, name: &str) -> Collection {
        save_collection(app, {
            let mut collection = base_collection(
                name,
                vec![
                    Field::text("title"),
                    Field::file("avatar", 0),
                    Field::file("avatars", 0).with_option("maxSelect", json!(5)),
                ],
            );
            collection.create_rule = Some(String::new());
            collection.update_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await
    }

    /// Unit-level parity check for Go's `Record.ReplaceModifiers` across the
    /// field types that expose setters (file, select, number).
    #[test]
    fn resolve_modifiers_matches_go_replace_modifiers() {
        let mut collection = Collection::new_base("modifier_fields");
        collection.add_field(Field::text("title"));
        collection.add_field(Field::select("tags", ["a", "b", "c", "d"], 3));
        collection.add_field(Field::number("total"));
        collection.add_field(Field::file("files", 0).with_option("maxSelect", json!(3)));

        let base = json!({
            "tags": ["a", "b"],
            "total": 2,
            "files": ["x.jpg", "y.jpg"],
        });
        let values = json!({
            "tags-": "a",
            "tags+": "c",
            "total+": 3,
            "total-": 1,
            "files-": ["x.jpg"],
            "files+": "z.jpg",
        });

        let result = resolve_modifiers(
            &collection,
            base.as_object().expect("base object"),
            values.as_object().expect("values object").clone(),
        );

        assert_eq!(result["tags"], json!(["b", "c"]));
        assert_eq!(result["total"].as_f64(), Some(4.0));
        assert_eq!(result["files"], json!(["y.jpg", "z.jpg"]));
        assert!(!result.contains_key("tags-"));
        assert!(!result.contains_key("files+"));
    }

    /// The record directory is gone by the time the `204` is delivered.
    ///
    /// PocketBase registers the directory cleanup from
    /// `OnModelAfterDeleteSuccess` and runs it through `routine.FireAndForget`,
    /// so the empty record directory can outlive the response by a scheduling
    /// window (sub-millisecond for local storage in the recorded trace; tens of
    /// milliseconds for S3 round-trips). Ferrobase applies the same effect
    /// before writing the response. The final state is identical on both, and
    /// no HTTP client can observe the difference (the record row is already
    /// deleted, so `GET` on the record and on every file 404s either way);
    /// keeping the cleanup awaited avoids recreating PocketBase's delete /
    /// recreate-with-the-same-id race.
    #[tokio::test]
    async fn record_delete_removes_the_record_directory_before_the_204() {
        let app = Arc::new(test_app().await);
        let collection = file_marker_collection(&app, "cleanup_dirs").await;
        let collection_id = collection.id.clone();
        let router = crate::router::router(Arc::clone(&app));

        let (status, record) = send(
            &router,
            multipart_request(
                "POST",
                "/api/collections/cleanup_dirs/records",
                &[("title", "cleanup")],
                &[("avatar", "pic.png", PNG_1X1)],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{record:?}");
        let record_id = record["id"].as_str().expect("record id").to_owned();
        let filename = record["avatar"].as_str().expect("avatar name").to_owned();
        let record_dir = app
            .config()
            .data_dir
            .join("storage")
            .join(&collection_id)
            .join(&record_id);
        assert!(record_dir.is_dir(), "{}", record_dir.display());
        assert_storage_file(&app, &collection_id, &record_id, &filename, true).await;

        let token = superuser_token(&app, "cleanup_su").await;
        let delete_uri = format!("/api/collections/cleanup_dirs/records/{record_id}");
        let status = request_status(
            &router,
            json_request("DELETE", &delete_uri, json!({}), Some(&token)),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        // No await/yield between the response and this check: the cleanup must
        // already have been applied.
        assert!(
            !record_dir.exists(),
            "the record directory must be removed before the 204: {}",
            record_dir.display()
        );
        assert_storage_file(&app, &collection_id, &record_id, &filename, false).await;

        // Nothing references the deleted rows anymore, so both API probes 404.
        let record_status = request_status(
            &router,
            get_request(
                format!("/api/collections/cleanup_dirs/records/{record_id}"),
                Some(&token),
            ),
        )
        .await;
        assert_eq!(record_status, StatusCode::NOT_FOUND);
        let file_status = request_status(
            &router,
            get_request(
                format!("/api/files/cleanup_dirs/{record_id}/{filename}"),
                None,
            ),
        )
        .await;
        assert_eq!(file_status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn multipart_field_minus_markers_remove_files_and_storage() {
        let app = test_app().await;
        let collection = file_marker_collection(&app, "field_marker_files").await;
        let collection_id = collection.id.clone();
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));

        let (status, record) = send(
            &router,
            multipart_request(
                "POST",
                "/api/collections/field_marker_files/records",
                &[("title", "markers")],
                &[
                    ("avatar", "avatar.png", PNG_1X1),
                    ("avatars", "one.png", PNG_1X1),
                    ("avatars", "two.png", PNG_1X1),
                    ("avatars", "three.png", PNG_1X1),
                ],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{record:?}");
        let record_id = record["id"].as_str().expect("record id").to_owned();
        let avatar = record["avatar"].as_str().expect("avatar name").to_owned();
        let avatars = stored_names(&record["avatars"]);
        assert_eq!(avatars.len(), 3, "{record:?}");
        assert_storage_file(&app, &collection_id, &record_id, &avatar, true).await;
        for name in &avatars {
            assert_storage_file(&app, &collection_id, &record_id, name, true).await;
        }

        let record_uri = format!("/api/collections/field_marker_files/records/{record_id}");

        // `avatar-` removes the named single file and its storage object.
        let (status, updated) = send(
            &router,
            multipart_request(
                "PATCH",
                &record_uri,
                &[("avatar-", avatar.as_str())],
                &[],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated:?}");
        assert_eq!(updated["avatar"], json!(""));
        assert_storage_file(&app, &collection_id, &record_id, &avatar, false).await;

        // `avatars-` removes only the selected file from a multi file field.
        let (status, updated) = send(
            &router,
            multipart_request(
                "PATCH",
                &record_uri,
                &[("avatars-", avatars[0].as_str())],
                &[],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated:?}");
        assert_eq!(stored_names(&updated["avatars"]), avatars[1..].to_vec());
        assert_storage_file(&app, &collection_id, &record_id, &avatars[0], false).await;
        for name in &avatars[1..] {
            assert_storage_file(&app, &collection_id, &record_id, name, true).await;
        }

        // Repeated `avatars-` keys subtract every named file.
        let (status, updated) = send(
            &router,
            multipart_request(
                "PATCH",
                &record_uri,
                &[
                    ("avatars-", avatars[1].as_str()),
                    ("avatars-", avatars[2].as_str()),
                ],
                &[],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated:?}");
        assert_eq!(updated["avatars"], json!([]));
        for name in &avatars {
            assert_storage_file(&app, &collection_id, &record_id, name, false).await;
        }

        // A JSON array under the modifier key (as sent through
        // `@jsonPayload`) subtracts every listed file.
        let (status, record) = send(
            &router,
            multipart_request(
                "POST",
                "/api/collections/field_marker_files/records",
                &[("title", "json-array")],
                &[
                    ("avatars", "left.png", PNG_1X1),
                    ("avatars", "right.png", PNG_1X1),
                ],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{record:?}");
        let json_id = record["id"].as_str().expect("record id").to_owned();
        let json_avatars = stored_names(&record["avatars"]);
        let payload = json!({"avatars-": [json_avatars[0].clone(), json_avatars[1].clone()]});
        let (status, updated) = send(
            &router,
            multipart_request(
                "PATCH",
                &format!("/api/collections/field_marker_files/records/{json_id}"),
                &[("@jsonPayload", &payload.to_string())],
                &[],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated:?}");
        assert_eq!(updated["avatars"], json!([]));
        for name in &json_avatars {
            assert_storage_file(&app, &collection_id, &json_id, name, false).await;
        }

        // On create there is nothing to subtract, so `avatar-` is a no-op.
        let (status, created) = send(
            &router,
            multipart_request(
                "POST",
                "/api/collections/field_marker_files/records",
                &[("title", "create-marker"), ("avatar-", "ghost.png")],
                &[],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created:?}");
        assert_eq!(created["avatar"], json!(""));
    }

    #[tokio::test]
    async fn multipart_field_plus_uploads_keep_and_append_existing_files() {
        let app = test_app().await;
        let collection = file_marker_collection(&app, "field_marker_append").await;
        let collection_id = collection.id.clone();
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));

        let (status, record) = send(
            &router,
            multipart_request(
                "POST",
                "/api/collections/field_marker_append/records",
                &[("title", "append")],
                &[
                    ("avatars", "one.png", PNG_1X1),
                    ("avatars", "two.png", PNG_1X1),
                ],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{record:?}");
        let record_id = record["id"].as_str().expect("record id").to_owned();
        let original = stored_names(&record["avatars"]);
        assert_eq!(original.len(), 2, "{record:?}");
        let record_uri = format!("/api/collections/field_marker_append/records/{record_id}");

        // `avatars+` appends an upload without removing the existing files.
        let (status, updated) = send(
            &router,
            multipart_request(
                "PATCH",
                &record_uri,
                &[],
                &[("avatars+", "three.png", PNG_1X1)],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated:?}");
        let appended = stored_names(&updated["avatars"]);
        assert_eq!(appended.len(), 3, "{updated:?}");
        assert_eq!(&appended[..2], original.as_slice());
        for name in &original {
            assert_storage_file(&app, &collection_id, &record_id, name, true).await;
        }
        assert_storage_file(&app, &collection_id, &record_id, &appended[2], true).await;

        // `+avatars` prepends an upload (same existing files are kept).
        let (status, updated) = send(
            &router,
            multipart_request(
                "PATCH",
                &record_uri,
                &[],
                &[("+avatars", "zero.png", PNG_1X1)],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated:?}");
        let prepended = stored_names(&updated["avatars"]);
        assert_eq!(prepended.len(), 4, "{updated:?}");
        assert!(!appended.contains(&prepended[0]), "{updated:?}");
        assert_eq!(&prepended[1..], appended.as_slice());
        assert_storage_file(&app, &collection_id, &record_id, &prepended[0], true).await;

        // maxSelect is still enforced for modifier uploads, and the rejected
        // uploads are cleaned from storage.
        let storage = app.async_storage().expect("storage");
        let before_count = storage
            .list_record_files(collection_id.clone(), record_id.clone())
            .await
            .expect("list record files")
            .len();
        let (status, error) = send(
            &router,
            multipart_request(
                "PATCH",
                &record_uri,
                &[],
                &[
                    ("avatars+", "four.png", PNG_1X1),
                    ("avatars+", "five.png", PNG_1X1),
                ],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error:?}");
        assert_eq!(
            error["data"]["avatars"]["code"],
            json!("validation_too_many_files"),
            "{error:?}"
        );
        let after_count = storage
            .list_record_files(collection_id.clone(), record_id.clone())
            .await
            .expect("list record files")
            .len();
        assert_eq!(
            after_count, before_count,
            "rejected modifier uploads must be removed from storage"
        );

        // A plain upload replaces the whole stored list, like Go.
        let (status, updated) = send(
            &router,
            multipart_request(
                "PATCH",
                &record_uri,
                &[],
                &[("avatars", "solo.png", PNG_1X1)],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated:?}");
        let replaced = stored_names(&updated["avatars"]);
        assert_eq!(replaced.len(), 1, "{updated:?}");
        for name in &prepended {
            assert_storage_file(&app, &collection_id, &record_id, name, false).await;
        }
        assert_storage_file(&app, &collection_id, &record_id, &replaced[0], true).await;
    }

    #[tokio::test]
    async fn hidden_fields_are_stripped_from_non_superuser_write_input() {
        let app = test_app().await;
        save_collection(&app, {
            let mut collection = base_collection(
                "field_marker_vault",
                vec![
                    Field::text("title"),
                    Field::text("secret").with_hidden(true),
                ],
            );
            collection.create_rule = Some(String::new());
            collection.update_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection.list_rule = Some(String::new());
            collection
        })
        .await;
        let members = save_collection(&app, Collection::new_auth("field_marker_members")).await;
        let user_token = seed_auth_record(
            &app,
            &members,
            "field_marker_user1",
            "field-marker@example.com",
            false,
        )
        .await;
        let super_token = superuser_token(&app, "field_marker_super").await;
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let records_uri = "/api/collections/field_marker_vault/records";

        // 1. A regular user cannot set a hidden field on create.
        let (status, created) = send(
            &router,
            json_request(
                "POST",
                records_uri,
                json!({"title": "user", "secret": "user-secret"}),
                Some(&user_token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created:?}");
        let user_id = created["id"].as_str().expect("record id").to_owned();
        assert!(
            !has_key(&created, "secret"),
            "hidden fields must not be exported to regular users: {created:?}"
        );
        let user_uri = format!("{records_uri}/{user_id}");
        let (status, stored) = send(&router, get_request(user_uri, Some(&super_token))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            stored["secret"],
            json!(""),
            "a regular user create must not store the hidden value: {stored:?}"
        );

        // 2. A superuser may set the hidden field.
        let (status, admin) = send(
            &router,
            json_request(
                "POST",
                records_uri,
                json!({"title": "admin", "secret": "admin-secret"}),
                Some(&super_token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{admin:?}");
        assert_eq!(admin["secret"], json!("admin-secret"));
        let admin_id = admin["id"].as_str().expect("record id").to_owned();
        let admin_uri = format!("{records_uri}/{admin_id}");

        // 3. A regular user cannot change (or clear) the hidden field on
        //    update; the stored value is preserved, visible fields still work.
        let (status, updated) = send(
            &router,
            json_request(
                "PATCH",
                &admin_uri,
                json!({"title": "tampered", "secret": "hacked"}),
                Some(&user_token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated:?}");
        assert!(
            !has_key(&updated, "secret"),
            "hidden fields must stay hidden: {updated:?}"
        );
        let (status, stored) =
            send(&router, get_request(admin_uri.clone(), Some(&super_token))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(stored["title"], json!("tampered"));
        assert_eq!(
            stored["secret"],
            json!("admin-secret"),
            "a stripped hidden input must keep the existing value: {stored:?}"
        );

        // 4. A superuser update can change the hidden field.
        let (status, updated) = send(
            &router,
            json_request(
                "PATCH",
                &admin_uri,
                json!({"secret": "rotated"}),
                Some(&super_token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated:?}");
        assert_eq!(updated["secret"], json!("rotated"));
        let (status, stored) = send(&router, get_request(admin_uri, Some(&super_token))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(stored["secret"], json!("rotated"));

        // 5. Multipart input is filtered exactly the same way.
        let (status, created) = send(
            &router,
            multipart_request(
                "POST",
                records_uri,
                &[("title", "multipart"), ("secret", "multipart-secret")],
                &[],
                Some(&user_token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created:?}");
        let multipart_id = created["id"].as_str().expect("record id").to_owned();
        let (status, stored) = send(
            &router,
            get_request(format!("{records_uri}/{multipart_id}"), Some(&super_token)),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(stored["secret"], json!(""));
    }

    /// Builds a request with optional auth, extra headers and a JSON body.
    fn http_request(
        method: &str,
        uri: &str,
        authorization: Option<&str>,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> axum::http::Request<axum::body::Body> {
        let mut builder = axum::http::Request::builder().method(method).uri(uri);
        if let Some(token) = authorization {
            builder = builder.header(axum::http::header::AUTHORIZATION, token);
        }
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        match body {
            Some(body) => builder
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .expect("request with json body"),
            None => builder.body(axum::body::Body::empty()).expect("request"),
        }
    }

    #[tokio::test]
    async fn http_rules_bind_request_headers_query_method_and_context() {
        use tower::ServiceExt;

        let app = test_app().await;
        let rule = "@request.method = 'GET' && @request.headers.x_token = 'let-me-in' \
                    && @request.query.token = 'q1' && @request.context = 'default'";
        let gate = save_collection(&app, {
            let mut collection = base_collection("http_gate", vec![Field::text("title")]);
            collection.list_rule = Some(rule.to_owned());
            collection.view_rule = Some(rule.to_owned());
            collection
        })
        .await;
        insert_record(
            &app,
            &gate,
            json!({"id": "http_gate_001", "title": "guarded"}),
        )
        .await;

        let router = crate::router(Arc::new(app));
        let list_uri = "/api/collections/http_gate/records?token=q1";

        // Header (normalized from `X-Token` to `x_token`), query and method
        // macros all bind to the real request.
        let response = router
            .clone()
            .oneshot(http_request(
                "GET",
                list_uri,
                None,
                &[("X-Token", "let-me-in")],
                None,
            ))
            .await
            .expect("allowed list request");
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_response(response).await;
        assert_eq!(body["totalItems"], 1, "{body:?}");
        assert_eq!(body["items"][0]["id"], "http_gate_001");

        // A mismatching header denies the rule (empty page, not a 403).
        let response = router
            .clone()
            .oneshot(http_request(
                "GET",
                list_uri,
                None,
                &[("X-Token", "nope")],
                None,
            ))
            .await
            .expect("denied header request");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_response(response).await["totalItems"], 0);

        // A missing query param denies the rule too.
        let response = router
            .clone()
            .oneshot(http_request(
                "GET",
                "/api/collections/http_gate/records",
                None,
                &[("X-Token", "let-me-in")],
                None,
            ))
            .await
            .expect("denied query request");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_response(response).await["totalItems"], 0);

        // The view rule sees the same request macros.
        let response = router
            .clone()
            .oneshot(http_request(
                "GET",
                "/api/collections/http_gate/records/http_gate_001?token=q1",
                None,
                &[("X-Token", "let-me-in")],
                None,
            ))
            .await
            .expect("allowed view request");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_response(response).await["title"], "guarded");

        let response = router
            .oneshot(http_request(
                "GET",
                "/api/collections/http_gate/records/http_gate_001?token=q1",
                None,
                &[("X-Token", "nope")],
                None,
            ))
            .await
            .expect("denied view request");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn http_rules_bind_request_body_for_update_rule() {
        use tower::ServiceExt;

        let app = test_app().await;
        let gate = save_collection(&app, {
            let mut collection = base_collection(
                "body_gate",
                vec![Field::text("title"), Field::text("status")],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection.update_rule =
                Some("@request.method = 'PATCH' && @request.body.status = 'approved'".to_owned());
            collection
        })
        .await;
        insert_record(
            &app,
            &gate,
            json!({"id": "bodygate0000001", "title": "doc", "status": "draft"}),
        )
        .await;

        let router = crate::router(Arc::new(app));
        let uri = "/api/collections/body_gate/records/bodygate0000001";

        // The submitted body is bound to `@request.body.*` while the rule is
        // evaluated against the existing record row.
        let response = router
            .clone()
            .oneshot(http_request(
                "PATCH",
                uri,
                None,
                &[],
                Some(json!({"status": "approved"})),
            ))
            .await
            .expect("approved update request");
        let status = response.status();
        let body = json_response(response).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["status"], "approved");

        // A non-matching body fails the rule (Go returns 404 for update rules).
        let response = router
            .clone()
            .oneshot(http_request(
                "PATCH",
                uri,
                None,
                &[],
                Some(json!({"status": "draft"})),
            ))
            .await
            .expect("denied update request");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        // The rejected patch did not change the record.
        let response = router
            .oneshot(http_request("GET", uri, None, &[], None))
            .await
            .expect("view after denied update");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_response(response).await["status"], "approved");
    }

    #[tokio::test]
    async fn client_filters_and_sorts_reject_hidden_fields_but_rules_do_not() {
        use tower::ServiceExt;

        let app = test_app().await;
        let members = save_collection(&app, {
            let mut collection = Collection::new_auth("hidden_users");
            collection.add_field(Field::text("role").with_hidden(true));
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let member_token = seed_auth_record_full(
            &app,
            &members,
            "hidden_member_01",
            "member@example.com",
            false,
            json!({"role": "admin"}),
        )
        .await;
        let notes = save_collection(&app, {
            let mut collection = base_collection(
                "hidden_notes",
                vec![
                    Field::text("title"),
                    Field::text("secret").with_hidden(true),
                ],
            );
            // Collection rules may reference hidden fields.
            collection.list_rule = Some("secret = 'classified'".to_owned());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        insert_record(
            &app,
            &notes,
            json!({"id": "hidden_note_01", "title": "one", "secret": "classified"}),
        )
        .await;
        let superuser_token = superuser_token(&app, "hidden_su_001").await;

        let router = crate::router(Arc::new(app));
        let base = "/api/collections/hidden_notes/records";
        let hidden_filter = format!("{base}?filter=secret%20%3D%20%22classified%22");
        let hidden_sort = format!("{base}?sort=-secret");
        let normal_filter = format!("{base}?filter=title%20%3D%20%22one%22");

        // Guests and regular users get the generic 400 envelope for hidden
        // filter fields (Go's `BadRequestError("", err)`).
        for authorization in [None, Some(member_token.as_str())] {
            let response = router
                .clone()
                .oneshot(http_request(
                    "GET",
                    &hidden_filter,
                    authorization,
                    &[],
                    None,
                ))
                .await
                .expect("hidden filter request");
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "authorization {authorization:?}"
            );
            assert_eq!(
                json_response(response).await,
                json!({
                    "status": 400,
                    "message": GENERIC_BAD_REQUEST,
                    "data": {},
                })
            );
        }

        // Hidden sorts are rejected the same way.
        let response = router
            .clone()
            .oneshot(http_request("GET", &hidden_sort, None, &[], None))
            .await
            .expect("hidden sort request");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // Normal client filters keep working, and the collection rule that
        // references the hidden field is still enforced.
        let response = router
            .clone()
            .oneshot(http_request(
                "GET",
                &normal_filter,
                Some(&member_token),
                &[],
                None,
            ))
            .await
            .expect("normal filter request");
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_response(response).await;
        assert_eq!(body["totalItems"], 1, "{body:?}");
        assert!(!has_key(&body["items"][0], "secret"), "{body:?}");

        // Superusers may filter and sort by hidden fields; the field still
        // stays out of the serialized record.
        let response = router
            .clone()
            .oneshot(http_request(
                "GET",
                &hidden_filter,
                Some(&superuser_token),
                &[],
                None,
            ))
            .await
            .expect("superuser hidden filter request");
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_response(response).await;
        assert_eq!(body["totalItems"], 1, "{body:?}");
        assert_eq!(
            body["items"][0]["secret"], "classified",
            "superusers may read hidden fields: {body:?}"
        );

        let response = router
            .oneshot(http_request(
                "GET",
                &hidden_sort,
                Some(&superuser_token),
                &[],
                None,
            ))
            .await
            .expect("superuser hidden sort request");
        assert_eq!(response.status(), StatusCode::OK);
    }

    fn encode_query(value: &str) -> String {
        let mut out = String::new();
        for byte in value.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    out.push(byte as char);
                }
                _ => out.push_str(&format!("%{byte:02X}")),
            }
        }
        out
    }

    async fn list_titles(router: &axum::Router, uri: &str) -> Vec<String> {
        use tower::ServiceExt;

        let response = router
            .clone()
            .oneshot(http_request("GET", uri, None, &[], None))
            .await
            .expect("list request");
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        let body = json_response(response).await;
        let mut titles: Vec<String> = body["items"]
            .as_array()
            .expect("items array")
            .iter()
            .filter_map(|item| item["title"].as_str().map(str::to_owned))
            .collect();
        titles.sort();
        titles
    }

    async fn list_ids(
        router: &axum::Router,
        uri: &str,
        authorization: Option<&str>,
    ) -> Vec<String> {
        use tower::ServiceExt;

        let response = router
            .clone()
            .oneshot(http_request("GET", uri, authorization, &[], None))
            .await
            .expect("list request");
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        let body = json_response(response).await;
        body["items"]
            .as_array()
            .expect("items array")
            .iter()
            .map(|item| item["id"].as_str().expect("record id").to_owned())
            .collect()
    }

    #[tokio::test]
    async fn dotted_client_sorts_join_relations_and_extract_json() {
        let app = test_app().await;
        let authors = save_collection(&app, {
            let mut collection = base_collection(
                "sort_authors",
                vec![Field::text("name"), Field::text("secret").with_hidden(true)],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let posts = save_collection(&app, {
            let mut collection = base_collection(
                "sort_posts",
                vec![
                    Field::text("title"),
                    Field::json("data"),
                    Field::relation("author", &authors.id, 1),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;

        for (id, name, secret) in [
            ("sort_alice_00001", "Alice", "a"),
            ("sort_bob_000003", "Bob", "b"),
            ("sort_zed_000003", "Zed", "z"),
        ] {
            insert_record(
                &app,
                &authors,
                json!({"id": id, "name": name, "secret": secret}),
            )
            .await;
        }
        // The empty author/data row sorts first asc and last desc, matching
        // PocketBase's `LEFT JOIN` / `JSON_EXTRACT` NULL behavior.
        for (id, title, data, author) in [
            ("sort_post_zed01", "z", json!({"x": 3}), "sort_zed_000003"),
            ("sort_post_alice", "a", json!({"x": 1}), "sort_alice_00001"),
            ("sort_post_bob01", "m", json!({"x": 2}), "sort_bob_000003"),
            ("sort_post_empty", "n", json!({}), ""),
        ] {
            insert_record(
                &app,
                &posts,
                json!({"id": id, "title": title, "data": data, "author": author}),
            )
            .await;
        }

        let superuser = superuser_token(&app, "sort_su_0000001").await;
        let router = crate::router(Arc::new(app));
        let base = "/api/collections/sort_posts/records";

        // Relation path sort, descending, JSON extraction, and multi-field
        // combinations all resolve like Go's `SortField.BuildExpr`.
        for (sort, expected) in [
            (
                "author.name",
                vec![
                    "sort_post_empty",
                    "sort_post_alice",
                    "sort_post_bob01",
                    "sort_post_zed01",
                ],
            ),
            (
                "-author.name",
                vec![
                    "sort_post_zed01",
                    "sort_post_bob01",
                    "sort_post_alice",
                    "sort_post_empty",
                ],
            ),
            (
                "data.x",
                vec![
                    "sort_post_empty",
                    "sort_post_alice",
                    "sort_post_bob01",
                    "sort_post_zed01",
                ],
            ),
            (
                "-data.x",
                vec![
                    "sort_post_zed01",
                    "sort_post_bob01",
                    "sort_post_alice",
                    "sort_post_empty",
                ],
            ),
            (
                "author.name,-title",
                vec![
                    "sort_post_empty",
                    "sort_post_alice",
                    "sort_post_bob01",
                    "sort_post_zed01",
                ],
            ),
            (
                "title,-id",
                vec![
                    "sort_post_alice",
                    "sort_post_bob01",
                    "sort_post_empty",
                    "sort_post_zed01",
                ],
            ),
        ] {
            let uri = format!("{base}?perPage=50&sort={}", encode_query(sort));
            assert_eq!(list_ids(&router, &uri, None).await, expected, "{sort}");
        }

        // Unknown dotted leaves and unknown intermediate fields keep Go's
        // generic client-sort 400 for guests and superusers.
        for sort in ["author.nope", "nope.name", "author.name desc"] {
            let uri = format!("{base}?sort={}", encode_query(sort));
            for authorization in [None, Some(superuser.as_str())] {
                use tower::ServiceExt;
                let response = router
                    .clone()
                    .oneshot(http_request("GET", &uri, authorization, &[], None))
                    .await
                    .expect("invalid dotted sort request");
                assert_eq!(
                    response.status(),
                    StatusCode::BAD_REQUEST,
                    "{sort} authorization={authorization:?}"
                );
                assert_eq!(
                    json_response(response).await,
                    json!({
                        "status": 400,
                        "message": GENERIC_BAD_REQUEST,
                        "data": {},
                    })
                );
            }
        }

        // Hidden fields reached through a relation are rejected for guests but
        // allowed for superusers, exactly like a plain hidden-field sort.
        let hidden_join_sort = format!("{base}?sort={}", encode_query("author.secret"));
        use tower::ServiceExt;
        let response = router
            .clone()
            .oneshot(http_request("GET", &hidden_join_sort, None, &[], None))
            .await
            .expect("hidden relation sort request");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = router
            .clone()
            .oneshot(http_request(
                "GET",
                &hidden_join_sort,
                Some(&superuser),
                &[],
                None,
            ))
            .await
            .expect("superuser hidden relation sort request");
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn dotted_client_sorts_gate_joins_without_a_list_rule() {
        let app = test_app().await;
        let private_authors = save_collection(&app, {
            let collection = base_collection("sort_private_authors", vec![Field::text("name")]);
            // `nil` list/view rules: superusers only.
            collection
        })
        .await;
        let posts = save_collection(&app, {
            let mut collection = base_collection(
                "sort_private_posts",
                vec![
                    Field::text("title"),
                    Field::relation("author", &private_authors.id, 1),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        insert_record(
            &app,
            &private_authors,
            json!({"id": "sort_priv_author", "name": "Priv"}),
        )
        .await;
        insert_record(
            &app,
            &posts,
            json!({
                "id": "sort_priv_post1",
                "title": "private",
                "author": "sort_priv_author",
            }),
        )
        .await;

        let superuser = superuser_token(&app, "sort_priv_su_001").await;
        let router = crate::router(Arc::new(app));
        let uri = format!(
            "/api/collections/sort_private_posts/records?sort={}",
            encode_query("author.name")
        );

        // Go's `registerJoin` treats a joined collection without a `listRule`
        // like a hidden field for client sorts: generic 400 for guests.
        use tower::ServiceExt;
        let response = router
            .clone()
            .oneshot(http_request("GET", &uri, None, &[], None))
            .await
            .expect("guest restricted join sort request");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            json_response(response).await,
            json!({
                "status": 400,
                "message": GENERIC_BAD_REQUEST,
                "data": {},
            })
        );

        // Client sorts are compiled with hidden fields enabled for superusers.
        let response = router
            .oneshot(http_request("GET", &uri, Some(&superuser), &[], None))
            .await
            .expect("superuser restricted join sort request");
        assert_eq!(response.status(), StatusCode::OK);
    }

    /// Sorts through multi-valued relations and back-relations must match the
    /// PocketBase v0.42.3 Go oracle and must never repeat or drop a base record.
    ///
    /// The fixture below (collections, fixed 15-char ids and values) was created
    /// with the same public API on the Go oracle and these expected orders were
    /// captured from it. They encode Go's contract:
    ///
    /// * a multi-valued relation orders by the **first** related record, i.e.
    ///   the first id of the stored relation array (`tags.kind` uses the kind
    ///   of `tags[0]`, not its MIN/MAX), with the empty relation sorting as
    ///   `NULL` (first ASC, last DESC);
    /// * a back-relation orders by the aggregated related value (`MIN(score)`),
    ///   so a post with comment scores `7`/`-1` sorts as `-1`;
    /// * every join makes Go run `SELECT DISTINCT base.* ...`, so a post with
    ///   three tags still occupies exactly one slot and later pages keep moving
    ///   forward instead of repeating the busiest records;
    /// * ties fall through to the remaining sort keys (`-tags.label`) and then
    ///   to the next field (`id`).
    #[tokio::test]
    async fn multi_valued_relation_sorts_match_go_and_paginate_without_duplicates() {
        let app = test_app().await;

        let authors = save_collection(&app, {
            let mut collection = base_collection(
                "sort_probe_authors",
                vec![Field::text("name"), Field::number("rating")],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let tags = save_collection(&app, {
            let mut collection = base_collection(
                "sort_probe_tags",
                vec![
                    Field::text("label"),
                    Field::select("kind", ["k1", "k2", "k3"], 1),
                    Field::number("weight"),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let posts = save_collection(&app, {
            let mut collection = base_collection(
                "sort_probe_posts",
                vec![
                    Field::text("title"),
                    Field::select("status", ["draft", "published"], 1),
                    Field::select("labels", ["red", "green", "blue"], 3),
                    Field::relation("author", &authors.id, 1),
                    Field::relation("reviewers", &authors.id, 4),
                    Field::relation("tags", &tags.id, 5),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let comments = save_collection(&app, {
            let mut collection = base_collection(
                "sort_probe_comments",
                vec![
                    Field::text("text"),
                    Field::number("score"),
                    Field::relation("post", &posts.id, 1),
                    Field::relation("author", &authors.id, 1),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let bulk = save_collection(&app, {
            let mut collection = base_collection(
                "sort_bulk_posts",
                vec![Field::text("title"), Field::relation("tags", &tags.id, 3)],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;

        for (id, name, rating) in [
            ("aualice00000001", "Alice", 1),
            ("aubob0000000002", "Bob", 2),
            ("aucarol00000003", "Carol", 3),
        ] {
            insert_record(
                &app,
                &authors,
                json!({"id": id, "name": name, "rating": rating}),
            )
            .await;
        }
        for (id, label, kind, weight) in [
            ("tagalpha0000001", "alpha", "k1", 10),
            ("tagbeta00000002", "beta", "k2", 20),
            ("taggamma0000003", "gamma", "k3", 30),
            ("tagdelta0000004", "delta", "k1", 40),
            ("tagepsil0000005", "epsilon", "k2", 50),
        ] {
            insert_record(
                &app,
                &tags,
                json!({"id": id, "label": label, "kind": kind, "weight": weight}),
            )
            .await;
        }
        // `tags` arrays are deliberately not sorted by id/kind:
        // `spost0000000001` starts with a `k3` tag although it also has a `k1`.
        for (id, title, status, labels, tag_ids, reviewers, author) in [
            (
                "spost0000000001",
                "one",
                "draft",
                vec!["red"],
                vec!["taggamma0000003", "tagalpha0000001"],
                vec!["aucarol00000003"],
                "aualice00000001",
            ),
            (
                "spost0000000002",
                "two",
                "published",
                vec!["green"],
                vec!["tagbeta00000002"],
                vec!["aualice00000001", "aubob0000000002"],
                "aubob0000000002",
            ),
            (
                "spost0000000003",
                "three",
                "draft",
                vec![],
                vec![],
                vec![],
                "",
            ),
            (
                "spost0000000004",
                "four",
                "published",
                vec!["blue"],
                vec!["tagalpha0000001", "taggamma0000003"],
                vec!["aubob0000000002"],
                "aubob0000000002",
            ),
            (
                "spost0000000005",
                "five",
                "draft",
                vec!["red", "green"],
                vec!["tagdelta0000004", "tagepsil0000005", "tagbeta00000002"],
                vec!["aucarol00000003", "aualice00000001"],
                "aualice00000001",
            ),
            (
                "spost0000000006",
                "six",
                "published",
                vec!["green", "blue"],
                vec!["tagepsil0000005", "tagalpha0000001"],
                vec![],
                "aucarol00000003",
            ),
            (
                "spost0000000007",
                "seven",
                "draft",
                vec!["blue", "red"],
                vec!["taggamma0000003", "tagbeta00000002", "tagalpha0000001"],
                vec!["aualice00000001"],
                "aualice00000001",
            ),
            (
                "spost0000000008",
                "eight",
                "published",
                vec![],
                vec!["tagbeta00000002", "tagdelta0000004"],
                vec!["aubob0000000002", "aucarol00000003"],
                "",
            ),
        ] {
            insert_record(
                &app,
                &posts,
                json!({
                    "id": id,
                    "title": title,
                    "status": status,
                    "labels": labels,
                    "tags": tag_ids,
                    "reviewers": reviewers,
                    "author": author,
                }),
            )
            .await;
        }
        // `spost0000000004` has scores 7 then -1 (insertion order) and
        // `spost0000000001` has -5 then 100: Go's back-relation sort uses the
        // aggregated value, not the first inserted related record.
        for (id, text, post, score) in [
            ("spcmt0000000001", "a", "spost0000000001", -5),
            ("spcmt0000000002", "b", "spost0000000001", 100),
            ("spcmt0000000003", "c", "spost0000000004", 7),
            ("spcmt0000000004", "d", "spost0000000004", -1),
            ("spcmt0000000005", "e", "spost0000000002", 42),
        ] {
            insert_record(
                &app,
                &comments,
                json!({"id": id, "text": text, "post": post, "score": score}),
            )
            .await;
        }

        // 1000 rows, each joined to 2-3 tags: 10 pages of 100 must cover every
        // record exactly once, with no duplicates and no omissions. Inserted
        // before the router takes ownership of the app.
        let bulk_tags = bulk.clone();
        let tag_ids = [
            "tagalpha0000001",
            "tagbeta00000002",
            "taggamma0000003",
            "tagdelta0000004",
            "tagepsil0000005",
        ];
        app.db()
            .with_write(move |conn| {
                for index in 0..1000usize {
                    let count = 2 + (index % 2);
                    let linked: Vec<Value> = (0..count)
                        .map(|offset| json!(tag_ids[(index + offset * 2) % 5]))
                        .collect();
                    let data = json!({
                        "id": format!("bp{index:013}"),
                        "title": format!("bulk {index}"),
                        "tags": linked,
                    });
                    let data = data.as_object().expect("bulk record object").clone();
                    let statement =
                        insert_statement(&bulk_tags, &data).expect("bulk insert statement");
                    let values = dbx_bind_values(&statement);
                    let sql = statement.sql;
                    conn.execute(&sql, params_from_iter(values.iter()))?;
                }
                Ok(())
            })
            .await
            .expect("insert bulk sort fixture");

        let router = crate::router(Arc::new(app));
        let base = "/api/collections/sort_probe_posts/records";

        // Orders captured from the Go v0.42.3 oracle over this exact fixture.
        let tag_kind_asc = vec![
            "spost0000000003",
            "spost0000000004",
            "spost0000000005",
            "spost0000000002",
            "spost0000000006",
            "spost0000000008",
            "spost0000000001",
            "spost0000000007",
        ];
        for (sort, expected) in [
            ("tags.kind,id", tag_kind_asc.clone()),
            (
                "-tags.kind,id",
                vec![
                    "spost0000000001",
                    "spost0000000007",
                    "spost0000000002",
                    "spost0000000006",
                    "spost0000000008",
                    "spost0000000004",
                    "spost0000000005",
                    "spost0000000003",
                ],
            ),
            (
                "tags.label,id",
                vec![
                    "spost0000000003",
                    "spost0000000004",
                    "spost0000000002",
                    "spost0000000008",
                    "spost0000000005",
                    "spost0000000006",
                    "spost0000000001",
                    "spost0000000007",
                ],
            ),
            (
                "-tags.label,id",
                vec![
                    "spost0000000001",
                    "spost0000000007",
                    "spost0000000006",
                    "spost0000000005",
                    "spost0000000002",
                    "spost0000000008",
                    "spost0000000004",
                    "spost0000000003",
                ],
            ),
            (
                "tags.weight,id",
                vec![
                    "spost0000000003",
                    "spost0000000004",
                    "spost0000000002",
                    "spost0000000008",
                    "spost0000000001",
                    "spost0000000007",
                    "spost0000000005",
                    "spost0000000006",
                ],
            ),
            (
                "-tags.weight,id",
                vec![
                    "spost0000000006",
                    "spost0000000005",
                    "spost0000000001",
                    "spost0000000007",
                    "spost0000000002",
                    "spost0000000008",
                    "spost0000000004",
                    "spost0000000003",
                ],
            ),
            (
                "tags.kind,-tags.label,id",
                vec![
                    "spost0000000003",
                    "spost0000000005",
                    "spost0000000004",
                    "spost0000000006",
                    "spost0000000002",
                    "spost0000000008",
                    "spost0000000001",
                    "spost0000000007",
                ],
            ),
            (
                "tags.kind,author.name,id",
                vec![
                    "spost0000000003",
                    "spost0000000005",
                    "spost0000000004",
                    "spost0000000008",
                    "spost0000000002",
                    "spost0000000006",
                    "spost0000000001",
                    "spost0000000007",
                ],
            ),
            (
                "reviewers.name,id",
                vec![
                    "spost0000000003",
                    "spost0000000006",
                    "spost0000000002",
                    "spost0000000007",
                    "spost0000000004",
                    "spost0000000008",
                    "spost0000000001",
                    "spost0000000005",
                ],
            ),
            (
                "-reviewers.name,id",
                vec![
                    "spost0000000001",
                    "spost0000000005",
                    "spost0000000004",
                    "spost0000000008",
                    "spost0000000002",
                    "spost0000000007",
                    "spost0000000003",
                    "spost0000000006",
                ],
            ),
            (
                "author.name,-author.rating,id",
                vec![
                    "spost0000000003",
                    "spost0000000008",
                    "spost0000000001",
                    "spost0000000005",
                    "spost0000000007",
                    "spost0000000002",
                    "spost0000000004",
                    "spost0000000006",
                ],
            ),
            // Multi-select sorts by the raw JSON text, like Go (no join).
            (
                "labels,id",
                vec![
                    "spost0000000007",
                    "spost0000000004",
                    "spost0000000006",
                    "spost0000000002",
                    "spost0000000005",
                    "spost0000000001",
                    "spost0000000003",
                    "spost0000000008",
                ],
            ),
            (
                "-labels,id",
                vec![
                    "spost0000000003",
                    "spost0000000008",
                    "spost0000000001",
                    "spost0000000005",
                    "spost0000000002",
                    "spost0000000006",
                    "spost0000000004",
                    "spost0000000007",
                ],
            ),
            (
                "-sort_probe_comments_via_post.score,id",
                vec![
                    "spost0000000002",
                    "spost0000000004",
                    "spost0000000001",
                    "spost0000000003",
                    "spost0000000005",
                    "spost0000000006",
                    "spost0000000007",
                    "spost0000000008",
                ],
            ),
            (
                "sort_probe_comments_via_post.score,id",
                vec![
                    "spost0000000003",
                    "spost0000000005",
                    "spost0000000006",
                    "spost0000000007",
                    "spost0000000008",
                    "spost0000000001",
                    "spost0000000004",
                    "spost0000000002",
                ],
            ),
            (
                "status,-sort_probe_comments_via_post.score,id",
                vec![
                    "spost0000000001",
                    "spost0000000003",
                    "spost0000000005",
                    "spost0000000007",
                    "spost0000000002",
                    "spost0000000004",
                    "spost0000000006",
                    "spost0000000008",
                ],
            ),
        ] {
            let uri = format!("{base}?perPage=100&sort={}", encode_query(sort));
            assert_eq!(list_ids(&router, &uri, None).await, expected, "{sort}");
        }

        // Go never repeats a base record on a joined sort, also when the join
        // would yield several rows for the same post.
        for page in 1..=3 {
            let uri = format!(
                "{base}?perPage=3&page={page}&sort={}",
                encode_query("tags.kind,id")
            );
            assert_eq!(
                list_ids(&router, &uri, None).await,
                tag_kind_asc[(page - 1) * 3..std::cmp::min(page * 3, tag_kind_asc.len())],
                "tags.kind,id page {page}"
            );
        }

        // Filter + sort: the filter itself must not duplicate or drop rows.
        for (filter, sort, expected) in [
            (
                r#"status = "draft""#,
                "tags.kind,id",
                vec![
                    "spost0000000003",
                    "spost0000000005",
                    "spost0000000001",
                    "spost0000000007",
                ],
            ),
            (
                r#"author.name != "Bob""#,
                "tags.kind,id",
                vec![
                    "spost0000000003",
                    "spost0000000005",
                    "spost0000000006",
                    "spost0000000008",
                    "spost0000000001",
                    "spost0000000007",
                ],
            ),
        ] {
            let uri = format!(
                "{base}?perPage=100&filter={}&sort={}",
                encode_query(filter),
                encode_query(sort)
            );
            assert_eq!(
                list_ids(&router, &uri, None).await,
                expected,
                "filter={filter} sort={sort}"
            );
            use tower::ServiceExt;
            let response = router
                .clone()
                .oneshot(http_request("GET", &uri, None, &[], None))
                .await
                .expect("filtered sort request");
            assert_eq!(response.status(), StatusCode::OK);
            let body = json_response(response).await;
            assert_eq!(
                body["totalItems"],
                json!(expected.len()),
                "filter={filter} sort={sort} totalItems"
            );
        }

        // Go orders by the kind of the first tag (`tags[0]`), then by id; the
        // first tag cycles k1, k2, k3, k1, k2 for `bp{index}`.
        let first_kind = |index: usize| match index % 5 {
            0 | 3 => 0u8,
            1 | 4 => 1,
            _ => 2,
        };
        let mut expected_bulk: Vec<(u8, usize, String)> = (0..1000)
            .map(|index| (first_kind(index), index, format!("bp{index:013}")))
            .collect();
        expected_bulk.sort();
        let expected_bulk: Vec<String> = expected_bulk.into_iter().map(|(_, _, id)| id).collect();

        let bulk_base = "/api/collections/sort_bulk_posts/records";
        let mut seen: Vec<String> = Vec::with_capacity(1000);
        for page in 1..=10 {
            let uri = format!(
                "{bulk_base}?perPage=100&page={page}&sort={}",
                encode_query("tags.kind,id")
            );
            let page_ids = list_ids(&router, &uri, None).await;
            assert_eq!(page_ids.len(), 100, "page {page} size");
            let unique: std::collections::HashSet<&String> = page_ids.iter().collect();
            assert_eq!(unique.len(), 100, "page {page} has duplicate ids");
            seen.extend(page_ids);

            if page == 1 {
                use tower::ServiceExt;
                let response = router
                    .clone()
                    .oneshot(http_request("GET", &uri, None, &[], None))
                    .await
                    .expect("bulk sort request");
                let body = json_response(response).await;
                assert_eq!(body["totalItems"], json!(1000));
                assert_eq!(body["totalPages"], json!(10));
            }
        }
        let unique: std::collections::HashSet<&String> = seen.iter().collect();
        assert_eq!(unique.len(), 1000, "union of pages repeats records");
        assert_eq!(seen, expected_bulk, "paged order differs from Go");
    }

    /// Fetches every page of a list query and returns the concatenated ids plus
    /// `totalItems`.
    async fn walk_all_pages(
        router: &axum::Router,
        base: &str,
        filter: &str,
        sort: &str,
        per_page: usize,
    ) -> (Vec<String>, i64) {
        use tower::ServiceExt;

        let mut ids = Vec::new();
        let mut page = 1usize;
        loop {
            let filter_param = if filter.is_empty() {
                String::new()
            } else {
                format!("&filter={}", encode_query(filter))
            };
            let uri = format!(
                "{base}?perPage={per_page}&page={page}&sort={}{filter_param}",
                encode_query(sort)
            );
            let response = router
                .clone()
                .oneshot(http_request("GET", &uri, None, &[], None))
                .await
                .expect("page request");
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
            let body = json_response(response).await;
            let items = body["items"].as_array().expect("items array");
            let total = body["totalItems"].as_i64().expect("totalItems");
            ids.extend(
                items
                    .iter()
                    .map(|item| item["id"].as_str().expect("record id").to_owned()),
            );
            if items.len() < per_page {
                return (ids, total);
            }
            page += 1;
            assert!(page < 1000, "pagination did not terminate: {uri}");
        }
    }

    /// A joined sort that does not name `id` must still have a deterministic
    /// total order: every page walk returns each base record exactly once and
    /// the same order for every page size.
    ///
    /// The fixture gives most base records several related tag rows so the
    /// `SELECT DISTINCT ... ORDER BY joined.column` representative key ties
    /// heavily; without the appended base `id` tiebreaker SQLite's row order
    /// would decide the tie and the page boundary could repeat or drop a
    /// record.
    #[tokio::test]
    async fn joined_sorts_without_explicit_id_paginate_every_record_once() {
        let app = test_app().await;
        let tie_tags = save_collection(&app, {
            let mut collection = base_collection(
                "tie_page_tags",
                vec![Field::text("label"), Field::number("weight")],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let tie_posts = save_collection(&app, {
            let mut collection = base_collection(
                "tie_page_posts",
                vec![
                    Field::text("title"),
                    Field::select("status", ["draft", "archived", "published"], 1),
                    Field::select("labels", ["red", "green", "blue"], 3),
                    Field::relation("tags", &tie_tags.id, 5),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        // A second collection with the same ids and bodies, filled in the
        // opposite order, proves the joined sort is independent of SQLite's
        // rowid/insertion order.
        let tie_posts_copy = save_collection(&app, {
            let mut collection = base_collection(
                "tie_page_posts_copy",
                vec![
                    Field::text("title"),
                    Field::select("status", ["draft", "archived", "published"], 1),
                    Field::select("labels", ["red", "green", "blue"], 3),
                    Field::relation("tags", &tie_tags.id, 5),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let tie_comments = save_collection(&app, {
            let mut collection = base_collection(
                "tie_page_comments",
                vec![
                    Field::text("text"),
                    Field::number("score"),
                    Field::relation("post", &tie_posts.id, 1),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;

        let tag_ids: Vec<String> = (1..=4).map(|index| format!("ttag{index:011}")).collect();
        for (index, (label, weight)) in [("alpha", 3), ("beta", 2), ("alpha", 1), ("gamma", 4)]
            .into_iter()
            .enumerate()
        {
            insert_record(
                &app,
                &tie_tags,
                json!({
                    "id": tag_ids[index],
                    "label": label,
                    "weight": weight,
                }),
            )
            .await;
        }

        const POSTS: usize = 45;
        let post_ids: Vec<String> = (0..POSTS)
            .map(|index| format!("tpost{index:010}"))
            .collect();
        let mut post_records: Vec<Value> = Vec::with_capacity(POSTS);
        for index in 0..POSTS {
            // Most posts carry several related rows; the sets repeat heavily so
            // the representative joined value ties across many base records.
            let tags: Vec<&str> = match index % 6 {
                0 => vec![],
                1 => vec![tag_ids[0].as_str(), tag_ids[1].as_str()],
                2 => vec![tag_ids[2].as_str()],
                3 => vec![
                    tag_ids[1].as_str(),
                    tag_ids[3].as_str(),
                    tag_ids[0].as_str(),
                ],
                4 => vec![tag_ids[0].as_str()],
                _ => vec![tag_ids[3].as_str(), tag_ids[2].as_str()],
            };
            let labels: Vec<&str> = match index % 4 {
                0 => vec!["red"],
                1 => vec!["green", "blue"],
                2 => vec![],
                _ => vec!["blue", "red"],
            };
            let status = ["draft", "archived", "published"][index % 3];
            post_records.push(json!({
                "id": post_ids[index],
                "title": format!("post {index:02}"),
                "status": status,
                "labels": labels,
                "tags": tags,
            }));
        }
        for record in &post_records {
            insert_record(&app, &tie_posts, record.clone()).await;
        }
        for record in post_records.iter().rev() {
            insert_record(&app, &tie_posts_copy, record.clone()).await;
        }

        // Back-relation rows with repeated scores: the per-base representative
        // score ties as well.
        for index in 0..12usize {
            let score = [7, 7, -1, 0, 0, 3][index % 6];
            insert_record(
                &app,
                &tie_comments,
                json!({
                    "id": format!("tcmt{index:011}"),
                    "text": format!("comment {index}"),
                    "score": score,
                    "post": post_ids[(index * 7) % POSTS],
                }),
            )
            .await;
        }

        let router = crate::router(Arc::new(app));
        let base = "/api/collections/tie_page_posts/records";
        for (filter, sort) in [
            ("", "tags.label"),
            ("", "-tags.label"),
            ("", "tie_page_comments_via_post.score"),
            ("", "-tie_page_comments_via_post.score"),
            ("", "status,-tags.label"),
            ("", "labels,title"),
            // Filter and sort share the multi relation, which is the P1.1
            // page-boundary case.
            (r#"tags.label ?= "alpha""#, "tags.label"),
        ] {
            let (reference, total) = walk_all_pages(&router, base, filter, sort, 100).await;
            assert_eq!(reference.len() as i64, total, "{filter} | {sort}");
            let unique: std::collections::HashSet<&String> = reference.iter().collect();
            assert_eq!(unique.len() as i64, total, "{filter} | {sort}");
            if filter.is_empty() {
                assert_eq!(total, POSTS as i64, "{sort} totalItems");
            }
            for per_page in [1usize, 2, 7, 100] {
                let (paged, paged_total) =
                    walk_all_pages(&router, base, filter, sort, per_page).await;
                assert_eq!(paged_total, total, "{filter} | {sort} perPage={per_page}");
                let unique: std::collections::HashSet<&String> = paged.iter().collect();
                assert_eq!(
                    unique.len() as i64,
                    total,
                    "{filter} | {sort} perPage={per_page} repeats/drops a record"
                );
                assert_eq!(
                    paged, reference,
                    "{filter} | {sort} perPage={per_page} page order is not stable"
                );
            }
            // The same page fetched twice must be byte-order stable.
            let (first, _) = walk_all_pages(&router, base, filter, sort, 7).await;
            let (again, _) = walk_all_pages(&router, base, filter, sort, 7).await;
            assert_eq!(first, again, "{filter} | {sort} is not stable");
        }

        // The same logical data inserted in the opposite order must produce
        // the same order. Without the base-`id` tiebreaker SQLite fell back to
        // the rowid (insertion) order for equal representative keys, so the two
        // collections disagreed.
        let copy_base = "/api/collections/tie_page_posts_copy/records";
        for sort in ["tags.label", "-tags.label", "labels,title"] {
            let (original, original_total) = walk_all_pages(&router, base, "", sort, 100).await;
            let (copy, copy_total) = walk_all_pages(&router, copy_base, "", sort, 100).await;
            assert_eq!(original_total, POSTS as i64, "{sort}");
            assert_eq!(copy_total, original_total, "{sort}");
            assert_eq!(original, copy, "{sort} depends on the insertion order");
        }

        // The appended tiebreaker must not disturb the client's own first key
        // or its direction.
        use tower::ServiceExt;
        for (sort, descending) in [("status,tags.label", false), ("-status,tags.label", true)] {
            let uri = format!("{base}?perPage=100&sort={}", encode_query(sort));
            let response = router
                .clone()
                .oneshot(http_request("GET", &uri, None, &[], None))
                .await
                .expect("status sort request");
            assert_eq!(response.status(), StatusCode::OK);
            let body = json_response(response).await;
            let statuses: Vec<&str> = body["items"]
                .as_array()
                .expect("items")
                .iter()
                .map(|item| item["status"].as_str().expect("status"))
                .collect();
            assert_eq!(statuses.len(), POSTS, "{sort}");
            let monotonic = statuses.windows(2).all(|pair| {
                if descending {
                    pair[0] >= pair[1]
                } else {
                    pair[0] <= pair[1]
                }
            });
            assert!(monotonic, "{sort} must preserve the user direction");
        }
    }

    #[tokio::test]
    async fn client_filter_and_sort_parse_errors_use_generic_envelope() {
        use tower::ServiceExt;

        let app = test_app().await;
        let notes = save_collection(&app, {
            let mut collection = base_collection("client_errors", vec![Field::text("title")]);
            collection.list_rule = Some(String::new());
            collection
        })
        .await;
        insert_record(
            &app,
            &notes,
            json!({"id": "clienterr000001", "title": "one"}),
        )
        .await;
        let superuser = superuser_token(&app, "client_su_000001").await;

        let router = crate::router(Arc::new(app));
        let base = "/api/collections/client_errors/records";

        // Go wraps every client filter/sort failure with
        // `BadRequestError("", err)`: the parser detail is never exposed and
        // the data is always `{}`. This covers syntax errors, unknown fields,
        // non-PocketBase macros and macro modifiers, for guests, users and
        // superusers alike.
        for query in [
            "filter=title%20%3D",
            "filter=unknown%20%3D%201",
            "filter=%40today%20%3D%201",
            "filter=%40week%20%3D%201",
            "filter=%40now%3Aupper%20%3D%20%27X%27",
            "filter=%40yesterday%3Alower%20%3D%20%27X%27",
            "sort=unknown",
            "sort=%2C",
            "sort=-",
            "sort=%40now",
            "sort=title%20desc",
        ] {
            let uri = format!("{base}?{query}");
            for authorization in [None, Some(superuser.as_str())] {
                let response = router
                    .clone()
                    .oneshot(http_request("GET", &uri, authorization, &[], None))
                    .await
                    .expect("invalid client filter/sort request");
                assert_eq!(
                    response.status(),
                    StatusCode::BAD_REQUEST,
                    "{uri} authorization={authorization:?}"
                );
                assert_eq!(
                    json_response(response).await,
                    json!({
                        "status": 400,
                        "message": GENERIC_BAD_REQUEST,
                        "data": {},
                    }),
                    "{uri} authorization={authorization:?}"
                );
            }
        }

        // Valid sorts keep working, including Go's `@random`/`@rowid` keys and
        // an empty `sort=` param (Go skips it).
        for sort in [
            "sort=title",
            "sort=-title",
            "sort=title%2C-id",
            "sort=%2Btitle",
            "sort=%40random",
            "sort=-%40rowid",
            "sort=",
        ] {
            let uri = format!("{base}?{sort}");
            let response = router
                .clone()
                .oneshot(http_request("GET", &uri, Some(&superuser), &[], None))
                .await
                .expect("valid sort request");
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
        }
    }

    /// Raw `details` captured from the Go oracle: client filter/sort failures
    /// and failed row lookups are logged verbatim even though the response
    /// envelope stays generic.
    #[tokio::test]
    async fn client_filter_sort_and_missing_row_log_go_raw_details() {
        let app = test_app().await;
        let superuser = superuser_token(&app, "raw_detail_su_01").await;
        let router = crate::router(Arc::new(app));
        let records = "/api/collections/_superusers/records";

        for (method, uri, status, expected) in [
            (
                "GET",
                format!("{records}?filter=nope%3D1"),
                StatusCode::BAD_REQUEST,
                json!("invalid left operand \"nope\" - unknown field \"nope\""),
            ),
            (
                "GET",
                format!("{records}?filter=level%3E%3D"),
                StatusCode::BAD_REQUEST,
                json!("invalid or incomplete filter expression"),
            ),
            (
                "GET",
                format!("{records}?filter=%40nope%3D1"),
                StatusCode::BAD_REQUEST,
                json!("invalid left operand \"@nope\" - failed to resolve field \"@nope\""),
            ),
            (
                "GET",
                format!("{records}?sort=nope"),
                StatusCode::BAD_REQUEST,
                json!("invalid sort field \"nope\""),
            ),
            (
                "GET",
                format!("{records}?sort=%2C"),
                StatusCode::BAD_REQUEST,
                json!("invalid sort field \"\""),
            ),
            (
                "GET",
                format!("{records}/nope123"),
                StatusCode::NOT_FOUND,
                json!("sql: no rows in result set"),
            ),
            (
                "GET",
                "/api/collections/nope/records".to_owned(),
                StatusCode::NOT_FOUND,
                json!("sql: no rows in result set"),
            ),
        ] {
            let (actual, body, details) = send_with_details(
                &router,
                http_request(method, &uri, Some(&superuser), &[], None),
            )
            .await;
            assert_eq!(actual, status, "{method} {uri}: {body}");
            assert_eq!(details, expected, "{method} {uri}");
        }
    }

    /// Go's password field keeps the raw `validation.Error` text in the log:
    /// `"Must be at least 8 character(s)"` (capitalized, no period), while the
    /// API envelope is sentenized.
    #[tokio::test]
    async fn short_password_logs_go_raw_casing() {
        let app = test_app().await;
        let id = "shortpwsu000001";
        let superuser = superuser_token(&app, id).await;
        let router = crate::router(Arc::new(app));

        let (status, body, details) = send_with_details(
            &router,
            http_request(
                "PATCH",
                &format!("/api/collections/_superusers/records/{id}"),
                Some(&superuser),
                &[],
                Some(json!({"password": "short", "passwordConfirm": "short"})),
            ),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["message"], "Failed to update record.");
        assert_eq!(
            body["data"]["password"]["message"], "Must be at least 8 character(s).",
            "{body}"
        );
        assert_eq!(
            details,
            json!({"password": "Must be at least 8 character(s)"})
        );
    }

    #[tokio::test]
    async fn creating_a_superuser_deletes_the_installer_placeholder() {
        let app = Arc::new(test_app().await);
        let superuser = superuser_token(&app, "installer_cleanup_su").await;
        app.db()
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO `_superusers`
                        (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                     VALUES ('installer_test_01', '', 'installer_token_key', ?1, 0, 1,
                             '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                    [ferrobase_core::DEFAULT_INSTALLER_EMAIL],
                )?;
                Ok(())
            })
            .await
            .expect("seed installer");
        let router = crate::router::router(Arc::clone(&app));

        let (status, body) = send(
            &router,
            http_request(
                "POST",
                "/api/collections/_superusers/records",
                Some(&superuser),
                &[],
                Some(json!({
                    "email": "new-owner@example.com",
                    "password": "pass12345",
                    "passwordConfirm": "pass12345",
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (installer_count, real_count): (i64, i64) = app
            .db()
            .with_conn(|conn| {
                Ok((
                    conn.query_row(
                        "SELECT COUNT(*) FROM `_superusers` WHERE email = ?1",
                        [ferrobase_core::DEFAULT_INSTALLER_EMAIL],
                        |row| row.get(0),
                    )?,
                    conn.query_row(
                        "SELECT COUNT(*) FROM `_superusers` WHERE email != ?1",
                        [ferrobase_core::DEFAULT_INSTALLER_EMAIL],
                        |row| row.get(0),
                    )?,
                ))
            })
            .await
            .expect("count superusers");
        assert_eq!(installer_count, 0, "installer must be deleted");
        assert_eq!(real_count, 2, "seeded + created superuser");
    }

    #[tokio::test]
    async fn time_macros_filter_records_and_rules_use_go_utc_semantics() {
        use tower::ServiceExt;

        let app = test_app().await;
        let now = now_timestamp();
        let notes = save_collection(&app, {
            let mut collection = base_collection(
                "time_notes_api",
                vec![Field::text("title"), Field::date("when")],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        for (id, title, when) in [
            ("timepast0000001", "past", "2000-06-15 12:00:00.000Z"),
            ("timetoday000001", "today", now.as_str()),
            ("timefuture00001", "future", "2999-01-01 00:00:00.000Z"),
        ] {
            insert_record(
                &app,
                &notes,
                json!({"id": id, "title": title, "when": when}),
            )
            .await;
        }

        // The same macros are resolved inside collection rules.
        let rules = save_collection(&app, {
            let mut collection = base_collection(
                "time_rules_api",
                vec![Field::text("title"), Field::date("when")],
            );
            collection.list_rule = Some("when < @tomorrow".to_owned());
            collection
        })
        .await;
        insert_record(
            &app,
            &rules,
            json!({"id": "timepast0000002", "title": "past", "when": "2000-06-15 12:00:00.000Z"}),
        )
        .await;
        insert_record(
            &app,
            &rules,
            json!({"id": "timefuture00002", "title": "future", "when": "2999-01-01 00:00:00.000Z"}),
        )
        .await;

        let router = crate::router(Arc::new(app));
        let base = "/api/collections/time_notes_api/records";

        let all = vec!["future".to_owned(), "past".to_owned(), "today".to_owned()];
        for (filter, expected) in [
            (
                "when >= @todayStart && when <= @todayEnd",
                vec!["today".to_owned()],
            ),
            ("when < @todayStart", vec!["past".to_owned()]),
            ("when > @todayEnd", vec!["future".to_owned()]),
            (
                "when >= @monthStart && when <= @monthEnd",
                vec!["today".to_owned()],
            ),
            (
                "when >= @yearStart && when <= @yearEnd",
                vec!["today".to_owned()],
            ),
            ("when < @yesterday", vec!["past".to_owned()]),
            (
                "when < @tomorrow",
                vec!["past".to_owned(), "today".to_owned()],
            ),
            (
                "@year >= 2000 && @month >= 1 && @month <= 12 && @day >= 1 \
                 && @day <= 31 && @hour >= 0 && @hour <= 23 && @minute >= 0 \
                 && @minute <= 59 && @second >= 0 && @second <= 59 \
                 && @weekday >= 0 && @weekday <= 6",
                all.clone(),
            ),
            ("@now > @yesterday && @now < @tomorrow", all.clone()),
            (
                "@todayStart < @todayEnd && @monthStart < @monthEnd \
                 && @yearStart < @yearEnd",
                all.clone(),
            ),
        ] {
            let uri = format!("{base}?perPage=10&filter={}", encode_query(filter));
            assert_eq!(list_titles(&router, &uri).await, expected, "{filter}");
        }

        // Collection rules resolve the macros too (guests included).
        let rule_uri = format!(
            "/api/collections/time_rules_api/records?filter={}",
            encode_query("title != ''")
        );
        assert_eq!(
            list_titles(&router, &rule_uri).await,
            vec!["past".to_owned()]
        );

        // An invalid time macro in a client filter is the generic 400.
        let invalid = format!("{base}?filter={}", encode_query("@today = 1"));
        let response = router
            .oneshot(http_request("GET", &invalid, None, &[], None))
            .await
            .expect("invalid macro request");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            json_response(response).await,
            json!({
                "status": 400,
                "message": GENERIC_BAD_REQUEST,
                "data": {},
            })
        );
    }

    #[tokio::test]
    async fn update_rule_resolves_request_body_relation_fields() {
        use tower::ServiceExt;

        let app = test_app().await;
        let authors = save_collection(&app, {
            let mut collection = base_collection("body_rel_authors", vec![Field::text("name")]);
            collection.list_rule = Some(String::new());
            collection
        })
        .await;
        let alice = insert_record(
            &app,
            &authors,
            json!({"id": "bodyalice000001", "name": "Alice"}),
        )
        .await;
        let bob = insert_record(
            &app,
            &authors,
            json!({"id": "bodybob00000001", "name": "Bob"}),
        )
        .await;
        let posts = save_collection(&app, {
            let mut collection = base_collection(
                "body_rel_posts",
                vec![
                    Field::text("title"),
                    Field::relation("author", &authors.id, 1),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            // Go joins the submitted relation id and checks the related
            // record's field (`processRequestBodyRelationField`).
            collection.update_rule = Some("@request.body.author.name = 'Alice'".to_owned());
            collection
        })
        .await;
        let alice_id = alice["id"].as_str().expect("alice id").to_owned();
        let bob_id = bob["id"].as_str().expect("bob id").to_owned();
        insert_record(
            &app,
            &posts,
            json!({"id": "bodyrelpost0001", "title": "doc", "author": alice_id}),
        )
        .await;

        let router = crate::router(Arc::new(app));
        let uri = "/api/collections/body_rel_posts/records/bodyrelpost0001";

        // Alice satisfies the rule through the joined relation.
        let response = router
            .clone()
            .oneshot(http_request(
                "PATCH",
                uri,
                None,
                &[],
                Some(json!({"author": alice_id})),
            ))
            .await
            .expect("alice relation update");
        let status = response.status();
        let body = json_response(response).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");

        // Bob does not (the rule sees his name, not his id).
        let response = router
            .clone()
            .oneshot(http_request(
                "PATCH",
                uri,
                None,
                &[],
                Some(json!({"author": bob_id})),
            ))
            .await
            .expect("bob relation update");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        // A missing relation value resolves to NULL, so the rule is false.
        let response = router
            .oneshot(http_request(
                "PATCH",
                uri,
                None,
                &[],
                Some(json!({"title": "renamed"})),
            ))
            .await
            .expect("missing relation update");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn create_rule_denies_guests_and_users_without_inserting() {
        use tower::ServiceExt;

        let app = test_app().await;
        let members = save_collection(&app, {
            let mut collection = Collection::new_auth("create_members");
            collection.add_field(Field::text("name"));
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection.create_rule = Some(String::new());
            collection
        })
        .await;
        let member_token = seed_auth_record(
            &app,
            &members,
            "create_member_01",
            "create_member@example.com",
            false,
        )
        .await;
        save_collection(&app, {
            let mut collection = base_collection("create_gate", vec![Field::text("title")]);
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection.create_rule = Some("title = 'allowed'".to_owned());
            collection
        })
        .await;
        let super_token = superuser_token(&app, "create_su_01").await;

        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let uri = "/api/collections/create_gate/records";
        let denied = json!({
            "status": 400,
            "message": "Failed to create record.",
            "data": {},
        });

        // Go's `recordCreate` evaluates the rule for guests and regular users
        // alike and reports a plain 400 (the row is never inserted).
        for authorization in [None, Some(member_token.as_str())] {
            let response = router
                .clone()
                .oneshot(http_request(
                    "POST",
                    uri,
                    authorization,
                    &[],
                    Some(json!({"title": "blocked"})),
                ))
                .await
                .expect("denied create request");
            let status = response.status();
            let body = json_response(response).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "authorization {authorization:?}"
            );
            assert_eq!(body, denied, "authorization {authorization:?}");
        }
        assert_eq!(
            count_rows(&app, "create_gate").await,
            0,
            "a denied create must not insert a row"
        );

        // The same rule allows a matching record.
        let (status, body) = send(
            &router,
            http_request("POST", uri, None, &[], Some(json!({"title": "allowed"}))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["title"], "allowed");
        assert_eq!(count_rows(&app, "create_gate").await, 1);

        // Superusers bypass the create rule entirely.
        let (status, body) = send(
            &router,
            http_request(
                "POST",
                uri,
                Some(&super_token),
                &[],
                Some(json!({"title": "blocked"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["title"], "blocked");
        assert_eq!(count_rows(&app, "create_gate").await, 2);
    }

    #[tokio::test]
    async fn create_rule_binds_request_macros_and_empty_or_nil_rules_match_go() {
        let app = test_app().await;
        save_collection(&app, {
            let mut collection = base_collection("create_macro", vec![Field::text("title")]);
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection.create_rule = Some(
                "@request.method = 'POST' && @request.context = 'default' \
                 && @request.body.title = 'draft' && @request.headers.x_token = 'let-me-in'"
                    .to_owned(),
            );
            collection
        })
        .await;
        let mut members = Collection::new_auth("create_macro_users");
        members.add_field(Field::text("name"));
        members.list_rule = Some(String::new());
        members.view_rule = Some(String::new());
        members.create_rule = Some(String::new());
        let members = save_collection(&app, members).await;
        let member_token = seed_auth_record(
            &app,
            &members,
            "create_macro_user",
            "create_macro@example.com",
            false,
        )
        .await;
        save_collection(&app, {
            let mut collection = base_collection("create_auth_gate", vec![Field::text("title")]);
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection.create_rule = Some("@request.auth.id = 'create_macro_user'".to_owned());
            collection
        })
        .await;
        // An empty create rule means public, a nil rule means superusers only.
        save_collection(&app, {
            let mut collection = base_collection("create_public", vec![Field::text("title")]);
            collection.create_rule = Some(String::new());
            collection
        })
        .await;
        save_collection(&app, {
            let mut collection = base_collection("create_private", vec![Field::text("title")]);
            collection.create_rule = None;
            collection
        })
        .await;
        let super_token = superuser_token(&app, "create_macro_su").await;

        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let uri = "/api/collections/create_macro/records";
        let denied = json!({
            "status": 400,
            "message": "Failed to create record.",
            "data": {},
        });

        // Body, header, method and context macros all bind to the request.
        let (status, body) = send(
            &router,
            http_request(
                "POST",
                uri,
                None,
                &[("X-Token", "let-me-in")],
                Some(json!({"title": "draft"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");

        let (status, body) = send(
            &router,
            http_request("POST", uri, None, &[], Some(json!({"title": "draft"}))),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(body, denied);

        let (status, body) = send(
            &router,
            http_request(
                "POST",
                uri,
                None,
                &[("X-Token", "let-me-in")],
                Some(json!({"title": "other"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(body, denied);
        assert_eq!(count_rows(&app, "create_macro").await, 1);

        // `@request.auth.*` binds the authenticated record: users pass, guests
        // are denied (Go evaluates the rule for both, never a blanket 403).
        let auth_uri = "/api/collections/create_auth_gate/records";
        let (status, body) = send(
            &router,
            http_request(
                "POST",
                auth_uri,
                Some(&member_token),
                &[],
                Some(json!({"title": "user"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let (status, body) = send(
            &router,
            http_request("POST", auth_uri, None, &[], Some(json!({"title": "guest"}))),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(body, denied);

        // Empty rule: public for guests.
        let (status, body) = send(
            &router,
            http_request(
                "POST",
                "/api/collections/create_public/records",
                None,
                &[],
                Some(json!({"title": "public"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["title"], "public");

        // Nil rule: superusers only (Go's `Only superusers ...` 403).
        let (status, body) = send(
            &router,
            http_request(
                "POST",
                "/api/collections/create_private/records",
                None,
                &[],
                Some(json!({"title": "private"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body:?}");
        assert_eq!(
            body,
            json!({
                "status": 403,
                "message": "Only superusers can perform this action.",
                "data": {},
            })
        );
        let (status, body) = send(
            &router,
            http_request(
                "POST",
                "/api/collections/create_private/records",
                Some(&super_token),
                &[],
                Some(json!({"title": "private"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
    }

    #[tokio::test]
    async fn client_filter_rejects_joined_collection_without_list_rule() {
        use tower::ServiceExt;

        let app = test_app().await;
        // The authors collection is restricted to superusers (`listRule` nil).
        let authors = save_collection(&app, {
            let mut collection = base_collection("join_authors", vec![Field::text("name")]);
            collection.list_rule = None;
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let posts = save_collection(&app, {
            let mut collection = base_collection(
                "join_posts",
                vec![
                    Field::text("title"),
                    Field::relation("author", &authors.id, 1),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        insert_record(
            &app,
            &authors,
            json!({"id": "join_author_01", "name": "Alice"}),
        )
        .await;
        insert_record(
            &app,
            &posts,
            json!({"id": "join_post_01", "title": "One", "author": "join_author_01"}),
        )
        .await;
        let super_token = superuser_token(&app, "join_su_01").await;

        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let uri = "/api/collections/join_posts/records?filter=author.name%20%3D%20%22Alice%22";
        let generic_denied = json!({
            "status": 400,
            "message": GENERIC_BAD_REQUEST,
            "data": {},
        });

        // A client filter may not join a collection without a list rule.
        let response = router
            .clone()
            .oneshot(http_request("GET", uri, None, &[], None))
            .await
            .expect("joined list filter request");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(json_response(response).await, generic_denied);

        // Superusers keep full access to the same filter.
        let response = router
            .clone()
            .oneshot(http_request("GET", uri, Some(&super_token), &[], None))
            .await
            .expect("superuser joined filter request");
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_response(response).await;
        assert_eq!(body["totalItems"], 1, "{body:?}");

        // Collection rules are not subject to the client-filter gate: a list
        // rule may traverse the restricted collection (hidden fields allowed).
        let mut updated = (*app.collection("join_posts").expect("join_posts")).clone();
        let old = updated.clone();
        updated.list_rule = Some("author.name = 'Alice'".to_owned());
        app.save_collection(&mut updated, Some(&old))
            .await
            .expect("save rule");
        let response = router
            .clone()
            .oneshot(http_request(
                "GET",
                "/api/collections/join_posts/records",
                None,
                &[],
                None,
            ))
            .await
            .expect("rule list request");
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_response(response).await;
        assert_eq!(body["totalItems"], 1, "{body:?}");

        // Once the joined collection defines a list rule, the same client
        // filter is allowed.
        let mut updated = (*app.collection("join_authors").expect("join_authors")).clone();
        let old = updated.clone();
        updated.list_rule = Some(String::new());
        app.save_collection(&mut updated, Some(&old))
            .await
            .expect("save joined list rule");
        let response = router
            .oneshot(http_request("GET", uri, None, &[], None))
            .await
            .expect("allowed joined filter request");
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_response(response).await;
        assert_eq!(body["totalItems"], 1, "{body:?}");
        assert_eq!(body["items"][0]["id"], "join_post_01", "{body:?}");
    }

    // -----------------------------------------------------------------------
    // Upload body compatibility: urlencoded bodies, zero-byte uploads,
    // dangling filenames, per-field upload errors and discarded-upload cleanup.
    // -----------------------------------------------------------------------

    fn urlencoded_request(
        method: &str,
        uri: &str,
        body: &str,
        authorization: Option<&str>,
    ) -> axum::http::Request<axum::body::Body> {
        let mut builder = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header(
                axum::http::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            );
        if let Some(token) = authorization {
            builder = builder.header(axum::http::header::AUTHORIZATION, token);
        }
        builder
            .body(axum::body::Body::from(body.to_owned()))
            .expect("urlencoded request")
    }

    /// Fields shared by the upload compatibility tests.
    fn upload_compat_fields() -> Vec<Field> {
        vec![
            Field::text("title"),
            Field::number("count"),
            Field::bool("flag"),
            Field::select("tags", ["a", "b", "c"], 3),
            Field::file("doc", 0)
                .with_option("maxSelect", json!(1))
                .with_option("mimeTypes", json!(["image/png", "image/jpeg"])),
            Field::file("gallery", 0).with_option("maxSelect", json!(3)),
            Field::file("any", 0).with_option("maxSelect", json!(1)),
        ]
    }

    /// A base collection with the file fields used by the upload tests.
    async fn upload_compat_collection(app: &App, name: &str) -> Collection {
        save_collection(app, {
            let mut collection = base_collection(name, upload_compat_fields());
            collection.create_rule = Some(String::new());
            collection.update_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await
    }

    #[tokio::test]
    async fn urlencoded_record_create_and_update_match_go_binding() {
        let app = test_app().await;
        let collection = upload_compat_collection(&app, "form_records").await;
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));

        // Go's `Request.ParseForm` path: repeated keys become arrays and
        // numeric/bool values are coerced by the field.
        let (status, record) = send(
            &router,
            urlencoded_request(
                "POST",
                "/api/collections/form_records/records",
                "title=form+create&count=42&flag=true&tags=a&tags=b",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{record:?}");
        assert_eq!(record["title"], "form create");
        assert_eq!(record["count"], 42);
        assert_eq!(record["flag"], true);
        assert_eq!(record["tags"], json!(["a", "b"]));
        let record_id = record["id"].as_str().expect("record id").to_owned();

        // Go's documented html-form update path, including the `field-`
        // removal modifier.
        let (status, updated) = send(
            &router,
            urlencoded_request(
                "PATCH",
                &format!("/api/collections/form_records/records/{record_id}"),
                "title=patched&count-=2",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated:?}");
        assert_eq!(updated["title"], "patched");
        assert_eq!(updated["count"], 40);

        // `@jsonPayload` is applied after the plain form fields, like Go's
        // `UnmarshalRequestData`.
        let (status, payload_record) = send(
            &router,
            urlencoded_request(
                "POST",
                "/api/collections/form_records/records",
                "@jsonPayload=%7B%22title%22%3A%22payload%22%7D&title=ignored",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{payload_record:?}");
        assert_eq!(payload_record["title"], "payload");

        // A JSON body keeps working.
        let (status, json_record) = send(
            &router,
            json_request(
                "POST",
                "/api/collections/form_records/records",
                json!({"title": "json"}),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json_record:?}");
        assert_eq!(json_record["title"], "json");

        // Genuinely malformed bodies still use Go's formatting error.
        let (status, error) = send(
            &router,
            urlencoded_request(
                "POST",
                "/api/collections/form_records/records",
                "@jsonPayload=not-json",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            error["message"],
            "Failed to load the submitted data due to invalid formatting."
        );

        let _ = collection;
    }

    #[tokio::test]
    async fn urlencoded_auth_with_password_login() {
        let app = test_app().await;
        let mut collection = Collection::new_auth("form_members");
        collection.options = {
            let mut options = collection.options.as_auth().expect("auth options").clone();
            options.password_auth.enabled = true;
            options.password_auth.identity_fields = vec!["email".to_owned()];
            ferrobase_schema::CollectionOptions::Auth(options.clone())
        };
        let collection = save_collection(&app, collection).await;
        let password = "password123";
        let hash = ferrobase_auth::password::hash_password(password).expect("hash password");
        seed_auth_record_full(
            &app,
            &collection,
            "form_member_01",
            "u1@example.com",
            false,
            json!({"password": hash, "passwordConfirm": hash}),
        )
        .await;
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));

        let (status, body) = send(
            &router,
            urlencoded_request(
                "POST",
                "/api/collections/form_members/auth-with-password",
                "identity=u1%40example.com&password=password123",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["record"]["email"], "u1@example.com");
        assert!(
            body["token"]
                .as_str()
                .is_some_and(|token| !token.is_empty())
        );

        // Wrong credentials still fail with the regular envelope.
        let (status, error) = send(
            &router,
            urlencoded_request(
                "POST",
                "/api/collections/form_members/auth-with-password",
                "identity=u1%40example.com&password=wrong",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error:?}");

        // JSON login remains supported.
        let (status, body) = send(
            &router,
            json_request(
                "POST",
                "/api/collections/form_members/auth-with-password",
                json!({"identity": "u1@example.com", "password": "password123"}),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
    }

    #[tokio::test]
    async fn zero_byte_uploads_are_stored_and_served_like_pocketbase() {
        let app = test_app().await;
        let collection = upload_compat_collection(&app, "zero_files").await;
        let collection_id = collection.id.clone();
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));

        let (status, record) = send(
            &router,
            multipart_request(
                "POST",
                "/api/collections/zero_files/records",
                &[("title", "empty")],
                &[("any", "empty.bin", b"")],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{record:?}");
        let record_id = record["id"].as_str().expect("record id").to_owned();
        let name = record["any"].as_str().expect("file name").to_owned();
        assert!(name.starts_with("empty_"));
        assert!(name.ends_with(".bin"), "{name}");

        let storage = app.async_storage().expect("storage");
        let attributes = storage
            .attributes(collection_id.clone(), record_id.clone(), name.clone())
            .await
            .expect("attributes");
        assert_eq!(attributes.size, 0);
        // Go's `mimetype` reports an empty blob as plain text/plain.
        assert_eq!(attributes.content_type, "text/plain");
        let data = storage
            .read(collection_id.clone(), record_id.clone(), name.clone())
            .await
            .expect("read");
        assert!(data.data.is_empty());

        use tower::ServiceExt;
        let response = router
            .clone()
            .oneshot(get_request(
                format!("/api/files/zero_files/{record_id}/{name}"),
                None,
            ))
            .await
            .expect("file request");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(axum::http::header::CONTENT_TYPE),
            Some(&axum::http::HeaderValue::from_static("text/plain"))
        );
        assert_eq!(
            response.headers().get(axum::http::header::CONTENT_LENGTH),
            Some(&axum::http::HeaderValue::from_static("0"))
        );
    }

    /// `true` for a PocketBase random suffix (`[a-z0-9]{10}`).
    fn is_rand_suffix(value: &str) -> bool {
        value.len() == 10
            && value
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    }

    #[tokio::test]
    async fn multipart_filename_sanitizing_matches_pocketbase() {
        let app = test_app().await;
        let collection = upload_compat_collection(&app, "path_files").await;
        let collection_id = collection.id.clone();
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let storage = app.async_storage().expect("storage");

        // Go's `mime/multipart.Part.FileName()` applies `filepath.Base` before
        // `normalizeName`, so the traversal prefix is stripped and the stem is
        // `evil` (not the Rust `.evil.png` double extension).
        let cases: [(&str, &str); 4] = [
            ("../../evil.png", "traversal"),
            ("a.b.c", "double"),
            (".hidden", "dotfile"),
            ("测试.png", "unicode"),
        ];

        for (original, title) in cases {
            let (status, record) = send(
                &router,
                multipart_request(
                    "POST",
                    "/api/collections/path_files/records",
                    &[("title", title)],
                    &[("doc", original, PNG_1X1)],
                    None,
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{original:?}: {record:?}");
            let record_id = record["id"].as_str().expect("record id").to_owned();
            let name = record["doc"].as_str().expect("file name").to_owned();
            assert!(!name.contains('/'), "{original:?} -> {name:?}");
            assert!(!name.contains(".."), "{original:?} -> {name:?}");

            match original {
                "../../evil.png" => {
                    let rand = name
                        .strip_suffix(".png")
                        .and_then(|stem| stem.strip_prefix("evil_"))
                        .unwrap_or_else(|| panic!("unexpected name {name:?}"));
                    assert!(is_rand_suffix(rand), "{name:?}");
                }
                "a.b.c" => {
                    let stem = name.strip_suffix(".b.c").expect("double extension");
                    assert_eq!(stem.len(), 22, "{name:?}");
                    assert!(stem.starts_with('a'), "{name:?}");
                    assert_eq!(stem.as_bytes().get(11), Some(&b'_'), "{name:?}");
                    assert!(is_rand_suffix(&stem[1..11]), "{name:?}");
                    assert!(is_rand_suffix(&stem[12..]), "{name:?}");
                }
                ".hidden" => {
                    let stem = name.strip_suffix(".hidden").expect("dotfile extension");
                    let parts: Vec<&str> = stem.split('_').collect();
                    assert_eq!(parts.len(), 2, "{name:?}");
                    assert!(parts.iter().all(|part| is_rand_suffix(part)), "{name:?}");
                }
                "测试.png" => {
                    let stem = name.strip_suffix(".png").expect("png extension");
                    let parts: Vec<&str> = stem.split('_').collect();
                    assert_eq!(parts.len(), 2, "{name:?}");
                    assert!(parts.iter().all(|part| is_rand_suffix(part)), "{name:?}");
                }
                _ => unreachable!(),
            }

            // The `.attrs` sidecar keeps the *basenamed* original filename,
            // exactly like Go (`File.OriginalName` comes from the multipart
            // header after `filepath.Base`).
            let attributes = storage
                .attributes(collection_id.clone(), record_id.clone(), name.clone())
                .await
                .expect("attributes");
            let expected_original = ferrobase_files::name::filepath_base(original);
            assert_eq!(
                attributes.original_name.as_deref(),
                Some(expected_original),
                "{original:?}"
            );
        }
    }

    #[tokio::test]
    async fn ghost_file_names_are_rejected_on_create_and_update() {
        let app = test_app().await;
        let _collection = upload_compat_collection(&app, "ghost_files").await;
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));

        let (status, error) = send(
            &router,
            json_request(
                "POST",
                "/api/collections/ghost_files/records",
                json!({"title": "g", "gallery": ["ghost.png"]}),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["data"]["gallery"]["code"], "validation_invalid_file");
        assert_eq!(
            error["data"]["gallery"]["message"],
            "Invalid new files: [ghost.png]."
        );
        assert_eq!(
            error["data"]["gallery"]["params"]["invalidFiles"],
            json!(["ghost.png"])
        );

        // An existing record file name is accepted; a mix reports only the
        // dangling name.
        let (status, record) = send(
            &router,
            multipart_request(
                "POST",
                "/api/collections/ghost_files/records",
                &[("title", "real")],
                &[("gallery", "real.png", PNG_1X1)],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{record:?}");
        let record_id = record["id"].as_str().expect("record id").to_owned();
        let existing = record["gallery"][0]
            .as_str()
            .expect("gallery name")
            .to_owned();

        let (status, updated) = send(
            &router,
            json_request(
                "PATCH",
                &format!("/api/collections/ghost_files/records/{record_id}"),
                json!({"gallery": [existing]}),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated:?}");
        assert_eq!(updated["gallery"], json!([existing]));

        let (status, error) = send(
            &router,
            json_request(
                "PATCH",
                &format!("/api/collections/ghost_files/records/{record_id}"),
                json!({"gallery": [existing, "ghost.png"]}),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["data"]["gallery"]["code"], "validation_invalid_file");
        assert_eq!(
            error["data"]["gallery"]["params"]["invalidFiles"],
            json!(["ghost.png"])
        );
    }

    #[tokio::test]
    async fn upload_validation_errors_are_per_field_and_pocketbase_shaped() {
        let app = test_app().await;
        // A dedicated collection with a tightened single-value `doc` field so
        // the oversize check is deterministic.
        let mut fields = upload_compat_fields();
        for field in &mut fields {
            if field.name == "doc" {
                field.set_option("maxSize", json!(16));
            }
        }
        let collection = save_collection(&app, {
            let mut collection = base_collection("upload_errors", fields);
            collection.create_rule = Some(String::new());
            collection.update_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let collection_id = collection.id.clone();
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));

        // Wrong mime: Go returns the generated name and the allow-list.
        let (status, error) = send(
            &router,
            multipart_request(
                "POST",
                "/api/collections/upload_errors/records",
                &[("title", "x")],
                &[("doc", "hello.txt", b"hello")],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let doc_error = &error["data"]["doc"];
        assert_eq!(doc_error["code"], "validation_invalid_mime_type");
        let message = doc_error["message"]
            .as_str()
            .expect("mime message")
            .to_owned();
        assert!(
            message.starts_with('"')
                && message.ends_with("mime type must be one of: image/png, image/jpeg."),
            "{message}"
        );
        assert!(doc_error.get("params").is_none(), "{doc_error:?}");

        // Oversize: Go reports the original name plus `file`/`maxSize` params.
        let (status, error) = send(
            &router,
            multipart_request(
                "POST",
                "/api/collections/upload_errors/records",
                &[("title", "x")],
                &[("doc", "big.png", PNG_1X1)],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let doc_error = &error["data"]["doc"];
        assert_eq!(doc_error["code"], "validation_file_size_limit");
        assert_eq!(
            doc_error["message"],
            "Failed to upload big.png - the maximum allowed file size is 16 bytes."
        );
        assert_eq!(doc_error["params"]["file"], "big.png");
        assert_eq!(doc_error["params"]["maxSize"], 16);

        // Too many files: Go includes the limit as a param.
        let (status, error) = send(
            &router,
            multipart_request(
                "POST",
                "/api/collections/upload_errors/records",
                &[("title", "x")],
                &[
                    ("gallery", "one.png", PNG_1X1),
                    ("gallery", "two.png", PNG_1X1),
                    ("gallery", "three.png", PNG_1X1),
                    ("gallery", "four.png", PNG_1X1),
                ],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            error["data"]["gallery"]["code"],
            "validation_too_many_files"
        );
        assert_eq!(
            error["data"]["gallery"]["message"],
            "The maximum allowed files is 3."
        );
        assert_eq!(error["data"]["gallery"]["params"]["maxSelect"], 3);

        // Nothing was uploaded for the rejected requests.
        let storage = app.async_storage().expect("storage");
        let leftovers = storage
            .list(format!("{}/", collection_id))
            .await
            .expect("list");
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[tokio::test]
    async fn discarded_uploads_are_never_stored_on_create_or_update() {
        let app = test_app().await;
        let collection = upload_compat_collection(&app, "discard_files").await;
        let collection_id = collection.id.clone();
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let storage = app.async_storage().expect("storage");

        // Two plain parts on a single-value field: only the last one is kept
        // (PocketBase drops the first before uploading).
        let (status, record) = send(
            &router,
            multipart_request(
                "POST",
                "/api/collections/discard_files/records",
                &[("title", "discard")],
                &[
                    ("doc", "first.png", PNG_1X1),
                    ("doc", "second.png", PNG_1X1),
                ],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{record:?}");
        let record_id = record["id"].as_str().expect("record id").to_owned();
        let doc = record["doc"].as_str().expect("doc name").to_owned();
        assert!(doc.starts_with("second"), "{doc}");
        let files = storage
            .list_record_files(collection_id.clone(), record_id.clone())
            .await
            .expect("list record files");
        assert_eq!(files.len(), 1, "{files:?}");

        // Two `field+` parts on the same single-value field.
        let (status, updated) = send(
            &router,
            multipart_request(
                "PATCH",
                &format!("/api/collections/discard_files/records/{record_id}"),
                &[("title", "discard")],
                &[
                    ("doc+", "first.png", PNG_1X1),
                    ("doc+", "second.png", PNG_1X1),
                ],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated:?}");
        let files = storage
            .list_record_files(collection_id.clone(), record_id.clone())
            .await
            .expect("list record files");
        assert_eq!(files.len(), 1, "{files:?}");

        // A plain part and a `field+` part on the same field.
        let (status, updated) = send(
            &router,
            multipart_request(
                "PATCH",
                &format!("/api/collections/discard_files/records/{record_id}"),
                &[("title", "discard")],
                &[
                    ("doc", "first.png", PNG_1X1),
                    ("doc+", "second.png", PNG_1X1),
                ],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated:?}");
        let files = storage
            .list_record_files(collection_id.clone(), record_id.clone())
            .await
            .expect("list record files");
        assert_eq!(files.len(), 1, "{files:?}");

        // Validation failure (too many files) must not leave uploads behind.
        let (status, error) = send(
            &router,
            multipart_request(
                "PATCH",
                &format!("/api/collections/discard_files/records/{record_id}"),
                &[("title", "discard")],
                &[
                    ("gallery", "one.png", PNG_1X1),
                    ("gallery", "two.png", PNG_1X1),
                    ("gallery", "three.png", PNG_1X1),
                    ("gallery", "four.png", PNG_1X1),
                ],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error:?}");
        let files = storage
            .list_record_files(collection_id.clone(), record_id.clone())
            .await
            .expect("list record files");
        assert_eq!(files.len(), 1, "{files:?}");

        // A discarded invalid upload is not validated either: the last part on
        // the single-value field wins before the mime check runs.
        let (status, updated) = send(
            &router,
            multipart_request(
                "PATCH",
                &format!("/api/collections/discard_files/records/{record_id}"),
                &[("title", "discard")],
                &[
                    ("doc", "not-an-image.txt", b"hello"),
                    ("doc", "valid.png", PNG_1X1),
                ],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated:?}");
        let doc = updated["doc"].as_str().expect("doc name").to_owned();
        assert!(doc.starts_with("valid"), "{doc}");
    }

    /// Go's `mime/multipart` parser treats a file part with an empty
    /// `filename` as a plain form value, so the file field receives the raw
    /// content (`"data"`) and rejects it as a new plain-string filename.
    #[tokio::test]
    async fn multipart_empty_filename_is_a_plain_value_and_rejected() {
        let app = test_app().await;
        let collection = file_marker_collection(&app, "empty_filename_files").await;
        assert!(collection.field("avatar").is_some());
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));

        let (status, body) = send(
            &router,
            multipart_request(
                "POST",
                "/api/collections/empty_filename_files/records",
                &[("title", "EmptyFileName")],
                &[("avatar", "", b"data")],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(
            body["data"]["avatar"]["code"], "validation_invalid_file",
            "{body:?}"
        );
        assert_eq!(
            body["data"]["avatar"]["message"], "Invalid new files: [data].",
            "{body:?}"
        );
        assert_eq!(
            body["data"]["avatar"]["params"]["invalidFiles"],
            json!(["data"]),
            "{body:?}"
        );
    }

    /// A view collection has no write handler: create/update/delete answer
    /// `Unsupported collection type.` before the body is parsed.
    #[tokio::test]
    async fn view_collection_writes_are_rejected_with_unsupported_type() {
        let app = test_app().await;
        save_collection(
            &app,
            base_collection("view_guard_posts", vec![Field::text("title")]),
        )
        .await;
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));

        let (status, view) = send(
            &router,
            json_request(
                "POST",
                "/api/collections",
                json!({
                    "name": "view_guard",
                    "type": "view",
                    "viewQuery": "select id, title from view_guard_posts",
                }),
                Some(&superuser_token(&app, "view_guard_su_001").await),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{view:?}");

        let cases = [
            ("POST", "/api/collections/view_guard/records"),
            ("PATCH", "/api/collections/view_guard/records/abc123"),
            ("DELETE", "/api/collections/view_guard/records/abc123"),
        ];
        for (method, uri) in cases {
            let request = json_request(method, uri, json!({"title": "x"}), None);
            let (status, value) = send(&router, request).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {uri}: {value:?}");
            assert_eq!(
                value["message"], "Unsupported collection type.",
                "{value:?}"
            );
        }
    }

    /// Reads the raw stored text of a `geoPoint` column (the representation a
    /// Go PocketBase build writes).
    async fn raw_geo_column(app: &App, collection: &str, id: &str) -> String {
        let table = quote_identifier(collection);
        let id = id.to_owned();
        app.db()
            .with_conn(move |conn| {
                conn.query_row(
                    &format!("SELECT location FROM {table} WHERE id = ?1"),
                    [id],
                    |row| row.get::<_, String>(0),
                )
            })
            .await
            .expect("read geoPoint column")
    }

    async fn insert_go_geo_row(
        app: &App,
        collection: &Collection,
        id: &str,
        title: &str,
        location: &str,
    ) {
        let table = quote_identifier(&collection.name);
        let id = id.to_owned();
        let title = title.to_owned();
        let location = location.to_owned();
        app.db()
            .with_write(move |conn| {
                conn.execute(
                    &format!("INSERT INTO {table} (id, title, location) VALUES (?1, ?2, ?3)"),
                    rusqlite::params![id, title, location],
                )?;
                Ok(())
            })
            .await
            .expect("insert Go-written geoPoint row");
    }

    fn geo_collection(name: &str, required: bool) -> Collection {
        let mut collection = base_collection(
            name,
            vec![
                Field::text("title"),
                Field::geo_point("location").with_required(required),
            ],
        );
        collection.list_rule = Some(String::new());
        collection.view_rule = Some(String::new());
        collection.create_rule = Some(String::new());
        collection.update_rule = Some(String::new());
        collection
    }

    /// Regression for finding F1: a Go-written `geoPoint` column must read back
    /// as an object, and a PATCH that omits the field must not fail with
    /// `validation_unsupported_value_type`.
    #[tokio::test]
    async fn geopoint_go_written_rows_read_as_objects_and_patch_without_field() {
        let app = Arc::new(test_app().await);
        let collection = save_collection(&app, geo_collection("geo_go_rows", false)).await;
        // Exact text a PocketBase v0.42.3 build stores for `{"lat":-89,"lon":-179}`.
        insert_go_geo_row(
            &app,
            &collection,
            "gorow0000000001",
            "go row",
            r#"{"lon":-179,"lat":-89}"#,
        )
        .await;
        let router = crate::router(Arc::clone(&app));
        let uri = "/api/collections/geo_go_rows/records/gorow0000000001";

        let (status, body) = send(&router, get_request(uri.to_owned(), None)).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["location"], json!({"lon": -179, "lat": -89}));
        assert!(body["location"].is_object(), "{body:?}");

        // The historical failure: PATCH of any existing Go-written record.
        let (status, body) = send(
            &router,
            json_request("PATCH", uri, json!({"title": "patched"}), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["title"], "patched");
        assert_eq!(body["location"], json!({"lon": -179, "lat": -89}));
        assert_eq!(
            raw_geo_column(&app, "geo_go_rows", "gorow0000000001").await,
            r#"{"lon":-179,"lat":-89}"#,
            "an omitted geoPoint must stay byte-identical"
        );
    }

    /// W23 read-path hydration: a column the collection does not define is
    /// decoded by `row_to_record` and hydrated as `Record::custom` data, so
    /// `to_api_map` keeps it available to the API layer.
    ///
    /// The HTTP list/detail handlers still run `PublicExport`
    /// ([`crate::record_visibility`]), which exports schema fields only — the
    /// same thing Go does — so the unknown column must *not* appear on the
    /// wire.
    #[tokio::test]
    async fn row_hydration_keeps_unknown_columns_as_custom_data() {
        let app = Arc::new(test_app().await);
        let mut collection = base_collection(
            "read_hydrate_posts",
            vec![
                Field::text("title"),
                Field::number("views"),
                Field::bool("published"),
                Field::date("published_at"),
                Field::select("tags", ["rust", "go"], 2),
                Field::json("meta"),
                Field::geo_point("location"),
            ],
        );
        collection.list_rule = Some(String::new());
        collection.view_rule = Some(String::new());
        let collection = save_collection(&app, collection).await;

        // An unknown column (a legacy/Go-written row) that PocketBase's
        // `SELECT *` loader keeps even though the collection has no field.
        let table = quote_identifier(&collection.name);
        app.db()
            .with_write(move |conn| {
                conn.execute(
                    &format!(
                        "ALTER TABLE {table} ADD COLUMN legacy_custom TEXT DEFAULT '' NOT NULL"
                    ),
                    [],
                )?;
                conn.execute(
                    &format!(
                        "INSERT INTO {table}
                            (id, title, views, published, published_at, tags, meta, location, legacy_custom)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"
                    ),
                    rusqlite::params![
                        "rhread00000001",
                        "Hello",
                        7,
                        1,
                        "2024-06-01 12:00:00.000Z",
                        r#"["rust","go"]"#,
                        r#"{"a":1}"#,
                        r#"{"lon":1.5,"lat":-2}"#,
                        "kept",
                    ],
                )?;
                Ok(())
            })
            .await
            .expect("seed read row");

        let table = quote_identifier(&collection.name);
        let collection_for_query = collection.clone();
        let record = app
            .db()
            .with_conn(move |conn| {
                query_one(
                    conn,
                    &format!("SELECT * FROM {table} WHERE id = 'rhread00000001'"),
                    &[],
                    &collection_for_query,
                )
            })
            .await
            .expect("hydrate row")
            .expect("hydrated record");

        assert_eq!(record.id(), "rhread00000001");
        assert_eq!(record.get("title"), json!("Hello"));
        assert_eq!(
            record.custom().get("legacy_custom"),
            Some(&json!("kept")),
            "the SQL row decoder must hand unknown columns to the record model"
        );
        let api = record.to_api_map();
        assert_eq!(api["legacy_custom"], json!("kept"));
        assert!(
            record.json().get("legacy_custom").is_none(),
            "Record::json keeps WithCustomData(false) semantics"
        );

        // PublicExport exports schema fields only (Go parity), so the wire
        // record does not expose the unknown column.
        let router = crate::router(Arc::clone(&app));
        let (status, detail) = send(
            &router,
            get_request(
                "/api/collections/read_hydrate_posts/records/rhread00000001".to_owned(),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{detail:?}");
        assert_eq!(detail["title"], json!("Hello"));
        assert!(detail.get("legacy_custom").is_none(), "{detail:?}");
    }

    /// List and detail must serialize the same record object byte-for-byte
    /// after the read path started hydrating through `Record`.
    #[tokio::test]
    async fn list_and_detail_serialize_the_same_record_bytes() {
        let app = Arc::new(test_app().await);
        let mut collection = base_collection(
            "read_bytes_posts",
            vec![
                Field::text("title"),
                Field::number("views"),
                Field::bool("published"),
                Field::date("published_at"),
                Field::select("tags", ["rust", "go"], 2),
                Field::json("meta"),
                Field::geo_point("location"),
            ],
        );
        collection.list_rule = Some(String::new());
        collection.view_rule = Some(String::new());
        let collection = save_collection(&app, collection).await;

        insert_record(
            &app,
            &collection,
            json!({
                "id": "rhbytes0000001",
                "title": "Hello",
                "views": 7,
                "published": true,
                "published_at": "2024-06-01 12:00:00.000Z",
                "tags": ["rust", "go"],
                "meta": {"a": 1},
                "location": {"lon": 1.5, "lat": -2},
            }),
        )
        .await;

        let router = crate::router(Arc::clone(&app));
        let (status, detail) = send(
            &router,
            get_request(
                "/api/collections/read_bytes_posts/records/rhbytes0000001".to_owned(),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{detail:?}");

        let (status, list) = send(
            &router,
            get_request("/api/collections/read_bytes_posts/records".to_owned(), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{list:?}");
        let items = list["items"].as_array().expect("items array");
        let item = item_by_id(items, "rhbytes0000001");

        assert_eq!(item["id"], json!("rhbytes0000001"));
        assert_eq!(item["title"], json!("Hello"));
        assert_eq!(item["views"], json!(7));
        assert_eq!(item["published"], json!(true));
        assert_eq!(item["published_at"], json!("2024-06-01 12:00:00.000Z"));
        assert_eq!(item["tags"], json!(["rust", "go"]));
        assert_eq!(item["meta"], json!({"a": 1}));
        assert_eq!(item["location"], json!({"lon": 1.5, "lat": -2}));
        assert_eq!(
            serde_json::to_string(item).expect("list item json"),
            serde_json::to_string(&detail).expect("detail json"),
            "list and detail must serialize the same record bytes"
        );
    }

    /// Auth reads keep omitting `password`/`tokenKey` after hydration moves
    /// through `Record` (the API row decoder owns that redaction).
    #[tokio::test]
    async fn auth_reads_keep_omitting_password_and_token_key() {
        let app = Arc::new(test_app().await);
        let mut collection = Collection::new_auth("read_hydrate_users");
        collection.list_rule = Some(String::new());
        collection.view_rule = Some(String::new());
        let collection = save_collection(&app, collection).await;
        seed_auth_record(
            &app,
            &collection,
            "authread000001",
            "authread@example.com",
            true,
        )
        .await;

        let table = quote_identifier(&collection.name);
        let stored_token_key: String = app
            .db()
            .with_conn(move |conn| {
                conn.query_row(
                    &format!("SELECT tokenKey FROM {table} WHERE id = 'authread000001'"),
                    [],
                    |row| row.get(0),
                )
            })
            .await
            .expect("stored tokenKey");
        assert_eq!(stored_token_key, "tokenkey_authread000001");

        let router = crate::router(Arc::clone(&app));
        let (status, detail) = send(
            &router,
            get_request(
                "/api/collections/read_hydrate_users/records/authread000001".to_owned(),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{detail:?}");
        assert_eq!(detail["email"], json!("authread@example.com"));
        assert!(detail.get("password").is_none(), "{detail:?}");
        assert!(detail.get("tokenKey").is_none(), "{detail:?}");

        let (status, list) = send(
            &router,
            get_request(
                "/api/collections/read_hydrate_users/records".to_owned(),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{list:?}");
        let item = item_by_id(list["items"].as_array().expect("items"), "authread000001");
        assert!(item.get("password").is_none(), "{item:?}");
        assert!(item.get("tokenKey").is_none(), "{item:?}");
    }

    /// A corrupt stored `geoPoint` still fails as an internal error: the SQL
    /// decode runs before `Record::from_data`, so the error channel is intact.
    #[tokio::test]
    async fn malformed_geopoint_read_still_returns_internal_error() {
        let app = Arc::new(test_app().await);
        let collection = save_collection(&app, geo_collection("geo_bad_rows", false)).await;
        insert_go_geo_row(&app, &collection, "badgeo000000001", "bad", "not-json").await;

        let router = crate::router(Arc::clone(&app));
        let (status, body) = send(
            &router,
            get_request(
                "/api/collections/geo_bad_rows/records/badgeo000000001".to_owned(),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body:?}");
        assert_eq!(
            body["message"],
            json!("Something went wrong while processing your request.")
        );
    }

    /// Creation/update must accept every raw type Go's `PrepareValue` accepts
    /// and always persist Go's canonical `{"lon":..,"lat":..}` text.
    #[tokio::test]
    async fn geopoint_accepts_go_input_shapes_and_stores_go_text() {
        let app = Arc::new(test_app().await);
        save_collection(&app, geo_collection("geo_inputs", false)).await;
        let router = crate::router(Arc::clone(&app));
        let base = "/api/collections/geo_inputs/records";

        // JSON object (including floats that Go prints without `.0`).
        let (status, created) = send(
            &router,
            json_request(
                "POST",
                base,
                json!({"title": "object", "location": {"lon": 5.0, "lat": 1e-7}}),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created:?}");
        let object_id = created["id"].as_str().expect("id").to_owned();
        assert_eq!(created["location"]["lon"], json!(5));
        assert_eq!(created["location"]["lat"], json!(1e-7));
        assert_eq!(
            raw_geo_column(&app, "geo_inputs", &object_id).await,
            r#"{"lon":5,"lat":1e-7}"#
        );

        // JSON string containing the serialized object (Go accepts it too).
        let (status, created) = send(
            &router,
            json_request(
                "POST",
                base,
                json!({"title": "string", "location": "{\"lon\":2.5,\"lat\":1.25}"}),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created:?}");
        let string_id = created["id"].as_str().expect("id").to_owned();
        assert_eq!(created["location"], json!({"lon": 2.5, "lat": 1.25}));
        assert_eq!(
            raw_geo_column(&app, "geo_inputs", &string_id).await,
            r#"{"lon":2.5,"lat":1.25}"#
        );

        // Multipart value: a plain form string decoded as JSON (the audit's
        // 400 case).
        let (status, created) = send(
            &router,
            multipart_request(
                "POST",
                base,
                &[
                    ("title", "multipart"),
                    ("location", "{\"lon\":-3.25,\"lat\":12.5}"),
                ],
                &[],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created:?}");
        let multipart_id = created["id"].as_str().expect("id").to_owned();
        assert_eq!(created["location"], json!({"lon": -3.25, "lat": 12.5}));
        assert_eq!(
            raw_geo_column(&app, "geo_inputs", &multipart_id).await,
            r#"{"lon":-3.25,"lat":12.5}"#
        );

        // PATCH with a JSON string and with `null`; Go never rejects these.
        let uri = format!("{base}/{multipart_id}");
        let (status, updated) = send(
            &router,
            json_request(
                "PATCH",
                &uri,
                json!({"location": "{\"lon\":3.5,\"lat\":4.5}"}),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated:?}");
        assert_eq!(updated["location"], json!({"lon": 3.5, "lat": 4.5}));
        assert_eq!(
            raw_geo_column(&app, "geo_inputs", &multipart_id).await,
            r#"{"lon":3.5,"lat":4.5}"#
        );

        let (status, updated) = send(
            &router,
            json_request("PATCH", &uri, json!({"location": null}), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated:?}");
        assert_eq!(updated["location"], json!({"lon": 0, "lat": 0}));
        assert_eq!(
            raw_geo_column(&app, "geo_inputs", &multipart_id).await,
            r#"{"lon":0,"lat":0}"#
        );

        // Unsupported raw types collapse to the zero point like Go's ignored
        // `PrepareValue` error (previously a 400 with this exact defect).
        for unsupported in [json!([1, 2]), json!(7), json!("garbage")] {
            let (status, updated) = send(
                &router,
                json_request("PATCH", &uri, json!({"location": unsupported}), None),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{unsupported}: {updated:?}");
            assert_eq!(updated["location"], json!({"lon": 0, "lat": 0}));
        }
    }

    /// Required/null/zero/bounds validation codes and messages must match Go.
    #[tokio::test]
    async fn geopoint_validation_matches_go_errors() {
        let app = Arc::new(test_app().await);
        save_collection(&app, geo_collection("geo_required", true)).await;
        let router = crate::router(Arc::clone(&app));
        let base = "/api/collections/geo_required/records";

        let required = json!({
            "status": 400,
            "message": "Failed to create record.",
            "data": {"location": {"code": "validation_required", "message": "Cannot be blank."}},
        });
        for body in [
            json!({}),
            json!({"location": null}),
            json!({"location": {"lon": 0, "lat": 0}}),
            json!({"location": "not json"}),
        ] {
            let (status, error) =
                send(&router, json_request("POST", base, body.clone(), None)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {error:?}");
            assert_eq!(error, required, "{body}");
        }

        let (status, error) = send(
            &router,
            json_request(
                "POST",
                base,
                json!({"location": {"lon": 2, "lat": 91}}),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error:?}");
        assert_eq!(
            error["data"]["location"]["code"],
            "validation_invalid_latitude"
        );
        assert_eq!(
            error["data"]["location"]["message"],
            "Latitude must be between -90 and 90 degrees."
        );

        let (status, error) = send(
            &router,
            json_request(
                "POST",
                base,
                json!({"location": {"lon": 181, "lat": 2}}),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error:?}");
        assert_eq!(
            error["data"]["location"]["code"],
            "validation_invalid_longitude"
        );
        assert_eq!(
            error["data"]["location"]["message"],
            "Longitude must be between -180 and 180 degrees."
        );

        // A PATCH that omits the required field does not re-validate it.
        let (status, created) = send(
            &router,
            json_request(
                "POST",
                base,
                json!({"title": "ok", "location": {"lon": 2, "lat": 1}}),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created:?}");
        let id = created["id"].as_str().expect("id");
        let (status, patched) = send(
            &router,
            json_request(
                "PATCH",
                &format!("{base}/{id}"),
                json!({"title": "renamed"}),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{patched:?}");
        assert_eq!(patched["location"], json!({"lon": 2, "lat": 1}));
    }

    /// `filter`, `sort`, `fields` and `expand` all see the parsed geoPoint.
    #[tokio::test]
    async fn geopoint_filter_sort_fields_and_expand() {
        let app = Arc::new(test_app().await);
        save_collection(&app, geo_collection("geo_query", false)).await;
        insert_go_geo_row(
            &app,
            &app.collection("geo_query").unwrap(),
            "georow000000001",
            "low",
            r#"{"lon":-179,"lat":-89}"#,
        )
        .await;
        insert_go_geo_row(
            &app,
            &app.collection("geo_query").unwrap(),
            "georow000000002",
            "mid",
            r#"{"lon":2.5,"lat":1.25}"#,
        )
        .await;
        insert_go_geo_row(
            &app,
            &app.collection("geo_query").unwrap(),
            "georow000000003",
            "high",
            r#"{"lon":-1,"lat":89}"#,
        )
        .await;
        let router = crate::router(Arc::clone(&app));
        let base = "/api/collections/geo_query/records";

        let uri = format!(
            "{base}?perPage=10&filter={}&sort=location.lat",
            encode_query("location.lat > 0")
        );
        assert_eq!(
            list_ids(&router, &uri, None).await,
            vec!["georow000000002".to_owned(), "georow000000003".to_owned()]
        );

        // Top-level geoPoint sort uses the raw JSON text column, like Go:
        // `{"lon":-1,...}` < `{"lon":-179,...}` < `{"lon":2.5,...}`.
        let uri = format!("{base}?perPage=10&sort=location");
        assert_eq!(
            list_ids(&router, &uri, None).await,
            vec![
                "georow000000003".to_owned(),
                "georow000000001".to_owned(),
                "georow000000002".to_owned(),
            ]
        );

        let (status, body) = send(
            &router,
            get_request(format!("{base}?perPage=1&fields=title,location"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let item = &body["items"][0];
        assert_eq!(item["title"], "low");
        assert_eq!(item["location"], json!({"lon": -179, "lat": -89}));
        assert!(item.get("collectionName").is_none(), "{item:?}");

        // Expansion loads the related record through the same row decoder.
        let mut authors = base_collection(
            "geo_expand_authors",
            vec![Field::text("title"), Field::geo_point("location")],
        );
        authors.list_rule = Some(String::new());
        authors.view_rule = Some(String::new());
        let authors = save_collection(&app, authors).await;
        insert_go_geo_row(
            &app,
            &authors,
            "geoauthor000001",
            "author",
            r#"{"lon":8.25,"lat":7.5}"#,
        )
        .await;
        let mut posts = base_collection(
            "geo_expand_posts",
            vec![
                Field::text("title"),
                Field::relation("author", &authors.id, 1),
            ],
        );
        posts.list_rule = Some(String::new());
        posts.view_rule = Some(String::new());
        posts.create_rule = Some(String::new());
        save_collection(&app, posts).await;
        let (status, created) = send(
            &router,
            json_request(
                "POST",
                "/api/collections/geo_expand_posts/records",
                json!({"title": "post", "author": "geoauthor000001"}),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created:?}");
        let post_id = created["id"].as_str().expect("id");
        let (status, body) = send(
            &router,
            get_request(
                format!("/api/collections/geo_expand_posts/records/{post_id}?expand=author"),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(
            body["expand"]["author"]["location"],
            json!({"lon": 8.25, "lat": 7.5})
        );
    }

    #[tokio::test]
    async fn client_filter_limits_nul_skip_total_and_nested_expand_match_go() {
        use tower::ServiceExt;

        let app = test_app().await;
        let authors = save_collection(&app, {
            let mut collection = base_collection("limit_authors", vec![Field::text("name")]);
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let posts = save_collection(&app, {
            let mut collection = base_collection(
                "limit_posts",
                vec![
                    Field::text("title"),
                    Field::relation("author", &authors.id, 1),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        insert_record(&app, &authors, json!({"id": "la1", "name": "Alice"})).await;
        insert_record(
            &app,
            &posts,
            json!({"id": "lp1", "title": "one", "author": ""}),
        )
        .await;
        insert_record(
            &app,
            &posts,
            json!({"id": "lp2", "title": "two", "author": "la1"}),
        )
        .await;

        let router = crate::router(Arc::new(app));
        let list = |query: String| {
            let uri = format!("/api/collections/limit_posts/records?{query}");
            router
                .clone()
                .oneshot(http_request("GET", &uri, None, &[], None))
        };

        // Go's `strconv.ParseBool`: only the documented spellings are accepted.
        for value in ["maybe", "2", "-1"] {
            let response = list(format!("perPage=1&skipTotal={value}"))
                .await
                .expect("skipTotal request");
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "skipTotal={value}"
            );
        }
        let response = list("perPage=1&skipTotal=1".to_owned())
            .await
            .expect("skipTotal request");
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_response(response).await;
        assert_eq!(body["totalItems"], json!(-1));
        assert_eq!(body["totalPages"], json!(-1));

        // `search.MaxFilterLength` is 3500 bytes.
        let long = format!("filter={}", "x".repeat(3600));
        let response = list(long).await.expect("long filter request");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // A trailing NUL ends the filter (Go's scanner treats NUL as EOF).
        let response = list("filter=title%3D%22a%22%00&perPage=1&sort=id".to_owned())
            .await
            .expect("NUL filter request");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_response(response).await["totalItems"], json!(0));

        // 120 nested parentheses are accepted by Go's fexpr scanner.
        let parens = format!(
            "filter={}{}{}&perPage=1",
            "(".repeat(120),
            "title%20!%3D%20%22%22",
            ")".repeat(120)
        );
        let response = list(parens).await.expect("nested filter request");
        assert_eq!(response.status(), StatusCode::OK);

        // An invalid *nested* expand path still initializes `expand` for a
        // record whose first relation is empty (Go's nested recursion sees no
        // related rows).
        let response = list("perPage=1&sort=id&expand=author.nope".to_owned())
            .await
            .expect("nested expand request");
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_response(response).await;
        assert_eq!(body["items"][0]["expand"], json!({}));

        // With another record that has a related row, Go's recursion fails
        // before `SetExpand`, so no record in the batch gets the key.
        let response = list("perPage=2&sort=id&expand=author.nope".to_owned())
            .await
            .expect("batch nested expand request");
        let body = json_response(response).await;
        for item in body["items"].as_array().expect("items") {
            assert!(item.get("expand").is_none(), "{item:?}");
        }

        // A fully unknown first segment never initializes the key.
        let response = list("perPage=1&sort=id&expand=nope".to_owned())
            .await
            .expect("unknown expand request");
        let body = json_response(response).await;
        assert!(body["items"][0].get("expand").is_none());
    }

    /// Go's `AutodateField` interceptor fills `onCreate` fields on create and
    /// `onUpdate` fields on update, and the noop setter drops client-supplied
    /// values. (Schema fuzz family 8: `AutoDate not populated`.)
    #[tokio::test]
    async fn autodate_fields_follow_go_create_and_update_semantics() {
        let app = test_app().await;
        save_collection(
            &app,
            base_collection(
                "autodate_parity",
                vec![
                    Field::autodate("ad").with_option("onCreate", json!(true)),
                    Field::autodate("au")
                        .with_option("onCreate", json!(true))
                        .with_option("onUpdate", json!(true)),
                ],
            ),
        )
        .await;
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let token = superuser_token(&app, "autodate_su_001").await;

        let (status, created) = send(
            &router,
            json_request(
                "POST",
                "/api/collections/autodate_parity/records",
                json!({
                    "ad": "2020-01-01 00:00:00.000Z",
                    "au": "2020-01-01 00:00:00.000Z",
                }),
                Some(&token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created:?}");
        let created_ad = created["ad"].as_str().expect("ad").to_owned();
        let created_au = created["au"].as_str().expect("au").to_owned();
        for value in [&created_ad, &created_au] {
            assert_eq!(value.len(), 24, "exact UTC millisecond format: {value}");
            assert!(value.ends_with('Z'), "{value}");
            assert_ne!(value, "2020-01-01 00:00:00.000Z");
        }
        let id = created["id"].as_str().expect("record id").to_owned();

        // A millisecond boundary guarantees a visible `au` change.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let (status, updated) = send(
            &router,
            json_request(
                "PATCH",
                &format!("/api/collections/autodate_parity/records/{id}"),
                json!({
                    "ad": "2020-01-01 00:00:00.000Z",
                    "au": "2020-01-01 00:00:00.000Z",
                }),
                Some(&token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated:?}");
        assert_eq!(updated["ad"], json!(created_ad), "{updated:?}");
        assert_ne!(updated["au"], json!(created_au), "{updated:?}");
        assert!(
            updated["au"]
                .as_str()
                .is_some_and(|value| value.len() == 24 && value.ends_with('Z'))
        );
    }

    /// Family 14: a single `file` field receiving `[]` must serialize as `""`
    /// (Go's `FileField.normalizeValue` returns the last selected file or "").
    #[tokio::test]
    async fn empty_file_arrays_normalize_to_go_zero_values() {
        let app = test_app().await;
        save_collection(
            &app,
            base_collection(
                "empty_file_parity",
                vec![
                    Field::file("single", 0),
                    Field::file("multi", 0).with_option("maxSelect", json!(3)),
                ],
            ),
        )
        .await;
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let token = superuser_token(&app, "empty_file_su_001").await;

        let (status, body) = send(
            &router,
            json_request(
                "POST",
                "/api/collections/empty_file_parity/records",
                json!({"single": [], "multi": []}),
                Some(&token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["single"], json!(""), "{body:?}");
        assert_eq!(body["multi"], json!([]), "{body:?}");
    }

    /// Family 3: Go runs `Field.PrepareValue` before validation, so a
    /// mismatched JSON type is coerced instead of rejected with
    /// `validation_unsupported_value_type`.
    #[tokio::test]
    async fn record_values_are_coerced_like_go_prepare_value() {
        let app = test_app().await;
        let target = save_collection(&app, base_collection("coerce_target", vec![])).await;
        save_collection(
            &app,
            base_collection(
                "coerce_values",
                vec![
                    Field::number("num"),
                    Field::bool("flag"),
                    Field::date("dt"),
                    Field::select("sel", ["a"], 1),
                    Field::file("doc", 0),
                    Field::relation("rel", target.id, 1),
                    Field::json("js"),
                    Field::editor("ed"),
                    Field::text("txt"),
                ],
            ),
        )
        .await;
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let token = superuser_token(&app, "coerce_su_001").await;

        let (status, body) = send(
            &router,
            json_request(
                "POST",
                "/api/collections/coerce_values/records",
                json!({
                    "num": "not-a-number",
                    "flag": "not-a-bool",
                    "dt": 123,
                    "js": 5,
                    "ed": 5,
                    "txt": 123,
                }),
                Some(&token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["num"], json!(0), "{body:?}");
        assert_eq!(body["flag"], json!(false), "{body:?}");
        assert_eq!(body["dt"], json!(""), "{body:?}");
        assert_eq!(body["js"], json!(5), "{body:?}");
        assert_eq!(body["ed"], json!("5"), "{body:?}");
        assert_eq!(body["txt"], json!("123"), "{body:?}");
        assert!(
            body.get("data").is_none(),
            "no unsupported-value errors: {body:?}"
        );

        // `list.ToUniqueStringSlice(123)` is `["123"]`, so the select reports
        // the coerced value rather than an unsupported value type.
        let (status, body) = send(
            &router,
            json_request(
                "POST",
                "/api/collections/coerce_values/records",
                json!({"sel": 123}),
                Some(&token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(body["data"]["sel"]["code"], "validation_invalid_value");
        assert_eq!(body["data"]["sel"]["params"]["value"], json!("123"));

        // A relation id is coerced to its string form before the existence
        // check runs.
        let (status, body) = send(
            &router,
            json_request(
                "POST",
                "/api/collections/coerce_values/records",
                json!({"rel": 123}),
                Some(&token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(
            body["data"]["rel"]["code"],
            "validation_missing_rel_records"
        );

        // A file value is coerced to a file name, then rejected as an invalid
        // new file (not as an unsupported value type).
        let (status, body) = send(
            &router,
            json_request(
                "POST",
                "/api/collections/coerce_values/records",
                json!({"doc": 5}),
                Some(&token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(body["data"]["doc"]["code"], "validation_invalid_file");
        assert_eq!(body["data"]["doc"]["params"]["invalidFiles"], json!(["5"]));
    }

    /// Family 13: Go's primary-key text field rejects a PATCH that changes the
    /// record id. Before the fix this was a 200 and corrupted follow-up auth
    /// `emailVisibility`/`verified` comparisons.
    #[tokio::test]
    async fn record_primary_key_change_is_rejected() {
        let app = test_app().await;
        save_collection(
            &app,
            base_collection("pk_change_parity", vec![Field::text("title")]),
        )
        .await;
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let token = superuser_token(&app, "pk_su_001").await;

        let (status, created) = send(
            &router,
            json_request(
                "POST",
                "/api/collections/pk_change_parity/records",
                json!({"title": "one"}),
                Some(&token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created:?}");
        let id = created["id"].as_str().expect("id").to_owned();

        let (status, body) = send(
            &router,
            json_request(
                "PATCH",
                &format!("/api/collections/pk_change_parity/records/{id}"),
                json!({"id": "differentid12345", "title": "two"}),
                Some(&token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(body["data"]["id"]["code"], "validation_pk_change");
        assert_eq!(
            body["data"]["id"]["message"],
            "The record primary key cannot be changed."
        );

        // Supplying the same id is a no-op, exactly like Go.
        let (status, body) = send(
            &router,
            json_request(
                "PATCH",
                &format!("/api/collections/pk_change_parity/records/{id}"),
                json!({"id": id, "title": "two"}),
                Some(&token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["title"], json!("two"));
    }

    /// On a base collection `oldPassword`/`passwordConfirm` are ordinary
    /// fields (Go only excludes them from `RecordUpsert.Load` for auth
    /// collections).
    #[tokio::test]
    async fn base_collection_password_fields_are_regular_fields() {
        let app = test_app().await;
        save_collection(
            &app,
            base_collection(
                "base_password_fields",
                vec![Field::text("oldPassword"), Field::text("passwordConfirm")],
            ),
        )
        .await;
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let token = superuser_token(&app, "basepw_su_001").await;

        let (status, body) = send(
            &router,
            json_request(
                "POST",
                "/api/collections/base_password_fields/records",
                json!({"oldPassword": "abc", "passwordConfirm": "def"}),
                Some(&token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["oldPassword"], json!("abc"), "{body:?}");
        assert_eq!(body["passwordConfirm"], json!("def"), "{body:?}");
    }
    /// A public base collection (empty rules) used by the nested-transaction
    /// realtime tests, so an anonymous subscription is eligible.
    async fn realtime_collection(app: &App, name: &str, fields: Vec<Field>) -> Collection {
        let mut collection = base_collection(name, fields);
        collection.create_rule = Some(String::new());
        collection.list_rule = Some(String::new());
        collection.view_rule = Some(String::new());
        collection.update_rule = Some(String::new());
        collection.delete_rule = Some(String::new());
        save_collection(app, collection).await
    }

    fn record_data(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("object record data")
    }

    /// A subscriber handle the scoped future and the test body can both inspect.
    ///
    /// [`TestClient`] owns its outbox outright, so it cannot be borrowed across
    /// a transaction closure; the tests therefore share the receiver instead.
    fn shared_client(
        app: &App,
        subscriptions: &[&str],
    ) -> (Arc<Client>, Arc<Mutex<mpsc::UnboundedReceiver<Message>>>) {
        let client = Client::new().shared();
        client.subscribe(subscriptions.iter().copied());
        let receiver = Arc::new(Mutex::new(client.take_receiver().expect("receiver")));
        app.realtime_broker().register(Arc::clone(&client));
        (client, receiver)
    }

    fn drain_shared(receiver: &Mutex<mpsc::UnboundedReceiver<Message>>) -> Vec<(String, Value)> {
        let mut messages = Vec::new();
        let mut receiver = receiver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while let Ok(message) = receiver.try_recv() {
            let data = serde_json::from_slice(&message.data).expect("record payload json");
            messages.push((message.name.clone(), data));
        }
        messages
    }

    /// F2: a create nested in a surrounding transaction must not reach
    /// subscribers before the outermost commit. PocketBase runs the realtime
    /// broadcast from `OnModelAfterCreateSuccess`, which is deferred through
    /// `txInfo.OnComplete` (`core/db.go:337-372`).
    #[tokio::test]
    async fn nested_transaction_create_broadcasts_once_after_the_outer_commit() {
        let app = test_app().await;
        let collection =
            realtime_collection(&app, "nested_rt_create", vec![Field::text("title")]).await;
        let (_client, receiver) = shared_client(&app, &["nested_rt_create/*"]);
        let inside = Arc::clone(&receiver);

        let (created, before_commit) = app
            .transaction_scoped(
                move |tx_app| async move {
                    let created = Box::pin(create_record_internal(
                        &tx_app,
                        &collection,
                        record_data(json!({"title": "nested"})),
                        None,
                        None,
                    ))
                    .await
                    .expect("nested create");
                    Ok::<_, ApiError>((created, drain_shared(&inside)))
                },
                |error| ApiError::internal(error.to_string()),
            )
            .await
            .expect("the outer transaction commits");

        assert!(
            before_commit.is_empty(),
            "the broadcast must wait for the outer commit: {before_commit:?}"
        );
        let events = drain_shared(&receiver);
        assert_eq!(
            events.len(),
            1,
            "a committed nested create broadcasts exactly once: {events:?}"
        );
        assert_eq!(events[0].0, "nested_rt_create/*");
        assert_eq!(events[0].1["action"], json!("create"));
        assert_eq!(events[0].1["record"]["id"], created["id"]);
        assert_eq!(events[0].1["record"]["title"], json!("nested"));
    }

    /// F2: a create nested in a transaction that rolls back reaches nobody.
    #[tokio::test]
    async fn nested_transaction_rollback_discards_the_broadcast() {
        let app = test_app().await;
        let collection =
            realtime_collection(&app, "nested_rt_rollback", vec![Field::text("title")]).await;
        let (_client, receiver) = shared_client(&app, &["nested_rt_rollback/*"]);

        let result = app
            .transaction_scoped(
                move |tx_app| async move {
                    Box::pin(create_record_internal(
                        &tx_app,
                        &collection,
                        record_data(json!({"title": "rolled back"})),
                        None,
                        None,
                    ))
                    .await
                    .expect("nested create");
                    Err::<(), ApiError>(ApiError::bad_request("forced rollback"))
                },
                |error| ApiError::internal(error.to_string()),
            )
            .await;
        assert!(result.is_err(), "the outer transaction rolls back");

        assert!(
            drain_shared(&receiver).is_empty(),
            "a rolled-back create must not broadcast"
        );
        assert_eq!(count_rows(&app, "nested_rt_rollback").await, 0);
    }

    /// F2: two nested scopes still produce a single broadcast, on the only
    /// commit that owns the write (the outermost one).
    #[tokio::test]
    async fn only_the_outermost_nested_transaction_broadcasts() {
        let app = test_app().await;
        let collection =
            realtime_collection(&app, "nested_rt_two", vec![Field::text("title")]).await;
        let (_client, receiver) = shared_client(&app, &["nested_rt_two/*"]);
        let inside = Arc::clone(&receiver);

        let before_outer_commit = app
            .transaction_scoped(
                move |outer| async move {
                    let before_outer_commit = outer
                        .transaction_scoped(
                            move |middle| async move {
                                Box::pin(create_record_internal(
                                    &middle,
                                    &collection,
                                    record_data(json!({"title": "two levels"})),
                                    None,
                                    None,
                                ))
                                .await
                                .expect("nested create");
                                assert!(
                                    middle.is_transactional(),
                                    "the middle scope joins the outer transaction"
                                );
                                Ok::<_, ApiError>(drain_shared(&inside))
                            },
                            |error| ApiError::internal(error.to_string()),
                        )
                        .await
                        .expect("the middle scope reuses the outer transaction");
                    Ok::<_, ApiError>(before_outer_commit)
                },
                |error| ApiError::internal(error.to_string()),
            )
            .await
            .expect("the outer transaction commits");

        assert!(
            before_outer_commit.is_empty(),
            "the middle scope must not broadcast: {before_outer_commit:?}"
        );
        let events = drain_shared(&receiver);
        assert_eq!(
            events.len(),
            1,
            "only the outermost commit broadcasts: {events:?}"
        );
        assert_eq!(events[0].1["record"]["title"], json!("two levels"));
    }

    /// F2: queued effects keep their registration order (create then update,
    /// both nested in one transaction), all delivered after the commit.
    #[tokio::test]
    async fn nested_transaction_broadcasts_keep_their_registration_order() {
        let app = test_app().await;
        let collection =
            realtime_collection(&app, "nested_rt_order", vec![Field::text("title")]).await;
        let existing = insert_record(
            &app,
            &collection,
            json!({"id": "nrtord000000001", "title": "before"}),
        )
        .await;
        let existing_id = existing["id"].as_str().expect("record id").to_owned();
        let (_client, receiver) = shared_client(&app, &["nested_rt_order/*"]);
        let inside = Arc::clone(&receiver);

        app.transaction_scoped(
            move |tx_app| async move {
                Box::pin(create_record_internal(
                    &tx_app,
                    &collection,
                    record_data(json!({"id": "nrtord000000002", "title": "first"})),
                    None,
                    None,
                ))
                .await
                .expect("nested create");
                Box::pin(update_record_internal(
                    &tx_app,
                    &collection,
                    &existing_id,
                    record_data(json!({"title": "after"})),
                ))
                .await
                .expect("nested update");
                assert!(
                    drain_shared(&inside).is_empty(),
                    "neither effect may run before the outer commit"
                );
                Ok::<(), ApiError>(())
            },
            |error| ApiError::internal(error.to_string()),
        )
        .await
        .expect("the outer transaction commits");

        let events = drain_shared(&receiver);
        assert_eq!(
            events.len(),
            2,
            "both queued effects dispatch once on commit: {events:?}"
        );
        assert_eq!(events[0].1["action"], json!("create"));
        assert_eq!(events[0].1["record"]["title"], json!("first"));
        assert_eq!(events[1].1["action"], json!("update"));
        assert_eq!(events[1].1["record"]["title"], json!("after"));
    }

    /// F2: a standalone create (no surrounding transaction) still broadcasts
    /// exactly once, immediately.
    #[tokio::test]
    async fn standalone_create_still_broadcasts_once() {
        let app = test_app().await;
        let collection =
            realtime_collection(&app, "nested_rt_single", vec![Field::text("title")]).await;
        let (_client, receiver) = shared_client(&app, &["nested_rt_single/*"]);

        let created = Box::pin(create_record_internal(
            &app,
            &collection,
            record_data(json!({"title": "single"})),
            None,
            None,
        ))
        .await
        .expect("standalone create");

        let events = drain_shared(&receiver);
        assert_eq!(
            events.len(),
            1,
            "a standalone create broadcasts exactly once: {events:?}"
        );
        assert_eq!(events[0].1["action"], json!("create"));
        assert_eq!(events[0].1["record"]["id"], created["id"]);
    }

    /// F2: deleting an auth record nested in a transaction defers both the
    /// client detach and the delete broadcast to the outermost commit.
    #[tokio::test]
    async fn nested_transaction_delete_defers_detach_and_broadcast() {
        let app = test_app().await;
        let mut members = Collection::new_auth("nested_rt_members");
        members.list_rule = Some(String::new());
        members.view_rule = Some(String::new());
        members.delete_rule = Some(String::new());
        let members = save_collection(&app, members).await;
        let user_id = "nestedrtuser0001";
        seed_auth_record(&app, &members, user_id, "nested@example.com", false).await;

        let (client, receiver) = shared_client(&app, &["nested_rt_members/*"]);
        authenticate(&client, &members.id, user_id);
        let inside = Arc::clone(&receiver);
        let inside_client = Arc::clone(&client);

        app.transaction_scoped(
            move |tx_app| async move {
                Box::pin(delete_record_with_rules(
                    &tx_app, &members, user_id, None, None,
                ))
                .await
                .expect("nested delete");
                assert!(
                    inside_client.auth_identity().is_some(),
                    "the client detach must wait for the commit"
                );
                assert!(
                    drain_shared(&inside).is_empty(),
                    "the delete broadcast must wait for the commit"
                );
                Ok::<(), ApiError>(())
            },
            |error| ApiError::internal(error.to_string()),
        )
        .await
        .expect("the outer transaction commits");

        assert!(
            client.auth_identity().is_none(),
            "the committed delete detaches the live client"
        );
        let events = drain_shared(&receiver);
        assert_eq!(
            events.len(),
            1,
            "the committed delete broadcasts exactly once: {events:?}"
        );
        assert_eq!(events[0].1["action"], json!("delete"));
        assert_eq!(events[0].1["record"]["id"], json!(user_id));
    }
}

#[cfg(test)]
mod query_timeout_tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use axum::Router;
    use axum::body::Body;
    use axum::http::Request;
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;

    /// Bootstraps a throw-away app with an explicit `--queryTimeout` budget.
    async fn test_app(query_timeout: Duration) -> (App, std::path::PathBuf) {
        static NEXT: AtomicU64 = AtomicU64::new(0);

        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-api-records-query-timeout-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            id
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true)
            .with_query_timeout(query_timeout);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap app");
        (app, dir)
    }

    /// A public view collection whose row source is a large recursive CTE.
    ///
    /// `LIMIT 30` stops after a few VM steps, but the provider's
    /// `COUNT(DISTINCT id)` and a single-record `WHERE id = ...` lookup have to
    /// walk the whole CTE, so both exceed a short query budget.
    async fn slow_view(app: &App) {
        let mut view = Collection::new_view("slow_view");
        view.view_options_mut().unwrap().view_query = "WITH RECURSIVE cnt(x) AS \
             (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 2000000) \
             SELECT x AS id FROM cnt"
            .to_owned();
        // `Some("")` is PocketBase's public rule (nil would be superuser-only).
        view.list_rule = Some(String::new());
        view.view_rule = Some(String::new());
        app.save_collection(&mut view, None)
            .await
            .expect("save view collection");
    }

    async fn public_base(app: &App) {
        let mut collection = Collection::new_base("fast_items");
        collection.list_rule = Some(String::new());
        app.save_collection(&mut collection, None)
            .await
            .expect("save base collection");
    }

    fn get(uri: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
            .body(Body::empty())
            .expect("request")
    }

    async fn send(router: Router, uri: &str) -> (StatusCode, Value) {
        let response = router.oneshot(get(uri)).await.expect("send");
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (status, serde_json::from_slice(&body).expect("json body"))
    }

    #[tokio::test]
    async fn list_query_timeout_returns_go_bad_request_envelope() {
        let (app, dir) = test_app(Duration::from_millis(150)).await;
        slow_view(&app).await;
        public_base(&app).await;
        let router = crate::router::router(Arc::new(app));

        let (status, body) = send(router.clone(), "/api/collections/slow_view/records").await;
        // Go v0.42.3: `firstApiError(err, e.BadRequestError("", err))`.
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(body["status"], 400);
        assert_eq!(
            body["message"],
            "Something went wrong while processing your request."
        );
        assert_eq!(body["data"], json!({}));

        // A normal list still works on the same server right afterwards.
        let (status, body) = send(router, "/api/collections/fast_items/records").await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["totalItems"], 0);
        assert_eq!(body["items"], json!([]));

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn view_query_timeout_returns_go_not_found_envelope() {
        let (app, dir) = test_app(Duration::from_millis(150)).await;
        slow_view(&app).await;
        let router = crate::router::router(Arc::new(app));

        let (status, body) = send(router, "/api/collections/slow_view/records/1999999").await;
        // Go's `recordFetchError` normalizes the failed fetch to 404.
        assert_eq!(status, StatusCode::NOT_FOUND, "{body:?}");
        assert_eq!(body["status"], 404);
        assert_eq!(body["message"], "The requested resource wasn't found.");
        assert_eq!(body["data"], json!({}));

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}

/// Relation `cascadeDelete` coverage for the record delete path.
///
/// The expected semantics were captured from the PocketBase v0.42.3 Go oracle
/// (see the lane report): deleting a record first removes it, then walks the
/// referencing relations sorted by collection name and recursively deletes
/// (or unsets) dependent records inside the same transaction.
#[cfg(test)]
mod cascade_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use axum::body::Body;
    use axum::http::StatusCode;
    use ferrobase_realtime::{Client, Message};
    use ferrobase_schema::Field;
    use serde_json::{Value, json};
    use tokio::sync::mpsc;

    use super::*;

    /// Bootstraps a throw-away app in a unique temp directory.
    async fn test_app() -> App {
        static NEXT: AtomicU64 = AtomicU64::new(0);

        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-api-records-cascade-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            id
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap app");
        app
    }

    fn base_collection(name: &str, fields: Vec<Field>) -> Collection {
        let mut collection = Collection::new_base(name);
        for field in fields {
            collection.add_field(field);
        }
        collection
    }

    async fn save_collection(app: &App, mut collection: Collection) -> Collection {
        app.save_collection(&mut collection, None)
            .await
            .expect("save collection");
        collection
    }

    /// Inserts a record directly (no HTTP) and returns its id.
    async fn insert_record(app: &App, collection: &Collection, data: Value) -> String {
        let data = data.as_object().cloned().expect("object record");
        let id = data
            .get("id")
            .and_then(Value::as_str)
            .expect("record id")
            .to_owned();
        let statement = insert_statement(collection, &data).expect("insert statement");
        let values = dbx_bind_values(&statement);
        let sql = statement.sql;
        app.db()
            .with_write(move |conn| {
                conn.execute(&sql, params_from_iter(values.iter()))?;
                Ok(())
            })
            .await
            .expect("insert record");
        id
    }

    async fn superuser_token(app: &App, id: &str) -> String {
        let superusers = app
            .collection("_superusers")
            .expect("superusers collection");
        let token_key = format!("tokenkey_{id}");
        insert_record(
            app,
            &superusers,
            json!({
                "id": id,
                "email": format!("{id}@example.com"),
                "emailVisibility": false,
                "verified": true,
                "tokenKey": token_key,
                "password": "",
                "created": now_timestamp(),
                "updated": now_timestamp(),
            }),
        )
        .await;
        let secret = superusers
            .options
            .as_auth()
            .expect("auth options")
            .auth_token
            .secret
            .clone();
        let claims = ferrobase_auth::jwt::auth_claims(id.to_owned(), superusers.id.clone());
        ferrobase_auth::jwt::sign_for(
            claims,
            &format!("{token_key}{secret}"),
            std::time::Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .expect("sign superuser token")
    }

    fn delete_request(collection: &str, id: &str, token: &str) -> axum::http::Request<Body> {
        axum::http::Request::builder()
            .method("DELETE")
            .uri(format!("/api/collections/{collection}/records/{id}"))
            .header(axum::http::header::AUTHORIZATION, token)
            .body(Body::empty())
            .expect("delete request")
    }

    async fn send(
        router: &axum::Router,
        request: axum::http::Request<Body>,
    ) -> (StatusCode, Value) {
        use tower::ServiceExt;
        let response = router.clone().oneshot(request).await.expect("request");
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let body = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).expect("json body")
        };
        (status, body)
    }

    async fn count_rows(app: &App, table: &str) -> i64 {
        let table = quote_identifier(table);
        app.db()
            .with_conn(move |conn| {
                conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
            })
            .await
            .expect("count rows")
    }

    async fn row_field(app: &App, table: &str, id: &str, column: &str) -> String {
        let table = quote_identifier(table);
        let column = quote_identifier(column);
        let id = id.to_owned();
        app.db()
            .with_conn(move |conn| {
                conn.query_row(
                    &format!("SELECT {column} FROM {table} WHERE id = ?1"),
                    [id],
                    |row| row.get(0),
                )
            })
            .await
            .expect("row field")
    }

    fn storage_dir(app: &App, collection_id: &str, record_id: &str) -> std::path::PathBuf {
        ferrobase_files::storage_root(&app.config().data_dir)
            .join(collection_id)
            .join(record_id)
    }

    fn write_storage_file(app: &App, collection_id: &str, record_id: &str, name: &str) {
        let dir = storage_dir(app, collection_id, record_id);
        std::fs::create_dir_all(&dir).expect("storage dir");
        std::fs::write(dir.join(name), b"cascade file").expect("storage file");
    }

    struct TestClient {
        receiver: mpsc::UnboundedReceiver<Message>,
    }

    impl TestClient {
        fn drain(&mut self) -> Vec<(String, Value)> {
            let mut messages = Vec::new();
            while let Ok(message) = self.receiver.try_recv() {
                let data = serde_json::from_slice(&message.data).expect("record payload json");
                messages.push((message.name.clone(), data));
            }
            messages
        }
    }

    fn register_client(app: &App, subscriptions: &[&str]) -> TestClient {
        let client = Client::new().shared();
        client.subscribe(subscriptions.iter().copied());
        let receiver = client.take_receiver().expect("receiver");
        app.realtime_broker().register(Arc::clone(&client));
        TestClient { receiver }
    }

    fn relation(name: &str, collection_id: &str, max_select: i64, cascade: bool) -> Field {
        Field::relation(name, collection_id, max_select)
            .with_option("cascadeDelete", json!(cascade))
    }

    /// A post -> comment cascade: deleting the post removes the comment.
    #[tokio::test]
    async fn single_relation_cascade_deletes_dependents() {
        let app = test_app().await;
        let posts = save_collection(
            &app,
            base_collection("cascade_posts", vec![Field::text("title")]),
        )
        .await;
        let comments = save_collection(
            &app,
            base_collection(
                "cascade_comments",
                vec![Field::text("title"), relation("parent", &posts.id, 1, true)],
            ),
        )
        .await;

        let p1 = insert_record(
            &app,
            &posts,
            json!({"id": "cascp0000000001", "title": "p1"}),
        )
        .await;
        let p2 = insert_record(
            &app,
            &posts,
            json!({"id": "cascp0000000002", "title": "p2"}),
        )
        .await;
        let c1 = insert_record(
            &app,
            &comments,
            json!({"id": "cascc0000000001", "title": "c1", "parent": p1}),
        )
        .await;
        let c2 = insert_record(
            &app,
            &comments,
            json!({"id": "cascc0000000002", "title": "c2", "parent": p2}),
        )
        .await;

        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let token = superuser_token(&app, "su_cascade_001").await;

        let (status, body) = send(&router, delete_request("cascade_posts", &p1, &token)).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");

        assert_eq!(count_rows(&app, "cascade_posts").await, 1);
        assert_eq!(count_rows(&app, "cascade_comments").await, 1);
        let remaining = row_field(&app, "cascade_comments", &c2, "parent").await;
        assert_eq!(remaining, p2);
        let _ = c1;
    }

    /// Multi-value cascades only delete a dependent once *that* field has no
    /// other reference left; non-cascade fields unset the value instead.
    #[tokio::test]
    async fn multi_relation_cascade_keeps_records_with_other_references() {
        let app = test_app().await;
        let targets = save_collection(
            &app,
            base_collection("cascade_targets", vec![Field::text("title")]),
        )
        .await;
        let refs = save_collection(
            &app,
            base_collection(
                "cascade_refs",
                vec![Field::text("title"), relation("refs", &targets.id, 5, true)],
            ),
        )
        .await;
        let keep = save_collection(
            &app,
            base_collection(
                "cascade_keep",
                vec![
                    Field::text("title"),
                    relation("parent", &targets.id, 1, false),
                ],
            ),
        )
        .await;
        let two = save_collection(
            &app,
            base_collection(
                "cascade_two",
                vec![
                    Field::text("title"),
                    relation("r1", &targets.id, 1, true),
                    relation("r2", &targets.id, 1, true),
                ],
            ),
        )
        .await;

        let a1 = insert_record(
            &app,
            &targets,
            json!({"id": "casct0000000001", "title": "a1"}),
        )
        .await;
        let a2 = insert_record(
            &app,
            &targets,
            json!({"id": "casct0000000002", "title": "a2"}),
        )
        .await;
        insert_record(
            &app,
            &refs,
            json!({"id": "cascm0000000001", "title": "m1", "refs": [a1]}),
        )
        .await;
        let m2 = insert_record(
            &app,
            &refs,
            json!({"id": "cascm0000000002", "title": "m2", "refs": [a1, a2]}),
        )
        .await;
        let k1 = insert_record(
            &app,
            &keep,
            json!({"id": "casck0000000001", "title": "k1", "parent": a1}),
        )
        .await;
        let t1 = insert_record(
            &app,
            &two,
            json!({"id": "casct2000000001", "title": "t1", "r1": a1, "r2": a2}),
        )
        .await;

        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let token = superuser_token(&app, "su_cascade_002").await;

        let (status, body) = send(&router, delete_request("cascade_targets", &a1, &token)).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");

        // M1 had only A1 -> cascade-deleted. M2 keeps its remaining reference.
        assert_eq!(
            row_field(&app, "cascade_refs", &m2, "refs").await,
            format!(r#"["{a2}"]"#)
        );
        assert_eq!(count_rows(&app, "cascade_refs").await, 1);
        // K1 is not a cascade field: the id is unset like Go's SaveNoValidate.
        assert_eq!(row_field(&app, "cascade_keep", &k1, "parent").await, "");
        // T1 had r1 empty after the removal, so it is cascade-deleted even
        // though r2 still referenced A2 (Go checks the current field only).
        assert_eq!(count_rows(&app, "cascade_two").await, 0);
        assert_eq!(row_field(&app, "cascade_targets", &a2, "title").await, "a2");
        let _ = t1;
    }

    /// Self relations recurse through the chain and an A <-> B cycle stops
    /// because the record is removed before its references are scanned.
    #[tokio::test]
    async fn self_relation_chain_and_cross_collection_cycle_terminate() {
        let app = test_app().await;
        let self_coll = save_collection(
            &app,
            base_collection("cascade_self", vec![Field::text("title")]),
        )
        .await;
        let mut self_coll_next = self_coll.clone();
        self_coll_next.add_field(relation("parent", &self_coll.id, 1, true));
        let self_coll = app
            .save_collection(&mut self_coll_next, Some(&self_coll))
            .await
            .map(|()| self_coll_next)
            .expect("add self relation");

        let s0 = insert_record(
            &app,
            &self_coll,
            json!({"id": "cascs0000000001", "title": "s0"}),
        )
        .await;
        let s1 = insert_record(
            &app,
            &self_coll,
            json!({"id": "cascs0000000002", "title": "s1", "parent": s0}),
        )
        .await;
        insert_record(
            &app,
            &self_coll,
            json!({"id": "cascs0000000003", "title": "s2", "parent": s1}),
        )
        .await;

        let x = save_collection(
            &app,
            base_collection("cascade_x", vec![Field::text("title")]),
        )
        .await;
        let y = save_collection(
            &app,
            base_collection("cascade_y", vec![Field::text("title")]),
        )
        .await;
        let mut x_next = x.clone();
        x_next.add_field(relation("parent", &y.id, 1, true));
        let x = app
            .save_collection(&mut x_next, Some(&x))
            .await
            .map(|()| x_next)
            .expect("add x relation");
        let mut y_next = y.clone();
        y_next.add_field(relation("parent", &x.id, 1, true));
        let y = app
            .save_collection(&mut y_next, Some(&y))
            .await
            .map(|()| y_next)
            .expect("add y relation");

        let x1 = insert_record(&app, &x, json!({"id": "cascx0000000001", "title": "x1"})).await;
        let x2 = insert_record(&app, &x, json!({"id": "cascx0000000002", "title": "x2"})).await;
        let y1 = insert_record(
            &app,
            &y,
            json!({"id": "cascy0000000001", "title": "y1", "parent": x1}),
        )
        .await;
        // X1 <-> Y1 cycle, and X2 also points at Y1.
        app.db()
            .with_write({
                let x = quote_identifier(&x.name);
                let x1 = x1.clone();
                let y1 = y1.clone();
                move |conn| {
                    conn.execute(
                        &format!("UPDATE {x} SET parent = ?1 WHERE id = ?2"),
                        rusqlite::params![y1, x1],
                    )
                }
            })
            .await
            .expect("make cycle");
        app.db()
            .with_write({
                let x = quote_identifier(&x.name);
                let x2 = x2.clone();
                let y1 = y1.clone();
                move |conn| {
                    conn.execute(
                        &format!("UPDATE {x} SET parent = ?1 WHERE id = ?2"),
                        rusqlite::params![y1, x2],
                    )
                }
            })
            .await
            .expect("point x2 at y1");

        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let token = superuser_token(&app, "su_cascade_003").await;

        let (status, body) = send(&router, delete_request("cascade_self", &s0, &token)).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");
        assert_eq!(count_rows(&app, "cascade_self").await, 0);

        let (status, body) = send(&router, delete_request("cascade_x", &x1, &token)).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");
        // X1 -> Y1 -> X2 chain: all three are gone without infinite recursion.
        assert_eq!(count_rows(&app, "cascade_x").await, 0);
        assert_eq!(count_rows(&app, "cascade_y").await, 0);
    }

    /// A required relation without `cascadeDelete` aborts the whole cascade
    /// (including records that were already cascade-deleted deeper in the
    /// tree) and returns Go's 400 envelope.
    #[tokio::test]
    async fn required_reference_rolls_back_the_whole_cascade() {
        let app = test_app().await;
        let posts = save_collection(
            &app,
            base_collection("cascade_block_posts", vec![Field::text("title")]),
        )
        .await;
        let comments = save_collection(
            &app,
            base_collection(
                "cascade_block_comments",
                vec![Field::text("title"), relation("parent", &posts.id, 1, true)],
            ),
        )
        .await;
        let reviews = save_collection(
            &app,
            base_collection(
                "cascade_block_reviews",
                vec![
                    Field::text("title"),
                    relation("parent", &comments.id, 1, true),
                ],
            ),
        )
        .await;
        let required = save_collection(
            &app,
            base_collection(
                "cascade_block_required",
                vec![
                    Field::text("title"),
                    relation("parent", &comments.id, 1, false).with_required(true),
                ],
            ),
        )
        .await;

        let post = insert_record(
            &app,
            &posts,
            json!({"id": "cascbp000000001", "title": "post"}),
        )
        .await;
        let comment = insert_record(
            &app,
            &comments,
            json!({"id": "cascbc000000001", "title": "comment", "parent": post}),
        )
        .await;
        let _review = insert_record(
            &app,
            &reviews,
            json!({"id": "cascbr000000001", "title": "review", "parent": comment}),
        )
        .await;
        let blocker = insert_record(
            &app,
            &required,
            json!({"id": "cascbq000000001", "title": "blocker", "parent": comment}),
        )
        .await;

        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let token = superuser_token(&app, "su_cascade_004").await;

        let (status, body) = send(
            &router,
            delete_request("cascade_block_posts", &post, &token),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(
            body["message"],
            "Failed to delete record. Make sure that the record is not part of a required relation reference."
        );
        assert_eq!(count_rows(&app, "cascade_block_posts").await, 1);
        assert_eq!(count_rows(&app, "cascade_block_comments").await, 1);
        assert_eq!(count_rows(&app, "cascade_block_reviews").await, 1);
        assert_eq!(count_rows(&app, "cascade_block_required").await, 1);

        // Removing the blocker lets the same delete fully cascade.
        app.db()
            .with_write({
                let table = quote_identifier("cascade_block_required");
                let id = blocker.clone();
                move |conn| conn.execute(&format!("DELETE FROM {table} WHERE id = ?1"), [id])
            })
            .await
            .expect("delete blocker");
        let (status, body) = send(
            &router,
            delete_request("cascade_block_posts", &post, &token),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");
        assert_eq!(count_rows(&app, "cascade_block_posts").await, 0);
        assert_eq!(count_rows(&app, "cascade_block_comments").await, 0);
        assert_eq!(count_rows(&app, "cascade_block_reviews").await, 0);
    }

    /// Deleting an auth record as part of a cascade removes its auxiliary
    /// `_mfas`/`_otps`/`_authOrigins`/`_externalAuths` rows in the same
    /// transaction (Go's generic `recordRefHooks`).
    #[tokio::test]
    async fn cascade_into_auth_collection_cleans_side_tables() {
        let app = test_app().await;
        let posts = save_collection(
            &app,
            base_collection("cascade_auth_posts", vec![Field::text("title")]),
        )
        .await;
        let mut auth = Collection::new_auth("cascade_auth_members");
        auth.add_field(relation("parent", &posts.id, 1, true));
        let auth = save_collection(&app, auth).await;

        let post = insert_record(
            &app,
            &posts,
            json!({"id": "cascap000000001", "title": "post"}),
        )
        .await;
        let member = insert_record(
            &app,
            &auth,
            json!({
                "id": "cascam000000001",
                "email": "member@example.com",
                "emailVisibility": false,
                "verified": true,
                "tokenKey": "token-key-member",
                "password": "",
                "parent": post,
                "created": now_timestamp(),
                "updated": now_timestamp(),
            }),
        )
        .await;
        app.db()
            .with_write({
                let member = member.clone();
                let auth_id = auth.id.clone();
                move |conn| {
                    let now = now_timestamp();
                    conn.execute(
                        "INSERT INTO `_mfas` (id, collectionRef, recordRef, method, created, updated)
                         VALUES ('cascamfa0000001', ?1, ?2, 'password', ?3, ?3)",
                        rusqlite::params![auth_id, member, now],
                    )?;
                    conn.execute(
                        "INSERT INTO `_authOrigins` (id, collectionRef, recordRef, fingerprint, created, updated)
                         VALUES ('cascaaorig00001', ?1, ?2, 'fp', ?3, ?3)",
                        rusqlite::params![auth_id, member, now],
                    )
                }
            })
            .await
            .expect("seed side rows");

        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let token = superuser_token(&app, "su_cascade_005").await;

        let (status, body) =
            send(&router, delete_request("cascade_auth_posts", &post, &token)).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");
        assert_eq!(count_rows(&app, "cascade_auth_members").await, 0);
        assert_eq!(
            app.db()
                .with_conn({
                    let member = member.clone();
                    move |conn| {
                        conn.query_row(
                            "SELECT COUNT(*) FROM `_mfas` WHERE recordRef = ?1",
                            [member],
                            |row| row.get::<_, i64>(0),
                        )
                    }
                })
                .await
                .expect("count mfas"),
            0
        );
    }

    /// The realtime `delete` events for a cascade arrive in Go's after-success
    /// registration order: a record's event follows its dependents, and an
    /// unset reference emits an `update` at the point it is saved.
    #[tokio::test]
    async fn cascade_emits_post_order_delete_events_and_update_events() {
        let app = test_app().await;
        let public = |mut collection: Collection| {
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        };
        let posts = save_collection(
            &app,
            public(base_collection(
                "cascade_events_posts",
                vec![Field::text("title")],
            )),
        )
        .await;
        let comments = save_collection(
            &app,
            public(base_collection(
                "cascade_events_comments",
                vec![Field::text("title"), relation("parent", &posts.id, 1, true)],
            )),
        )
        .await;
        let replies = save_collection(
            &app,
            public(base_collection(
                "cascade_events_replies",
                vec![
                    Field::text("title"),
                    relation("parent", &comments.id, 1, true),
                ],
            )),
        )
        .await;
        let keep = save_collection(
            &app,
            public(base_collection(
                "cascade_events_keep",
                vec![
                    Field::text("title"),
                    relation("parent", &posts.id, 1, false),
                ],
            )),
        )
        .await;

        let post = insert_record(
            &app,
            &posts,
            json!({"id": "cascop000000001", "title": "post"}),
        )
        .await;
        let comment = insert_record(
            &app,
            &comments,
            json!({"id": "cascoc000000001", "title": "comment", "parent": post}),
        )
        .await;
        let reply = insert_record(
            &app,
            &replies,
            json!({"id": "cascor000000001", "title": "reply", "parent": comment}),
        )
        .await;
        let kept = insert_record(
            &app,
            &keep,
            json!({"id": "cascok000000001", "title": "kept", "parent": post}),
        )
        .await;

        let mut client = register_client(
            &app,
            &[
                "cascade_events_posts/*",
                "cascade_events_comments/*",
                "cascade_events_replies/*",
                "cascade_events_keep/*",
            ],
        );

        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let token = superuser_token(&app, "su_cascade_006").await;

        let (status, body) = send(
            &router,
            delete_request("cascade_events_posts", &post, &token),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");

        let messages = client.drain();
        let summary: Vec<(String, Value)> = messages
            .iter()
            .map(|(name, data)| {
                (
                    name.split('/').next().unwrap_or_default().to_owned(),
                    data["action"].clone(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("cascade_events_replies".to_owned(), json!("delete")),
                ("cascade_events_comments".to_owned(), json!("delete")),
                ("cascade_events_keep".to_owned(), json!("update")),
                ("cascade_events_posts".to_owned(), json!("delete")),
            ],
            "{messages:?}"
        );
        // The update payload reflects the persisted unset value.
        let update = messages
            .iter()
            .find(|(name, _)| name.starts_with("cascade_events_keep/"))
            .expect("update event");
        assert_eq!(update.1["record"]["parent"], "");
        assert_eq!(update.1["record"]["id"], kept);
        let delete = messages
            .iter()
            .find(|(name, _)| name.starts_with("cascade_events_replies/"))
            .expect("reply delete event");
        assert_eq!(delete.1["record"]["id"], reply);
    }

    /// Storage directories of every deleted record are removed only after a
    /// successful commit; a rolled-back batch keeps them.
    #[tokio::test]
    async fn cascade_cleans_storage_dirs_after_commit_only() {
        let app = test_app().await;
        let posts = save_collection(
            &app,
            base_collection("cascade_files_posts", vec![Field::text("title")]),
        )
        .await;
        let attachments = save_collection(
            &app,
            base_collection(
                "cascade_files_attachments",
                vec![
                    Field::text("title"),
                    relation("parent", &posts.id, 1, true),
                    Field::file("doc", 1024),
                ],
            ),
        )
        .await;

        let post = insert_record(
            &app,
            &posts,
            json!({"id": "cascfp000000001", "title": "post"}),
        )
        .await;
        let attachment = insert_record(
            &app,
            &attachments,
            json!({"id": "cascfa000000001", "title": "attachment", "parent": post, "doc": ["file.txt"]}),
        )
        .await;
        write_storage_file(&app, &attachments.id, &attachment, "file.txt");

        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let token = superuser_token(&app, "su_cascade_007").await;

        // Rolled-back transaction: the delete succeeds inside the scope, but
        // the rollback restores the rows and the storage files.
        let transaction = app
            .db()
            .begin_transaction_scope()
            .await
            .expect("begin transaction");
        let effects = RealtimeEffectQueue::new();
        let (response, posts_inside, attachments_inside) = effects
            .scope(transaction.run(async {
                let response = send(
                    &router,
                    delete_request("cascade_files_posts", &post, &token),
                )
                .await;
                // Inside the transaction the cascade is visible through the
                // scoped connection.
                let posts = count_rows(&app, "cascade_files_posts").await;
                let attachments = count_rows(&app, "cascade_files_attachments").await;
                (response, posts, attachments)
            }))
            .await;
        assert_eq!(response.0, StatusCode::NO_CONTENT, "{response:?}");
        assert_eq!(posts_inside, 0);
        assert_eq!(attachments_inside, 0);
        transaction.rollback().expect("rollback");
        effects.discard();

        assert_eq!(count_rows(&app, "cascade_files_posts").await, 1);
        assert_eq!(count_rows(&app, "cascade_files_attachments").await, 1);
        assert!(
            storage_dir(&app, &attachments.id, &attachment).exists(),
            "rollback must keep the record storage directory"
        );

        // Committed transaction: rows and storage files are gone.
        let transaction = app
            .db()
            .begin_transaction_scope()
            .await
            .expect("begin transaction");
        let effects = RealtimeEffectQueue::new();
        let response = effects
            .scope(transaction.run(async {
                send(
                    &router,
                    delete_request("cascade_files_posts", &post, &token),
                )
                .await
            }))
            .await;
        assert_eq!(response.0, StatusCode::NO_CONTENT, "{response:?}");
        transaction.commit().expect("commit");
        effects.flush(&app).await;

        assert_eq!(count_rows(&app, "cascade_files_posts").await, 0);
        assert_eq!(count_rows(&app, "cascade_files_attachments").await, 0);
        assert!(
            !storage_dir(&app, &attachments.id, &attachment).exists(),
            "committed cascade must delete the record storage directory"
        );
    }

    /// A cascade-deleted record that is referenced by another required
    /// relation fails the top-level delete even when it is deeper in the tree.
    #[tokio::test]
    async fn deep_required_reference_aborts_the_parent_delete() {
        let app = test_app().await;
        let posts = save_collection(
            &app,
            base_collection("cascade_deep_posts", vec![Field::text("title")]),
        )
        .await;
        let comments = save_collection(
            &app,
            base_collection(
                "cascade_deep_comments",
                vec![Field::text("title"), relation("parent", &posts.id, 1, true)],
            ),
        )
        .await;
        let pins = save_collection(
            &app,
            base_collection(
                "cascade_deep_pins",
                vec![
                    Field::text("title"),
                    relation("parent", &comments.id, 1, false).with_required(true),
                ],
            ),
        )
        .await;

        let post = insert_record(
            &app,
            &posts,
            json!({"id": "cascdp000000001", "title": "post"}),
        )
        .await;
        let comment = insert_record(
            &app,
            &comments,
            json!({"id": "cascdc000000001", "title": "comment", "parent": post}),
        )
        .await;
        insert_record(
            &app,
            &pins,
            json!({"id": "cascdq000000001", "title": "pin", "parent": comment}),
        )
        .await;

        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let token = superuser_token(&app, "su_cascade_008").await;

        let (status, body) =
            send(&router, delete_request("cascade_deep_posts", &post, &token)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(count_rows(&app, "cascade_deep_posts").await, 1);
        assert_eq!(count_rows(&app, "cascade_deep_comments").await, 1);
    }

    #[tokio::test]
    async fn http_client_filter_and_sort_apply_joined_collection_list_rule() {
        let app = test_app().await;
        let authors = save_collection(&app, {
            let mut collection = base_collection("join_rule_authors", vec![Field::text("name")]);
            // Non-empty joined list rule: only Alice is visible to guests.
            collection.list_rule = Some("name = 'Alice'".to_owned());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        let posts = save_collection(&app, {
            let mut collection = base_collection(
                "join_rule_posts",
                vec![
                    Field::text("title"),
                    Field::relation("author", &authors.id, 1),
                ],
            );
            collection.list_rule = Some(String::new());
            collection.view_rule = Some(String::new());
            collection
        })
        .await;
        insert_record(
            &app,
            &authors,
            json!({"id": "joinruleau01", "name": "Alice"}),
        )
        .await;
        insert_record(&app, &authors, json!({"id": "joinruleau02", "name": "Bob"})).await;
        insert_record(
            &app,
            &posts,
            json!({"id": "joinrulepo01", "title": "one", "author": "joinruleau01"}),
        )
        .await;
        insert_record(
            &app,
            &posts,
            json!({"id": "joinrulepo02", "title": "two", "author": "joinruleau02"}),
        )
        .await;

        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let token = superuser_token(&app, "su_join_rule_01").await;
        let get = |uri: &str, authorization: Option<&str>| {
            let mut builder = axum::http::Request::builder().uri(uri);
            if let Some(token) = authorization {
                builder = builder.header(axum::http::header::AUTHORIZATION, token);
            }
            builder.body(Body::empty()).expect("get request")
        };

        // The client filter joins `join_rule_authors`; the joined collection's
        // non-empty list rule is ANDed into the comparison, so Bob (invisible
        // to guests) cannot satisfy `author.name = 'Bob'`.
        let (status, body) = send(
            &router,
            get(
                "/api/collections/join_rule_posts/records?perPage=50&sort=id&filter=author.name%3D%27Alice%27",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["totalItems"], 1, "{body:?}");
        assert_eq!(body["items"][0]["id"], "joinrulepo01");

        let (status, body) = send(
            &router,
            get(
                "/api/collections/join_rule_posts/records?perPage=50&sort=id&filter=author.name%3D%27Bob%27",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["totalItems"], 0, "{body:?}");

        // Sort joins register the same rule: a guest `sort=author.name`
        // excludes the post whose author is not visible.
        let (status, body) = send(
            &router,
            get(
                "/api/collections/join_rule_posts/records?perPage=50&sort=author.name",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["totalItems"], 1, "{body:?}");
        assert_eq!(body["items"][0]["id"], "joinrulepo01");

        // Superusers resolve sorts with `allowHiddenFields=true`, so no joined
        // list-rule constraint is registered.
        let (status, body) = send(
            &router,
            get(
                "/api/collections/join_rule_posts/records?perPage=50&sort=author.name",
                Some(&token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["totalItems"], 2, "{body:?}");
    }
}

/// The create pipeline's single hook/model hydration point.
///
/// The create write path keeps `Map<String, Value>` as its storage
/// representation (SQL parameters, file bookkeeping and the response), but the
/// `on_record_create*` and `on_model_*` hooks consume the authoritative
/// [`Record`]. These tests pin that the record is hydrated once from the
/// prepared submitted values and then kept in sync with the values the pipeline
/// fills into the storage map after the `on_record_create` slot.
#[cfg(test)]
mod create_hook_record_tests {
    use super::*;

    fn collection() -> Collection {
        let mut collection = Collection::new_base("create_hook_record");
        collection.add_field(Field::text("title"));
        collection.add_field(Field::number("score"));
        collection.add_field(Field::autodate_created("created"));
        collection
    }

    #[test]
    fn create_hook_record_carries_submitted_values_and_prepared_updates() {
        let collection = collection();
        let mut data = Map::new();
        data.insert("id".to_owned(), json!("hookrecord01"));
        data.insert("title".to_owned(), json!("submitted"));
        data.insert("score".to_owned(), json!(42));

        // One Record-aware merge for the whole hook/validation phase: the
        // submitted values are loaded into the record and the storage map is
        // derived from it.
        let outcome = merge_auth_record(
            &collection,
            Record::new(Arc::new(collection.clone())),
            data,
            None,
            true,
        );
        let mut record = Some(outcome.record);
        let mut data = outcome.data;
        {
            let record = record.as_ref().expect("hydrated hook record");
            assert_eq!(record.id(), "hookrecord01");
            assert_eq!(record.get_str("title"), "submitted");
            assert_eq!(record.get_i64("score"), 42);
            assert!(
                record.original_id().is_empty(),
                "the before-stage record is not a persisted snapshot"
            );
            assert!(
                !record
                    .json()
                    .as_object()
                    .expect("record json object")
                    .contains_key("created"),
                "the create hook runs before autodates are filled"
            );
        }

        // The pipeline fills the autodate in the storage map; the already
        // hydrated record is updated in place rather than hydrated again.
        if let Some(record) = record.as_mut() {
            // Simulate state set after hydration (e.g. a before-hook value):
            // syncing a prepared value must not re-hydrate the record and
            // discard it.
            record.set("title", "kept");
        }
        populate_autodate_values(&collection, &mut data, true);
        for field in &collection.fields {
            if field.field_type == FieldType::Autodate {
                sync_create_hook_record(&mut record, &data, &field.name);
            }
        }
        let record = record.expect("record is still the hydrated one");
        assert_eq!(record.json()["created"], data["created"]);
        assert_eq!(record.get_str("title"), "kept");
        assert_eq!(record.get_i64("score"), 42);
    }
}

/// The internal update pipeline's single existing/current hydration point.
///
/// `update_record_internal` loads the stored row through `query_one`, which
/// decodes it with [`Record::from_data`] (the loaded values also become the
/// record's original snapshot). That record is the authoritative
/// existing/current state the update hook envelope receives, and
/// [`update_merge_base`] derives the storage map from it; the auth
/// password/tokenKey merge, SQL parameters and the response keep working on
/// that `Map<String, Value>`.
#[cfg(test)]
mod update_record_merge_base_tests {
    use super::*;

    fn collection() -> Collection {
        let mut collection = Collection::new_base("update_merge_base");
        collection.add_field(Field::text("title"));
        collection.add_field(Field::number("score"));
        collection
    }

    #[test]
    fn existing_record_is_hydrated_once_and_reused_as_the_merge_base() {
        let collection = collection();
        // The decoded row `query_one` hands to `Record::from_data`.
        let mut row = Map::new();
        row.insert("id".to_owned(), json!("updaterec01"));
        row.insert("title".to_owned(), json!("stored"));
        row.insert("score".to_owned(), json!(7));
        // Unknown columns stay available on the record (PocketBase keeps the
        // `SELECT *` extras), so a partial update still merges over them.
        row.insert("legacy_column".to_owned(), json!("kept"));

        // One hydration for the whole update pipeline: the row is loaded as
        // the persisted existing/current record.
        let record =
            record_hooks::stored_record(&collection, &row).expect("hydrated existing record");
        assert_eq!(record.id(), "updaterec01");
        assert_eq!(record.original_id(), "updaterec01");
        assert_eq!(record.get_str("title"), "stored");
        assert_eq!(record.get_i64("score"), 7);

        // The storage merge base is derived from that same record, so the
        // validation input still sees the equivalent existing values.
        let mut merged = update_merge_base(&record);
        let mut expected = Map::new();
        expected.insert("id".to_owned(), json!("updaterec01"));
        expected.insert("title".to_owned(), json!("stored"));
        expected.insert("score".to_owned(), json!(7));
        expected.insert("legacy_column".to_owned(), json!("kept"));
        assert_eq!(merged, expected);

        // The pipeline mutates only the derived map (auth restore, patch,
        // autodates). The existing/current record must not be re-hydrated or
        // reset by that.
        merged.insert("title".to_owned(), json!("patched"));
        merged.insert("score".to_owned(), json!(9));
        assert_eq!(record.get_str("title"), "stored");
        assert_eq!(record.get_i64("score"), 7);
        assert_eq!(record.original_id(), "updaterec01");
        assert!(
            record.changed_fields().is_empty(),
            "deriving/mutating the merge base must not touch the record state"
        );
    }
}

/// The internal update pipeline's PocketBase `app.Save` hook envelope.
///
/// The OAuth2 flow updates an existing record with `app.Save`, which fires
/// `OnModelUpdate` → `OnModelValidate` → `OnModelUpdateExecute` →
/// `OnModelAfterUpdateSuccess` (or `OnModelAfterUpdateError`). PocketBase's
/// record hooks are Record proxies of those model events, so Ferrobase fires
/// both event families at the same points the HTTP update path uses.
#[cfg(test)]
mod internal_update_hooks_tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    type Log = Arc<Mutex<Vec<String>>>;

    /// Bootstraps a throw-away app in a unique temp directory.
    async fn test_app() -> App {
        static NEXT: AtomicU64 = AtomicU64::new(0);

        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-api-records-update-hooks-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            id
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap app");
        app
    }

    async fn public_collection(app: &App, name: &str) -> Collection {
        let mut collection = Collection::new_base(name);
        collection.add_field(Field::text("title"));
        app.save_collection(&mut collection, None)
            .await
            .expect("save collection");
        collection
    }

    fn row(id: &str, title: &str) -> Map<String, Value> {
        let mut data = Map::new();
        data.insert("id".to_owned(), json!(id));
        data.insert("title".to_owned(), json!(title));
        data
    }

    /// Inserts a row directly (no HTTP and no create hooks).
    async fn seed_row(app: &App, collection: &Collection, data: Map<String, Value>) {
        let statement = insert_statement(collection, &data).expect("insert statement");
        let values = dbx_bind_values(&statement);
        let sql = statement.sql;
        app.db()
            .with_write(move |conn| conn.execute(&sql, params_from_iter(values.iter())))
            .await
            .expect("seed row");
    }

    async fn stored_title(app: &App, collection: &Collection, id: &str) -> String {
        let collection = collection.clone();
        let id = id.to_owned();
        app.db()
            .with_conn(move |conn| query_one_by_id(conn, &collection, &id))
            .await
            .expect("load row")
            .and_then(|row| row.get("title").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_default()
    }

    fn model_title(event: &ferrobase_core::ModelEvent) -> String {
        event
            .model
            .as_record()
            .map(|record| record.get_str("title"))
            .unwrap_or_default()
    }

    fn model_error_title(event: &ferrobase_core::ModelErrorEvent) -> String {
        event
            .model
            .as_record()
            .map(|record| record.get_str("title"))
            .unwrap_or_default()
    }

    fn bind_record_before(app: &mut App, log: &Log) {
        let log = Arc::clone(log);
        app.hooks_mut().on_record_update.bind(move |event| {
            let entry = format!(
                "record-before:{}:{}",
                event.record.get_str("title"),
                event
                    .record
                    .original()
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            );
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().unwrap().push(entry);
                Ok(())
            })
        });
    }

    fn bind_record_success(app: &mut App, log: &Log) {
        let log = Arc::clone(log);
        app.hooks_mut().on_record_update_success.bind(move |event| {
            let entry = format!("record-success:{}", event.record.get_str("title"));
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().unwrap().push(entry);
                Ok(())
            })
        });
    }

    fn bind_record_error(app: &mut App, log: &Log) {
        let log = Arc::clone(log);
        app.hooks_mut().on_record_update_error.bind(move |event| {
            let entry = format!("record-error:{}", event.record.get_str("title"));
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().unwrap().push(entry);
                Ok(())
            })
        });
    }

    macro_rules! bind_model_phase {
        ($app:expr, $log:expr, $hook:ident, $phase:expr) => {{
            let log = Arc::clone(&$log);
            $app.hooks_mut().$hook.bind(move |event| {
                let entry = format!("{}:{}", $phase, model_title(event));
                let log = Arc::clone(&log);
                Box::pin(async move {
                    use ferrobase_core::ChainEvent as _;
                    log.lock().unwrap().push(entry);
                    // Every lifecycle slot is a PocketBase chain: the observer
                    // must continue it or the save body is skipped.
                    event.next().await
                })
            });
        }};
    }

    macro_rules! bind_model_error_phase {
        ($app:expr, $log:expr, $hook:ident, $phase:expr) => {{
            let log = Arc::clone(&$log);
            $app.hooks_mut().$hook.bind(move |event| {
                let entry = format!("{}:{}", $phase, model_error_title(event));
                let log = Arc::clone(&log);
                Box::pin(async move {
                    log.lock().unwrap().push(entry);
                    Ok(())
                })
            });
        }};
    }

    #[tokio::test]
    async fn update_hook_envelope_runs_in_pocketbase_save_order() {
        let mut app = test_app().await;
        let collection = public_collection(&app, "internal_update_hooks").await;
        seed_row(&app, &collection, row("updrec000000001", "stored")).await;

        let log: Log = Arc::default();
        bind_record_before(&mut app, &log);
        bind_model_phase!(app, log, on_model_update, "model-before");
        bind_model_phase!(app, log, on_model_validate, "model-validate");
        bind_model_phase!(app, log, on_model_update_execute, "model-execute");
        bind_model_phase!(app, log, on_model_after_update_success, "model-success");
        bind_record_success(&mut app, &log);

        let mut patch = Map::new();
        patch.insert("title".to_owned(), json!("patched"));
        let updated = update_record_internal(&app, &collection, "updrec000000001", patch)
            .await
            .expect("internal update");

        // The before record is the existing row + patch (original snapshot
        // kept); the execute/success stages see the values that are written.
        // PocketBase binds the record success proxy at `-99` on the model
        // after-success chain (`core/record_model.go:184`), and
        // `tools/hook/hook.go:98-100` runs handlers by ascending priority, so
        // the record success slot lands before the model one.
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "record-before:patched:stored".to_owned(),
                "model-before:patched".to_owned(),
                "model-validate:patched".to_owned(),
                "model-execute:patched".to_owned(),
                "record-success:patched".to_owned(),
                "model-success:patched".to_owned(),
            ]
        );
        assert_eq!(updated["title"], json!("patched"));
        assert_eq!(updated["collectionName"], json!("internal_update_hooks"));
        assert_eq!(
            stored_title(&app, &collection, "updrec000000001").await,
            "patched"
        );
    }

    #[tokio::test]
    async fn record_before_rejection_skips_the_write_and_fires_error_slots() {
        let mut app = test_app().await;
        let collection = public_collection(&app, "internal_update_reject").await;
        seed_row(&app, &collection, row("updrec000000002", "stored")).await;

        let log: Log = Arc::default();
        app.hooks_mut().on_record_update.bind(|_event| {
            Box::pin(async { Err(ferrobase_core::Error::Hook("reject".to_owned())) })
        });
        bind_model_phase!(app, log, on_model_update, "model-before");
        bind_model_phase!(app, log, on_model_update_execute, "model-execute");
        bind_record_error(&mut app, &log);

        let mut patch = Map::new();
        patch.insert("title".to_owned(), json!("patched"));
        let error = update_record_internal(&app, &collection, "updrec000000002", patch)
            .await
            .expect_err("before hook rejects the update");

        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(error.message, "Failed to update record.");
        // Only the record error slot fires: no model stage and no write.
        assert_eq!(
            *log.lock().unwrap(),
            vec!["record-error:patched".to_owned()]
        );
        assert_eq!(
            stored_title(&app, &collection, "updrec000000002").await,
            "stored"
        );
    }

    #[tokio::test]
    async fn execute_error_fires_the_after_error_slots_and_skips_the_write() {
        let mut app = test_app().await;
        let collection = public_collection(&app, "internal_update_execute_error").await;
        seed_row(&app, &collection, row("updrec000000003", "stored")).await;

        let log: Log = Arc::default();
        bind_record_before(&mut app, &log);
        bind_model_phase!(app, log, on_model_update, "model-before");
        bind_model_phase!(app, log, on_model_validate, "model-validate");
        bind_model_phase!(app, log, on_model_update_execute, "model-execute");
        app.hooks_mut()
            .on_model_update_execute
            .bind(|_event| Box::pin(async { Err(ferrobase_core::Error::Hook("boom".to_owned())) }));
        bind_model_error_phase!(app, log, on_model_after_update_error, "model-error");
        bind_record_error(&mut app, &log);

        let mut patch = Map::new();
        patch.insert("title".to_owned(), json!("patched"));
        let error = update_record_internal(&app, &collection, "updrec000000003", patch)
            .await
            .expect_err("execute hook rejects the update");

        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(error.message, "Failed to update record.");
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "record-before:patched:stored".to_owned(),
                "model-before:patched".to_owned(),
                "model-validate:patched".to_owned(),
                "model-execute:patched".to_owned(),
                "record-error:patched".to_owned(),
                "model-error:patched".to_owned(),
            ]
        );
        assert_eq!(
            stored_title(&app, &collection, "updrec000000003").await,
            "stored"
        );
    }

    #[tokio::test]
    async fn no_hook_internal_update_keeps_the_same_result_map() {
        let app = test_app().await;
        let collection = public_collection(&app, "internal_update_plain").await;
        seed_row(&app, &collection, row("updrec000000004", "stored")).await;

        let mut patch = Map::new();
        patch.insert("title".to_owned(), json!("patched"));
        let updated = update_record_internal(&app, &collection, "updrec000000004", patch)
            .await
            .expect("internal update");

        assert_eq!(updated["id"], json!("updrec000000004"));
        assert_eq!(updated["title"], json!("patched"));
        assert_eq!(updated["collectionId"], json!(collection.id));
        assert_eq!(updated["collectionName"], json!(collection.name));
        assert_eq!(
            stored_title(&app, &collection, "updrec000000004").await,
            "patched"
        );
    }

    #[tokio::test]
    async fn auth_update_syncs_the_hashed_password_and_rotated_token_key() {
        let mut app = test_app().await;
        let mut collection = Collection::new_auth("internal_update_auth_hooks");
        app.save_collection(&mut collection, None)
            .await
            .expect("save auth collection");
        let mut data = Map::new();
        data.insert("id".to_owned(), json!("authrec00000001"));
        data.insert("email".to_owned(), json!("user@example.com"));
        data.insert("password".to_owned(), json!("stored-hash-placeholder"));
        data.insert("tokenKey".to_owned(), json!("storedtokenkey"));
        data.insert("verified".to_owned(), json!(false));
        seed_row(&app, &collection, data).await;

        // The execute stage must carry the values the SQL writes, not the
        // plaintext/key from the current-state slot.
        let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let captured = Arc::clone(&seen);
        app.hooks_mut().on_model_update_execute.bind(move |event| {
            let record = event.model.as_record();
            let password = record
                .map(|record| record.get_str("password"))
                .unwrap_or_default();
            let token_key = record
                .map(|record| record.get_str("tokenKey"))
                .unwrap_or_default();
            let captured = Arc::clone(&captured);
            Box::pin(async move {
                use ferrobase_core::ChainEvent as _;
                captured.lock().unwrap().push((password, token_key));
                event.next().await
            })
        });

        let mut patch = Map::new();
        patch.insert("password".to_owned(), json!("secret12345"));
        update_record_internal(&app, &collection, "authrec00000001", patch)
            .await
            .expect("internal auth update");

        let (password, token_key) = seen
            .lock()
            .unwrap()
            .first()
            .cloned()
            .expect("execute hook ran");
        let stored = load_raw_auth_columns(&app, &collection, "authrec00000001")
            .await
            .expect("load raw auth columns")
            .expect("auth row");
        assert_ne!(password, "secret12345");
        assert!(password.starts_with("$2"), "password is bcrypt-hashed");
        assert_eq!(
            password, stored.password,
            "execute payload matches the write"
        );
        assert_ne!(token_key, "storedtokenkey");
        assert_eq!(token_key, stored.token_key, "rotated key matches the write");
    }
}

/// The shared Record-aware auth password/tokenKey merge on the two internal
/// write paths (`create_record_internal` / `update_record_internal`).
///
/// These pin the Go `forms.RecordUpsert` + `onRecordSaveExecute` matrix: a
/// missing password keeps the stored hash, a password or email change rotates
/// `tokenKey`, the new password is stored as bcrypt, and an auth create still
/// requires both password fields.
#[cfg(test)]
mod internal_auth_merge_tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    async fn test_app() -> App {
        static NEXT: AtomicU64 = AtomicU64::new(0);

        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-api-records-auth-merge-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            id
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap app");
        app
    }

    async fn auth_collection(app: &App, name: &str) -> Collection {
        let mut collection = Collection::new_auth(name);
        // The internal create runs the real create handler, so an auth
        // collection needs a public create rule for the test to reach the
        // password-form validation.
        collection.create_rule = Some(String::new());
        app.save_collection(&mut collection, None)
            .await
            .expect("save auth collection");
        collection
    }

    async fn seed_auth_row(
        app: &App,
        collection: &Collection,
        id: &str,
        email: &str,
        password_hash: &str,
        token_key: &str,
    ) {
        let mut data = Map::new();
        data.insert("id".to_owned(), json!(id));
        data.insert("email".to_owned(), json!(email));
        data.insert("password".to_owned(), json!(password_hash));
        data.insert("tokenKey".to_owned(), json!(token_key));
        data.insert("verified".to_owned(), json!(false));
        let statement = insert_statement(collection, &data).expect("insert statement");
        let values = dbx_bind_values(&statement);
        let sql = statement.sql;
        app.db()
            .with_write(move |conn| conn.execute(&sql, params_from_iter(values.iter())))
            .await
            .expect("seed auth row");
    }

    async fn stored_auth(app: &App, collection: &Collection, id: &str) -> RawAuthColumns {
        load_raw_auth_columns(app, collection, id)
            .await
            .expect("load raw auth columns")
            .expect("auth row")
    }

    #[tokio::test]
    async fn update_without_password_keeps_hash_and_passes_required_validation() {
        let app = test_app().await;
        let collection = auth_collection(&app, "auth_merge_keep_password").await;
        let old_hash = ferrobase_auth::password::hash_password("oldpassword1").expect("hash");
        seed_auth_row(
            &app,
            &collection,
            "authkeep0000001",
            "keep@example.com",
            &old_hash,
            "stored-token-key-0123456789abcdef",
        )
        .await;

        let mut patch = Map::new();
        patch.insert("verified".to_owned(), json!(true));
        let updated = update_record_internal(&app, &collection, "authkeep0000001", patch)
            .await
            .expect("an update without a password still validates the stored hash");

        let stored = stored_auth(&app, &collection, "authkeep0000001").await;
        assert_eq!(
            stored.password, old_hash,
            "a missing password must keep the stored bcrypt hash"
        );
        assert_eq!(
            stored.token_key, "stored-token-key-0123456789abcdef",
            "no password/email change must keep the token key"
        );
        assert_eq!(updated["verified"], json!(true));
        assert!(
            updated.get("password").is_none() && updated.get("tokenKey").is_none(),
            "auth reads keep hiding password/tokenKey: {updated:?}"
        );
    }

    #[tokio::test]
    async fn password_change_stores_new_bcrypt_and_rotates_token_key() {
        let app = test_app().await;
        let collection = auth_collection(&app, "auth_merge_password_change").await;
        let old_hash = ferrobase_auth::password::hash_password("oldpassword1").expect("hash");
        seed_auth_row(
            &app,
            &collection,
            "authpwd00000001",
            "pwd@example.com",
            &old_hash,
            "stored-token-key-0123456789abcdef",
        )
        .await;

        let mut patch = Map::new();
        patch.insert("password".to_owned(), json!("newpassword2"));
        patch.insert("passwordConfirm".to_owned(), json!("newpassword2"));
        update_record_internal(&app, &collection, "authpwd00000001", patch)
            .await
            .expect("internal password update");

        let stored = stored_auth(&app, &collection, "authpwd00000001").await;
        assert_ne!(stored.password, old_hash);
        assert_ne!(stored.password, "newpassword2");
        assert!(
            stored.password.starts_with("$2"),
            "the new password is bcrypt-hashed"
        );
        assert!(ferrobase_auth::password::verify_password(
            "newpassword2",
            &stored.password
        ));
        assert!(
            !ferrobase_auth::password::verify_password("oldpassword1", &stored.password),
            "the old password no longer verifies"
        );
        assert_ne!(
            stored.token_key, "stored-token-key-0123456789abcdef",
            "a password change rotates tokenKey"
        );
    }

    #[tokio::test]
    async fn email_change_rotates_token_key_and_keeps_the_password_hash() {
        let app = test_app().await;
        let collection = auth_collection(&app, "auth_merge_email_change").await;
        let old_hash = ferrobase_auth::password::hash_password("oldpassword1").expect("hash");
        seed_auth_row(
            &app,
            &collection,
            "authemail000001",
            "before@example.com",
            &old_hash,
            "stored-token-key-0123456789abcdef",
        )
        .await;

        let mut patch = Map::new();
        patch.insert("email".to_owned(), json!("after@example.com"));
        let updated = update_record_internal(&app, &collection, "authemail000001", patch)
            .await
            .expect("internal email update");

        let stored = stored_auth(&app, &collection, "authemail000001").await;
        assert_eq!(stored.email, "after@example.com");
        assert_eq!(
            stored.password, old_hash,
            "an email change must not touch the password hash"
        );
        assert_ne!(
            stored.token_key, "stored-token-key-0123456789abcdef",
            "an email change rotates tokenKey"
        );
        assert_eq!(updated["email"], json!("after@example.com"));
    }

    #[tokio::test]
    async fn create_auth_requires_password_and_password_confirm() {
        let app = test_app().await;
        let collection = auth_collection(&app, "auth_merge_create_required").await;

        // A create requires both special auth password fields.
        let mut missing_both = Map::new();
        missing_both.insert("email".to_owned(), json!("new@example.com"));
        let error = create_record_internal(&app, &collection, missing_both, None, None)
            .await
            .expect_err("an auth create without a password must fail");
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(error.message, "Failed to create record.");
        assert_eq!(
            error.data["password"]["code"], "validation_required",
            "unexpected envelope: {:?}",
            error.data
        );
        assert_eq!(
            error.data["passwordConfirm"]["code"], "validation_required",
            "unexpected envelope: {:?}",
            error.data
        );

        // `passwordConfirm` is still required when only the password is sent.
        let mut missing_confirm = Map::new();
        missing_confirm.insert("email".to_owned(), json!("new@example.com"));
        missing_confirm.insert("password".to_owned(), json!("newpassword1"));
        let error = create_record_internal(&app, &collection, missing_confirm, None, None)
            .await
            .expect_err("an auth create without passwordConfirm must fail");
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(error.message, "Failed to create record.");
        assert!(
            error.data.get("password").is_none(),
            "password itself was submitted: {:?}",
            error.data
        );
        assert_eq!(
            error.data["passwordConfirm"]["code"], "validation_required",
            "unexpected envelope: {:?}",
            error.data
        );
    }

    #[tokio::test]
    async fn create_auth_hashes_password_and_initializes_token_key() {
        let app = test_app().await;
        let collection = auth_collection(&app, "auth_merge_create_ok").await;

        let mut data = Map::new();
        data.insert("email".to_owned(), json!("created@example.com"));
        data.insert("password".to_owned(), json!("newpassword1"));
        data.insert("passwordConfirm".to_owned(), json!("newpassword1"));
        let created = create_record_internal(&app, &collection, data, None, None)
            .await
            .expect("internal auth create");
        let id = created["id"].as_str().expect("created id").to_owned();

        let stored = stored_auth(&app, &collection, &id).await;
        assert_ne!(stored.password, "newpassword1");
        assert!(
            stored.password.starts_with("$2"),
            "the submitted password is bcrypt-hashed"
        );
        assert!(ferrobase_auth::password::verify_password(
            "newpassword1",
            &stored.password
        ));
        assert!(
            !stored.token_key.is_empty(),
            "a new auth record gets an initial token key"
        );
        assert_eq!(stored.email, "created@example.com");
        assert!(
            created.get("password").is_none() && created.get("tokenKey").is_none(),
            "auth reads keep hiding password/tokenKey: {created:?}"
        );
    }

    /// W23-T6: `forms.RecordUpsert.Load` hashes the password before `Save`, so
    /// every record/model before+validate hook must carry the bcrypt hash that
    /// is persisted (not the plain submitted value).
    #[tokio::test]
    async fn create_and_update_hooks_see_the_persisted_password_hash() {
        use std::sync::Mutex;

        let mut app = test_app().await;
        let collection = auth_collection(&app, "auth_merge_hook_hash").await;

        // (phase, action, password)
        type Seen = Arc<Mutex<Vec<(&'static str, String, String)>>>;
        let seen: Seen = Arc::default();

        macro_rules! bind_record_phase {
            ($hook:ident, $phase:expr) => {{
                let log = Arc::clone(&seen);
                app.hooks_mut().$hook.bind(move |event| {
                    let entry = (
                        $phase,
                        format!("{:?}", event.action),
                        event.record.get_str("password"),
                    );
                    let log = Arc::clone(&log);
                    Box::pin(async move {
                        log.lock().unwrap().push(entry);
                        Ok(())
                    })
                });
            }};
        }
        macro_rules! bind_model_phase {
            ($hook:ident, $phase:expr) => {{
                let log = Arc::clone(&seen);
                app.hooks_mut().$hook.bind(move |event| {
                    let entry = (
                        $phase,
                        format!("{:?}", event.action),
                        event
                            .model
                            .as_record()
                            .map(|record| record.get_str("password"))
                            .unwrap_or_default(),
                    );
                    let log = Arc::clone(&log);
                    Box::pin(async move {
                        use ferrobase_core::ChainEvent as _;
                        log.lock().unwrap().push(entry);
                        event.next().await
                    })
                });
            }};
        }

        bind_record_phase!(on_record_create, "record-before");
        bind_model_phase!(on_model_create, "model-before");
        bind_model_phase!(on_model_validate, "model-validate");
        bind_record_phase!(on_record_update, "record-before");
        bind_model_phase!(on_model_update, "model-before");

        let mut create = Map::new();
        create.insert("email".to_owned(), json!("hook@example.com"));
        create.insert("password".to_owned(), json!("newpassword1"));
        create.insert("passwordConfirm".to_owned(), json!("newpassword1"));
        let created = create_record_internal(&app, &collection, create, None, None)
            .await
            .expect("internal auth create");
        let created_id = created["id"].as_str().expect("created id").to_owned();
        let stored_create = stored_auth(&app, &collection, &created_id).await;

        let mut update = Map::new();
        update.insert("password".to_owned(), json!("changedpassword2"));
        update.insert("passwordConfirm".to_owned(), json!("changedpassword2"));
        update_record_internal(&app, &collection, &created_id, update)
            .await
            .expect("internal auth update");
        let stored_update = stored_auth(&app, &collection, &created_id).await;

        let events = seen.lock().unwrap().clone();
        assert_eq!(
            events.len(),
            6,
            "three hook stages per create/update: {events:?}"
        );
        for (phase, action, password) in &events {
            let stored = match action.as_str() {
                "Create" => &stored_create.password,
                "Update" => &stored_update.password,
                other => panic!("unexpected action {other}"),
            };
            assert!(
                password.starts_with("$2"),
                "{action}/{phase} must see a bcrypt hash, got {password:?}"
            );
            assert_eq!(
                password, stored,
                "{action}/{phase} must see the hash that is persisted"
            );
        }
    }
}

/// The HTTP record create path's special auth preparation (W23-T4).
///
/// `create` used to prepare the auth password/tokenKey state directly on the
/// `Map<String, Value>` form data (`prepare_auth_values`) and re-scan that map
/// for the password fields right before the write. Both steps now go through
/// the same [`merge_auth_record`] path the internal create uses: one empty
/// creating [`Record`] is the merge base, the prepared submitted values are
/// loaded on top of it, `tokenKey` is initialized and the storage/hook map is
/// derived from the merged record. These tests pin the observable auth-create
/// contract: the password-form validation order, bcrypt hashing, the initial
/// token key, the superuser verified force and the hook payload.
#[cfg(test)]
mod http_create_auth_merge_tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use super::*;

    /// Bootstraps a throw-away app in a unique temp directory.
    async fn test_app() -> App {
        static NEXT: AtomicU64 = AtomicU64::new(0);

        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-api-records-http-create-auth-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            id
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap app");
        app
    }

    /// A public auth collection (an empty create rule lets guests create).
    async fn auth_collection(app: &App, name: &str) -> Collection {
        let mut collection = Collection::new_auth(name);
        collection.create_rule = Some(String::new());
        app.save_collection(&mut collection, None)
            .await
            .expect("save auth collection");
        collection
    }

    fn json_post(
        uri: &str,
        body: Value,
        authorization: Option<&str>,
    ) -> axum::http::Request<axum::body::Body> {
        let mut builder = axum::http::Request::builder()
            .method("POST")
            .uri(uri)
            .header(axum::http::header::CONTENT_TYPE, "application/json");
        if let Some(token) = authorization {
            builder = builder.header(axum::http::header::AUTHORIZATION, token);
        }
        builder
            .body(axum::body::Body::from(body.to_string()))
            .expect("json request")
    }

    async fn send(
        router: &axum::Router,
        request: axum::http::Request<axum::body::Body>,
    ) -> (StatusCode, Value) {
        use tower::ServiceExt;
        let response = router.clone().oneshot(request).await.expect("request");
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        (
            status,
            serde_json::from_slice(&body).expect("response json"),
        )
    }

    async fn insert_row(app: &App, collection: &Collection, data: Map<String, Value>) {
        let statement = insert_statement(collection, &data).expect("insert statement");
        let values = dbx_bind_values(&statement);
        let sql = statement.sql;
        app.db()
            .with_write(move |conn| conn.execute(&sql, params_from_iter(values.iter())))
            .await
            .expect("insert row");
    }

    async fn stored_auth(app: &App, collection: &Collection, id: &str) -> RawAuthColumns {
        load_raw_auth_columns(app, collection, id)
            .await
            .expect("load raw auth columns")
            .expect("auth row")
    }

    async fn stored_row(app: &App, collection: &Collection, id: &str) -> Map<String, Value> {
        let collection = Arc::new(collection.clone());
        let id = id.to_owned();
        app.db()
            .with_conn(move |conn| query_one_by_id(conn, &collection, &id))
            .await
            .expect("load stored row")
            .expect("stored row")
    }

    async fn count_rows(app: &App, collection: &str) -> i64 {
        let table = quote_identifier(collection);
        app.db()
            .with_conn(move |conn| {
                conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
            })
            .await
            .expect("count records")
    }

    /// Seeds a `_superusers` row whose token key signs the returned JWT,
    /// bypassing HTTP exactly like `auth::load_record` expects.
    async fn seed_superuser_token(app: &App, id: &str) -> String {
        let superusers = app
            .collection("_superusers")
            .expect("superusers collection");
        let token_key = format!("tokenkey_{id}");
        let mut data = Map::new();
        data.insert("id".to_owned(), json!(id));
        data.insert("email".to_owned(), json!(format!("{id}@example.com")));
        data.insert("emailVisibility".to_owned(), json!(false));
        data.insert("verified".to_owned(), json!(true));
        data.insert("tokenKey".to_owned(), json!(token_key.clone()));
        data.insert("password".to_owned(), json!(""));
        data.insert("created".to_owned(), json!(now_timestamp()));
        data.insert("updated".to_owned(), json!(now_timestamp()));
        insert_row(app, &superusers, data).await;

        let secret = superusers
            .options
            .as_auth()
            .expect("auth options")
            .auth_token
            .secret
            .clone();
        let claims = ferrobase_auth::jwt::auth_claims(id.to_owned(), superusers.id.clone());
        ferrobase_auth::jwt::sign_for(
            claims,
            &format!("{token_key}{secret}"),
            Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .expect("sign auth token")
    }

    #[tokio::test]
    async fn auth_create_missing_password_confirm_wins_over_record_field_errors() {
        let app = test_app().await;
        let collection = save_auth_with_required_field(&app, "http_create_auth_required").await;
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let uri = format!("/api/collections/{}/records", collection.name);

        // The submitted password has no confirmation and the required record
        // field `nickname` is missing. Go validates the special password form
        // before the record fields, so only the password error is reported.
        let (status, body) = send(
            &router,
            json_post(
                &uri,
                json!({"email": "new@example.com", "password": "newpassword1"}),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["message"], "Failed to create record.");
        assert_eq!(
            body["data"]["passwordConfirm"]["code"], "validation_required",
            "unexpected envelope: {body}"
        );
        assert!(
            body["data"].get("password").is_none(),
            "a submitted password has no field error: {body}"
        );
        assert!(
            body["data"].get("nickname").is_none() && body["data"].get("email").is_none(),
            "password form errors are reported before record field errors: {body}"
        );

        // Missing both special auth fields reports both required errors.
        let (status, body) = send(
            &router,
            json_post(&uri, json!({"email": "new@example.com"}), None),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["message"], "Failed to create record.");
        assert_eq!(
            body["data"]["password"]["code"], "validation_required",
            "unexpected envelope: {body}"
        );
        assert_eq!(
            body["data"]["passwordConfirm"]["code"], "validation_required",
            "unexpected envelope: {body}"
        );
        assert!(
            body["data"].get("nickname").is_none(),
            "record field errors stay behind the password form: {body}"
        );
        assert_eq!(
            count_rows(&app, &collection.name).await,
            0,
            "a rejected auth create never inserts a row"
        );
    }

    async fn save_auth_with_required_field(app: &App, name: &str) -> Collection {
        let mut collection = Collection::new_auth(name);
        collection.create_rule = Some(String::new());
        collection.add_field(Field::text("nickname").with_required(true));
        app.save_collection(&mut collection, None)
            .await
            .expect("save auth collection");
        collection
    }

    #[tokio::test]
    async fn auth_create_hashes_password_and_initializes_token_key() {
        let app = test_app().await;
        let collection = auth_collection(&app, "http_create_auth_ok").await;
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));

        let (status, body) = send(
            &router,
            json_post(
                &format!("/api/collections/{}/records", collection.name),
                json!({
                    "email": "created@example.com",
                    "password": "newpassword1",
                    "passwordConfirm": "newpassword1",
                }),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let id = body["id"].as_str().expect("created id").to_owned();
        assert!(
            body.get("email").is_none(),
            "a guest response keeps the auth email hidden (emailVisibility=false): {body}"
        );
        assert_eq!(body["collectionId"], json!(collection.id));
        assert_eq!(body["collectionName"], json!(collection.name));
        assert!(
            body.get("password").is_none() && body.get("tokenKey").is_none(),
            "auth reads keep hiding password/tokenKey: {body}"
        );

        let stored = stored_auth(&app, &collection, &id).await;
        assert_ne!(stored.password, "newpassword1");
        assert!(
            stored.password.starts_with("$2"),
            "the submitted password is bcrypt-hashed"
        );
        assert!(ferrobase_auth::password::verify_password(
            "newpassword1",
            &stored.password
        ));
        assert!(
            !stored.token_key.is_empty(),
            "a new auth record gets an initial token key"
        );
        assert_eq!(stored.email, "created@example.com");
    }

    #[tokio::test]
    async fn superuser_auth_create_forces_verified_and_hashes_the_password() {
        let app = test_app().await;
        let superuser = seed_superuser_token(&app, "httpcreatesu0001").await;
        let app = Arc::new(app);
        let superusers = app
            .collection("_superusers")
            .expect("superusers collection");
        let router = crate::router(Arc::clone(&app));

        let (status, body) = send(
            &router,
            json_post(
                "/api/collections/_superusers/records",
                json!({
                    "email": "forced@example.com",
                    "password": "newpassword1",
                    "passwordConfirm": "newpassword1",
                    "verified": false,
                }),
                Some(&superuser),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let id = body["id"].as_str().expect("created id").to_owned();
        assert_eq!(
            body["verified"],
            json!(true),
            "superuser records are always verified: {body}"
        );
        assert!(
            body.get("password").is_none() && body.get("tokenKey").is_none(),
            "auth reads keep hiding password/tokenKey: {body}"
        );

        let row = stored_row(&app, &superusers, &id).await;
        assert_eq!(row["verified"], json!(true));
        let stored = stored_auth(&app, &superusers, &id).await;
        assert!(
            stored.password.starts_with("$2"),
            "the superuser password is bcrypt-hashed"
        );
        assert!(ferrobase_auth::password::verify_password(
            "newpassword1",
            &stored.password
        ));
        assert!(
            !stored.token_key.is_empty(),
            "the new superuser gets an initial token key"
        );
    }

    #[tokio::test]
    async fn auth_create_hook_payload_sees_the_merged_record() {
        let mut app = test_app().await;
        let collection = auth_collection(&app, "http_create_auth_hook").await;

        // (id, email, password, tokenKey, is-create, not-persisted)
        type Seen = Arc<Mutex<Vec<(String, String, String, String, bool, bool)>>>;
        let seen: Seen = Arc::default();
        let captured = Arc::clone(&seen);
        app.hooks_mut().on_record_create.bind(move |event| {
            let entry = (
                event.record.id().to_owned(),
                event.record.get_str("email"),
                event.record.get_str("password"),
                event.record.get_str("tokenKey"),
                event.action == RecordAction::Create,
                event.record.original_id().is_empty(),
            );
            let captured = Arc::clone(&captured);
            Box::pin(async move {
                captured.lock().unwrap().push(entry);
                Ok(())
            })
        });

        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));
        let (status, body) = send(
            &router,
            json_post(
                &format!("/api/collections/{}/records", collection.name),
                json!({
                    "email": "hook@example.com",
                    "password": "newpassword1",
                    "passwordConfirm": "newpassword1",
                }),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let id = body["id"].as_str().expect("created id").to_owned();

        let (hook_id, email, password, token_key, is_create, not_persisted) = {
            let events = seen.lock().unwrap();
            assert_eq!(events.len(), 1, "the create hook runs once");
            events[0].clone()
        };
        assert_eq!(hook_id, id, "the hook sees the generated id");
        assert_eq!(email, "hook@example.com");
        assert!(
            !token_key.is_empty(),
            "the merge initialized tokenKey before the hook"
        );
        assert!(is_create);
        assert!(
            not_persisted,
            "the before hook record is not a persisted snapshot"
        );

        let stored = stored_auth(&app, &collection, &id).await;
        assert_eq!(
            token_key, stored.token_key,
            "the hook token key is the one written"
        );
        assert!(
            password.starts_with("$2"),
            "the before hook sees the bcrypt hash, got {password:?}"
        );
        assert_eq!(
            password, stored.password,
            "the hook sees the exact hash that is persisted"
        );
    }
}

/// The HTTP record update path's special auth preparation (W23-T5).
///
/// `update_record_with_rules` used to prepare the auth `password`/`tokenKey`
/// state directly on the merged `Map<String, Value>`
/// (`restore_raw_auth_columns`, `prepare_auth_values(..., false)` and
/// `refresh_token_key_on_auth_change`) and re-scan the patch with
/// `submitted_password_fields`. All of that now goes through the same
/// [`merge_auth_record`] path the internal update uses: the loaded row is the
/// merge base, the prepared patch is loaded on top of it, the hidden columns
/// are restored and the storage/hook map is derived from the merged record.
/// These tests pin the observable auth-update contract: an update without a
/// password keeps the stored hash and token key, a password change hashes the
/// value and rotates the token key, an email change rotates the token key
/// without touching the hash, and the update hooks see the merged record.
#[cfg(test)]
mod http_update_auth_merge_tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use super::*;

    /// Bootstraps a throw-away app in a unique temp directory.
    async fn test_app() -> App {
        static NEXT: AtomicU64 = AtomicU64::new(0);

        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-api-records-http-update-auth-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            id
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap app");
        app
    }

    /// An auth collection whose `nil` update rule keeps the writes on the
    /// superuser path (the form/patch preparation is the same for every actor).
    async fn auth_collection(app: &App, name: &str) -> Collection {
        let mut collection = Collection::new_auth(name);
        app.save_collection(&mut collection, None)
            .await
            .expect("save auth collection");
        collection
    }

    async fn seed_auth_row(
        app: &App,
        collection: &Collection,
        id: &str,
        email: &str,
        password_hash: &str,
        token_key: &str,
    ) {
        let now = now_timestamp();
        let mut data = Map::new();
        data.insert("id".to_owned(), json!(id));
        data.insert("email".to_owned(), json!(email));
        data.insert("password".to_owned(), json!(password_hash));
        data.insert("tokenKey".to_owned(), json!(token_key));
        data.insert("emailVisibility".to_owned(), json!(false));
        data.insert("verified".to_owned(), json!(false));
        data.insert("created".to_owned(), json!(now));
        data.insert("updated".to_owned(), json!(now));
        let statement = insert_statement(collection, &data).expect("insert statement");
        let values = dbx_bind_values(&statement);
        let sql = statement.sql;
        app.db()
            .with_write(move |conn| conn.execute(&sql, params_from_iter(values.iter())))
            .await
            .expect("seed auth row");
    }

    async fn stored_auth(app: &App, collection: &Collection, id: &str) -> RawAuthColumns {
        load_raw_auth_columns(app, collection, id)
            .await
            .expect("load raw auth columns")
            .expect("auth row")
    }

    async fn stored_row(app: &App, collection: &Collection, id: &str) -> Map<String, Value> {
        let collection = Arc::new(collection.clone());
        let id = id.to_owned();
        app.db()
            .with_conn(move |conn| query_one_by_id(conn, &collection, &id))
            .await
            .expect("load stored row")
            .expect("stored row")
    }

    fn json_patch(
        uri: &str,
        body: Value,
        authorization: &str,
    ) -> axum::http::Request<axum::body::Body> {
        axum::http::Request::builder()
            .method("PATCH")
            .uri(uri)
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .header(axum::http::header::AUTHORIZATION, authorization)
            .body(axum::body::Body::from(body.to_string()))
            .expect("json request")
    }

    async fn send(
        router: &axum::Router,
        request: axum::http::Request<axum::body::Body>,
    ) -> (StatusCode, Value) {
        use tower::ServiceExt;
        let response = router.clone().oneshot(request).await.expect("request");
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        (
            status,
            serde_json::from_slice(&body).expect("response json"),
        )
    }

    /// Seeds a `_superusers` row whose token key signs the returned JWT,
    /// bypassing HTTP exactly like `auth::load_record` expects.
    async fn seed_superuser_token(app: &App, id: &str) -> String {
        let superusers = app
            .collection("_superusers")
            .expect("superusers collection");
        let token_key = format!("tokenkey_{id}");
        let mut data = Map::new();
        data.insert("id".to_owned(), json!(id));
        data.insert("email".to_owned(), json!(format!("{id}@example.com")));
        data.insert("emailVisibility".to_owned(), json!(false));
        data.insert("verified".to_owned(), json!(true));
        data.insert("tokenKey".to_owned(), json!(token_key.clone()));
        data.insert("password".to_owned(), json!(""));
        data.insert("created".to_owned(), json!(now_timestamp()));
        data.insert("updated".to_owned(), json!(now_timestamp()));
        let statement = insert_statement(&superusers, &data).expect("insert statement");
        let values = dbx_bind_values(&statement);
        let sql = statement.sql;
        app.db()
            .with_write(move |conn| conn.execute(&sql, params_from_iter(values.iter())))
            .await
            .expect("insert superuser");

        let secret = superusers
            .options
            .as_auth()
            .expect("auth options")
            .auth_token
            .secret
            .clone();
        let claims = ferrobase_auth::jwt::auth_claims(id.to_owned(), superusers.id.clone());
        ferrobase_auth::jwt::sign_for(
            claims,
            &format!("{token_key}{secret}"),
            Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .expect("sign auth token")
    }

    fn records_uri(collection: &Collection, id: &str) -> String {
        format!("/api/collections/{}/records/{id}", collection.name)
    }

    #[tokio::test]
    async fn update_without_password_keeps_the_stored_hash_and_token_key() {
        let app = test_app().await;
        let collection = auth_collection(&app, "http_update_auth_keep").await;
        let old_hash = ferrobase_auth::password::hash_password("oldpassword1").expect("hash");
        seed_auth_row(
            &app,
            &collection,
            "httpupdkeep0001",
            "keep@example.com",
            &old_hash,
            "stored-token-key-0123456789abcdef",
        )
        .await;
        let superuser = seed_superuser_token(&app, "httpupdatesu0001").await;
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));

        // A partial update that does not submit a password: the stored bcrypt
        // hash must survive the required-password validation untouched.
        let (status, body) = send(
            &router,
            json_patch(
                &records_uri(&collection, "httpupdkeep0001"),
                json!({"verified": true}),
                &superuser,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["verified"], json!(true), "{body}");
        assert!(
            body.get("password").is_none() && body.get("tokenKey").is_none(),
            "auth reads keep hiding password/tokenKey: {body}"
        );

        let stored = stored_auth(&app, &collection, "httpupdkeep0001").await;
        assert_eq!(
            stored.password, old_hash,
            "an update without a password must keep the stored bcrypt hash"
        );
        assert_eq!(
            stored.token_key, "stored-token-key-0123456789abcdef",
            "no password/email change must keep the token key"
        );
    }

    #[tokio::test]
    async fn password_confirm_mismatch_keeps_the_form_error_and_does_not_write() {
        let app = test_app().await;
        let collection = auth_collection(&app, "http_update_auth_confirm").await;
        let old_hash = ferrobase_auth::password::hash_password("oldpassword1").expect("hash");
        seed_auth_row(
            &app,
            &collection,
            "httpupdconfirm1",
            "confirm@example.com",
            &old_hash,
            "stored-token-key-0123456789abcdef",
        )
        .await;
        let superuser = seed_superuser_token(&app, "httpupdatesu0005").await;
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));

        // The pre-hook hashing must keep the plain form values for
        // `validateFormFields`: a mismatch is still reported on
        // `passwordConfirm`, never on the bcrypt hash.
        let (status, body) = send(
            &router,
            json_patch(
                &records_uri(&collection, "httpupdconfirm1"),
                json!({"password": "newpassword2", "passwordConfirm": "differentpassword3"}),
                &superuser,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["message"], json!("Failed to update record."), "{body}");
        assert_eq!(
            body["data"]["passwordConfirm"]["code"],
            json!("validation_values_mismatch"),
            "{body}"
        );
        assert!(
            body["data"].get("password").is_none(),
            "the form check must not expose/flag the hash: {body}"
        );

        let stored = stored_auth(&app, &collection, "httpupdconfirm1").await;
        assert_eq!(
            stored.password, old_hash,
            "a failed password form must not write a new hash"
        );
        assert_eq!(
            stored.token_key, "stored-token-key-0123456789abcdef",
            "a failed password form must not rotate the token key"
        );
    }

    #[tokio::test]
    async fn password_change_hashes_the_value_and_rotates_the_token_key() {
        let app = test_app().await;
        let collection = auth_collection(&app, "http_update_auth_password").await;
        let old_hash = ferrobase_auth::password::hash_password("oldpassword1").expect("hash");
        seed_auth_row(
            &app,
            &collection,
            "httpupdpwd00001",
            "pwd@example.com",
            &old_hash,
            "stored-token-key-0123456789abcdef",
        )
        .await;
        let superuser = seed_superuser_token(&app, "httpupdatesu0002").await;
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));

        let (status, body) = send(
            &router,
            json_patch(
                &records_uri(&collection, "httpupdpwd00001"),
                json!({"password": "newpassword2", "passwordConfirm": "newpassword2"}),
                &superuser,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body.get("password").is_none() && body.get("tokenKey").is_none(),
            "auth reads keep hiding password/tokenKey: {body}"
        );

        let stored = stored_auth(&app, &collection, "httpupdpwd00001").await;
        assert_ne!(stored.password, old_hash);
        assert_ne!(stored.password, "newpassword2");
        assert!(
            stored.password.starts_with("$2"),
            "the submitted password is bcrypt-hashed before the write"
        );
        assert!(ferrobase_auth::password::verify_password(
            "newpassword2",
            &stored.password
        ));
        assert!(
            !ferrobase_auth::password::verify_password("oldpassword1", &stored.password),
            "the old password no longer verifies"
        );
        assert_ne!(
            stored.token_key, "stored-token-key-0123456789abcdef",
            "a password change rotates tokenKey"
        );
    }

    #[tokio::test]
    async fn email_change_rotates_the_token_key_and_keeps_the_password_hash() {
        let app = test_app().await;
        let collection = auth_collection(&app, "http_update_auth_email").await;
        let old_hash = ferrobase_auth::password::hash_password("oldpassword1").expect("hash");
        seed_auth_row(
            &app,
            &collection,
            "httpupdemail001",
            "before@example.com",
            &old_hash,
            "stored-token-key-0123456789abcdef",
        )
        .await;
        let superuser = seed_superuser_token(&app, "httpupdatesu0003").await;
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));

        let (status, body) = send(
            &router,
            json_patch(
                &records_uri(&collection, "httpupdemail001"),
                json!({"email": "after@example.com"}),
                &superuser,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["email"], json!("after@example.com"), "{body}");

        let stored = stored_auth(&app, &collection, "httpupdemail001").await;
        assert_eq!(stored.email, "after@example.com");
        assert_eq!(
            stored.password, old_hash,
            "an email change must not touch the password hash"
        );
        assert_ne!(
            stored.token_key, "stored-token-key-0123456789abcdef",
            "an email change rotates tokenKey"
        );
    }

    #[tokio::test]
    async fn update_hooks_see_the_merged_record() {
        let mut app = test_app().await;
        let collection = auth_collection(&app, "http_update_auth_hook").await;
        let old_hash = ferrobase_auth::password::hash_password("oldpassword1").expect("hash");
        seed_auth_row(
            &app,
            &collection,
            "httpupdhook0001",
            "before@example.com",
            &old_hash,
            "stored-token-key-0123456789abcdef",
        )
        .await;

        // (phase, email, tokenKey, password, verified, persisted snapshot)
        type Seen = Arc<Mutex<Vec<(String, String, String, String, bool, bool)>>>;
        fn seen_entry(
            phase: &str,
            event: &ferrobase_core::ModelEvent,
        ) -> Option<(String, String, String, String, bool, bool)> {
            event.model.as_record().map(|record| {
                (
                    phase.to_owned(),
                    record.get_str("email"),
                    record.get_str("tokenKey"),
                    record.get_str("password"),
                    record.get_bool("verified"),
                    !record.original_id().is_empty(),
                )
            })
        }
        let seen: Seen = Arc::default();
        let validate_seen = Arc::clone(&seen);
        app.hooks_mut().on_model_validate.bind(move |event| {
            let entry = seen_entry("validate", event);
            let seen = Arc::clone(&validate_seen);
            Box::pin(async move {
                use ferrobase_core::ChainEvent as _;
                if let Some(entry) = entry {
                    seen.lock().unwrap().push(entry);
                }
                event.next().await
            })
        });
        let execute_seen = Arc::clone(&seen);
        app.hooks_mut().on_model_update_execute.bind(move |event| {
            let entry = seen_entry("execute", event);
            let seen = Arc::clone(&execute_seen);
            Box::pin(async move {
                use ferrobase_core::ChainEvent as _;
                if let Some(entry) = entry {
                    seen.lock().unwrap().push(entry);
                }
                event.next().await
            })
        });

        let before_seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let before_capture = Arc::clone(&before_seen);
        app.hooks_mut().on_record_update.bind(move |event| {
            let password = event.record.get_str("password");
            let before_capture = Arc::clone(&before_capture);
            Box::pin(async move {
                before_capture.lock().unwrap().push(password);
                Ok(())
            })
        });
        let superuser = seed_superuser_token(&app, "httpupdatesu0004").await;
        let app = Arc::new(app);
        let router = crate::router(Arc::clone(&app));

        // The patch changes the email and the password and flips `verified`:
        // the record before slot and the validate stage see the merged bcrypt
        // hash, the rotated token key and the submitted fields; the execute
        // stage sees the hash and the token key that is actually written.
        let (status, body) = send(
            &router,
            json_patch(
                &records_uri(&collection, "httpupdhook0001"),
                json!({
                    "email": "hook@example.com",
                    "password": "newpassword2",
                    "passwordConfirm": "newpassword2",
                    "verified": true,
                }),
                &superuser,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let stored = stored_auth(&app, &collection, "httpupdhook0001").await;
        let row = stored_row(&app, &collection, "httpupdhook0001").await;
        assert_eq!(row["email"], json!("hook@example.com"));
        assert_eq!(row["verified"], json!(true));

        let before_passwords = before_seen.lock().unwrap().clone();
        assert_eq!(
            before_passwords.len(),
            1,
            "the record before hook runs once"
        );
        assert!(
            before_passwords[0].starts_with("$2") && before_passwords[0] == stored.password,
            "the record before hook sees the persisted bcrypt hash, got {:?}",
            before_passwords[0]
        );

        let events = seen.lock().unwrap();
        assert_eq!(
            events.len(),
            2,
            "validate + execute fired once each: {events:?}"
        );
        let (phase, email, token_key, password, verified, persisted) = events[0].clone();
        assert_eq!(phase, "validate");
        assert_eq!(email, "hook@example.com", "the hook sees the merged email");
        assert!(
            password.starts_with("$2") && password == stored.password,
            "the validate hook sees the persisted bcrypt hash, got {password:?}"
        );
        assert!(verified, "the hook sees the submitted field");
        assert!(
            !token_key.is_empty() && token_key != "stored-token-key-0123456789abcdef",
            "the merge rotated tokenKey before the hook"
        );
        assert!(
            !persisted,
            "the validate hook record is not a persisted snapshot"
        );

        let (phase, email, token_key, password, verified, persisted) = events[1].clone();
        assert_eq!(phase, "execute");
        assert_eq!(email, "hook@example.com");
        assert!(verified);
        assert!(
            password.starts_with("$2") && password == stored.password,
            "the execute hook sees the bcrypt hash that is written"
        );
        assert_eq!(
            token_key, stored.token_key,
            "the execute hook token key is the one written"
        );
        assert!(
            !persisted,
            "the execute hook record is not a persisted snapshot"
        );
    }
}
