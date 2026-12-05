//! Record OAuth2 auth endpoints and the OAuth2 redirect relay.
//!
//! Mirrors PocketBase v0.42.3:
//!
//! * `apis/record_auth_with_oauth2.go` — `POST /api/collections/{collection}/auth-with-oauth2`
//! * `apis/record_auth_with_oauth2_redirect.go` — `GET|POST /api/oauth2-redirect`
//! * `core/record_auth_with_oauth2.go` — the `_externalAuths` relation and the
//!   create/update rules of the linked auth record.
//!
//! # Flow
//!
//! 1. The client calls [`crate::auth_api::methods`] (`/auth-methods`), picks a
//!    provider and opens `authURL + redirectURL`, appending the returned
//!    `state` (and, for PKCE providers, the `codeVerifier` is kept locally).
//! 2. The provider redirects the browser to `/api/oauth2-redirect` with
//!    `state`, `code` and optionally `error`. That handler relays the payload to
//!    the **realtime subscription client whose id equals `state`** (the
//!    PocketBase "All in one" flow), which is how `state` is validated, then
//!    redirects the browser to the dashboard success/failure page.
//! 3. The app calls `/auth-with-oauth2` with the `code`, `codeVerifier` and
//!    `redirectURL`. The token exchange and user-info fetch happen through the
//!    [`OAuth2Client`] trait (the production implementation is
//!    [`ReqwestOAuth2Client`]; tests inject a mock through the
//!    [`OAuth2ClientHandle`] request extension, so no test touches the public
//!    network).
//!
//! # Deliberate differences / unimplemented parts
//!
//! * **User-info mapping is generic, with explicit provider overrides.**
//!   PocketBase parses every provider's user-info response with a dedicated
//!   struct; Ferrobase normalizes a common set of keys (see [`map_user_info`])
//!   and maps the providers whose shape differs explicitly: Notion
//!   (`bot.owner.user`), Twitch (`data[0]`) and Microsoft (Graph `mail` only).
//!   GitHub/Bitbucket/Gitea/Gitee re-fetch the verified primary address from
//!   `/emails`; a transport/JSON failure there fails the login like Go's
//!   `FetchAuthUser`. OIDC's typed standard claims are validated before the
//!   generic mapper runs (see below), so a malformed claim fails the fetch
//!   instead of being coerced.
//! * **`id_token` claims are never trusted unverified.** OIDC validates the
//!   common claims (`aud`, `exp`/`nbf`/`iat` with the 5-minute leeway), the
//!   optional `issuers` allow-list and the signature via `jwksURL` or the
//!   issuer's discovery document; Apple validates its fixed issuer/JWKS
//!   signature; Microsoft's opt-in `idTokenEmailClaim` validates
//!   audience/azp/issuer(tenant)/signature. Any failure fails the login closed.
//!   When an OIDC provider has a `userInfoURL`, the id_token is ignored
//!   entirely (Go's `FetchRawUserInfo` branch).
//! * **Microsoft `idTokenEmailClaim` is hardened.** The selected claim replaces
//!   Graph's mutable `mail` only after the token is verified. Without the extra,
//!   only Graph `mail` is used — never an id_token claim. With the default
//!   `common` endpoints the issuer check is host-only (any Microsoft tenant),
//!   which is Go's multi-tenant behavior; set `issuers` (exact match) or a
//!   concrete GUID tenant in the auth/token URL to bind the token to that
//!   tenant.
//!   `azp`, when present, must equal the configured client id; a missing `kid`
//!   or a JWK without `alg` is rejected.
//! * **JWKS/discovery fetches are guarded and cached.** They reuse
//!   [`crate::avatar_download::safe_fetch_bytes`] (https required in release,
//!   private/link-local hosts rejected, redirects re-validated, 1 MiB cap) and
//!   cache the decoded document for 5 minutes to avoid a fetch per login.
//! * **Avatar file download.** When the mapped avatar field is a `file` field,
//!   the provider image is downloaded through
//!   [`crate::avatar_download::safe_file_from_url`] (10s / 10MiB, http(s) only,
//!   validated redirects) and stored in the field; a failed download is logged
//!   and the avatar field is omitted, exactly like PocketBase. Non-file mapped
//!   fields still receive the URL string.
//! * **Avatar mapping runs on record creation only**, matching PocketBase: the
//!   existing-record update path does not re-download or overwrite an avatar.
//! * **`state` is not a CSRF token in the auth endpoint**, exactly like
//!   PocketBase: it is bound to the realtime subscription client by the redirect
//!   relay. PKCE is forwarded as the `code_verifier` token-endpoint parameter.
//! * **MFA is enforced.** Like Go's `recordAuthResponse`, `auth-with-oauth2`
//!   runs `checkMFA` with `authMethod = oauth2` after the `authRule` check: the
//!   first factor answers `401 {"mfaId":"..."}` and the client must repeat the
//!   flow through a *different* enabled method (password/OTP) with that
//!   `mfaId`. OAuth2 itself can also complete an MFA session started by
//!   password/OTP.
//! * **OIDC claims are type-checked like Go's typed struct.** Go decodes
//!   `sub`, `name`, `preferred_username`, `picture` and `email` into typed
//!   strings, so a numeric/boolean/object value is a user-fetch error
//!   (`400 Failed to fetch OAuth2 user.`) rather than a stringified login.
//!   `email_verified` stays `any` (`cast.ToBool`), and the generic mapper keeps
//!   coercing provider-specific ids such as GitHub's integer `id`.
//! * **A missing provider id reaches the external-auth validation.** Go's
//!   typed providers return `Id: ""`; the transactional `_externalAuths` save
//!   then rejects the required `providerId` field with
//!   `{"data":{"providerId":{"code":"validation_required",...}},"message":"Failed to authenticate."}`
//!   and rolls the create back. Here the empty id flows to the same
//!   collection-schema validation, which runs before the non-transactional
//!   record write so nothing is persisted.
//! * **No transaction wrapper.** PocketBase runs the record upsert in a
//!   transaction; the sequential statements below are idempotent enough for a
//!   single-process SQLite deployment but are not atomic. The one exception is
//!   the required `providerId` validation above, which is checked before the
//!   record write so a failed external-auth save cannot leave a user behind.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::to_bytes;
use axum::extract::{Path, Request, State};
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ferrobase_auth::oauth2::{
    OAuth2Provider, OAuth2User, ProviderInfo, TokenResponse, build_provider_info, generate_state,
    parse_form_token_response,
};
use ferrobase_core::{App, RecordAuthRequestEvent, RecordAuthWithOAuth2RequestEvent};
use ferrobase_realtime::{
    CLIENT_IP_METADATA_KEY, OAUTH2_SUBSCRIPTION_IP_METADATA_KEY, OAUTH2_TOPIC,
};
use ferrobase_schema::{Collection, FieldType, OAuth2ProviderConfig, quote_identifier};
use serde_json::{Map, Value, json};

use crate::auth::AuthContext;
use crate::auth_api::{
    auth_collection, issue_token, missing_auth_collection, missing_auth_collection_context,
};
use crate::avatar_download::{
    DownloadedFile, METADATA_MAX_BYTES, SafeFileError, SafeFileOptions, safe_fetch_bytes,
    safe_file_from_url,
};
use crate::error::ApiError;
use crate::records::{
    REQUEST_CONTEXT_OAUTH2, RequestInfo, create_record_internal, generate_id, now_timestamp,
    query_one_by_id,
};

const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

const LOAD_ERROR: &str = "An error occurred while loading the submitted data.";
const OAUTH2_DISABLED: &str = "The collection is not configured to allow OAuth2 authentication.";
const FETCH_TOKEN_ERROR: &str = "Failed to fetch OAuth2 token.";
const FETCH_USER_ERROR: &str = "Failed to fetch OAuth2 user.";
const AUTH_ERROR: &str = "Failed to authenticate.";

/// Dashboard success page (`oauth2RedirectSuccessPath`).
const SUCCESS_REDIRECT: &str = "../_/#/auth/oauth2-redirect-success";
/// Dashboard failure page (`oauth2RedirectFailurePath`).
const FAILURE_REDIRECT: &str = "../_/#/auth/oauth2-redirect-failure";
/// Apple forwards the user's name only on the very first redirect.
const APPLE_NAME_TTL: Duration = Duration::from_secs(60);
/// PocketBase's `oauth2RedirectAppleNameStoreKeyPrefix`.
const APPLE_NAME_STORE_LIMIT: usize = 1000;

// ---------------------------------------------------------------------------
// /auth-methods oauth2 providers
// ---------------------------------------------------------------------------

/// Builds the `oauth2` object and the legacy `authProviders` array of the
/// `/auth-methods` response (`recordAuthMethods` in
/// `apis/record_auth_methods.go`).
pub(crate) fn auth_methods_oauth2(config: &ferrobase_schema::OAuth2Config) -> (Value, Vec<Value>) {
    if !config.enabled {
        return (json!({ "providers": [], "enabled": false }), Vec::new());
    }

    let mut providers: Vec<Value> = Vec::new();
    for provider_config in config.providers.iter().flatten() {
        let Ok(provider) = provider_from_config(provider_config) else {
            // PocketBase skips (and debug-logs) providers that fail to init.
            tracing::debug!(provider = %provider_config.name, "failed to init OAuth2 provider");
            continue;
        };

        let state = generate_state();
        match build_provider_info(&provider, &state, None) {
            Ok(mut info) => {
                info.logo = provider_logo(&provider_config.name);
                providers.push(provider_info_json(&info));
            }
            Err(error) => {
                // PocketBase's oauth2 config would emit a malformed URL for an
                // empty authURL; Ferrobase omits the provider instead.
                tracing::debug!(provider = %provider_config.name, %error, "invalid OAuth2 auth URL");
            }
        }
    }

    let legacy = providers
        .iter()
        .map(|provider| {
            let mut provider = provider.clone();
            if let Some(object) = provider.as_object_mut() {
                object.insert("logo".to_owned(), json!(""));
            }
            provider
        })
        .collect();

    (json!({ "providers": providers, "enabled": true }), legacy)
}

fn provider_info_json(info: &ProviderInfo) -> Value {
    serde_json::to_value(info).unwrap_or(Value::Null)
}

/// Embeds the provider logo bundled in `oauth2_providers.json` (the same assets
/// PocketBase ships) keyed by provider name.
fn provider_logo(name: &str) -> String {
    static LOGOS: OnceLock<HashMap<String, String>> = OnceLock::new();
    LOGOS
        .get_or_init(|| {
            let providers: Vec<Value> =
                serde_json::from_str(include_str!("oauth2_providers.json")).unwrap_or_default();
            providers
                .iter()
                .filter_map(|provider| {
                    Some((
                        provider.get("name")?.as_str()?.to_owned(),
                        provider.get("logo")?.as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .get(name)
        .cloned()
        .unwrap_or_default()
}

/// Materializes a provider from the collection configuration
/// (`OAuth2ProviderConfig.InitProvider`): the provider kind is resolved by name
/// through PocketBase's `auth.Providers` equivalent
/// ([`ferrobase_auth::providers::AuthProviders`]) with the built-in table as the
/// fallback, unknown names are rejected and empty override values are ignored.
fn provider_from_config(config: &OAuth2ProviderConfig) -> Result<OAuth2Provider, ()> {
    let mut provider = ferrobase_auth::providers::resolve(&config.name).ok_or(())?;
    // The config entry's name is authoritative (a runtime-registered factory
    // may return a template with a placeholder name).
    provider.name.clone_from(&config.name);

    if !config.client_id.is_empty() {
        provider.client_id.clone_from(&config.client_id);
    }
    if !config.client_secret.is_empty() {
        provider.client_secret.clone_from(&config.client_secret);
    }
    if !config.auth_url.is_empty() {
        provider.auth_url.clone_from(&config.auth_url);
    }
    if !config.token_url.is_empty() {
        provider.token_url.clone_from(&config.token_url);
    }
    if !config.user_info_url.is_empty() {
        provider.user_info_url.clone_from(&config.user_info_url);
    }
    if !config.display_name.is_empty() {
        provider.display_name.clone_from(&config.display_name);
    }
    if let Some(pkce) = config.pkce {
        provider.pkce = pkce;
    }
    if !config.extra.is_empty() {
        provider.extra = config.extra.clone();
    }
    // Go's `SetExtra` side effects (Microsoft's `openid` scope) must apply to
    // the auth flow, not just to `/auth-methods`.
    ferrobase_auth::oauth2::apply_provider_extra_scopes(&mut provider);

    Ok(provider)
}

// ---------------------------------------------------------------------------
// /api/oauth2-redirect
// ---------------------------------------------------------------------------

/// Payload relayed through the `@oauth2` realtime topic
/// (`apis.oauth2RedirectData`).
#[derive(Debug, serde::Serialize)]
struct RedirectData {
    state: String,
    code: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    error: String,
}

/// `GET|POST /api/oauth2-redirect`
pub(crate) async fn redirect(State(app): State<Arc<App>>, request: Request) -> Response {
    let method = request.method().clone();
    if method == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if method != Method::GET && method != Method::POST {
        return ApiError::not_found().into_response();
    }

    // Captured before the request body is consumed.
    let real_ip = crate::request_log::client_ip(&app, &request).unwrap_or_default();
    let Some((state, code, error, apple_user)) = redirect_params(request).await else {
        return failure_redirect(&method);
    };

    if state.is_empty() {
        tracing::warn!("missing OAuth2 state parameter");
        return failure_redirect(&method);
    }

    let broker = app.realtime_broker();
    let Ok(client) = broker.client_by_id(&state) else {
        tracing::warn!(client_id = %state, "missing or invalid OAuth2 subscription client");
        return failure_redirect(&method);
    };
    if client.is_discarded() || !client.has_subscription(OAUTH2_TOPIC) {
        tracing::warn!(client_id = %state, "missing or invalid OAuth2 subscription client");
        return failure_redirect(&method);
    }

    // XSRF mitigation: the IP that completed the authentication should match
    // the IP that opened the realtime connection/subscription.
    let connection_ip = client
        .metadata(CLIENT_IP_METADATA_KEY)
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default();
    let subscription_ip = client
        .metadata(OAUTH2_SUBSCRIPTION_IP_METADATA_KEY)
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default();
    // Unlike PocketBase (whose `RealIP` always returns the connection address)
    // an unknown redirect IP fails the cross-check instead of matching an empty
    // subscription IP.
    if !connection_ip.is_empty()
        && real_ip != connection_ip
        && (real_ip.is_empty() || real_ip != subscription_ip)
    {
        tracing::warn!(
            %connection_ip,
            %subscription_ip,
            redirect_client_ip = %real_ip,
            "OAuth2 redirect IP mismatch"
        );
        return failure_redirect(&method);
    }

    if !apple_user.is_empty()
        && error.is_empty()
        && !code.is_empty()
        && let Err(error) = store_apple_name(&code, &apple_user)
    {
        tracing::warn!(%error, "failed to parse Apple redirect user name");
    }

    let data = RedirectData {
        state: state.clone(),
        code: code.clone(),
        error: error.clone(),
    };
    match serde_json::to_value(&data) {
        Ok(payload) => match ferrobase_realtime::Message::oauth2(&payload) {
            Ok(message) => {
                // Fire-and-forget: the payload is appended to the client's
                // unbounded outbox, so a slow connection can neither block the
                // redirect response nor lose the payload while it is connected.
                if let Err(send_error) = broker.send_to(&state, message) {
                    tracing::warn!(%send_error, "failed to relay OAuth2 redirect data");
                }
            }
            Err(encode_error) => {
                tracing::warn!(%encode_error, "failed to encode OAuth2 redirect data");
                return failure_redirect(&method);
            }
        },
        Err(encode_error) => {
            tracing::warn!(%encode_error, "failed to encode OAuth2 redirect data");
            return failure_redirect(&method);
        }
    }

    client.unsubscribe([OAUTH2_TOPIC]);

    if !error.is_empty() || code.is_empty() {
        tracing::warn!(%error, client_id = %state, "failed OAuth2 redirect");
        return failure_redirect(&method);
    }

    success_redirect(&method)
}

/// Reads the redirect payload from the query string (GET) or the form/JSON body
/// (POST), matching Go's `BindBody` + query parsing.
async fn redirect_params(request: Request) -> Option<(String, String, String, String)> {
    let method = request.method().clone();
    let query = request.uri().query().unwrap_or_default().to_owned();

    if method == Method::GET {
        // PocketBase only reads the Apple `user` field from the (form_post)
        // body, never from the query string.
        let (state, code, error, _user) = parse_fields(query.as_bytes());
        return Some((state, code, error, String::new()));
    }

    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let body = to_bytes(request.into_body(), MAX_BODY_BYTES).await.ok()?;

    if body.is_empty() {
        return Some(Default::default());
    }

    if content_type.contains("application/x-www-form-urlencoded") {
        return Some(parse_fields(&body));
    }

    if content_type.contains("application/json") {
        let value: Value = serde_json::from_slice(&body).ok()?;
        let object = value.as_object()?;
        return Some((
            field_str(object, "state"),
            field_str(object, "code"),
            field_str(object, "error"),
            field_str(object, "user"),
        ));
    }

    // PocketBase's multipart/form-data support is only relevant for Apple's
    // `form_post` response, which uses urlencoded bodies.
    None
}

fn parse_fields(bytes: &[u8]) -> (String, String, String, String) {
    let mut state = String::new();
    let mut code = String::new();
    let mut error = String::new();
    let mut user = String::new();
    for (key, value) in url::form_urlencoded::parse(bytes) {
        match key.as_ref() {
            "state" => state = value.into_owned(),
            "code" => code = value.into_owned(),
            "error" => error = value.into_owned(),
            "user" => user = value.into_owned(),
            _ => {}
        }
    }
    (state, code, error, user)
}

fn field_str(object: &Map<String, Value>, key: &str) -> String {
    object
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// PocketBase uses `307 Temporary Redirect` for GET and `303 See Other` for the
/// other methods (`redirectStatusCode`).
fn redirect_status(method: &Method) -> StatusCode {
    if method == Method::GET {
        StatusCode::TEMPORARY_REDIRECT
    } else {
        StatusCode::SEE_OTHER
    }
}

fn success_redirect(method: &Method) -> Response {
    redirect_response(method, SUCCESS_REDIRECT)
}

fn failure_redirect(method: &Method) -> Response {
    redirect_response(method, FAILURE_REDIRECT)
}

fn redirect_response(method: &Method, location: &str) -> Response {
    Response::builder()
        .status(redirect_status(method))
        .header(header::LOCATION, location)
        .body(axum::body::Body::empty())
        .expect("static redirect response")
}

// ---------------------------------------------------------------------------
// Apple one-time name store
// ---------------------------------------------------------------------------

struct AppleName {
    name: String,
    stored_at: Instant,
}

fn apple_names() -> &'static Mutex<HashMap<String, AppleName>> {
    static STORE: OnceLock<Mutex<HashMap<String, AppleName>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Parses `{"name":{"firstName":"...","lastName":"..."}}` and stores it under
/// the authorization code for one minute (`parseAndStoreAppleRedirectName`).
fn store_apple_name(code: &str, serialized: &str) -> Result<(), String> {
    let key = format!("@redirect_name_{code}");
    if key.len() > APPLE_NAME_STORE_LIMIT {
        return Err("name key is too large".to_owned());
    }

    let parsed: Value = serde_json::from_str(serialized).map_err(|error| error.to_string())?;
    let full_name = format!(
        "{} {}",
        parsed
            .pointer("/name/firstName")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        parsed
            .pointer("/name/lastName")
            .and_then(Value::as_str)
            .unwrap_or_default()
    );
    let full_name: String = full_name.trim().chars().take(150).collect();
    if full_name.is_empty() {
        return Ok(());
    }

    let mut store = apple_names()
        .lock()
        .map_err(|_| "Apple name store is poisoned".to_owned())?;
    store.retain(|_, entry| entry.stored_at.elapsed() < APPLE_NAME_TTL);
    store.insert(
        key,
        AppleName {
            name: full_name,
            stored_at: Instant::now(),
        },
    );
    Ok(())
}

fn take_apple_name(code: &str) -> Option<String> {
    let key = format!("@redirect_name_{code}");
    let mut store = apple_names().lock().ok()?;
    let entry = store.remove(&key)?;
    (entry.stored_at.elapsed() < APPLE_NAME_TTL).then_some(entry.name)
}

// ---------------------------------------------------------------------------
// HTTP client abstraction
// ---------------------------------------------------------------------------

/// Boxed future used by the (object-safe) [`OAuth2Client`] trait.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Performs the two OAuth2 provider calls.
///
/// Production uses [`ReqwestOAuth2Client`]; embedders and tests can inject
/// another implementation through the [`OAuth2ClientHandle`] request extension
/// so no test touches the public network.
pub trait OAuth2Client: Send + Sync + 'static {
    /// Exchanges the authorization `code` for a token.
    fn exchange_token<'a>(
        &'a self,
        provider: &'a OAuth2Provider,
        code: &'a str,
        code_verifier: Option<&'a str>,
    ) -> BoxFuture<'a, Result<TokenResponse, String>>;

    /// Fetches and normalizes the provider user for `token`.
    fn fetch_user<'a>(
        &'a self,
        provider: &'a OAuth2Provider,
        token: &'a TokenResponse,
    ) -> BoxFuture<'a, Result<OAuth2User, String>>;
}

/// Request extension carrying the OAuth2 HTTP client.
///
/// Insert it with `request.extensions_mut().insert(handle)` to replace the
/// default [`ReqwestOAuth2Client`] (used by tests and embedders).
#[derive(Clone)]
pub struct OAuth2ClientHandle(pub(crate) Arc<dyn OAuth2Client>);

impl OAuth2ClientHandle {
    /// Wraps a client implementation.
    #[must_use]
    pub fn new(client: impl OAuth2Client) -> Self {
        Self(Arc::new(client))
    }

    /// The production client used when the request carries no extension.
    fn production() -> Self {
        Self(Arc::new(ReqwestOAuth2Client))
    }
}

impl OAuth2Client for OAuth2ClientHandle {
    fn exchange_token<'a>(
        &'a self,
        provider: &'a OAuth2Provider,
        code: &'a str,
        code_verifier: Option<&'a str>,
    ) -> BoxFuture<'a, Result<TokenResponse, String>> {
        self.0.exchange_token(provider, code, code_verifier)
    }

    fn fetch_user<'a>(
        &'a self,
        provider: &'a OAuth2Provider,
        token: &'a TokenResponse,
    ) -> BoxFuture<'a, Result<OAuth2User, String>> {
        self.0.fetch_user(provider, token)
    }
}

/// `reqwest`-backed implementation of [`OAuth2Client`].
pub(crate) struct ReqwestOAuth2Client;

impl ReqwestOAuth2Client {
    fn http() -> &'static reqwest::Client {
        static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
        CLIENT.get_or_init(|| {
            reqwest::Client::builder()
                // PocketBase wraps both calls in a 30s context timeout.
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new())
        })
    }
}

/// Response shape of a provider's account-email list endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmailListStyle {
    /// GitHub/Gitea: `[{email, verified, primary}]`.
    VerifiedPrimaryArray,
    /// Bitbucket: `{values: [{email, is_primary, is_confirmed}]}`.
    BitbucketValues,
    /// Gitee: `[{email, state, scope: [...]}]`.
    GiteeConfirmedPrimary,
}

/// Resolves the account-email endpoint for a provider whose user-info email
/// must not be trusted directly (finding F2).
fn email_endpoint(provider: &OAuth2Provider) -> Option<(String, EmailListStyle)> {
    let base = provider.user_info_url.trim_end_matches('/');
    Some(match provider.name.as_str() {
        "github" | "gitea" => (
            format!("{base}/emails"),
            EmailListStyle::VerifiedPrimaryArray,
        ),
        "bitbucket" => (format!("{base}/emails"), EmailListStyle::BitbucketValues),
        "gitee" => (
            "https://gitee.com/api/v5/emails".to_owned(),
            EmailListStyle::GiteeConfirmedPrimary,
        ),
        _ => return None,
    })
}

/// Fetches the verified **primary** account email.
///
/// Mirrors Go's `fetchVerifiedPrimaryEmail` / `fetchPrimaryEmail` helpers:
/// transport failures and malformed JSON are login errors (Go returns them to
/// `FetchAuthUser`), while the statuses Go explicitly treats as "insufficient
/// scope permissions" yield `None` (the email is optional). The exact ignored
/// statuses differ per provider and are reproduced below.
async fn fetch_verified_primary_email(
    client: &reqwest::Client,
    endpoint: &str,
    access_token: &str,
    style: EmailListStyle,
) -> Result<Option<String>, String> {
    let response = client
        .get(endpoint)
        .bearer_auth(access_token)
        .header(header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|error| error.to_string())?;

    let status = response.status().as_u16();
    let ignored = match style {
        // Bitbucket ignores *every* HTTP error ("the email field is optional").
        EmailListStyle::BitbucketValues => status >= 400,
        // GitHub/Gitea/Gitee only ignore the common insufficient-scope codes.
        EmailListStyle::VerifiedPrimaryArray | EmailListStyle::GiteeConfirmedPrimary => {
            matches!(status, 401 | 403 | 404)
        }
    };
    if ignored {
        return Ok(None);
    }

    let text = response.text().await.map_err(|error| error.to_string())?;
    let payload: Value = match serde_json::from_str(&text) {
        Ok(payload) => payload,
        // Gitee ignores the unmarshal error too: "Keep my email address
        // private" answers with an object instead of the email list.
        Err(_) if style == EmailListStyle::GiteeConfirmedPrimary => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };

    extract_primary_email(style, &payload)
}

/// Applies the per-provider `/emails` payload shape.
fn extract_primary_email(style: EmailListStyle, payload: &Value) -> Result<Option<String>, String> {
    match style {
        EmailListStyle::VerifiedPrimaryArray => {
            let Some(entries) = payload.as_array() else {
                // Go unmarshals into `[]struct`; an object/string is an error.
                return Err("invalid email list payload".to_owned());
            };
            Ok(entries
                .iter()
                .find(|email| {
                    email
                        .get("verified")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                        && email
                            .get("primary")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                })
                .and_then(|email| email.get("email"))
                .and_then(Value::as_str)
                .filter(|email| !email.is_empty())
                .map(str::to_owned))
        }
        EmailListStyle::BitbucketValues => {
            let Some(object) = payload.as_object() else {
                return Err("invalid email list payload".to_owned());
            };
            Ok(object
                .get("values")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|email| {
                    email
                        .get("is_confirmed")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                        && email
                            .get("is_primary")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                })
                .and_then(|email| email.get("email"))
                .and_then(Value::as_str)
                .filter(|email| !email.is_empty())
                .map(str::to_owned))
        }
        EmailListStyle::GiteeConfirmedPrimary => Ok(payload
            .as_array()
            .into_iter()
            .flatten()
            .find(|entry| {
                let confirmed = entry.get("state").and_then(Value::as_str) == Some("confirmed");
                let primary = entry
                    .get("scope")
                    .and_then(Value::as_array)
                    .is_some_and(|scopes| {
                        scopes.iter().any(|scope| scope.as_str() == Some("primary"))
                    });
                let email = entry
                    .get("email")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                confirmed && primary && looks_like_email(email)
            })
            .and_then(|entry| entry.get("email"))
            .and_then(Value::as_str)
            .map(str::to_owned)),
    }
}

impl OAuth2Client for ReqwestOAuth2Client {
    fn exchange_token<'a>(
        &'a self,
        provider: &'a OAuth2Provider,
        code: &'a str,
        code_verifier: Option<&'a str>,
    ) -> BoxFuture<'a, Result<TokenResponse, String>> {
        Box::pin(async move {
            if provider.token_url.is_empty() {
                return Err("missing OAuth2 token endpoint".to_owned());
            }

            let mut form: Vec<(&str, &str)> =
                vec![("grant_type", "authorization_code"), ("code", code)];
            // Go's `oauth2.Config.Exchange` only sends `redirect_uri` when the
            // authorize step received an explicit redirect URL.
            if !provider.redirect_url.is_empty() {
                form.push(("redirect_uri", provider.redirect_url.as_str()));
            }
            if provider.pkce
                && let Some(verifier) = code_verifier
            {
                form.push(("code_verifier", verifier));
            }

            // PocketBase uses `oauth2.Config.Exchange`, which authenticates the
            // client with HTTP Basic (Go's `AuthStyleAutoDetect` probes the
            // token endpoint and caches the result; both the Google and
            // non-stdlib paths end up sending Basic for confidential clients).
            // Sending the credentials in the form body breaks providers that
            // require Basic-only client authentication.
            let response = Self::http()
                .post(&provider.token_url)
                .header(header::ACCEPT, "application/json")
                .basic_auth(&provider.client_id, Some(&provider.client_secret))
                .form(&form)
                .send()
                .await
                .map_err(|error| error.to_string())?;
            let status = response.status();
            let body = response.text().await.map_err(|error| error.to_string())?;
            if !status.is_success() {
                return Err(format!("token endpoint returned {status}"));
            }

            let token = TokenResponse::from_json(&body)
                .or_else(|_| parse_form_token_response(&body))
                .map_err(|error| error.to_string())?;
            if token.access_token.is_empty() {
                // GitHub answers 200 with an `error` field for invalid codes.
                return Err("token endpoint returned an empty access token".to_owned());
            }
            Ok(token)
        })
    }

    fn fetch_user<'a>(
        &'a self,
        provider: &'a OAuth2Provider,
        token: &'a TokenResponse,
    ) -> BoxFuture<'a, Result<OAuth2User, String>> {
        Box::pin(async move {
            // Apple has no user-info endpoint: like Go, its identity is read
            // from a fully verified id_token (signature, `iss`, `aud`, `exp`).
            // OIDC only reads the id_token when no `userInfoURL` is configured;
            // when one is set, the id_token is ignored entirely (Go's
            // `FetchRawUserInfo` branch).
            let is_apple = provider.name == "apple";
            let oidc_from_id_token =
                is_oidc_provider(&provider.name) && provider.user_info_url.is_empty();
            let body = if is_apple {
                Value::Object(verify_apple_id_token(provider, token).await?)
            } else if oidc_from_id_token {
                Value::Object(verify_oidc_id_token(provider, token).await?)
            } else if provider.user_info_url.is_empty() {
                Value::Null
            } else {
                let mut request = Self::http()
                    .get(&provider.user_info_url)
                    .bearer_auth(&token.access_token)
                    .header(header::ACCEPT, "application/json");
                // Go's Notion/Twitch providers override `FetchRawUserInfo` to
                // send a mandatory version/client header.
                if provider.name == "notion" {
                    request = request.header("Notion-Version", "2022-06-28");
                } else if provider.name == "twitch" {
                    request = request.header("Client-Id", provider.client_id.as_str());
                }
                let response = request.send().await.map_err(|error| error.to_string())?;
                let status = response.status();
                let text = response.text().await.map_err(|error| error.to_string())?;
                if !status.is_success() {
                    return Err(format!("user info endpoint returned {status}"));
                }
                serde_json::from_str::<Value>(&text).map_err(|error| error.to_string())?
            };

            // Provider account-status gates (third-round F1). Go's per-provider
            // `FetchAuthUser` rejects disabled/suspended accounts before the
            // record is touched; without these checks a disabled provider
            // account can still log into (or be linked to) a Ferrobase account.
            validate_provider_account_status(provider, &body)?;
            // Go unmarshals these payloads into typed structs; a wrong JSON
            // type for a boolean trust flag is a fetch error (third-round F7),
            // not a truthy string/number.
            validate_typed_provider_flags(&provider.name, &body)?;
            // Go's OIDC struct types the standard claims as strings, so a
            // numeric `sub` (or name/picture/email) is a JSON type error and
            // ends the login as `Failed to fetch OAuth2 user.`; it must never
            // be stringified and used as the provider id.
            validate_typed_oidc_claims(&provider.name, &body)?;

            let mut user = map_user_info(&provider.name, &body, token);
            // GitHub/Bitbucket/Gitea always re-fetch the verified primary email
            // (the userinfo email is untrusted); Gitee only does so when its
            // public primary email is missing/invalid. Transport/JSON failures
            // are login errors, exactly like Go's `FetchAuthUser`.
            if let Some((endpoint, style)) = email_endpoint(provider) {
                match provider_email_trust(&provider.name) {
                    Some(EmailTrust::FetchedVerifiedPrimary) => {
                        user.email = fetch_verified_primary_email(
                            Self::http(),
                            &endpoint,
                            &token.access_token,
                            style,
                        )
                        .await?
                        .unwrap_or_default();
                    }
                    Some(EmailTrust::GiteePublic) if user.email.is_empty() => {
                        user.email = fetch_verified_primary_email(
                            Self::http(),
                            &endpoint,
                            &token.access_token,
                            style,
                        )
                        .await?
                        .unwrap_or_default();
                    }
                    _ => {}
                }
            }

            // Microsoft `idTokenEmailClaim` (H1): when the collection opts into
            // the hardened email source, the id_token is verified against the
            // provider's JWKS and the selected claim replaces the mutable Graph
            // `mail` value. An unverifiable token fails the login (fail closed);
            // it never silently falls back to Graph mail. Without the extra,
            // `map_user_info` only reads Graph's `mail` (third-round F4) and
            // never an id_token claim.
            if let Some(claim) = microsoft_email_claim(provider) {
                let claims = verify_microsoft_id_token(provider, token).await?;
                user.email = microsoft_claim_email(&claims, claim);
            }

            // A missing provider id is not a user-fetch failure: Go's typed
            // providers return `Id: ""` and the login continues to the
            // transactional `_externalAuths` save, whose required `providerId`
            // field then answers the validation envelope. Keep the empty id
            // here so that path stays reachable (Twitch/VK-style empty payloads
            // still fail above in `validate_provider_account_status`).
            Ok(user)
        })
    }
}

// ---------------------------------------------------------------------------
// User-info mapping (pure)
// ---------------------------------------------------------------------------

/// Normalizes a provider user-info response into PocketBase's `auth.AuthUser`.
///
/// The mapping is intentionally generic over the provider payload, with
/// explicit arms for the providers whose response shape differs. The caller is
/// responsible for supplying a body it trusts: for OIDC/Apple that is the
/// **verified** `id_token` claims, for Microsoft it is Graph (never the raw
/// `id_token` claims), and for every other provider it is the user-info
/// response. Nothing here decodes or trusts an unverified `id_token`.
#[must_use]
pub(crate) fn map_user_info(provider: &str, body: &Value, token: &TokenResponse) -> OAuth2User {
    let raw_user = body.as_object().cloned().unwrap_or_default();

    // Twitter (v2) wraps the profile in a `data` object; Kakao nests the
    // interesting fields under `kakao_account`.
    let nested = body
        .get("data")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let kakao = body
        .get("kakao_account")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let kakao_profile = kakao
        .get("profile")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    // Provider profiles are not uniformly flat: monday/linear/patreon nest the
    // profile under `data.*`, so expose those objects as additional sources.
    let data_me = body
        .pointer("/data/me")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let data_viewer = body
        .pointer("/data/viewer")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let data_attributes = body
        .pointer("/data/attributes")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let sources: Vec<&Map<String, Value>> = vec![
        &data_me,
        &data_viewer,
        &data_attributes,
        &nested,
        &kakao_profile,
        &kakao,
        &raw_user,
    ];

    let find = |keys: &[&str]| -> String {
        find_sourced(&sources, keys)
            .map(|(value, _source)| value)
            .unwrap_or_default()
    };

    let mut id = find(&[
        "id",
        "sub",
        "user_id",
        "userId",
        "account_id",
        "uuid",
        "openid",
    ]);
    let mut name = find(&[
        "name",
        "displayName",
        "display_name",
        "full_name",
        "nickname",
        "login",
        "username",
        "preferred_username",
    ]);
    let mut username = find(&[
        "login",
        "username",
        "screen_name",
        "nickname",
        "preferred_username",
        "user_name",
    ]);
    let mut avatar_url = find(&[
        "avatar_url",
        "avatarURL",
        "avatarUrl",
        "profile_image_url",
        "profile_picture_url",
        "pictureUrl",
        "avatar",
        "picture",
    ]);
    let (mut email, mut email_source) = match find_sourced(
        &sources,
        &["email", "emailAddress", "account_email", "mail"],
    ) {
        Some((value, source)) => (value, Some(source)),
        None => (String::new(), None),
    };

    // Providers with a documented nested profile shape (Go's per-provider
    // `FetchAuthUser` structs). The generic finder above would otherwise pick
    // the wrong field — Notion's top-level `id` is the *bot* id, not the
    // authenticated user — so these providers are mapped explicitly and never
    // fall back to the generic result.
    match provider {
        // `tools/auth/notion.go`: `/v1/users/me` returns a bot object; the
        // external account is `bot.owner.user`.
        "notion" => {
            id.clear();
            name.clear();
            username.clear();
            avatar_url.clear();
            email.clear();
            email_source = None;
            if let Some(owner_user) = body.pointer("/bot/owner/user").and_then(Value::as_object) {
                id = string_value(owner_user, &["id"]).unwrap_or_default();
                name = string_value(owner_user, &["name"]).unwrap_or_default();
                avatar_url = string_value(owner_user, &["avatar_url"]).unwrap_or_default();
                if let Some(person) = owner_user.get("person").and_then(Value::as_object) {
                    email = string_value(person, &["email"]).unwrap_or_default();
                    email_source = Some(person);
                }
            }
        }
        // `tools/auth/twitch.go`: Helix wraps the profile in a one-element
        // `data` array, and every mapped field is read from `data[0]`.
        "twitch" => {
            id.clear();
            name.clear();
            username.clear();
            avatar_url.clear();
            email.clear();
            email_source = None;
            if let Some(profile) = body.pointer("/data/0").and_then(Value::as_object) {
                id = string_value(profile, &["id"]).unwrap_or_default();
                name = string_value(profile, &["display_name"]).unwrap_or_default();
                username = string_value(profile, &["login"]).unwrap_or_default();
                avatar_url = string_value(profile, &["profile_image_url"]).unwrap_or_default();
                email = string_value(profile, &["email"]).unwrap_or_default();
                email_source = Some(profile);
            }
        }
        // `tools/auth/microsoft.go` reads only Graph's `id`, `displayName` and
        // `mail`. The id_token claims are **not** a source here: without the
        // opt-in `idTokenEmailClaim` extra a forged id_token email must never
        // win over Graph (third-round F4). With the extra, `fetch_user`
        // replaces the email using the verified claim.
        "microsoft" => {
            id = string_value(&raw_user, &["id"]).unwrap_or_default();
            name = string_value(&raw_user, &["displayName"]).unwrap_or_default();
            username.clear();
            avatar_url.clear();
            email = string_value(&raw_user, &["mail"]).unwrap_or_default();
            email_source = raw_user.get("mail").map(|_| &raw_user);
        }
        _ => {}
    }

    // Providers whose user-info payload names the email differently.
    if email.is_empty() {
        let alt_keys: &[&str] = match provider {
            // Box returns the account email as `login`.
            "box" => &["login"],
            // Yandex returns the primary address as `default_email`.
            "yandex" => &["default_email"],
            // X/Twitter returns the confirmed address as `confirmed_email`.
            "twitter" => &["confirmed_email"],
            _ => &[],
        };
        if let Some((value, source)) = find_sourced(&sources, alt_keys) {
            email = value;
            email_source = Some(source);
        }
    }
    // Provider email trust rules. PocketBase only takes the email from the
    // provider response when the provider explicitly reports it as verified (or
    // when the provider is known to only return the account's own address);
    // accepting an unverified email from an unknown provider is an
    // account-takeover vector (blocker AUTH-10 / finding F2), so the default
    // for providers without an explicit rule is **deny**. The reported flag is
    // read from the *same* source object as the address so a `verified` claim in
    // one part of the payload cannot vouch for an address in another
    // (third-round F6).
    let email = trusted_provider_email(provider, &email, email_source, body);

    // Facebook and a few other providers return the avatar as
    // `{"picture":{"data":{"url":"..."}}}`.
    if avatar_url.is_empty()
        && let Some(url) = body.pointer("/picture/data/url").and_then(Value::as_str)
    {
        avatar_url = url.to_owned();
    }

    OAuth2User {
        raw_user,
        id,
        name,
        username,
        avatar_url_legacy: avatar_url.clone(),
        avatar_url,
        access_token: token.access_token.clone(),
        refresh_token: token.refresh_token.clone().unwrap_or_default(),
        email,
        expiry: token_expiry(token),
    }
}

fn string_value(map: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        match map.get(*key) {
            Some(Value::String(value)) if !value.is_empty() => return Some(value.clone()),
            Some(Value::Number(value)) => return Some(value.to_string()),
            _ => {}
        }
    }
    None
}

/// Like [`string_value`] but also returns the source object the value came
/// from, so a trust flag can be required in the same object as the email
/// (third-round F6).
fn find_sourced<'a>(
    sources: &[&'a Map<String, Value>],
    keys: &[&str],
) -> Option<(String, &'a Map<String, Value>)> {
    for map in sources {
        for key in keys {
            if let Some(value) = string_value(map, &[*key]) {
                return Some((value, *map));
            }
        }
    }
    None
}

/// How a boolean trust flag in a provider payload must be interpreted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoolMode {
    /// `spf13/cast.ToBool` semantics, matching Go providers that decode the
    /// claim as `any` (OIDC, Apple, Microsoft's `xms_edov`).
    GoCast,
    /// Strict JSON `true`, matching Go providers that decode the field into a
    /// typed `bool` (a string/number is a fetch/unmarshal error there).
    Strict,
}

/// How a bundled provider's email may be trusted.
///
/// Every upstream provider is listed explicitly: there is deliberately **no
/// default-trust** arm. A provider missing from [`provider_email_trust`] (an
/// older/newer name, an extension, or garbage from a hand-crafted collection
/// config) yields an empty email, which fails record validation instead of
/// allowing an attacker to claim an existing local account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmailTrust {
    /// The provider reports the address as verified under one of these keys
    /// (`email_verified`, Discord's `verified`, ...). The flag must be in the
    /// same object as the address.
    VerifiedFlag(&'static [&'static str], BoolMode),
    /// Kakao requires both `is_email_valid` and `is_email_verified` next to the
    /// address.
    Kakao,
    /// GitLab only returns the address after the account was confirmed.
    GitLabConfirmed,
    /// Patreon's `data.attributes.is_email_verified`, next to the address.
    Patreon,
    /// The provider only returns the account's own address (documented by Go's
    /// provider implementation), so the value is trusted as-is.
    ProviderGuaranteed,
    /// The user-info email is ignored; the verified primary address must be
    /// fetched from the provider's `/emails` endpoint.
    FetchedVerifiedPrimary,
    /// Gitee returns the public primary email; it is trusted only when it is a
    /// syntactically valid address, otherwise the confirmed primary is fetched.
    GiteePublic,
}

/// Per-provider email trust policy.
///
/// Mirrors PocketBase v0.42.3 `tools/auth/*.go`. Keep this exhaustive: the
/// fallback is **deny** (finding F2).
fn provider_email_trust(provider: &str) -> Option<EmailTrust> {
    Some(match provider {
        // OIDC/Apple decode `email_verified` as `any` and use `cast.ToBool`.
        "oidc" | "oidc2" | "oidc3" | "apple" => {
            EmailTrust::VerifiedFlag(&["email_verified"], BoolMode::GoCast)
        }
        // These providers decode `email_verified` into a typed `bool`.
        "google" | "livechat" => EmailTrust::VerifiedFlag(&["email_verified"], BoolMode::Strict),
        // Discord returns a flat `email` + typed `verified` flag.
        "discord" => EmailTrust::VerifiedFlag(&["verified"], BoolMode::Strict),
        // monday.com: `data.me.is_verified` (typed bool).
        "monday" => EmailTrust::VerifiedFlag(&["is_verified"], BoolMode::Strict),
        // WakaTime: `data.is_email_confirmed` (typed bool).
        "wakatime" => EmailTrust::VerifiedFlag(&["is_email_confirmed"], BoolMode::Strict),
        "kakao" => EmailTrust::Kakao,
        "gitlab" => EmailTrust::GitLabConfirmed,
        "patreon" => EmailTrust::Patreon,
        // Go always re-fetches the verified primary address for these.
        "github" | "bitbucket" | "gitea" => EmailTrust::FetchedVerifiedPrimary,
        "gitee" => EmailTrust::GiteePublic,
        // Go trusts the provider payload as-is for these providers: the
        // endpoint only exposes the authenticated account's own address.
        "box" | "facebook" | "linear" | "mailcow" | "microsoft" | "notion" | "twitch"
        | "twitter" | "yandex" => EmailTrust::ProviderGuaranteed,
        // Providers whose PocketBase implementation never maps an email. A
        // userinfo `email` claim from them must not be trusted.
        "instagram2" | "lark" | "planningcenter" | "spotify" | "strava" | "trakt" | "vk" => {
            return None;
        }
        // Unknown provider: deny.
        _ => return None,
    })
}

/// Applies PocketBase's per-provider email trust rules to a mapped email.
///
/// Go's providers only copy the email into `AuthUser.Email` when the provider
/// reports it as verified (`email_verified`, Kakao's `is_email_valid` +
/// `is_email_verified`, GitLab's `confirmed_at`, ...). Trusting an unverified
/// userinfo email lets an attacker claim someone else's address and take over
/// the matching local account, so the email is dropped here and the
/// record-validation step then fails with the regular 400 (exactly like Go).
///
/// The verification flag is read from `email_source` — the exact object the
/// address came from — so `{"email": "victim", "data": {"verified": true}}` (or
/// a flag in the id_token) cannot vouch for an address in another object
/// (third-round F6).
fn trusted_provider_email(
    provider: &str,
    email: &str,
    email_source: Option<&Map<String, Value>>,
    _body: &Value,
) -> String {
    if email.is_empty() {
        return String::new();
    }
    let Some(source) = email_source else {
        return String::new();
    };
    let flag = |key: &str, mode: BoolMode| flag_value(source.get(key), mode);

    let trusted = match provider_email_trust(provider) {
        None => false,
        Some(EmailTrust::VerifiedFlag(keys, mode)) => keys.iter().any(|key| flag(key, mode)),
        Some(EmailTrust::Kakao) => {
            flag("is_email_valid", BoolMode::Strict) && flag("is_email_verified", BoolMode::Strict)
        }
        Some(EmailTrust::GitLabConfirmed) => source
            .get("confirmed_at")
            .and_then(Value::as_str)
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
            .is_some_and(|value| !is_go_zero_time(&value)),
        Some(EmailTrust::Patreon) => flag("is_email_verified", BoolMode::Strict),
        Some(EmailTrust::ProviderGuaranteed) => true,
        // The userinfo value is discarded; `fetch_user` replaces it with the
        // verified primary address from the provider's `/emails` endpoint.
        Some(EmailTrust::FetchedVerifiedPrimary) => false,
        Some(EmailTrust::GiteePublic) => looks_like_email(email),
    };

    if trusted {
        email.to_owned()
    } else {
        String::new()
    }
}

/// Go's `time.Time.IsZero`: January 1, year 1, 00:00:00 UTC. `time.Parse`
/// returns such a value for `0001-01-01T00:00:00Z`, and GitLab treats it as
/// "not confirmed" (third-round F8).
fn is_go_zero_time(value: &chrono::DateTime<chrono::FixedOffset>) -> bool {
    use chrono::{Datelike, Timelike};
    let utc = value.naive_utc();
    utc.year() == 1
        && utc.month() == 1
        && utc.day() == 1
        && utc.hour() == 0
        && utc.minute() == 0
        && utc.second() == 0
        && utc.nanosecond() == 0
}

/// Gitee's public-email check: Go validates the value with `is.EmailFormat`
/// (`govalidator.IsEmail`) before trusting it, otherwise it fetches `/emails`.
///
/// Delegating to the shared validator keeps this byte-compatible with Go:
/// consecutive dots (`a@b..c`), embedded commas (`a,b@c.d`) and every other
/// malformed address are rejected instead of only hosting a whitespace check.
fn looks_like_email(value: &str) -> bool {
    ferrobase_core::settings_validate::is_email(value)
}

/// Interprets a provider trust flag according to its Go decoding mode.
fn flag_value(value: Option<&Value>, mode: BoolMode) -> bool {
    match mode {
        BoolMode::Strict => matches!(value, Some(Value::Bool(true))),
        BoolMode::GoCast => truthy(value),
    }
}

/// `spf13/cast.ToBool` for JSON values.
///
/// Go's `ToBool` only understands boolean and numeric scalars plus its string
/// spellings; slices and maps are not truthy (they fall through to `false`).
/// Treating a non-empty array/object as `true` would let an unverified payload
/// such as `{"email_verified": [0]}` pass the provider email trust gate.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(value)) => {
            matches!(value.as_str(), "1" | "t" | "T" | "TRUE" | "true" | "True")
        }
        _ => false,
    }
}

/// Decodes the payload segment of a compact JWS without verifying it.
///
/// Only used by the validators below to inspect claims before the signature
/// check; nothing derived from this helper is trusted on its own.
fn decode_jwt_payload(token: &str) -> Option<Map<String, Value>> {
    let payload = token.split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice::<Value>(&decoded)
        .ok()?
        .as_object()
        .cloned()
}

// ---------------------------------------------------------------------------
// id_token validation (OIDC, Apple, Microsoft `idTokenEmailClaim`)
// ---------------------------------------------------------------------------

/// Go's `extraIdTokenEmailClaim` key of the Microsoft provider extra map.
const MICROSOFT_ID_TOKEN_EMAIL_CLAIM: &str = "idTokenEmailClaim";
/// Go's default `idTokenLeeway` (`tools/auth/oidc.go`): 5 minutes.
const ID_TOKEN_LEEWAY_SECS: u64 = 300;
/// Microsoft Entra issuer hosts (v2 and v1 tokens).
const MICROSOFT_ISSUER_HOSTS: &[&str] = &[
    "login.microsoftonline.com",
    "login.windows.net",
    "sts.windows.net",
];
/// Apple's fixed issuer and JWKS (Go's `tools/auth/apple.go`).
const APPLE_ISSUER: &str = "https://appleid.apple.com";
const APPLE_JWKS_URL: &str = "https://appleid.apple.com/auth/keys";
/// How long a fetched JWKS/discovery document is reused (finding F5).
const OIDC_METADATA_CACHE_TTL: Duration = Duration::from_secs(300);
/// Bound on cached metadata documents (one document per IdP endpoint).
const OIDC_METADATA_CACHE_LIMIT: usize = 64;

/// Microsoft email extraction modes (Go's `extraIdTokenEmailClaim` switch).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MicrosoftEmailClaim {
    /// `verified_primary_email`, falling back to `email` when `xms_edov` is set.
    AnyVerified,
    /// Only the `verified_primary_email` claim.
    VerifiedPrimaryEmail,
    /// `email` only when `xms_edov` is truthy.
    EmailAndXmsEdov,
    /// The raw `email` claim.
    Email,
}

fn is_oidc_provider(name: &str) -> bool {
    matches!(name, "oidc" | "oidc2" | "oidc3")
}

/// Reads Microsoft's `idTokenEmailClaim` extra value.
///
/// Returns `None` for an unset or unknown value: Go's `switch` then falls
/// through to its `default` arm, which reads Graph's mutable `mail` field
/// (`tools/auth/microsoft.go`).
fn microsoft_email_claim(provider: &OAuth2Provider) -> Option<MicrosoftEmailClaim> {
    if provider.name != "microsoft" {
        return None;
    }
    match provider
        .extra
        .get(MICROSOFT_ID_TOKEN_EMAIL_CLAIM)?
        .as_str()?
    {
        "any_verified" => Some(MicrosoftEmailClaim::AnyVerified),
        "verified_primary_email" => Some(MicrosoftEmailClaim::VerifiedPrimaryEmail),
        "email_and_xms_edov" => Some(MicrosoftEmailClaim::EmailAndXmsEdov),
        "email" => Some(MicrosoftEmailClaim::Email),
        _ => None,
    }
}

/// Applies the selected Microsoft claim to the verified id_token claims.
///
/// Go uses plain `claims[key].(string)` type assertions, so only string values
/// are accepted (`xms_edov` is additionally passed through `cast.ToBool`).
fn microsoft_claim_email(claims: &Map<String, Value>, claim: MicrosoftEmailClaim) -> String {
    let string_claim = |key: &str| {
        claims
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };

    match claim {
        MicrosoftEmailClaim::AnyVerified => {
            let primary = string_claim("verified_primary_email");
            if primary.is_empty() {
                if truthy(claims.get("xms_edov")) {
                    string_claim("email")
                } else {
                    String::new()
                }
            } else {
                primary
            }
        }
        MicrosoftEmailClaim::VerifiedPrimaryEmail => string_claim("verified_primary_email"),
        MicrosoftEmailClaim::EmailAndXmsEdov => {
            if truthy(claims.get("xms_edov")) {
                string_claim("email")
            } else {
                String::new()
            }
        }
        MicrosoftEmailClaim::Email => string_claim("email"),
    }
}

/// Reads a Go `cast.ToStringSlice`-style extra value (string or array).
fn extra_string_list(provider: &OAuth2Provider, key: &str) -> Vec<String> {
    match provider.extra.get(key) {
        Some(Value::String(value)) if !value.is_empty() => vec![value.clone()],
        Some(Value::Array(values)) => values
            .iter()
            .filter_map(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// Cached OIDC metadata document (JWKS or discovery).
#[derive(Debug, Clone)]
struct CachedOidcMetadata {
    fetched: Instant,
    value: Value,
}

fn oidc_metadata_cache() -> &'static Mutex<HashMap<String, CachedOidcMetadata>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CachedOidcMetadata>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cached_metadata(url: &str) -> Option<Value> {
    let mut cache = oidc_metadata_cache().lock().ok()?;
    let entry = cache.get(url)?;
    if entry.fetched.elapsed() > OIDC_METADATA_CACHE_TTL {
        cache.remove(url);
        return None;
    }
    Some(entry.value.clone())
}

fn cache_metadata(url: &str, value: &Value) {
    let Ok(mut cache) = oidc_metadata_cache().lock() else {
        return;
    };
    if cache.len() >= OIDC_METADATA_CACHE_LIMIT
        && !cache.contains_key(url)
        && let Some(oldest) = cache
            .iter()
            .min_by_key(|(_url, entry)| entry.fetched)
            .map(|(url, _entry)| url.clone())
    {
        cache.remove(&oldest);
    }
    cache.insert(
        url.to_owned(),
        CachedOidcMetadata {
            fetched: Instant::now(),
            value: value.clone(),
        },
    );
}

fn url_is_loopback(raw: &str) -> bool {
    let Ok(url) = url::Url::parse(raw) else {
        return false;
    };
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(domain)) => {
            domain.eq_ignore_ascii_case("localhost") || domain.ends_with(".localhost")
        }
        None => false,
    }
}

/// Options for a JWKS/discovery fetch (finding F5).
///
/// Production requires `https` and rejects private/link-local hosts. Debug/test
/// builds additionally allow a loopback mock IdP over plain `http` so the auth
/// flow can be tested without network access; a release build never gets that
/// allowance.
fn oidc_metadata_options(url: &str) -> SafeFileOptions {
    let mut options = SafeFileOptions {
        max_bytes: METADATA_MAX_BYTES,
        require_https: true,
        ..SafeFileOptions::default()
    };
    if cfg!(debug_assertions) && url_is_loopback(url) {
        options.allow_private_hosts = true;
    }
    options
}

/// Fetches an OIDC metadata document with the shared SSRF guard and caches it
/// for [`OIDC_METADATA_CACHE_TTL`].
async fn fetch_oidc_json(url: &str) -> Result<Value, String> {
    if let Some(value) = cached_metadata(url) {
        return Ok(value);
    }
    let options = oidc_metadata_options(url);
    let bytes = safe_fetch_bytes(url, &options)
        .await
        .map_err(|error| format!("OIDC metadata request failed: {error}"))?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid OIDC metadata document: {error}"))?;
    cache_metadata(url, &value);
    Ok(value)
}

/// Fetches and decodes a JWKS document's `keys` array.
async fn fetch_jwks(url: &str) -> Result<Vec<Value>, String> {
    let document = fetch_oidc_json(url).await?;
    document
        .get("keys")
        .and_then(Value::as_array)
        .filter(|keys| !keys.is_empty())
        .cloned()
        .ok_or_else(|| "JWKS document has no keys".to_owned())
}

fn discovery_url(provider: &OAuth2Provider, issuer: &str) -> Result<String, String> {
    let url = url::Url::parse(issuer).map_err(|error| format!("invalid issuer: {error}"))?;
    if provider.name == "microsoft" && url.host_str() == Some("sts.windows.net") {
        // v1 issuers do not host a discovery document; the v2 metadata for the
        // same tenant validates both v1 and v2 signing keys.
        let tenant = url
            .path_segments()
            .and_then(|mut segments| segments.find(|segment| !segment.is_empty()))
            .unwrap_or("common");
        return Ok(format!(
            "https://login.microsoftonline.com/{tenant}/v2.0/.well-known/openid-configuration"
        ));
    }
    Ok(format!(
        "{}/.well-known/openid-configuration",
        issuer.trim_end_matches('/')
    ))
}

/// Resolves the JWKS endpoint: an explicit `jwksURL` extra wins, otherwise the
/// issuer's OIDC discovery document is used.
async fn resolve_jwks_url(
    provider: &OAuth2Provider,
    issuer: Option<&str>,
    extra_key: &str,
) -> Result<String, String> {
    if let Some(url) = provider
        .extra
        .get(extra_key)
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
    {
        return Ok(url.to_owned());
    }
    let issuer = issuer.ok_or_else(|| {
        "id_token signature cannot be verified: no jwksURL or issuer for discovery".to_owned()
    })?;
    let discovery = discovery_url(provider, issuer)?;
    let document = fetch_oidc_json(&discovery).await?;
    document
        .get("jwks_uri")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "OIDC discovery document has no jwks_uri".to_owned())
}

fn ensure_allowed_id_token_algorithm(algorithm: jsonwebtoken::Algorithm) -> Result<(), String> {
    use jsonwebtoken::Algorithm;
    if matches!(
        algorithm,
        Algorithm::RS256
            | Algorithm::RS384
            | Algorithm::RS512
            | Algorithm::ES256
            | Algorithm::ES384
            | Algorithm::PS256
            | Algorithm::PS384
            | Algorithm::PS512
            | Algorithm::EdDSA
    ) {
        Ok(())
    } else {
        Err(format!("unsupported id_token algorithm: {algorithm:?}"))
    }
}

fn decode_id_token_unverified(
    id_token: &str,
) -> Result<(jsonwebtoken::Header, Map<String, Value>), String> {
    let header = jsonwebtoken::decode_header(id_token)
        .map_err(|error| format!("invalid id_token header: {error}"))?;
    ensure_allowed_id_token_algorithm(header.alg)?;
    let claims =
        decode_jwt_payload(id_token).ok_or_else(|| "invalid id_token payload".to_owned())?;
    Ok((header, claims))
}

fn validate_id_token_audience(claims: &Map<String, Value>, client_id: &str) -> Result<(), String> {
    if client_id.is_empty() {
        return Err("OAuth2 provider clientId is required to validate the id_token".to_owned());
    }
    let audience_ok = match claims.get("aud") {
        Some(Value::String(audience)) => audience == client_id,
        Some(Value::Array(audiences)) => audiences
            .iter()
            .any(|audience| audience.as_str() == Some(client_id)),
        _ => false,
    };
    if !audience_ok {
        return Err("id_token audience does not match the OAuth2 client id".to_owned());
    }
    Ok(())
}

fn validate_id_token_times(
    claims: &Map<String, Value>,
    require_expiration: bool,
) -> Result<(), String> {
    let now = ferrobase_auth::now_unix();
    let leeway = i64::try_from(ID_TOKEN_LEEWAY_SECS).unwrap_or(0);
    let timestamp = |key: &str| claims.get(key).and_then(Value::as_i64);

    match timestamp("exp") {
        Some(expires) if expires.saturating_add(leeway) >= now => {}
        Some(_) => return Err("id_token has expired".to_owned()),
        None if require_expiration => return Err("id_token is missing exp".to_owned()),
        None => {}
    }
    if let Some(issued_at) = timestamp("iat")
        && issued_at > now.saturating_add(leeway)
    {
        return Err("id_token was issued in the future".to_owned());
    }
    if let Some(not_before) = timestamp("nbf")
        && not_before > now.saturating_add(leeway)
    {
        return Err("id_token is not valid yet".to_owned());
    }
    Ok(())
}

fn validate_id_token_issuer(
    claims: &Map<String, Value>,
    allowed: &[String],
) -> Result<String, String> {
    let issuer = claims
        .get("iss")
        .and_then(Value::as_str)
        .filter(|issuer| !issuer.is_empty())
        .ok_or_else(|| "id_token is missing iss".to_owned())?;
    if !allowed.iter().any(|expected| expected == issuer) {
        return Err(format!("id_token issuer is not trusted: {issuer}"));
    }
    Ok(issuer.to_owned())
}

fn microsoft_issuer_host_ok(issuer: &str) -> bool {
    url::Url::parse(issuer).is_ok_and(|url| {
        url.scheme() == "https"
            && url
                .host_str()
                .is_some_and(|host| MICROSOFT_ISSUER_HOSTS.contains(&host))
    })
}

fn is_guid(value: &str) -> bool {
    value.len() == 36
        && value.char_indices().all(|(index, ch)| match index {
            8 | 13 | 18 | 23 => ch == '-',
            _ => ch.is_ascii_hexdigit(),
        })
}

/// Tenant configured in the provider's auth/token URL, when it is concrete
/// (i.e. not Entra's `common`/`organizations`/`consumers` multi-tenant slots).
fn microsoft_configured_tenant(provider: &OAuth2Provider) -> Option<String> {
    for raw in [&provider.token_url, &provider.auth_url] {
        let Ok(url) = url::Url::parse(raw) else {
            continue;
        };
        if !microsoft_issuer_host_ok(&format!("https://{}", url.host_str().unwrap_or_default())) {
            continue;
        }
        let Some(segment) = url
            .path_segments()
            .into_iter()
            .flatten()
            .find(|segment| !segment.is_empty())
        else {
            continue;
        };
        if matches!(
            segment,
            "common" | "organizations" | "consumers" | "oauth2" | "v1.0" | "v2.0"
        ) {
            continue;
        }
        return Some(segment.to_owned());
    }
    None
}

/// Validates the Microsoft issuer and (where it can be derived) the tenant.
///
/// With the default `common` endpoints the issuer claim legitimately names the
/// user's tenant, so a host-only check is the strongest thing that can be
/// enforced without configuration — the same multi-tenant behavior Go has.
/// Setting `issuers` (exact match) or a concrete GUID tenant in the
/// auth/token URL binds the token to that tenant (`tid` claim or issuer path).
fn validate_microsoft_issuer(
    provider: &OAuth2Provider,
    claims: &Map<String, Value>,
) -> Result<String, String> {
    let issuer = claims
        .get("iss")
        .and_then(Value::as_str)
        .filter(|issuer| !issuer.is_empty())
        .ok_or_else(|| "id_token is missing iss".to_owned())?;

    let configured = extra_string_list(provider, "issuers");
    if !configured.is_empty() {
        if !configured.iter().any(|expected| expected == issuer) {
            return Err(format!("id_token issuer is not trusted: {issuer}"));
        }
    } else if !microsoft_issuer_host_ok(issuer) {
        return Err(format!("id_token issuer is not trusted: {issuer}"));
    }

    if let Some(expected) = microsoft_configured_tenant(provider)
        && is_guid(&expected)
    {
        let tid_ok = claims.get("tid").and_then(Value::as_str) == Some(expected.as_str());
        let issuer_tenant = url::Url::parse(issuer).ok().and_then(|url| {
            url.path_segments()
                .and_then(|mut segments| segments.find(|segment| !segment.is_empty()))
                .map(str::to_owned)
        });
        if !tid_ok && issuer_tenant.as_deref() != Some(expected.as_str()) {
            return Err(format!(
                "id_token tenant is not trusted: expected {expected}"
            ));
        }
    }

    Ok(issuer.to_owned())
}

fn validate_id_token_azp(claims: &Map<String, Value>, client_id: &str) -> Result<(), String> {
    if let Some(azp) = claims.get("azp")
        && azp.as_str() != Some(client_id)
    {
        return Err("id_token azp does not match the OAuth2 client id".to_owned());
    }
    Ok(())
}

/// Verifies a compact JWS signature against a JWKS.
///
/// Both `kid` and the JWK `alg` are mandatory (Go's
/// `internal/jwk.ValidateTokenSignature` / `Fetch`).
async fn verify_id_token_signature(
    id_token: &str,
    header: &jsonwebtoken::Header,
    jwks_url: &str,
) -> Result<(), String> {
    let keys = fetch_jwks(jwks_url).await?;
    let kid = header
        .kid
        .as_deref()
        .filter(|kid| !kid.is_empty())
        .ok_or_else(|| "id_token is missing the kid header".to_owned())?;
    let algorithm = header.alg;
    let algorithm_name = format!("{algorithm:?}");

    let mut matched = false;
    let mut signing_error = None;
    for jwk in keys.iter().filter(|jwk| {
        jwk.get("kid").and_then(Value::as_str) == Some(kid)
            && jwk.get("alg").and_then(Value::as_str) == Some(algorithm_name.as_str())
            && jwk
                .get("use")
                .and_then(Value::as_str)
                .is_none_or(|usage| usage == "sig")
    }) {
        matched = true;
        let Ok(key) = decoding_key_from_jwk(jwk) else {
            continue;
        };
        let mut validation = jsonwebtoken::Validation::new(algorithm);
        validation.leeway = 0;
        validation.validate_aud = false;
        validation.validate_exp = false;
        validation.validate_nbf = false;
        validation.required_spec_claims.clear();
        match jsonwebtoken::decode::<Map<String, Value>>(id_token, &key, &validation) {
            Ok(_) => return Ok(()),
            Err(error) => signing_error = Some(error),
        }
    }

    Err(match signing_error {
        Some(error) => format!("id_token signature validation failed: {error}"),
        None if matched => "id_token signature validation failed: invalid signing key".to_owned(),
        None => "id_token signature validation failed: no matching JWKS key (kid + alg required)"
            .to_owned(),
    })
}

/// Validates an OIDC id_token (Go `tools/auth/oidc.go`).
///
/// Common claims (`aud`, `exp`/`nbf`/`iat` with the 5-minute leeway), the
/// optional `issuers` allow-list and the signature (explicit `jwksURL` or the
/// issuer's discovery document) are all required to pass; any failure makes the
/// login fail closed. No id_token claim is trusted before this check.
async fn verify_oidc_id_token(
    provider: &OAuth2Provider,
    token: &TokenResponse,
) -> Result<Map<String, Value>, String> {
    let id_token = token
        .id_token
        .as_deref()
        .filter(|id_token| !id_token.is_empty())
        .ok_or_else(|| "empty or invalid id_token".to_owned())?;
    let (header, claims) = decode_id_token_unverified(id_token)?;
    validate_id_token_audience(&claims, &provider.client_id)?;
    validate_id_token_times(&claims, false)?;

    let configured_issuers = extra_string_list(provider, "issuers");
    if !configured_issuers.is_empty() {
        validate_id_token_issuer(&claims, &configured_issuers)?;
    }
    let issuer = claims.get("iss").and_then(Value::as_str);
    let jwks_url = resolve_jwks_url(provider, issuer, "jwksURL").await?;
    verify_id_token_signature(id_token, &header, &jwks_url).await?;

    Ok(claims)
}

/// Validates Apple's id_token. Apple has no user-info endpoint, so like Go the
/// signature (Apple's fixed JWKS), `iss`, `aud` and `exp` are always verified
/// before any claim is used (`tools/auth/apple.go`).
async fn verify_apple_id_token(
    provider: &OAuth2Provider,
    token: &TokenResponse,
) -> Result<Map<String, Value>, String> {
    let id_token = token
        .id_token
        .as_deref()
        .filter(|id_token| !id_token.is_empty())
        .ok_or_else(|| "empty id_token".to_owned())?;
    let (header, claims) = decode_id_token_unverified(id_token)?;
    validate_id_token_audience(&claims, &provider.client_id)?;
    validate_id_token_times(&claims, true)?;
    let _issuer = claims
        .get("iss")
        .and_then(Value::as_str)
        .filter(|issuer| *issuer == APPLE_ISSUER)
        .ok_or_else(|| "id_token issuer is not trusted: expected Apple".to_owned())?;
    // Apple's fixed JWKS; an explicit `jwksURL` extra is accepted for tests and
    // self-hosted deployments (Apple itself does not expose an override).
    let jwks_url = provider
        .extra
        .get("jwksURL")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .unwrap_or(APPLE_JWKS_URL);
    verify_id_token_signature(id_token, &header, jwks_url).await?;
    Ok(claims)
}

/// Verifies a Microsoft id_token and returns its claims.
///
/// This path is opt-in (`idTokenEmailClaim`). Go parses the token unverified;
/// Ferrobase rejects a token it cannot verify (bad signature, wrong
/// audience/issuer/tenant, missing `kid`/JWK `alg`, expired) and never silently
/// downgrades to Graph mail.
async fn verify_microsoft_id_token(
    provider: &OAuth2Provider,
    token: &TokenResponse,
) -> Result<Map<String, Value>, String> {
    let id_token = token
        .id_token
        .as_deref()
        .filter(|id_token| !id_token.is_empty())
        .ok_or_else(|| "microsoft id_token is required by idTokenEmailClaim".to_owned())?;
    let (header, claims) = decode_id_token_unverified(id_token)?;
    validate_id_token_audience(&claims, &provider.client_id)?;
    validate_id_token_times(&claims, true)?;
    validate_id_token_azp(&claims, &provider.client_id)?;
    let issuer = validate_microsoft_issuer(provider, &claims)?;
    let jwks_url = resolve_jwks_url(provider, Some(&issuer), "jwksURL").await?;
    verify_id_token_signature(id_token, &header, &jwks_url).await?;
    Ok(claims)
}

/// Builds a `jsonwebtoken` verification key from a JWK (RSA, EC or Ed25519).
fn decoding_key_from_jwk(jwk: &Value) -> Result<jsonwebtoken::DecodingKey, String> {
    let field = |name: &str| {
        jwk.get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("JWK is missing {name}"))
    };
    match jwk.get("kty").and_then(Value::as_str) {
        Some("RSA") => jsonwebtoken::DecodingKey::from_rsa_components(field("n")?, field("e")?)
            .map_err(|error| format!("invalid RSA JWK: {error}")),
        Some("EC") => jsonwebtoken::DecodingKey::from_ec_components(field("x")?, field("y")?)
            .map_err(|error| format!("invalid EC JWK: {error}")),
        Some("OKP") => {
            if jwk.get("crv").and_then(Value::as_str) != Some("Ed25519") {
                return Err("unsupported OKP curve (must be Ed25519)".to_owned());
            }
            jsonwebtoken::DecodingKey::from_ed_components(field("x")?)
                .map_err(|error| format!("invalid Ed25519 JWK: {error}"))
        }
        other => Err(format!("unsupported JWK key type: {other:?}")),
    }
}

/// Provider account-status gates (third-round F1).
///
/// Go's `FetchAuthUser` implementations reject disabled/suspended accounts
/// inside the provider (before the record upsert). Without the same gates a
/// disabled provider account can still authenticate and be linked to a local
/// Ferrobase account. The checks and field types mirror `tools/auth/*.go`
/// exactly (string status, typed bool, integer `active`).
fn validate_provider_account_status(provider: &OAuth2Provider, body: &Value) -> Result<(), String> {
    match provider.name.as_str() {
        // tools/auth/box.go
        "box" => {
            let status = body
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if status != "active" {
                return Err(format!(
                    "Box user account is not active (status: {status:?})"
                ));
            }
        }
        // tools/auth/gitea.go
        "gitea" => {
            if body.get("active").and_then(Value::as_bool) != Some(true) {
                return Err("user account is not active".to_owned());
            }
        }
        // tools/auth/linear.go
        "linear" => {
            if body.pointer("/data/viewer/active").and_then(Value::as_bool) != Some(true) {
                return Err("the Linear user account is not active".to_owned());
            }
        }
        // tools/auth/mailcow.go
        "mailcow" => {
            if body.get("active").and_then(Value::as_i64) != Some(1) {
                return Err("the mailcow user is not active".to_owned());
            }
        }
        // tools/auth/monday.go
        "monday" => {
            if body.pointer("/data/me/enabled").and_then(Value::as_bool) != Some(true) {
                return Err("the monday.com user account is not enabled".to_owned());
            }
        }
        // tools/auth/planningcenter.go
        "planningcenter" => {
            if body
                .pointer("/data/attributes/status")
                .and_then(Value::as_str)
                != Some("active")
            {
                return Err("the user is not active".to_owned());
            }
        }
        // tools/auth/bitbucket.go
        "bitbucket" => {
            if body.get("account_status").and_then(Value::as_str) != Some("active") {
                return Err("the Bitbucket user is not active".to_owned());
            }
        }
        // tools/auth/twitch.go
        "twitch"
            if !body
                .get("data")
                .and_then(Value::as_array)
                .is_some_and(|data| !data.is_empty()) =>
        {
            return Err("failed to fetch AuthUser data".to_owned());
        }
        _ => {}
    }
    Ok(())
}

/// Rejects a wrong JSON type for provider fields Go decodes into a typed
/// `bool` (third-round F7).
///
/// Go's `json.Unmarshal` into a `bool` field errors for `"true"`/`1`, and
/// `FetchAuthUser` then fails the login. Accepting those values through
/// `cast.ToBool` would turn a malformed/untrusted payload into a trusted
/// `verified` flag. Missing fields stay valid (Go's zero value).
fn validate_typed_provider_flags(provider: &str, body: &Value) -> Result<(), String> {
    let strict_bool = |value: Option<&Value>, field: &str| -> Result<(), String> {
        match value {
            None | Some(Value::Bool(_)) => Ok(()),
            Some(_) => Err(format!("{field} must be a boolean")),
        }
    };

    match provider {
        "google" | "livechat" => strict_bool(body.get("email_verified"), "email_verified")?,
        "discord" => strict_bool(body.get("verified"), "verified")?,
        "gitea" => strict_bool(body.get("active"), "active")?,
        "linear" => strict_bool(body.pointer("/data/viewer/active"), "active")?,
        "monday" => {
            strict_bool(body.pointer("/data/me/enabled"), "enabled")?;
            strict_bool(body.pointer("/data/me/is_verified"), "is_verified")?;
        }
        "wakatime" => strict_bool(
            body.pointer("/data/is_email_confirmed"),
            "is_email_confirmed",
        )?,
        "patreon" => strict_bool(
            body.pointer("/data/attributes/is_email_verified"),
            "is_email_verified",
        )?,
        "kakao" => {
            strict_bool(
                body.pointer("/kakao_account/is_email_valid"),
                "is_email_valid",
            )?;
            strict_bool(
                body.pointer("/kakao_account/is_email_verified"),
                "is_email_verified",
            )?;
        }
        _ => {}
    }
    Ok(())
}

/// Rejects a non-string value for an OIDC standard claim Go decodes into a
/// typed `string` (`tools/auth/oidc.go`).
///
/// Go's `FetchAuthUser` unmarshals the user-info (or verified id_token) JSON a
/// second time into a struct whose `sub`, `name`, `preferred_username`,
/// `picture` and `email` fields are `string`, so a numeric/boolean/object value
/// is a JSON type error and the endpoint answers `Failed to fetch OAuth2 user.`
/// Ferrobase's shared mapper would otherwise stringify a numeric `sub` and log
/// the account in. Only `email_verified` is `any` in Go (read through
/// `cast.ToBool`), so it is deliberately not checked here. Missing and `null`
/// claims keep Go's zero value and stay valid.
fn validate_typed_oidc_claims(provider: &str, body: &Value) -> Result<(), String> {
    if !is_oidc_provider(provider) {
        return Ok(());
    }
    for field in ["sub", "name", "preferred_username", "picture", "email"] {
        match body.get(field) {
            None | Some(Value::Null) | Some(Value::String(_)) => {}
            Some(_) => return Err(format!("OIDC claim {field} must be a string")),
        }
    }
    Ok(())
}

fn token_expiry(token: &TokenResponse) -> Option<String> {
    let expires_in = token.expires_in?;
    if expires_in <= 0 {
        return None;
    }
    let expires_at = chrono::DateTime::<chrono::Utc>::from_timestamp(
        ferrobase_auth::now_unix().saturating_add(expires_in),
        0,
    )?;
    Some(expires_at.format("%Y-%m-%d %H:%M:%S%.3fZ").to_string())
}

// ---------------------------------------------------------------------------
// POST /auth-with-oauth2
// ---------------------------------------------------------------------------

/// `POST /api/collections/{collection}/auth-with-oauth2`
pub(crate) async fn with_oauth2(
    State(app): State<Arc<App>>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::POST {
        // Go registers only `POST /auth-with-oauth2`. An unmatched GET/HEAD
        // therefore falls through to the last-registered `GET /{path...}`
        // static route, which answers the file-not-found envelope (or the SPA
        // index when `--indexFallback` is on); other methods keep the generic
        // 404. Reproduce that dispatch instead of returning the generic
        // envelope for every non-POST method.
        return match *request.method() {
            Method::GET | Method::HEAD => {
                crate::public_static::dispatch(app.as_ref(), request).await
            }
            _ => ApiError::not_found().into_response(),
        };
    }

    let Some(collection) = auth_collection(&app, &name) else {
        return missing_auth_collection_context(&app, &name);
    };
    let Ok(options) = collection.options.as_auth() else {
        return missing_auth_collection();
    };
    if !options.oauth2.enabled {
        return ApiError::forbidden(OAUTH2_DISABLED).into_response();
    }

    let fallback_record_id = request
        .extensions()
        .get::<AuthContext>()
        .filter(|auth| auth.record.collection_id == collection.id)
        .map(|auth| auth.record.id.clone());
    let expand_spec = query_param(&request, "expand");
    // Go's internal OAuth2 record request reuses the OAuth2 HTTP request's
    // method, headers, query and auth state with the `oauth2` request context.
    let request_info = RequestInfo::from_http(&request, REQUEST_CONTEXT_OAUTH2);
    let internal_auth = request.extensions().get::<AuthContext>().cloned();
    let client = request
        .extensions()
        .get::<OAuth2ClientHandle>()
        .cloned()
        .unwrap_or_else(OAuth2ClientHandle::production);
    // Tests (and embedders) can shrink the avatar download limits; production
    // uses PocketBase's 10s / 10MiB / no-private-hosts defaults.
    let avatar_options = request
        .extensions()
        .get::<SafeFileOptions>()
        .cloned()
        .unwrap_or_default();
    let client_ip = crate::request_log::client_ip(&app, &request).unwrap_or_default();
    let user_agent = request
        .headers()
        .get(axum::http::header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    // Go's `checkMFA` reads `mfaId` from the query string first and only then
    // from the JSON body; capture the query string before the request body is
    // consumed below.
    let query_mfa_id = query_param(&request, "mfaId");

    let Some(body_object) = crate::request_body::read_object(request).await else {
        return ApiError::bad_request(LOAD_ERROR).into_response();
    };
    // Go's `RequestInfo` exposes the OAuth2 request body to rule macros.
    let request_info = request_info.with_body(body_object.clone());

    let provider_name = body_object
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let code = body_object
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let code_verifier = body_object
        .get("codeVerifier")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mut redirect_url = body_object
        .get("redirectURL")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if redirect_url.is_empty() {
        // Deprecated `redirectUrl` alias (removed upstream after v0.22).
        let legacy = body_object
            .get("redirectUrl")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !legacy.is_empty() {
            tracing::warn!("redirectUrl body param is deprecated, use redirectURL instead");
            redirect_url = legacy.to_owned();
        }
    }
    let create_data = match body_object.get("createData") {
        Some(Value::Object(object)) => object.clone(),
        Some(Value::Null) | None => Map::new(),
        Some(_) => return ApiError::bad_request(LOAD_ERROR).into_response(),
    };

    // Form validation (Go `recordOAuth2LoginForm.validate`).
    let mut data = Map::new();
    if provider_name.is_empty() {
        data.insert(
            "provider".to_owned(),
            validation_item("validation_required", "Cannot be blank."),
        );
    } else if provider_name.len() > 100 {
        data.insert(
            "provider".to_owned(),
            json!({
                "code": "validation_length_out_of_range",
                "message": "The length must be between 0 and 100.",
                "params": {"min": 0, "max": 100},
            }),
        );
    } else if !has_provider(&options.oauth2.providers, &provider_name) {
        data.insert(
            "provider".to_owned(),
            json!({
                "code": "validation_invalid_provider",
                "message": format!(
                    "Provider with name {provider_name} is missing or is not enabled."
                ),
                "params": {"name": provider_name},
            }),
        );
    }
    if code.is_empty() {
        data.insert(
            "code".to_owned(),
            validation_item("validation_required", "Cannot be blank."),
        );
    }
    if !data.is_empty() {
        return ApiError::new(StatusCode::BAD_REQUEST, LOAD_ERROR, Value::Object(data))
            .into_response();
    }

    // Provider init (the validation above guarantees the config exists).
    let Some(provider_config) = options
        .oauth2
        .providers
        .iter()
        .flatten()
        .find(|config| config.name == provider_name)
    else {
        return ApiError::internal("Missing or invalid provider config.").into_response();
    };
    let Ok(mut provider) = provider_from_config(provider_config) else {
        return ApiError::internal(format!("Failed to init provider {provider_name}"))
            .into_response();
    };
    provider.redirect_url = redirect_url;

    let exchange_verifier =
        (provider.pkce && !code_verifier.is_empty()).then_some(code_verifier.as_str());
    let token = match client
        .exchange_token(&provider, &code, exchange_verifier)
        .await
    {
        Ok(token) => token,
        Err(error) => {
            tracing::warn!(%error, provider = %provider_name, "OAuth2 token fetch failed");
            return ApiError::bad_request(FETCH_TOKEN_ERROR).into_response();
        }
    };
    let mut user = match client.fetch_user(&provider, &token).await {
        Ok(user) => user,
        Err(error) => {
            tracing::warn!(%error, provider = %provider_name, "OAuth2 user fetch failed");
            return ApiError::bad_request(FETCH_USER_ERROR).into_response();
        }
    };

    // Apple returns the display name only on the first redirect.
    if provider_name == "apple" && user.name.is_empty() {
        if let Some(name) = take_apple_name(&code) {
            user.name = name;
        } else {
            tracing::debug!("missing or already removed Apple user's name");
        }
    }

    let related = match find_external_auth(&app, &collection, &provider_name, &user.id).await {
        Ok(related) => related,
        Err(error) => return error.into_response(),
    };

    let mut related = related;
    let mut record_id = if let Some(record_ref) = related.as_deref() {
        record_ref.to_owned()
    } else if let Some(fallback) = fallback_record_id.as_deref() {
        fallback.to_owned()
    } else if user.email.is_empty() {
        String::new()
    } else {
        match find_auth_record_by_email(&app, &collection, &user.email).await {
            Ok(found) => found.unwrap_or_default(),
            Err(error) => return error.into_response(),
        }
    };

    // Go saves the `_externalAuths` relation through the regular record model
    // (`txApp.Save`) inside the auth transaction. Its `providerId` field is
    // required by the `_externalAuths` schema, so a provider that returns no
    // user id fails that save with the schema's validation envelope
    // (`data.providerId`) and rolls back any record created in the same
    // transaction. Validate the row up front (Ferrobase's record write is not
    // part of one transaction) so the same envelope is returned and nothing is
    // persisted.
    if related.is_none()
        && let Some(external) = app.collection(ferrobase_auth::COLLECTION_NAME_EXTERNAL_AUTHS)
        && let Err(error) = validate_external_auth_provider_id(&external, &user.id)
    {
        return error.into_response();
    }

    // PocketBase fires `OnRecordAuthWithOAuth2Request` after the provider user
    // info was fetched and the existing record resolved, and before its
    // `oauth2Submit` creates/updates the record and inserts the external-auth
    // link. `is_new_record` is the pre-hook `Record == nil` value; a handler may
    // replace it (response `meta.isNew`) and `record` (switch create -> update).
    //
    // The create/update, the link, the token and the response are the chain's
    // default: a handler that returns without `next()` persists nothing and
    // answers `200 OK` with an empty body.
    let hook_is_new = record_id.is_empty();
    let oauth2_hook = &app.hooks().on_record_auth_with_oauth2_request;
    let hook_record = crate::auth_hooks::load_for_hook(
        &app,
        oauth2_hook,
        &collection,
        (!record_id.is_empty()).then_some(record_id.as_str()),
    )
    .await;
    // `meta` starts as the provider user info (PocketBase's
    // `RecordAuthWithOAuth2RequestEvent.Meta`); the response meta is only
    // replaced when a handler changes it.
    let provider_meta = serde_json::to_value(&user).unwrap_or_else(|_| json!({}));
    let default_provider_meta = provider_meta.clone();
    let default_app = Arc::clone(&app);
    let default_collection = Arc::clone(&collection);
    let default_provider_name = provider_name.clone();
    let default_internal_auth = internal_auth.clone();
    let default_request_info = request_info.clone();
    let default_body_object = body_object.clone();
    let default_query_mfa_id = query_mfa_id.clone();
    let default_client_ip = client_ip.clone();
    let default_user_agent = user_agent.clone();
    let default_expand_spec = expand_spec.clone();
    let response = crate::auth_hooks::trigger(
        &app,
        oauth2_hook,
        &collection,
        || {
            RecordAuthWithOAuth2RequestEvent::new(
                (*collection).clone(),
                crate::auth_hooks::actor_from_auth(internal_auth.as_ref()),
                crate::auth_hooks::request_context(internal_auth.as_ref(), Some(&request_info)),
            )
            .with_record(hook_record)
            .with_oauth2(provider_name.clone(), hook_is_new)
            .with_meta(provider_meta)
            .with_request(crate::auth_hooks::hook_request(Some(&request_info)))
        },
        move |event| {
            let app = Arc::clone(&default_app);
            let collection = Arc::clone(&default_collection);
            let provider_name = default_provider_name.clone();
            let internal_auth = default_internal_auth.clone();
            let request_info = default_request_info.clone();
            let body_object = default_body_object.clone();
            let query_mfa_id = default_query_mfa_id.clone();
            let client_ip = default_client_ip.clone();
            let user_agent = default_user_agent.clone();
            let expand_spec = default_expand_spec.clone();
            Box::pin(async move {
                let meta_is_new = event.is_new_record;
                // Only a meta the handler actually changed replaces the
                // computed `{...user, isNew, expiry}` response meta.
                let hook_meta = (event.meta != default_provider_meta).then(|| event.meta.clone());
                if let Some(record) = event.record.as_ref()
                    && !record.id().is_empty()
                    && record.id() != record_id
                {
                    // A handler-supplied record skips the create/update split of
                    // PocketBase's `oauth2Submit` and reuses the row instead.
                    record_id = record.id().to_owned();
                }

                if record_id.is_empty() {
                    match create_oauth2_record(
                        &app,
                        &collection,
                        &create_data,
                        &user,
                        &avatar_options,
                        internal_auth.as_ref(),
                        &request_info,
                    )
                    .await
                    {
                        Ok(id) => {
                            record_id = id;
                        }
                        Err(error) => return Ok(error.into_response()),
                    }
                } else if let Err(error) = update_oauth2_record(
                    &app,
                    &collection,
                    &record_id,
                    &mut related,
                    fallback_record_id.as_deref(),
                    &user,
                )
                .await
                {
                    return Ok(error.into_response());
                }

                if related.is_none()
                    && let Err(error) = insert_external_auth(
                        &app,
                        &collection,
                        &record_id,
                        &provider_name,
                        &user.id,
                    )
                    .await
                {
                    return Ok(error.into_response());
                }

                // Go's `recordAuthResponse` enforces the collection `authRule`
                // for OAuth2 logins as well (before the MFA step).
                if let Err(error) = crate::auth_api::ensure_auth_rule(
                    &app,
                    &collection,
                    &record_id,
                    internal_auth.as_ref(),
                    Some(&request_info),
                )
                .await
                {
                    return Ok(error.into_response());
                }

                // PocketBase's `recordAuthResponse` signs the token, computes
                // the OAuth2 `meta` and fires `OnRecordAuthRequest` before its
                // MFA decision, so all three are prepared here (the token is
                // only returned after MFA passes).
                let token = match issue_token(&app, &collection, &record_id).await {
                    Ok(token) => token,
                    Err(error) => return Ok(error.into_response()),
                };
                let mut record = match load_record(&app, &collection, &record_id).await {
                    Ok(record) => record,
                    Err(error) => return Ok(error.into_response()),
                };
                let mut meta = serde_json::to_value(&user).unwrap_or_else(|_| json!({}));
                if let Some(object) = meta.as_object_mut() {
                    object.insert("isNew".to_owned(), json!(meta_is_new));
                    // Go's `auth.AuthUser.Expiry` is a `types.DateTime` that
                    // always marshals, and its zero value is an empty string. A
                    // provider token response without `expires_in` therefore
                    // still yields `"expiry": ""` in the meta envelope; keep that
                    // key present instead of dropping it (the auth meta is part
                    // of the response contract).
                    object
                        .entry("expiry".to_owned())
                        .or_insert_with(|| json!(""));
                }
                if let Some(hook_meta) = hook_meta {
                    meta = hook_meta;
                }

                let auth_request_hook = &app.hooks().on_record_auth_request;
                let auth_hook_app = Arc::clone(&app);
                let auth_hook_collection = Arc::clone(&collection);
                let auth_hook_record = crate::auth_hooks::record_from_map(&collection, &record);
                let auth_hook_internal_auth = internal_auth.clone();
                let auth_hook_request_info = request_info.clone();
                let auth_hook_body_object = body_object.clone();
                let auth_hook_query_mfa_id = query_mfa_id.clone();
                let auth_hook_client_ip = client_ip.clone();
                let auth_hook_user_agent = user_agent.clone();
                let auth_hook_expand_spec = expand_spec.clone();
                let auth_hook_token = token.clone();
                let auth_hook_meta = meta.clone();
                let auth_hook_record_id = record_id.clone();
                crate::auth_hooks::trigger(
                    &app,
                    auth_request_hook,
                    &collection,
                    || {
                        RecordAuthRequestEvent::new(
                            (*collection).clone(),
                            crate::auth_hooks::actor_from_auth(internal_auth.as_ref()),
                            crate::auth_hooks::request_context(
                                internal_auth.as_ref(),
                                Some(&request_info),
                            ),
                        )
                        .with_record(auth_hook_record)
                        .with_token(token)
                        .with_meta(meta.clone())
                        .with_request(crate::auth_hooks::hook_request(Some(&request_info)))
                    },
                    move |event| {
                        let app = Arc::clone(&auth_hook_app);
                        let collection = Arc::clone(&auth_hook_collection);
                        let internal_auth = auth_hook_internal_auth.clone();
                        let request_info = auth_hook_request_info.clone();
                        let body_object = auth_hook_body_object.clone();
                        let query_mfa_id = auth_hook_query_mfa_id.clone();
                        let client_ip = auth_hook_client_ip.clone();
                        let user_agent = auth_hook_user_agent.clone();
                        let expand_spec = auth_hook_expand_spec.clone();
                        let record_id = auth_hook_record_id.clone();
                        Box::pin(async move {
                            let token = event.token.clone().unwrap_or(auth_hook_token);
                            let mut meta = auth_hook_meta;
                            if !event.meta.is_null() {
                                meta = event.meta.clone();
                            }

                            // MFA: Go's `recordAuthResponse` runs the same
                            // `checkMFA` state machine for OAuth2
                            // (`authMethod = oauth2`). The first factor creates
                            // an `_mfas` session and answers `401 {"mfaId"}`;
                            // the second factor must use a different method, and
                            // reusing OAuth2 is rejected. This runs after the
                            // auth hooks and before the login alert is tracked.
                            let mfa_id = match crate::mfa_api::resolve_mfa_id(
                                query_mfa_id.clone(),
                                &body_object,
                            ) {
                                Ok(mfa_id) => mfa_id,
                                Err(error) => return Ok(error.into_response()),
                            };
                            match crate::mfa_api::check_mfa(
                                &app,
                                &collection,
                                &record_id,
                                ferrobase_auth::mfa::MFA_METHOD_OAUTH2,
                                mfa_id.as_deref(),
                                internal_auth.as_ref(),
                                // Go's `checkMFA` reads `e.RequestInfo()`: the
                                // `oauth2` context and the request
                                // body/headers/query must be visible to the MFA
                                // rule.
                                Some(&request_info),
                            )
                            .await
                            {
                                Ok(Some(mfa_id)) => {
                                    // PocketBase writes the MFA response eagerly
                                    // and aborts the auth response, so the body
                                    // contains *only* the `mfaId` field.
                                    return Ok((
                                        StatusCode::UNAUTHORIZED,
                                        Json(json!({ "mfaId": mfa_id })),
                                    )
                                        .into_response());
                                }
                                Ok(None) => {}
                                Err(error) => return Ok(error.into_response()),
                            }

                            // Login alert for OAuth2 auth
                            // (`authMethod = oauth2` in Go).
                            if let Err(error) = crate::auth_origins::track_auth_alert(
                                &app,
                                &collection,
                                &record_id,
                                &client_ip,
                                &user_agent,
                            )
                            .await
                            {
                                tracing::warn!(%error, "failed to track auth origin");
                            }

                            if let Some(spec) = expand_spec.as_deref() {
                                // Go's `recordAuthResponse` expands with the
                                // just-authenticated record as
                                // `requestInfo.Auth`, so the target view rules
                                // see that user.
                                let auth = crate::auth::AuthContext {
                                    record: crate::auth::AuthRecord {
                                        id: record_id.clone(),
                                        collection_id: collection.id.clone(),
                                        collection_name: collection.name.clone(),
                                    },
                                    token: token.clone(),
                                };
                                crate::records::expand_record(
                                    &app,
                                    &collection,
                                    &mut record,
                                    spec,
                                    Some(&auth),
                                    None,
                                )
                                .await;
                            }

                            // The just-authenticated record is its own owner:
                            // its email is always visible and hidden fields are
                            // exported only to superusers
                            // (`recordAuthResponse`).
                            let record = crate::record_visibility::visible_record_for_owner(
                                &collection,
                                &record,
                                collection.name == "_superusers",
                            );

                            Ok(axum::Json(json!({
                                "meta": meta,
                                "record": Value::Object(record),
                                "token": token,
                            }))
                            .into_response())
                        })
                    },
                )
                .await
            })
        },
    )
    .await;
    match response {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

fn validation_item(code: &str, message: &str) -> Value {
    json!({ "code": code, "message": message })
}

fn has_provider(providers: &Option<Vec<OAuth2ProviderConfig>>, name: &str) -> bool {
    providers
        .iter()
        .flatten()
        .any(|provider| provider.name == name)
}

fn query_param(request: &Request, name: &str) -> Option<String> {
    request.uri().query()?.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then(|| value.to_owned())
    })
}

// ---------------------------------------------------------------------------
// Record upsert
// ---------------------------------------------------------------------------

async fn find_external_auth(
    app: &App,
    collection: &Collection,
    provider: &str,
    provider_id: &str,
) -> Result<Option<String>, ApiError> {
    let collection_id = collection.id.clone();
    let provider = provider.to_owned();
    let provider_id = provider_id.to_owned();
    app.db()
        .with_conn_retry(move |conn| {
            conn.query_row(
                "SELECT recordRef FROM _externalAuths
                 WHERE collectionRef = ?1 AND provider = ?2 AND providerId = ?3
                 LIMIT 1",
                rusqlite::params![collection_id, provider, provider_id],
                |row| row.get::<_, String>(0),
            )
            .map(Some)
            .or_else(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })
        })
        .await
        .map_err(|error| {
            tracing::warn!(%error, "failed OAuth2 relation check");
            ApiError::internal("Failed OAuth2 relation check.")
        })
}

/// Result of the lookup part of the record upsert.
async fn find_auth_record_by_email(
    app: &App,
    collection: &Collection,
    email: &str,
) -> Result<Option<String>, ApiError> {
    let table = quote_identifier(&collection.name);
    let sql = format!("SELECT id FROM {table} WHERE email = ?1 LIMIT 1");
    let email = email.to_owned();
    app.db()
        .with_conn_retry(move |conn| {
            conn.query_row(&sql, rusqlite::params![email], |row| {
                row.get::<_, String>(0)
            })
            .map(Some)
            .or_else(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })
        })
        .await
        .map_err(|error| {
            tracing::warn!(%error, "failed OAuth2 auth record check");
            ApiError::internal("Failed OAuth2 auth record check.")
        })
}

/// A provider avatar that was downloaded and written to the files storage.
///
/// Kept so the file can be removed when the follow-up record create fails
/// (PocketBase runs both steps in a transaction; Ferrobase cleans up manually).
struct SavedAvatar {
    record_id: String,
    filename: String,
}

async fn create_oauth2_record(
    app: &App,
    collection: &Collection,
    create_data: &Map<String, Value>,
    user: &OAuth2User,
    avatar_options: &SafeFileOptions,
    auth: Option<&AuthContext>,
    request_info: &RequestInfo,
) -> Result<String, ApiError> {
    // Extra check so that a superuser record can never be created through OAuth2.
    if collection.name == "_superusers" {
        return Err(ApiError::bad_request(AUTH_ERROR));
    }

    let fields = collection
        .options
        .as_auth()
        .map_err(|_| ApiError::bad_request(AUTH_ERROR))?
        .oauth2
        .mapped_fields
        .clone();

    let mut payload = create_data.clone();
    // PocketBase's internal OAuth2 create request sets a random password (and
    // its confirmation) when none is submitted (`RequestInfoContextOAuth2` in
    // `record_crud.go`), which also satisfies the required password fields.
    if collection.collection_type == ferrobase_schema::CollectionType::Auth
        && !payload.contains_key("password")
    {
        let password = ferrobase_auth::random::random_string(30);
        payload.insert("password".to_owned(), json!(password));
        payload.insert("passwordConfirm".to_owned(), json!(password));
    }

    let has_email = payload
        .get("email")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty());
    if !has_email {
        payload.insert("email".to_owned(), json!(user.email));
    }

    if !fields.id.is_empty() && !payload.contains_key(&fields.id) {
        payload.insert(fields.id.clone(), json!(user.id));
    }
    if !fields.name.is_empty() && !payload.contains_key(&fields.name) {
        payload.insert(fields.name.clone(), json!(user.name));
    }
    if !fields.username.is_empty()
        && !payload.contains_key(&fields.username)
        && !user.username.is_empty()
        && can_assign_username(app, collection, &fields.username, &user.username).await
    {
        payload.insert(fields.username.clone(), json!(user.username));
    }
    let mut saved_avatar: Option<SavedAvatar> = None;
    if !fields.avatar_url.is_empty()
        && !payload.contains_key(&fields.avatar_url)
        && !user.avatar_url.is_empty()
    {
        match collection.field(&fields.avatar_url) {
            // PocketBase downloads the provider image when the mapped field is
            // a `file` field (see `record_auth_with_oauth2.go`). A failed
            // download must never fail the authentication.
            Some(field) if field.field_type == FieldType::File => {
                match store_avatar_file(
                    app,
                    collection,
                    &mut payload,
                    field,
                    &user.avatar_url,
                    avatar_options,
                )
                .await
                {
                    Ok(saved) => saved_avatar = Some(saved),
                    Err(error) => tracing::warn!(
                        %error,
                        url = %user.avatar_url,
                        "Failed to retrieve OAuth2 avatar"
                    ),
                }
            }
            Some(_) => {
                payload.insert(fields.avatar_url.clone(), json!(user.avatar_url));
            }
            None => {}
        }
    }

    let record =
        match create_record_internal(app, collection, payload, auth, Some(request_info)).await {
            Ok(record) => record,
            Err(error) => {
                if let Some(saved) = saved_avatar.as_ref() {
                    cleanup_saved_avatar(app, collection, saved).await;
                }
                return Err(error);
            }
        };
    let record_id = record
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    // Mark the record as verified while the OAuth2 email matches.
    let record_email = record
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let verified = record
        .get("verified")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if record_email == user.email && !verified {
        let mut patch = Map::new();
        patch.insert("verified".to_owned(), json!(true));
        crate::records::update_record_internal(app, collection, &record_id, patch).await?;
    }

    Ok(record_id)
}

/// Downloads the provider avatar and stores it in the record's `file` field.
///
/// This mirrors PocketBase's `MappedFields.AvatarURL` block:
///
/// - the payload field keeps an explicit submitted value (checked by the
///   caller before reaching this function);
/// - the file name is `path.Base(url)` normalized by the storage layer, so the
///   extension is taken from the URL or detected from the image bytes;
/// - the field's `maxSize`/`mimeTypes` are enforced; a rejected image is a
///   warning (and the avatar field is omitted), never an auth failure;
/// - the record id is generated up front when the payload has none, matching
///   `create_record_internal`, so the file lands in
///   `storage/<collectionId>/<recordId>/`.
async fn store_avatar_file(
    app: &App,
    collection: &Collection,
    payload: &mut Map<String, Value>,
    field: &ferrobase_schema::Field,
    url: &str,
    options: &SafeFileOptions,
) -> Result<SavedAvatar, AvatarStoreError> {
    let record_id = match payload.get("id").and_then(Value::as_str) {
        Some(id) => id.to_owned(),
        None => {
            let id = generate_id(collection);
            payload.insert("id".to_owned(), json!(id));
            id
        }
    };

    let downloaded: DownloadedFile = safe_file_from_url(url, options).await?;

    let file_options = field
        .as_file()
        .map_err(|_| AvatarStoreError::InvalidField)?;
    let max_size = if file_options.max_size > 0 {
        file_options.max_size
    } else {
        ferrobase_files::DEFAULT_MAX_FILE_SIZE
    };
    let save_options = ferrobase_files::SaveOptions {
        max_size: Some(max_size),
        allowed_mime_types: file_options.mime_types.clone().unwrap_or_default(),
    };

    let storage = app.async_storage().map_err(|error| {
        AvatarStoreError::Storage(ferrobase_files::StorageError::Backend(error.to_string()))
    })?;
    let stored = storage
        .save(
            collection.id.clone(),
            record_id.clone(),
            ferrobase_files::Upload::new(downloaded.bytes, downloaded.original_name)
                .with_content_type(downloaded.content_type),
            save_options,
        )
        .await
        .map_err(AvatarStoreError::Storage)?;

    let value = if file_options.max_select > 1 {
        json!([stored.name.clone()])
    } else {
        json!(stored.name.clone())
    };
    payload.insert(field.name.clone(), value);

    Ok(SavedAvatar {
        record_id,
        filename: stored.name,
    })
}

/// Removes an avatar stored for a record that could not be created.
async fn cleanup_saved_avatar(app: &App, collection: &Collection, saved: &SavedAvatar) {
    let Ok(storage) = app.async_storage() else {
        return;
    };
    let _ = storage
        .delete(
            collection.id.clone(),
            saved.record_id.clone(),
            saved.filename.clone(),
        )
        .await;
    let _ = storage
        .delete_empty_record_dir(collection.id.clone(), saved.record_id.clone())
        .await;
}

#[derive(Debug, thiserror::Error)]
enum AvatarStoreError {
    #[error(transparent)]
    Download(#[from] SafeFileError),
    #[error("the mapped avatar field is not a valid file field")]
    InvalidField,
    #[error(transparent)]
    Storage(#[from] ferrobase_files::StorageError),
}

/// `oldCanAssignUsername`: only assign the mapped username when the value is
/// valid for the field and unique.
async fn can_assign_username(
    app: &App,
    collection: &Collection,
    field: &str,
    username: &str,
) -> bool {
    let Some(target) = collection.field(field) else {
        return false;
    };
    if ferrobase_schema::validate_value(target, &json!(username)).is_err() {
        return false;
    }
    if target.field_type != FieldType::Text {
        return true;
    }

    let table = quote_identifier(&collection.name);
    let column = quote_identifier(field);
    let sql = format!("SELECT COUNT(*) FROM {table} WHERE {column} = ?1");
    let username = username.to_owned();
    app.db()
        .with_conn_retry(move |conn| {
            conn.query_row(&sql, rusqlite::params![username], |row| {
                row.get::<_, i64>(0)
            })
        })
        .await
        .map(|count| count == 0)
        .unwrap_or(false)
}

struct RecordAuthState {
    email: String,
    verified: bool,
}

async fn record_auth_state(
    app: &App,
    collection: &Collection,
    record_id: &str,
) -> Result<Option<RecordAuthState>, ApiError> {
    let table = quote_identifier(&collection.name);
    let sql = format!("SELECT email, verified FROM {table} WHERE id = ?1");
    let record_id = record_id.to_owned();
    app.db()
        .with_conn_retry(move |conn| {
            conn.query_row(&sql, rusqlite::params![record_id], |row| {
                Ok(RecordAuthState {
                    email: row.get::<_, String>(0)?,
                    verified: row.get::<_, i64>(1)? != 0,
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
            tracing::warn!(%error, "failed to load OAuth2 auth record state");
            ApiError::internal("Failed OAuth2 auth record check.")
        })
}

/// Applies PocketBase's existing-record rules: unverified records get a random
/// password (pre-hijacking protection), their previous OAuth2 links are removed,
/// and the email/verified fields are upgraded from the provider data.
async fn update_oauth2_record(
    app: &App,
    collection: &Collection,
    record_id: &str,
    related: &mut Option<String>,
    fallback_record_id: Option<&str>,
    user: &OAuth2User,
) -> Result<(), ApiError> {
    let Some(state) = record_auth_state(app, collection, record_id).await? else {
        return Err(ApiError::not_found());
    };

    let is_logged_auth_record = fallback_record_id == Some(record_id);
    let mut patch = Map::new();

    if !is_logged_auth_record && !state.verified {
        patch.insert(
            "password".to_owned(),
            json!(ferrobase_auth::random::random_string(30)),
        );
    }

    if !state.verified {
        delete_external_auths(app, collection, record_id).await?;
        *related = None;
    }

    let mut needs_update = !patch.is_empty();
    if state.email.is_empty() && !user.email.is_empty() {
        patch.insert("email".to_owned(), json!(user.email));
        needs_update = true;
    }
    if !state.verified && (state.email.is_empty() || state.email == user.email) {
        patch.insert("verified".to_owned(), json!(true));
        needs_update = true;
    }

    if needs_update {
        crate::records::update_record_internal(app, collection, record_id, patch).await?;
    }
    Ok(())
}

async fn delete_external_auths(
    app: &App,
    collection: &Collection,
    record_id: &str,
) -> Result<(), ApiError> {
    let collection_id = collection.id.clone();
    let record_id = record_id.to_owned();
    app.db()
        .with_write_retry(move |conn| {
            conn.execute(
                "DELETE FROM _externalAuths WHERE collectionRef = ?1 AND recordRef = ?2",
                rusqlite::params![collection_id, record_id],
            )
        })
        .await
        .map_err(|error| {
            tracing::warn!(%error, "failed to clear OAuth2 relations");
            ApiError::bad_request(AUTH_ERROR)
        })?;
    Ok(())
}

async fn insert_external_auth(
    app: &App,
    collection: &Collection,
    record_id: &str,
    provider: &str,
    provider_id: &str,
) -> Result<(), ApiError> {
    let Some(external) = app.collection(ferrobase_auth::COLLECTION_NAME_EXTERNAL_AUTHS) else {
        return Err(ApiError::internal(
            "Something went wrong while processing your request.",
        ));
    };
    validate_external_auth_provider_id(&external, provider_id)?;
    let id = generate_id(&external);
    let now = now_timestamp();
    let collection_id = collection.id.clone();
    let record_id = record_id.to_owned();
    let provider = provider.to_owned();
    let provider_id = provider_id.to_owned();
    app.db()
        .with_write_retry(move |conn| {
            conn.execute(
                "INSERT INTO _externalAuths
                    (id, collectionRef, recordRef, provider, providerId, created, updated)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                rusqlite::params![id, collection_id, record_id, provider, provider_id, now],
            )
        })
        .await
        .map_err(|error| {
            tracing::warn!(%error, "failed to save OAuth2 relation");
            ApiError::bad_request(AUTH_ERROR)
        })?;
    Ok(())
}

/// Validates the `_externalAuths.providerId` value the same way Go's
/// transactional external-auth save does.
///
/// Go builds a `core.ExternalAuth` record and saves it with `txApp.Save`, which
/// runs the `_externalAuths` collection schema validation. `providerId` is a
/// required text field there, so an empty provider user id produces
/// `{"data":{"providerId":{"code":"validation_required",...}}}` under the
/// endpoint's `Failed to authenticate.` message.
fn validate_external_auth_provider_id(
    external: &Collection,
    provider_id: &str,
) -> Result<(), ApiError> {
    let Some(field) = external.field("providerId") else {
        return Err(ApiError::internal(
            "Something went wrong while processing your request.",
        ));
    };
    ferrobase_schema::validate_value(field, &json!(provider_id))
        .map_err(|error| crate::records::validation_errors(vec![error], AUTH_ERROR))
}

async fn load_record(
    app: &App,
    collection: &Collection,
    record_id: &str,
) -> Result<Map<String, Value>, ApiError> {
    let id = record_id.to_owned();
    let collection_for_query = Arc::new(collection.clone());
    let record = app
        .db()
        .with_conn_retry(move |conn| query_one_by_id(conn, &collection_for_query, &id))
        .await
        .map_err(|_| ApiError::internal("Something went wrong while processing your request."))?;
    match record {
        Some(mut record) => {
            record.insert("collectionId".to_owned(), json!(collection.id));
            record.insert("collectionName".to_owned(), json!(collection.name));
            Ok(record)
        }
        None => Err(ApiError::not_found()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use ferrobase_realtime::Client;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn next_id() -> u64 {
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    }

    fn github_config() -> OAuth2ProviderConfig {
        OAuth2ProviderConfig {
            pkce: None,
            name: "github".to_owned(),
            client_id: "client-id".to_owned(),
            client_secret: "client-secret".to_owned(),
            auth_url: "https://github.com/login/oauth/authorize".to_owned(),
            token_url: "https://github.com/login/oauth/access_token".to_owned(),
            user_info_url: "https://api.github.com/user".to_owned(),
            display_name: String::new(),
            extra: Map::new(),
        }
    }

    async fn test_app(
        collection: &str,
        providers: Vec<OAuth2ProviderConfig>,
    ) -> (Arc<App>, axum::Router) {
        let id = next_id();
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-oauth2-test-{}-{}-{id}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");
        let app = Arc::new(app);

        let mut collection = (*app.collection(collection).expect("collection")).clone();
        let old = collection.clone();
        {
            let options = collection.options.as_auth_mut().expect("auth options");
            options.oauth2.enabled = true;
            options.oauth2.providers = Some(providers);
        }
        app.save_collection(&mut collection, Some(&old))
            .await
            .expect("enable oauth2");

        let router = crate::router::router(Arc::clone(&app));
        (app, router)
    }

    struct MockCalls {
        code: String,
        verifier: Option<String>,
        redirect_url: String,
        access_token: String,
    }

    #[derive(Default)]
    struct MockState {
        token: Option<TokenResponse>,
        user: Option<OAuth2User>,
        token_error: Option<String>,
        user_error: Option<String>,
        calls: Mutex<Option<MockCalls>>,
    }

    impl OAuth2Client for Arc<MockState> {
        fn exchange_token<'a>(
            &'a self,
            provider: &'a OAuth2Provider,
            code: &'a str,
            code_verifier: Option<&'a str>,
        ) -> BoxFuture<'a, Result<TokenResponse, String>> {
            let state = Arc::clone(self);
            let redirect_url = provider.redirect_url.clone();
            Box::pin(async move {
                if let Ok(mut calls) = state.calls.lock() {
                    *calls = Some(MockCalls {
                        code: code.to_owned(),
                        verifier: code_verifier.map(str::to_owned),
                        redirect_url,
                        access_token: String::new(),
                    });
                }
                if let Some(error) = &state.token_error {
                    return Err(error.clone());
                }
                state.token.clone().ok_or_else(|| "no token".to_owned())
            })
        }

        fn fetch_user<'a>(
            &'a self,
            _provider: &'a OAuth2Provider,
            token: &'a TokenResponse,
        ) -> BoxFuture<'a, Result<OAuth2User, String>> {
            let state = Arc::clone(self);
            Box::pin(async move {
                if let Ok(mut calls) = state.calls.lock()
                    && let Some(calls) = calls.as_mut()
                {
                    calls.access_token.clone_from(&token.access_token);
                }
                if let Some(error) = &state.user_error {
                    return Err(error.clone());
                }
                state.user.clone().ok_or_else(|| "no user".to_owned())
            })
        }
    }

    fn oauth_user(id: &str, email: &str, name: &str) -> OAuth2User {
        OAuth2User {
            id: id.to_owned(),
            email: email.to_owned(),
            name: name.to_owned(),
            username: "oauthuser".to_owned(),
            // Empty by default: tests must never reach the public network. The
            // avatar tests below point this at a local mock server.
            avatar_url: String::new(),
            avatar_url_legacy: String::new(),
            access_token: "access".to_owned(),
            refresh_token: "refresh".to_owned(),
            ..OAuth2User::default()
        }
    }

    fn mock_client(state: &Arc<MockState>) -> OAuth2ClientHandle {
        OAuth2ClientHandle::new(Arc::clone(state))
    }

    async fn send(
        router: &axum::Router,
        method: Method,
        uri: &str,
        content_type: &str,
        body: &str,
        client: Option<OAuth2ClientHandle>,
    ) -> (StatusCode, Option<Value>, Option<String>) {
        send_ext(router, method, uri, content_type, body, client, None).await
    }

    /// Like [`send`], but also injects [`SafeFileOptions`] so avatar download
    /// tests can talk to a loopback mock server with smaller limits.
    async fn send_ext(
        router: &axum::Router,
        method: Method,
        uri: &str,
        content_type: &str,
        body: &str,
        client: Option<OAuth2ClientHandle>,
        avatar_options: Option<SafeFileOptions>,
    ) -> (StatusCode, Option<Value>, Option<String>) {
        send_ext_headers(ExtendedRequest {
            router,
            method,
            uri,
            content_type,
            body,
            client,
            avatar_options,
            extra_headers: &[],
        })
        .await
    }

    /// One HTTP request built by the OAuth2 test helpers, including the extra
    /// headers only the `@request.headers` tests send.
    ///
    /// Bundled so [`send_ext_headers`] stays within clippy's argument budget
    /// without an allow; the field order mirrors the former argument order.
    struct ExtendedRequest<'a> {
        router: &'a axum::Router,
        method: Method,
        uri: &'a str,
        content_type: &'a str,
        body: &'a str,
        client: Option<OAuth2ClientHandle>,
        avatar_options: Option<SafeFileOptions>,
        extra_headers: &'a [(&'a str, &'a str)],
    }

    /// Like [`send_ext`], with additional request headers (for `@request.headers`
    /// MFA-rule tests).
    async fn send_ext_headers(
        request: ExtendedRequest<'_>,
    ) -> (StatusCode, Option<Value>, Option<String>) {
        let ExtendedRequest {
            router,
            method,
            uri,
            content_type,
            body,
            client,
            avatar_options,
            extra_headers,
        } = request;
        let mut builder = HttpRequest::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, content_type);
        for (name, value) in extra_headers {
            builder = builder.header(*name, *value);
        }
        let mut request = builder.body(Body::from(body.to_owned())).unwrap();
        if let Some(client) = client {
            request.extensions_mut().insert(client);
        }
        if let Some(options) = avatar_options {
            request.extensions_mut().insert(options);
        }
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            None
        } else {
            serde_json::from_slice(&bytes).ok()
        };
        (status, value, location)
    }

    fn auth_body(provider: &str, code: &str) -> String {
        json!({
            "provider": provider,
            "code": code,
            "codeVerifier": "verifier-123",
            "redirectURL": "https://app.example.com/api/oauth2-redirect",
        })
        .to_string()
    }

    async fn external_auth_count(app: &App) -> i64 {
        app.db()
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM _externalAuths", [], |row| row.get(0))
            })
            .await
            .unwrap()
    }

    /// Enables MFA on the `users` collection (password + OAuth2 are already
    /// enabled, satisfying PocketBase's ">= 2 auth methods" rule).
    async fn enable_users_mfa(app: &App) {
        set_users_mfa_rule(app, "").await;
    }

    /// Enables MFA with an explicit `mfa.rule` (Go evaluates it with the real
    /// `RequestInfo`, so `@request.context`/`@request.headers.*` work).
    async fn set_users_mfa_rule(app: &App, rule: &str) {
        let mut collection = (*app.collection("users").expect("users")).clone();
        let old = collection.clone();
        {
            let options = collection.options.as_auth_mut().expect("auth options");
            options.mfa.enabled = true;
            options.mfa.rule = rule.to_owned();
        }
        app.save_collection(&mut collection, Some(&old))
            .await
            .expect("set mfa rule");
    }

    /// Seeds an auth record with a known password (bypassing the create API,
    /// which would require `passwordConfirm`).
    async fn seed_user(app: &App, id: &str, email: &str, password: &str) {
        let collection = app.collection("users").expect("users");
        let hash = ferrobase_auth::password::hash_password(password).expect("hash");
        let token_key = ferrobase_auth::random::random_string(50);
        let now = crate::records::now_timestamp();
        let sql = format!(
            "INSERT INTO {} (`id`, `password`, `tokenKey`, `email`, `emailVisibility`, `verified`, `created`, `updated`)
             VALUES (?1, ?2, ?3, ?4, 0, 1, ?5, ?5)",
            quote_identifier(&collection.name)
        );
        let id = id.to_owned();
        let email = email.to_owned();
        app.db()
            .with_write(move |conn| {
                conn.execute(&sql, rusqlite::params![id, hash, token_key, email, now])?;
                Ok(())
            })
            .await
            .expect("seed user");
    }

    fn mfa_id_from(body: &Value) -> String {
        body["mfaId"]
            .as_str()
            .expect("mfaId in 401 response")
            .to_owned()
    }

    /// Mobile/desktop field bug F1: OAuth2 logins completely bypassed MFA.
    /// The first OAuth2 factor must answer `401 {"mfaId"}` and a *different*
    /// method (password) must consume the session.
    #[tokio::test]
    async fn oauth2_login_requires_mfa_and_completes_with_password() {
        let (app, router) = test_app("users", vec![github_config()]).await;
        enable_users_mfa(&app).await;
        seed_user(&app, "mfa-user-0000001", "mfa@example.com", "secret1234").await;

        let state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                ..TokenResponse::default()
            }),
            user: Some(oauth_user("mfa-provider-1", "mfa@example.com", "MFA User")),
            ..MockState::default()
        });

        // First factor: OAuth2 alone is not enough.
        let (status, body, _) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &auth_body("github", "code-mfa-1"),
            Some(mock_client(&state)),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body:?}");
        let body = body.expect("401 body");
        assert_eq!(body.as_object().map(Map::len), Some(1), "{body:?}");
        let mfa_id = mfa_id_from(&body);

        // Second factor: password + mfaId completes the auth.
        let (status, body, _) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-password",
            "application/json",
            &json!({
                "identity": "mfa@example.com",
                "password": "secret1234",
                "mfaId": mfa_id,
            })
            .to_string(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let body = body.expect("auth body");
        assert_eq!(body["record"]["email"], json!("mfa@example.com"));
        assert!(
            body["token"]
                .as_str()
                .is_some_and(|token| !token.is_empty())
        );
    }

    /// OAuth2 is a distinct MFA method: reusing it for the second factor must be
    /// rejected exactly like password/OTP (`checkMFA` "same method" branch).
    ///
    /// Also verifies that OAuth2 can complete an MFA session started by the
    /// password method.
    #[tokio::test]
    async fn oauth2_mfa_rejects_same_method_and_completes_password_session() {
        let (app, router) = test_app("users", vec![github_config()]).await;
        enable_users_mfa(&app).await;
        seed_user(&app, "mfa-user-0000002", "mfa2@example.com", "secret1234").await;

        let state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                ..TokenResponse::default()
            }),
            user: Some(oauth_user(
                "mfa-provider-2",
                "mfa2@example.com",
                "MFA User 2",
            )),
            ..MockState::default()
        });

        // Start with OAuth2, then repeat OAuth2: same-method rejection.
        let (status, body, _) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &auth_body("github", "code-mfa-2"),
            Some(mock_client(&state)),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body:?}");
        let mfa_id = mfa_id_from(&body.expect("401 body"));

        let same_method = json!({
            "provider": "github",
            "code": "code-mfa-2b",
            "codeVerifier": "verifier-123",
            "redirectURL": "https://app.example.com/api/oauth2-redirect",
            "mfaId": mfa_id,
        })
        .to_string();
        let (status, body, _) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &same_method,
            Some(mock_client(&state)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        assert_eq!(
            body.expect("error body")["message"],
            json!("A different authentication method is required.")
        );

        // Start with password, then complete with OAuth2 (query `mfaId`).
        let (status, body, _) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-password",
            "application/json",
            &json!({"identity": "mfa2@example.com", "password": "secret1234"}).to_string(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body:?}");
        let mfa_id = mfa_id_from(&body.expect("401 body"));

        let (status, body, _) = send(
            &router,
            Method::POST,
            &format!("/api/collections/users/auth-with-oauth2?mfaId={mfa_id}"),
            "application/json",
            &auth_body("github", "code-mfa-2c"),
            Some(mock_client(&state)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(
            body.expect("auth body")["record"]["email"],
            json!("mfa2@example.com")
        );
    }

    // -- avatar download helpers -----------------------------------------

    /// 1x1 transparent PNG (same fixture as `ferrobase-files`).
    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    /// Serves `router` on an ephemeral loopback port and returns its base URL.
    async fn spawn_avatar_server(router: axum::Router) -> String {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind avatar server");
        let address = listener.local_addr().expect("avatar server address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        format!("http://{address}")
    }

    /// Production-shaped limits, but loopback hosts are allowed for the mock.
    fn test_avatar_options() -> SafeFileOptions {
        SafeFileOptions::default().with_private_hosts_allowed(true)
    }

    async fn avatar_png_response() -> axum::response::Response {
        ([(header::CONTENT_TYPE, "image/png")], PNG_1X1.to_vec()).into_response()
    }

    /// Replaces the `avatar` mapping with a new `url` field (`avatarUrl`) to
    /// exercise the "not a file field" branch.
    async fn map_avatar_to_url_field(app: &App) {
        let mut collection = (*app.collection("users").expect("users")).clone();
        let old = collection.clone();
        collection.add_field(ferrobase_schema::Field::new(
            ferrobase_schema::FieldType::Url,
            "avatarUrl",
        ));
        collection
            .options
            .as_auth_mut()
            .expect("auth options")
            .oauth2
            .mapped_fields
            .avatar_url = "avatarUrl".to_owned();
        app.save_collection(&mut collection, Some(&old))
            .await
            .expect("add avatarUrl field");
    }

    // -- auth-methods -----------------------------------------------------

    #[tokio::test]
    async fn auth_methods_lists_configured_providers() {
        let (_app, router) = test_app("users", vec![github_config()]).await;
        let (status, body, _) = send(
            &router,
            Method::GET,
            "/api/collections/users/auth-methods",
            "application/json",
            "",
            None,
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        let body = body.expect("body");
        assert_eq!(body["oauth2"]["enabled"], json!(true));
        let providers = body["oauth2"]["providers"].as_array().expect("providers");
        assert_eq!(providers.len(), 1);
        let provider = &providers[0];
        assert_eq!(provider["name"], json!("github"));
        assert_eq!(provider["displayName"], json!("GitHub"));
        assert!(
            provider["logo"]
                .as_str()
                .is_some_and(|logo| !logo.is_empty())
        );
        assert_eq!(provider["state"].as_str().unwrap().len(), 30);
        assert_eq!(provider["codeVerifier"].as_str().unwrap().len(), 43);
        assert_eq!(provider["codeChallengeMethod"], json!("S256"));
        assert_eq!(
            provider["codeChallenge"],
            json!(expected_pkce_challenge(provider))
        );
        assert_eq!(provider["authURL"], provider["authUrl"]);
        assert!(
            provider["authURL"]
                .as_str()
                .unwrap()
                .ends_with("&redirect_uri=")
        );

        // The legacy array mirrors the entries without the logo.
        let legacy = body["authProviders"].as_array().expect("authProviders");
        assert_eq!(legacy.len(), 1);
        assert_eq!(legacy[0]["name"], json!("github"));
        assert_eq!(legacy[0]["logo"], json!(""));
    }

    fn expected_pkce_challenge(provider: &Value) -> String {
        let verifier = provider["codeVerifier"].as_str().unwrap();
        ferrobase_auth::crypto::s256_challenge(verifier)
    }

    #[tokio::test]
    async fn auth_methods_generates_a_fresh_state_per_call() {
        let (_app, router) = test_app("users", vec![github_config()]).await;
        let first = send(
            &router,
            Method::GET,
            "/api/collections/users/auth-methods",
            "application/json",
            "",
            None,
        )
        .await
        .1
        .expect("body");
        let second = send(
            &router,
            Method::GET,
            "/api/collections/users/auth-methods",
            "application/json",
            "",
            None,
        )
        .await
        .1
        .expect("body");

        let first_state = first["oauth2"]["providers"][0]["state"]
            .as_str()
            .unwrap()
            .to_owned();
        let second_state = second["oauth2"]["providers"][0]["state"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(first_state, second_state);
        // Each URL embeds its own state (the value clients echo to the redirect).
        assert!(
            first["oauth2"]["providers"][0]["authURL"]
                .as_str()
                .unwrap()
                .contains(&format!("state={first_state}"))
        );
    }

    #[tokio::test]
    async fn auth_methods_without_oauth2_returns_empty_providers() {
        let id = next_id();
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-oauth2-test-{}-{}-{id}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.unwrap();
        let router = crate::router::router(Arc::new(app));

        let (status, body, _) = send(
            &router,
            Method::GET,
            "/api/collections/users/auth-methods",
            "application/json",
            "",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body = body.expect("body");
        assert_eq!(body["oauth2"]["enabled"], json!(false));
        assert_eq!(body["oauth2"]["providers"], json!([]));
        assert_eq!(body["authProviders"], json!([]));
    }

    // -- auth-with-oauth2 validation --------------------------------------

    #[tokio::test]
    async fn auth_with_oauth2_non_post_matches_go_fallbacks() {
        let (_app, router) = test_app("users", vec![github_config()]).await;

        // Go registers only POST. GET/HEAD fall through to the catch-all static
        // route (`File not found.`), while other methods keep the generic 404.
        let (status, body, _) = send(
            &router,
            Method::GET,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            "",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body.expect("body")["message"], json!("File not found."));

        let (status, body, _) = send(
            &router,
            Method::DELETE,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            "",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body.expect("body")["message"],
            json!("The requested resource wasn't found.")
        );
    }

    #[tokio::test]
    async fn auth_with_oauth2_disabled_collection_is_forbidden() {
        let id = next_id();
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-oauth2-test-{}-{}-{id}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.unwrap();
        let router = crate::router::router(Arc::new(app));

        let (status, body, _) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &auth_body("github", "code"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let body = body.expect("body");
        assert_eq!(body["status"], json!(403));
        assert_eq!(body["data"], json!({}));
        assert_eq!(body["message"], json!(OAUTH2_DISABLED));
    }

    #[tokio::test]
    async fn auth_with_oauth2_invalid_body_is_load_error() {
        let (_app, router) = test_app("users", vec![github_config()]).await;
        let (status, body, _) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            r#"{"provider""#,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let body = body.expect("body");
        assert_eq!(body["message"], json!(LOAD_ERROR));
        assert_eq!(body["data"], json!({}));
    }

    #[tokio::test]
    async fn auth_with_oauth2_requires_provider_and_code() {
        let (_app, router) = test_app("users", vec![github_config()]).await;
        let (status, body, _) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            "{}",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let body = body.expect("body");
        assert_eq!(body["message"], json!(LOAD_ERROR));
        assert_eq!(
            body["data"]["provider"]["code"],
            json!("validation_required")
        );
        assert_eq!(
            body["data"]["provider"]["message"],
            json!("Cannot be blank.")
        );
        assert_eq!(body["data"]["code"]["code"], json!("validation_required"));
    }

    #[tokio::test]
    async fn auth_with_oauth2_rejects_unknown_provider() {
        let (_app, router) = test_app("users", vec![github_config()]).await;
        let (status, body, _) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &auth_body("missing", "code"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let body = body.expect("body");
        assert_eq!(body["message"], json!(LOAD_ERROR));
        assert_eq!(
            body["data"]["provider"]["code"],
            json!("validation_invalid_provider")
        );
        assert_eq!(
            body["data"]["provider"]["message"],
            json!("Provider with name missing is missing or is not enabled.")
        );
        assert_eq!(body["data"]["provider"]["params"]["name"], json!("missing"));
        assert!(body["data"].get("code").is_none());
    }

    #[tokio::test]
    async fn auth_with_oauth2_rejects_oversized_provider_name() {
        let (_app, router) = test_app("users", vec![github_config()]).await;
        let provider = "a".repeat(101);
        let (status, body, _) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &auth_body(&provider, "code"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let body = body.expect("body");
        assert_eq!(
            body["data"]["provider"]["code"],
            json!("validation_length_out_of_range")
        );
    }

    #[tokio::test]
    async fn auth_with_oauth2_fetch_token_error() {
        let (_app, router) = test_app("users", vec![github_config()]).await;
        let state = Arc::new(MockState {
            token_error: Some("boom".to_owned()),
            ..MockState::default()
        });
        let (status, body, _) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &auth_body("github", "code"),
            Some(mock_client(&state)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let body = body.expect("body");
        assert_eq!(body["message"], json!(FETCH_TOKEN_ERROR));
        assert_eq!(body["data"], json!({}));
    }

    #[tokio::test]
    async fn auth_with_oauth2_fetch_user_error() {
        let (_app, router) = test_app("users", vec![github_config()]).await;
        let state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                ..TokenResponse::default()
            }),
            user_error: Some("boom".to_owned()),
            ..MockState::default()
        });
        let (status, body, _) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &auth_body("github", "code"),
            Some(mock_client(&state)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let body = body.expect("body");
        assert_eq!(body["message"], json!(FETCH_USER_ERROR));
    }

    /// W8: a missing provider user id is not a user-fetch failure. Go's typed
    /// providers return `Id: ""`, the login reaches the transactional
    /// `_externalAuths` save and the required `providerId` field aborts it with
    /// the schema validation envelope; the transaction rolls the freshly
    /// created record back, so nothing is persisted.
    #[tokio::test]
    async fn auth_with_oauth2_missing_provider_id_reaches_external_auth_validation() {
        let (app, router) = test_app("users", vec![github_config()]).await;
        let state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                ..TokenResponse::default()
            }),
            user: Some(oauth_user(
                "",
                "no-provider-id@example.com",
                "No Provider Id",
            )),
            ..MockState::default()
        });

        let (status, body, _) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &auth_body("github", "code-missing-id"),
            Some(mock_client(&state)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let body = body.expect("body");
        assert_eq!(body["message"], json!(AUTH_ERROR));
        assert_eq!(
            body["data"]["providerId"],
            json!({"code": "validation_required", "message": "Cannot be blank."})
        );

        assert_eq!(external_auth_count(&app).await, 0);
        let email = "no-provider-id@example.com".to_owned();
        let records: i64 = app
            .db()
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM users WHERE email = ?1",
                    rusqlite::params![email],
                    |row| row.get(0),
                )
            })
            .await
            .unwrap();
        assert_eq!(
            records, 0,
            "the failed external-auth save must not leave the created record behind"
        );
    }

    // -- auth-with-oauth2 flow -------------------------------------------

    #[tokio::test]
    async fn auth_with_oauth2_creates_and_links_record() {
        let (app, router) = test_app("users", vec![github_config()]).await;
        let state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                refresh_token: Some("refresh".to_owned()),
                expires_in: Some(3600),
                ..TokenResponse::default()
            }),
            user: Some(oauth_user("42", "oauth@example.com", "OAuth User")),
            ..MockState::default()
        });

        let (status, body, _) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &auth_body("github", "code-1"),
            Some(mock_client(&state)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let body = body.expect("body");
        assert!(body["token"].as_str().is_some_and(|token| token.len() > 20));
        assert_eq!(body["record"]["email"], json!("oauth@example.com"));
        assert_eq!(body["record"]["verified"], json!(true));
        assert_eq!(body["record"]["name"], json!("OAuth User"));
        assert_eq!(body["record"]["collectionName"], json!("users"));
        assert_eq!(body["meta"]["id"], json!("42"));
        assert_eq!(body["meta"]["isNew"], json!(true));
        assert_eq!(body["meta"]["email"], json!("oauth@example.com"));
        assert_eq!(body["meta"]["accessToken"], json!("access"));
        assert_eq!(body["meta"]["refreshToken"], json!("refresh"));

        // The PKCE verifier and the submitted redirect URL reach the provider.
        let (seen_code, seen_verifier, seen_redirect, seen_token) = {
            let calls = state.calls.lock().unwrap();
            let calls = calls.as_ref().expect("calls");
            (
                calls.code.clone(),
                calls.verifier.clone(),
                calls.redirect_url.clone(),
                calls.access_token.clone(),
            )
        };
        assert_eq!(seen_code, "code-1");
        assert_eq!(seen_verifier.as_deref(), Some("verifier-123"));
        assert_eq!(seen_redirect, "https://app.example.com/api/oauth2-redirect");
        assert_eq!(seen_token, "access");

        assert_eq!(external_auth_count(&app).await, 1);
        let record_id = body["record"]["id"].as_str().unwrap().to_owned();
        let linked: String = app
            .db()
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT recordRef FROM _externalAuths WHERE provider = 'github' AND providerId = '42'",
                    [],
                    |row| row.get(0),
                )
            })
            .await
            .unwrap();
        assert_eq!(linked, record_id);
    }

    /// Go's `auth.AuthUser.Expiry` is a `types.DateTime` that always marshals;
    /// its zero value is an empty string. A provider token response without
    /// `expires_in` must therefore keep `meta.expiry: ""` instead of dropping
    /// the key (the differential case `oauth2.missing_expires_in` covers this
    /// against the Go oracle).
    #[tokio::test]
    async fn auth_with_oauth2_without_expires_in_keeps_empty_meta_expiry() {
        let (_app, router) = test_app("users", vec![github_config()]).await;
        let state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                ..TokenResponse::default()
            }),
            user: Some(oauth_user("43", "noexpiry@example.com", "No Expiry")),
            ..MockState::default()
        });

        let (status, body, _) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &auth_body("github", "code-no-expiry"),
            Some(mock_client(&state)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let body = body.expect("body");
        assert_eq!(body["meta"]["expiry"], json!(""));
        assert_eq!(body["meta"]["isNew"], json!(true));
    }

    #[tokio::test]
    async fn auth_with_oauth2_reuses_existing_link() {
        let (app, router) = test_app("users", vec![github_config()]).await;
        let mut first_record_id = String::new();
        for (code, expected_new) in [("code-1", true), ("code-2", false)] {
            let state = Arc::new(MockState {
                token: Some(TokenResponse {
                    access_token: "access".to_owned(),
                    ..TokenResponse::default()
                }),
                user: Some(oauth_user("42", "oauth@example.com", "OAuth User")),
                ..MockState::default()
            });
            let (status, body, _) = send(
                &router,
                Method::POST,
                "/api/collections/users/auth-with-oauth2",
                "application/json",
                &auth_body("github", code),
                Some(mock_client(&state)),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let body = body.expect("body");
            assert_eq!(body["meta"]["isNew"], json!(expected_new));
            let record_id = body["record"]["id"].as_str().unwrap().to_owned();
            if first_record_id.is_empty() {
                first_record_id = record_id;
            } else {
                assert_eq!(first_record_id, record_id);
            }
        }
        assert_eq!(external_auth_count(&app).await, 1);
    }

    // -- OAuth2 avatar mapping -------------------------------------------

    #[tokio::test]
    async fn auth_with_oauth2_downloads_avatar_into_file_field() {
        let base =
            spawn_avatar_server(axum::Router::new().route("/avatar.png", get(avatar_png_response)))
                .await;

        let (app, router) = test_app("users", vec![github_config()]).await;
        let mut user = oauth_user("42", "avatar@example.com", "Avatar User");
        user.avatar_url = format!("{base}/avatar.png");
        user.avatar_url_legacy = user.avatar_url.clone();
        let state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                ..TokenResponse::default()
            }),
            user: Some(user),
            ..MockState::default()
        });

        let (status, body, _) = send_ext(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &auth_body("github", "code-avatar"),
            Some(mock_client(&state)),
            Some(test_avatar_options()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let body = body.expect("body");

        let filename = body["record"]["avatar"]
            .as_str()
            .expect("stored avatar filename");
        // `path.Base(url)` → normalized `avatar_<random>.png`.
        assert!(filename.starts_with("avatar_"), "{filename}");
        assert!(filename.ends_with(".png"), "{filename}");
        assert!(!filename.contains("http"), "{filename}");

        let collection = app.collection("users").expect("users");
        let record_id = body["record"]["id"].as_str().expect("record id");
        let storage = ferrobase_files::Storage::local(&app.config().data_dir).expect("storage");
        let stored = storage
            .read(&collection.id, record_id, filename)
            .expect("stored avatar");
        assert_eq!(stored.data, PNG_1X1);
        assert_eq!(stored.content_type, "image/png");
        assert_eq!(stored.original_name.as_deref(), Some("avatar.png"));
    }

    #[tokio::test]
    async fn auth_with_oauth2_avatar_follows_validated_redirect() {
        let base = spawn_avatar_server(
            axum::Router::new()
                .route(
                    "/redirect",
                    get(|| async { axum::response::Redirect::temporary("/avatar.png") }),
                )
                .route("/avatar.png", get(avatar_png_response)),
        )
        .await;

        let (_app, router) = test_app("users", vec![github_config()]).await;
        let mut user = oauth_user("42", "redirect@example.com", "Redirect User");
        // PocketBase derives the file name from the *original* URL, so the
        // stored name is based on "redirect" and the extension is detected
        // from the image bytes.
        user.avatar_url = format!("{base}/redirect");
        user.avatar_url_legacy = user.avatar_url.clone();
        let state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                ..TokenResponse::default()
            }),
            user: Some(user),
            ..MockState::default()
        });

        let (status, body, _) = send_ext(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &auth_body("github", "code-redirect"),
            Some(mock_client(&state)),
            Some(test_avatar_options()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let filename = body.expect("body")["record"]["avatar"]
            .as_str()
            .expect("avatar filename")
            .to_owned();
        assert!(filename.starts_with("redirect_"), "{filename}");
        assert!(filename.ends_with(".png"), "{filename}");
    }

    #[tokio::test]
    async fn auth_with_oauth2_skips_non_image_avatar() {
        let base = spawn_avatar_server(axum::Router::new().route(
            "/avatar.png",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/html")],
                    b"<html>not an image</html>".to_vec(),
                )
            }),
        ))
        .await;

        let (_app, router) = test_app("users", vec![github_config()]).await;
        let mut user = oauth_user("42", "nonimage@example.com", "Non Image");
        user.avatar_url = format!("{base}/avatar.png");
        user.avatar_url_legacy = user.avatar_url.clone();
        let state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                ..TokenResponse::default()
            }),
            user: Some(user),
            ..MockState::default()
        });

        let (status, body, _) = send_ext(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &auth_body("github", "code-nonimage"),
            Some(mock_client(&state)),
            Some(test_avatar_options()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "auth must not fail: {body:?}");
        let avatar = &body.expect("body")["record"]["avatar"];
        assert!(
            avatar.is_null() || avatar.as_str().is_some_and(str::is_empty),
            "{avatar:?}"
        );
    }

    #[tokio::test]
    async fn auth_with_oauth2_skips_too_large_avatar() {
        let base = spawn_avatar_server(axum::Router::new().route(
            "/avatar.png",
            get(|| async { ([(header::CONTENT_TYPE, "image/png")], vec![0u8; 4096]) }),
        ))
        .await;

        let (_app, router) = test_app("users", vec![github_config()]).await;
        let mut user = oauth_user("42", "large@example.com", "Large Avatar");
        user.avatar_url = format!("{base}/avatar.png");
        user.avatar_url_legacy = user.avatar_url.clone();
        let state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                ..TokenResponse::default()
            }),
            user: Some(user),
            ..MockState::default()
        });

        let (status, body, _) = send_ext(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &auth_body("github", "code-large"),
            Some(mock_client(&state)),
            Some(test_avatar_options().with_max_bytes(1024)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "auth must not fail: {body:?}");
        let avatar = &body.expect("body")["record"]["avatar"];
        assert!(
            avatar.is_null() || avatar.as_str().is_some_and(str::is_empty),
            "{avatar:?}"
        );
    }

    #[tokio::test]
    async fn auth_with_oauth2_skips_timed_out_avatar() {
        let base = spawn_avatar_server(axum::Router::new().route(
            "/avatar.png",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                avatar_png_response().await
            }),
        ))
        .await;

        let (_app, router) = test_app("users", vec![github_config()]).await;
        let mut user = oauth_user("42", "timeout@example.com", "Timeout Avatar");
        user.avatar_url = format!("{base}/avatar.png");
        user.avatar_url_legacy = user.avatar_url.clone();
        let state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                ..TokenResponse::default()
            }),
            user: Some(user),
            ..MockState::default()
        });

        let started = tokio::time::Instant::now();
        let (status, body, _) = send_ext(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &auth_body("github", "code-timeout"),
            Some(mock_client(&state)),
            Some(test_avatar_options().with_timeout(Duration::from_millis(100))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "auth must not fail: {body:?}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "download should be cancelled by the timeout"
        );
        let avatar = &body.expect("body")["record"]["avatar"];
        assert!(
            avatar.is_null() || avatar.as_str().is_some_and(str::is_empty),
            "{avatar:?}"
        );
    }

    #[tokio::test]
    async fn auth_with_oauth2_explicit_avatar_value_wins_over_download() {
        let hits = Arc::new(AtomicU64::new(0));
        let route_hits = Arc::clone(&hits);
        let base = spawn_avatar_server(axum::Router::new().route(
            "/avatar.png",
            get(move || {
                let route_hits = Arc::clone(&route_hits);
                async move {
                    route_hits.fetch_add(1, Ordering::Relaxed);
                    avatar_png_response().await
                }
            }),
        ))
        .await;

        let (_app, router) = test_app("users", vec![github_config()]).await;
        let mut user = oauth_user("42", "explicit@example.com", "Explicit Avatar");
        user.avatar_url = format!("{base}/avatar.png");
        user.avatar_url_legacy = user.avatar_url.clone();
        let state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                ..TokenResponse::default()
            }),
            user: Some(user),
            ..MockState::default()
        });

        let request_body = json!({
            "provider": "github",
            "code": "code-explicit",
            "codeVerifier": "verifier-123",
            "redirectURL": "https://app.example.com/api/oauth2-redirect",
            "createData": {"avatar": "submitted.png"},
        })
        .to_string();
        let (status, body, _) = send_ext(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &request_body,
            Some(mock_client(&state)),
            Some(test_avatar_options()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let body = body.expect("body");
        assert_eq!(body["record"]["avatar"], json!("submitted.png"));
        assert_eq!(hits.load(Ordering::Relaxed), 0, "no download expected");
    }

    #[tokio::test]
    async fn auth_with_oauth2_removes_avatar_when_record_create_fails() {
        let base =
            spawn_avatar_server(axum::Router::new().route("/avatar.png", get(avatar_png_response)))
                .await;

        let (app, router) = test_app("users", vec![github_config()]).await;
        let mut user = oauth_user("42", "cleanup@example.com", "Cleanup Avatar");
        user.avatar_url = format!("{base}/avatar.png");
        user.avatar_url_legacy = user.avatar_url.clone();
        let state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                ..TokenResponse::default()
            }),
            user: Some(user),
            ..MockState::default()
        });

        // An explicit invalid email keeps the provider email from being used
        // and makes the record validation fail *after* the avatar was stored.
        let request_body = json!({
            "provider": "github",
            "code": "code-cleanup",
            "codeVerifier": "verifier-123",
            "redirectURL": "https://app.example.com/api/oauth2-redirect",
            "createData": {"email": "not-an-email"},
        })
        .to_string();
        let (status, body, _) = send_ext(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &request_body,
            Some(mock_client(&state)),
            Some(test_avatar_options()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");

        let collection = app.collection("users").expect("users");
        let record_dirs = app.config().data_dir.join("storage").join(&collection.id);
        let leftovers: Vec<_> = match std::fs::read_dir(&record_dirs) {
            Ok(entries) => entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name())
                .collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("read storage dir: {error}"),
        };
        assert!(
            leftovers.is_empty(),
            "avatar file should be cleaned up: {leftovers:?}"
        );
    }

    #[tokio::test]
    async fn auth_with_oauth2_keeps_url_for_non_file_avatar_field() {
        let (app, router) = test_app("users", vec![github_config()]).await;
        map_avatar_to_url_field(&app).await;

        let mut user = oauth_user("42", "urlfield@example.com", "URL Avatar");
        user.avatar_url = "https://avatars.example.com/u/42.png".to_owned();
        user.avatar_url_legacy = user.avatar_url.clone();
        let state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                ..TokenResponse::default()
            }),
            user: Some(user),
            ..MockState::default()
        });

        let (status, body, _) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &auth_body("github", "code-urlfield"),
            Some(mock_client(&state)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let body = body.expect("body");
        assert_eq!(
            body["record"]["avatarUrl"],
            json!("https://avatars.example.com/u/42.png")
        );
    }

    #[tokio::test]
    async fn auth_with_oauth2_existing_record_update_keeps_avatar() {
        let new_hits = Arc::new(AtomicU64::new(0));
        let route_hits = Arc::clone(&new_hits);
        let base = spawn_avatar_server(
            axum::Router::new()
                .route("/avatar.png", get(avatar_png_response))
                .route(
                    "/new.png",
                    get(move || {
                        let route_hits = Arc::clone(&route_hits);
                        async move {
                            route_hits.fetch_add(1, Ordering::Relaxed);
                            avatar_png_response().await
                        }
                    }),
                ),
        )
        .await;

        let (app, router) = test_app("users", vec![github_config()]).await;

        let mut first_user = oauth_user("42", "first@example.com", "First User");
        first_user.avatar_url = format!("{base}/avatar.png");
        first_user.avatar_url_legacy = first_user.avatar_url.clone();
        let first_state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                ..TokenResponse::default()
            }),
            user: Some(first_user),
            ..MockState::default()
        });
        let (status, first_body, _) = send_ext(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &auth_body("github", "code-first"),
            Some(mock_client(&first_state)),
            Some(test_avatar_options()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first_body:?}");
        let first_body = first_body.expect("body");
        let record_id = first_body["record"]["id"]
            .as_str()
            .expect("record id")
            .to_owned();
        let avatar = first_body["record"]["avatar"]
            .as_str()
            .expect("avatar filename")
            .to_owned();
        assert!(avatar.starts_with("avatar_"), "{avatar}");

        // Force the existing-record path: unverified with an empty email.
        let id = record_id.clone();
        app.db()
            .with_write(move |conn| {
                conn.execute(
                    "UPDATE users SET email = '', verified = 0 WHERE id = ?1",
                    [id],
                )
            })
            .await
            .expect("unverify record");

        let mut second_user = oauth_user("42", "restored@example.com", "Restored User");
        second_user.avatar_url = format!("{base}/new.png");
        second_user.avatar_url_legacy = second_user.avatar_url.clone();
        let second_state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                ..TokenResponse::default()
            }),
            user: Some(second_user),
            ..MockState::default()
        });
        let (status, second_body, _) = send_ext(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &auth_body("github", "code-second"),
            Some(mock_client(&second_state)),
            Some(test_avatar_options()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{second_body:?}");
        let second_body = second_body.expect("body");
        assert_eq!(second_body["meta"]["isNew"], json!(false));
        assert_eq!(second_body["record"]["id"], json!(record_id));
        assert_eq!(
            second_body["record"]["email"],
            json!("restored@example.com")
        );
        // PocketBase only maps the avatar on record creation, so the existing
        // file is neither replaced nor re-downloaded.
        assert_eq!(second_body["record"]["avatar"], json!(avatar));
        assert_eq!(new_hits.load(Ordering::Relaxed), 0);
    }

    /// Go forwards an empty `redirectURL` to the provider (and then omits
    /// `redirect_uri` from the token exchange); Ferrobase must not substitute
    /// `meta.appURL` here.
    #[tokio::test]
    async fn auth_with_oauth2_omits_redirect_uri_without_submitted_url() {
        let (_app, router) = test_app("users", vec![github_config()]).await;
        let state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                ..TokenResponse::default()
            }),
            user: Some(oauth_user("42", "oauth@example.com", "OAuth User")),
            ..MockState::default()
        });
        let body = json!({"provider": "github", "code": "code"});
        let (status, response_body, _) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &body.to_string(),
            Some(mock_client(&state)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response_body:?}");
        let seen_redirect = {
            let calls = state.calls.lock().unwrap();
            calls.as_ref().map(|calls| calls.redirect_url.clone())
        };
        assert_eq!(seen_redirect.as_deref(), Some(""));
    }

    #[tokio::test]
    async fn auth_with_oauth2_never_creates_superusers() {
        // Go's `pbSuperusersCollectionSaveExec` forces OAuth2 off for the
        // `_superusers` collection, so the endpoint can never create one.
        let (app, router) = test_app("_superusers", vec![github_config()]).await;
        let options = app
            .collection("_superusers")
            .expect("superusers collection")
            .options
            .as_auth()
            .expect("auth options")
            .clone();
        assert!(
            !options.oauth2.enabled,
            "superuser OAuth2 must stay disabled"
        );
        assert_eq!(options.oauth2.providers, None);
        assert!(options.password_auth.enabled);

        let state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                ..TokenResponse::default()
            }),
            user: Some(oauth_user("42", "oauth@example.com", "OAuth User")),
            ..MockState::default()
        });
        let (status, body, _) = send(
            &router,
            Method::POST,
            "/api/collections/_superusers/auth-with-oauth2",
            "application/json",
            &auth_body("github", "code"),
            Some(mock_client(&state)),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let body = body.expect("body");
        assert_eq!(body["message"], json!(OAUTH2_DISABLED));
    }

    #[tokio::test]
    async fn auth_with_oauth2_rejects_duplicate_email() {
        let (_app, router) = test_app("users", vec![github_config()]).await;
        // Pre-create a record that is *not* found by email (it has none) but
        // occupies the primary key supplied through createData.
        let state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                ..TokenResponse::default()
            }),
            user: Some(oauth_user("42", "oauth@example.com", "OAuth User")),
            ..MockState::default()
        });
        let first = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &auth_body("github", "code-1"),
            Some(mock_client(&state)),
        )
        .await;
        assert_eq!(first.0, StatusCode::OK);
        let existing_id = first.1.unwrap()["record"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        // A different provider account that submits the same record id.
        let state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                ..TokenResponse::default()
            }),
            user: Some(oauth_user("99", "other@example.com", "Other")),
            ..MockState::default()
        });
        let body = json!({
            "provider": "github",
            "code": "code-2",
            "createData": {"id": existing_id},
        });
        let (status, body, _) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &body.to_string(),
            Some(mock_client(&state)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let body = body.expect("body");
        assert_eq!(body["message"], json!("Failed to create record."));
    }

    // -- /api/oauth2-redirect --------------------------------------------

    fn subscribe_client(app: &App, state: &str) -> Arc<Client> {
        let client = Arc::new(Client::with_id(state));
        client.subscribe([OAUTH2_TOPIC]);
        // `register` returns the previously registered client with this id.
        let _ = app.realtime_broker().register(Arc::clone(&client));
        client
    }

    #[tokio::test]
    async fn redirect_requires_state() {
        let (_app, router) = test_app("users", vec![]).await;
        let (status, body, location) = send(
            &router,
            Method::GET,
            "/api/oauth2-redirect?code=123",
            "application/json",
            "",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
        assert!(location.unwrap().contains("/oauth2-redirect-failure"));
        assert!(body.is_none());
    }

    #[tokio::test]
    async fn redirect_unknown_state_fails() {
        let (_app, router) = test_app("users", vec![]).await;
        let (status, _, location) = send(
            &router,
            Method::GET,
            "/api/oauth2-redirect?code=123&state=missing",
            "application/json",
            "",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
        assert!(location.unwrap().contains("/oauth2-redirect-failure"));
    }

    #[tokio::test]
    async fn redirect_discarded_client_fails() {
        let (app, router) = test_app("users", vec![]).await;
        let client = subscribe_client(&app, "state-discarded");
        client.discard();

        let (status, _, location) = send(
            &router,
            Method::GET,
            "/api/oauth2-redirect?code=123&state=state-discarded",
            "application/json",
            "",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
        assert!(location.unwrap().contains("/oauth2-redirect-failure"));
    }

    #[tokio::test]
    async fn redirect_client_without_subscription_fails() {
        let (app, router) = test_app("users", vec![]).await;
        let client = Arc::new(Client::with_id("state-plain"));
        let _ = app.realtime_broker().register(client);

        let (status, _, location) = send(
            &router,
            Method::GET,
            "/api/oauth2-redirect?code=123&state=state-plain",
            "application/json",
            "",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
        assert!(location.unwrap().contains("/oauth2-redirect-failure"));
    }

    #[tokio::test]
    async fn redirect_relays_payload_to_oauth2_client() {
        let (app, router) = test_app("users", vec![]).await;
        let client = subscribe_client(&app, "state-ok");
        let mut receiver = client.take_receiver().expect("receiver");

        let (status, _, location) = send(
            &router,
            Method::GET,
            "/api/oauth2-redirect?code=abc&state=state-ok",
            "application/json",
            "",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
        assert!(location.unwrap().contains("/oauth2-redirect-success"));

        let message = receiver.try_recv().expect("relayed message");
        assert_eq!(message.name, OAUTH2_TOPIC);
        let payload: Value = serde_json::from_slice(&message.data).unwrap();
        assert_eq!(payload["state"], json!("state-ok"));
        assert_eq!(payload["code"], json!("abc"));
        assert!(payload.get("error").is_none());
        assert!(!client.has_subscription(OAUTH2_TOPIC));
    }

    #[tokio::test]
    async fn redirect_post_uses_see_other() {
        let (app, router) = test_app("users", vec![]).await;
        let client = subscribe_client(&app, "state-post");
        let mut receiver = client.take_receiver().expect("receiver");

        let (status, _, location) = send(
            &router,
            Method::POST,
            "/api/oauth2-redirect",
            "application/x-www-form-urlencoded",
            "code=abc&state=state-post",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert!(location.unwrap().contains("/oauth2-redirect-success"));

        let message = receiver.try_recv().expect("relayed message");
        let payload: Value = serde_json::from_slice(&message.data).unwrap();
        assert_eq!(payload["code"], json!("abc"));
    }

    #[tokio::test]
    async fn redirect_provider_error_is_relayed_then_fails() {
        let (app, router) = test_app("users", vec![]).await;
        let client = subscribe_client(&app, "state-error");
        let mut receiver = client.take_receiver().expect("receiver");

        let (status, _, location) = send(
            &router,
            Method::GET,
            "/api/oauth2-redirect?code=abc&error=denied&state=state-error",
            "application/json",
            "",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
        assert!(location.unwrap().contains("/oauth2-redirect-failure"));

        let message = receiver.try_recv().expect("relayed message");
        let payload: Value = serde_json::from_slice(&message.data).unwrap();
        assert_eq!(payload["error"], json!("denied"));
    }

    #[tokio::test]
    async fn redirect_ip_mismatch_fails() {
        let (app, router) = test_app("users", vec![]).await;
        let client = subscribe_client(&app, "state-ip");
        client.set_metadata(CLIENT_IP_METADATA_KEY, json!("203.0.113.9"));

        let (status, _, location) = send(
            &router,
            Method::GET,
            "/api/oauth2-redirect?code=abc&state=state-ip",
            "application/json",
            "",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
        assert!(location.unwrap().contains("/oauth2-redirect-failure"));
    }

    #[tokio::test]
    async fn redirect_accepts_matching_proxy_ip() {
        let (app, _router) = test_app("users", vec![]).await;
        let mut settings = (*app.settings()).clone();
        settings.trusted_proxy.headers = vec!["X-Forwarded-For".to_owned()];
        app.save_settings(settings).await.expect("trusted proxy");
        let router = crate::router::router(Arc::clone(&app));

        let client = subscribe_client(&app, "state-proxy");
        client.set_metadata(CLIENT_IP_METADATA_KEY, json!("203.0.113.9"));

        let request = HttpRequest::builder()
            .method(Method::GET)
            .uri("/api/oauth2-redirect?code=abc&state=state-proxy")
            .header("x-forwarded-for", "203.0.113.9")
            .body(Body::empty())
            .unwrap();
        // The default trusted proxy headers include `X-Forwarded-For`.
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .unwrap()
            .to_owned();
        assert!(location.contains("/oauth2-redirect-success"));
    }

    // -- user-info mapping ------------------------------------------------

    #[test]
    fn maps_github_user_info() {
        let body = json!({
            "id": 42,
            "login": "octocat",
            "name": "The Octocat",
            "avatar_url": "https://avatars.example.com/u/42",
            "email": "octocat@example.com"
        });
        let user = map_user_info("github", &body, &TokenResponse::default());
        assert_eq!(user.id, "42");
        assert_eq!(user.name, "The Octocat");
        assert_eq!(user.username, "octocat");
        assert_eq!(user.avatar_url, "https://avatars.example.com/u/42");
        assert_eq!(user.avatar_url_legacy, user.avatar_url);
        // Go ignores the userinfo email and re-fetches the verified primary
        // address from `/user/emails`; `map_user_info` must therefore drop it.
        assert_eq!(user.email, "");
        assert_eq!(user.raw_user.get("login").unwrap(), "octocat");
    }

    #[test]
    fn maps_token_expiry() {
        let token = TokenResponse {
            access_token: "at".to_owned(),
            expires_in: Some(3600),
            ..TokenResponse::default()
        };
        let user = map_user_info("google", &json!({"id": "1"}), &token);
        let expiry = user.expiry.expect("expiry");
        assert!(expiry.ends_with('Z'));
        assert_eq!(expiry.len(), "2026-01-01 00:00:00.000Z".len());
    }

    #[test]
    fn maps_nested_and_picture_profiles() {
        let twitter = json!({
            "data": {
                "id": "7",
                "name": "Twitter User",
                "username": "twuser",
                "profile_image_url": "https://img.example.com/t.png"
            }
        });
        let user = map_user_info("twitter", &twitter, &TokenResponse::default());
        assert_eq!(user.id, "7");
        assert_eq!(user.username, "twuser");
        assert_eq!(user.avatar_url, "https://img.example.com/t.png");

        let facebook = json!({
            "id": "8",
            "name": "FB User",
            "picture": {"data": {"url": "https://img.example.com/f.png"}}
        });
        let user = map_user_info("facebook", &facebook, &TokenResponse::default());
        assert_eq!(user.id, "8");
        assert_eq!(user.avatar_url, "https://img.example.com/f.png");
    }

    #[test]
    fn maps_id_token_claims() {
        // The mapper receives the already-verified claims as its body; it must
        // never pull identity/email out of an arbitrary id_token on its own.
        let claims = json!({
            "sub": "1234567890",
            "name": "Apple User",
            "email": "apple@example.com",
            "email_verified": true,
            "picture": "https://img.example.com/a.png"
        });
        let user = map_user_info("apple", &claims, &TokenResponse::default());
        assert_eq!(user.id, "1234567890");
        assert_eq!(user.name, "Apple User");
        assert_eq!(user.email, "apple@example.com");
        assert_eq!(user.avatar_url, "https://img.example.com/a.png");
    }

    /// W8: Go's OIDC `FetchAuthUser` decodes the standard claims into typed
    /// strings, so a numeric/boolean/object claim is a user-fetch error instead
    /// of being stringified. `email_verified` stays `any` (`cast.ToBool`) and
    /// only OIDC providers are affected — GitHub's integer `id` still maps.
    #[tokio::test]
    async fn fetch_user_rejects_non_string_oidc_claims() {
        let base = spawn_mock_provider(|_base| {
            axum::Router::new()
                .route(
                    "/oidc/sub",
                    get(|| async {
                        axum::Json(json!({
                            "sub": 12345,
                            "name": "Typed Id User",
                            "email": "typed@example.com",
                            "email_verified": true,
                        }))
                    }),
                )
                .route(
                    "/oidc/name",
                    get(|| async {
                        axum::Json(json!({
                            "sub": "oidc-user",
                            "name": ["not", "a", "string"],
                        }))
                    }),
                )
                .route(
                    "/oidc/email",
                    get(|| async {
                        axum::Json(json!({
                            "sub": "oidc-user",
                            "email": false,
                        }))
                    }),
                )
                .route(
                    "/oidc/ok",
                    get(|| async {
                        axum::Json(json!({
                            "sub": "oidc-user",
                            "name": "String Claims User",
                            "preferred_username": "string-claims",
                            "picture": null,
                            "email": "string-claims@example.com",
                            // `email_verified` is `any` in Go: the string is cast.
                            "email_verified": "true",
                        }))
                    }),
                )
        })
        .await;

        let mut config = github_config();
        config.name = "oidc".to_owned();
        for (path, claim) in [
            ("/oidc/sub", "sub"),
            ("/oidc/name", "name"),
            ("/oidc/email", "email"),
        ] {
            config.user_info_url = format!("{base}{path}");
            let provider = provider_from_config(&config).expect("oidc provider");
            let error = ReqwestOAuth2Client
                .fetch_user(
                    &provider,
                    &TokenResponse {
                        access_token: "access".to_owned(),
                        ..TokenResponse::default()
                    },
                )
                .await
                .expect_err("a non-string OIDC claim must fail the user fetch");
            assert!(error.contains(claim), "{path}: {error}");
        }

        config.user_info_url = format!("{base}/oidc/ok");
        let provider = provider_from_config(&config).expect("oidc provider");
        let user = ReqwestOAuth2Client
            .fetch_user(
                &provider,
                &TokenResponse {
                    access_token: "access".to_owned(),
                    ..TokenResponse::default()
                },
            )
            .await
            .expect("string claims stay valid");
        assert_eq!(user.id, "oidc-user");
        assert_eq!(user.email, "string-claims@example.com");

        // Non-OIDC providers keep their own typed mapping (GitHub's `id` is an
        // `int64` in Go and becomes the decimal provider id string).
        let github = map_user_info(
            "github",
            &json!({"id": 424242, "login": "githubuser"}),
            &TokenResponse::default(),
        );
        assert_eq!(github.id, "424242");
    }

    #[test]
    fn map_user_info_never_trusts_a_raw_id_token() {
        let payload = json!({
            "sub": "forged-id",
            "email": "forged@example.com",
            "email_verified": true,
        });
        let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
        let token = TokenResponse {
            access_token: "at".to_owned(),
            id_token: Some(format!("header.{encoded}.signature")),
            ..TokenResponse::default()
        };
        let user = map_user_info("apple", &json!({"sub": "body-id"}), &token);
        assert_eq!(user.id, "body-id");
        assert_eq!(user.email, "");
    }

    /// Apple's identity is only accepted after its id_token signature, issuer,
    /// audience and expiry were verified (third-round F2: no unverified
    /// id_token email).
    #[tokio::test]
    async fn apple_id_token_is_verified_against_jwks() {
        let base = spawn_mock_provider(|_base| {
            axum::Router::new().route("/jwks", get(|| async { axum::Json(microsoft_jwks()) }))
        })
        .await;
        let mut config = github_config();
        config.name = "apple".to_owned();
        config.user_info_url = String::new();
        config.extra = json!({"jwksURL": format!("{base}/jwks")})
            .as_object()
            .cloned()
            .expect("extra object");
        let provider = provider_from_config(&config).expect("apple provider");
        let token_for = |claims: Value| TokenResponse {
            access_token: "access".to_owned(),
            id_token: Some(sign_microsoft_id_token(&claims)),
            ..TokenResponse::default()
        };
        let now = ferrobase_auth::now_unix();
        let claims = json!({
            "iss": APPLE_ISSUER,
            "aud": "client-id",
            "sub": "apple-sub",
            "name": "Apple User",
            "email": "apple@example.com",
            "email_verified": true,
            "iat": now,
            "exp": now + 3600,
        });

        let user = ReqwestOAuth2Client
            .fetch_user(&provider, &token_for(claims.clone()))
            .await
            .expect("verified Apple id_token");
        assert_eq!(user.id, "apple-sub");
        assert_eq!(user.email, "apple@example.com");

        // Tampered signature.
        let mut tampered = token_for(claims.clone());
        let id_token = tampered.id_token.clone().expect("id_token");
        let (body, signature) = id_token.rsplit_once('.').expect("jwt segments");
        let flipped = if signature.starts_with('A') { 'B' } else { 'A' };
        tampered.id_token = Some(format!("{body}.{flipped}{}", &signature[1..]));
        assert!(
            ReqwestOAuth2Client
                .fetch_user(&provider, &tampered)
                .await
                .is_err()
        );

        // Wrong audience.
        let mut wrong_aud = claims.clone();
        wrong_aud["aud"] = json!("someone-else");
        assert!(
            ReqwestOAuth2Client
                .fetch_user(&provider, &token_for(wrong_aud))
                .await
                .is_err()
        );

        // Wrong issuer.
        let mut wrong_iss = claims.clone();
        wrong_iss["iss"] = json!("https://evil.example.com");
        assert!(
            ReqwestOAuth2Client
                .fetch_user(&provider, &token_for(wrong_iss))
                .await
                .is_err()
        );

        // Expired.
        let mut expired = claims;
        expired["exp"] = json!(1);
        expired["iat"] = json!(1);
        assert!(
            ReqwestOAuth2Client
                .fetch_user(&provider, &token_for(expired))
                .await
                .is_err()
        );
    }

    // -- Apple name forwarding -------------------------------------------

    #[test]
    fn apple_name_store_roundtrip_and_truncation() {
        store_apple_name(
            "code-roundtrip",
            r#"{"name":{"firstName":"Ada","lastName":"Lovelace"}}"#,
        )
        .unwrap();
        assert_eq!(
            take_apple_name("code-roundtrip").as_deref(),
            Some("Ada Lovelace")
        );
        // The entry is one-shot.
        assert!(take_apple_name("code-roundtrip").is_none());

        let long = format!(
            r#"{{"name":{{"firstName":"{}","lastName":"x"}}}}"#,
            "a".repeat(200)
        );
        store_apple_name("code-long", &long).unwrap();
        let stored = take_apple_name("code-long").expect("stored name");
        assert!(stored.len() <= 150);

        store_apple_name("code-empty", r#"{"name":{"firstName":"","lastName":""}}"#).unwrap();
        assert!(take_apple_name("code-empty").is_none());
    }

    #[test]
    fn provider_from_config_applies_overrides() {
        let mut config = github_config();
        config.pkce = Some(false);
        config.display_name = "My GitHub".to_owned();
        let provider = provider_from_config(&config).expect("provider");
        assert_eq!(provider.client_id, "client-id");
        assert_eq!(provider.client_secret, "client-secret");
        assert_eq!(provider.display_name, "My GitHub");
        assert!(!provider.pkce);

        let mut unknown = github_config();
        unknown.name = "myspace".to_owned();
        assert!(provider_from_config(&unknown).is_err());
    }

    /// Blocker AUTH-10: an unverified provider email must never be trusted
    /// (otherwise an attacker can claim an existing local account).
    #[test]
    fn oidc_email_is_only_trusted_when_verified() {
        let email = |provider: &str, body: &Value| {
            map_user_info(provider, body, &TokenResponse::default()).email
        };

        assert_eq!(
            email("oidc", &json!({"sub": "1", "email": "a@example.com"})),
            ""
        );
        assert_eq!(
            email(
                "oidc",
                &json!({"sub": "1", "email": "a@example.com", "email_verified": false})
            ),
            ""
        );
        assert_eq!(
            email(
                "oidc",
                &json!({"sub": "1", "email": "a@example.com", "email_verified": "0"})
            ),
            ""
        );
        assert_eq!(
            email(
                "oidc",
                &json!({"sub": "1", "email": "a@example.com", "email_verified": true})
            ),
            "a@example.com"
        );
        // `spf13/cast.ToBool` also accepts the "true"/"1" strings.
        assert_eq!(
            email(
                "oidc",
                &json!({"sub": "1", "email": "a@example.com", "email_verified": "true"})
            ),
            "a@example.com"
        );
        assert_eq!(
            email("oidc2", &json!({"sub": "1", "email": "a@example.com"})),
            ""
        );
        assert_eq!(
            email(
                "oidc3",
                &json!({"sub": "1", "email": "a@example.com", "email_verified": true})
            ),
            "a@example.com"
        );
    }

    #[test]
    fn provider_specific_email_trust_flags() {
        let email = |provider: &str, body: &Value| {
            map_user_info(provider, body, &TokenResponse::default()).email
        };

        // Google/Apple/LiveChat use the same `email_verified` flag.
        for provider in ["google", "apple", "livechat"] {
            assert_eq!(
                email(provider, &json!({"sub": "1", "email": "a@example.com"})),
                "",
                "{provider} must not trust an unverified email"
            );
            assert_eq!(
                email(
                    provider,
                    &json!({"sub": "1", "email": "a@example.com", "email_verified": true})
                ),
                "a@example.com"
            );
        }

        // Kakao requires both `is_email_valid` and `is_email_verified`.
        let kakao = json!({
            "id": 1,
            "kakao_account": {"email": "a@example.com", "is_email_valid": true, "is_email_verified": false}
        });
        assert_eq!(email("kakao", &kakao), "");
        let kakao = json!({
            "id": 1,
            "kakao_account": {"email": "a@example.com", "is_email_valid": true, "is_email_verified": true}
        });
        assert_eq!(email("kakao", &kakao), "a@example.com");

        // GitLab only uses `confirmed_at`.
        assert_eq!(
            email("gitlab", &json!({"id": 1, "email": "a@example.com"})),
            ""
        );
        assert_eq!(
            email(
                "gitlab",
                &json!({"id": 1, "email": "a@example.com", "confirmed_at": "2024-01-01T00:00:00Z"})
            ),
            "a@example.com"
        );

        // Patreon nests the flag under `data.attributes`.
        assert_eq!(
            email(
                "patreon",
                &json!({"data": {"attributes": {"email": "a@example.com", "is_email_verified": false}}})
            ),
            ""
        );

        // GitHub/Bitbucket/Gitea ignore the userinfo email entirely (they
        // re-fetch the verified primary address from `/emails`).
        for provider in ["github", "bitbucket", "gitea"] {
            assert_eq!(
                email(provider, &json!({"id": 1, "email": "a@example.com"})),
                "",
                "{provider} must ignore the userinfo email"
            );
        }

        // Discord trusts a flat `email` only when `verified` is truthy.
        assert_eq!(
            email(
                "discord",
                &json!({"id": "1", "email": "a@example.com", "verified": false})
            ),
            ""
        );
        assert_eq!(
            email(
                "discord",
                &json!({"id": "1", "email": "a@example.com", "verified": true})
            ),
            "a@example.com"
        );

        // monday.com nests both the address and the flag under `data.me`.
        assert_eq!(
            email(
                "monday",
                &json!({"data": {"me": {"email": "a@example.com", "is_verified": false}}})
            ),
            ""
        );
        assert_eq!(
            email(
                "monday",
                &json!({"data": {"me": {"email": "a@example.com", "is_verified": true}}})
            ),
            "a@example.com"
        );

        // WakaTime nests `is_email_confirmed` under `data`.
        assert_eq!(
            email(
                "wakatime",
                &json!({"data": {"email": "a@example.com", "is_email_confirmed": false}})
            ),
            ""
        );
        assert_eq!(
            email(
                "wakatime",
                &json!({"data": {"email": "a@example.com", "is_email_confirmed": true}})
            ),
            "a@example.com"
        );

        // Provider-specific email keys are mapped before the trust gate.
        assert_eq!(
            email("box", &json!({"id": "1", "login": "a@example.com"})),
            "a@example.com"
        );
        assert_eq!(
            email(
                "yandex",
                &json!({"id": "1", "default_email": "a@example.com"})
            ),
            "a@example.com"
        );
        assert_eq!(
            email(
                "twitter",
                &json!({"data": {"id": "1", "confirmed_email": "a@example.com"}})
            ),
            "a@example.com"
        );
        assert_eq!(
            email(
                "twitch",
                &json!({"data": [{"id": "1", "email": "a@example.com"}]})
            ),
            "a@example.com"
        );
        assert_eq!(
            email(
                "notion",
                &json!({"bot": {"owner": {"user": {"person": {"email": "a@example.com"}}}}})
            ),
            "a@example.com"
        );

        // `gitee` trusts a syntactically valid public primary email only.
        assert_eq!(
            email("gitee", &json!({"id": 1, "email": "not-an-email"})),
            ""
        );
        assert_eq!(
            email("gitee", &json!({"id": 1, "email": "a@example.com"})),
            "a@example.com"
        );

        // Unknown/unmapped providers are denied by default (finding F2).
        for provider in ["myspace", "lark", "spotify", "strava", "trakt", "vk", ""] {
            assert_eq!(
                email(provider, &json!({"id": "1", "email": "a@example.com"})),
                "",
                "{provider:?} must not trust an unverified userinfo email"
            );
        }
    }

    #[test]
    fn every_bundled_provider_has_an_explicit_email_trust_policy() {
        for provider in ferrobase_auth::oauth2::names() {
            assert!(
                provider_email_trust(provider).is_some()
                    || matches!(
                        provider,
                        "instagram2"
                            | "lark"
                            | "planningcenter"
                            | "spotify"
                            | "strava"
                            | "trakt"
                            | "vk"
                    ),
                "{provider} needs an explicit email trust rule"
            );
        }
    }

    /// Builds a provider whose user-info endpoint points at a local mock.
    fn mock_provider(name: &str, user_info_url: String) -> OAuth2Provider {
        let mut config = github_config();
        config.name = name.to_owned();
        config.user_info_url = user_info_url;
        provider_from_config(&config).expect("provider")
    }

    /// Real HTTP probe of the provider user-info + `/emails` flow through
    /// [`ReqwestOAuth2Client`]: a Discord payload with `verified:false` (and a
    /// Gitea payload whose userinfo email is arbitrary) must never populate the
    /// auth email; only a verified primary address may.
    #[tokio::test]
    async fn discord_unverified_and_gitea_fetched_email_mocks() {
        let base = spawn_avatar_server(
            axum::Router::new()
                .route(
                    "/discord",
                    get(|| async {
                        axum::Json(json!({
                            "id": "d1",
                            "email": "victim@example.com",
                            "verified": false,
                        }))
                    }),
                )
                .route(
                    "/gitea/user",
                    get(|| async {
                        axum::Json(json!({
                            "id": 7,
                            "login": "gitea-user",
                            "email": "victim@example.com",
                            "active": true,
                        }))
                    }),
                )
                .route(
                    "/gitea/user/emails",
                    get(|| async {
                        axum::Json(json!([
                            {"email": "attacker@example.com", "verified": true, "primary": false},
                            {"email": "owner@example.com", "verified": true, "primary": true},
                        ]))
                    }),
                )
                .route(
                    "/gitea-unverified/user",
                    get(|| async {
                        axum::Json(json!({"id": 8, "login": "u", "email": "victim@example.com", "active": true}))
                    }),
                )
                .route(
                    "/gitea-unverified/user/emails",
                    get(|| async {
                        axum::Json(json!([
                            {"email": "victim@example.com", "verified": false, "primary": true},
                        ]))
                    }),
                ),
        )
        .await;

        let client = ReqwestOAuth2Client;
        let token = TokenResponse {
            access_token: "access".to_owned(),
            ..TokenResponse::default()
        };

        let discord = mock_provider("discord", format!("{base}/discord"));
        let user = client.fetch_user(&discord, &token).await.expect("discord");
        assert_eq!(
            user.email, "",
            "an unverified Discord email must not be trusted"
        );

        let gitea = mock_provider("gitea", format!("{base}/gitea/user"));
        let user = client.fetch_user(&gitea, &token).await.expect("gitea");
        assert_eq!(
            user.email, "owner@example.com",
            "gitea must use the verified primary email, not userinfo"
        );

        let gitea_unverified = mock_provider("gitea", format!("{base}/gitea-unverified/user"));
        let user = client
            .fetch_user(&gitea_unverified, &token)
            .await
            .expect("gitea unverified");
        assert_eq!(
            user.email, "",
            "an unverified Gitea primary email must not be trusted"
        );
    }

    // -- second-round findings: provider identity + hardened id_token ----

    /// Test RSA key (RS256) used only to sign mock Microsoft id_tokens.
    const MICROSOFT_TEST_PRIVATE_KEY: &str = r#"-----BEGIN PRIVATE KEY-----
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQCg3+8MWUjEpWTi
bMxHuHFEj8X5suwA1681lKQc+BmpmB0AV8o8Dtd/8qpFoVH8D6H8Zp9ymorsdMpa
MkEz+PDpebwcbSRLQrGBmha7N//7pdSwLQyxNa+IMC8rzQieGAT14XIFlEBTBcei
l3fwfONZvHwKnlY1iTfF8JdgcXq1dgAvA8hAWlcpz8azhfkjRxINjv+ILVtJSz7T
7E5cA4NetvnSNsaRN17lJse440pRb+zO9vQEeQqulq8OUxEY11a7a4uqTRPwM+yz
lH+Mvgo3yOzC1/mbIziRITBQWihZ/dG+FVU6VsytyRzQgE5E9PeaOjvdme4x4HmR
CF+NRdkbAgMBAAECggEAGwWCIZDdqCofx+h+Z42TePCtUEO9YGbaByXwau1BYjsq
o+QbE/tqNxOLhiaSnsQBcWPLZHSQ4Sa81mmaiiBGVvEbp6qtbfbF2f8H0mqVlK9G
ClGG0D00PqvZQIIv8F4YdzRm8oj0RP2zipvmiX5wsaH3M9FkqZlixNykkI5/Dft/
z0ACEmL4gZx3H1CHOKIsOMlv7v3tB+mA0hUtrtDBJ3fMKdp8ZpojG6hhRM8K96I6
sXqxjBDDu2pUfjc/SKxZoEYy5IkmJYdpetzSXFLzWN6fjBKVLo97FUUbCxXb3upO
ylj1nFkMnf0y6ngjiFdm44MkqAGMN5jXZtUnNxPYAQKBgQDT8erRvFWEkPsIN64D
s/KkmR4JAETZnjm1Y8fGGEm+MU/BmHBiZJSnqJbuSoiJQ1M0LTYmAQtPLaE3585A
c5WcugOvxQJCr4/7nlORgc3B42tc1RBN1k7udmJopKET9rkq7Kvnbt3dAWUO/iJJ
NpC2ppcJT9VtuHTjvMp9A/OarQKBgQDCUHNZzxB57qs9F/Habl39MzGBICTgycze
YL9UFCJUPfBwAFFonTpNzKq2JcoD4GjyOFNWyVQQDsV3sicbEOSmXPHU8seXm9wm
nIyHgSQC2GmlQvCScKC3Y6vLwmZQLwgNx46jn/f7ye4UV1HJgpo5oMyuktUl19By
HZ/KcCJD5wKBgQCFw37iVCzc9+uXahzHdYDEZWbRY3wQpI3jb1AcNCQGh3TAyIbV
colnrz1is2OszfLrUUWFgs8yb6f6crB3ePuJ6NR+0KX2lHsY4Pn5MaU8o12VP1uE
5Kb4VXsSdCS9Rs/iyXBNJmmcHE89wSK+dlOrE0TruZkIIIyVVwetExtiGQKBgEGj
X3PE6HHn11xJzF7WzVUMh/pwW0S7pkKwN7E1I+uFCMUstlM6WUmSi1AAL99jXNAF
itFULNtHwhiOy3rvF+3Ck8Y1RIrIEXPRif7z9rAnXnh+xjkRZpjMSGoJ/vmzCWtu
L5bCIMijC5M/c9c4ENTKppmJ7ApefoEt1J5Thp+dAoGAIHuLwv0lTs8UaKM+KUIC
n1uYUZwb5wYLM9aJB617XQCHwvV7KHePDI3dQCxdRY65JVORnr1VMxa0o3/iGBQl
CU6BcuuUskg1r3hGWozGbtq8PlXdHeDGNeSFLNgMKhT7eQ3+dz5JvmYa2jRX7cYt
xBIxbnKQPneuNsgnbv68Jhc=
-----END PRIVATE KEY-----"#;

    const MICROSOFT_TEST_JWK_N: &str = "AKDf7wxZSMSlZOJszEe4cUSPxfmy7ADXrzWUpBz4GamYHQBXyjwO13_yqkWhUfwPofxmn3Kaiux0yloyQTP48Ol5vBxtJEtCsYGaFrs3__ul1LAtDLE1r4gwLyvNCJ4YBPXhcgWUQFMFx6KXd_B841m8fAqeVjWJN8Xwl2BxerV2AC8DyEBaVynPxrOF-SNHEg2O_4gtW0lLPtPsTlwDg162-dI2xpE3XuUmx7jjSlFv7M729AR5Cq6Wrw5TERjXVrtri6pNE_Az7LOUf4y-CjfI7MLX-ZsjOJEhMFBaKFn90b4VVTpWzK3JHNCATkT095o6O92Z7jHgeZEIX41F2Rs";
    const MICROSOFT_TEST_JWK_E: &str = "AQAB";
    const MICROSOFT_TEST_KID: &str = "test-key-1";

    /// Spawns a local mock provider server, exposing its base URL to the route
    /// builders (the JWKS/discovery documents reference it).
    async fn spawn_mock_provider<F>(build: F) -> String
    where
        F: FnOnce(String) -> axum::Router,
    {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind mock provider");
        let address = listener.local_addr().expect("mock provider address");
        let base = format!("http://{address}");
        let router = build(base.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        base
    }

    fn microsoft_jwks() -> Value {
        json!({
            "keys": [{
                "kty": "RSA",
                "use": "sig",
                "alg": "RS256",
                "kid": MICROSOFT_TEST_KID,
                "n": MICROSOFT_TEST_JWK_N,
                "e": MICROSOFT_TEST_JWK_E,
            }]
        })
    }

    fn sign_microsoft_id_token(claims: &Value) -> String {
        let key = jsonwebtoken::EncodingKey::from_rsa_pem(MICROSOFT_TEST_PRIVATE_KEY.as_bytes())
            .expect("test RSA key");
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
        header.kid = Some(MICROSOFT_TEST_KID.to_owned());
        jsonwebtoken::encode(&header, claims, &key).expect("sign id_token")
    }

    fn microsoft_claims(client_id: &str, issuer: &str, extra: Value) -> Value {
        let now = ferrobase_auth::now_unix();
        let mut claims = json!({
            "iss": issuer,
            "aud": client_id,
            "sub": "microsoft-sub-1",
            "exp": now + 3600,
            "iat": now,
        });
        if let (Some(claims), Value::Object(extra)) = (claims.as_object_mut(), extra) {
            for (key, value) in extra {
                claims.insert(key, value);
            }
        }
        claims
    }

    fn microsoft_config(base: &str, extra: Value) -> OAuth2ProviderConfig {
        OAuth2ProviderConfig {
            pkce: None,
            name: "microsoft".to_owned(),
            client_id: "client-id".to_owned(),
            client_secret: "client-secret".to_owned(),
            auth_url: "https://login.microsoftonline.com/common/oauth2/v2.0/authorize".to_owned(),
            token_url: "https://login.microsoftonline.com/common/oauth2/v2.0/token".to_owned(),
            user_info_url: format!("{base}/graph/me"),
            display_name: String::new(),
            extra: extra.as_object().cloned().unwrap_or_default(),
        }
    }

    /// H1: every `idTokenEmailClaim` enum value selects the documented claim,
    /// and no value ever falls back to Graph's mutable `mail`.
    #[tokio::test]
    async fn microsoft_id_token_email_claim_modes_use_verified_claims() {
        let issuer = "https://login.microsoftonline.com/tenant-id/v2.0";
        let base = spawn_mock_provider(|base| {
            let jwks_url = format!("{base}/jwks");
            axum::Router::new()
                .route(
                    "/graph/me",
                    get(|| async {
                        axum::Json(json!({
                            "id": "graph-id",
                            "displayName": "Graph User",
                            // Graph's mutable mail: must never be used when hardened.
                            "mail": "graph@contoso.com",
                        }))
                    }),
                )
                .route("/jwks", get(|| async { axum::Json(microsoft_jwks()) }))
                .route(
                    "/discovery/.well-known/openid-configuration",
                    get(move || {
                        let jwks_url = jwks_url.clone();
                        async move { axum::Json(json!({ "jwks_uri": jwks_url })) }
                    }),
                )
        })
        .await;

        let client = ReqwestOAuth2Client;
        let token_for = |claims: Value| TokenResponse {
            access_token: "access".to_owned(),
            id_token: Some(sign_microsoft_id_token(&claims)),
            ..TokenResponse::default()
        };

        // verified_primary_email wins over the raw email claim.
        let provider = provider_from_config(&microsoft_config(
            &base,
            json!({
                "idTokenEmailClaim": "verified_primary_email",
                "jwksURL": format!("{base}/jwks"),
            }),
        ))
        .expect("microsoft provider");
        assert!(
            provider.scopes.iter().any(|scope| scope == "openid"),
            "idTokenEmailClaim must request the openid scope (Go SetExtra)"
        );
        let claims = microsoft_claims(
            "client-id",
            issuer,
            json!({
                "verified_primary_email": "primary@contoso.com",
                "email": "other@contoso.com",
            }),
        );
        let user = client
            .fetch_user(&provider, &token_for(claims))
            .await
            .expect("verified_primary_email");
        assert_eq!(user.id, "graph-id");
        assert_eq!(user.email, "primary@contoso.com");
        assert_ne!(user.email, "graph@contoso.com");

        // `email` uses the raw claim, not Graph mail.
        let provider = provider_from_config(&microsoft_config(
            &base,
            json!({"idTokenEmailClaim": "email", "jwksURL": format!("{base}/jwks")}),
        ))
        .expect("microsoft provider");
        let claims = microsoft_claims(
            "client-id",
            issuer,
            json!({
                "verified_primary_email": "primary@contoso.com",
                "email": "claim@contoso.com",
            }),
        );
        let user = client
            .fetch_user(&provider, &token_for(claims))
            .await
            .expect("email");
        assert_eq!(user.email, "claim@contoso.com");

        // `email_and_xms_edov` requires a truthy `xms_edov`.
        let provider = provider_from_config(&microsoft_config(
            &base,
            json!({
                "idTokenEmailClaim": "email_and_xms_edov",
                "jwksURL": format!("{base}/jwks"),
            }),
        ))
        .expect("microsoft provider");
        let claims = microsoft_claims(
            "client-id",
            issuer,
            json!({"email": "edov@contoso.com", "xms_edov": false}),
        );
        let user = client
            .fetch_user(&provider, &token_for(claims))
            .await
            .expect("email_and_xms_edov false");
        assert_eq!(
            user.email, "",
            "xms_edov=false must not expose the email claim"
        );
        let claims = microsoft_claims(
            "client-id",
            issuer,
            json!({"email": "edov@contoso.com", "xms_edov": true}),
        );
        let user = client
            .fetch_user(&provider, &token_for(claims))
            .await
            .expect("email_and_xms_edov true");
        assert_eq!(user.email, "edov@contoso.com");

        // `any_verified` prefers verified_primary_email and falls back to a
        // verified `email` claim.
        let provider = provider_from_config(&microsoft_config(
            &base,
            json!({
                "idTokenEmailClaim": "any_verified",
                "jwksURL": format!("{base}/jwks"),
            }),
        ))
        .expect("microsoft provider");
        let claims = microsoft_claims(
            "client-id",
            issuer,
            json!({"email": "fallback@contoso.com", "xms_edov": true}),
        );
        let user = client
            .fetch_user(&provider, &token_for(claims))
            .await
            .expect("any_verified fallback");
        assert_eq!(user.email, "fallback@contoso.com");

        // Default/unknown values keep Go's behavior: Graph `mail`.
        for extra in [json!({}), json!({"idTokenEmailClaim": "typo_value"})] {
            let provider = provider_from_config(&microsoft_config(&base, extra)).expect("provider");
            let user = client
                .fetch_user(
                    &provider,
                    &TokenResponse {
                        access_token: "access".to_owned(),
                        ..TokenResponse::default()
                    },
                )
                .await
                .expect("graph default");
            assert_eq!(
                user.email, "graph@contoso.com",
                "the Go default arm reads Graph mail"
            );
        }
    }

    /// H1: a hardened login fails closed on an unverifiable id_token and never
    /// downgrades to Graph mail. Also exercises issuer/OIDC discovery.
    #[tokio::test]
    async fn microsoft_hardened_login_fails_closed() {
        let base = spawn_mock_provider(|base| {
            let jwks_url = format!("{base}/jwks");
            axum::Router::new()
                .route(
                    "/graph/me",
                    get(|| async {
                        axum::Json(json!({
                            "id": "graph-id",
                            "mail": "graph@contoso.com",
                        }))
                    }),
                )
                .route("/jwks", get(|| async { axum::Json(microsoft_jwks()) }))
                .route(
                    "/tenant/v2.0/.well-known/openid-configuration",
                    get(move || {
                        let jwks_url = jwks_url.clone();
                        async move { axum::Json(json!({ "jwks_uri": jwks_url })) }
                    }),
                )
        })
        .await;

        let client = ReqwestOAuth2Client;
        let issuer = format!("{base}/tenant/v2.0");
        let make_provider = || {
            provider_from_config(&microsoft_config(
                &base,
                json!({
                    "idTokenEmailClaim": "verified_primary_email",
                    "issuers": [issuer.clone()],
                }),
            ))
            .expect("microsoft provider")
        };

        // Valid token via OIDC discovery.
        let claims = microsoft_claims(
            "client-id",
            &issuer,
            json!({"verified_primary_email": "primary@contoso.com"}),
        );
        let token = TokenResponse {
            access_token: "access".to_owned(),
            id_token: Some(sign_microsoft_id_token(&claims)),
            ..TokenResponse::default()
        };
        let user = client
            .fetch_user(&make_provider(), &token)
            .await
            .expect("discovery verification");
        assert_eq!(user.email, "primary@contoso.com");

        // Missing id_token.
        let error = client
            .fetch_user(&make_provider(), &TokenResponse::default())
            .await
            .expect_err("missing id_token must fail");
        assert!(error.contains("id_token"), "{error}");

        // Tampered signature.
        let mut tampered = token.clone();
        let id_token = tampered.id_token.clone().expect("id_token");
        let (body, signature) = id_token.rsplit_once('.').expect("jwt segments");
        let flipped = if signature.starts_with('A') { 'B' } else { 'A' };
        tampered.id_token = Some(format!("{body}.{flipped}{}", &signature[1..]));
        let error = client
            .fetch_user(&make_provider(), &tampered)
            .await
            .expect_err("tampered signature must fail");
        assert!(error.contains("signature"), "{error}");

        // Wrong audience.
        let claims = microsoft_claims(
            "someone-else",
            &issuer,
            json!({"verified_primary_email": "primary@contoso.com"}),
        );
        let error = client
            .fetch_user(
                &make_provider(),
                &TokenResponse {
                    access_token: "access".to_owned(),
                    id_token: Some(sign_microsoft_id_token(&claims)),
                    ..TokenResponse::default()
                },
            )
            .await
            .expect_err("wrong audience must fail");
        assert!(error.contains("audience"), "{error}");

        // Expired token.
        let mut claims = microsoft_claims(
            "client-id",
            &issuer,
            json!({"verified_primary_email": "primary@contoso.com"}),
        );
        claims["exp"] = json!(1);
        claims["iat"] = json!(1);
        let error = client
            .fetch_user(
                &make_provider(),
                &TokenResponse {
                    access_token: "access".to_owned(),
                    id_token: Some(sign_microsoft_id_token(&claims)),
                    ..TokenResponse::default()
                },
            )
            .await
            .expect_err("expired token must fail");
        assert!(error.contains("expired"), "{error}");

        // Untrusted issuer (no `issuers` override and a non-Microsoft host).
        let provider = provider_from_config(&microsoft_config(
            &base,
            json!({
                "idTokenEmailClaim": "verified_primary_email",
                "jwksURL": format!("{base}/jwks"),
            }),
        ))
        .expect("provider");
        let claims = microsoft_claims(
            "client-id",
            "https://evil.example.com/v2.0",
            json!({"verified_primary_email": "primary@contoso.com"}),
        );
        let error = client
            .fetch_user(
                &provider,
                &TokenResponse {
                    access_token: "access".to_owned(),
                    id_token: Some(sign_microsoft_id_token(&claims)),
                    ..TokenResponse::default()
                },
            )
            .await
            .expect_err("untrusted issuer must fail");
        assert!(error.contains("issuer"), "{error}");

        // A verified token without the selected claim yields *no* email rather
        // than falling back to Graph mail.
        let claims = microsoft_claims(
            "client-id",
            &issuer,
            json!({"email": "unverified@contoso.com"}),
        );
        let user = client
            .fetch_user(
                &make_provider(),
                &TokenResponse {
                    access_token: "access".to_owned(),
                    id_token: Some(sign_microsoft_id_token(&claims)),
                    ..TokenResponse::default()
                },
            )
            .await
            .expect("verified token");
        assert_eq!(
            user.email, "",
            "a hardened provider must never use Graph mail as a fallback"
        );
    }

    /// H2: Notion's external id is `bot.owner.user.id`, not the top-level bot
    /// id, and the name/avatar/email come from the same nested object.
    #[tokio::test]
    async fn notion_maps_bot_owner_user_identity() {
        let base = spawn_mock_provider(|_base| {
            axum::Router::new().route(
                "/users/me",
                get(|headers: axum::http::HeaderMap| async move {
                    assert_eq!(
                        headers
                            .get("notion-version")
                            .and_then(|value| value.to_str().ok()),
                        Some("2022-06-28"),
                        "the Notion-Version header is mandatory"
                    );
                    axum::Json(json!({
                        "object": "user",
                        // The bot's own id: wrong identity for the external auth.
                        "id": "bot-id-0001",
                        "name": "Bot Name",
                        "avatar_url": "https://img.example.com/bot.png",
                        "type": "bot",
                        "person": {"email": "bot@example.com"},
                        "bot": {
                            "owner": {
                                "type": "user",
                                "user": {
                                    "object": "user",
                                    "id": "owner-id-9999",
                                    "name": "Owner Name",
                                    "avatar_url": "https://img.example.com/owner.png",
                                    "type": "person",
                                    "person": {"email": "owner@example.com"},
                                }
                            },
                            "workspace_name": "Test Workspace",
                        },
                        "request_id": "req-1",
                    }))
                }),
            )
        })
        .await;

        let mut config = github_config();
        config.name = "notion".to_owned();
        config.user_info_url = format!("{base}/users/me");
        let provider = provider_from_config(&config).expect("notion provider");
        let user = ReqwestOAuth2Client
            .fetch_user(
                &provider,
                &TokenResponse {
                    access_token: "access".to_owned(),
                    ..TokenResponse::default()
                },
            )
            .await
            .expect("notion fetch_user");

        assert_eq!(user.id, "owner-id-9999");
        assert_ne!(user.id, "bot-id-0001");
        assert_eq!(user.name, "Owner Name");
        assert_eq!(user.email, "owner@example.com");
        assert_eq!(user.avatar_url, "https://img.example.com/owner.png");
        assert_eq!(user.raw_user["id"], json!("bot-id-0001"));
    }

    /// H3: Twitch's Helix payload is `{"data":[{...}]}`; `fetch_user` must map
    /// `data[0]` (id/email/...) and error on an empty `data` array.
    #[tokio::test]
    async fn twitch_fetch_user_reads_data_array() {
        let base = spawn_mock_provider(|_base| {
            axum::Router::new()
                .route(
                    "/helix/users",
                    get(|headers: axum::http::HeaderMap| async move {
                        assert_eq!(
                            headers
                                .get("client-id")
                                .and_then(|value| value.to_str().ok()),
                            Some("client-id"),
                            "the Twitch Client-Id header is mandatory"
                        );
                        axum::Json(json!({
                            "data": [{
                                "id": "44322889",
                                "login": "dallas",
                                "display_name": "Dallas",
                                "type": "",
                                "broadcaster_type": "partner",
                                "description": "Welcome to Dallas' channel",
                                "profile_image_url": "https://static-cdn.jtvnw.net/jtv_user_pictures/dallas.png",
                                "offline_image_url": "",
                                "view_count": 100,
                                "created_at": "2013-06-03T19:12:02Z",
                                "email": "dallas@example.com",
                            }]
                        }))
                    }),
                )
                .route(
                    "/helix/empty",
                    get(|| async { axum::Json(json!({"data": []})) }),
                )
        })
        .await;

        let mut config = github_config();
        config.name = "twitch".to_owned();
        config.user_info_url = format!("{base}/helix/users");
        let provider = provider_from_config(&config).expect("twitch provider");
        let user = ReqwestOAuth2Client
            .fetch_user(
                &provider,
                &TokenResponse {
                    access_token: "access".to_owned(),
                    ..TokenResponse::default()
                },
            )
            .await
            .expect("twitch fetch_user");

        assert_eq!(user.id, "44322889");
        assert_eq!(user.name, "Dallas");
        assert_eq!(user.username, "dallas");
        assert_eq!(user.email, "dallas@example.com");
        assert_eq!(
            user.avatar_url,
            "https://static-cdn.jtvnw.net/jtv_user_pictures/dallas.png"
        );

        config.user_info_url = format!("{base}/helix/empty");
        let provider = provider_from_config(&config).expect("twitch provider");
        let error = ReqwestOAuth2Client
            .fetch_user(
                &provider,
                &TokenResponse {
                    access_token: "access".to_owned(),
                    ..TokenResponse::default()
                },
            )
            .await
            .expect_err("empty Twitch data must fail");
        assert!(error.contains("AuthUser data"), "{error}");
    }

    /// L5: `spf13/cast.ToBool` does not treat arrays/objects as truthy.
    #[test]
    fn truthy_only_accepts_scalars() {
        assert!(truthy(Some(&json!(true))));
        assert!(truthy(Some(&json!(1))));
        assert!(truthy(Some(&json!("1"))));
        assert!(truthy(Some(&json!("true"))));
        assert!(!truthy(Some(&json!(false))));
        assert!(!truthy(Some(&json!(0))));
        assert!(!truthy(Some(&json!("0"))));
        assert!(!truthy(Some(&json!([]))));
        assert!(!truthy(Some(&json!([true]))));
        assert!(!truthy(Some(&json!({}))));
        assert!(!truthy(Some(&json!({"a": true}))));
        assert!(!truthy(None));

        // The trust gate must not accept `{"email_verified": [true]}`.
        let body = json!({"sub": "1", "email": "a@example.com", "email_verified": [true]});
        assert_eq!(
            map_user_info("oidc", &body, &TokenResponse::default()).email,
            ""
        );
    }

    /// L6: Gitee's public email uses Go's `is.EmailFormat` validator.
    #[test]
    fn gitee_email_format_matches_go() {
        for invalid in ["a@b..c", "a,b@c.d", "a@b", "@b.c", "a@.c", "a b@c.d"] {
            assert!(!looks_like_email(invalid), "{invalid} must be rejected");
            assert_eq!(
                map_user_info(
                    "gitee",
                    &json!({"id": 1, "email": invalid}),
                    &TokenResponse::default()
                )
                .email,
                "",
                "{invalid} must not be trusted"
            );
        }
        assert!(looks_like_email("a@b.c"));
        assert_eq!(
            map_user_info(
                "gitee",
                &json!({"id": 1, "email": "a@b.c"}),
                &TokenResponse::default()
            )
            .email,
            "a@b.c"
        );
    }

    /// L7: `/emails` transport/JSON failures fail the login like Go's
    /// `FetchAuthUser`; the explicitly ignored statuses stay optional. Bitbucket
    /// also rejects non-active accounts before any email request.
    #[tokio::test]
    async fn provider_email_endpoint_failures_match_go() {
        let base = spawn_mock_provider(|_base| {
            axum::Router::new()
                .route(
                    "/github/user",
                    get(|| async { axum::Json(json!({"id": 1, "login": "u"})) }),
                )
                .route(
                    "/github/user/emails",
                    get(|| async {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            [(header::CONTENT_TYPE, "text/html")],
                            "<html>500</html>",
                        )
                            .into_response()
                    }),
                )
                .route(
                    "/github-scope/user",
                    get(|| async { axum::Json(json!({"id": 1, "login": "u"})) }),
                )
                .route(
                    "/github-scope/user/emails",
                    get(|| async { StatusCode::NOT_FOUND.into_response() }),
                )
                .route(
                    "/github-empty-500/user",
                    get(|| async { axum::Json(json!({"id": 1, "login": "u"})) }),
                )
                .route(
                    "/github-empty-500/user/emails",
                    get(|| async {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            [(header::CONTENT_TYPE, "application/json")],
                            "[]",
                        )
                            .into_response()
                    }),
                )
                .route(
                    "/bitbucket/user",
                    get(|| async {
                        axum::Json(json!({
                            "uuid": "{uuid}",
                            "username": "bb",
                            "account_status": "active",
                        }))
                    }),
                )
                .route(
                    "/bitbucket/user/emails",
                    get(|| async { StatusCode::INTERNAL_SERVER_ERROR.into_response() }),
                )
                .route(
                    "/bitbucket-inactive/user",
                    get(|| async {
                        axum::Json(json!({
                            "uuid": "{uuid}",
                            "username": "bb",
                            "account_status": "disabled",
                        }))
                    }),
                )
        })
        .await;

        let token = TokenResponse {
            access_token: "access".to_owned(),
            ..TokenResponse::default()
        };
        let fetch = |name: &str, path: &str| {
            let mut config = github_config();
            config.name = name.to_owned();
            config.user_info_url = format!("{base}{path}");
            let provider = provider_from_config(&config).expect("provider");
            let token = token.clone();
            async move { ReqwestOAuth2Client.fetch_user(&provider, &token).await }
        };

        // GitHub: 500 HTML is a JSON failure -> login error.
        assert!(fetch("github", "/github/user").await.is_err());
        // GitHub: the ignored insufficient-scope status stays optional.
        let user = fetch("github", "/github-scope/user")
            .await
            .expect("404 is ignored");
        assert_eq!(user.email, "");
        // GitHub: a 500 that still parses as an empty array yields no email.
        let user = fetch("github", "/github-empty-500/user")
            .await
            .expect("parseable 500");
        assert_eq!(user.email, "");
        // Bitbucket: >=400 is ignored, and an active account proceeds.
        let user = fetch("bitbucket", "/bitbucket/user")
            .await
            .expect("bitbucket active");
        assert_eq!(user.email, "");
        // Bitbucket: non-active accounts are rejected before `/emails`.
        let error = fetch("bitbucket", "/bitbucket-inactive/user")
            .await
            .expect_err("inactive bitbucket account");
        assert!(error.contains("not active"), "{error}");
        // Gitee keeps the fixed production email endpoint Go hardcodes, so it
        // cannot be pointed at this mock — which is why there is no mocked
        // `/gitee/...` route to call. Fetching it here would put a real network
        // request in a unit test: it passed on a developer machine with egress
        // and failed on CI without, for a reason that had nothing to do with the
        // contract. The invalid-public-email branch it was meant to cover is
        // asserted without a network in `email("gitee", ...)` above, and what is
        // worth pinning here is the endpoint itself.
        let mut gitee = github_config();
        gitee.name = "gitee".to_owned();
        let gitee_provider = provider_from_config(&gitee).expect("gitee provider");
        assert_eq!(
            email_endpoint(&gitee_provider).expect("gitee endpoint").0,
            "https://gitee.com/api/v5/emails"
        );

        // A transport failure on `/emails` is a login error (Go returns it).
        let error = fetch_verified_primary_email(
            ReqwestOAuth2Client::http(),
            "http://127.0.0.1:1/emails",
            "access",
            EmailListStyle::VerifiedPrimaryArray,
        )
        .await
        .expect_err("network failure");
        assert!(!error.is_empty());
    }

    // -- third-round findings: provider status + OIDC/id_token hardening --

    /// F1: every provider whose Go implementation gates a disabled/suspended
    /// account must reject it before the record upsert, and must still accept
    /// the active variant.
    #[tokio::test]
    async fn provider_account_status_gates_match_go() {
        let base = spawn_mock_provider(|_base| {
            axum::Router::new()
                .route(
                    "/box/inactive",
                    get(|| async {
                        axum::Json(json!({"id": "b1", "login": "box@example.com", "status": "inactive"}))
                    }),
                )
                .route(
                    "/box/active",
                    get(|| async {
                        axum::Json(json!({"id": "b2", "login": "box@example.com", "status": "active"}))
                    }),
                )
                .route(
                    "/gitea/inactive",
                    get(|| async {
                        axum::Json(json!({"id": 1, "login": "g", "active": false}))
                    }),
                )
                .route(
                    "/gitea/active",
                    get(|| async {
                        axum::Json(json!({"id": 2, "login": "g", "active": true}))
                    }),
                )
                .route(
                    "/gitea/active/emails",
                    get(|| async {
                        axum::Json(json!([{"email": "g@example.com", "verified": true, "primary": true}]))
                    }),
                )
                .route(
                    "/linear/inactive",
                    get(|| async {
                        axum::Json(json!({"data": {"viewer": {"id": "l1", "active": false}}}))
                    }),
                )
                .route(
                    "/linear/active",
                    get(|| async {
                        axum::Json(json!({"data": {"viewer": {"id": "l2", "active": true, "email": "l@example.com"}}}))
                    }),
                )
                .route(
                    "/mailcow/inactive",
                    get(|| async {
                        axum::Json(json!({"id": "m1", "email": "mc@example.com", "active": 0}))
                    }),
                )
                .route(
                    "/mailcow/active",
                    get(|| async {
                        axum::Json(json!({"id": "m2", "email": "mc@example.com", "active": 1}))
                    }),
                )
                .route(
                    "/monday/inactive",
                    get(|| async {
                        axum::Json(json!({"data": {"me": {"id": "mo1", "enabled": false}}}))
                    }),
                )
                .route(
                    "/monday/active",
                    get(|| async {
                        axum::Json(json!({"data": {"me": {"id": "mo2", "enabled": true, "is_verified": true, "email": "mo@example.com"}}}))
                    }),
                )
                .route(
                    "/planning/inactive",
                    get(|| async {
                        axum::Json(json!({"data": {"id": "p1", "attributes": {"status": "inactive"}}}))
                    }),
                )
                .route(
                    "/planning/active",
                    get(|| async {
                        axum::Json(json!({"data": {"id": "p2", "attributes": {"status": "active"}}}))
                    }),
                )
        })
        .await;

        let token = TokenResponse {
            access_token: "access".to_owned(),
            ..TokenResponse::default()
        };
        let fetch = |name: &str, path: &str| {
            let provider = mock_provider(name, format!("{base}{path}"));
            let token = token.clone();
            async move { ReqwestOAuth2Client.fetch_user(&provider, &token).await }
        };

        // Each disabled/inactive account is a fetch error, exactly like Go.
        for (name, path, needle) in [
            ("box", "/box/inactive", "not active"),
            ("gitea", "/gitea/inactive", "not active"),
            ("linear", "/linear/inactive", "not active"),
            ("mailcow", "/mailcow/inactive", "not active"),
            ("monday", "/monday/inactive", "not enabled"),
            ("planningcenter", "/planning/inactive", "not active"),
        ] {
            let error = fetch(name, path).await.expect_err(name);
            assert!(error.contains(needle), "{name}: {error}");
        }

        for (name, path) in [
            ("box", "/box/active"),
            ("gitea", "/gitea/active"),
            ("linear", "/linear/active"),
            ("mailcow", "/mailcow/active"),
            ("monday", "/monday/active"),
            ("planningcenter", "/planning/active"),
        ] {
            fetch(name, path)
                .await
                .unwrap_or_else(|error| panic!("{name} active variant must pass: {error}"));
        }
    }

    /// F7: Go decodes these trust flags into a typed `bool`; a string/number is
    /// an unmarshal error, not a truthy value.
    #[tokio::test]
    async fn typed_bool_flags_reject_coercion() {
        let base = spawn_mock_provider(|_base| {
            axum::Router::new()
                .route(
                    "/discord/string",
                    get(|| async {
                        axum::Json(
                            json!({"id": "d1", "email": "d@example.com", "verified": "true"}),
                        )
                    }),
                )
                .route(
                    "/discord/bool",
                    get(|| async {
                        axum::Json(json!({"id": "d2", "email": "d@example.com", "verified": true}))
                    }),
                )
                .route(
                    "/google/number",
                    get(|| async {
                        axum::Json(
                            json!({"sub": "g1", "email": "g@example.com", "email_verified": 1}),
                        )
                    }),
                )
                .route(
                    "/google/bool",
                    get(|| async {
                        axum::Json(
                            json!({"sub": "g2", "email": "g@example.com", "email_verified": true}),
                        )
                    }),
                )
        })
        .await;

        let token = TokenResponse {
            access_token: "access".to_owned(),
            ..TokenResponse::default()
        };
        for (name, path) in [("discord", "/discord/string"), ("google", "/google/number")] {
            let provider = mock_provider(name, format!("{base}{path}"));
            let error = ReqwestOAuth2Client
                .fetch_user(&provider, &token)
                .await
                .expect_err("wrong JSON type must fail like Go's unmarshal");
            assert!(error.contains("boolean"), "{name}: {error}");
        }
        for (name, path) in [("discord", "/discord/bool"), ("google", "/google/bool")] {
            let provider = mock_provider(name, format!("{base}{path}"));
            let user = ReqwestOAuth2Client
                .fetch_user(&provider, &token)
                .await
                .expect("typed bool");
            assert_eq!(user.email, format!("{}@example.com", &name[..1]));
        }
    }

    /// F8: GitLab's `confirmed_at == 0001-01-01T00:00:00Z` is Go's zero time
    /// and must not confirm the email.
    #[test]
    fn gitlab_zero_confirmed_at_is_untrusted() {
        for value in ["0001-01-01T00:00:00Z", "0001-01-01T00:00:00+00:00"] {
            let email = map_user_info(
                "gitlab",
                &json!({"id": 1, "email": "a@example.com", "confirmed_at": value}),
                &TokenResponse::default(),
            )
            .email;
            assert_eq!(email, "", "{value} must be treated as Go's zero time");
        }
        let email = map_user_info(
            "gitlab",
            &json!({"id": 1, "email": "a@example.com", "confirmed_at": "2024-01-01T00:00:00Z"}),
            &TokenResponse::default(),
        )
        .email;
        assert_eq!(email, "a@example.com");
    }

    /// F6: a verified flag in one object must not vouch for an email in another
    /// source (previously an unverified id_token `email_verified` could validate
    /// a userinfo email).
    #[tokio::test]
    async fn cross_source_verified_flag_is_not_trusted() {
        let base = spawn_mock_provider(|_base| {
            axum::Router::new().route(
                "/oidc/userinfo",
                get(|| async {
                    axum::Json(json!({"sub": "oidc-cross", "email": "victim@example.com"}))
                }),
            )
        })
        .await;
        let mut config = github_config();
        config.name = "oidc".to_owned();
        config.user_info_url = format!("{base}/oidc/userinfo");
        let provider = provider_from_config(&config).expect("oidc provider");

        // Forged claims: `email_verified: true` plus an attacker email. The
        // user-info response has the attacker-controlled email but no flag.
        let now = ferrobase_auth::now_unix();
        let claims = json!({
            "iss": "https://issuer.example.com",
            "aud": "client-id",
            "sub": "oidc-cross",
            "email": "attacker@example.com",
            "email_verified": true,
            "iat": now,
            "exp": now + 3600,
        });
        let token = TokenResponse {
            access_token: "access".to_owned(),
            id_token: Some(sign_microsoft_id_token(&claims)),
            ..TokenResponse::default()
        };
        let user = ReqwestOAuth2Client
            .fetch_user(&provider, &token)
            .await
            .expect("userinfo fetch");
        assert_eq!(user.email, "");
    }

    fn oidc_test_provider(base: &str, extra: Value) -> OAuth2Provider {
        let mut config = github_config();
        config.name = "oidc".to_owned();
        config.user_info_url = String::new();
        config.extra = extra.as_object().cloned().unwrap_or_default();
        let _ = base;
        provider_from_config(&config).expect("oidc provider")
    }

    fn sign_rs256_with_kid(claims: &Value, kid: Option<&str>) -> String {
        let key = jsonwebtoken::EncodingKey::from_rsa_pem(MICROSOFT_TEST_PRIVATE_KEY.as_bytes())
            .expect("test RSA key");
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
        header.kid = kid.map(str::to_owned);
        jsonwebtoken::encode(&header, claims, &key).expect("sign id_token")
    }

    #[test]
    fn oidc_time_and_audience_validation_uses_five_minute_leeway() {
        let now = ferrobase_auth::now_unix();
        let claims = |value: Value| value.as_object().cloned().expect("object");
        assert!(validate_id_token_times(&claims(json!({"exp": now + 60})), false).is_ok());
        assert!(validate_id_token_times(&claims(json!({"exp": now - 301})), false).is_err());
        // Within the 300s leeway an almost-expired/almost-issued token is fine.
        assert!(validate_id_token_times(&claims(json!({"exp": now - 60})), false).is_ok());
        assert!(validate_id_token_times(&claims(json!({"iat": now + 60})), false).is_ok());
        assert!(validate_id_token_times(&claims(json!({"iat": now + 301})), false).is_err());
        assert!(validate_id_token_times(&claims(json!({"nbf": now + 301})), false).is_err());
        // `exp` is optional for OIDC (Go's validator) but required for Apple.
        assert!(validate_id_token_times(&claims(json!({})), false).is_ok());
        assert!(validate_id_token_times(&claims(json!({})), true).is_err());

        let audience = claims(json!({"aud": "client-id"}));
        assert!(validate_id_token_audience(&audience, "client-id").is_ok());
        assert!(validate_id_token_audience(&audience, "other").is_err());
        let audience = claims(json!({"aud": ["client-id", "other"]}));
        assert!(validate_id_token_audience(&audience, "client-id").is_ok());
        assert!(validate_id_token_audience(&claims(json!({})), "client-id").is_err());
    }

    /// F2: OIDC id_token validation (aud/time/issuers/signature) and fail-closed
    /// behavior. This is the test that proves a forged token is rejected.
    #[tokio::test]
    async fn oidc_id_token_validation_fails_closed() {
        let base = spawn_mock_provider(|base| {
            let jwks_url = format!("{base}/jwks");
            axum::Router::new()
                .route("/jwks", get(|| async { axum::Json(microsoft_jwks()) }))
                .route(
                    "/oidc/.well-known/openid-configuration",
                    get(move || {
                        let jwks_url = jwks_url.clone();
                        async move { axum::Json(json!({"jwks_uri": jwks_url})) }
                    }),
                )
        })
        .await;
        let jwks_url = format!("{base}/jwks");
        let issuer = format!("{base}/oidc");
        let provider = oidc_test_provider(&base, json!({"jwksURL": jwks_url}));
        let now = ferrobase_auth::now_unix();
        let valid_claims = json!({
            "iss": "https://issuer.example.com",
            "aud": "client-id",
            "sub": "oidc-sub",
            "email": "oidc@example.com",
            "email_verified": true,
            "iat": now,
            "exp": now + 3600,
        });
        let token_for = |claims: Value| TokenResponse {
            access_token: "access".to_owned(),
            id_token: Some(sign_microsoft_id_token(&claims)),
            ..TokenResponse::default()
        };

        let user = ReqwestOAuth2Client
            .fetch_user(&provider, &token_for(valid_claims.clone()))
            .await
            .expect("valid OIDC id_token");
        assert_eq!(user.email, "oidc@example.com");

        // Wrong audience.
        let mut claims = valid_claims.clone();
        claims["aud"] = json!("someone-else");
        assert!(
            ReqwestOAuth2Client
                .fetch_user(&provider, &token_for(claims))
                .await
                .is_err()
        );
        // Expired.
        let mut claims = valid_claims.clone();
        claims["exp"] = json!(1);
        claims["iat"] = json!(1);
        assert!(
            ReqwestOAuth2Client
                .fetch_user(&provider, &token_for(claims))
                .await
                .is_err()
        );
        // Tampered signature.
        let mut tampered = token_for(valid_claims.clone());
        let id_token = tampered.id_token.clone().expect("id_token");
        let (body, signature) = id_token.rsplit_once('.').expect("segments");
        let flipped = if signature.starts_with('A') { 'B' } else { 'A' };
        tampered.id_token = Some(format!("{body}.{flipped}{}", &signature[1..]));
        assert!(
            ReqwestOAuth2Client
                .fetch_user(&provider, &tampered)
                .await
                .is_err()
        );

        // HS256 is never accepted.
        let mut hs256 = token_for(valid_claims.clone());
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&valid_claims).unwrap());
        hs256.id_token = Some(format!("{header}.{payload}.c2ln"));
        let error = ReqwestOAuth2Client
            .fetch_user(&provider, &hs256)
            .await
            .expect_err("HS256 must be rejected");
        assert!(error.contains("algorithm"), "{error}");

        // Missing kid.
        let no_kid = TokenResponse {
            access_token: "access".to_owned(),
            id_token: Some(sign_rs256_with_kid(&valid_claims, None)),
            ..TokenResponse::default()
        };
        let error = ReqwestOAuth2Client
            .fetch_user(&provider, &no_kid)
            .await
            .expect_err("missing kid must be rejected");
        assert!(error.contains("kid"), "{error}");

        // `issuers` allow-list.
        let provider_with_issuers = oidc_test_provider(
            &base,
            json!({"jwksURL": jwks_url, "issuers": ["https://trusted.example.com"]}),
        );
        let mut claims = valid_claims.clone();
        claims["iss"] = json!("https://evil.example.com");
        let error = ReqwestOAuth2Client
            .fetch_user(&provider_with_issuers, &token_for(claims))
            .await
            .expect_err("untrusted issuer must be rejected");
        assert!(error.contains("issuer"), "{error}");

        // Discovery when no `jwksURL` is configured.
        let discovery_provider = oidc_test_provider(&base, json!({}));
        let mut claims = valid_claims.clone();
        claims["iss"] = json!(issuer);
        let user = ReqwestOAuth2Client
            .fetch_user(&discovery_provider, &token_for(claims))
            .await
            .expect("discovery-verified id_token");
        assert_eq!(user.email, "oidc@example.com");

        // Fail closed when neither `jwksURL` nor an issuer is available.
        let no_metadata = oidc_test_provider(&base, json!({}));
        let mut claims = valid_claims;
        claims.as_object_mut().expect("claims").remove("iss");
        assert!(
            ReqwestOAuth2Client
                .fetch_user(&no_metadata, &token_for(claims))
                .await
                .is_err()
        );
    }

    /// F3: Microsoft hardened path requires `kid`, enforces `azp`, and binds a
    /// concrete tenant (GUID) when the configured endpoints name one.
    #[tokio::test]
    async fn microsoft_id_token_requires_kid_azp_and_tenant() {
        let base = spawn_mock_provider(|_base| {
            axum::Router::new()
                .route(
                    "/graph/me",
                    get(|| async { axum::Json(json!({"id": "graph-id"})) }),
                )
                .route("/jwks", get(|| async { axum::Json(microsoft_jwks()) }))
        })
        .await;
        let issuer = "https://login.microsoftonline.com/tenant-id/v2.0";
        let extra = json!({
            "idTokenEmailClaim": "email",
            "jwksURL": format!("{base}/jwks"),
        });
        let provider = provider_from_config(&microsoft_config(&base, extra)).expect("provider");
        let token_for = |claims: Value, kid: Option<&str>| TokenResponse {
            access_token: "access".to_owned(),
            id_token: Some(sign_rs256_with_kid(&claims, kid)),
            ..TokenResponse::default()
        };

        let claims = microsoft_claims(
            "client-id",
            issuer,
            json!({"email": "user@contoso.com", "azp": "client-id"}),
        );
        assert!(
            ReqwestOAuth2Client
                .fetch_user(
                    &provider,
                    &token_for(claims.clone(), Some(MICROSOFT_TEST_KID))
                )
                .await
                .is_ok()
        );

        // Missing kid.
        let error = ReqwestOAuth2Client
            .fetch_user(&provider, &token_for(claims.clone(), None))
            .await
            .expect_err("missing kid must fail");
        assert!(error.contains("kid"), "{error}");

        // azp mismatch.
        let mut claims = claims.clone();
        claims["azp"] = json!("another-client");
        let error = ReqwestOAuth2Client
            .fetch_user(&provider, &token_for(claims, Some(MICROSOFT_TEST_KID)))
            .await
            .expect_err("azp mismatch must fail");
        assert!(error.contains("azp"), "{error}");

        // A concrete tenant in the token URL binds the `tid` claim.
        let mut config = microsoft_config(
            &base,
            json!({
                "idTokenEmailClaim": "email",
                "jwksURL": format!("{base}/jwks"),
            }),
        );
        let tenant = "11111111-1111-1111-1111-111111111111";
        config.token_url = format!("https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token");
        let tenant_provider = provider_from_config(&config).expect("tenant provider");
        let claims = microsoft_claims(
            "client-id",
            issuer,
            json!({"email": "user@contoso.com", "tid": "22222222-2222-2222-2222-222222222222"}),
        );
        let error = ReqwestOAuth2Client
            .fetch_user(
                &tenant_provider,
                &token_for(claims, Some(MICROSOFT_TEST_KID)),
            )
            .await
            .expect_err("other tenant must fail");
        assert!(error.contains("tenant"), "{error}");
        let claims = microsoft_claims(
            "client-id",
            issuer,
            json!({"email": "user@contoso.com", "tid": tenant}),
        );
        ReqwestOAuth2Client
            .fetch_user(
                &tenant_provider,
                &token_for(claims, Some(MICROSOFT_TEST_KID)),
            )
            .await
            .expect("matching tenant");
    }

    /// F2: a JWK without `alg` (or with a different one) never verifies a
    /// token, even when the `kid` matches.
    #[tokio::test]
    async fn jwks_without_alg_is_rejected() {
        let base = spawn_mock_provider(|_base| {
            axum::Router::new().route(
                "/jwks",
                get(|| async {
                    let mut jwks = microsoft_jwks();
                    for key in jwks["keys"].as_array_mut().expect("keys") {
                        key.as_object_mut().expect("jwk").remove("alg");
                    }
                    axum::Json(jwks)
                }),
            )
        })
        .await;
        let now = ferrobase_auth::now_unix();
        let claims = json!({"sub": "s", "aud": "client-id", "iat": now, "exp": now + 60});
        let id_token = sign_rs256_with_kid(&claims, Some(MICROSOFT_TEST_KID));
        let header = jsonwebtoken::decode_header(&id_token).expect("header");
        let error = verify_id_token_signature(&id_token, &header, &format!("{base}/jwks"))
            .await
            .expect_err("a JWK without alg must not be used");
        assert!(error.contains("no matching JWKS key"), "{error}");
    }

    /// F5: OIDC metadata fetches are SSRF-guarded, capped and cached.
    #[tokio::test]
    async fn oidc_metadata_fetch_is_guarded_capped_and_cached() {
        // Non-http(s) and private/link-local targets are rejected before any
        // connection is attempted.
        for url in [
            "file:///etc/passwd",
            "http://10.0.0.1/jwks",
            "https://10.0.0.1/jwks",
            "http://192.168.1.1/jwks",
            "http://169.254.169.254/latest/meta-data",
        ] {
            assert!(
                fetch_oidc_json(url).await.is_err(),
                "{url} must be rejected"
            );
        }

        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        let base = spawn_mock_provider(move |_base| {
            let counter = Arc::clone(&counter);
            axum::Router::new()
                .route(
                    "/jwks",
                    get(move || {
                        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        async move { axum::Json(microsoft_jwks()) }
                    }),
                )
                .route(
                    "/large",
                    get(|| async {
                        (
                            [(header::CONTENT_TYPE, "application/json")],
                            vec![b'a'; METADATA_MAX_BYTES + 1],
                        )
                    }),
                )
        })
        .await;

        let jwks_url = format!("{base}/jwks");
        assert!(fetch_oidc_json(&jwks_url).await.is_ok());
        assert!(fetch_oidc_json(&jwks_url).await.is_ok());
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the cached JWKS must not be fetched twice"
        );

        let error = fetch_oidc_json(&format!("{base}/large"))
            .await
            .expect_err("oversized metadata must be rejected");
        assert!(
            error.contains("larger") || error.contains("limit"),
            "{error}"
        );
    }

    // -- H4: MFA rule request context/headers ----------------------------

    /// H4: `@request.context` must resolve during MFA rule evaluation. A rule
    /// that matches only `oauth2` requires MFA for the OAuth2 flow and must not
    /// require it for password auth (Go's `wantsMFA` uses `e.RequestInfo()`).
    #[tokio::test]
    async fn mfa_rule_sees_request_context() {
        let (app, router) = test_app("users", vec![github_config()]).await;
        set_users_mfa_rule(&app, r#"@request.context = "oauth2""#).await;
        seed_user(&app, "mfa-context-01", "ctx@example.com", "secret1234").await;

        let state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                ..TokenResponse::default()
            }),
            user: Some(oauth_user("provider-ctx", "ctx@example.com", "Ctx User")),
            ..MockState::default()
        });

        // OAuth2 request context -> rule matches -> second factor required.
        let (status, body, _) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-oauth2",
            "application/json",
            &auth_body("github", "code-ctx"),
            Some(mock_client(&state)),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body:?}");
        let body = body.expect("mfa body");
        assert!(
            body["mfaId"].as_str().is_some_and(|id| !id.is_empty()),
            "{body:?}"
        );

        // Password request context -> rule does not match -> no MFA.
        let (status, body, _) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-password",
            "application/json",
            &json!({"identity": "ctx@example.com", "password": "secret1234"}).to_string(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert!(
            body.expect("auth body")["token"]
                .as_str()
                .is_some_and(|token| !token.is_empty())
        );
    }

    /// H4: `@request.headers.*` must resolve during MFA rule evaluation. The
    /// header only forces MFA when the client actually sends it.
    #[tokio::test]
    async fn mfa_rule_sees_request_headers() {
        let (app, router) = test_app("users", vec![github_config()]).await;
        set_users_mfa_rule(&app, r#"@request.headers.x_mfa = "required""#).await;
        seed_user(&app, "mfa-header-01", "hdr@example.com", "secret1234").await;
        let credentials =
            json!({"identity": "hdr@example.com", "password": "secret1234"}).to_string();

        // No header -> rule false -> login succeeds without MFA.
        let (status, body, _) = send_ext_headers(ExtendedRequest {
            router: &router,
            method: Method::POST,
            uri: "/api/collections/users/auth-with-password",
            content_type: "application/json",
            body: &credentials,
            client: None,
            avatar_options: None,
            extra_headers: &[],
        })
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");

        // X-MFA header -> normalized to `x_mfa` -> rule true -> 401 mfaId.
        let (status, body, _) = send_ext_headers(ExtendedRequest {
            router: &router,
            method: Method::POST,
            uri: "/api/collections/users/auth-with-password",
            content_type: "application/json",
            body: &credentials,
            client: None,
            avatar_options: None,
            extra_headers: &[("X-MFA", "required")],
        })
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body:?}");
        assert!(
            body.expect("mfa body")["mfaId"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
        );

        // The same rule must also gate the OAuth2 login when the header is set.
        let state = Arc::new(MockState {
            token: Some(TokenResponse {
                access_token: "access".to_owned(),
                ..TokenResponse::default()
            }),
            user: Some(oauth_user("provider-hdr", "hdr@example.com", "Hdr User")),
            ..MockState::default()
        });
        let (status, body, _) = send_ext_headers(ExtendedRequest {
            router: &router,
            method: Method::POST,
            uri: "/api/collections/users/auth-with-oauth2",
            content_type: "application/json",
            body: &auth_body("github", "code-hdr"),
            client: Some(mock_client(&state)),
            avatar_options: None,
            extra_headers: &[("X-MFA", "required")],
        })
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body:?}");
        assert!(
            body.expect("mfa body")["mfaId"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
        );
    }

    /// H4 regression: an MFA rule that references the body/query still works for
    /// the password flow (the request body is bound before the rule runs).
    #[tokio::test]
    async fn mfa_rule_sees_request_body() {
        let (app, router) = test_app("users", vec![github_config()]).await;
        set_users_mfa_rule(&app, r#"@request.body.identity != """#).await;
        seed_user(&app, "mfa-body-01", "body@example.com", "secret1234").await;

        let (status, body, _) = send(
            &router,
            Method::POST,
            "/api/collections/users/auth-with-password",
            "application/json",
            &json!({"identity": "body@example.com", "password": "secret1234"}).to_string(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body:?}");
        assert!(
            body.expect("mfa body")["mfaId"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
        );
    }

    /// G: the token exchange sends `redirect_uri` only when the authorize step
    /// received an explicit redirect URL (Go's `oauth2.Config.Exchange`).
    #[tokio::test]
    async fn token_exchange_forwards_redirect_uri_only_when_submitted() {
        let forms: Arc<Mutex<Vec<HashMap<String, String>>>> = Arc::new(Mutex::new(Vec::new()));
        let forms_for_server = Arc::clone(&forms);
        let base = spawn_mock_provider(move |_base| {
            let forms = Arc::clone(&forms_for_server);
            axum::Router::new().route(
                "/token",
                axum::routing::post(move |request: axum::extract::Request| {
                    let forms = Arc::clone(&forms);
                    async move {
                        let body = axum::body::to_bytes(request.into_body(), 1024 * 1024)
                            .await
                            .expect("token request body");
                        let form: HashMap<String, String> = url::form_urlencoded::parse(&body)
                            .map(|(key, value)| (key.into_owned(), value.into_owned()))
                            .collect();
                        forms.lock().expect("forms").push(form);
                        axum::Json(json!({"access_token": "access", "token_type": "Bearer"}))
                    }
                }),
            )
        })
        .await;

        let mut provider = OAuth2Provider::new("github").expect("github provider");
        provider.client_id = "client-id".to_owned();
        provider.client_secret = "client-secret".to_owned();
        provider.token_url = format!("{base}/token");

        let client = ReqwestOAuth2Client;
        client
            .exchange_token(&provider, "code-1", None)
            .await
            .expect("exchange without redirect");
        provider.redirect_url = "https://app.example.com/api/oauth2-redirect".to_owned();
        client
            .exchange_token(&provider, "code-2", None)
            .await
            .expect("exchange with redirect");

        let forms = forms.lock().expect("forms");
        assert_eq!(forms.len(), 2, "{forms:?}");
        assert!(
            !forms[0].contains_key("redirect_uri"),
            "no redirect_uri must be sent: {:?}",
            forms[0]
        );
        assert_eq!(forms[0].get("code").map(String::as_str), Some("code-1"));
        assert_eq!(
            forms[1].get("redirect_uri").map(String::as_str),
            Some("https://app.example.com/api/oauth2-redirect")
        );
    }
}
