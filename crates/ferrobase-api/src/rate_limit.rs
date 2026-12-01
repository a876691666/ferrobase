//! PocketBase-compatible rate limiting.
//!
//! Mirrors `apis/middlewares_rate_limit.go` from PocketBase v0.42.3:
//!
//! - the global middleware evaluates the request's `METHOD path` and `path`
//!   labels against `Settings.RateLimits.Rules` and increments one fixed-window
//!   counter per `rule.Label + rule.Audience` and client IP;
//! - the record CRUD routes (`list`/`create`/`view`/`update`/`delete`), the
//!   record auth routes and `GET /api/files/...` add the collection-scoped
//!   labels (`<collection>:action` and `*:action`) before the generic labels;
//! - guests and authenticated records use different audience lists, so a rule
//!   with `""` (all) or the matching `@guest`/`@auth` audience is considered;
//! - superusers, disabled rate limits and `Settings.RateLimits.ExcludedIPs`
//!   (plain IPs or CIDR subnets) skip the checks;
//! - the 429 envelope is `{"status":429,"message":"Too Many Requests.","data":{}}`.
//!
//! # Go ordering
//!
//! PocketBase hook priorities are sorted ascending, so the actual v0.42.3
//! pipeline loads the auth token (`DefaultLoadAuthTokenMiddlewarePriority`,
//! `-1020`) **before** the rate limiter (`DefaultRateLimitMiddlewarePriority`,
//! `-1000`). The real `e.Auth` is therefore available when the audience is
//! resolved. This module runs after [`crate::auth::load_auth`] for exactly that
//! reason; evaluating raw token presence instead would treat invalid/expired
//! tokens as authenticated.
//!
//! # Retry-After
//!
//! PocketBase v0.42.3 does not set a `Retry-After` header on 429 responses
//! (upstream has no occurrence of the header). This implementation matches Go
//! and leaves it unset.
//!
//! # Deviations
//!
//! None for the ordering contract: invalid/expired tokens are loaded as guests
//! (and consume a guest bucket) before the 401 is produced, and batch
//! sub-requests run the same inline collection-scoped checks as the CRUD
//! handlers they invoke.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use ferrobase_core::App;
use ferrobase_core::settings::{RateLimitRule, RateLimitsConfig, Settings};
use ferrobase_schema::Collection;

use crate::auth::AuthContext;
use crate::error::ApiError;

/// Cron job id PocketBase registers from `initRateLimitersStore`
/// (`apis/middlewares_rate_limit.go`). Shared with core so a settings save can
/// remove the job eagerly, exactly like Go's `OnSettingsReload`.
pub use ferrobase_core::cron::RATE_LIMITERS_CLEANUP_JOB;

/// Cron expression of [`RATE_LIMITERS_CLEANUP_JOB`].
///
/// Go deliberately offsets it from the top of the hour: "offset a little since
/// too many cleanup tasks execute at 00".
pub const RATE_LIMITERS_CLEANUP_EXPRESSION: &str = "2 * * * *";

/// Idle time after the end of the last window before a client is pruned.
const MIN_DELETE_INTERVAL_SECS: i64 = 1800;

/// Go rebuilds (`shrink`s) the client map once this many clients were deleted
/// since the last rebuild (`rateLimiter.totalDeleted >= 300`).
const SHRINK_AFTER_DELETIONS: u64 = 300;

/// Shared rate-limiter state for one application router.
#[derive(Clone)]
pub struct RateLimitState {
    app: Arc<App>,
    store: Arc<Mutex<Store>>,
    /// Whether [`RATE_LIMITERS_CLEANUP_JOB`] is currently in the scheduler.
    ///
    /// Go registers the job lazily from `initRateLimitersStore`, i.e. the first
    /// time a request actually matches a rate-limit rule, and removes it again
    /// from the `OnSettingsReload` hook.
    cron_registered: Arc<AtomicBool>,
}

impl RateLimitState {
    /// Creates the state for `app`.
    #[must_use]
    pub fn new(app: Arc<App>) -> Self {
        Self {
            app,
            store: Arc::new(Mutex::new(Store::default())),
            cron_registered: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Registers [`RATE_LIMITERS_CLEANUP_JOB`] on first use.
    ///
    /// Mirrors Go's lazy `initRateLimitersStore`: with rate limits disabled (or
    /// no rule matching) the job is absent from `/api/crons`, exactly like a
    /// fresh PocketBase instance.
    fn ensure_cleanup_job(&self) {
        // Go re-adds the job from the (re-created) store after
        // `OnSettingsReload` removed it, so the in-memory flag alone is not
        // enough: a settings save drops the scheduler entry without touching
        // this state.
        if self.cron_registered.load(Ordering::SeqCst)
            && self.app.cron().get(RATE_LIMITERS_CLEANUP_JOB).is_some()
        {
            return;
        }
        // `Job::add` replaces an existing entry, so a concurrent duplicate
        // registration is harmless.
        self.cron_registered.store(true, Ordering::SeqCst);

        let state = self.clone();
        let result = self.app.cron().add(
            RATE_LIMITERS_CLEANUP_JOB,
            RATE_LIMITERS_CLEANUP_EXPRESSION,
            move || {
                let state = state.clone();
                async move { state.cleanup() }
            },
        );

        if let Err(error) = result {
            self.cron_registered.store(false, Ordering::SeqCst);
            tracing::warn!(%error, "Failed to register the rate limiters cleanup cron job");
        }
    }

    /// `__pbRateLimitersCleanup__`: prunes stale fixed-window counters.
    ///
    /// Go logs nothing on success. It deletes every client that has been idle
    /// for more than 30 minutes after its window ended and rebuilds the map
    /// once at least 300 clients were removed since the previous rebuild.
    pub(crate) fn cleanup(&self) {
        lock(&self.store).clean(now_unix());
    }
}

#[derive(Default)]
struct Store {
    /// Settings snapshot the counters were built for. Go clears the whole
    /// limiters store on `OnSettingsReload`.
    settings: Option<Arc<Settings>>,
    /// Deletions since the last map rebuild (Go's `totalDeleted`).
    total_deleted: u64,
    clients: HashMap<String, RateClient>,
}

impl Store {
    fn clean(&mut self, now: i64) {
        let before = self.clients.len();
        self.clients
            .retain(|_, client| !client.has_expired(now, MIN_DELETE_INTERVAL_SECS));
        self.total_deleted += (before - self.clients.len()) as u64;

        if self.total_deleted >= SHRINK_AFTER_DELETIONS {
            self.clients.shrink_to_fit();
            self.total_deleted = 0;
        }
    }
}

/// One fixed-window counter, matching Go's `rateClient`.
struct RateClient {
    max_allowed: i64,
    available: i64,
    start: i64,
    interval: i64,
}

impl RateClient {
    /// Creates a client with an empty allowance (Go's `newRateClient`).
    fn new(max_allowed: i64, interval: i64) -> Self {
        Self {
            max_allowed,
            available: 0,
            start: 0,
            interval,
        }
    }

    /// Whether the client has been idle for `min_elapsed` seconds after the end
    /// of its current window (Go's `hasExpired`).
    fn has_expired(&self, now: i64, min_elapsed: i64) -> bool {
        now - (self.start + self.interval) > min_elapsed
    }

    /// Decrements the current window's allowance, returning `false` once it is
    /// exhausted (Go's `consume`).
    fn consume(&mut self, now: i64) -> bool {
        if now - self.start >= self.interval {
            self.available = self.max_allowed;
            self.start = now;
        }

        if self.available > 0 {
            self.available -= 1;
            true
        } else {
            false
        }
    }
}

/// Axum middleware entry point.
pub async fn middleware(
    State(state): State<RateLimitState>,
    mut request: Request,
    next: Next,
) -> Response {
    if let Some(error) = check(&state, &request) {
        return error.into_response();
    }

    // Handlers own request-scoped limiters (the OTP attempt limiter is checked
    // inline like Go's `checkRateLimit(e, "@pb_otp_"+recordId, ...)`), so expose
    // the shared store through the request extensions.
    request.extensions_mut().insert(state.clone());
    next.run(request).await
}

/// The rule Go uses for `auth-with-otp` attempts (5 per 180s per record+IP).
const OTP_ATTEMPT_RULE: RateLimitRule = RateLimitRule {
    label: String::new(),
    audience: String::new(),
    duration: 180,
    max_requests: 5,
};

impl RateLimitState {
    /// Consumes one OTP auth attempt for `record_id` + `client_ip`.
    ///
    /// Mirrors Go's inline `checkRateLimit(e, "@pb_otp_"+record.Id,
    /// core.RateLimitRule{MaxRequests: 5, Duration: 180})`: the limiter id is
    /// the record id (shared across its OTPs) and the counter key is the real
    /// client IP. This check ignores `settings.rateLimits.enabled` and the
    /// excluded IP list, exactly like Go.
    pub(crate) fn consume_otp_attempt(&self, record_id: &str, client_ip: &str, now: i64) -> bool {
        if client_ip.is_empty() {
            return true;
        }
        let settings = self.app.settings();
        let limiter_id = format!("@pb_otp_{record_id}");
        self.is_allowed(&settings, limiter_id, &OTP_ATTEMPT_RULE, client_ip, now)
    }

    /// Go's inline `checkCollectionRateLimit` for a batch sub-request.
    ///
    /// PocketBase's batch actions call `recordCreate`/`recordUpdate`/
    /// `recordDelete` directly, bypassing the route middleware, and those
    /// handlers perform the collection-scoped check inline. The internal
    /// request has no `Pattern`, so the limiter id is
    /// `collection.Id + <action> + audience` and the labels still include the
    /// generic `METHOD path` / `path` entries (so a rule on the internal path
    /// applies too).
    ///
    /// Returns `false` when the item has to be rejected with a 429.
    pub(crate) fn check_batch_item(
        &self,
        collection: &Collection,
        action: &str,
        method: &str,
        path: &str,
        has_auth: bool,
        client_ip: &str,
    ) -> bool {
        let settings = self.app.settings();

        // Go's `skipRateLimit`: disabled limits, superusers (the caller filters
        // them out) and excluded IPs.
        if !settings.rate_limits.enabled {
            return true;
        }
        if client_ip.is_empty() {
            tracing::warn!("Empty rate limit client key");
            return true;
        }
        if is_ip_in_list(&settings.rate_limits.excluded_ips, client_ip) {
            return true;
        }

        let audiences: &[&str] = if has_auth {
            &["", "@auth"]
        } else {
            &["", "@guest"]
        };
        let mut labels = Vec::with_capacity(2 + 2);
        labels.push(format!("{}:{action}", collection.name));
        labels.push(format!("*:{action}"));
        labels.push(format!("{method} {path}"));
        labels.push(path.to_owned());

        let Some(rule) = find_rule(&settings.rate_limits, &labels, audiences) else {
            return true;
        };

        // Go: `rtId := collection.Id + e.Request.Pattern` (empty for the
        // synthetic internal request) + base tags + rule.Audience.
        let limiter_id = format!("{}{}{}", collection.id, action, rule.audience);
        self.is_allowed(&settings, limiter_id, rule, client_ip, now_unix())
    }
}

/// Runs the Go rate-limit checks in upstream order.
fn check(state: &RateLimitState, request: &Request) -> Option<ApiError> {
    let settings = state.app.settings();

    if !settings.rate_limits.enabled {
        return None;
    }

    let auth = request.extensions().get::<AuthContext>();
    if auth.is_some_and(|auth| auth.record.is_superuser()) {
        return None;
    }
    let has_auth = auth.is_some();

    // Go logs a warning and skips the limit when the client key is empty.
    let Some(client_ip) = crate::request_log::client_ip(&state.app, request) else {
        tracing::warn!("Empty rate limit client key");
        return None;
    };
    if is_ip_in_list(&settings.rate_limits.excluded_ips, &client_ip) {
        return None;
    }

    let method = request.method().as_str();
    let raw_path = request.uri().path();
    let path = crate::request_log::path_unescape(raw_path).unwrap_or_else(|| raw_path.to_owned());
    let audiences: &[&str] = if has_auth {
        &["", "@auth"]
    } else {
        &["", "@guest"]
    };
    let defaults = [format!("{method} {path}"), path.clone()];
    let route = classify(method, &path);

    // Global middleware, unless the matched route unbinds it.
    if route.as_ref().is_none_or(|route| !route.skip_global)
        && let Some(rule) = find_rule(&settings.rate_limits, &defaults, audiences)
        && let Some(error) = apply_rule(
            state,
            &settings,
            format!("{}{}", rule.label, rule.audience),
            rule,
            has_auth,
            &client_ip,
        )
    {
        return Some(error);
    }

    // Collection-scoped middleware/inline checks.
    if let Some(route) = route
        && !route.tags.is_empty()
        && let Some(collection) = state.app.collection(&route.collection)
        && !(collection.is_view()
            && route
                .tags
                .iter()
                .any(|tag| matches!(*tag, "create" | "update" | "delete")))
    {
        let mut labels = Vec::with_capacity(2 + route.tags.len() * 2);
        for tag in route.tags {
            labels.push(format!("{}:{}", collection.name, tag));
        }
        for tag in route.tags {
            labels.push(format!("*:{tag}"));
        }
        labels.extend(defaults.iter().cloned());

        if let Some(rule) = find_rule(&settings.rate_limits, &labels, audiences) {
            // Go: `collection.Id + e.Request.Pattern + baseTags... + audience`.
            let mut router_id = format!("{}{} {}", collection.id, method, route.pattern);
            for tag in route.tags {
                router_id.push_str(tag);
            }
            router_id.push_str(&rule.audience);

            if let Some(error) = apply_rule(state, &settings, router_id, rule, has_auth, &client_ip)
            {
                return Some(error);
            }
        }
    }

    None
}

/// Applies the audience switch and consumes one token (Go's `checkRateLimit`).
fn apply_rule(
    state: &RateLimitState,
    settings: &Arc<Settings>,
    limiter_id: String,
    rule: &RateLimitRule,
    has_auth: bool,
    client_ip: &str,
) -> Option<ApiError> {
    if !audience_applies(rule, has_auth) {
        return None;
    }

    let now = now_unix();
    if state.is_allowed(settings, limiter_id, rule, client_ip, now) {
        None
    } else {
        Some(ApiError::too_many_requests())
    }
}

impl RateLimitState {
    /// Fixed-window `isAllowed` for one limiter id and client IP.
    fn is_allowed(
        &self,
        settings: &Arc<Settings>,
        limiter_id: String,
        rule: &RateLimitRule,
        client_ip: &str,
        now: i64,
    ) -> bool {
        let mut store = lock(&self.store);

        // Go's `OnSettingsReload` destroys the limiters store *and* unbinds the
        // cleanup cron; the next check re-creates both.
        if store
            .settings
            .as_ref()
            .is_none_or(|current| !Arc::ptr_eq(current, settings))
        {
            store.clients.clear();
            store.total_deleted = 0;
            store.settings = Some(Arc::clone(settings));
            self.app.cron().remove(RATE_LIMITERS_CLEANUP_JOB);
            self.cron_registered.store(false, Ordering::SeqCst);
        }
        drop(store);

        // PocketBase registers the cleanup cron from `initRateLimitersStore`,
        // which only runs for a request that matched a rule (or an OTP attempt).
        self.ensure_cleanup_job();

        let mut store = lock(&self.store);
        let key = format!("{limiter_id}\u{0}{client_ip}");
        store
            .clients
            .entry(key)
            .or_insert_with(|| RateClient::new(rule.max_requests, rule.duration))
            .consume(now)
    }
}

/// Mirrors `RateLimitRule`'s audience switch. Unknown audiences fall through,
/// like Go's `switch` without a `default`.
fn audience_applies(rule: &RateLimitRule, has_auth: bool) -> bool {
    match rule.audience.as_str() {
        "" => true,
        "@guest" => !has_auth,
        "@auth" => has_auth,
        _ => true,
    }
}

/// Mirrors `RateLimitsConfig.FindRateLimitRule`.
///
/// Labels are checked in order; every label first tries an exact match, then
/// (for rules whose label ends with `/`) a prefix match. Prefix rules are
/// collected during the first label scan, exactly like upstream.
fn find_rule<'a>(
    config: &'a RateLimitsConfig,
    search_labels: &[String],
    audiences: &[&str],
) -> Option<&'a RateLimitRule> {
    let mut prefix_rules: Vec<usize> = Vec::new();

    for (index, label) in search_labels.iter().enumerate() {
        for (rule_index, rule) in config.rules.iter().enumerate() {
            if *label == rule.label && audience_matches(rule, audiences) {
                return Some(rule);
            }

            if index == 0 && rule.label.ends_with('/') {
                prefix_rules.push(rule_index);
            }
        }

        if !prefix_rules.is_empty() {
            let label_with_slash = format!("{label}/");
            for &rule_index in &prefix_rules {
                let rule = &config.rules[rule_index];
                if label_with_slash.starts_with(&rule.label) && audience_matches(rule, audiences) {
                    return Some(rule);
                }
            }
        }
    }

    None
}

/// Go's `optOnlyAudience` filter.
fn audience_matches(rule: &RateLimitRule, audiences: &[&str]) -> bool {
    audiences.is_empty() || audiences.contains(&rule.audience.as_str())
}

/// Collection-scoped labels for the current route, mirroring the tags bound in
/// PocketBase's route registration.
struct RouteLimit {
    collection: String,
    tags: &'static [&'static str],
    pattern: &'static str,
    /// The record CRUD group unbinds the global rate limiter upstream.
    skip_global: bool,
}

fn classify(method: &str, path: &str) -> Option<RouteLimit> {
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();

    match segments.as_slice() {
        ["api", "collections", collection, "records"] => match method {
            "GET" => Some(route(
                collection,
                &["list"],
                "/api/collections/{collection}/records",
                true,
            )),
            "POST" => Some(route(
                collection,
                &["create"],
                "/api/collections/{collection}/records",
                true,
            )),
            _ => None,
        },
        ["api", "collections", collection, "records", _id] => match method {
            "GET" => Some(route(
                collection,
                &["view"],
                "/api/collections/{collection}/records/{id}",
                true,
            )),
            "PATCH" => Some(route(
                collection,
                &["update"],
                "/api/collections/{collection}/records/{id}",
                true,
            )),
            "DELETE" => Some(route(
                collection,
                &["delete"],
                "/api/collections/{collection}/records/{id}",
                true,
            )),
            _ => None,
        },
        ["api", "collections", collection, action] => match (method, *action) {
            ("GET", "auth-methods") => Some(route(
                collection,
                &["listAuthMethods"],
                "/api/collections/{collection}/auth-methods",
                false,
            )),
            ("POST", "auth-refresh") => Some(route(
                collection,
                &["authRefresh"],
                "/api/collections/{collection}/auth-refresh",
                false,
            )),
            ("POST", "auth-with-password") => Some(route(
                collection,
                &["authWithPassword", "auth"],
                "/api/collections/{collection}/auth-with-password",
                false,
            )),
            ("POST", "auth-with-oauth2") => Some(route(
                collection,
                &["authWithOAuth2", "auth"],
                "/api/collections/{collection}/auth-with-oauth2",
                false,
            )),
            ("POST", "request-otp") => Some(route(
                collection,
                &["requestOTP"],
                "/api/collections/{collection}/request-otp",
                false,
            )),
            ("POST", "auth-with-otp") => Some(route(
                collection,
                &["authWithOTP", "auth"],
                "/api/collections/{collection}/auth-with-otp",
                false,
            )),
            ("POST", "request-password-reset") => Some(route(
                collection,
                &["requestPasswordReset"],
                "/api/collections/{collection}/request-password-reset",
                false,
            )),
            ("POST", "confirm-password-reset") => Some(route(
                collection,
                &["confirmPasswordReset"],
                "/api/collections/{collection}/confirm-password-reset",
                false,
            )),
            ("POST", "request-verification") => Some(route(
                collection,
                &["requestVerification"],
                "/api/collections/{collection}/request-verification",
                false,
            )),
            ("POST", "confirm-verification") => Some(route(
                collection,
                &["confirmVerification"],
                "/api/collections/{collection}/confirm-verification",
                false,
            )),
            ("POST", "request-email-change") => Some(route(
                collection,
                &["requestEmailChange"],
                "/api/collections/{collection}/request-email-change",
                false,
            )),
            ("POST", "confirm-email-change") => Some(route(
                collection,
                &["confirmEmailChange"],
                "/api/collections/{collection}/confirm-email-change",
                false,
            )),
            _ => None,
        },
        ["api", "files", collection, _record, _filename] if method == "GET" => Some(route(
            collection,
            &["file"],
            "/api/files/{collection}/{recordId}/{filename}",
            false,
        )),
        _ => None,
    }
}

fn route(
    collection: &str,
    tags: &'static [&'static str],
    pattern: &'static str,
    skip_global: bool,
) -> RouteLimit {
    RouteLimit {
        collection: collection.to_owned(),
        tags,
        pattern,
        skip_global,
    }
}

/// Go's `isIPInList`: individual IPs or CIDR subnets.
pub(crate) fn is_ip_in_list(ips_or_subnets: &[String], ip: &str) -> bool {
    if ips_or_subnets.is_empty() {
        return false;
    }

    let Ok(search) = ip.parse::<IpAddr>() else {
        return false;
    };

    for item in ips_or_subnets {
        if let Some((network, bits)) = parse_prefix(item) {
            if prefix_contains(network, bits, search) {
                return true;
            }
            continue;
        }

        if let Ok(addr) = item.parse::<IpAddr>()
            && addr == search
        {
            return true;
        }
    }

    false
}

/// Parses `addr/bits`, rejecting invalid lengths like `netip.ParsePrefix`.
fn parse_prefix(value: &str) -> Option<(IpAddr, u8)> {
    let (addr, bits) = value.split_once('/')?;
    let addr = addr.parse::<IpAddr>().ok()?;
    let bits = bits.parse::<u8>().ok()?;

    match addr {
        IpAddr::V4(_) if bits <= 32 => Some((addr, bits)),
        IpAddr::V6(_) if bits <= 128 => Some((addr, bits)),
        _ => None,
    }
}

/// `netip.Prefix.Contains` for the already-validated address families.
fn prefix_contains(network: IpAddr, bits: u8, addr: IpAddr) -> bool {
    match (network, addr) {
        (IpAddr::V4(network), IpAddr::V4(addr)) => {
            let mask = if bits == 0 {
                0
            } else {
                u32::MAX << (32 - u32::from(bits))
            };
            (u32::from(network) & mask) == (u32::from(addr) & mask)
        }
        (IpAddr::V6(network), IpAddr::V6(addr)) => {
            let mask = if bits == 0 {
                0
            } else {
                u128::MAX << (128 - u32::from(bits))
            };
            (u128::from(network) & mask) == (u128::from(addr) & mask)
        }
        _ => false,
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicU64, Ordering};

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request as HttpRequest, StatusCode, header};
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::auth::{AuthContext, AuthRecord};

    static NEXT_DB_ID: AtomicU64 = AtomicU64::new(0);

    fn rule(label: &str, audience: &str, duration: i64, max_requests: i64) -> RateLimitRule {
        RateLimitRule {
            label: label.to_owned(),
            audience: audience.to_owned(),
            duration,
            max_requests,
        }
    }

    async fn app_with_rules(
        rules: Vec<RateLimitRule>,
        excluded_ips: Vec<String>,
        trusted_headers: Vec<String>,
    ) -> (Arc<App>, axum::Router) {
        let id = NEXT_DB_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-rate-limit-test-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            id
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");

        let mut settings = app.settings().as_ref().clone();
        settings.rate_limits.enabled = true;
        settings.rate_limits.rules = rules;
        settings.rate_limits.excluded_ips = excluded_ips;
        settings.trusted_proxy.headers = trusted_headers;
        app.save_settings(settings).await.expect("save settings");

        let app = Arc::new(app);
        let router = crate::router::router(Arc::clone(&app));
        (app, router)
    }

    fn client_request(method: Method, uri: &str) -> Request {
        let mut request = HttpRequest::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 43123))));
        request
    }

    #[tokio::test]
    async fn otp_attempt_limiter_allows_five_and_blocks_the_sixth_per_record_and_ip() {
        let (app, _router) =
            app_with_rules(vec![rule("/api/health", "", 60, 1)], Vec::new(), Vec::new()).await;
        let state = RateLimitState::new(app);
        let now = 1_700_000_000;

        for attempt in 1..=5 {
            assert!(
                state.consume_otp_attempt("record1", "203.0.113.7", now),
                "attempt {attempt} must be allowed"
            );
        }
        // Go's inline limiter: 5 requests per 180s per record + real IP.
        assert!(!state.consume_otp_attempt("record1", "203.0.113.7", now));

        // A different record and a different IP have independent counters.
        assert!(state.consume_otp_attempt("record2", "203.0.113.7", now));
        assert!(state.consume_otp_attempt("record1", "203.0.113.8", now));

        // The window slides after the 180s duration.
        assert!(state.consume_otp_attempt("record1", "203.0.113.7", now + 180));
    }

    fn auth_record(superuser: bool) -> AuthRecord {
        AuthRecord {
            id: "r1234567890abcd".to_owned(),
            collection_id: if superuser {
                "pbc_superusers"
            } else {
                "pbc_users"
            }
            .to_owned(),
            collection_name: if superuser { "_superusers" } else { "users" }.to_owned(),
        }
    }

    async fn body_json(response: Response) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).expect("json body")
    }

    async fn status(router: &axum::Router, request: Request) -> StatusCode {
        router.clone().oneshot(request).await.unwrap().status()
    }

    #[tokio::test]
    async fn limits_after_max_requests_and_resets_after_the_window() {
        let (_app, router) = app_with_rules(
            vec![rule("GET /api/health", "", 1, 2)],
            Vec::new(),
            Vec::new(),
        )
        .await;

        for expected in [StatusCode::OK, StatusCode::OK] {
            assert_eq!(
                status(&router, client_request(Method::GET, "/api/health")).await,
                expected
            );
        }

        let response = router
            .clone()
            .oneshot(client_request(Method::GET, "/api/health"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        // Security headers are applied around the rate limiter, like upstream.
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .expect("content type"),
            "application/json"
        );
        assert_eq!(
            response
                .headers()
                .get("x-content-type-options")
                .expect("nosniff"),
            "nosniff"
        );
        // PocketBase v0.42.3 does not emit Retry-After.
        assert!(response.headers().get(header::RETRY_AFTER).is_none());
        assert_eq!(
            body_json(response).await,
            json!({"status": 429, "message": "Too Many Requests.", "data": {}})
        );

        // The fixed window resets after `duration` seconds.
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        assert_eq!(
            status(&router, client_request(Method::GET, "/api/health")).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn disabled_rate_limiter_never_rejects() {
        let (_app, router) =
            app_with_rules(vec![rule("/api/health", "", 60, 1)], Vec::new(), Vec::new()).await;

        // Disable without rebuilding the router: the state must follow the
        // settings snapshot.
        let mut settings = _app.settings().as_ref().clone();
        settings.rate_limits.enabled = false;
        _app.save_settings(settings).await.unwrap();

        for _ in 0..3 {
            assert_eq!(
                status(&router, client_request(Method::GET, "/api/health")).await,
                StatusCode::OK
            );
        }
    }

    #[tokio::test]
    async fn invalid_token_consumes_the_guest_bucket_before_the_401() {
        let (_app, router) = app_with_rules(
            vec![rule("POST /api/batch", "@guest", 60, 1)],
            Vec::new(),
            Vec::new(),
        )
        .await;

        // Go's `loadAuthToken` keeps `e.Auth = nil` for an invalid token, so
        // the rate limiter evaluates the request as a guest and consumes its
        // bucket before `rejectUnknownToken` answers 401.
        let mut first = client_request(Method::POST, "/api/batch");
        first.headers_mut().insert(
            header::AUTHORIZATION,
            "Bearer definitely-not-a-valid-jwt".parse().unwrap(),
        );
        first
            .headers_mut()
            .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        let response = router.clone().oneshot(first).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            body_json(response).await,
            json!({"status": 401, "message": "Missing or invalid authentication.", "data": {}})
        );

        // The guest bucket is now exhausted, so the anonymous follow-up is
        // rejected by the limiter before the batch handler runs (the handler
        // would answer 403 because batch requests are disabled).
        let second = router
            .clone()
            .oneshot(client_request(Method::POST, "/api/batch"))
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            body_json(second).await,
            json!({"status": 429, "message": "Too Many Requests.", "data": {}})
        );
    }

    #[tokio::test]
    async fn invalid_token_keeps_the_route_specific_401_on_guarded_routes() {
        let (_app, router) =
            app_with_rules(vec![rule("/never", "", 60, 1)], Vec::new(), Vec::new()).await;

        // Go binds `RequireSuperuserAuth` (priority 0) to `/api/settings`,
        // which runs before `rejectUnknownToken` (9999): the route-specific
        // message must win for every method, including PATCH.
        for method in [Method::GET, Method::PATCH] {
            let mut request = client_request(method, "/api/settings");
            request.headers_mut().insert(
                header::AUTHORIZATION,
                "Bearer definitely-not-a-valid-jwt".parse().unwrap(),
            );
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(
                body_json(response).await["message"],
                "The request requires valid record authorization token."
            );
        }
    }

    #[tokio::test]
    async fn invalid_token_is_rejected_before_a_public_record_write() {
        let (app, router) =
            app_with_rules(vec![rule("/never", "", 60, 1)], Vec::new(), Vec::new()).await;

        let mut collection = ferrobase_schema::Collection::new_base("rate_public");
        collection.add_field(ferrobase_schema::Field::text("title"));
        collection.create_rule = Some(String::new());
        app.save_collection(&mut collection, None)
            .await
            .expect("save collection");

        let mut request = client_request(Method::POST, "/api/collections/rate_public/records");
        request.headers_mut().insert(
            header::AUTHORIZATION,
            "Bearer definitely-not-a-valid-jwt".parse().unwrap(),
        );
        request
            .headers_mut()
            .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        *request.body_mut() = Body::from(r#"{"title":"must-not-be-created"}"#);

        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            body_json(response).await,
            json!({"status": 401, "message": "Missing or invalid authentication.", "data": {}})
        );

        // `rejectUnknownToken` runs before the action handler, so nothing was
        // persisted (the previous implementation ran GET handlers first).
        let count: i64 = app
            .db()
            .with_conn(|connection| {
                connection.query_row("SELECT COUNT(*) FROM rate_public", [], |row| row.get(0))
            })
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn excluded_ip_and_subnet_skip_the_limiter() {
        let (_app, router) = app_with_rules(
            vec![rule("/api/health", "", 60, 1)],
            vec!["127.0.0.1".to_owned()],
            Vec::new(),
        )
        .await;

        for _ in 0..3 {
            assert_eq!(
                status(&router, client_request(Method::GET, "/api/health")).await,
                StatusCode::OK
            );
        }

        let (_app, router) = app_with_rules(
            vec![rule("/api/health", "", 60, 1)],
            vec!["10.0.0.0/8".to_owned()],
            Vec::new(),
        )
        .await;
        assert_eq!(
            status(&router, client_request(Method::GET, "/api/health")).await,
            StatusCode::OK
        );
        assert_eq!(
            status(&router, client_request(Method::GET, "/api/health")).await,
            StatusCode::TOO_MANY_REQUESTS
        );

        let (_app, router) = app_with_rules(
            vec![rule("/api/health", "", 60, 1)],
            vec!["127.0.0.0/8".to_owned()],
            Vec::new(),
        )
        .await;
        for _ in 0..3 {
            assert_eq!(
                status(&router, client_request(Method::GET, "/api/health")).await,
                StatusCode::OK
            );
        }
    }

    #[tokio::test]
    async fn trusted_proxy_header_resolves_the_excluded_ip() {
        let (_app, router) = app_with_rules(
            vec![rule("/api/health", "", 60, 1)],
            vec!["127.0.0.1".to_owned()],
            vec!["X-Forwarded-For".to_owned()],
        )
        .await;

        for _ in 0..3 {
            let mut request = client_request(Method::GET, "/api/health");
            request
                .headers_mut()
                .insert("x-forwarded-for", "127.0.0.1".parse().unwrap());
            assert_eq!(status(&router, request).await, StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn guest_and_auth_audiences_use_separate_rules() {
        let (_app, router) = app_with_rules(
            vec![
                rule("/api/health", "@guest", 60, 1),
                rule("/api/health", "@auth", 60, 2),
            ],
            Vec::new(),
            Vec::new(),
        )
        .await;

        // Guest: only the @guest rule applies.
        assert_eq!(
            status(&router, client_request(Method::GET, "/api/health")).await,
            StatusCode::OK
        );
        assert_eq!(
            status(&router, client_request(Method::GET, "/api/health")).await,
            StatusCode::TOO_MANY_REQUESTS
        );

        // Authenticated (non-superuser) record: only the @auth rule applies.
        for expected in [
            StatusCode::OK,
            StatusCode::OK,
            StatusCode::TOO_MANY_REQUESTS,
        ] {
            let mut request = client_request(Method::GET, "/api/health");
            request.extensions_mut().insert(AuthContext {
                record: auth_record(false),
                token: "test-token".to_owned(),
            });
            assert_eq!(status(&router, request).await, expected);
        }
    }

    #[tokio::test]
    async fn superuser_requests_bypass_the_limiter() {
        let (_app, router) =
            app_with_rules(vec![rule("/api/health", "", 60, 1)], Vec::new(), Vec::new()).await;

        for _ in 0..3 {
            let mut request = client_request(Method::GET, "/api/health");
            request.extensions_mut().insert(AuthContext {
                record: auth_record(true),
                token: "test-token".to_owned(),
            });
            assert_eq!(status(&router, request).await, StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn collection_wildcard_tags_are_evaluated_before_the_generic_labels() {
        let (_app, router) =
            app_with_rules(vec![rule("*:auth", "", 60, 1)], Vec::new(), Vec::new()).await;

        // First request reaches the auth handler (400 for the empty body) but
        // consumes the `*:auth` token for this collection.
        let first = router
            .clone()
            .oneshot(client_request(
                Method::POST,
                "/api/collections/users/auth-with-password",
            ))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::BAD_REQUEST);

        // Second request is rejected by the route tag before the handler runs.
        let second = router
            .clone()
            .oneshot(client_request(
                Method::POST,
                "/api/collections/users/auth-with-password",
            ))
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            body_json(second).await,
            json!({"status": 429, "message": "Too Many Requests.", "data": {}})
        );
    }

    #[tokio::test]
    async fn cors_preflight_is_not_rate_limited() {
        let (_app, router) =
            app_with_rules(vec![rule("/api/health", "", 60, 1)], Vec::new(), Vec::new()).await;

        let preflight = client_request(Method::OPTIONS, "/api/health");
        let preflight = HttpRequest::from_parts(
            {
                let (mut parts, _) = preflight.into_parts();
                parts
                    .headers
                    .insert(header::ORIGIN, "http://example.com".parse().unwrap());
                parts
            },
            Body::empty(),
        );
        assert_eq!(status(&router, preflight).await, StatusCode::NO_CONTENT);

        // The preflight must not have consumed the single GET token.
        assert_eq!(
            status(&router, client_request(Method::GET, "/api/health")).await,
            StatusCode::OK
        );
        assert_eq!(
            status(&router, client_request(Method::GET, "/api/health")).await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[tokio::test]
    async fn static_ui_is_not_matched_by_the_default_api_rule() {
        let (_app, router) =
            app_with_rules(vec![rule("/api/", "", 60, 1)], Vec::new(), Vec::new()).await;

        for _ in 0..2 {
            assert_eq!(
                status(&router, client_request(Method::GET, "/_/")).await,
                StatusCode::OK
            );
        }
    }

    #[tokio::test]
    async fn missing_client_ip_skips_the_limiter_like_go() {
        let (_app, router) =
            app_with_rules(vec![rule("/api/health", "", 60, 1)], Vec::new(), Vec::new()).await;

        for _ in 0..2 {
            let request = HttpRequest::builder()
                .method(Method::GET)
                .uri("/api/health")
                .body(Body::empty())
                .unwrap();
            assert_eq!(status(&router, request).await, StatusCode::OK);
        }
    }

    #[test]
    fn find_rule_prefers_exact_matches_then_prefixes() {
        let config = RateLimitsConfig {
            rules: vec![
                rule("/rate/", "", 1, 2),
                rule("/rate/b", "", 1, 3),
                rule("POST /rate/b", "", 1, 1),
            ],
            ..RateLimitsConfig::default()
        };

        let labels = ["GET /rate/b".to_owned(), "/rate/b".to_owned()];
        assert_eq!(
            find_rule(&config, &labels, &["", "@guest"])
                .expect("rule")
                .label,
            "/rate/b"
        );

        let labels = ["GET /rate/a".to_owned(), "/rate/a".to_owned()];
        assert_eq!(
            find_rule(&config, &labels, &["", "@guest"])
                .expect("rule")
                .label,
            "/rate/"
        );

        let labels = ["POST /rate/b".to_owned(), "/rate/b".to_owned()];
        assert_eq!(
            find_rule(&config, &labels, &["", "@guest"])
                .expect("rule")
                .max_requests,
            1
        );
    }

    #[test]
    fn find_rule_filters_by_audience() {
        let config = RateLimitsConfig {
            rules: vec![rule("/x", "@auth", 1, 1), rule("/x", "@guest", 1, 2)],
            ..RateLimitsConfig::default()
        };
        let labels = ["GET /x".to_owned(), "/x".to_owned()];

        assert_eq!(
            find_rule(&config, &labels, &["", "@auth"])
                .expect("auth rule")
                .audience,
            "@auth"
        );
        assert_eq!(
            find_rule(&config, &labels, &["", "@guest"])
                .expect("guest rule")
                .audience,
            "@guest"
        );
    }

    #[test]
    fn route_classification_matches_pocketbase_tags() {
        let list = classify("GET", "/api/collections/users/records").expect("list");
        assert_eq!(list.collection, "users");
        assert_eq!(list.tags, &["list"]);
        assert!(list.skip_global);

        let view = classify("GET", "/api/collections/users/records/abc").expect("view");
        assert_eq!(view.tags, &["view"]);
        assert!(view.skip_global);

        let auth = classify("POST", "/api/collections/users/auth-with-password").expect("auth");
        assert_eq!(auth.tags, &["authWithPassword", "auth"]);
        assert!(!auth.skip_global);

        let file = classify("GET", "/api/files/users/rec1/photo.png").expect("file");
        assert_eq!(file.tags, &["file"]);

        assert!(classify("PUT", "/api/collections/users/records").is_none());
        assert!(classify("POST", "/api/collections/users/auth-methods").is_none());
    }

    #[test]
    fn ip_list_supports_plain_ips_and_subnets() {
        assert!(is_ip_in_list(&["10.0.0.0/8".to_owned()], "10.1.2.3"));
        assert!(!is_ip_in_list(&["10.0.0.0/8".to_owned()], "11.1.2.3"));
        assert!(is_ip_in_list(&["127.0.0.1".to_owned()], "127.0.0.1"));
        assert!(!is_ip_in_list(&["127.0.0.1".to_owned()], "127.0.0.2"));
        assert!(is_ip_in_list(&["::1/128".to_owned()], "::1"));
        assert!(!is_ip_in_list(&["::1/128".to_owned()], "::2"));
        assert!(!is_ip_in_list(&["not-an-ip".to_owned()], "127.0.0.1"));
        assert!(!is_ip_in_list(&[], "127.0.0.1"));
    }

    #[test]
    fn fixed_window_consume_matches_go() {
        let mut client = RateClient::new(2, 1);

        assert!(client.consume(100));
        assert!(client.consume(100));
        assert!(!client.consume(100));

        // Next window resets to maxAllowed.
        assert!(client.consume(101));
        assert!(client.consume(101));
        assert!(!client.consume(101));

        assert!(!client.has_expired(101, 1800));
        assert!(client.has_expired(101 + 1800 + 2, 1800));
    }

    #[tokio::test]
    async fn cleanup_job_is_registered_lazily_with_go_metadata() {
        let (app, _router) = app_with_rules(
            vec![rule("GET /api/health", "", 60, 1)],
            Vec::new(),
            Vec::new(),
        )
        .await;
        let state = RateLimitState::new(Arc::clone(&app));

        // Go's `initRateLimitersStore` has not run yet, so the job is absent.
        assert!(app.cron().get(RATE_LIMITERS_CLEANUP_JOB).is_none());

        let settings = app.settings();
        let limit_rule = rule("GET /api/health", "", 60, 1);
        assert!(state.is_allowed(
            &settings,
            "GET /api/health".into(),
            &limit_rule,
            "203.0.113.9",
            100
        ));

        let job = app
            .cron()
            .get(RATE_LIMITERS_CLEANUP_JOB)
            .expect("cleanup cron must be registered");
        assert_eq!(job.expression(), "2 * * * *");
    }

    #[tokio::test]
    async fn cleanup_prunes_only_clients_idle_longer_than_go_threshold() {
        let (app, _router) =
            app_with_rules(vec![rule("/api/health", "", 60, 1)], Vec::new(), Vec::new()).await;
        let state = RateLimitState::new(app);
        let now = now_unix();

        {
            let mut store = lock(&state.store);
            // Window ended far more than 30 minutes ago.
            store.clients.insert(
                "stale".to_owned(),
                RateClient {
                    max_allowed: 1,
                    available: 0,
                    start: 0,
                    interval: 1,
                },
            );
            // Current window: `now - (start + interval) <= 1800`.
            store.clients.insert(
                "fresh".to_owned(),
                RateClient {
                    max_allowed: 1,
                    available: 0,
                    start: now,
                    interval: 60,
                },
            );
        }

        state.cleanup();

        let store = lock(&state.store);
        assert!(!store.clients.contains_key("stale"));
        assert!(store.clients.contains_key("fresh"));
        assert_eq!(store.total_deleted, 1);
    }

    #[tokio::test]
    async fn cleanup_rebuilds_the_map_after_go_deletion_threshold() {
        let (app, _router) =
            app_with_rules(vec![rule("/api/health", "", 60, 1)], Vec::new(), Vec::new()).await;
        let state = RateLimitState::new(app);

        {
            let mut store = lock(&state.store);
            for index in 0..SHRINK_AFTER_DELETIONS {
                store.clients.insert(
                    format!("stale-{index}"),
                    RateClient {
                        max_allowed: 1,
                        available: 0,
                        start: 0,
                        interval: 1,
                    },
                );
            }
            store.total_deleted = SHRINK_AFTER_DELETIONS - 1;
        }

        state.cleanup();

        let store = lock(&state.store);
        assert!(store.clients.is_empty());
        // Go resets `totalDeleted` after rebuilding the map.
        assert_eq!(store.total_deleted, 0);
    }

    #[tokio::test]
    async fn settings_reload_removes_the_cleanup_job_until_the_next_check() {
        let (app, _router) = app_with_rules(
            vec![rule("GET /api/health", "", 60, 1)],
            Vec::new(),
            Vec::new(),
        )
        .await;
        let state = RateLimitState::new(Arc::clone(&app));
        let limit_rule = rule("GET /api/health", "", 60, 1);
        let first = app.settings();
        assert!(state.is_allowed(&first, "limiter".into(), &limit_rule, "203.0.113.9", 100));
        assert!(app.cron().get(RATE_LIMITERS_CLEANUP_JOB).is_some());

        // Saving settings produces a new Arc snapshot; Go destroys the
        // limiters store and unbinds the cron on `OnSettingsReload`.
        let mut settings = app.settings().as_ref().clone();
        settings.meta.app_name = "Reloaded".to_owned();
        app.save_settings(settings).await.unwrap();
        assert!(
            app.cron().get(RATE_LIMITERS_CLEANUP_JOB).is_none(),
            "a settings save must unbind the cleanup cron like OnSettingsReload"
        );

        // The next rate-limited request re-creates the store and the job.
        let second = app.settings();
        assert!(state.is_allowed(&second, "limiter".into(), &limit_rule, "203.0.113.9", 101));
        assert!(app.cron().get(RATE_LIMITERS_CLEANUP_JOB).is_some());
    }
}
