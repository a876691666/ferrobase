//! `/api/collections` CRUD endpoints (superuser only).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::Json;
use axum::body::to_bytes;
use axum::extract::{Path, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use ferrobase_core::events::ResponseSlot;
use ferrobase_core::{
    App, AsyncHook, ChainEvent, CollectionRequestEvent, CollectionsImportRequestEvent,
    CollectionsListRequestEvent,
};
use ferrobase_dbx::{
    And, Builder, Executable, NewExp, RawExpr, SqlExpr, SqliteBuilder, is_in, params,
};
use ferrobase_filter::{FilterError, MacroKind, MacroRef, ResolvedField, Resolver, TimeMacro};
use ferrobase_record::{Actor, RequestContext};
use ferrobase_schema::{Collection, CollectionType, ValidationError};
use rusqlite::OptionalExtension;
use rusqlite::params_from_iter;
use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value, json};

use crate::auth::{AuthContext, require_superuser};
use crate::error::ApiError;
use crate::hook_errors::{
    GENERIC_HOOK_MESSAGE, HookStage, collection_hook_error, hook_error as map_hook_error,
    response_override, typed_hook_error,
};
use crate::record_hooks::{
    actor_from_auth, default_skipped_response, request_context, short_circuit,
};
use crate::records::{
    REQUEST_CONTEXT_DEFAULT, RequestInfo, apply_realtime_effect, dispatch_realtime_effect,
    realtime_effects_active,
};

const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
/// PocketBase's `search.DefaultPerPage`.
const DEFAULT_PER_PAGE: usize = 30;
/// PocketBase's `search.MaxPerPage`.
const MAX_PER_PAGE: usize = 1000;
/// PocketBase's `search.MaxFilterLength`.
const MAX_FILTER_LENGTH: usize = 3500;
/// PocketBase's `search.DefaultSortExprLimit`.
const MAX_SORT_FIELDS: usize = 8;
/// PocketBase's `search.MaxSortFieldLength`.
const MAX_SORT_FIELD_LENGTH: usize = 255;

/// Renders a dbx statement for execution on the endpoint's `rusqlite`
/// connection.
///
/// The collection endpoints build their SQL through `ferrobase-dbx` but keep
/// executing it on the surrounding connection: the API forwards raw SQLite
/// error text (and transaction scopes) unchanged, and a build failure is mapped
/// into `rusqlite`'s conversion-error channel so the existing envelopes stay
/// identical.
fn sqlite_sql(query: &impl Executable) -> rusqlite::Result<SqlExpr> {
    query
        .sql_expr()
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

/// SQLite values for a rendered dbx statement, in placeholder order.
fn sqlite_params(expression: &SqlExpr) -> impl Iterator<Item = SqlValue> + '_ {
    expression
        .params
        .iter()
        .cloned()
        .map(crate::records::json_to_sql)
}

/// The actor, `@request.*` context and HTTP request snapshot of an untagged
/// collection request hook.
///
/// PocketBase's collection request hooks receive the surrounding
/// `*core.RequestEvent`; Ferrobase carries the neutral [`Actor`], the
/// [`RequestContext`] rule snapshot and the framework-neutral
/// [`ferrobase_core::RequestContext`] the event exposes as `e.Request`.
type HookMeta = (
    Option<Actor>,
    RequestContext,
    Option<Arc<ferrobase_core::RequestContext>>,
);

fn collection_hook_meta(request: &Request) -> HookMeta {
    let auth = request.extensions().get::<AuthContext>();
    let info = RequestInfo::from_http(request, REQUEST_CONTEXT_DEFAULT);
    (
        actor_from_auth(auth),
        request_context(auth, Some(&info)),
        info.hook_request.clone(),
    )
}

/// The boxed future a chain default closure returns.
pub(crate) type BoxResponseFuture<'a> = Pin<Box<dyn Future<Output = Response> + Send + 'a>>;

/// Runs one request-level hook as a PocketBase chain whose terminal element is
/// `default` (the endpoint's post-trigger work).
///
/// `default` produces the HTTP response the endpoint would have written; the
/// wrapper stores it in the event's response slot, so the caller reads it back
/// with [`response_override`] after the chain. A handler that never calls
/// `event.next()` leaves the slot empty, and the caller answers PocketBase's
/// `200 OK` with an empty body ([`default_skipped_response`]) instead of running
/// the default write/serialization.
///
/// This is the shared entry for the collection, settings and batch request
/// hooks of the chain migration; it lives here because those sites span three
/// modules and the API-layer hook helpers (`record_hooks`) are outside this
/// ticket's file boundary.
pub(crate) async fn trigger_response_chain<E, F>(
    hook: &AsyncHook<E>,
    event: &mut E,
    default: F,
) -> Result<(), ferrobase_core::Error>
where
    E: ChainEvent + ResponseSlot + Send + 'static,
    F: for<'a> Fn(&'a mut E) -> BoxResponseFuture<'a> + Send + Sync + Clone + 'static,
{
    hook.trigger_chain(event, move |event| {
        let default = default.clone();
        Box::pin(async move {
            let response = default(event).await;
            event.set_response(Arc::new(std::sync::Mutex::new(response)));
            Ok(())
        })
    })
    .await
}

/// Applies PocketBase's evaluation order to a finished request-level chain.
///
/// A handler error aborts with the generic `400` envelope (unless the handler
/// stored a response, which wins, matching Go where the response is already on
/// the wire). On success a stored response wins; otherwise the chain stopped
/// before the default, so the answer is PocketBase's empty `200 OK`.
pub(crate) fn finish_response_chain<E: ResponseSlot>(
    event: &mut E,
    result: Result<(), ferrobase_core::Error>,
    action: &'static str,
) -> Response {
    if let Err(handler_error) = result {
        tracing::warn!(%handler_error, action, "request hook failed");
        if let Some(response) = response_override(event) {
            return response;
        }
        return map_hook_error(HookStage::Request, &handler_error).into_response();
    }
    response_override(event).unwrap_or_else(default_skipped_response)
}

/// `/api/collections`
pub(crate) async fn root(State(app): State<Arc<App>>, request: Request) -> Response {
    if let Err(error) = require_superuser(&request) {
        return error.into_response();
    }

    match *request.method() {
        Method::GET => {
            let hook_meta = if app.hooks().on_collections_list_request.is_empty() {
                None
            } else {
                Some(collection_hook_meta(&request))
            };
            list(&app, request.uri().query().unwrap_or_default(), hook_meta).await
        }
        Method::POST => create(State(app), request).await,
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        _ => ApiError::not_found().into_response(),
    }
}

/// `/api/collections/{collection}`
pub(crate) async fn item(
    State(app): State<Arc<App>>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    if let Err(error) = require_superuser(&request) {
        return error.into_response();
    }

    match *request.method() {
        Method::GET => {
            let hook_meta = if app.hooks().on_collection_view_request.is_empty() {
                None
            } else {
                Some(collection_hook_meta(&request))
            };
            view(&app, &name, hook_meta).await
        }
        Method::PATCH => update(State(app), name, request).await,
        Method::DELETE => {
            let hook_meta = if app.hooks().on_collection_delete_request.is_empty() {
                None
            } else {
                Some(collection_hook_meta(&request))
            };
            delete(State(app), &name, hook_meta).await
        }
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        _ => ApiError::not_found().into_response(),
    }
}

/// `/api/collections/{collection}/truncate`
pub(crate) async fn truncate(
    State(app): State<Arc<App>>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::DELETE {
        // Go registers only DELETE for this path; GET/HEAD reach the static
        // file catch-all (`File not found.`) and other methods get the
        // generic 404.
        return ApiError::unsupported_method(request.method()).into_response();
    }
    if let Err(error) = require_superuser(&request) {
        return error.into_response();
    }

    let Some(collection) = app.collection(&name) else {
        return ApiError::not_found_row().into_response();
    };
    if collection.collection_type == CollectionType::View {
        return ApiError::bad_request(
            "View collections cannot be truncated since they don't store their own records.",
        )
        .into_response();
    }

    match crate::cascade::truncate_collection(&app, &collection).await {
        Ok(effects) => {
            // PocketBase's `OnModelAfterDeleteSuccess` hooks are deferred to
            // the end of the truncate transaction: after commit, run the
            // cascade's realtime/file/auth side effects in registration order.
            if realtime_effects_active() {
                for effect in effects {
                    dispatch_realtime_effect(&app, effect);
                }
            } else {
                for effect in effects {
                    apply_realtime_effect(&app, effect).await;
                }
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => {
            tracing::warn!(%error, "truncate collection failed");
            ApiError::bad_request(
                "Failed to truncate collection (most likely due to required cascade delete record references).",
            )
            .into_response()
        }
    }
}

/// The parsed `search.Provider` query parameters of the collections list.
struct ListParams {
    page: usize,
    per_page: usize,
    skip_total: bool,
    sort: Vec<CollectionSortField>,
}

struct CollectionSortField {
    name: String,
    descending: bool,
}

/// `GET /api/collections` — Go's `collectionsList`.
///
/// Go runs the request through `search.NewProvider(SimpleFieldResolver("id",
/// "created", "updated", "name", "system", "type")).Query(CollectionQuery())`,
/// so `page`/`perPage`/`skipTotal`/`sort`/`filter` parse errors are generic
/// 400s and the filter is rendered against the six collections columns.
///
/// `hook_meta` is `Some` only when `on_collections_list_request` has handlers:
/// PocketBase triggers that hook after `ParseAndExec` and before the response
/// is written, so it runs once the rows are loaded, filtered, sorted and
/// sliced into the requested page.
async fn list(app: &App, query: &str, hook_meta: Option<HookMeta>) -> Response {
    let params = match parse_list_params(query) {
        Ok(params) => params,
        Err(details) => return list_bad_request(details),
    };

    let all_collections = match ferrobase_core::system::load(app.db()).await {
        Ok(collections) => std::sync::Arc::new(collections),
        Err(error) => {
            tracing::warn!(%error, "failed to load collections for list");
            return list_bad_request(error.to_string());
        }
    };
    // Go's base query has no ORDER BY: SQLite scans `_collections` in rowid
    // order, which is also `@rowid` and the tie-breaker of the in-memory sort.
    let rowid: HashMap<&str, usize> = all_collections
        .iter()
        .enumerate()
        .map(|(index, collection)| (collection.id.as_str(), index))
        .collect();

    let mut collections: Vec<Collection> = if let Some(filter) =
        param(query, "filter").filter(|value| !value.is_empty())
    {
        // `search.Provider.Exec` rejects overlong filters before parsing.
        if filter.len() > MAX_FILTER_LENGTH {
            return list_bad_request("max filter length limit reached".to_owned());
        }
        let (filter_sql, values) = match compile_collection_filter(&filter) {
            Ok(compiled) => compiled,
            Err(error) => return list_bad_request(error.go_message()),
        };
        // The filter renderer produces anonymous `?` predicates, which is
        // exactly what `RawExpr` rebases into the SELECT's bind order.
        let query = SqliteBuilder
            .select(&["id"])
            .from_table("_collections")
            .where_(RawExpr::new(filter_sql, values))
            .order_by("rowid");
        let sql = match sqlite_sql(&query) {
            Ok(sql) => sql,
            Err(error) => return list_bad_request(error.to_string()),
        };
        let ids = match app
            .db()
            .with_conn_retry(move |conn| {
                let mut statement = conn.prepare(&sql.sql)?;
                let rows = statement.query_map(params_from_iter(sqlite_params(&sql)), |row| {
                    row.get::<_, String>(0)
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
            })
            .await
        {
            Ok(ids) => ids,
            Err(error) => return list_bad_request(error.to_string()),
        };
        let by_id: HashMap<&str, &Collection> = all_collections
            .iter()
            .map(|collection| (collection.id.as_str(), collection))
            .collect();
        ids.iter()
            .filter_map(|id| {
                by_id
                    .get(id.as_str())
                    .map(|collection| (*collection).clone())
            })
            .collect()
    } else {
        all_collections.as_ref().clone()
    };

    apply_collection_sort(&mut collections, &params.sort, &rowid);

    let total = collections.len();
    let (total_items, total_pages) = if params.skip_total {
        // `skipTotal` leaves the count queries unexecuted: Go reports -1.
        (-1, -1)
    } else {
        (
            i64::try_from(total).unwrap_or(i64::MAX),
            i64::try_from(total.div_ceil(params.per_page)).unwrap_or(i64::MAX),
        )
    };
    let start = params
        .page
        .saturating_sub(1)
        .saturating_mul(params.per_page)
        .min(total);
    let end = (start + params.per_page).min(total);

    let page_collections: Vec<Collection> = collections[start..end].to_vec();
    let page = i64::try_from(params.page).unwrap_or(i64::MAX);
    let per_page = i64::try_from(params.per_page).unwrap_or(i64::MAX);

    // PocketBase's `OnCollectionsListRequest` stage: the query has executed and
    // the page slice is known, but nothing is serialized yet. The event carries
    // the page plus its `Result` counters; a handler may replace any of them
    // and the replacement is what the response returns. The serialization is
    // the chain's terminal handler, so a handler that never calls `next()` gets
    // PocketBase's empty `200 OK` and no body.
    if let Some((actor, context, hook_request)) = hook_meta {
        let mut event = CollectionsListRequestEvent::new(actor, context).with_request(hook_request);
        event.app = app.handle();
        event.collections = page_collections;
        event.page = page;
        event.per_page = per_page;
        event.total_items = total_items;
        event.total_pages = total_pages;
        let result = trigger_response_chain(
            &app.hooks().on_collections_list_request,
            &mut event,
            move |event| {
                Box::pin(async move {
                    if let Some(response) = short_circuit(&mut event.outcome()) {
                        return response;
                    }
                    // Read the event at `next()` time, so a handler that edited
                    // the page before calling it changes the response.
                    list_response(
                        std::mem::take(&mut event.collections),
                        event.page,
                        event.per_page,
                        event.total_items,
                        event.total_pages,
                    )
                })
            },
        )
        .await;
        return finish_response_chain(&mut event, result, "list");
    }

    list_response(page_collections, page, per_page, total_items, total_pages)
}

/// The default serialization of the collections list page.
fn list_response(
    page_collections: Vec<Collection>,
    page: i64,
    per_page: i64,
    total_items: i64,
    total_pages: i64,
) -> Response {
    let items: Vec<Value> = page_collections
        .iter()
        .map(Collection::to_api_value)
        .collect();

    Json(json!({
        "page": page,
        "perPage": per_page,
        "totalItems": total_items,
        "totalPages": total_pages,
        "items": items,
    }))
    .into_response()
}

/// Mirrors `search.Provider.Parse` + the page/perPage normalization in
/// `search.Provider.Exec`.
fn parse_list_params(query: &str) -> Result<ListParams, String> {
    let mut page: i64 = 1;
    let mut per_page: i64 = i64::try_from(DEFAULT_PER_PAGE).unwrap_or(30);
    let mut skip_total = false;
    let mut sort = Vec::new();

    // Go only parses a parameter when it is present and non-empty.
    if let Some(raw) = param(query, "skipTotal").filter(|value| !value.is_empty()) {
        skip_total = parse_go_bool(&raw)?;
    }
    if let Some(raw) = param(query, "page").filter(|value| !value.is_empty()) {
        page = parse_go_int(&raw)?;
    }
    if let Some(raw) = param(query, "perPage").filter(|value| !value.is_empty()) {
        per_page = parse_go_int(&raw)?;
    }
    if let Some(raw) = param(query, "sort").filter(|value| !value.is_empty()) {
        sort = parse_collection_sort(&raw)?;
    }

    if page <= 0 {
        page = 1;
    }
    if per_page <= 0 {
        per_page = i64::try_from(DEFAULT_PER_PAGE).unwrap_or(30);
    } else if per_page > i64::try_from(MAX_PER_PAGE).unwrap_or(1000) {
        per_page = i64::try_from(MAX_PER_PAGE).unwrap_or(1000);
    }

    Ok(ListParams {
        page: usize::try_from(page).unwrap_or(usize::MAX),
        per_page: usize::try_from(per_page).unwrap_or(DEFAULT_PER_PAGE),
        skip_total,
        sort,
    })
}

/// Go's `strconv.Atoi` (base 10), including its error text.
fn parse_go_int(raw: &str) -> Result<i64, String> {
    raw.parse::<i64>().map_err(|error| {
        use std::num::IntErrorKind;
        let reason = match error.kind() {
            IntErrorKind::PosOverflow | IntErrorKind::NegOverflow => "value out of range",
            _ => "invalid syntax",
        };
        format!("strconv.Atoi: parsing {raw:?}: {reason}")
    })
}

/// Go's `strconv.ParseBool`.
fn parse_go_bool(raw: &str) -> Result<bool, String> {
    match raw {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Ok(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Ok(false),
        _ => Err(format!(
            "strconv.ParseBool: parsing {raw:?}: invalid syntax"
        )),
    }
}

/// Parses Go's collection-list sort syntax (`name`, `-created,type`, ...).
///
/// Go's `SortField.BuildExpr` resolves each name through the same
/// `SimpleFieldResolver` as the filter (`@random`/`@rowid` are special cased),
/// so an unknown name is `invalid sort field "x"`.
fn parse_collection_sort(raw: &str) -> Result<Vec<CollectionSortField>, String> {
    let fields: Vec<&str> = raw.split(',').collect();
    // Go checks the limit before resolving any field.
    if fields.len() > MAX_SORT_FIELDS {
        return Err("max sort expressions limit reached".to_owned());
    }

    let mut parsed = Vec::with_capacity(fields.len());
    for field in fields {
        let field = field.trim();
        let (name, descending) = match field.strip_prefix('-') {
            Some(name) => (name, true),
            None => (field.strip_prefix('+').unwrap_or(field), false),
        };
        if name.len() > MAX_SORT_FIELD_LENGTH {
            return Err("max sort field length limit reached".to_owned());
        }
        if name != "@random"
            && name != "@rowid"
            && !matches!(
                name,
                "id" | "created" | "updated" | "name" | "system" | "type"
            )
        {
            return Err(format!("invalid sort field {name:?}"));
        }
        parsed.push(CollectionSortField {
            name: name.to_owned(),
            descending,
        });
    }
    Ok(parsed)
}

/// Applies the parsed sort fields in order, like Go's `AndOrderBy` sequence.
fn apply_collection_sort(
    collections: &mut [Collection],
    sort: &[CollectionSortField],
    rowid: &HashMap<&str, usize>,
) {
    if sort.is_empty() {
        return;
    }

    let random_keys: HashMap<String, u64> = if sort.iter().any(|field| field.name == "@random") {
        use std::hash::{BuildHasher, RandomState};
        let state = RandomState::new();
        collections
            .iter()
            .map(|collection| {
                (
                    collection.id.clone(),
                    state.hash_one(collection.id.as_str()),
                )
            })
            .collect()
    } else {
        HashMap::new()
    };

    collections.sort_by(|left, right| {
        for field in sort {
            let ordering = match field.name.as_str() {
                "@rowid" => {
                    let left = rowid.get(left.id.as_str()).copied().unwrap_or(0);
                    let right = rowid.get(right.id.as_str()).copied().unwrap_or(0);
                    left.cmp(&right)
                }
                "@random" => {
                    let left = random_keys.get(&left.id).copied().unwrap_or(0);
                    let right = random_keys.get(&right.id).copied().unwrap_or(0);
                    left.cmp(&right)
                }
                name => collection_sort_key(left, name).cmp(&collection_sort_key(right, name)),
            };
            if ordering != std::cmp::Ordering::Equal {
                return if field.descending {
                    ordering.reverse()
                } else {
                    ordering
                };
            }
        }
        std::cmp::Ordering::Equal
    });
}

/// Returns the text SQLite orders by for one collection sort field.
fn collection_sort_key(collection: &Collection, field: &str) -> String {
    match field {
        "id" => collection.id.clone(),
        "created" => collection.created.clone(),
        "updated" => collection.updated.clone(),
        "system" => {
            if collection.system {
                "1".to_owned()
            } else {
                "0".to_owned()
            }
        }
        "type" => collection.collection_type.to_string(),
        _ => collection.name.clone(),
    }
}

/// Compiles a `?filter=` expression against Go's six collection fields.
///
/// The returned SQL is executed on `_collections`, so SQLite's comparison,
/// `LIKE`, `@now` and `strftime` semantics are identical to Go's.
fn compile_collection_filter(filter: &str) -> Result<(String, Vec<Value>), FilterError> {
    let expression = ferrobase_filter::parse(filter)?;
    let mut resolver = CollectionFilterResolver;
    let compiled = expression.compile(&mut resolver)?;
    Ok((compiled.sql, compiled.params))
}

/// Resolver for `collectionsList`'s `search.NewSimpleFieldResolver` fields.
struct CollectionFilterResolver;

impl Resolver for CollectionFilterResolver {
    fn resolve(&mut self, identifier: &str) -> Result<ResolvedField, FilterError> {
        match identifier {
            "id" | "created" | "updated" | "name" | "system" | "type" => {
                Ok(ResolvedField::column(identifier))
            }
            _ => Err(FilterError::UnresolvedField {
                identifier: identifier.to_owned(),
            }),
        }
    }

    fn resolve_macro(&mut self, mac: &MacroRef) -> Result<ResolvedField, FilterError> {
        // `search.identifierMacros` resolves the time macros before asking the
        // field resolver; `@request.*`/`@collection.*` stay unresolved.
        let MacroKind::Time(time) = &mac.kind else {
            return Err(FilterError::UnresolvedMacro {
                macro_name: mac.canonical_with_modifier(),
                offset: mac.offset,
            });
        };
        Ok(ResolvedField::expression("?").with_param(time_macro_value(*time)))
    }
}

/// Value of a `search.identifierMacros` time macro (UTC, like Go).
fn time_macro_value(time: TimeMacro) -> Value {
    use chrono::{Datelike, Duration, TimeZone, Timelike, Utc};

    let now = Utc::now();
    let format = |value: chrono::DateTime<Utc>| value.format("%Y-%m-%d %H:%M:%S%.3fZ").to_string();
    let date = |year: i32, month: u32, day: u32, hour: u32, minute: u32, second: u32| {
        Utc.with_ymd_and_hms(year, month, day, hour, minute, second)
            .single()
            .unwrap_or(now)
    };

    match time {
        TimeMacro::Now => json!(format(now)),
        TimeMacro::Yesterday => json!(format(now - Duration::days(1))),
        TimeMacro::Tomorrow => json!(format(now + Duration::days(1))),
        TimeMacro::Second => json!(now.second()),
        TimeMacro::Minute => json!(now.minute()),
        TimeMacro::Hour => json!(now.hour()),
        TimeMacro::Day => json!(now.day()),
        TimeMacro::Month => json!(now.month()),
        TimeMacro::Weekday => json!(now.weekday().num_days_from_sunday()),
        TimeMacro::Year => json!(now.year()),
        TimeMacro::TodayStart => json!(format(date(now.year(), now.month(), now.day(), 0, 0, 0))),
        TimeMacro::TodayEnd => json!(format!("{}.999Z", now.format("%Y-%m-%d 23:59:59"))),
        TimeMacro::MonthStart => json!(format(date(now.year(), now.month(), 1, 0, 0, 0))),
        TimeMacro::MonthEnd => {
            let (year, month) = if now.month() == 12 {
                (now.year() + 1, 1)
            } else {
                (now.year(), now.month() + 1)
            };
            let last = date(year, month, 1, 0, 0, 0) - Duration::days(1);
            json!(format!("{}.999Z", last.format("%Y-%m-%d 23:59:59")))
        }
        TimeMacro::YearStart => json!(format(date(now.year(), 1, 1, 0, 0, 0))),
        TimeMacro::YearEnd => json!(format!("{}.999Z", now.format("%Y-12-31 23:59:59"))),
    }
}

/// PocketBase's `BadRequestError("", rawErr)`: generic 400 envelope with the raw
/// error kept for the request log's `details`.
fn list_bad_request(details: String) -> Response {
    ApiError::bad_request("")
        .with_raw_data(Value::String(details))
        .into_response()
}

fn param(query: &str, name: &str) -> Option<String> {
    for pair in query.split('&') {
        let (key, value) = match pair.split_once('=') {
            Some((key, value)) => (key, value),
            None => (pair, ""),
        };
        if percent_decode(key) == name {
            return Some(percent_decode(value));
        }
    }
    None
}

fn percent_decode(value: &str) -> String {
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

/// `GET /api/collections/{collection}` — Go's `collectionView`.
///
/// The view request hook runs after the cached collection is resolved and
/// before the response is serialized (PocketBase fires it inside
/// `collectionView`'s `e.JSON` callback). A handler may replace the collection
/// it is handed; the response reflects the replacement.
async fn view(app: &App, name: &str, hook_meta: Option<HookMeta>) -> Response {
    let Some(collection) = app.collection(name) else {
        // Go's `FindCollectionByNameOrId` returned `sql.ErrNoRows`, which the
        // request log records as the raw 404 detail.
        return ApiError::not_found_row().into_response();
    };

    let Some((actor, context, hook_request)) = hook_meta else {
        return Json(collection.to_api_value()).into_response();
    };

    let fallback = (*collection).clone();
    let mut event = CollectionRequestEvent::new(Some((*collection).clone()), actor, context)
        .with_request(hook_request);
    event.app = app.handle();
    let result = trigger_response_chain(
        &app.hooks().on_collection_view_request,
        &mut event,
        move |event| {
            let fallback = fallback.clone();
            Box::pin(async move {
                if let Some(response) = short_circuit(&mut event.outcome()) {
                    return response;
                }
                // The response is serialized from the event at `next()` time,
                // so a handler that replaced the collection changes what is
                // returned.
                let collection = event.collection.clone().unwrap_or(fallback);
                Json(collection.to_api_value()).into_response()
            })
        },
    )
    .await;
    finish_response_chain(&mut event, result, "view")
}

async fn create(State(app): State<Arc<App>>, request: Request) -> Response {
    // Captured before `read_collection_body` consumes the request. PocketBase
    // fires `OnCollectionCreateRequest` after `BindBody` (the submitted model
    // exists) and before `Save`, so the trigger below runs once the body has
    // been bound into `collection`.
    let hook_meta = if app.hooks().on_collection_create_request.is_empty() {
        None
    } else {
        Some(collection_hook_meta(&request))
    };

    let value = match read_collection_body(request, true).await {
        Ok(value) => value,
        Err(CollectionBodyError::Factory) => {
            return ApiError::bad_request(
                "Failed to load the collection type data due to invalid formatting.",
            )
            .into_response();
        }
        Err(CollectionBodyError::Payload) => {
            return ApiError::bad_request(
                "Failed to load the submitted data due to invalid formatting.",
            )
            .into_response();
        }
    };

    // `collectionCreate` binds a minimal `{type, name}` struct first, then the
    // full collection. A wrong type therefore has its own envelope message.
    if let Err(error) = ferrobase_schema::check_collection_type_bind(&value) {
        tracing::debug!(%error, "collection type bind failed");
        return ApiError::bad_request(
            "Failed to load the collection type data due to invalid formatting.",
        )
        .into_response();
    }
    if let Err(error) = ferrobase_schema::check_collection_bind_types(&value) {
        tracing::debug!(%error, "collection bind failed");
        return ApiError::bad_request(
            "Failed to load the submitted data due to invalid formatting.",
        )
        .into_response();
    }

    // `onCollectionSave` generates the id when the client omitted it and
    // `updateGeneratedIdIfExists` suffixes it when the checksum is taken.
    let auto_id = value
        .get("id")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty);

    let collection = match Collection::from_api_value(value) {
        Ok(collection) => collection,
        Err(_) => {
            return ApiError::bad_request(
                "Failed to load the submitted data due to invalid formatting.",
            )
            .into_response();
        }
    };

    // PocketBase's `OnCollectionCreateRequest` stage: the request body is
    // bound, nothing is validated or saved yet. The validate/save/serialize
    // work is the chain's terminal handler, so a handler that never calls
    // `next()` skips it entirely. A handler may replace the collection; the
    // replacement read at `next()` time is what runs. A handler error aborts
    // with the generic 400 envelope.
    let Some((actor, context, hook_request)) = hook_meta else {
        return finish_collection_create(&app, collection, auto_id).await;
    };

    let app_handle = Arc::clone(&app);
    let fallback = collection.clone();
    let mut event =
        CollectionRequestEvent::new(Some(collection), actor, context).with_request(hook_request);
    event.app = app.handle();
    let result = trigger_response_chain(
        &app.hooks().on_collection_create_request,
        &mut event,
        move |event| {
            let app = Arc::clone(&app_handle);
            let fallback = fallback.clone();
            Box::pin(async move {
                if let Some(response) = short_circuit(&mut event.outcome()) {
                    return response;
                }
                let collection = event.collection.take().unwrap_or(fallback);
                finish_collection_create(&app, collection, auto_id).await
            })
        },
    )
    .await;
    finish_response_chain(&mut event, result, "create")
}

/// The default work of `POST /api/collections` (PocketBase's `collectionCreate`
/// `e.Next()` callback): normalize the generated id, run the validation stages,
/// save, and serialize the stored collection.
async fn finish_collection_create(
    app: &App,
    mut collection: Collection,
    auto_id: bool,
) -> Response {
    collection.prepare_for_save();
    if auto_id {
        ensure_unique_generated_id(app, &mut collection);
    }
    // PocketBase's `Save` runs `OnModelCreate` first, its priority `-99`
    // collection proxy fires `OnCollectionCreate` (`core/db.go:252-310`), then
    // the model validator runs, then the execute slots. Ferrobase keeps the
    // schema/rule validation in this layer, so it is the validation stage of
    // `save_collection_with_validation`: the create hook runs first and its
    // mutation is what validation rejects (or persists).
    match app
        .save_collection_with_validation(&mut collection, None, validate_collection_for_save)
        .await
    {
        Ok(()) => {
            let value = app
                .collection(&collection.id)
                .map(|stored| stored.to_api_value())
                .unwrap_or_else(|| collection.to_api_value());
            Json(value).into_response()
        }
        Err(error) => collection_error("Failed to create collection.", error, app).into_response(),
    }
}

async fn update(State(app): State<Arc<App>>, name: String, request: Request) -> Response {
    // Captured before `read_collection_body` consumes the request. PocketBase
    // fires `OnCollectionUpdateRequest` after `BindBody` merged the patch onto
    // the loaded collection and before the validating `Save`.
    let hook_meta = if app.hooks().on_collection_update_request.is_empty() {
        None
    } else {
        Some(collection_hook_meta(&request))
    };

    let Some(old) = app.collection(&name) else {
        return ApiError::not_found_row().into_response();
    };
    // Go's `collectionUpdate` loads the collection with the non-cached
    // `FindCollectionByNameOrId`, so a phantom cache entry (whose `_collections`
    // row was rolled back) is a 404 before the body is even parsed.
    match collection_row_missing(&app, &old.id).await {
        Ok(true) => return ApiError::not_found_row().into_response(),
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(%error, "load collection row for update failed");
            return ApiError::internal(GENERIC_HOOK_MESSAGE).into_response();
        }
    }
    let patch = match read_collection_body(request, false).await {
        Ok(patch) => patch,
        Err(_) => {
            return ApiError::bad_request(
                "Failed to load the submitted data due to invalid formatting.",
            )
            .into_response();
        }
    };
    if let Err(error) = ferrobase_schema::check_collection_bind_types(&patch) {
        tracing::debug!(%error, "collection bind failed");
        return ApiError::bad_request(
            "Failed to load the submitted data due to invalid formatting.",
        )
        .into_response();
    }

    // Go binds the payload on top of the loaded collection. A body `id` that
    // differs from the stored id makes `Save` re-fetch the collection by the
    // new id: an existing collection yields a `data.id` "Values don't match."
    // validation error, while an unknown/empty/null id surfaces as a 404 (the
    // save hook's lookup returns `sql.ErrNoRows`). Verified against
    // PocketBase v0.42.3 (`collection_patch_body_id_matches_go`).
    if let Some(value) = patch.get("id") {
        match value {
            Value::String(submitted) if submitted == &old.id => {}
            Value::String(submitted) => {
                if app.collection(submitted).is_some() {
                    return collection_validation_error(
                        "Failed to update collection.",
                        vec![
                            ValidationError::new(
                                "validation_values_mismatch",
                                "Values don't match.",
                            )
                            .at("id"),
                        ],
                    )
                    .into_response();
                }
                return ApiError::not_found().into_response();
            }
            Value::Null => return ApiError::not_found().into_response(),
            // Binding a non-string into the model's `id` fails before save.
            _ => {
                return ApiError::bad_request(
                    "Failed to load the submitted data due to invalid formatting.",
                )
                .into_response();
            }
        }
    }

    let mut base = old.to_api_value();
    merge_json(&mut base, patch.clone());

    // Go binds the patch on top of the *loaded* collection, so omitted auth
    // options keep their stored values. A base collection has no auth options
    // at all, which is why switching its type to `auth` validates a fully
    // zeroed options struct (`validation_required` on every token/template)
    // next to the type-change error.
    let mut collection = match Collection::from_api_value_without_defaults(base) {
        Ok(collection) => collection,
        Err(_) => {
            return ApiError::bad_request(
                "Failed to load the submitted data due to invalid formatting.",
            )
            .into_response();
        }
    };
    preserve_auth_secrets(&old, &mut collection, &patch);

    // PocketBase's `OnCollectionUpdateRequest` stage: the patch is bound onto
    // the loaded collection, nothing is validated or saved yet. The
    // validate/save/serialize work is the chain's terminal handler, so a
    // handler that never calls `next()` skips it. A handler may replace the
    // collection; the replacement read at `next()` time is what
    // `validate_collection_for_save` and the save pipeline see.
    let Some((actor, context, hook_request)) = hook_meta else {
        return finish_collection_update(&app, &old, collection).await;
    };

    let app_handle = Arc::clone(&app);
    let old_handle = Arc::clone(&old);
    let fallback = collection.clone();
    let mut event =
        CollectionRequestEvent::new(Some(collection), actor, context).with_request(hook_request);
    event.app = app.handle();
    let result = trigger_response_chain(
        &app.hooks().on_collection_update_request,
        &mut event,
        move |event| {
            let app = Arc::clone(&app_handle);
            let old = Arc::clone(&old_handle);
            let fallback = fallback.clone();
            Box::pin(async move {
                if let Some(response) = short_circuit(&mut event.outcome()) {
                    return response;
                }
                let collection = event.collection.take().unwrap_or(fallback);
                finish_collection_update(&app, &old, collection).await
            })
        },
    )
    .await;
    finish_response_chain(&mut event, result, "update")
}

/// The default work of `PATCH /api/collections/{collection}` (PocketBase's
/// `collectionUpdate` `e.Next()` callback): normalize, validate against the
/// loaded collection, save, and serialize the stored model.
async fn finish_collection_update(
    app: &App,
    old: &Collection,
    mut collection: Collection,
) -> Response {
    collection.prepare_for_save();
    // PocketBase's `Save` fires `OnCollectionUpdate` (through `OnModelUpdate`,
    // `core/db.go:355-420`) before the model validator; the patch has been bound
    // and normalized, and the before-phase mutation is what the validation
    // stage and the write see.
    match app
        .save_collection_with_validation(&mut collection, Some(old), validate_collection_for_save)
        .await
    {
        Ok(()) => {
            // Go's `OnCollectionUpdate` hook detaches every live client of an
            // auth collection whose `authToken.secret` changed (all existing
            // JWTs are signed with that secret, so they are invalid anyway).
            //
            // Compare **after** the save: `save_collection` applies PocketBase's
            // collection save hooks, and an `authRule` change rotates the secret
            // there. Comparing the pre-save options misses that rotation and
            // leaves the live realtime clients authenticated (finding F5).
            let auth_secret_rotated = auth_token_secret(old) != auth_token_secret(&collection);
            if auth_secret_rotated {
                crate::records::unset_clients_auth_for_collection(app, &collection);
            }
            let value = app
                .collection(&collection.id)
                .map(|stored| stored.to_api_value())
                .unwrap_or_else(|| collection.to_api_value());
            Json(value).into_response()
        }
        Err(error) => collection_error("Failed to update collection.", error, app).into_response(),
    }
}

/// PocketBase's collection model validator (`Collection.Validate()` through
/// `OnModelValidate`), used as the validation stage of
/// [`App::save_collection_with_validation`].
///
/// It runs after the create/update before hooks, so a hook mutation is what the
/// schema, rule, relation and uniqueness checks see — and can reject. `old`
/// selects the create (`None`, [`Collection::validate`]) or update (`Some`,
/// [`Collection::validate_update`]) flavour.
fn validate_collection_for_save<'a>(
    app: &'a App,
    collection: &'a mut Collection,
    old: Option<&'a Collection>,
) -> ferrobase_core::app::CollectionValidationFuture<'a> {
    Box::pin(async move {
        let view_field_errors = derive_view_fields_for_save(app, collection).await;

        let mut validation_errors = match old {
            Some(original) => match collection.validate_update(original) {
                Ok(()) => Vec::new(),
                Err(error) => error.validation_errors(),
            },
            None => match collection.validate() {
                Ok(()) => Vec::new(),
                Err(error) => error.validation_errors(),
            },
        };
        validation_errors.extend(view_field_errors);
        // PocketBase's `checkProviderName` (`core/collection_model_auth_options.go:557-568`)
        // resolves the provider kind through the runtime registry at save time.
        // The schema owns only the identifier shape (it cannot see
        // `ferrobase-auth`), so the registry half runs here, in the layer that
        // depends on both crates.
        let provider_errors = oauth2_provider_registry_errors(collection, &validation_errors);
        validation_errors.extend(provider_errors);
        let rule_errors = rule_validation_errors(app, collection);
        drop_gated_identity_field_errors(&mut validation_errors, &rule_errors);
        validation_errors.extend(rule_errors);
        // `checkFieldValidators` (and with it the relation checks) is skipped
        // when an earlier `Fields` validation stage already failed.
        if !fields_validation_skipped(&validation_errors) {
            validation_errors.extend(relation_validation_errors(app, collection, old));
        }
        if let Some(error) =
            name_uniqueness_error(app, collection, old.map(|value| value.id.as_str()))
        {
            validation_errors.push(error);
        } else if let Some(error) =
            internal_table_name_error(app, collection, old.map_or("", |value| value.name.as_str()))
                .await
        {
            validation_errors.push(error);
        }
        if !has_index_validation_error(&validation_errors) {
            validation_errors.extend(
                existing_index_name_errors(
                    app,
                    collection,
                    old.map_or("", |value| value.name.as_str()),
                )
                .await,
            );
        }
        // Go's `validators.UniqueId` on the new collection id.
        if old.is_none() && app.collection(&collection.id).is_some() {
            validation_errors.push(
                ValidationError::new(
                    "validation_invalid_or_existing_id",
                    "The model id is invalid or already exists.",
                )
                .at("id"),
            );
        }
        if !validation_errors.is_empty() {
            // PocketBase reports a `Save` validation failure through
            // `OnCollectionAfter{Create,Update}Error` too (`core/db.go:329-342`);
            // the save pipeline fires those slots and returns this error
            // unchanged, so the handler renders the same validation envelope.
            return Err(ferrobase_core::Error::Validation(validation_errors));
        }
        // A rename must not collide with another collection (defensive: the
        // validation above already turns it into a `data.name` error).
        if let Some(original) = old
            && collection.name != original.name
            && app.collection(&collection.name).is_some()
        {
            return Err(ferrobase_core::Error::api(
                400,
                "Failed to update collection.",
                json!({}),
            ));
        }
        Ok(())
    })
}

/// PocketBase's `checkProviderName` at save time
/// (`core/collection_model_auth_options.go:557-568`).
///
/// `auth.NewProviderByName` resolves the provider kind through the runtime
/// registry (`auth.Providers`, Ferrobase's
/// [`ferrobase_auth::providers`]), so a configured name with no registered
/// factory is rejected with `validation_missing_provider` and the exact Go
/// message `Invalid or missing provider with name {name}.`. A name registered
/// by an application (Ferrobase's [`ferrobase_auth::providers::AuthProviders`])
/// passes exactly like one of the 32 built-ins.
///
/// The check cannot live in `ferrobase-schema`: the schema crate does not see
/// the registry because `ferrobase-auth` depends on it, not the other way
/// round. The `ferrobase-api` collection save pipeline is the first layer that
/// depends on both, so it runs this next to the schema validation (create,
/// update and import).
///
/// Ordering matches Go's ozzo-validation walk:
///
/// - `OAuth2Config.Validate` returns early when OAuth2 is disabled, so
///   providers of a disabled config are never checked.
/// - The duplicate-name rule is a field rule that runs before ozzo validates
///   the provider structs; when it fails, `validateSlice` is never reached and
///   the duplicate is the only reported error. Its duplicate is already
///   reported by the schema, so the whole registry check is skipped here.
/// - A name the schema already rejected for its identifier *shape* keeps that
///   error; Go reports both cases through the same `validation_missing_provider`
///   envelope, so the path is not duplicated.
fn oauth2_provider_registry_errors(
    collection: &Collection,
    existing: &[ValidationError],
) -> Vec<ValidationError> {
    let Ok(options) = collection.options.as_auth() else {
        return Vec::new();
    };
    if !options.oauth2.enabled {
        return Vec::new();
    }
    let Some(providers) = options.oauth2.providers.as_ref() else {
        return Vec::new();
    };

    let mut seen: Vec<&str> = Vec::with_capacity(providers.len());
    for provider in providers {
        if provider.name.is_empty() {
            continue;
        }
        if seen.contains(&provider.name.as_str()) {
            // Go's duplicate-name field rule short-circuits the per-provider
            // validation; the schema's `validation_duplicated_provider` is the
            // only error PocketBase reports.
            return Vec::new();
        }
        seen.push(provider.name.as_str());
    }

    providers
        .iter()
        .enumerate()
        .filter(|(_, provider)| !provider.name.is_empty())
        .filter(|(index, provider)| {
            let path = format!("options.oauth2.providers.{index}.name");
            !existing.iter().any(|error| error.path == path)
                && ferrobase_auth::providers::resolve(&provider.name).is_none()
        })
        .map(|(index, provider)| {
            ValidationError::new(
                "validation_missing_provider",
                format!("Invalid or missing provider with name {}.", provider.name),
            )
            .with_params([("name", json!(provider.name))])
            .at(format!("options.oauth2.providers.{index}.name"))
        })
        .collect()
}

/// Returns the collection's auth-token signing secret (empty for non-auth
/// collections).
fn auth_token_secret(collection: &Collection) -> &str {
    collection
        .options
        .as_auth()
        .map(|options| options.auth_token.secret.as_str())
        .unwrap_or_default()
}

/// Re-reads the `_collections` row backing a cache entry.
///
/// PocketBase's bundled migratecmd plugin binds `automigrateOnCollectionChange`
/// to every collection delete request. Before the handler's `e.Next()` runs,
/// the hook calls `FindCollectionByNameOrId(e.Collection.Id)` against the
/// database. A phantom cache entry (left by a failed first import save) has no
/// `_collections` row, so that lookup returns `sql.ErrNoRows`, the request
/// fails as a 404 before any delete runs, and the stale cache entry stays
/// observable through `GET /api/collections/{name}`. `collectionUpdate` uses
/// the same non-cached lookup directly, so both handlers share this probe.
///
/// Returns `Ok(true)` for a missing row, `Ok(false)` when it exists, and the
/// database error otherwise so unrelated failures keep their 500.
async fn collection_row_missing(app: &App, id: &str) -> Result<bool, ferrobase_db::Error> {
    let query = SqliteBuilder
        .select(&["*"])
        .from_table("_collections")
        .where_(NewExp::new("id = {:id}", params([("id", json!(id))])));
    app.db()
        .with_conn_retry(move |conn| {
            let sql = sqlite_sql(&query)?;
            conn.query_row(&sql.sql, params_from_iter(sqlite_params(&sql)), |_| Ok(()))
                .optional()
                .map(|row| row.is_none())
        })
        .await
}

async fn delete(State(app): State<Arc<App>>, name: &str, hook_meta: Option<HookMeta>) -> Response {
    let Some(collection) = app.collection(name) else {
        return ApiError::not_found_row().into_response();
    };

    if collection.system {
        return ApiError::bad_request("Failed to delete collection").into_response();
    }

    // The automigrate hook's pre-delete lookup happens before `e.Next()`, so a
    // cache-only phantom answers 404 and is neither dropped from the cache nor
    // removed from the database.
    match collection_row_missing(&app, &collection.id).await {
        Ok(true) => return ApiError::not_found_row().into_response(),
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(%error, "load collection row for delete failed");
            return ApiError::internal(GENERIC_HOOK_MESSAGE).into_response();
        }
    }

    // PocketBase's `OnCollectionDeleteRequest` stage: the collection is
    // resolved and the row exists, `Delete` has not run yet. The delete and its
    // post-delete side effects are the chain's terminal handler, so a handler
    // that never calls `next()` skips them. A handler may replace the
    // collection; the replacement read at `next()` time is what gets deleted.
    let Some((actor, context, hook_request)) = hook_meta else {
        return finish_collection_delete(&app, (*collection).clone()).await;
    };

    let app_handle = Arc::clone(&app);
    let fallback = (*collection).clone();
    let mut event = CollectionRequestEvent::new(Some((*collection).clone()), actor, context)
        .with_request(hook_request);
    event.app = app.handle();
    let result = trigger_response_chain(
        &app.hooks().on_collection_delete_request,
        &mut event,
        move |event| {
            let app = Arc::clone(&app_handle);
            let fallback = fallback.clone();
            Box::pin(async move {
                if let Some(response) = short_circuit(&mut event.outcome()) {
                    return response;
                }
                let collection = event.collection.take().unwrap_or(fallback);
                finish_collection_delete(&app, collection).await
            })
        },
    )
    .await;
    finish_response_chain(&mut event, result, "delete")
}

/// The default work of `DELETE /api/collections/{collection}` (PocketBase's
/// `collectionDelete` `e.Next()` callback): delete the collection, run the
/// after-delete side effects, and answer `204 No Content`.
async fn finish_collection_delete(app: &App, collection: Collection) -> Response {
    match app.delete_collection(&collection).await {
        Ok(()) => {
            // Go's `OnCollectionAfterDeleteSuccess` hook detaches the live
            // clients authenticated against a deleted auth collection.
            crate::records::unset_clients_auth_for_collection(app, &collection);
            if let Ok(storage) = app.async_storage() {
                let _ = storage.delete_collection_dir(collection.id.clone()).await;
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => {
            tracing::warn!(%error, "delete collection failed");
            // A typed hook error (a model hook returning `Error::Api`) is
            // rendered verbatim, before the delete envelope below.
            if let Some(typed) = typed_hook_error(&error) {
                return typed.into_response();
            }
            // PocketBase builds the message from the references that blocked
            // the delete (`collectionDelete` in `apis/collection.go`):
            // `Failed to delete collection probably due to existing reference
            // in a, b`, and it probes `FindCollectionReferences` on **every**
            // delete failure. A hook abort fires before the core integrity
            // check, so the probe is what decides whether the names are known.
            // The names arrive sorted from the core reference scan.
            let references = match &error {
                ferrobase_core::Error::CollectionReferences { references, .. } => {
                    references.clone()
                }
                // Only a hook abort needs the probe: the core already attached
                // the names to its own reference error, and the remaining
                // failures keep the plain message they had before.
                ferrobase_core::Error::Hook(_) => app
                    .find_collection_references(&collection, std::slice::from_ref(&collection.id))
                    .into_iter()
                    .map(|(referencing, _)| referencing.name)
                    .collect(),
                _ => Vec::new(),
            };
            if !references.is_empty() {
                return ApiError::bad_request(format!(
                    "Failed to delete collection probably due to existing reference in {}",
                    references.join(", ")
                ))
                .into_response();
            }
            ApiError::bad_request("Failed to delete collection").into_response()
        }
    }
}

/// Which of Go's two `collectionCreate`/`collectionUpdate` binds failed.
///
/// `collectionCreate` decodes a minimal `{type, name}` struct first and then
/// the full `core.Collection`, so a first-stage failure uses the "collection
/// type data" envelope. `collectionUpdate` binds only once.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CollectionBodyError {
    Factory,
    Payload,
}

/// Decodes a collection create/update body exactly like Go's
/// `RequestEvent.BindBody` (`tools/router/event.go`).
///
/// Supported encodings mirror Go's lowercase prefix dispatch:
/// `application/json`, `application/x-www-form-urlencoded` and
/// `multipart/form-data`. XML (`text/xml`/`application/xml`) is decoded by Go
/// into the un-tagged model; this server keeps treating it as a bind failure
/// (documented as out of scope for the collection API).
///
/// For `application/x-www-form-urlencoded` and `multipart/form-data` bodies the
/// payload is converted through [`collection_form_payload`], which reproduces
/// the typed struct binder: only fields with a matching `form` tag are read,
/// scalar values come from the first occurrence, `fields.*` is ignored (a
/// slice of structs is not populated by Go), and the `*string` rules are
/// materialized as `""` by the binder's pointer dereference.
async fn read_collection_body(
    request: Request,
    create: bool,
) -> Result<Value, CollectionBodyError> {
    let first_stage = if create {
        CollectionBodyError::Factory
    } else {
        CollectionBodyError::Payload
    };

    // Go's `BindBody` returns before the Content-Type dispatch when the request
    // has no body, leaving the destination struct untouched. That keeps the
    // handler's own validation errors (e.g. `name` required on create).
    if crate::request_body::has_empty_bind_body(&request) {
        return Ok(Value::Object(Map::new()));
    }

    let content_type = crate::request_body::bind_content_type(&request);
    if content_type.starts_with("application/json") {
        let body = to_bytes(request.into_body(), MAX_BODY_BYTES)
            .await
            .map_err(|_| first_stage)?;
        let value = crate::request_body::parse_json_bind_value(&body).map_err(|_| first_stage)?;
        return match value {
            // `json.Unmarshal("null", &struct)` is a no-op: the zero value is
            // what the handler validates.
            Value::Null => Ok(Value::Object(Map::new())),
            Value::Object(map) if create => Ok(Value::Object(collection_factory_seed(map)?)),
            Value::Object(map) => Ok(Value::Object(map)),
            // A non-object value cannot be bound into `core.Collection`.
            _ => Err(first_stage),
        };
    }

    if content_type.starts_with("multipart/form-data")
        || content_type.starts_with("application/x-www-form-urlencoded")
    {
        let pairs = crate::request_body::read_form_pairs(request)
            .await
            .map_err(|()| first_stage)?;
        if create {
            // Go's first bind only decodes `{type, name}`, so its failures use
            // the "collection type data" envelope.
            collection_form_factory(&pairs).map_err(|()| CollectionBodyError::Factory)?;
        }
        let payload = collection_form_payload(&pairs).map_err(|()| CollectionBodyError::Payload)?;
        return Ok(Value::Object(payload));
    }

    Err(first_stage)
}

/// Reproduces the `collectionCreate` pre-bind of the minimal `{type, name}`
/// struct into the collection scaffold.
///
/// That struct is decoded with `json.MatchCaseInsensitiveNames(true)`, so
/// `Name`/`NAME` seed the scaffold even though `core.Collection`'s own
/// `UnmarshalJSON` stays exact-case. `encoding/json` v2 reports both duplicate
/// member names and ambiguous case-insensitive matches as bind failures, so
/// `{"name":..,"Name":..}` and `{"Name":..,"NAME":..}` are rejected here while
/// unknown case variants (e.g. `ListRule`) are not.
fn collection_factory_seed(
    map: Map<String, Value>,
) -> Result<Map<String, Value>, CollectionBodyError> {
    let mut map = map;
    for field in ["name", "type"] {
        let matches: Vec<String> = map
            .keys()
            .filter(|key| key.eq_ignore_ascii_case(field))
            .cloned()
            .collect();
        match matches.as_slice() {
            [] => {}
            [key] => match &map[key] {
                // A JSON `null` leaves the string at its zero value.
                Value::Null => {}
                Value::String(_) if key == field => {}
                Value::String(value) => {
                    let value = value.clone();
                    map.insert(field.to_owned(), Value::String(value));
                }
                _ => return Err(CollectionBodyError::Factory),
            },
            // Go's decoder rejects ambiguous case-insensitive member matches.
            _ => return Err(CollectionBodyError::Factory),
        }
    }
    Ok(map)
}

/// The `form` tag kinds of `core.Collection`'s exported fields.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CollectionFormField {
    Str,
    Bool,
    Int,
    StringList,
}

/// Rules are `*string` fields, so Go's struct binder allocates a new zero
/// string for every rule it visits even when the form omits it. The submitted
/// collection therefore always carries empty-string rules after a form bind
/// (a form create of a `view` collection fails Go's `validation_nil` on
/// `createRule`/`updateRule`/`deleteRule` for exactly this reason).
const COLLECTION_FORM_RULES: [&str; 7] = [
    "listRule",
    "viewRule",
    "createRule",
    "updateRule",
    "deleteRule",
    "authRule",
    "manageRule",
];

const COLLECTION_FORM_TOKENS: [&str; 5] = [
    "authToken",
    "passwordResetToken",
    "emailChangeToken",
    "verificationToken",
    "fileToken",
];

const COLLECTION_FORM_TEMPLATES: [&str; 3] = [
    "verificationTemplate",
    "resetPasswordTemplate",
    "confirmEmailChangeTemplate",
];

/// Returns the binder kind for one `e.Request.Form` key.
///
/// The keys are the exact `form` tags of `core.Collection` (base + auth + view
/// options). Only `System` is reachable under Go's mangled key
/// `Created.Updated.system`: `unmarshalInStructValue` rewrites its running
/// prefix after the untagged `Created`/`Updated` fields, so a plain
/// `system=...` form value is silently ignored by Go.
fn collection_form_field(key: &str) -> Option<CollectionFormField> {
    if matches!(
        key,
        "id" | "name"
            | "type"
            | "viewQuery"
            | "mfa.rule"
            | "authAlert.emailTemplate.subject"
            | "authAlert.emailTemplate.body"
            | "oauth2.mappedFields.id"
            | "oauth2.mappedFields.name"
            | "oauth2.mappedFields.username"
            | "oauth2.mappedFields.avatarURL"
            | "otp.emailTemplate.subject"
            | "otp.emailTemplate.body"
    ) || COLLECTION_FORM_RULES.contains(&key)
    {
        return Some(CollectionFormField::Str);
    }

    if let Some((option, field)) = key.split_once('.') {
        if COLLECTION_FORM_TOKENS.contains(&option) {
            return match field {
                "secret" => Some(CollectionFormField::Str),
                "duration" => Some(CollectionFormField::Int),
                _ => None,
            };
        }
        if COLLECTION_FORM_TEMPLATES.contains(&option) {
            return match field {
                "subject" | "body" => Some(CollectionFormField::Str),
                _ => None,
            };
        }
    }

    match key {
        "indexes" | "passwordAuth.identityFields" => Some(CollectionFormField::StringList),
        "authAlert.enabled"
        | "oauth2.enabled"
        | "passwordAuth.enabled"
        | "mfa.enabled"
        | "otp.enabled"
        | "Created.Updated.system" => Some(CollectionFormField::Bool),
        "mfa.duration" | "otp.duration" | "otp.length" => Some(CollectionFormField::Int),
        _ => None,
    }
}

/// Reproduces `collectionCreate`'s first form bind: the minimal `{type, name}`
/// struct. Only exact `name`/`type` form keys apply (the struct binder is
/// case-sensitive), the first submitted value wins, and `@jsonPayload` is
/// unmarshalled over the struct last (exact-case, complete input required).
fn collection_form_factory(pairs: &[(String, String)]) -> Result<(), ()> {
    let mut payloads = Vec::new();
    for (key, value) in pairs {
        if key == "@jsonPayload" {
            payloads.push(value.as_str());
        }
    }
    for payload in payloads {
        match crate::request_body::parse_json_payload_value(payload.as_bytes())? {
            Value::Null => {}
            Value::Object(map) => {
                for field in ["name", "type"] {
                    match map.get(field) {
                        None | Some(Value::Null) => {}
                        Some(Value::String(_)) => {}
                        Some(_) => return Err(()),
                    }
                }
            }
            _ => return Err(()),
        }
    }
    Ok(())
}

/// Converts an `e.Request.Form` map into the JSON payload Go binds into
/// `core.Collection`.
///
/// Scalar fields take the first submitted value; list fields keep every value
/// in order; `fields.*` and other non-tag keys are ignored; `@jsonPayload`
/// values are merged over the result in order (exact-case, like
/// `json.Unmarshal` into the already-bound model).
fn collection_form_payload(pairs: &[(String, String)]) -> Result<Map<String, Value>, ()> {
    // `UnmarshalRequestData` returns before the struct walk (and with it the
    // rule-pointer materialization) when the merged form map is empty.
    if pairs.is_empty() {
        return Ok(Map::new());
    }
    let mut payload = Value::Object(Map::new());
    let mut seen_scalars = std::collections::HashSet::new();
    let mut list_values: Vec<(&str, Vec<Value>)> = Vec::new();
    let mut serialized_payloads = Vec::new();

    for (key, value) in pairs {
        if key == "@jsonPayload" {
            serialized_payloads.push(value.as_str());
            continue;
        }
        let Some(kind) = collection_form_field(key) else {
            continue;
        };
        match kind {
            CollectionFormField::Str => {
                if seen_scalars.insert(key.as_str()) {
                    let path = collection_form_json_path(key);
                    merge_json(
                        &mut payload,
                        collection_form_nested(path, Value::String(value.clone())),
                    );
                }
            }
            CollectionFormField::Bool => {
                if seen_scalars.insert(key.as_str()) {
                    let parsed = parse_collection_form_bool(value)?;
                    let path = collection_form_json_path(key);
                    merge_json(
                        &mut payload,
                        collection_form_nested(path, Value::Bool(parsed)),
                    );
                }
            }
            CollectionFormField::Int => {
                if seen_scalars.insert(key.as_str()) {
                    let parsed = parse_collection_form_int(value)?;
                    let path = collection_form_json_path(key);
                    merge_json(&mut payload, collection_form_nested(path, json!(parsed)));
                }
            }
            CollectionFormField::StringList => {
                let path = collection_form_json_path(key);
                match list_values
                    .iter_mut()
                    .find(|(existing, _)| *existing == path)
                {
                    Some((_, values)) => values.push(Value::String(value.clone())),
                    None => list_values.push((path, vec![Value::String(value.clone())])),
                }
            }
        }
    }

    for (path, values) in list_values {
        merge_json(
            &mut payload,
            collection_form_nested(path, Value::Array(values)),
        );
    }

    // The struct binder's pointer dereference materializes every rule.
    let Value::Object(object) = &mut payload else {
        unreachable!("collection form payload starts as an object");
    };
    for rule in COLLECTION_FORM_RULES {
        object
            .entry(rule.to_owned())
            .or_insert_with(|| Value::String(String::new()));
    }

    for serialized in serialized_payloads {
        match crate::request_body::parse_json_payload_value(serialized.as_bytes())? {
            Value::Null => {}
            value @ Value::Object(_) => merge_json(&mut payload, value),
            _ => return Err(()),
        }
    }

    let Value::Object(payload) = payload else {
        unreachable!("collection form payload stays an object");
    };
    Ok(payload)
}

/// Maps Go's effective form key to the JSON member path.
///
/// Only `System` differs: the binder reaches it as `Created.Updated.system`
/// (see [`collection_form_field`]) while the API member is `system`.
fn collection_form_json_path(key: &str) -> &str {
    if key == "Created.Updated.system" {
        "system"
    } else {
        key
    }
}

/// Wraps `value` under a dotted JSON path (`a.b.c` → `{"a":{"b":{"c":value}}}`).
fn collection_form_nested(path: &str, value: Value) -> Value {
    let mut segments: Vec<&str> = path.split('.').collect();
    let mut nested = {
        let leaf = segments.pop().expect("form path is not empty");
        json!({ leaf: value })
    };
    for segment in segments.into_iter().rev() {
        nested = json!({ segment: nested });
    }
    nested
}

/// Go's `strconv.ParseBool` with the binder's empty-value shorthand (`""` is
/// `false`).
fn parse_collection_form_bool(raw: &str) -> Result<bool, ()> {
    if raw.is_empty() {
        return Ok(false);
    }
    parse_go_bool(raw).map_err(|_| ())
}

/// Go's `strconv.ParseInt(raw, 0, 64)` with the binder's empty-value shorthand
/// (`""` is `0`).
fn parse_collection_form_int(raw: &str) -> Result<i64, ()> {
    if raw.is_empty() {
        return Ok(0);
    }
    let (negative, rest) = match raw.as_bytes()[0] {
        b'+' => (false, &raw[1..]),
        b'-' => (true, &raw[1..]),
        _ => (false, raw),
    };
    if rest.is_empty() {
        return Err(());
    }
    let (radix, digits) =
        if let Some(value) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
            (16, value)
        } else if let Some(value) = rest.strip_prefix("0b").or_else(|| rest.strip_prefix("0B")) {
            (2, value)
        } else if let Some(value) = rest.strip_prefix("0o").or_else(|| rest.strip_prefix("0O")) {
            (8, value)
        } else if rest.len() > 1 && rest.starts_with('0') {
            (8, &rest[1..])
        } else {
            (10, rest)
        };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
    {
        return Err(());
    }
    let cleaned: String = digits
        .chars()
        .filter(|character| *character != '_')
        .collect();
    if cleaned.is_empty() {
        return Err(());
    }
    let magnitude = i128::from_str_radix(&cleaned, radix).map_err(|_| ())?;
    let value = if negative { -magnitude } else { magnitude };
    i64::try_from(value).map_err(|_| ())
}

async fn read_json(request: Request) -> Option<Value> {
    let body = to_bytes(request.into_body(), MAX_BODY_BYTES).await.ok()?;
    // Go's `BindBody` short-circuits on `ContentLength == 0` (leaving the
    // destination at its zero value) and `json.Unmarshal("null", &struct)` is a
    // no-op, so both decode to an empty object. That keeps the handler's own
    // validation errors (e.g. `name` required on create) instead of a loading
    // error.
    if body.is_empty() {
        return Some(Value::Object(Map::new()));
    }
    let value: Value = serde_json::from_slice(&body).ok()?;
    if value.is_null() {
        return Some(Value::Object(Map::new()));
    }
    Some(value)
}

/// Removes `name` from `body` regardless of its JSON key casing (Go's
/// `json.MatchCaseInsensitiveNames`).
fn remove_field_ci(body: &mut Map<String, Value>, name: &str) -> Option<Value> {
    let key = body
        .keys()
        .find(|key| key.eq_ignore_ascii_case(name))
        .cloned()?;
    body.remove(&key)
}

/// API responses redact auth secrets; a PATCH that omits them must not wipe the
/// stored ones, while a PATCH that explicitly submits a new secret must persist
/// it (Go binds the payload on top of the loaded collection, so an omitted
/// field keeps its value and a submitted one replaces it).
fn preserve_auth_secrets(old: &Collection, new: &mut Collection, patch: &Value) {
    let (Ok(old), Ok(new)) = (old.options.as_auth(), new.options.as_auth_mut()) else {
        return;
    };

    if !submitted_secret(patch, "authToken") {
        new.auth_token.secret.clone_from(&old.auth_token.secret);
    }
    if !submitted_secret(patch, "passwordResetToken") {
        new.password_reset_token
            .secret
            .clone_from(&old.password_reset_token.secret);
    }
    if !submitted_secret(patch, "emailChangeToken") {
        new.email_change_token
            .secret
            .clone_from(&old.email_change_token.secret);
    }
    if !submitted_secret(patch, "verificationToken") {
        new.verification_token
            .secret
            .clone_from(&old.verification_token.secret);
    }
    if !submitted_secret(patch, "fileToken") {
        new.file_token.secret.clone_from(&old.file_token.secret);
    }

    if let (Some(new_providers), Some(old_providers)) =
        (&mut new.oauth2.providers, &old.oauth2.providers)
    {
        for provider in new_providers {
            // Submitting a provider without `clientSecret` keeps the stored
            // one; an explicitly submitted secret (non-empty) wins.
            if provider.client_secret.is_empty()
                && let Some(previous) = old_providers.iter().find(|item| item.name == provider.name)
            {
                provider.client_secret.clone_from(&previous.client_secret);
            }
        }
    }
}

/// Derives and installs a view collection's fields from its `viewQuery`, the
/// way Go's `collectionValidator.run` does before validating the collection.
///
/// Explicitly submitted fields are always replaced (Go does the same). A failed
/// derivation reports `viewQuery` (and, when nothing could be derived, the
/// `fields` requirement) instead of persisting a bogus schema.
async fn derive_view_fields_for_save(
    app: &App,
    collection: &mut Collection,
) -> Vec<ValidationError> {
    if !collection.is_view() {
        return Vec::new();
    }

    let query = collection.view_query().to_owned();
    if query.trim().is_empty() {
        // The static validation emits `viewQuery: Cannot be blank.`; views are
        // exempt from its empty-fields check, so mirror Go's derived-fields
        // requirement here.
        collection.fields.clear();
        return vec![ValidationError::required("fields")];
    }

    // Go's `collectionValidator` derives the fields first (keeping the
    // partially derived list on a missing `id`), then runs `DryRunView` for the
    // 10-record id sample check.
    let collections = app.collections();
    let derive_query = query.clone();
    let derived = app
        .db()
        .with_write(move |conn| {
            Ok(ferrobase_core::view_fields::derive_view_fields(
                conn,
                collections.as_slice(),
                &derive_query,
            ))
        })
        .await;

    let derived = match derived {
        Ok(Ok(derived)) => derived,
        Ok(Err(message)) => {
            collection.fields.clear();
            return invalid_view_query_errors(&message);
        }
        Err(error) => {
            collection.fields.clear();
            return invalid_view_query_errors(&error.to_string());
        }
    };

    collection.fields = derived.fields;
    if derived.missing_id {
        return vec![
            ValidationError::new(
                "validation_missing_primary_key",
                "Missing or invalid \"id\" PK field.",
            )
            .at("fields"),
            invalid_view_query_error(ferrobase_core::view_fields::MISSING_ID_COLUMN),
        ];
    }

    // Go's `checkViewQuery` DryRunView validation (empty/duplicated ids).
    match crate::view_query::dry_run(app, &query, 10).await {
        Ok(_) => Vec::new(),
        Err(message) => vec![invalid_view_query_error(&message)],
    }
}

fn invalid_view_query_errors(message: &str) -> Vec<ValidationError> {
    vec![
        ValidationError::required("fields"),
        invalid_view_query_error(message),
    ]
}

fn invalid_view_query_error(message: &str) -> ValidationError {
    ValidationError::new(
        "validation_invalid_view_query",
        format!("Invalid query - {}", sentenized(message.to_owned())),
    )
    .at("viewQuery")
}

/// Reports whether the PATCH body explicitly carries `<option>.secret`.
///
/// The API representation flattens collection options, but the raw `options`
/// object form is accepted too, so both shapes are checked. A JSON `null` is
/// treated as "not submitted" (Go leaves the existing value untouched when
/// unmarshalling `null` into a string).
fn submitted_secret(patch: &Value, option: &str) -> bool {
    let direct = patch.get(option).and_then(|value| value.get("secret"));
    let nested = patch
        .get("options")
        .and_then(|value| value.get(option))
        .and_then(|value| value.get("secret"));
    direct.or(nested).is_some_and(|secret| !secret.is_null())
}

fn collection_error(message: &str, error: ferrobase_core::Error, _app: &App) -> ApiError {
    tracing::debug!(%error, message);
    // A typed hook error (`Error::Api`, Go's `e.ForbiddenError()`) keeps its own
    // status/message/data instead of the collection envelope.
    if let Some(typed) = typed_hook_error(&error) {
        return typed;
    }
    if let ferrobase_core::Error::Validation(errors) = error {
        return collection_validation_error(message, errors);
    }
    // Go wraps *every* non-validation `App.Save` failure — a model/collection
    // hook abort included — with the handler's
    // `BadRequestError("<message> Raw error: \n"+err, nil)` (`apis/collection.go:109/141`).
    // A hook abort is therefore a 4xx with the raw hook text, not a generic 500.
    if matches!(error, ferrobase_core::Error::Hook(_)) {
        return map_hook_error(HookStage::Collection(message.to_owned()), &error);
    }
    // Go: `BadRequestError("Failed to create/update collection. Raw error: \n"+err.Error(), nil)`.
    // Database failures keep the Go-style sqlite message (the compat oracle
    // asserts it), so the raw text is not re-derived from `Display`.
    collection_hook_error(message, &go_error_message(&error))
}

/// Builds PocketBase's nested `data` object from dotted validation paths.
///
/// `options.authToken.secret` becomes
/// `{"authToken":{"secret":{"code":...,"message":...}}}`: Go validates the auth
/// options as their own struct, so the `options` wrapper is not part of the
/// public error keys (`collection_model_auth_options.go`).
fn validation_error_data(errors: &[ValidationError]) -> Value {
    let mut root = serde_json::Map::new();
    for error in errors {
        let parts: Vec<&str> = error
            .path
            .split('.')
            .filter(|part| !part.is_empty())
            .collect();
        let path: &[&str] = parts.strip_prefix(&["options"]).unwrap_or(&parts);
        if path.is_empty() {
            root.insert(String::new(), error.to_json());
            continue;
        }
        insert_validation_error(&mut root, path, error.to_json());
    }
    Value::Object(root)
}

fn insert_validation_error(map: &mut serde_json::Map<String, Value>, path: &[&str], leaf: Value) {
    if path.is_empty() {
        return;
    }
    if path.len() == 1 {
        map.insert(path[0].to_owned(), leaf);
        return;
    }
    let entry = map
        .entry(path[0].to_owned())
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if let Value::Object(next) = entry {
        insert_validation_error(next, &path[1..], leaf);
    }
}

fn collection_validation_error(message: &str, errors: Vec<ValidationError>) -> ApiError {
    tracing::debug!(?errors, message);
    ApiError::new(
        StatusCode::BAD_REQUEST,
        message,
        validation_error_data(&errors),
    )
}

/// Ports `collectionValidator.checkUniqueName`.
///
/// `original_id` is the persisted collection id on updates (Go excludes it
/// from the name check) and `None` on creates. The name is compared case
/// insensitively; a name matching an existing collection *id* is a separate
/// `validation_collection_name_id_duplicate` error.
fn name_uniqueness_error(
    app: &App,
    collection: &Collection,
    original_id: Option<&str>,
) -> Option<ValidationError> {
    let existing = app.collections();
    name_uniqueness_error_in(existing.as_slice(), collection, original_id)
}

/// [`name_uniqueness_error`] against an explicit schema (the import path
/// validates the post-import collections cache).
fn name_uniqueness_error_in(
    existing: &[Collection],
    collection: &Collection,
    original_id: Option<&str>,
) -> Option<ValidationError> {
    let name = collection.name.to_lowercase();
    if existing
        .iter()
        .any(|other| Some(other.id.as_str()) != original_id && other.name.to_lowercase() == name)
    {
        return Some(
            ValidationError::new(
                "validation_collection_name_exists",
                "Collection name must be unique (case insensitive).",
            )
            .at("name"),
        );
    }
    if existing.iter().any(|other| other.id == collection.name) {
        return Some(
            ValidationError::new(
                "validation_collection_name_id_duplicate",
                "The name must not match an existing collection id.",
            )
            .at("name"),
        );
    }
    None
}

/// Ports Go's `checkUniqueName` table collision rule: a name that is not used
/// by any collection must also not match an existing internal table/view.
async fn internal_table_name_error(
    app: &App,
    collection: &Collection,
    original_name: &str,
) -> Option<ValidationError> {
    if collection.name == original_name
        || app
            .collections()
            .iter()
            .any(|other| other.name.eq_ignore_ascii_case(&collection.name))
    {
        return None;
    }
    let name = collection.name.clone();
    let query = SqliteBuilder
        .select(&["*"])
        .from_table("sqlite_schema")
        .where_(And::new(vec![
            Box::new(is_in("type", vec![json!("table"), json!("view")])),
            Box::new(NewExp::new(
                "LOWER(name) = LOWER({:name})",
                params([("name", json!(&name))]),
            )),
        ]))
        .limit(1);
    let exists = app
        .db()
        .with_conn_retry(move |conn| {
            let sql = sqlite_sql(&query)?;
            conn.query_row(&sql.sql, params_from_iter(sqlite_params(&sql)), |_| Ok(()))
                .optional()
                .map(|row| row.is_some())
        })
        .await
        .unwrap_or(false);
    exists.then(|| {
        ValidationError::new(
            "validation_collection_name_invalid",
            "The name shouldn't match with an existing internal table.",
        )
        .at("name")
    })
}

/// Ports `Collection.updateGeneratedIdIfExists`: a checksum id that is already
/// taken gets a numeric suffix (`pbc_123`, `pbc_1232`, ...).
fn ensure_unique_generated_id(app: &App, collection: &mut Collection) {
    if collection.id.is_empty() {
        return;
    }
    let base = collection.id.clone();
    let mut candidate = base.clone();
    for number in 2..1000 {
        if app.collection(&candidate).is_none() {
            break;
        }
        candidate = format!("{base}{number}");
    }
    collection.id = candidate;
}

/// Validates the collection API rules and auth option rules.
///
/// PocketBase's `collectionValidator.checkRule` parses every non-empty rule
/// against the collection schema on save. Without this, a typo such as
/// `bad &&` is accepted and the corresponding record endpoint fails later.
fn rule_validation_errors(app: &App, collection: &Collection) -> Vec<ValidationError> {
    let collections = app.collections();
    rule_validation_errors_with(collections.as_slice(), collection)
}

/// [`rule_validation_errors`] against an explicit schema (the import path
/// validates the post-import collections cache).
fn rule_validation_errors_with(
    collections: &[Collection],
    collection: &Collection,
) -> Vec<ValidationError> {
    let mut errors = Vec::new();

    for (name, rule) in [
        ("listRule", &collection.list_rule),
        ("viewRule", &collection.view_rule),
        ("createRule", &collection.create_rule),
        ("updateRule", &collection.update_rule),
        ("deleteRule", &collection.delete_rule),
    ] {
        if let Some(rule) = rule {
            // Go: `validation.When(IsView, validation.Nil)` runs before
            // `checkRule` for the write rules of view collections, so a
            // non-null rule reports only `validation_nil` (from the schema
            // validator) and its content is not parsed.
            if collection.is_view() && matches!(name, "createRule" | "updateRule" | "deleteRule") {
                continue;
            }
            check_rule(&mut errors, collection, collections, rule, name);
        }
    }

    if let Ok(options) = collection.options.as_auth() {
        if let Some(rule) = &options.auth_rule {
            check_rule(&mut errors, collection, collections, rule, "authRule");
        }
        match &options.manage_rule {
            Some(rule) if rule.is_empty() => {
                errors.push(
                    ValidationError::new(
                        "validation_nil_or_not_empty_required",
                        "Cannot be blank.",
                    )
                    .at("manageRule"),
                );
            }
            Some(rule) => check_rule(&mut errors, collection, collections, rule, "manageRule"),
            None => {}
        }
        if options.mfa.enabled {
            check_rule(
                &mut errors,
                collection,
                collections,
                &options.mfa.rule,
                "mfa.rule",
            );
        }
    }

    errors
}

fn check_rule(
    errors: &mut Vec<ValidationError>,
    collection: &Collection,
    collections: &[Collection],
    rule: &str,
    path: &str,
) {
    if rule.is_empty() {
        return;
    }
    if let Err(error) = crate::records::validate_rule(collection, collections, rule) {
        errors.push(
            ValidationError::new(
                "validation_invalid_rule",
                format!("Invalid rule. Raw error: {error}"),
            )
            .at(path),
        );
    }
}

/// Ports `RelationField.checkCollectionId`, which needs the collections cache:
///
/// - the referenced collection must exist (matched **by id**, not name),
/// - the relation target cannot change on update,
/// - only view collections may point at another view.
///
/// Field-level static validation already rejects an empty `collectionId`.
/// Ports the `sqlite_master` index-name lookup of Go's `checkIndexes`: an
/// index name must be unique across all collections (except the collection
/// being updated and its previous name).
async fn existing_index_name_errors(
    app: &App,
    collection: &Collection,
    original_name: &str,
) -> Vec<ValidationError> {
    for (index, raw) in collection.indexes.iter().enumerate() {
        let parsed = ferrobase_schema::IndexExpr::parse(raw);
        if !parsed.is_valid() {
            continue;
        }
        let name = parsed.index_name.clone();
        let old_name = original_name.to_owned();
        let new_name = collection.name.clone();
        let query = SqliteBuilder
            .select(&["tbl_name"])
            .from_table("sqlite_master")
            .where_(And::new(vec![
                Box::new(RawExpr::new("type = 'index'", Vec::new())),
                Box::new(NewExp::new(
                    "LOWER(tbl_name) != LOWER({:old})",
                    params([("old", json!(&old_name))]),
                )),
                Box::new(NewExp::new(
                    "LOWER(tbl_name) != LOWER({:new})",
                    params([("new", json!(&new_name))]),
                )),
                Box::new(NewExp::new(
                    "LOWER(name) = LOWER({:index})",
                    params([("index", json!(&name))]),
                )),
            ]))
            .limit(1);
        let used = app
            .db()
            .with_conn_retry(move |conn| {
                let sql = sqlite_sql(&query)?;
                conn.query_row(&sql.sql, params_from_iter(sqlite_params(&sql)), |row| {
                    row.get::<_, String>(0)
                })
            })
            .await
            .ok();
        if let Some(used) = used {
            return vec![
                ValidationError::new(
                    "validation_existing_index_name",
                    format!("The index name is already used in {used} collection."),
                )
                .with_params([("usedTableName", json!(used))])
                .at(format!("indexes.{index}")),
            ];
        }
    }
    Vec::new()
}

/// Returns `true` when a schema level index error was already collected.
fn has_index_validation_error(errors: &[ValidationError]) -> bool {
    errors
        .iter()
        .any(|error| error.path == "indexes" || error.path.starts_with("indexes."))
}

/// Go runs the password identity-field checks after the whole auth options
/// struct validated, so a failing `authRule`/`manageRule`/`mfa.rule` suppresses
/// them.
fn drop_gated_identity_field_errors(
    validation_errors: &mut Vec<ValidationError>,
    rule_errors: &[ValidationError],
) {
    if rule_errors
        .iter()
        .any(|error| matches!(error.path.as_str(), "authRule" | "manageRule" | "mfa.rule"))
    {
        validation_errors.retain(|error| {
            error.path != "options.passwordAuth.identityFields"
                && error.path != "passwordAuth.identityFields"
        });
    }
}

/// Returns `true` when Go's staged `Fields` validation stopped before
/// `checkFieldValidators` (duplicates, missing PK, reserved auth names).
fn fields_validation_skipped(errors: &[ValidationError]) -> bool {
    errors.iter().any(|error| {
        error.path == "fields"
            || matches!(
                error.code.as_str(),
                "validation_duplicated_field_id"
                    | "validation_duplicated_field_name"
                    | "validation_reserved_field_name"
                    | "validation_missing_primary_key"
            )
    })
}

fn relation_validation_errors(
    app: &App,
    collection: &Collection,
    original: Option<&Collection>,
) -> Vec<ValidationError> {
    let collections = app.collections();
    relation_validation_errors_with(collections.as_slice(), collection, original)
}

fn relation_validation_errors_with(
    collections: &[Collection],
    collection: &Collection,
    original: Option<&Collection>,
) -> Vec<ValidationError> {
    let mut errors = Vec::new();
    for (index, field) in collection.fields.iter().enumerate() {
        if field.field_type != ferrobase_schema::FieldType::Relation {
            continue;
        }
        let Ok(options) = field.as_relation() else {
            continue;
        };
        let collection_id = options.collection_id.as_str();
        if collection_id.is_empty() {
            continue;
        }

        if let Some(original) = original
            && let Some(old_field) = original.fields.iter().find(|item| item.id == field.id)
            && old_field.field_type == ferrobase_schema::FieldType::Relation
            && let Ok(old_options) = old_field.as_relation()
            && old_options.collection_id != collection_id
        {
            errors.push(
                ValidationError::new(
                    "validation_field_relation_change",
                    "The relation collection cannot be changed.",
                )
                .at(format!("fields.{index}.collectionId")),
            );
            continue;
        }

        match collections
            .iter()
            .find(|candidate| candidate.id == collection_id)
        {
            None => errors.push(
                ValidationError::new(
                    "validation_field_relation_missing_collection",
                    "The relation collection doesn't exist.",
                )
                .at(format!("fields.{index}.collectionId")),
            ),
            Some(target) if !collection.is_view() && target.is_view() => errors.push(
                ValidationError::new(
                    "validation_relation_field_non_view_base_collection",
                    "Only view collections are allowed to have relations to other views.",
                )
                .at(format!("fields.{index}.collectionId")),
            ),
            Some(_) => {}
        }
    }
    errors
}

fn merge_json(base: &mut Value, patch: Value) {
    match (base, patch) {
        (Value::Object(base_map), Value::Object(patch_map)) => {
            for (key, value) in patch_map {
                if let Some(existing) = base_map.get_mut(&key) {
                    merge_json(existing, value);
                } else {
                    base_map.insert(key, value);
                }
            }
        }
        (base, patch) => *base = patch,
    }
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// `GET /api/collections/meta/scaffolds` — default collection templates used by
/// the dashboard when creating a new collection.
pub(crate) async fn scaffolds(State(app): State<Arc<App>>, request: Request) -> Response {
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::GET {
        return ApiError::not_found().into_response();
    }
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }

    // PocketBase generates one random id per scaffold request and uses it for
    // the default auth indexes, then clears the collection id before returning
    // the templates (`apis/collection.go:collectionScaffolds`). Without the
    // random id every auth scaffold would reuse the empty-name checksum in its
    // index names and the second created auth collection would collide.
    let scaffold_id = ferrobase_auth::random::random_string_with_alphabet(
        10,
        "abcdefghijklmnopqrstuvwxyz0123456789",
    )
    .unwrap_or_else(|_| "scaffold01".to_owned());

    let mut base = ferrobase_schema::Collection::new_base("");
    base.id.clear();
    let mut auth = ferrobase_schema::Collection::new_auth_with_id("", &scaffold_id);
    auth.id.clear();
    let mut view = ferrobase_schema::Collection::new_view("");
    view.id.clear();

    let _ = app;
    Json(json!({
        "base": base.to_api_value(),
        "auth": auth.to_api_value(),
        "view": view.to_api_value(),
    }))
    .into_response()
}

/// `GET /api/collections/meta/oauth2-providers` — provider metadata used by the
/// dashboard's auth settings.
pub(crate) async fn oauth2_providers(State(_app): State<Arc<App>>, request: Request) -> Response {
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::GET {
        return ApiError::not_found().into_response();
    }
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }
    let providers: Value =
        serde_json::from_str(include_str!("oauth2_providers.json")).unwrap_or_else(|_| json!([]));
    Json(providers).into_response()
}

/// `PUT /api/collections/import` — imports (upserts) a collections configuration.
///
/// Mirrors PocketBase's `collectionsImport` + `core.ImportCollections`:
/// existing collections are matched by id or name and merged, views are saved
/// after the other collections (their query may reference them), and when
/// `deleteMissing` is set every non-system collection that is not part of the
/// import is removed.
///
/// Like Go's `ImportCollections`, all deletes and saves run inside one
/// transaction (a [`ferrobase_db::TransactionScope`]): if a later collection
/// fails to save, the earlier deletes/saves are rolled back. The in-memory
/// collections cache follows Go's observable behavior, including the stale
/// entry that a failed *first* save leaves behind (see [`ImportAbort`]).
pub(crate) async fn import(State(app): State<Arc<App>>, request: Request) -> Response {
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::PUT {
        return ApiError::not_found().into_response();
    }
    if let Err(error) = require_superuser(&request) {
        return error.into_response();
    }

    // Captured before the body is read: `OnCollectionsImportRequest` (plain,
    // untagged) fires after the form is validated and before the import
    // applies anything, and its event carries the request metadata.
    let hook_meta = if app.hooks().on_collections_import_request.is_empty() {
        None
    } else {
        Some(collection_hook_meta(&request))
    };

    // Go binds the import form from JSON and from urlencoded/multipart bodies
    // (`BindBody`); form values stay strings, so a `collections` value can never
    // populate the `[]map[string]any` field (Go errors with the same loading
    // envelope). Missing keys reach the required validation.
    let form_encoded =
        crate::request_body::is_urlencoded(&request) || crate::request_body::is_multipart(&request);
    let body = if form_encoded {
        crate::request_body::read_object(request).await
    } else {
        match read_json(request).await {
            Some(Value::Object(map)) => Some(map),
            _ => None,
        }
    };
    let Some(mut body) = body else {
        return import_load_error();
    };

    // encoding/json treats a missing/null `deleteMissing` as false.
    let delete_missing = match remove_field_ci(&mut body, "deleteMissing") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => value,
        // The form binder runs `strconv.ParseBool` on the raw text (an empty
        // value is the zero bool, i.e. `f`).
        Some(Value::String(text)) if form_encoded => {
            let text = if text.is_empty() { "f" } else { text.as_str() };
            match parse_go_bool(text) {
                Ok(value) => value,
                Err(_) => return import_load_error(),
            }
        }
        Some(_) => return import_load_error(),
    };

    // `validation.Field(&form.Collections, validation.Required)`.
    let items = match remove_field_ci(&mut body, "collections") {
        None | Some(Value::Null) => return import_blank_collections(),
        Some(Value::Array(items)) if items.is_empty() => return import_blank_collections(),
        Some(Value::Array(items)) => items,
        // A non-array value fails to unmarshal into the form's slice.
        Some(_) => return import_load_error(),
    };

    let mut raw_items = Vec::with_capacity(items.len());
    for item in items {
        match item {
            Value::Object(map) => raw_items.push(Value::Object(map)),
            _ => return import_load_error(),
        }
    }

    match import_collections(&app, raw_items, delete_missing, hook_meta).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(response) => response,
    }
}

struct PlannedCollection {
    collection: Collection,
    original: Option<Collection>,
    /// The id was generated by the server (the client did not submit one), so
    /// `updateGeneratedIdIfExists` may suffix it on a checksum collision.
    auto_id: bool,
}

/// The fully validated, ordered work of an import, ready to be applied.
struct PlannedImport {
    /// Non-system collections removed first (`deleteMissing`), in cache order.
    to_delete: Vec<Collection>,
    /// Imported collections with views last (their query may reference the
    /// other imported collections).
    to_save: Vec<PlannedCollection>,
}

/// Rebuilds the import plan around the list an `on_collections_import_request`
/// handler left in the event.
///
/// The plan entry is matched by collection id so an in-place mutation (or a
/// rename) keeps the `original`/`auto_id` metadata the uniqueness simulation
/// needs. Collections the handler *added* have no plan entry: their stored
/// counterpart is looked up by id or name, exactly like the initial bind.
/// Plan entries the handler removed are dropped from the import.
fn reconcile_planned_import(
    planned: Vec<PlannedCollection>,
    replaced: Vec<Collection>,
    existing: &[Collection],
) -> Vec<PlannedCollection> {
    let mut by_id: HashMap<String, PlannedCollection> = planned
        .into_iter()
        .map(|planned| (planned.collection.id.clone(), planned))
        .collect();

    replaced
        .into_iter()
        .map(|collection| {
            let (original, auto_id) = match by_id.remove(&collection.id) {
                Some(planned) => (planned.original, planned.auto_id),
                None => (
                    existing
                        .iter()
                        .find(|candidate| {
                            candidate.id == collection.id || candidate.name == collection.name
                        })
                        .cloned(),
                    false,
                ),
            };
            PlannedCollection {
                collection,
                original,
                auto_id,
            }
        })
        .collect()
}

/// Validates the whole payload and plans the import without writing anything.
///
/// Matching, merging, field extension and the row-uniqueness checks happen
/// before the transaction starts so a bad payload with a duplicate id/name
/// never touches the database. Table/index failures are *not* pre-simulated:
/// [`apply_import`] lets the real save report them, which keeps the failure
/// ordering (insert row -> create table -> create indexes) identical to Go.
async fn import_collections(
    app: &App,
    raw_items: Vec<Value>,
    delete_missing: bool,
    hook_meta: Option<HookMeta>,
) -> Result<(), Response> {
    let mut planned = plan_import(app, raw_items, delete_missing, hook_meta).await?;

    // The whole apply phase runs on one transaction-scoped connection so a
    // later failure rolls back the earlier deletes and saves. The write
    // helpers are the `*_without_cache` variants: this function owns the cache
    // publication point, mirroring PocketBase's hooks (see `ImportAbort`).
    let transaction = match app.db().begin_transaction_scope().await {
        Ok(transaction) => transaction,
        Err(error) => return Err(import_failure(raw_import_error(&error))),
    };

    match transaction
        .run(async {
            match apply_import(app, &mut planned).await {
                Ok(()) => validate_planned_import(app, &planned).map_err(|response| ImportAbort {
                    response,
                    keep_uncommitted_cache: false,
                }),
                Err(abort) => Err(abort),
            }
        })
        .await
    {
        Ok(()) => match transaction.commit() {
            Ok(()) => {
                if let Err(error) = app.reload_collections().await {
                    tracing::warn!(%error, "failed to reload collections cache after import");
                }
                // Like Go's per-save `resaveViewsWithChangedFields`, refresh
                // views that were not part of the payload after the schema
                // changes committed.
                if let Err(error) = app.resync_view_fields(&[]).await {
                    tracing::warn!(%error, "failed to resync view fields after import");
                }
                // The import bypasses the per-save cache publication points, so
                // publish the cross-process marker once the transaction is
                // committed and the local cache is reloaded.
                app.notify_collections_changed().await;
                Ok(())
            }
            Err(error) => {
                if let Err(rollback) = transaction.rollback() {
                    tracing::warn!(%rollback, "failed to roll back collections import");
                }
                if let Err(reload) = app.reload_collections().await {
                    tracing::warn!(%reload, "failed to reload collections cache after import");
                }
                Err(import_failure(raw_import_error(&error)))
            }
        },
        Err(ImportAbort {
            response,
            keep_uncommitted_cache,
        }) => {
            if let Err(error) = transaction.rollback() {
                tracing::warn!(%error, "failed to roll back collections import");
            }
            // When the very first write failed there is no "after success"
            // callback to reload the committed state, so PocketBase keeps the
            // uncommitted rows its failed save published.
            if !keep_uncommitted_cache && let Err(error) = app.reload_collections().await {
                tracing::warn!(%error, "failed to reload collections cache after import");
            }
            Err(response)
        }
    }
}

/// A failed import: the HTTP response plus whether the in-memory collections
/// cache must keep the uncommitted (rolled back) rows.
///
/// PocketBase reloads the cache in two places while an import runs: the
/// per-save `defer` (on the transaction connection, so it sees the imported
/// rows) and the `OnModelAfterCreateSuccess` callback registered by the
/// transaction, which runs after a *successful* save when the transaction
/// completes. On a rollback those callbacks reload from the committed
/// database and clear the cache, unless the first save already failed: then no
/// callback was registered and the stale row stays visible through
/// `GET /api/collections/{name}` until the next collection save.
struct ImportAbort {
    response: Response,
    keep_uncommitted_cache: bool,
}

/// Applies the planned deletes and saves on the scoped transaction connection.
async fn apply_import(app: &App, planned: &mut PlannedImport) -> Result<(), ImportAbort> {
    // The view field derivation needs the schema as it exists inside the
    // transaction; the in-memory cache is still pre-import here.
    let mut schema = app.collections().as_ref().clone();
    let mut writes = 0usize;

    for collection in &planned.to_delete {
        if let Err(error) = app.delete_collection_without_cache(collection).await {
            return Err(ImportAbort {
                response: import_failure(raw_import_error(&go_error_message(&error))),
                keep_uncommitted_cache: false,
            });
        }
        writes += 1;
        schema.retain(|existing| existing.id != collection.id);
    }

    for planned_collection in &mut planned.to_save {
        // Go's `CreateTable("")` does not fail for an empty collection name
        // (SQLite accepts the quoted empty identifier), so the collection is
        // saved and later rejected by the validator's `Required` name rule.
        if planned_collection.collection.name.is_empty() {
            continue;
        }
        match app
            .save_collection_with_schema(
                &mut planned_collection.collection,
                planned_collection.original.as_ref(),
                schema.as_slice(),
            )
            .await
        {
            Ok(()) => {
                writes += 1;
                // Save derives the view fields in place; validation and the
                // following saves must see the saved model (Go's `cv.new`).
                let saved = planned_collection.collection.clone();
                match schema.iter_mut().find(|existing| existing.id == saved.id) {
                    Some(existing) => *existing = saved,
                    None => schema.push(saved),
                }
            }
            Err(error) => {
                // A failed `createCollectionIndexes` surfaces as the bare
                // validation errors (`data.indexes`) because Go unwraps the
                // `failed to save collection ...` wrapper via `errors.As`.
                let response = match &error {
                    ferrobase_core::Error::Validation(errors) => {
                        import_save_validation_failure(errors)
                    }
                    other => import_failure(format!(
                        "Failed to import the collections configuration. Raw error:\nfailed to save collection {:?}: {}",
                        planned_collection.collection.name,
                        go_error_message(other)
                    )),
                };
                // PocketBase's failed save published the uncommitted rows and
                // there is no completion callback to undo it when nothing was
                // written before.
                let keep_uncommitted_cache = writes == 0;
                if keep_uncommitted_cache && let Err(reload) = app.reload_collections().await {
                    tracing::warn!(%reload, "failed to reload collections cache after import");
                }
                return Err(ImportAbort {
                    response,
                    keep_uncommitted_cache,
                });
            }
        }
    }

    Ok(())
}

/// `collectionValidator.run()` for every imported collection, on the schema as
/// persisted after the saves (this also sees relations to other collections
/// from the same payload). Go validates only after saving the whole payload, so
/// this runs after [`apply_import`] inside the import transaction.
fn validate_planned_import(app: &App, planned: &PlannedImport) -> Result<(), Response> {
    let deleted_ids: std::collections::HashSet<&str> = planned
        .to_delete
        .iter()
        .map(|collection| collection.id.as_str())
        .collect();
    let mut schema: Vec<Collection> = app
        .collections()
        .iter()
        .filter(|collection| !deleted_ids.contains(collection.id.as_str()))
        .cloned()
        .collect();
    for planned_collection in &planned.to_save {
        match schema
            .iter_mut()
            .find(|collection| collection.id == planned_collection.collection.id)
        {
            Some(existing) => *existing = planned_collection.collection.clone(),
            None => schema.push(planned_collection.collection.clone()),
        }
    }

    for planned_collection in &planned.to_save {
        let collection = &planned_collection.collection;
        let mut validation_errors = match &planned_collection.original {
            Some(original) => match collection.validate_update(original) {
                Ok(()) => Vec::new(),
                Err(error) => error.validation_errors(),
            },
            None => match collection.validate() {
                Ok(()) => Vec::new(),
                Err(error) => error.validation_errors(),
            },
        };
        // The import path runs `SaveNoValidate` and then the collection
        // validator (PB's `ImportCollections`), so the same registry check
        // applies to imported provider names.
        let provider_errors = oauth2_provider_registry_errors(collection, &validation_errors);
        validation_errors.extend(provider_errors);
        let rule_errors = rule_validation_errors_with(&schema, collection);
        drop_gated_identity_field_errors(&mut validation_errors, &rule_errors);
        validation_errors.extend(rule_errors);
        if !fields_validation_skipped(&validation_errors) {
            validation_errors.extend(relation_validation_errors_with(
                &schema,
                collection,
                planned_collection.original.as_ref(),
            ));
        }
        if let Some(error) =
            name_uniqueness_error_in(&schema, collection, Some(collection.id.as_str()))
        {
            validation_errors.push(error);
        }
        if !validation_errors.is_empty() {
            return Err(import_validation_failure(collection, &validation_errors));
        }
    }

    Ok(())
}

fn raw_import_error(error: &impl std::fmt::Display) -> String {
    format!("Failed to import the collections configuration. Raw error:\n{error}")
}

/// Renders a collection save error the way PocketBase's `SaveNoValidate` path
/// does: SQLite failures keep the Go driver's `SQL logic error: ... (N)` text
/// (the Rust DB wrapper prefixes them with `sqlite error:`).
fn go_error_message(error: &ferrobase_core::Error) -> String {
    match error {
        ferrobase_core::Error::Db(ferrobase_db::Error::Sqlite(sqlite)) => {
            ferrobase_schema::sqlite_error_message(sqlite)
        }
        ferrobase_core::Error::Db(other) => other.to_string(),
        ferrobase_core::Error::Schema(message) => message.clone(),
        other => other.to_string(),
    }
}

/// The import response for validation errors raised *while saving* a collection
/// (Go's `createCollectionIndexes` failures): the errors are top-level
/// (`data.indexes`) and rendered by the regular API error renderer.
fn import_save_validation_failure(errors: &[ferrobase_schema::ValidationError]) -> Response {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "Failed to import collections.",
        validation_error_data(errors),
    )
    .into_response()
}

// `Response` is axum's own (large) type and is already what every API handler
// returns; boxing it here would only push the indirection into the callers.
#[allow(clippy::result_large_err)]
async fn plan_import(
    app: &App,
    raw_items: Vec<Value>,
    delete_missing: bool,
    hook_meta: Option<HookMeta>,
) -> Result<PlannedImport, Response> {
    let existing = app.collections();
    // Tables/views that don't belong to a collection (`_migrations`, etc.).
    // `SaveNoValidate` fails when a new collection tries to create one of
    // these tables, so it must be part of the simulation.
    let query = SqliteBuilder
        .select(&["name"])
        .from_table("sqlite_schema")
        .where_(is_in("type", vec![json!("table"), json!("view")]));
    let internal_tables: Vec<String> = app
        .db()
        .with_conn_retry(move |conn| {
            let sql = sqlite_sql(&query)?;
            let mut statement = conn.prepare(&sql.sql)?;
            let rows = statement.query_map(params_from_iter(sqlite_params(&sql)), |row| {
                row.get::<_, String>(0)
            })?;
            rows.collect::<Result<Vec<_>, _>>()
        })
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|table| {
            !existing
                .iter()
                .any(|collection| collection.name.eq_ignore_ascii_case(table))
        })
        .collect();

    // Phase 1: decode every submitted collection. Go unmarshals the whole
    // payload before touching the database, so a bind failure anywhere wins
    // over any save/validation error.
    let mut planned: Vec<PlannedCollection> = Vec::with_capacity(raw_items.len());
    for raw in raw_items {
        if let Err(error) = ferrobase_schema::check_collection_bind_types(&raw) {
            return Err(import_failure(raw_import_error(&error)));
        }

        let identifier = raw
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .or_else(|| raw.get("name").and_then(Value::as_str))
            .unwrap_or_default()
            .to_owned();

        let original = existing
            .iter()
            .find(|collection| collection.id == identifier || collection.name == identifier)
            .cloned();
        let auto_id = original.is_none()
            && raw
                .get("id")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty);

        // Existing collections are deep-copied and the import payload is
        // unmarshaled on top of them (partial imports keep omitted settings).
        let mut base = match &original {
            Some(collection) => collection.to_db_value(),
            None => json!({}),
        };

        if original.is_some()
            && delete_missing
            && !raw
                .as_object()
                .is_some_and(|object| object.contains_key("fields"))
            && let Value::Object(map) = &mut base
        {
            map.insert("fields".to_owned(), Value::Array(Vec::new()));
        }

        merge_json(&mut base, raw);

        // Existing collections are unmarshaled over their stored model, so
        // omitted auth options keep their zero values instead of the factory
        // defaults used for brand new collections.
        let parsed = if original.is_some() {
            Collection::from_api_value_without_defaults(base)
        } else {
            Collection::from_api_value(base)
        };
        let mut collection = match parsed {
            Ok(collection) => collection,
            Err(error) => {
                return Err(import_failure(raw_import_error(&error)));
            }
        };

        if let Some(original) = &original {
            extend_imported_fields(&mut collection, original, delete_missing);
        }

        collection.prepare_for_save();
        planned.push(PlannedCollection {
            collection,
            original,
            auto_id,
        });
    }

    // PocketBase's `OnCollectionsImportRequest` stage: the submitted payload is
    // decoded (the model objects the save would receive exist), nothing has
    // been written yet. The planning of the deletes/saves is the chain's
    // terminal handler, so a handler that never calls `next()` leaves the
    // import untouched and answers PocketBase's empty `200 OK`. A handler may
    // replace the list and `delete_missing`; the event is read at `next()`
    // time. A handler that writes a response wins over both: the API returns it
    // and the import is never planned, so nothing is written. A handler error
    // aborts the import with the generic 400 envelope (the outer transaction
    // never opens).
    let Some((actor, context, hook_request)) = hook_meta else {
        return finish_import_plan(planned, delete_missing, existing, internal_tables);
    };

    let before: Vec<Collection> = planned
        .iter()
        .map(|planned| planned.collection.clone())
        .collect();
    let mut event =
        CollectionsImportRequestEvent::new(before.clone(), delete_missing, actor, context)
            .with_request(hook_request);
    event.app = app.handle();

    // The default work's `PlannedImport`/error travels through a one-shot cell;
    // a response the handler wrote is taken from the event's own slot.
    let planned_slot = Arc::new(std::sync::Mutex::new(Some(planned)));
    let outcome = Arc::new(std::sync::Mutex::new(
        None::<Result<PlannedImport, Response>>,
    ));
    let existing_handle = Arc::clone(&existing);
    let outcome_handle = Arc::clone(&outcome);
    let before_handle = before.clone();
    let result = app
        .hooks()
        .on_collections_import_request
        .trigger_chain(
            &mut event,
            move |event: &mut CollectionsImportRequestEvent| {
                let planned = Arc::clone(&planned_slot);
                let existing = Arc::clone(&existing_handle);
                let outcome = Arc::clone(&outcome_handle);
                let before = before_handle.clone();
                let internal_tables = internal_tables.clone();
                Box::pin(async move {
                    // A handler that already answered the request must not be
                    // answered twice: a written response short-circuits the
                    // plan (PocketBase's `e.Written()`).
                    if let Some(response) = event.take_response() {
                        ResponseSlot::set_response(event, response);
                        return Ok(());
                    }
                    // The chain cursor already decides whether the default
                    // runs (`next()` called); the legacy flag is derived in
                    // `outcome()`, so the default no longer consults it.
                    let Some(planned) = planned.lock().unwrap().take() else {
                        return Ok(());
                    };
                    let delete_missing = event.delete_missing;
                    let planned = if event.collections == before {
                        planned
                    } else {
                        reconcile_planned_import(
                            planned,
                            std::mem::take(&mut event.collections),
                            existing.as_slice(),
                        )
                    };
                    let planned =
                        finish_import_plan(planned, delete_missing, existing, internal_tables);
                    *outcome.lock().unwrap() = Some(planned);
                    Ok(())
                })
            },
        )
        .await;

    if let Err(handler_error) = result {
        // A stored response is already on the wire in Go, so it wins over the
        // handler error exactly like every other request hook.
        if let Some(response) = response_override(&mut event) {
            return Err(response);
        }
        tracing::warn!(%handler_error, "collections import request hook failed");
        return Err(map_hook_error(HookStage::Request, &handler_error).into_response());
    }
    // A response the handler wrote replaces the default import entirely: the
    // plan is dropped, the transaction never opens and nothing is written.
    if let Some(response) = response_override(&mut event) {
        return Err(response);
    }
    match outcome.lock().unwrap().take() {
        Some(planned) => planned,
        // No `next()` and no stored response: the empty `200 OK`.
        None => Err(default_skipped_response()),
    }
}

/// The default work of `PUT /api/collections/import` (PocketBase's
/// `collectionsImport` `e.Next()` callback): order the views last, plan the
/// `deleteMissing` set and simulate `SaveNoValidate` over the imported list.
fn finish_import_plan(
    mut planned: Vec<PlannedCollection>,
    delete_missing: bool,
    existing: Arc<Vec<Collection>>,
    internal_tables: Vec<String>,
) -> Result<PlannedImport, Response> {
    // Views last: their query may depend on the other imported collections.
    planned.sort_by_key(|planned| planned.collection.is_view());

    let imported_ids: std::collections::HashSet<String> = planned
        .iter()
        .map(|planned| planned.collection.id.clone())
        .collect();

    // Delete missing non-system collections before saving imports (a freed
    // name/id can be reused by the imported configuration). The list is
    // snapshotted from the pre-transaction cache; the deletes themselves are
    // applied inside the transaction (see `apply_import`).
    let mut to_delete = Vec::new();
    if delete_missing {
        for collection in existing.iter() {
            if collection.system || imported_ids.contains(&collection.id) {
                continue;
            }
            to_delete.push(collection.clone());
        }
    }
    let deleted_ids: std::collections::HashSet<&str> = to_delete
        .iter()
        .map(|collection| collection.id.as_str())
        .collect();
    let updated_ids: std::collections::HashSet<String> = planned
        .iter()
        .filter_map(|planned| planned.original.as_ref())
        .map(|original| original.id.clone())
        .collect();

    // Phase 2: simulate `SaveNoValidate` in order. The Go import writes the
    // `_collections` row (unique id/name) and only then syncs the table and its
    // indexes, so the first failure decides which raw error is returned.
    let mut live_names: std::collections::HashSet<String> = existing
        .iter()
        .filter(|collection| !deleted_ids.contains(collection.id.as_str()))
        .filter(|collection| !updated_ids.contains(collection.id.as_str()))
        .map(|collection| collection.name.clone())
        .collect();
    let mut live_ids: std::collections::HashSet<String> = existing
        .iter()
        .filter(|collection| !deleted_ids.contains(collection.id.as_str()))
        .filter(|collection| !updated_ids.contains(collection.id.as_str()))
        .map(|collection| collection.id.clone())
        .collect();
    let mut saved_names: Vec<String> = Vec::new();
    let mut live_tables: Vec<String> = existing
        .iter()
        .filter(|collection| !deleted_ids.contains(collection.id.as_str()))
        .filter(|collection| !updated_ids.contains(collection.id.as_str()))
        .map(|collection| collection.name.clone())
        .collect();

    for planned in &mut planned {
        if planned.original.is_none() {
            if planned.auto_id && live_ids.contains(&planned.collection.id) {
                // `updateGeneratedIdIfExists` appends a counter instead of
                // failing the import for a server-generated checksum id.
                let base = planned.collection.id.clone();
                let mut candidate = base.clone();
                for number in 2..1000 {
                    if !live_ids.contains(&candidate) {
                        break;
                    }
                    candidate = format!("{base}{number}");
                }
                planned.collection.id = candidate;
            }
            if live_ids.contains(&planned.collection.id) {
                return Err(import_failure(format!(
                    "Failed to import the collections configuration. Raw error:\nfailed to save collection {:?}: constraint failed: UNIQUE constraint failed: _collections.id (1555)",
                    planned.collection.name
                )));
            }
            live_ids.insert(planned.collection.id.clone());
        }

        if live_names.contains(&planned.collection.name) {
            return Err(import_failure(format!(
                "Failed to import the collections configuration. Raw error:\nfailed to save collection {:?}: constraint failed: UNIQUE constraint failed: _collections.name (2067)",
                planned.collection.name
            )));
        }
        live_names.insert(planned.collection.name.clone());

        // SQLite table names are case-insensitive, so a name that differs only
        // by case fails later, when the table is created.
        let case_variant = live_tables.iter().chain(saved_names.iter()).any(|name| {
            name.eq_ignore_ascii_case(&planned.collection.name) && name != &planned.collection.name
        }) || internal_tables
            .iter()
            .any(|table| table.eq_ignore_ascii_case(&planned.collection.name));
        if case_variant {
            return Err(import_failure(format!(
                "Failed to import the collections configuration. Raw error:\nfailed to save collection {:?}: SQL logic error: table `{}` already exists (1)",
                planned.collection.name, planned.collection.name
            )));
        }
        saved_names.push(planned.collection.name.clone());
        live_tables.push(planned.collection.name.clone());
    }

    Ok(PlannedImport {
        to_delete,
        to_save: planned,
    })
}

/// Merges the existing fields into the imported collection like
/// `core.ImportCollections` does.
///
/// With `deleteMissing` only system fields are kept; otherwise all omitted
/// fields are restored, reusing the existing id when the same name+type is
/// present in the import (to avoid an accidental column drop/recreate).
fn extend_imported_fields(
    collection: &mut Collection,
    original: &Collection,
    delete_missing: bool,
) {
    for field in &original.fields {
        if !field.system && delete_missing {
            continue;
        }
        if collection.field_by_id(&field.id).is_some() {
            continue;
        }
        if let Some(found) = collection.field_mut(&field.name)
            && found.field_type == field.field_type
        {
            found.id = field.id.clone();
            continue;
        }
        collection.add_field(field.clone());
    }
}

/// Mirrors PocketBase's `inflector.Sentenize`: ensures the message ends with
/// sentence punctuation (the API error helper applies this to every message).
fn sentenized(mut message: String) -> String {
    match message.chars().last() {
        Some('.') | Some('!') | Some('?') | None => {}
        Some(_) => message.push('.'),
    }
    message
}

fn import_blank_collections() -> Response {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "An error occurred while validating the submitted data.",
        json!({"collections": {"code": "validation_required", "message": "Cannot be blank."}}),
    )
    .into_response()
}

fn import_load_error() -> Response {
    ApiError::bad_request("An error occurred while loading the submitted data.").into_response()
}

fn import_failure(raw_message: String) -> Response {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "Failed to import collections.",
        json!({
            "collections": {
                "code": "validation_collections_import_failure",
                "message": sentenized(raw_message),
            }
        }),
    )
    .into_response()
}

fn import_validation_failure(collection: &Collection, errors: &[ValidationError]) -> Response {
    // Go serializes the raw `validation.Errors` value with `json.Marshal`:
    // nested maps keyed by path segment whose leaves are the rendered message
    // strings, e.g. `{"fields":{"1":{"collectionId":"The relation collection
    // doesn't exist."}}}`. The API error renderer is *not* involved here.
    let mut data = serde_json::Map::new();
    for validation_error in errors {
        let parts: Vec<&str> = validation_error
            .path
            .split('.')
            .filter(|part| !part.is_empty())
            .collect();
        // Go validates the flattened auth options struct, so `options.*` is
        // not part of the public error keys (same as the API renderer).
        let parts: &[&str] = parts.strip_prefix(&["options"]).unwrap_or(&parts);
        insert_import_validation_error(
            &mut data,
            parts,
            Value::String(go_raw_validation_message(
                &validation_error.code,
                &validation_error.message,
            )),
        );
    }

    let serialized =
        serde_json::to_string_pretty(&Value::Object(data)).unwrap_or_else(|_| "{}".to_owned());

    import_failure(format!(
        "Data validations failed for collection {:?} ({}):\n{}",
        collection.name, collection.id, serialized
    ))
}

fn insert_import_validation_error(
    map: &mut serde_json::Map<String, Value>,
    path: &[&str],
    leaf: Value,
) {
    if path.is_empty() {
        return;
    }
    if path.len() == 1 {
        map.insert(path[0].to_owned(), leaf);
        return;
    }
    let entry = map
        .entry(path[0].to_owned())
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if let Value::Object(next) = entry {
        insert_import_validation_error(next, &path[1..], leaf);
    }
}

/// Recovers Go's raw error text for the errors produced by ozzo-validation's
/// built-in rules. `ValidationError.message` is the API-rendered (sentenized)
/// version; `ImportCollections` embeds the *raw* `Error()` strings, which are
/// lowercase and unpunctuated for the built-in rules.
fn go_raw_validation_message(code: &str, message: &str) -> String {
    const BUILT_INS: [&str; 13] = [
        "validation_required",
        "validation_length_out_of_range",
        "validation_not_in_invalid",
        "validation_min_greater_equal_than_required",
        "validation_max_less_equal_than_required",
        "validation_in_invalid",
        "validation_match_invalid",
        "validation_length_invalid",
        "validation_nil",
        "validation_empty",
        "validation_invalid_regex",
        // ozzo-validation `NilOrNotEmpty` ("cannot be blank") and `is.Domain`
        // ("must be a valid domain").
        "validation_nil_or_not_empty_required",
        "validation_is_domain",
    ];
    // Custom errors whose Go message keeps the capital letter but has no
    // trailing period.
    const CAPITAL_NO_PERIOD: [&str; 5] = [
        "validation_min_number_constraint",
        "validation_max_number_constraint",
        "validation_only_int_constraint",
        "validation_missing_field",
        "validation_missing_unique_constraint",
    ];
    if !BUILT_INS.contains(&code) {
        if CAPITAL_NO_PERIOD.contains(&code) {
            return message.strip_suffix('.').unwrap_or(message).to_owned();
        }
        return message.to_owned();
    }
    let message = message.strip_suffix('.').unwrap_or(message);
    let mut chars = message.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// `POST /api/collections/meta/dry-run-view` — executes a candidate view query
/// and returns its inferred fields plus a 10-record sample.
pub(crate) async fn dry_run_view(State(app): State<Arc<App>>, request: Request) -> Response {
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::POST {
        // Only POST is registered for this path; GET/HEAD reach the static file
        // catch-all (`File not found.`) and the other methods get the generic
        // resource 404, like every other POST-only route.
        return ApiError::unsupported_method(request.method()).into_response();
    }
    if let Err(error) = require_superuser(&request) {
        return error.into_response();
    }

    let Some(body) = crate::request_body::read_object(request).await else {
        return ApiError::bad_request("An error occurred while loading the submitted data.")
            .into_response();
    };
    // A missing/null `query` keeps Go's zero value and reaches the required
    // validation; a non-string value fails the JSON/form bind.
    let query = match crate::request_body::field(&body, "query") {
        None | Some(Value::Null) => "",
        Some(Value::String(value)) => value.as_str(),
        Some(_) => {
            return ApiError::bad_request("An error occurred while loading the submitted data.")
                .into_response();
        }
    };

    if query.trim().is_empty() {
        return ApiError::new(
            StatusCode::BAD_REQUEST,
            "An error occurred while validating the submitted data.",
            json!({"query": {"code": "validation_required", "message": "Cannot be blank."}}),
        )
        .into_response();
    }
    if query.chars().count() > 5000 {
        return ApiError::new(
            StatusCode::BAD_REQUEST,
            "An error occurred while validating the submitted data.",
            json!({
                "query": {
                    "code": "validation_length_too_long",
                    "message": "The length must be no more than 5000.",
                    "params": {"max": 5000, "min": 0},
                }
            }),
        )
        .into_response();
    }

    match crate::view_query::dry_run(&app, query, 10).await {
        Ok(result) => Json(json!({
            "fields": result.fields,
            "sample": result.sample,
        }))
        .into_response(),
        Err(message) => ApiError::bad_request(sentenized(format!(
            "Invalid view query. Raw error: \n{message}"
        )))
        .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router;
    use axum::Router;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use ferrobase_auth::jwt;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    async fn test_router() -> (Router, Arc<App>, String) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-api-collections-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            id
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.unwrap();

        app.db()
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO `_superusers`
                        (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                     VALUES ('su_test', '', 'tokenkey_test', 'su@example.com', 0, 1,
                             '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let collection = app.collection("_superusers").expect("superusers");
        let secret = collection
            .options
            .as_auth()
            .unwrap()
            .auth_token
            .secret
            .clone();
        let claims = jwt::auth_claims("su_test", collection.id.clone());
        let token = jwt::sign_for(
            claims,
            &format!("tokenkey_test{secret}"),
            std::time::Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .unwrap();

        let app = Arc::new(app);
        (router(Arc::clone(&app)), app, token)
    }

    /// Go's `/api/collections` returns collections in `rowid` (creation) order
    /// when no `?sort` is given, and honours the sort parameter otherwise.
    #[tokio::test]
    async fn collection_list_uses_creation_order_and_honours_sort() {
        let (router, _app, superuser) = test_router().await;

        let (status, body) = send(
            &router,
            Method::GET,
            "/api/collections",
            Some(&superuser),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let names: Vec<&str> = body["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(|item| item["name"].as_str().expect("name"))
            .collect();
        assert_eq!(
            names,
            [
                "_mfas",
                "_otps",
                "_externalAuths",
                "_authOrigins",
                "_superusers",
                "users"
            ],
            "default order is PocketBase's rowid order"
        );

        let (status, body) = send(
            &router,
            Method::GET,
            "/api/collections?sort=name",
            Some(&superuser),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let sorted: Vec<String> = body["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(|item| item["name"].as_str().expect("name").to_owned())
            .collect();
        let mut expected = sorted.clone();
        expected.sort();
        assert_eq!(sorted, expected, "?sort=name must be name-ascending");

        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections?sort=nosuchfield",
            Some(&superuser),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// An index whose SQL fails on the physical table (unknown column) is a
    /// nested `data.indexes.<i>` validation error, not a bare 400.
    #[tokio::test]
    async fn index_on_unknown_column_is_a_nested_validation_error() {
        let (router, _app, superuser) = test_router().await;

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&superuser),
            Some(json!({
                "name": "index_unknown_column",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
                "indexes": [
                    "CREATE INDEX `idx_unknown_col` ON `index_unknown_column` (`nope`)"
                ],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        let error = &body["data"]["indexes"]["0"];
        assert_eq!(
            error["code"], "validation_invalid_index_expression",
            "{body:?}"
        );
        let message = error["message"].as_str().expect("message");
        assert!(
            message.contains("no such column: nope") && message.contains("(1)"),
            "{message}"
        );
        // The failed save must not leave the collection behind.
        assert!(_app.collection("index_unknown_column").is_none());
    }

    /// Family 15: two differently named indexes with the same columns are the
    /// same `CREATE INDEX` definition and must be rejected.
    #[tokio::test]
    async fn duplicate_index_definitions_are_rejected() {
        let (router, _app, superuser) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&superuser),
            Some(json!({
                "name": "duplicate_index_defs",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
                "indexes": [
                    "CREATE INDEX `idx_one` ON `duplicate_index_defs` (`title` COLLATE NOCASE)",
                    "CREATE INDEX `idx_two` ON `duplicate_index_defs` (`title` COLLATE NOCASE)"
                ],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(
            body["data"]["indexes"]["1"]["code"],
            "validation_duplicated_index_definition"
        );
        assert_eq!(
            body["data"]["indexes"]["1"]["message"],
            "The index definition already exists."
        );
    }

    /// A rule referencing an unknown field renders Go's operand wrapper
    /// (`invalid left operand "x" - unknown field "x"`).
    #[tokio::test]
    async fn unknown_rule_field_reports_go_operand_error() {
        let (router, _app, superuser) = test_router().await;

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&superuser),
            Some(json!({
                "name": "rule_error_field",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");

        let (status, body) = send(
            &router,
            Method::PATCH,
            "/api/collections/rule_error_field",
            Some(&superuser),
            Some(json!({"createRule": "nosuchfield = 1"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(
            body["data"]["createRule"]["code"],
            "validation_invalid_rule"
        );
        assert_eq!(
            body["data"]["createRule"]["message"],
            "Invalid rule. Raw error: invalid left operand \"nosuchfield\" - unknown field \"nosuchfield\".",
            "{body:?}"
        );
    }

    /// M2: an explicitly submitted `authToken.secret` is persisted (Go binds
    /// the PATCH over the loaded collection), which invalidates every existing
    /// JWT of that collection and detaches its live realtime clients. A PATCH
    /// that omits the redacted secrets keeps the stored ones.
    #[tokio::test]
    async fn rotating_auth_token_secret_persists_and_revokes_clients() {
        let (router, app, superuser) = test_router().await;

        let (status, collection) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&superuser),
            Some(json!({
                "name": "m2_members",
                "type": "auth",
                "listRule": "",
                "viewRule": "",
                "createRule": "",
                "updateRule": "",
                "deleteRule": "",
                "passwordAuth": {"enabled": true, "identityFields": ["email"]},
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{collection}");
        assert!(
            collection["authToken"].get("secret").is_none(),
            "API responses must redact the auth token secret"
        );
        let collection_id = collection["id"].as_str().expect("collection id").to_owned();

        let old_secret = app
            .collection("m2_members")
            .expect("created collection")
            .options
            .as_auth()
            .expect("auth options")
            .auth_token
            .secret
            .clone();
        let user_id = "m2user000000001";
        let token_key = "m2_token_key_000000000000000000000000000000000";
        app.db()
            .with_write(move |conn| {
                conn.execute(
                    "INSERT INTO `m2_members`
                        (id, password, tokenKey, email, emailVisibility, verified)
                     VALUES (?1, '', ?2, 'm2@example.com', 1, 1)",
                    [user_id, token_key],
                )?;
                Ok(())
            })
            .await
            .expect("seed auth record");

        let claims = jwt::auth_claims(user_id.to_owned(), collection_id.clone());
        let user_token = jwt::sign_for(
            claims,
            &format!("{token_key}{old_secret}"),
            std::time::Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .expect("sign user token");

        // The token authenticates the user and the live client is bound.
        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections/m2_members/records",
            Some(&user_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let client = ferrobase_realtime::Client::new().shared();
        client.subscribe(["m2_members/*"]);
        client.set_auth(Some(ferrobase_realtime::AuthIdentity::new(
            collection_id.clone(),
            user_id,
        )));
        app.realtime_broker().register(Arc::clone(&client));

        // A PATCH without the redacted secrets keeps the stored values.
        let (status, patched) = send(
            &router,
            Method::PATCH,
            "/api/collections/m2_members",
            Some(&superuser),
            Some(json!({"authToken": {"duration": 123456}})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{patched}");
        let stored = app.collection("m2_members").expect("collection");
        let stored_options = stored.options.as_auth().expect("auth options");
        assert_eq!(stored_options.auth_token.duration, 123_456);
        assert_eq!(
            stored_options.auth_token.secret, old_secret,
            "omitting authToken.secret must not wipe the stored secret"
        );
        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections/m2_members/records",
            Some(&user_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "the old token is still valid");

        // Submitting a new secret persists it and revokes every old token.
        let new_secret = "n".repeat(50);
        let (status, patched) = send(
            &router,
            Method::PATCH,
            "/api/collections/m2_members",
            Some(&superuser),
            Some(json!({"authToken": {"secret": new_secret}})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{patched}");
        assert!(
            patched["authToken"].get("secret").is_none(),
            "the rotated secret must stay redacted in the response"
        );

        let stored = app.collection("m2_members").expect("collection");
        let stored_options = stored.options.as_auth().expect("auth options");
        assert_eq!(stored_options.auth_token.secret, new_secret);
        assert_eq!(
            stored_options.auth_token.duration, 123_456,
            "a partial authToken PATCH keeps the other fields"
        );
        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections/m2_members/records",
            Some(&user_token),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "rotating the secret must invalidate existing tokens"
        );
        assert!(
            client.auth_identity().is_none(),
            "rotating the secret must detach the live realtime client"
        );

        // Go rejects an explicitly submitted invalid secret instead of silently
        // keeping the old one.
        let (status, _) = send(
            &router,
            Method::PATCH,
            "/api/collections/m2_members",
            Some(&superuser),
            Some(json!({"authToken": {"secret": "short"}})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// Finding F5: changing `authRule` rotates the auth-token secret inside
    /// `save_collection` (PocketBase's save hook). The handler used to compare
    /// the *pre-save* options and therefore never detached the live realtime
    /// clients even though every existing JWT had just been invalidated.
    #[tokio::test]
    async fn auth_rule_change_rotates_secret_and_detaches_clients() {
        let (router, app, superuser) = test_router().await;

        let (status, collection) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&superuser),
            Some(json!({
                "name": "f5_members",
                "type": "auth",
                "listRule": "",
                "viewRule": "",
                "createRule": "",
                "updateRule": "",
                "deleteRule": "",
                "authRule": "",
                "passwordAuth": {"enabled": true, "identityFields": ["email"]},
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{collection}");
        let collection_id = collection["id"].as_str().expect("collection id").to_owned();

        let old_secret = app
            .collection("f5_members")
            .expect("created collection")
            .options
            .as_auth()
            .expect("auth options")
            .auth_token
            .secret
            .clone();

        let user_id = "f5user000000001";
        let token_key = "f5_token_key_000000000000000000000000000000000";
        app.db()
            .with_write(move |conn| {
                conn.execute(
                    "INSERT INTO `f5_members`
                        (id, password, tokenKey, email, emailVisibility, verified)
                     VALUES (?1, '', ?2, 'f5@example.com', 1, 1)",
                    [user_id, token_key],
                )?;
                Ok(())
            })
            .await
            .expect("seed auth record");

        let claims = jwt::auth_claims(user_id.to_owned(), collection_id.clone());
        let user_token = jwt::sign_for(
            claims,
            &format!("{token_key}{old_secret}"),
            std::time::Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .expect("sign user token");

        let client = ferrobase_realtime::Client::new().shared();
        client.subscribe(["f5_members/*"]);
        client.set_auth(Some(ferrobase_realtime::AuthIdentity::new(
            collection_id.clone(),
            user_id,
        )));
        app.realtime_broker().register(Arc::clone(&client));

        // Changing `authRule` is not an explicit `authToken.secret` patch, so
        // the rotation only happens inside the save hook.
        let (status, patched) = send(
            &router,
            Method::PATCH,
            "/api/collections/f5_members",
            Some(&superuser),
            Some(json!({"authRule": "verified = true"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{patched}");
        assert_eq!(patched["authRule"], json!("verified = true"));

        let new_secret = app
            .collection("f5_members")
            .expect("collection")
            .options
            .as_auth()
            .expect("auth options")
            .auth_token
            .secret
            .clone();
        assert_ne!(
            new_secret, old_secret,
            "changing authRule must rotate the auth token secret"
        );

        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections/f5_members/records",
            Some(&user_token),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "the rotated secret must invalidate the old JWT"
        );
        assert!(
            client.auth_identity().is_none(),
            "the rotated secret must detach the live realtime client"
        );
    }

    async fn send(
        router: &Router,
        method: Method,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = HttpRequest::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header(axum::http::header::AUTHORIZATION, token);
        }
        let body = match body {
            Some(value) => {
                builder = builder.header(axum::http::header::CONTENT_TYPE, "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        let response = router
            .clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("json body")
        };
        (status, value)
    }

    async fn stored_view_fields(app: &App, id: &str) -> Vec<Value> {
        let id = id.to_owned();
        let raw: String = app
            .db()
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT fields FROM _collections WHERE id = ?1",
                    [&id],
                    |row| row.get(0),
                )
            })
            .await
            .expect("stored view fields");
        serde_json::from_str(&raw).expect("stored fields json")
    }

    fn field_by_name<'a>(fields: &'a [Value], name: &str) -> &'a Value {
        fields
            .iter()
            .find(|field| field["name"] == name)
            .unwrap_or_else(|| panic!("missing field {name} in {fields:?}"))
    }

    #[tokio::test]
    async fn create_view_derives_and_clones_source_fields() {
        let (router, app, token) = test_router().await;

        let (status, _posts) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "posts",
                "type": "base",
                "fields": [
                    {"name": "title", "type": "text", "required": true, "max": 200, "min": 1},
                    {"name": "count", "type": "number"},
                    {"name": "slug", "type": "text", "hidden": true}
                ]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // The submitted `fields` (and even an invalid one) must be ignored and
        // replaced by the fields derived from the query, like Go.
        let (status, view) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "derived_view",
                "type": "view",
                "viewQuery": "select id, title, count, slug from posts",
                "fields": [{"name": "bogus", "type": "text"}]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{view}");

        let fields = view["fields"].as_array().expect("fields array");
        let names: Vec<&str> = fields
            .iter()
            .map(|field| field["name"].as_str().expect("field name"))
            .collect();
        assert_eq!(names, ["id", "title", "count", "slug"], "{view}");

        let id = field_by_name(fields, "id");
        assert_eq!(id["id"], "text3208210256");
        assert_eq!(id["type"], "text");
        assert_eq!(id["system"], true);
        assert_eq!(id["required"], true);
        assert_eq!(id["primaryKey"], true);

        let title = field_by_name(fields, "title");
        let title_id = title["id"].as_str().expect("title field id");
        assert!(
            title_id.starts_with("_clone_"),
            "cloned fields get a `_clone_` id: {title:?}"
        );
        // Go: `"_clone_" + PseudorandomString(4)` over `[A-Za-z0-9]`
        // (`core/view.go`), not a fixed value.
        let title_suffix = title_id.trim_start_matches("_clone_");
        assert_eq!(title_suffix.len(), 4, "clone id suffix: {title_id:?}");
        assert!(
            title_suffix.chars().all(|ch| ch.is_ascii_alphanumeric()),
            "clone id suffix must be alphanumeric: {title_id:?}"
        );
        let slug_id = field_by_name(fields, "slug")["id"]
            .as_str()
            .expect("slug field id");
        assert!(slug_id.starts_with("_clone_"), "{slug_id:?}");
        assert_ne!(
            slug_id, title_id,
            "each cloned field gets its own random id"
        );
        assert_eq!(title["type"], "text");
        assert_eq!(title["max"], 200);
        assert_eq!(title["min"], 1);
        assert_eq!(title["required"], true);

        assert_eq!(field_by_name(fields, "count")["type"], "number");
        assert_eq!(field_by_name(fields, "slug")["hidden"], true);

        // The API response and the persisted `_collections` row agree.
        let (status, fetched) = send(
            &router,
            Method::GET,
            "/api/collections/derived_view",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fetched["fields"], view["fields"]);

        let stored = stored_view_fields(&app, view["id"].as_str().expect("view id")).await;
        assert_eq!(stored.as_slice(), fields);
    }

    #[tokio::test]
    async fn base_field_change_resyncs_dependent_view_fields() {
        let (router, app, token) = test_router().await;

        let (status, _) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "resync_posts",
                "type": "base",
                "fields": [{"name": "title", "type": "text", "required": true, "max": 200, "min": 1}]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, view) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "resync_view",
                "type": "view",
                "viewQuery": "select id, title from resync_posts"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{view}");
        let title_id = view["fields"][1]["id"]
            .as_str()
            .expect("initial title id")
            .to_owned();
        assert_eq!(view["fields"][1]["max"], 200);

        // Changing the base field must resave the dependent view so its cloned
        // field follows (Go's `resaveViewsWithChangedFields`).
        let (status, _) = send(
            &router,
            Method::PATCH,
            "/api/collections/resync_posts",
            Some(&token),
            Some(json!({
                "fields": [{"name": "title", "type": "text", "required": false, "max": 120, "min": 0}]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, updated) = send(
            &router,
            Method::GET,
            "/api/collections/resync_view",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let title = field_by_name(updated["fields"].as_array().expect("fields"), "title");
        assert_eq!(title["max"], 120, "{updated}");
        assert_eq!(title["min"], 0, "{updated}");
        assert_eq!(title["required"], false, "{updated}");
        // Go regenerates the `_clone_*` id on every view save.
        assert_ne!(title["id"].as_str().expect("updated title id"), title_id);

        let stored = stored_view_fields(&app, updated["id"].as_str().expect("view id")).await;
        assert_eq!(
            field_by_name(&stored, "title")["max"],
            120,
            "persisted row must follow the resync: {stored:?}"
        );

        // The cached collection exposed by the app follows as well.
        let cached = app.collection("resync_view").expect("cached view");
        assert_eq!(
            cached
                .field("title")
                .expect("cached title")
                .as_text()
                .unwrap()
                .max,
            120
        );
    }

    #[tokio::test]
    async fn update_view_rederives_fields_from_the_new_query() {
        let (router, _app, token) = test_router().await;

        let (status, _) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "update_posts",
                "type": "base",
                "fields": [
                    {"name": "title", "type": "text", "required": true, "max": 200},
                    {"name": "count", "type": "number"}
                ]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "update_view",
                "type": "view",
                "viewQuery": "select id, title from update_posts"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, updated) = send(
            &router,
            Method::PATCH,
            "/api/collections/update_view",
            Some(&token),
            Some(json!({"viewQuery": "select id, title, count from update_posts"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated}");
        let names: Vec<&str> = updated["fields"]
            .as_array()
            .expect("fields")
            .iter()
            .map(|field| field["name"].as_str().expect("name"))
            .collect();
        assert_eq!(names, ["id", "title", "count"]);

        // An explicit fields payload is ignored; the query keeps winning.
        let (status, ignored) = send(
            &router,
            Method::PATCH,
            "/api/collections/update_view",
            Some(&token),
            Some(json!({"fields": [{"name": "junk", "type": "text"}]})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{ignored}");
        assert!(
            !ignored["fields"]
                .as_array()
                .expect("fields")
                .iter()
                .any(|field| field["name"] == "junk"),
            "submitted view fields must be ignored: {ignored}"
        );
    }

    #[tokio::test]
    async fn invalid_view_query_is_rejected_with_go_envelope() {
        let (router, _app, token) = test_router().await;

        let (status, _) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "bad_view_posts",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        for (query, expected, fields_code) in [
            (
                "SELECT title FROM bad_view_posts",
                "missing required id column",
                // Go keeps the partially derived fields, so the id PK check
                // reports the missing primary key rather than an empty list.
                "validation_missing_primary_key",
            ),
            (
                "SELECT * FROM bad_view_posts",
                "wildcard columns",
                "validation_required",
            ),
            (
                "SELECT id FROM bad_view_posts; DELETE FROM bad_view_posts",
                "multiple statements",
                "validation_required",
            ),
        ] {
            let (status, body) = send(
                &router,
                Method::POST,
                "/api/collections",
                Some(&token),
                Some(json!({"name": "bad_view", "type": "view", "viewQuery": query})),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
            assert_eq!(
                body["data"]["fields"]["code"], fields_code,
                "{query}: {body}"
            );
            assert_eq!(
                body["data"]["viewQuery"]["code"], "validation_invalid_view_query",
                "{query}: {body}"
            );
            assert!(
                body["data"]["viewQuery"]["message"]
                    .as_str()
                    .expect("viewQuery message")
                    .contains(expected),
                "{query}: {body}"
            );
        }

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({"name": "empty_view", "type": "view", "viewQuery": ""})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["data"]["fields"]["code"], "validation_required");
        assert_eq!(body["data"]["viewQuery"]["code"], "validation_required");
    }

    #[tokio::test]
    async fn import_requires_superuser() {
        let (router, _app, _token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            None,
            Some(json!({"collections": [{"name": "x", "type": "base"}]})),
        )
        .await;

        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["status"], 401);
        assert_eq!(body["data"], json!({}));
    }

    #[tokio::test]
    async fn import_basic_collection() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{
                    "name": "imported_basic",
                    "type": "base",
                    "fields": [{"name": "title", "type": "text"}]
                }]
            })),
        )
        .await;

        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        assert_eq!(body, Value::Null);

        let (status, collection) = send(
            &router,
            Method::GET,
            "/api/collections/imported_basic",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(collection["name"], "imported_basic");
        assert_eq!(collection["type"], "base");
        let names: Vec<&str> = collection["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|field| field["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"id"));
        assert!(names.contains(&"title"));

        // A second import updates the existing collection in place.
        let (status, _) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{
                    "id": collection["id"],
                    "fields": [
                        {"name": "title", "type": "text"},
                        {"name": "body", "type": "text"}
                    ]
                }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (_, updated) = send(
            &router,
            Method::GET,
            "/api/collections/imported_basic",
            Some(&token),
            None,
        )
        .await;
        let names: Vec<&str> = updated["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|field| field["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"body"));
    }

    #[tokio::test]
    async fn import_delete_missing_keeps_system_collections() {
        let (router, _app, token) = test_router().await;
        let _ = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [
                    {"name": "keep_me", "type": "base"},
                    {"name": "remove_me", "type": "base"}
                ]
            })),
        )
        .await;

        let (status, _) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{"name": "keep_me", "type": "base"}],
                "deleteMissing": true
            })),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections/remove_me",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections/keep_me",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections/_superusers",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn import_empty_collections_is_rejected() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({"collections": []})),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            json!({
                "status": 400,
                "message": "An error occurred while validating the submitted data.",
                "data": {
                    "collections": {
                        "code": "validation_required",
                        "message": "Cannot be blank."
                    }
                }
            })
        );
    }

    #[tokio::test]
    async fn dry_run_view_requires_superuser() {
        let (router, _app, _token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/meta/dry-run-view",
            None,
            Some(json!({"query": "select 1 as id"})),
        )
        .await;

        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["data"], json!({}));
    }

    #[tokio::test]
    async fn dry_run_view_returns_fields_and_sample() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/meta/dry-run-view",
            Some(&token),
            Some(json!({"query": "select 1 as id"})),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["fields"],
            json!([{
                "autogeneratePattern": "",
                "help": "",
                "hidden": false,
                "id": "text3208210256",
                "max": 0,
                "min": 0,
                "name": "id",
                "pattern": "^[a-z0-9]+$",
                "presentable": false,
                "primaryKey": true,
                "required": true,
                "system": true,
                "type": "text"
            }])
        );
        assert_eq!(body["sample"][0]["id"], "1");
        assert!(
            body["sample"][0]["collectionName"]
                .as_str()
                .unwrap()
                .starts_with("temp_view_")
        );
        assert!(
            body["sample"][0]["collectionId"]
                .as_str()
                .unwrap()
                .starts_with("pbc_")
        );
    }

    #[tokio::test]
    async fn dry_run_view_clones_referenced_collection_fields() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/meta/dry-run-view",
            Some(&token),
            Some(json!({"query": "select id, users.email as mail from users"})),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["fields"][1]["name"], "mail");
        assert_eq!(body["fields"][1]["type"], "email");
        assert!(
            body["fields"][1]["id"]
                .as_str()
                .unwrap()
                .starts_with("_clone_")
        );
    }

    #[tokio::test]
    async fn dry_run_view_requires_id_column() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/meta/dry-run-view",
            Some(&token),
            Some(json!({"query": "select 1 as foo"})),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["status"], 400);
        assert_eq!(body["data"], json!({}));
        assert_eq!(
            body["message"],
            "Invalid view query. Raw error: \nmissing required id column (you can use `(ROW_NUMBER() OVER()) as id` if you don't have one)."
        );
    }

    #[tokio::test]
    async fn dry_run_view_rejects_invalid_query() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/meta/dry-run-view",
            Some(&token),
            Some(json!({"query": "select 1 as id from does_not_exist"})),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["data"], json!({}));
        let message = body["message"].as_str().unwrap();
        assert!(message.starts_with("Invalid view query. Raw error: \n"));
        assert!(message.contains("no such table"));
    }

    #[tokio::test]
    async fn dry_run_view_rejects_empty_query() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/meta/dry-run-view",
            Some(&token),
            Some(json!({"query": ""})),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            json!({
                "status": 400,
                "message": "An error occurred while validating the submitted data.",
                "data": {
                    "query": {
                        "code": "validation_required",
                        "message": "Cannot be blank."
                    }
                }
            })
        );
    }

    #[tokio::test]
    async fn import_view_regenerates_fields_from_query() {
        let (router, app, token) = test_router().await;
        // The view is listed first and its query exposes `name` and `shout`,
        // neither of which is part of the (stale) view payload. The base
        // collection is saved first because views are reordered last.
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [
                    {
                        "name": "view_people_view",
                        "type": "view",
                        "viewQuery": "select id, name, cast(upper(name) as text) as shout from view_people",
                        "viewRule": "id != ''",
                        "fields": [{"name": "stale", "type": "text"}]
                    },
                    {
                        "name": "view_people",
                        "type": "base",
                        "fields": [{"name": "name", "type": "text"}]
                    }
                ]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

        let (status, view) = send(
            &router,
            Method::GET,
            "/api/collections/view_people_view",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let fields = view["fields"].as_array().unwrap();
        let names: Vec<&str> = fields
            .iter()
            .map(|field| field["name"].as_str().unwrap())
            .collect();
        // `name` and `shout` are only exposed by the query.
        assert!(names.contains(&"name"), "{names:?}");
        assert!(names.contains(&"shout"), "{names:?}");
        // The payload fields are regenerated, not merged.
        assert!(!names.contains(&"stale"), "{names:?}");
        let shout = fields
            .iter()
            .find(|field| field["name"] == "shout")
            .expect("shout field");
        assert_eq!(shout["type"], "text");
        assert!(!shout["id"].as_str().unwrap().is_empty());

        // The cache published after the commit contains the regenerated fields.
        let cached = app
            .collection("view_people_view")
            .expect("view collection cached");
        assert!(cached.field("shout").is_some());
        assert!(cached.field("stale").is_none());
        assert_cache_matches_database(&app).await;
    }

    /// When a view query only references already existing tables, import
    /// derives its fields before validation: stale submitted field options are
    /// ignored and view rules are checked against the derived columns.
    #[tokio::test]
    async fn import_view_with_existing_table_uses_derived_fields() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "import_view_source",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");

        let payload = json!({
            "collections": [{
                "name": "import_view_derived",
                "type": "view",
                "viewQuery": "select id, title as name from import_view_source",
                "viewRule": "id != ''",
                "fields": [{
                    "name": "stale",
                    "type": "number",
                    "min": 100,
                    "max": -5
                }]
            }]
        });
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");

        let (status, view) = send(
            &router,
            Method::GET,
            "/api/collections/import_view_derived",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{view:?}");
        let fields: Vec<&str> = view["fields"]
            .as_array()
            .expect("fields")
            .iter()
            .map(|field| field["name"].as_str().expect("field name"))
            .collect();
        assert!(fields.contains(&"name"), "{fields:?}");
        assert!(!fields.contains(&"stale"), "{fields:?}");

        let mut bad_rule = payload;
        bad_rule["collections"][0]["name"] = json!("import_view_bad_rule");
        bad_rule["collections"][0]["viewRule"] = json!("(((");
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(bad_rule),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert!(
            body["data"]["collections"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("Invalid rule")),
            "{body:?}"
        );
    }

    #[tokio::test]
    async fn import_failure_rolls_back_earlier_saves() {
        let (router, app, token) = test_router().await;
        let (status, _) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{
                    "name": "rollback_keep",
                    "type": "base",
                    "fields": [{"name": "title", "type": "text"}]
                }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // The base collection is saved first, then the view (views are saved
        // last) fails to execute because its query targets a missing table.
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [
                    {
                        "name": "rollback_new",
                        "type": "base",
                        "fields": [{"name": "title", "type": "text"}]
                    },
                    {
                        "name": "rollback_broken_view",
                        "type": "view",
                        "viewQuery": "select id from rollback_missing_table"
                    }
                ]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["collections"]["code"],
            "validation_collections_import_failure"
        );

        // The earlier save was rolled back in the database...
        let exists: i64 = app
            .db()
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'rollback_new'",
                    [],
                    |row| row.get(0),
                )
            })
            .await
            .expect("table lookup");
        assert_eq!(exists, 0, "rollback_new table must be rolled back");
        let row: i64 = app
            .db()
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM _collections WHERE name IN ('rollback_new', 'rollback_broken_view')",
                    [],
                    |row| row.get(0),
                )
            })
            .await
            .expect("collection row lookup");
        assert_eq!(row, 0);
        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections/rollback_new",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // ...and the cache still reflects the committed state.
        assert!(app.collection("rollback_new").is_none());
        assert!(app.collection("rollback_broken_view").is_none());
        assert!(app.collection("rollback_keep").is_some());
        assert_cache_matches_database(&app).await;
    }

    /// Go's failed-collection-import cache artifact: when the *first* save of
    /// an import fails, PocketBase leaves the uncommitted row in its in-memory
    /// cache (the reload that runs on a successful save never fires). The row
    /// itself is rolled back, so `GET /api/collections/{name}` (cache) returns
    /// 200 while the list endpoint (database) does not include it.
    #[tokio::test]
    async fn failed_first_import_save_leaves_go_cache_phantom() {
        let (router, app, token) = test_router().await;

        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{
                    "name": "phantom_idx",
                    "type": "base",
                    "fields": [{"name": "title", "type": "text"}],
                    "indexes": ["CREATE INDEX `ibad` ON `phantom_idx` (`missing`)"]
                }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        // The index failure is a save-time validation error, reported bare.
        assert_eq!(
            body["data"]["indexes"]["0"]["code"],
            "validation_invalid_index_expression"
        );
        assert_eq!(
            body["message"], "Failed to import collections.",
            "the failed-save wrapper must not leak into the envelope"
        );

        // The database is rolled back...
        let (tables, rows) = app
            .db()
            .with_conn(|conn| {
                let tables: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'phantom_idx'",
                    [],
                    |row| row.get(0),
                )?;
                let rows: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM _collections WHERE name = 'phantom_idx'",
                    [],
                    |row| row.get(0),
                )?;
                Ok((tables, rows))
            })
            .await
            .expect("rollback state");
        assert_eq!((tables, rows), (0, 0));

        // ...but the stale cache entry is observable through the by-name GET.
        let (status, body) = send(
            &router,
            Method::GET,
            "/api/collections/phantom_idx",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "Go serves the phantom from cache");
        assert_eq!(body["name"], "phantom_idx");
        assert_eq!(
            body["indexes"][0],
            "CREATE INDEX `ibad` ON `phantom_idx` (`missing`)"
        );

        // The list endpoint queries the database and never shows it.
        let (status, body) = send(
            &router,
            Method::GET,
            "/api/collections?perPage=200",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !body["items"]
                .as_array()
                .expect("items")
                .iter()
                .any(|item| item["name"] == "phantom_idx"),
            "{body}"
        );

        // The next successful collection save reloads the cache like Go.
        let (status, _) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({"name": "phantom_clear", "type": "base"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(app.collection("phantom_idx").is_none());
        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections/phantom_idx",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_cache_matches_database(&app).await;
    }

    /// A phantom cache entry is served by `GET /api/collections/{name}`, but
    /// every endpoint that reaches the rolled-back row/table reproduces Go's
    /// observable behavior. Probed live against PocketBase v0.42.3 after the
    /// same failed first import save:
    ///
    /// | method                                  | Go                         |
    /// |-----------------------------------------|----------------------------|
    /// | `GET .../{name}/records`                | 400 generic               |
    /// | `GET .../{name}/records/{id}`           | 404 generic               |
    /// | `POST .../{name}/records`               | 400 Failed to create      |
    /// | `PATCH .../{name}/records/{id}`         | 404 generic               |
    /// | `DELETE .../{name}/records/{id}`        | 404 generic               |
    /// | `PATCH /api/collections/{name}`         | 404 generic               |
    /// | `DELETE /api/collections/{name}`        | 404 generic, cache kept   |
    #[tokio::test]
    async fn phantom_collection_endpoints_match_go_after_failed_first_import() {
        let (router, app, token) = test_router().await;

        let (status, _) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{
                    "name": "phantom_idx",
                    "type": "base",
                    "fields": [{"name": "title", "type": "text"}],
                    "indexes": ["CREATE INDEX `ibad` ON `phantom_idx` (`missing`)"]
                }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // The cache serves the collection while the database row and table are
        // both rolled back.
        assert!(app.collection("phantom_idx").is_some());
        let (tables, rows) = app
            .db()
            .with_conn(|conn| {
                let tables: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'phantom_idx'",
                    [],
                    |row| row.get(0),
                )?;
                let rows: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM _collections WHERE name = 'phantom_idx'",
                    [],
                    |row| row.get(0),
                )?;
                Ok((tables, rows))
            })
            .await
            .expect("phantom state");
        assert_eq!((tables, rows), (0, 0));

        let generic_400 = json!({
            "status": 400,
            "message": "Something went wrong while processing your request.",
            "data": {},
        });
        let generic_404 = json!({
            "status": 404,
            "message": "The requested resource wasn't found.",
            "data": {},
        });

        // GET records list: Go wraps the provider error as a generic 400
        // (`e.BadRequestError("", err)`), not a 500.
        let (status, body) = send(
            &router,
            Method::GET,
            "/api/collections/phantom_idx/records",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, generic_400);

        // GET record view / PATCH / DELETE fetch through `recordFetchError`,
        // which maps the missing table to the generic 404.
        let (status, body) = send(
            &router,
            Method::GET,
            "/api/collections/phantom_idx/records/aaaaaaaaaaaaaaa",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, generic_404);

        let (status, body) = send(
            &router,
            Method::PATCH,
            "/api/collections/phantom_idx/records/aaaaaaaaaaaaaaa",
            Some(&token),
            Some(json!({"title": "patched"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, generic_404);

        let (status, body) = send(
            &router,
            Method::DELETE,
            "/api/collections/phantom_idx/records/aaaaaaaaaaaaaaa",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, generic_404);

        // TRUNCATE reaches the missing table and keeps Go's full message.
        let (status, body) = send(
            &router,
            Method::DELETE,
            "/api/collections/phantom_idx/truncate",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            json!({
                "status": 400,
                "message": "Failed to truncate collection (most likely due to required cascade delete record references).",
                "data": {},
            })
        );

        // POST create reaches the actual INSERT, which Go reports as the
        // record-create 400.
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/phantom_idx/records",
            Some(&token),
            Some(json!({"title": "created"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            json!({
                "status": 400,
                "message": "Failed to create record.",
                "data": {},
            })
        );

        // PATCH collection loads the row through the non-cached lookup in Go
        // (`automigrateOnCollectionChange`'s old-row fetch), so it is a 404 and
        // must not materialize the rolled-back row.
        let (status, body) = send(
            &router,
            Method::PATCH,
            "/api/collections/phantom_idx",
            Some(&token),
            Some(json!({"indexes": []})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, generic_404);

        // DELETE collection re-reads the missing row in the bundled
        // migratecmd automigrate hook before `e.Next()`: 404, cache kept.
        let (status, body) = send(
            &router,
            Method::DELETE,
            "/api/collections/phantom_idx",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, generic_404);

        // Go keeps serving the phantom from the cache and 404s every retry.
        let (status, body) = send(
            &router,
            Method::GET,
            "/api/collections/phantom_idx",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["name"], "phantom_idx");
        assert!(app.collection("phantom_idx").is_some());

        let (status, body) = send(
            &router,
            Method::DELETE,
            "/api/collections/phantom_idx",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, generic_404);

        // The records endpoint still observes the cache-only collection.
        let (status, body) = send(
            &router,
            Method::GET,
            "/api/collections/phantom_idx/records",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, generic_400);

        // Nothing was written to the database by any of the probes.
        let (tables, rows) = app
            .db()
            .with_conn(|conn| {
                let tables: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'phantom_idx'",
                    [],
                    |row| row.get(0),
                )?;
                let rows: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM _collections WHERE name = 'phantom_idx'",
                    [],
                    |row| row.get(0),
                )?;
                Ok((tables, rows))
            })
            .await
            .expect("phantom state after probes");
        assert_eq!((tables, rows), (0, 0));
        assert!(app.collection("phantom_idx").is_some());
    }

    /// A failed save *after* an earlier successful one reloads the committed
    /// state (Go's transaction completion callback runs the reload), so no
    /// phantom survives that case.
    #[tokio::test]
    async fn failed_import_after_a_successful_save_has_no_phantom() {
        let (router, app, token) = test_router().await;
        let (status, _) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({"collections": [{"name": "phantom_pre", "type": "base"}]})),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, _) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [
                    {"name": "phantom_first", "type": "base"},
                    {"name": "phantom_second", "type": "view", "viewQuery": "select id from phantom_missing"}
                ]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        for name in ["phantom_first", "phantom_second"] {
            let (status, _) = send(
                &router,
                Method::GET,
                &format!("/api/collections/{name}"),
                Some(&token),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{name} must not linger");
        }
        assert_cache_matches_database(&app).await;
    }

    /// Import-time index failures come from the real save (`createIndexes`), so
    /// the error keeps Go's ordering and `data.indexes` envelope.
    #[tokio::test]
    async fn import_index_failure_reports_data_indexes() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{
                    "name": "import_bad_idx",
                    "type": "base",
                    "fields": [{"name": "title", "type": "text"}],
                    "indexes": [
                        "CREATE INDEX `iok` ON `import_bad_idx` (`title`)",
                        "CREATE INDEX `ibad` ON `import_bad_idx` (`nope`)"
                    ]
                }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["indexes"]["1"]["code"],
            "validation_invalid_index_expression"
        );
        assert!(
            body["data"]["indexes"]["0"].is_null(),
            "Go reports the first failing index only: {body}"
        );
    }

    /// Base -> auth PATCH: Go binds the patch onto the stored base collection,
    /// whose auth options were never initialized, so the validator reports the
    /// zeroed token/template options next to the type-change error.
    #[tokio::test]
    async fn update_base_to_auth_reports_zeroed_auth_options() {
        let (router, _app, token) = test_router().await;
        let (status, _) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({"name": "patch_base", "type": "base"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, body) = send(
            &router,
            Method::PATCH,
            "/api/collections/patch_base",
            Some(&token),
            Some(json!({"type": "auth"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["type"]["code"],
            "validation_collection_type_change"
        );
        for key in [
            "authToken",
            "emailChangeToken",
            "fileToken",
            "passwordResetToken",
            "verificationToken",
        ] {
            assert_eq!(
                body["data"][key]["secret"]["code"], "validation_required",
                "{key}.secret: {body}"
            );
            assert_eq!(body["data"][key]["secret"]["message"], "Cannot be blank.");
            assert_eq!(
                body["data"][key]["duration"]["code"], "validation_required",
                "{key}.duration: {body}"
            );
        }
        for key in ["authAlert", "otp"] {
            assert_eq!(
                body["data"][key]["emailTemplate"]["subject"]["code"], "validation_required",
                "{key}: {body}"
            );
        }
        for key in [
            "verificationTemplate",
            "resetPasswordTemplate",
            "confirmEmailChangeTemplate",
        ] {
            assert_eq!(
                body["data"][key]["subject"]["code"], "validation_required",
                "{key}: {body}"
            );
            assert_eq!(
                body["data"][key]["body"]["code"], "validation_required",
                "{key}: {body}"
            );
        }
        assert!(
            body["data"]["options"].is_null(),
            "auth options are flattened into the data keys: {body}"
        );
    }

    /// Raw SQLite failures keep the Go driver text in the response message.
    #[tokio::test]
    async fn create_collection_raw_error_matches_go_text() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({"name": "sqlite_sequence", "type": "base"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["message"],
            "Failed to create collection. Raw error: \nSQL logic error: object name reserved for internal use: sqlite_sequence (1)."
        );
    }

    #[tokio::test]
    async fn import_raw_error_matches_go_text() {
        let (router, _app, token) = test_router().await;
        // A dotted name is quoted as `<schema>.<table>`, so SQLite reports the
        // (missing) attached database instead of a CREATE TABLE failure.
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{
                    "name": "pdot.",
                    "type": "base",
                    "fields": [{"name": "a", "type": "text"}],
                    "indexes": ["CREATE INDEX `i1` ON `pdot.` (`a`)"]
                }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["collections"]["message"],
            "Failed to import the collections configuration. Raw error:\nfailed to save collection \"pdot.\": SQL logic error: unknown database `pdot` (1)."
        );
    }

    /// The import validation report renders the raw ozzo messages (lowercase,
    /// no trailing period), not the API-rendered `Cannot be blank.`.
    #[tokio::test]
    async fn import_validation_report_uses_raw_message_case() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{"name": "case_rule", "type": "auth", "manageRule": ""}]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let message = body["data"]["collections"]["message"]
            .as_str()
            .expect("message");
        assert!(
            message.contains("\"manageRule\": \"cannot be blank\""),
            "{message}"
        );
        assert!(!message.contains("Cannot be blank."), "{message}");
    }

    /// Field-setting errors use the Go codes/messages introduced by
    /// `ozzo-validation`'s `is.Domain` and the thumb blacklist.
    #[tokio::test]
    async fn field_setting_errors_use_go_codes_and_messages() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "go_field_codes",
                "type": "base",
                "fields": [
                    {"name": "doc", "type": "file", "thumbs": ["0x0", "bad"]},
                    {"name": "email", "type": "email", "exceptDomains": ["not a domain"]}
                ]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["fields"]["1"]["thumbs"]["0"]["code"],
            "validation_not_in_invalid"
        );
        assert_eq!(
            body["data"]["fields"]["1"]["thumbs"]["0"]["message"],
            "Must not be in list."
        );
        assert_eq!(
            body["data"]["fields"]["1"]["thumbs"]["1"]["code"],
            "validation_match_invalid"
        );
        assert_eq!(
            body["data"]["fields"]["2"]["exceptDomains"]["0"]["code"],
            "validation_is_domain"
        );
        assert_eq!(
            body["data"]["fields"]["2"]["exceptDomains"]["0"]["message"],
            "Must be a valid domain."
        );
    }

    /// Unknown collection types fall back to Go's base factory scaffold, so an
    /// omitted `fields` key keeps the `id` field and only the type error is
    /// reported.
    #[tokio::test]
    async fn create_unknown_type_reports_only_the_type_error() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({"name": "unknown_type_1", "type": "bogus"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["data"]["type"]["code"], "validation_in_invalid");
        assert!(
            body["data"]["fields"].is_null(),
            "the id scaffold must keep `fields` valid: {body}"
        );

        // An explicit empty `fields` list replaces the scaffold.
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({"name": "unknown_type_2", "type": "bogus", "fields": []})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["data"]["fields"]["code"], "validation_required");
    }

    /// View collections never parse their indexes: Go returns a single
    /// `validation_indexes_not_supported` error before the per-index checks.
    #[tokio::test]
    async fn view_update_reports_only_indexes_not_supported() {
        let (router, _app, token) = test_router().await;
        let (status, _) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "view_src",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "view_idx_only",
                "type": "view",
                "viewQuery": "select id from view_src"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, body) = send(
            &router,
            Method::PATCH,
            "/api/collections/view_idx_only",
            Some(&token),
            Some(
                json!({"indexes": ["not an index", "CREATE INDEX `i` ON `view_idx_only` (`id`)"]}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["indexes"]["code"],
            "validation_indexes_not_supported"
        );
        assert!(
            body["data"]["indexes"]["0"].is_null(),
            "no per-index parse error for views: {body}"
        );
    }

    #[tokio::test]
    async fn import_delete_missing_rolls_back_deletes() {
        let (router, app, token) = test_router().await;
        let (status, _) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{
                    "name": "victim",
                    "type": "base",
                    "fields": [{"name": "name", "type": "text"}]
                }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        app.db()
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO `victim` (id, name) VALUES ('victimrec1', 'kept')",
                    [],
                )
            })
            .await
            .expect("insert victim record");

        // deleteMissing removes `victim` first; the duplicate collection name
        // then fails while saving (UNIQUE/table collision), rolling back the
        // delete and the first save.
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [
                    {
                        "id": "rollback_dup_one",
                        "name": "rollback_dup",
                        "type": "base",
                        "fields": [{"name": "title", "type": "text"}]
                    },
                    {
                        "id": "rollback_dup_two",
                        "name": "rollback_dup",
                        "type": "base",
                        "fields": [{"name": "title", "type": "text"}]
                    }
                ],
                "deleteMissing": true
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["collections"]["code"],
            "validation_collections_import_failure"
        );

        // The deleted collection, its table and its rows are restored.
        let (status, victim) = send(
            &router,
            Method::GET,
            "/api/collections/victim",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{victim}");
        assert_eq!(victim["name"], "victim");
        let record: String = app
            .db()
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT name FROM `victim` WHERE id = 'victimrec1'",
                    [],
                    |row| row.get(0),
                )
            })
            .await
            .expect("victim record restored");
        assert_eq!(record, "kept");

        // Neither duplicate survives, and the cache matches the database.
        assert!(app.collection("rollback_dup").is_none());
        assert!(app.collection("victim").is_some());
        assert_cache_matches_database(&app).await;
    }

    #[tokio::test]
    async fn rejects_invalid_api_rules_with_field_errors() {
        let (router, app, token) = test_router().await;

        // A malformed rule is rejected on create with the same `data` shape the
        // dashboard uses to render the inline field error.
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "rules_bad_create",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
                "listRule": "bad &&"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["message"], "Failed to create collection.");
        assert_eq!(body["data"]["listRule"]["code"], "validation_invalid_rule");
        assert!(
            body["data"]["listRule"]["message"]
                .as_str()
                .unwrap()
                .contains("Invalid rule"),
            "{body}"
        );
        assert!(app.collection("rules_bad_create").is_none());

        // Valid rules still save, and an invalid update leaves the stored rule
        // untouched.
        let (status, created) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "rules_valid",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
                "listRule": "title != ''"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created}");

        let (status, body) = send(
            &router,
            Method::PATCH,
            "/api/collections/rules_valid",
            Some(&token),
            Some(json!({"listRule": "title = "})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["data"]["listRule"]["code"], "validation_invalid_rule");

        let (_, stored) = send(
            &router,
            Method::GET,
            "/api/collections/rules_valid",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(stored["listRule"], "title != ''");

        // Auth option rules are validated too (`authRule`/`manageRule`).
        let (status, body) = send(
            &router,
            Method::PATCH,
            "/api/collections/users",
            Some(&token),
            Some(json!({"authRule": "bad &&"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["data"]["authRule"]["code"], "validation_invalid_rule");
    }

    #[tokio::test]
    async fn scaffolds_use_unique_auth_index_names_and_create_twice() {
        let (router, _app, token) = test_router().await;

        let (status, first) = send(
            &router,
            Method::GET,
            "/api/collections/meta/scaffolds",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let (status, second) = send(
            &router,
            Method::GET,
            "/api/collections/meta/scaffolds",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{second}");

        assert_eq!(first["auth"]["id"], "");
        assert_ne!(
            first["auth"]["indexes"], second["auth"]["indexes"],
            "each scaffold request must use a fresh temporary id for index names"
        );

        // Go uses `RandomStringWithAlphabet(10, "abcdefghijklmnopqrstuvwxyz0123456789")`
        // for the scaffold id that becomes the default index suffix
        // (`apis/collection.go:collectionScaffolds`).
        for scaffold in [&first, &second] {
            let indexes = scaffold["auth"]["indexes"]
                .as_array()
                .expect("auth scaffold indexes");
            assert_eq!(indexes.len(), 2, "{indexes:?}");
            for raw in indexes {
                let sql = raw.as_str().expect("index SQL");
                let suffix = sql
                    .split("idx_")
                    .nth(1)
                    .and_then(|rest| rest.split_once('_'))
                    .map(|(_, suffix)| suffix.split('`').next().unwrap_or(suffix))
                    .expect("index suffix");
                assert_eq!(suffix.len(), 10, "scaffold index suffix: {sql}");
                assert!(
                    suffix
                        .chars()
                        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit()),
                    "scaffold index suffix alphabet: {sql}"
                );
            }
        }

        // Both templates must be usable one after another: reusing the
        // empty-name checksum made the second POST fail with
        // "index idx_tokenKey_... already exists".
        for (index, scaffold) in [first, second].into_iter().enumerate() {
            let name = format!("scaffold_auth_{index}");
            let mut body = scaffold["auth"].clone();
            body["name"] = json!(name);
            // The dashboard rewrites the empty template table name in the
            // default indexes when the collection name is entered.
            if let Some(indexes) = body["indexes"].as_array_mut() {
                for raw in indexes {
                    if let Some(sql) = raw.as_str() {
                        *raw = json!(sql.replace("ON ``", &format!("ON `{name}`")));
                    }
                }
            }
            let (status, created) = send(
                &router,
                Method::POST,
                "/api/collections",
                Some(&token),
                Some(body),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "auth create {index}: {created}");
            assert_eq!(created["name"], name);
        }
    }

    /// Reloads the cache from `_collections` and asserts it matches the
    /// snapshot that was already published.
    async fn assert_cache_matches_database(app: &App) {
        let mut published: Vec<String> = app
            .collections()
            .iter()
            .map(|collection| format!("{}:{}", collection.id, collection.name))
            .collect();
        published.sort();
        let reloaded = app.reload_collections().await.expect("reload collections");
        let mut stored: Vec<String> = reloaded
            .iter()
            .map(|collection| format!("{}:{}", collection.id, collection.name))
            .collect();
        stored.sort();
        assert_eq!(published, stored);
    }

    /// A missing collection row is a `sql.ErrNoRows` lookup in Go; the request
    /// log records the raw driver error while the response stays the generic
    /// 404 envelope.
    #[tokio::test]
    async fn missing_collection_logs_sql_no_rows() {
        let (router, _app, superuser) = test_router().await;

        for method in [Method::GET, Method::PATCH, Method::DELETE] {
            let response = router
                .clone()
                .oneshot(
                    HttpRequest::builder()
                        .method(method.clone())
                        .uri("/api/collections/nope")
                        .header(axum::http::header::AUTHORIZATION, &superuser)
                        .header(axum::http::header::CONTENT_TYPE, "application/json")
                        .body(Body::from("{}"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method}");
            let details = response
                .extensions()
                .get::<crate::error::ErrorLogData>()
                .map(|log| log.details.clone())
                .unwrap_or(Value::Null);
            assert_eq!(details, json!("sql: no rows in result set"), "{method}");
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap(),
                json!({
                    "status": 404,
                    "message": "The requested resource wasn't found.",
                    "data": {},
                }),
                "{method}"
            );
        }
    }

    // -----------------------------------------------------------------
    // Collection schema validation parity (fuzz REPORT_CURATED families
    // 1-8). These assert the exact Go envelopes.
    // -----------------------------------------------------------------

    async fn create_base(router: &Router, token: &str, name: &str) -> Value {
        let (status, body) = send(
            router,
            Method::POST,
            "/api/collections",
            Some(token),
            Some(json!({"name": name, "type": "base", "fields": []})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    #[tokio::test]
    async fn record_primary_key_change_is_rejected_like_go() {
        let (router, _app, token) = test_router().await;
        create_base(&router, &token, "pk_rec").await;
        let (status, record) = send(
            &router,
            Method::POST,
            "/api/collections/pk_rec/records",
            Some(&token),
            Some(json!({"title": "a"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{record}");
        let record_id = record["id"].as_str().unwrap().to_owned();

        for submitted in [
            json!("BAD ID"),
            json!("abcdefghij12345"),
            json!(""),
            json!(123),
            Value::Null,
        ] {
            let (status, body) = send(
                &router,
                Method::PATCH,
                &format!("/api/collections/pk_rec/records/{record_id}"),
                Some(&token),
                Some(json!({"id": submitted})),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{submitted} -> {body}");
            assert_eq!(
                body,
                json!({
                    "status": 400,
                    "message": "Failed to update record.",
                    "data": {
                        "id": {
                            "code": "validation_pk_change",
                            "message": "The record primary key cannot be changed."
                        }
                    }
                }),
                "{submitted}"
            );
        }

        // Submitting the unchanged PK stays valid.
        let (status, body) = send(
            &router,
            Method::PATCH,
            &format!("/api/collections/pk_rec/records/{record_id}"),
            Some(&token),
            Some(json!({"id": record_id, "title": "b"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["id"], record_id);
    }

    #[tokio::test]
    async fn duplicate_index_definition_is_rejected() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "dup_index",
                "type": "base",
                "indexes": [
                    "CREATE INDEX `i1` ON `dup_index` (`id` COLLATE NOCASE)",
                    "CREATE INDEX `i2` ON `dup_index` (`id` COLLATE NOCASE)"
                ]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["indexes"]["1"],
            json!({
                "code": "validation_duplicated_index_definition",
                "message": "The index definition already exists."
            }),
            "{body}"
        );

        // A repeated index name is reported before the definition check.
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "dup_index_name",
                "type": "base",
                "indexes": [
                    "CREATE INDEX `i1` ON `dup_index_name` (`id`)",
                    "CREATE INDEX `i1` ON `dup_index_name` (`id`)"
                ]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["indexes"]["1"],
            json!({
                "code": "validation_duplicated_index_name",
                "message": "The index name already exists."
            }),
            "{body}"
        );
    }

    #[tokio::test]
    async fn relation_to_missing_collection_is_rejected() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "rel_missing",
                "type": "base",
                "fields": [{"name": "r", "type": "relation", "collectionId": "nonexistent12345"}]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["fields"]["1"]["collectionId"],
            json!({
                "code": "validation_field_relation_missing_collection",
                "message": "The relation collection doesn't exist."
            }),
            "{body}"
        );
    }

    #[tokio::test]
    async fn relation_collection_cannot_change_on_update() {
        let (router, _app, token) = test_router().await;
        let target_a = create_base(&router, &token, "rel_target_a").await;
        let target_b = create_base(&router, &token, "rel_target_b").await;
        let (status, holder) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "rel_holder",
                "type": "base",
                "fields": [{
                    "name": "r",
                    "type": "relation",
                    "collectionId": target_a["id"]
                }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{holder}");
        let id_field = holder["fields"][0].clone();
        let (status, body) = send(
            &router,
            Method::PATCH,
            "/api/collections/rel_holder",
            Some(&token),
            Some(json!({
                "fields": [
                    id_field,
                    {"name": "r", "type": "relation", "collectionId": target_b["id"]}
                ]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["fields"]["1"]["collectionId"],
            json!({
                "code": "validation_field_relation_change",
                "message": "The relation collection cannot be changed."
            }),
            "{body}"
        );
    }

    #[tokio::test]
    async fn invalid_json_option_types_are_bind_errors() {
        let (router, _app, token) = test_router().await;
        for (name, fields) in [
            (
                "bind_required",
                json!([{"name": "t", "type": "text", "required": "yes"}]),
            ),
            (
                "bind_min",
                json!([{"name": "t", "type": "text", "min": "x"}]),
            ),
            (
                "bind_max_select",
                json!([{"name": "f", "type": "file", "maxSelect": "2"}]),
            ),
            (
                "bind_values",
                json!([{"name": "s", "type": "select", "values": "a"}]),
            ),
        ] {
            let (status, body) = send(
                &router,
                Method::POST,
                "/api/collections",
                Some(&token),
                Some(json!({"name": name, "type": "base", "fields": fields})),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body}");
            assert_eq!(
                body,
                json!({
                    "status": 400,
                    "message": "Failed to load the submitted data due to invalid formatting.",
                    "data": {}
                }),
                "{name}"
            );
        }

        // A non-string `type`/`name` uses Go's pre-bind message.
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({"name": 5, "type": "base"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body,
            json!({
                "status": 400,
                "message": "Failed to load the collection type data due to invalid formatting.",
                "data": {}
            })
        );
    }

    #[tokio::test]
    async fn duplicate_collection_id_reports_the_id_key() {
        let (router, _app, token) = test_router().await;
        let first = create_base(&router, &token, "dup_id_first").await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({"id": first["id"], "name": "dup_id_second", "type": "base"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["id"],
            json!({
                "code": "validation_invalid_or_existing_id",
                "message": "The model id is invalid or already exists."
            }),
            "{body}"
        );
    }

    #[tokio::test]
    async fn collection_level_validation_errors_use_field_keys() {
        let (router, _app, token) = test_router().await;
        create_base(&router, &token, "keys_src").await;

        let (status, body) = send(
            &router,
            Method::PATCH,
            "/api/collections/keys_src",
            Some(&token),
            Some(json!({"system": true})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["system"],
            json!({
                "code": "validation_collection_system_flag_change",
                "message": "System collection state cannot be changed."
            }),
            "{body}"
        );

        let (status, body) = send(
            &router,
            Method::PATCH,
            "/api/collections/_superusers",
            Some(&token),
            Some(json!({"name": "renamed_superusers"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["name"],
            json!({
                "code": "validation_collection_system_name_change",
                "message": "System collection name cannot be changed."
            }),
            "{body}"
        );
    }

    #[tokio::test]
    async fn import_runs_the_same_validation_as_create() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{"name": "import_bad_rule", "type": "base", "listRule": "foo bar"}],
                "deleteMissing": false
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["message"], "Failed to import collections.");
        assert_eq!(
            body["data"]["collections"]["code"],
            "validation_collections_import_failure"
        );
        let message = body["data"]["collections"]["message"]
            .as_str()
            .expect("message");
        assert!(
            message.starts_with("Data validations failed for collection \"import_bad_rule\" (pbc_"),
            "{message}"
        );
        assert!(
            message.contains("\"listRule\": \"Invalid rule."),
            "{message}"
        );

        // Nothing was persisted (Go validates after the transactional saves).
        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections/import_bad_rule",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn import_rejects_duplicate_ids_and_names() {
        let (router, _app, token) = test_router().await;

        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [
                    {"id": "dupdupdupdupdup", "name": "dup_payload_a", "type": "base"},
                    {"id": "dupdupdupdupdup", "name": "dup_payload_b", "type": "base"}
                ],
                "deleteMissing": false
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["collections"]["message"],
            "Failed to import the collections configuration. Raw error:\n\
             failed to save collection \"dup_payload_b\": constraint failed: \
             UNIQUE constraint failed: _collections.id (1555)."
        );

        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [
                    {"name": "dup_payload_name", "type": "base"},
                    {"name": "dup_payload_name", "type": "base"}
                ],
                "deleteMissing": false
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["collections"]["message"],
            "Failed to import the collections configuration. Raw error:\n\
             failed to save collection \"dup_payload_name\": constraint failed: \
             UNIQUE constraint failed: _collections.name (2067)."
        );
    }

    #[tokio::test]
    async fn import_rejects_invalid_field_option_types() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{
                    "name": "import_bad_option",
                    "type": "base",
                    "fields": [{"name": "t", "type": "text", "required": "yes"}]
                }],
                "deleteMissing": false
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["collections"]["message"],
            "Failed to import the collections configuration. Raw error:\n\
             json: cannot unmarshal JSON object into Go core.fieldWithType within \"/fields/0\": \
             failed to unmarshal field: json: cannot unmarshal JSON string into Go bool within \"/required\"."
        );
    }

    #[tokio::test]
    async fn import_rejects_duplicate_index_definitions_and_invalid_expressions() {
        let (router, _app, token) = test_router().await;

        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{
                    "name": "import_dup_index",
                    "type": "base",
                    "indexes": [
                        "CREATE INDEX `i1` ON `import_dup_index` (`id`)",
                        "CREATE INDEX `i2` ON `import_dup_index` (`id`)"
                    ]
                }],
                "deleteMissing": false
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["collections"]["message"],
            "Data validations failed for collection \"import_dup_index\" (pbc_393849822):\n\
             {\n  \"indexes\": {\n    \"1\": \"The index definition already exists.\"\n  }\n}."
        );

        // The sync-time invalid expression surfaces at `data.indexes` because
        // Go unwraps the `failed to save collection` error.
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{
                    "name": "import_bad_index",
                    "type": "base",
                    "indexes": ["CREATE INDEX `i` ON `import_bad_index` (`id`) WHERE"]
                }],
                "deleteMissing": false
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"],
            json!({
                "indexes": {
                    "0": {
                        "code": "validation_invalid_index_expression",
                        "message": "Invalid CREATE INDEX expression."
                    }
                }
            }),
            "{body}"
        );
    }

    #[tokio::test]
    async fn import_rejects_missing_relation_collections() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{
                    "name": "import_missing_rel",
                    "type": "base",
                    "fields": [{"name": "r", "type": "relation", "collectionId": "nonexistent12345"}]
                }],
                "deleteMissing": false
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let message = body["data"]["collections"]["message"]
            .as_str()
            .expect("message");
        assert_eq!(
            message,
            "Data validations failed for collection \"import_missing_rel\" (pbc_1203951130):\n\
             {\n  \"fields\": {\n    \"1\": {\n      \"collectionId\": \
             \"The relation collection doesn't exist.\"\n    }\n  }\n}."
        );
    }

    #[tokio::test]
    async fn import_delete_missing_rolls_back_on_validation_failure() {
        let (router, _app, token) = test_router().await;
        create_base(&router, &token, "kept_collection").await;

        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{"name": "bad_import", "type": "base", "listRule": "foo bar"}],
                "deleteMissing": true
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

        // deleteMissing must not have removed the unrelated collection.
        let (status, body) = send(
            &router,
            Method::GET,
            "/api/collections/kept_collection",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn dry_run_view_rejects_duplicate_output_columns() {
        let (router, _app, token) = test_router().await;
        create_base(&router, &token, "dry_src").await;

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections/meta/dry-run-view",
            Some(&token),
            Some(json!({"query": "SELECT id, id FROM dry_src"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body,
            json!({
                "status": 400,
                "message": "Invalid view query. Raw error: \ninvalid field \"id:1\" (1): name: must be in a valid format.",
                "data": {}
            })
        );

        // The same query is also rejected when creating the view collection.
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "dry_view",
                "type": "view",
                "viewQuery": "SELECT id, id FROM dry_src"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["viewQuery"]["code"], "validation_invalid_view_query",
            "{body}"
        );
    }

    #[tokio::test]
    async fn internal_table_names_are_rejected() {
        let (router, _app, token) = test_router().await;
        // `_migrations` is a system table but not a collection, so Go reports
        // the name/table collision instead of a duplicate collection name.
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({"name": "_migrations", "type": "base"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["name"],
            json!({
                "code": "validation_collection_name_invalid",
                "message": "The name shouldn't match with an existing internal table."
            }),
            "{body}"
        );

        // Renaming an existing collection onto a system table is rejected too.
        let (status, collection) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({"name": "to_rename", "type": "base"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{collection}");
        let (status, body) = send(
            &router,
            Method::PATCH,
            "/api/collections/to_rename",
            Some(&token),
            Some(json!({"name": "_params"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["name"]["code"], "validation_collection_name_invalid",
            "{body}"
        );
    }

    #[tokio::test]
    async fn import_over_existing_base_reports_zeroed_auth_options() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({"name": "import_type_change", "type": "base"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Go unmarshals the payload over the stored base model, so the auth
        // options keep their zero values and fail `Required` + `Length`.
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{"name": "import_type_change", "type": "auth"}],
                "deleteMissing": false
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let message = body["data"]["collections"]["message"]
            .as_str()
            .expect("message");
        assert!(
            message.starts_with("Data validations failed for collection \"import_type_change\" ("),
            "{message}"
        );
        assert!(
            message.contains("\"authToken\": {\n    \"duration\": \"cannot be blank\",\n    \"secret\": \"cannot be blank\"\n  }"),
            "{message}"
        );
        assert!(
            message.contains("\"otp\": {\n    \"emailTemplate\": {\n      \"body\": \"cannot be blank\",\n      \"subject\": \"cannot be blank\"\n    }\n  }"),
            "{message}"
        );
        assert!(
            message.contains("\"type\": \"Collection type cannot be changed.\""),
            "{message}"
        );
    }

    #[tokio::test]
    async fn import_internal_table_collision_uses_go_wrapper() {
        let (router, _app, token) = test_router().await;
        // `_migrations` is a system table but not a collection.
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{"name": "_migrations", "type": "base"}],
                "deleteMissing": false
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["collections"]["message"],
            json!(
                "Failed to import the collections configuration. Raw error:\nfailed to save collection \"_migrations\": SQL logic error: table `_migrations` already exists (1)."
            ),
            "{body}"
        );
    }

    #[tokio::test]
    async fn import_bad_view_query_uses_go_save_wrapper() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{"name": "bad_view", "type": "view", "viewQuery": "SELECT FROM"}],
                "deleteMissing": false
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["collections"]["message"],
            json!(
                "Failed to import the collections configuration. Raw error:\nfailed to save collection \"bad_view\": SQL logic error: near \"FROM\": syntax error (1)."
            ),
            "{body}"
        );
    }

    #[tokio::test]
    async fn index_names_must_be_unique_across_collections() {
        let (router, _app, token) = test_router().await;
        let index = "CREATE INDEX shared_idx ON name (title)";
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "first_idx",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}],
                "indexes": [index]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Exact and case-insensitive reuse in another collection is rejected
        // with Go's `validation_existing_index_name` params.
        for name in ["second_idx", "THIRD_IDX"] {
            let (status, body) = send(
                &router,
                Method::POST,
                "/api/collections",
                Some(&token),
                Some(json!({
                    "name": name,
                    "type": "base",
                    "fields": [{"name": "title", "type": "text"}],
                    "indexes": ["CREATE INDEX SHARED_IDX ON x (title)"]
                })),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(
                body["data"]["indexes"]["0"],
                json!({
                    "code": "validation_existing_index_name",
                    "message": "The index name is already used in first_idx collection.",
                    "params": {"usedTableName": "first_idx"}
                }),
                "{body}"
            );
        }

        // Keeping your own index on update (even after a rename) is fine.
        let (status, body) = send(
            &router,
            Method::PATCH,
            "/api/collections/first_idx",
            Some(&token),
            Some(json!({"name": "renamed_idx"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn empty_manage_rule_uses_nil_or_not_empty_code() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "manage_rule_code",
                "type": "auth",
                "manageRule": ""
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["data"]["manageRule"],
            json!({
                "code": "validation_nil_or_not_empty_required",
                "message": "Cannot be blank."
            }),
            "{body}"
        );
    }

    #[tokio::test]
    async fn import_saves_before_validating_derived_view_fields() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({
                "name": "view_base",
                "type": "base",
                "fields": [{"name": "title", "type": "text"}]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // The submitted fields are replaced by the derived ones on save, so
        // the `id`/`title` rules validate against the derived schema.
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{
                    "name": "derived_view",
                    "type": "view",
                    "fields": [{"name": "submitted_only", "type": "text"}],
                    "viewQuery": "SELECT id, title FROM view_base",
                    "viewRule": "id != '' && title != ''"
                }],
                "deleteMissing": false
            })),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }

    #[tokio::test]
    async fn import_reports_empty_collection_name_as_validation_error() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({"collections": [{"name": "", "type": "base"}]})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let message = body["data"]["collections"]["message"]
            .as_str()
            .expect("message");
        assert!(
            message.starts_with("Data validations failed for collection \"\" ("),
            "{message}"
        );
        assert!(
            message.contains("\"name\": \"cannot be blank\""),
            "{message}"
        );
    }

    /// Family 12: a PATCH body `id` different from the stored id makes Go's
    /// save hook fail its lookup (404), unless the id belongs to another
    /// collection (then the id-equality validator reports 400).
    #[tokio::test]
    async fn collection_patch_body_id_matches_go() {
        let (router, _app, token) = test_router().await;
        let (status, first) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({"name": "patch_id_one", "type": "base"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first:?}");
        let first_id = first["id"].as_str().expect("id").to_owned();

        let (status, second) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({"name": "patch_id_two", "type": "base"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{second:?}");
        let second_id = second["id"].as_str().expect("id").to_owned();

        for body in [
            json!({"id": "differentid1234"}),
            json!({"id": ""}),
            json!({"id": null}),
        ] {
            let (status, error) = send(
                &router,
                Method::PATCH,
                "/api/collections/patch_id_one",
                Some(&token),
                Some(body.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body} -> {error:?}");
            assert_eq!(
                error["message"], "The requested resource wasn't found.",
                "{body}"
            );
        }

        let (status, error) = send(
            &router,
            Method::PATCH,
            "/api/collections/patch_id_one",
            Some(&token),
            Some(json!({"id": second_id})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error:?}");
        assert_eq!(error["data"]["id"]["code"], "validation_values_mismatch");
        assert_eq!(error["data"]["id"]["message"], "Values don't match.");

        let (status, error) = send(
            &router,
            Method::PATCH,
            "/api/collections/patch_id_one",
            Some(&token),
            Some(json!({"id": 123})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error:?}");
        assert_eq!(
            error["message"],
            "Failed to load the submitted data due to invalid formatting."
        );

        let (status, updated) = send(
            &router,
            Method::PATCH,
            "/api/collections/patch_id_one",
            Some(&token),
            Some(json!({"id": first_id, "name": "patch_id_one"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated:?}");
        assert_eq!(updated["id"], json!(first_id));
    }

    /// Family 9/16: Go binds field options into typed structs and only
    /// persists the collection options of the matching type, so an `autodate`
    /// `required`/`min`/`max` and a base `viewQuery`/`authRule` are dropped.
    #[tokio::test]
    async fn unsupported_options_are_not_echoed_or_persisted() {
        let (router, _app, token) = test_router().await;
        let body = json!({
            "name": "option_echo",
            "type": "base",
            "viewQuery": "SELECT",
            "authRule": "",
            "fields": [{
                "name": "ad",
                "type": "autodate",
                "onCreate": true,
                "onUpdate": false,
                "required": true,
                "help": "nope",
                "min": 10,
                "max": 20
            }]
        });
        let (status, created) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created:?}");
        for key in ["viewQuery", "authRule"] {
            assert!(created.get(key).is_none(), "{key} leaked: {created:?}");
        }
        let field = &created["fields"][1];
        for key in ["required", "help", "min", "max"] {
            assert!(field.get(key).is_none(), "{key} leaked: {field:?}");
        }

        // The same shape is returned after a reload from the `_collections`
        // row (i.e. the unsupported keys were not persisted).
        let (status, fetched) = send(
            &router,
            Method::GET,
            "/api/collections/option_echo",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{fetched:?}");
        assert!(fetched.get("viewQuery").is_none(), "{fetched:?}");
        assert!(fetched.get("authRule").is_none(), "{fetched:?}");
    }

    /// Family 11: the duplicate primary key is reported as `data.id`, not as
    /// an empty `data` object.
    #[tokio::test]
    async fn duplicate_collection_id_reports_data_id() {
        let (router, _app, token) = test_router().await;
        let (status, first) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({"name": "dup_id_one", "type": "base", "id": "dupid123456789"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first:?}");

        let (status, error) = send(
            &router,
            Method::POST,
            "/api/collections",
            Some(&token),
            Some(json!({"name": "dup_id_two", "type": "base", "id": "dupid123456789"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error:?}");
        assert_eq!(
            error["data"]["id"]["code"],
            "validation_invalid_or_existing_id"
        );
        assert_eq!(
            error["data"]["id"]["message"],
            "The model id is invalid or already exists."
        );
    }

    /// Family 17/22: an import must run the same rule parser as a normal save
    /// and reject duplicate primary keys inside one payload. Otherwise the
    /// Rust side persists a collection Go rejected and a later GET diverges.
    #[tokio::test]
    async fn import_rejects_invalid_rules_and_duplicate_ids() {
        let (router, _app, token) = test_router().await;

        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [{
                    "name": "import_bad_rule",
                    "type": "base",
                    "listRule": "foo bar"
                }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert!(
            body["data"]["collections"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("Invalid rule")),
            "{body:?}"
        );

        let (status, body) = send(
            &router,
            Method::PUT,
            "/api/collections/import",
            Some(&token),
            Some(json!({
                "collections": [
                    {"name": "import_dup_one", "type": "base", "id": "importdupid001"},
                    {"name": "import_dup_two", "type": "base", "id": "importdupid001"}
                ]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(
            body["data"]["collections"]["message"],
            "Failed to import the collections configuration. Raw error:\nfailed to save collection \"import_dup_two\": constraint failed: UNIQUE constraint failed: _collections.id (1555)."
        );

        // The rejected payload did not leave a collection behind.
        let (status, _) = send(
            &router,
            Method::GET,
            "/api/collections/import_dup_one",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// Family 16: Go's view introspection rejects wildcards before touching
    /// the DB, reports the tokenizer balance error for a broken expression, and
    /// validates the generated field names (a duplicated `id` projection
    /// yields SQLite's `id:1`, which is not a valid field name).
    #[tokio::test]
    async fn dry_run_view_reports_go_errors() {
        let (router, _app, token) = test_router().await;
        let cases = [
            (
                "SELECT * FROM missing_table_xyz",
                "Invalid view query. Raw error: \nwildcard columns (*) are not supported - manually type the collection field names you want the view query to have.",
            ),
            (
                "SELECT ( FROM",
                "Invalid view query. Raw error: \nunbalanced parenthesis or quoted expression: \"( FROM\".",
            ),
            (
                "SELECT id, id FROM _superusers",
                "Invalid view query. Raw error: \ninvalid field \"id:1\" (1): name: must be in a valid format.",
            ),
        ];
        for (query, expected) in cases {
            let (status, body) = send(
                &router,
                Method::POST,
                "/api/collections/meta/dry-run-view",
                Some(&token),
                Some(json!({"query": query})),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body:?}");
            assert_eq!(body["message"], expected, "{query}: {body:?}");
        }
    }

    // -----------------------------------------------------------------
    // Collection create/update body binding (W11): Go's `BindBody` accepts
    // JSON, urlencoded and multipart bodies, and `collectionCreate`'s first
    // `{type,name}` bind is the only case-insensitive JSON decode.
    // -----------------------------------------------------------------

    /// Sends a raw (non-JSON-object) body with an explicit content type.
    async fn send_raw(
        router: &Router,
        method: Method,
        uri: &str,
        token: &str,
        content_type: Option<&str>,
        body: Vec<u8>,
    ) -> (StatusCode, Value) {
        let mut builder = HttpRequest::builder()
            .method(method)
            .uri(uri)
            .header(axum::http::header::AUTHORIZATION, token);
        if let Some(content_type) = content_type {
            builder = builder.header(axum::http::header::CONTENT_TYPE, content_type);
        }
        let response = router
            .clone()
            .oneshot(builder.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("json body")
        };
        (status, value)
    }

    fn collection_field_names(body: &Value) -> Vec<String> {
        body["fields"]
            .as_array()
            .expect("fields")
            .iter()
            .map(|field| field["name"].as_str().expect("field name").to_owned())
            .collect()
    }

    fn multipart_body(boundary: &str, fields: &[(&str, &str)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (name, value) in fields {
            body.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
                )
                .as_bytes(),
            );
        }
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        body
    }

    fn form_body(pairs: &[(&str, &str)]) -> Vec<u8> {
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for (name, value) in pairs {
            serializer.append_pair(name, value);
        }
        serializer.finish().into_bytes()
    }

    #[tokio::test]
    async fn collection_create_form_binds_scalars_and_materializes_rules() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send_raw(
            &router,
            Method::POST,
            "/api/collections",
            &token,
            Some("application/x-www-form-urlencoded"),
            form_body(&[
                ("name", "form_scalars"),
                ("type", "base"),
                ("fields.0.name", "title"),
                ("fields.0.type", "text"),
            ]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["name"], "form_scalars");
        // Go's struct binder materializes every `*string` rule as `""`.
        assert_eq!(body["listRule"], "", "{body}");
        assert_eq!(body["viewRule"], "", "{body}");
        assert_eq!(body["createRule"], "", "{body}");
        assert_eq!(body["updateRule"], "", "{body}");
        assert_eq!(body["deleteRule"], "", "{body}");
        // `Fields` is a slice of structs; Go's form binder does not populate
        // it, so only the factory `id` field survives.
        assert_eq!(collection_field_names(&body), ["id"]);
    }

    #[tokio::test]
    async fn collection_create_form_json_payload_applies_the_collection() {
        let (router, _app, token) = test_router().await;
        let payload = json!({
            "name": "form_payload",
            "type": "base",
            "listRule": "",
            "fields": [{"name": "title", "type": "text"}],
        })
        .to_string();
        let (status, body) = send_raw(
            &router,
            Method::POST,
            "/api/collections",
            &token,
            Some("application/x-www-form-urlencoded"),
            form_body(&[("@jsonPayload", payload.as_str())]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["name"], "form_payload");
        assert_eq!(body["listRule"], "", "{body}");
        assert_eq!(collection_field_names(&body), ["id", "title"]);
    }

    #[tokio::test]
    async fn collection_create_form_view_materialized_rules_fail_go_validation() {
        let (router, _app, token) = test_router().await;
        let (status, body) = send_raw(
            &router,
            Method::POST,
            "/api/collections",
            &token,
            Some("application/x-www-form-urlencoded"),
            form_body(&[
                ("name", "form_view"),
                ("type", "view"),
                ("viewQuery", "select id from users"),
            ]),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["message"], "Failed to create collection.");
        for rule in ["createRule", "updateRule", "deleteRule"] {
            assert_eq!(body["data"][rule]["code"], "validation_nil", "{body}");
        }
    }

    #[tokio::test]
    async fn collection_create_form_system_key_is_ignored_like_go() {
        let (router, _app, token) = test_router().await;
        // `unmarshalInStructValue` rewrites its prefix after the untagged
        // `Created`/`Updated` fields, so plain `system=...` never matches; only
        // the mangled key reaches the field.
        let (status, body) = send_raw(
            &router,
            Method::POST,
            "/api/collections",
            &token,
            Some("application/x-www-form-urlencoded"),
            form_body(&[
                ("name", "form_system"),
                ("type", "base"),
                ("system", "true"),
            ]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["system"], false);

        let (status, body) = send_raw(
            &router,
            Method::POST,
            "/api/collections",
            &token,
            Some("application/x-www-form-urlencoded"),
            form_body(&[
                ("name", "form_system_mangled"),
                ("type", "base"),
                ("Created.Updated.system", "true"),
            ]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["system"], true);
    }

    #[tokio::test]
    async fn collection_create_form_errors_use_the_go_bind_envelopes() {
        let (router, _app, token) = test_router().await;
        // ParseForm failure happens in the first (`{type,name}`) bind.
        let (status, body) = send_raw(
            &router,
            Method::POST,
            "/api/collections",
            &token,
            Some("application/x-www-form-urlencoded"),
            b"%zz=1".to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["message"],
            "Failed to load the collection type data due to invalid formatting."
        );

        // A typed-field coercion failure happens in the second bind.
        let (status, body) = send_raw(
            &router,
            Method::POST,
            "/api/collections",
            &token,
            Some("application/x-www-form-urlencoded"),
            form_body(&[
                ("name", "form_bad_int"),
                ("type", "auth"),
                ("authToken.duration", "xx"),
            ]),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["message"],
            "Failed to load the submitted data due to invalid formatting."
        );
    }

    #[tokio::test]
    async fn collection_create_json_case_insensitive_factory_bind() {
        let (router, _app, token) = test_router().await;
        // `Name`/`Type` seed the scaffold through the case-insensitive first
        // bind; the exact-case `fields` member is still applied.
        let (status, body) = send_raw(
            &router,
            Method::POST,
            "/api/collections",
            &token,
            Some("application/json"),
            json!({
                "Name": "case_name",
                "Type": "base",
                "fields": [{"name": "title", "type": "text"}],
            })
            .to_string()
            .into_bytes(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["name"], "case_name");
        assert_eq!(body["type"], "base");
        assert_eq!(collection_field_names(&body), ["id", "title"]);

        // Only the factory pre-bind is case-insensitive: `Fields` and
        // `ListRule` are exact-case members of `core.Collection`.
        let (status, body) = send_raw(
            &router,
            Method::POST,
            "/api/collections",
            &token,
            Some("application/json"),
            json!({
                "NAME": "case_upper",
                "type": "base",
                "Fields": [{"name": "title", "type": "text"}],
                "ListRule": "",
            })
            .to_string()
            .into_bytes(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["name"], "case_upper");
        assert_eq!(body["listRule"], Value::Null, "{body}");
        assert_eq!(collection_field_names(&body), ["id"]);
    }

    #[tokio::test]
    async fn collection_create_json_ambiguity_and_duplicates_are_bind_errors() {
        let (router, _app, token) = test_router().await;
        for body in [
            // Ambiguous case-insensitive factory match.
            r#"{"name": "dup_a", "Name": "dup_b", "type": "base"}"#,
            // `encoding/json` v2 rejects duplicate member names (serde_json
            // would keep the last one, so the raw body is required here).
            r#"{"name": "dup_c", "name": "dup_d", "type": "base"}"#,
        ] {
            let (status, response) = send_raw(
                &router,
                Method::POST,
                "/api/collections",
                &token,
                Some("application/json"),
                body.as_bytes().to_vec(),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
            assert_eq!(
                response["message"],
                "Failed to load the collection type data due to invalid formatting."
            );
        }

        // Nested field members are decoded by `FieldsList.UnmarshalJSON`
        // (exact-case), so `Name`/`Type` fail the payload bind.
        let (status, response) = send_raw(
            &router,
            Method::POST,
            "/api/collections",
            &token,
            Some("application/json"),
            json!({
                "name": "nested_case",
                "type": "base",
                "fields": [{"Name": "title", "Type": "text"}],
            })
            .to_string()
            .into_bytes(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
        assert_eq!(
            response["message"],
            "Failed to load the submitted data due to invalid formatting."
        );
    }

    #[tokio::test]
    async fn collection_create_json_non_object_and_unsupported_types_are_factory_errors() {
        let (router, _app, token) = test_router().await;
        for (content_type, body) in [
            ("application/json", b"[]".to_vec()),
            ("application/json", b"{".to_vec()),
            (
                "text/plain",
                br#"{"name":"text_plain","type":"base"}"#.to_vec(),
            ),
            (
                "Application/JSON",
                br#"{"name":"upper_ct","type":"base"}"#.to_vec(),
            ),
        ] {
            let (status, response) = send_raw(
                &router,
                Method::POST,
                "/api/collections",
                &token,
                Some(content_type),
                body,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
            assert_eq!(
                response["message"],
                "Failed to load the collection type data due to invalid formatting.",
                "{content_type}"
            );
        }
    }

    #[tokio::test]
    async fn collection_update_form_renames_and_materializes_rules() {
        let (router, _app, token) = test_router().await;
        create_base(&router, &token, "form_update").await;
        let (status, body) = send_raw(
            &router,
            Method::PATCH,
            "/api/collections/form_update",
            &token,
            Some("application/x-www-form-urlencoded"),
            form_body(&[
                ("name", "form_update_renamed"),
                ("fields.0.name", "ignored"),
            ]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["name"], "form_update_renamed");
        for rule in [
            "listRule",
            "viewRule",
            "createRule",
            "updateRule",
            "deleteRule",
        ] {
            assert_eq!(body[rule], "", "{rule}: {body}");
        }
        // `fields.*` form keys are not bound, so the schema is unchanged.
        assert_eq!(collection_field_names(&body), ["id"]);
    }

    #[tokio::test]
    async fn collection_update_multipart_form_is_bound() {
        let (router, _app, token) = test_router().await;
        create_base(&router, &token, "multi_update").await;
        let boundary = "----ferrobase-test-boundary";
        let (status, body) = send_raw(
            &router,
            Method::PATCH,
            "/api/collections/multi_update",
            &token,
            Some(&format!("multipart/form-data; boundary={boundary}")),
            multipart_body(
                boundary,
                &[("name", "multi_update_renamed"), ("listRule", "")],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["name"], "multi_update_renamed");
        assert_eq!(body["listRule"], "", "{body}");
    }

    #[tokio::test]
    async fn collection_update_json_case_variants_are_ignored() {
        let (router, _app, token) = test_router().await;
        create_base(&router, &token, "case_update").await;
        let (status, body) = send(
            &router,
            Method::PATCH,
            "/api/collections/case_update",
            Some(&token),
            Some(json!({"Name": "case_update_renamed", "ListRule": ""})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // `collectionUpdate` has no case-insensitive pre-bind: both members are
        // simply unknown to `core.Collection`'s exact-case decoder.
        assert_eq!(body["name"], "case_update");
        assert_eq!(body["listRule"], Value::Null);

        // Go's streaming JSON decoder ignores trailing bytes after one value;
        // Ferrobase follows the same outer-`BindBody` rule.
        let (status, body) = send_raw(
            &router,
            Method::PATCH,
            "/api/collections/case_update",
            &token,
            Some("application/json"),
            br#"{"listRule":""}trailing"#.to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["listRule"], "");
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;

    #[test]
    fn patch_preserves_redacted_auth_secrets() {
        let old = Collection::new_auth("members");
        let mut new = old.clone();
        if let Ok(options) = new.options.as_auth_mut() {
            options.auth_token.secret.clear();
            options.verification_token.secret.clear();
        }

        preserve_auth_secrets(&old, &mut new, &json!({}));

        let old = old.options.as_auth().unwrap();
        let new = new.options.as_auth().unwrap();
        assert_eq!(new.auth_token.secret, old.auth_token.secret);
        assert_eq!(new.verification_token.secret, old.verification_token.secret);
    }

    #[test]
    fn patch_persists_explicitly_submitted_auth_secrets() {
        let old = Collection::new_auth("members");
        let mut new = old.clone();
        if let Ok(options) = new.options.as_auth_mut() {
            options.auth_token.secret = "a".repeat(50);
            options.verification_token.secret = "b".repeat(50);
        }

        preserve_auth_secrets(
            &old,
            &mut new,
            &json!({
                "authToken": {"secret": "a".repeat(50)},
                "verificationToken": {"secret": "b".repeat(50)},
            }),
        );

        let new = new.options.as_auth().unwrap();
        assert_eq!(new.auth_token.secret, "a".repeat(50));
        assert_eq!(new.verification_token.secret, "b".repeat(50));
        assert_eq!(
            new.password_reset_token.secret,
            old.options.as_auth().unwrap().password_reset_token.secret
        );
    }
}

#[cfg(test)]
mod list_contract_tests {
    use super::*;
    use crate::router;
    use axum::Router;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use ferrobase_auth::jwt;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    async fn test_router() -> (Router, Arc<App>, String) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-api-collection-list-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.unwrap();

        app.db()
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO `_superusers`
                        (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                     VALUES ('su_test', '', 'tokenkey_test', 'su@example.com', 0, 1,
                             '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let collection = app.collection("_superusers").expect("superusers");
        let secret = collection
            .options
            .as_auth()
            .unwrap()
            .auth_token
            .secret
            .clone();
        let claims = jwt::auth_claims("su_test", collection.id.clone());
        let token = jwt::sign_for(
            claims,
            &format!("tokenkey_test{secret}"),
            std::time::Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .unwrap();

        let app = Arc::new(app);
        (router(Arc::clone(&app)), app, token)
    }

    async fn get(router: &Router, token: Option<&str>, uri: &str) -> (StatusCode, Value) {
        let mut builder = HttpRequest::builder().method(Method::GET).uri(uri);
        if let Some(token) = token {
            builder = builder.header(axum::http::header::AUTHORIZATION, token);
        }
        let response = router
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, value)
    }

    async fn send_json(
        router: &Router,
        method: Method,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = HttpRequest::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header(axum::http::header::AUTHORIZATION, token);
        }
        let body = match body {
            Some(value) => {
                builder = builder.header(axum::http::header::CONTENT_TYPE, "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        let response = router
            .clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, value)
    }

    /// A: `?filter` is rendered against Go's SimpleFieldResolver over the six
    /// `_collections` columns and applied before pagination.
    #[tokio::test]
    async fn collection_list_honours_the_filter_contract() {
        let (router, _app, token) = test_router().await;
        let token = token.as_str();

        let (status, body) = get(
            &router,
            Some(token),
            "/api/collections?filter=name%3D%22users%22",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["totalItems"], 1, "{body}");
        assert_eq!(body["items"][0]["name"], "users", "{body}");

        let (status, body) = get(
            &router,
            Some(token),
            "/api/collections?filter=type%3D%22base%22",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["totalItems"], 4, "{body}");
        assert_eq!(body["items"].as_array().unwrap().len(), 4);

        let (status, body) = get(
            &router,
            Some(token),
            "/api/collections?filter=name%7E%22mf%22",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["totalItems"], 1, "{body}");
        assert_eq!(body["items"][0]["name"], "_mfas", "{body}");

        let (status, body) = get(
            &router,
            Some(token),
            "/api/collections?filter=name%3D%22nope%22",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["totalItems"], 0, "{body}");

        let (status, body) = get(
            &router,
            Some(token),
            "/api/collections?filter=system%3Dtrue",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["totalItems"], 5, "{body}");

        // `@now` is a search macro, not a resolver field.
        let (status, body) = get(
            &router,
            Some(token),
            "/api/collections?filter=%40now%3Ecreated",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["totalItems"], 6, "{body}");

        // Consecutive predicates are rebound in order through `RawExpr`, and
        // value text is never re-scanned as a placeholder.
        let (status, body) = get(
            &router,
            Some(token),
            "/api/collections?filter=type%3D%22base%22%26%26name%21%3D%22_mfas%22",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["totalItems"], 3, "{body}");

        let (status, body) = get(
            &router,
            Some(token),
            "/api/collections?filter=name%3D%22users%3F%22",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["totalItems"], 0, "{body}");

        // Filtering composes with sorting and pagination.
        let (status, body) = get(
            &router,
            Some(token),
            "/api/collections?filter=type%3D%22base%22&sort=name&perPage=2&page=2",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["totalItems"], 4, "{body}");
        assert_eq!(body["totalPages"], 2, "{body}");
        assert_eq!(body["items"].as_array().unwrap().len(), 2, "{body}");
    }

    /// A: invalid filters are Go's generic 400 (the raw parser error is only
    /// visible in the request log details).
    #[tokio::test]
    async fn collection_list_rejects_invalid_filters_and_unknown_fields() {
        let (router, _app, token) = test_router().await;
        let token = token.as_str();

        for uri in [
            "/api/collections?filter=((bad",
            "/api/collections?filter=foo%3D%22x%22",
            "/api/collections?filter=fields%21%3D%22%22",
            "/api/collections?filter=Name%3D%22users%22",
            "/api/collections?filter=%20%20",
        ] {
            let (status, body) = get(&router, Some(token), uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
            assert_eq!(
                body["message"], "Something went wrong while processing your request.",
                "{uri}: {body}"
            );
        }

        let (status, body) = get(
            &router,
            Some(token),
            &format!("/api/collections?filter=name%3D%22{}%22", "x".repeat(3_600)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["message"],
            "Something went wrong while processing your request."
        );
    }

    /// A: `skipTotal`, page/perPage parsing and normalization follow
    /// `search.Provider`.
    #[tokio::test]
    async fn collection_list_matches_search_pagination_contract() {
        let (router, _app, token) = test_router().await;
        let token = token.as_str();

        let (status, body) = get(
            &router,
            Some(token),
            "/api/collections?perPage=2&skipTotal=1",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["totalItems"], -1, "{body}");
        assert_eq!(body["totalPages"], -1, "{body}");
        assert_eq!(body["items"].as_array().unwrap().len(), 2);

        for (query, expected_page, expected_per_page) in [
            ("page=0&perPage=2", 1, 2),
            ("page=-3&perPage=2", 1, 2),
            ("perPage=0", 1, 30),
            ("perPage=-9", 1, 30),
            ("perPage=10000", 1, 1000),
        ] {
            let (status, body) =
                get(&router, Some(token), &format!("/api/collections?{query}")).await;
            assert_eq!(status, StatusCode::OK, "{query}: {body}");
            assert_eq!(body["page"], expected_page, "{query}: {body}");
            assert_eq!(body["perPage"], expected_per_page, "{query}: {body}");
        }

        for query in [
            "page=abc",
            "perPage=abc",
            "skipTotal=abc",
            "page=99999999999999999999",
        ] {
            let (status, body) =
                get(&router, Some(token), &format!("/api/collections?{query}")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
            assert_eq!(
                body["message"], "Something went wrong while processing your request.",
                "{query}: {body}"
            );
        }

        // An empty parameter value is ignored by Go's url.Values.Get.
        let (status, body) = get(
            &router,
            Some(token),
            "/api/collections?filter=&page=&perPage=&skipTotal=",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["page"], 1, "{body}");
        assert_eq!(body["perPage"], 30, "{body}");
        assert_eq!(body["totalItems"], 6, "{body}");
    }

    /// A: sort validation, limits and the `@rowid`/`@random` special keys.
    #[tokio::test]
    async fn collection_list_matches_search_sort_contract() {
        let (router, _app, token) = test_router().await;
        let token = token.as_str();

        let (status, body) = get(
            &router,
            Some(token),
            "/api/collections?sort=-name&perPage=30",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let names: Vec<&str> = body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["name"].as_str().unwrap())
            .collect();
        let mut sorted = names.clone();
        sorted.sort_by(|left, right| right.cmp(left));
        assert_eq!(names, sorted, "@sort=-name must be descending");

        let (status, body) = get(&router, Some(token), "/api/collections?sort=%40rowid").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["items"][0]["name"], "_mfas", "{body}");

        let (status, body) = get(&router, Some(token), "/api/collections?sort=%40random").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["totalItems"], 6, "{body}");

        for query in [
            "sort=nosuchfield",
            "sort=%2C",
            "sort=name%2C",
            "sort=name%2Ccreated%2Cupdated%2Ctype%2Csystem%2Cid%2C%2Bname%2C-created%2Ctype",
        ] {
            let (status, body) =
                get(&router, Some(token), &format!("/api/collections?{query}")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
        }
    }

    /// D: truncate only answers DELETE; GET is the static-file 404.
    #[tokio::test]
    async fn truncate_deletes_records_and_reports_missing_collection() {
        let (router, _app, token) = test_router().await;
        let token = token.as_str();

        let (status, created) = send_json(
            &router,
            Method::POST,
            "/api/collections",
            Some(token),
            Some(json!({"name": "trunctest", "type": "base", "fields": []})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created}");

        let (status, record) = send_json(
            &router,
            Method::POST,
            "/api/collections/trunctest/records",
            Some(token),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{record}");
        let record_id = record["id"].as_str().expect("record id").to_owned();

        let (status, list) = get(&router, Some(token), "/api/collections/trunctest/records").await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list["totalItems"], 1, "{list}");

        let (status, body) = send_json(
            &router,
            Method::DELETE,
            "/api/collections/trunctest/truncate",
            Some(token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

        let (status, list) = get(&router, Some(token), "/api/collections/trunctest/records").await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list["totalItems"], 0, "{list}");

        let (status, body) = get(
            &router,
            Some(token),
            &format!("/api/collections/trunctest/records/{record_id}"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        let (status, body) = send_json(
            &router,
            Method::DELETE,
            "/api/collections/nosuch/truncate",
            Some(token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["message"], "The requested resource wasn't found.");

        // Unsupported methods: GET/HEAD reach the static-file fallback, other
        // methods get the generic resource 404 (all before superuser auth).
        for (method, expected) in [
            (Method::GET, Some("File not found.")),
            // Axum strips the body of a HEAD response, so only the status is
            // observable here (Go's HEAD headers carry the same 404).
            (Method::HEAD, None),
            (Method::POST, Some("The requested resource wasn't found.")),
            (Method::PUT, Some("The requested resource wasn't found.")),
        ] {
            let rendered = format!("{method:?}");
            let (status, body) = send_json(
                &router,
                method,
                "/api/collections/trunctest/truncate",
                None,
                None,
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{rendered}: {body}");
            if let Some(expected) = expected {
                assert_eq!(body["message"], expected, "{rendered}: {body}");
            }
        }
    }

    /// `/api/collections/meta/oauth2-providers` is a static registry and had
    /// no repo test before the gap audit.
    #[tokio::test]
    async fn oauth2_providers_payload_and_methods_match_go() {
        let (router, _app, token) = test_router().await;
        let expected: Value =
            serde_json::from_str(include_str!("oauth2_providers.json")).expect("providers");

        let (status, body) = get(
            &router,
            Some(&token),
            "/api/collections/meta/oauth2-providers",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, expected, "payload must be the checked-in registry");
        assert!(body.as_array().is_some_and(|items| !items.is_empty()));

        let (status, body) = get(&router, None, "/api/collections/meta/oauth2-providers").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

        let (status, body) = send_json(
            &router,
            Method::POST,
            "/api/collections/meta/oauth2-providers",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["message"], "The requested resource wasn't found.");
    }

    async fn send_with_log(
        router: &Router,
        token: &str,
        uri: &str,
    ) -> (StatusCode, Value, Option<Value>) {
        let request = HttpRequest::builder()
            .method(Method::GET)
            .uri(uri)
            .header(axum::http::header::AUTHORIZATION, token)
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let log = response
            .extensions()
            .get::<crate::error::ErrorLogData>()
            .cloned()
            .expect("error log data");
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, value, Some(log.details))
    }

    /// A: the filter is rendered through Go's `SimpleFieldResolver` field list
    /// (`id`, `created`, `updated`, `name`, `system`, `type`) and invalid
    /// filters keep Go's raw `details` for the request log. The extra
    /// `_collections` columns (`fields`, `indexes`, rules, `options`) are NOT
    /// resolvable in PocketBase v0.42.3 (verified against the Go oracle).
    #[tokio::test]
    async fn collection_list_filter_field_list_and_details_match_go() {
        let (router, _app, token) = test_router().await;
        let token = token.as_str();

        for field in ["id", "created", "updated", "name", "system", "type"] {
            let (status, body) = get(
                &router,
                Some(token),
                &format!("/api/collections?filter={field}%21%3D%22__nope__%22"),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{field}: {body}");
        }

        for field in [
            "fields",
            "indexes",
            "listRule",
            "viewRule",
            "createRule",
            "updateRule",
            "deleteRule",
            "authRule",
            "manageRule",
            "options",
            "collectionId",
            "Name",
        ] {
            let (status, body, details) = send_with_log(
                &router,
                token,
                &format!("/api/collections?filter={field}%21%3D%22__nope__%22"),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{field}: {body}");
            assert_eq!(
                body["message"], "Something went wrong while processing your request.",
                "{field}: {body}"
            );
            assert_eq!(
                details,
                Some(json!(format!(
                    "invalid left operand {field:?} - failed to resolve field {field:?}"
                ))),
                "{field}"
            );
        }

        let (status, body, details) =
            send_with_log(&router, token, "/api/collections?filter=((bad").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            details,
            Some(json!(
                "invalid formatted group - missing 2 closing bracket(s)"
            ))
        );

        let (status, body, details) =
            send_with_log(&router, token, "/api/collections?page=abc").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            details,
            Some(json!("strconv.Atoi: parsing \"abc\": invalid syntax"))
        );
    }
}
