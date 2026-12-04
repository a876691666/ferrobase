//! OAuth2 provider metadata, PKCE and auth-URL helpers.
//!
//! The provider defaults are a direct transcription of PocketBase v0.42.3
//! `tools/auth/*.go` (`order`, `displayName`, `scopes`, `authURL`, `tokenURL`,
//! `userInfoURL`, `pkce`). Names match Go exactly — note that the current
//! Instagram provider is registered as **`instagram2`**, and OIDC has three
//! fixed slots (`oidc`, `oidc2`, `oidc3`) whose endpoints are supplied by the
//! collection config.
//!
//! No network calls are made by this module. [`TokenResponse`] and
//! [`OAuth2User`] are the wire types for an exchange implemented by the
//! integration layer (or by an HTTP client of its choice).
//!
//! # Upstream provider set vs extensions
//!
//! [`PROVIDERS`] contains only providers that PocketBase v0.42.3 registers.
//! LinkedIn and Slack are **not** registered by upstream PocketBase (a Go
//! `init()` could register them, and the docs mention LinkedIn OIDC as an
//! external provider). They are available from [`EXTENSION_PROVIDERS`] and
//! [`get_with_extensions`] but [`get`] deliberately rejects them so that
//! provider-name validation stays byte-compatible with PocketBase.
//!
//! # Logos
//!
//! PocketBase embeds an SVG logo per provider and returns it from
//! `/auth-methods`. This crate returns an empty `logo`; the integration layer
//! can serve the assets from the bundled UI. This is a documented gap.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use url::Url;

use crate::crypto::s256_challenge;
use crate::error::{AuthError, Result};
use crate::random::{random_pkce_verifier, random_state};

/// Metadata of a built-in OAuth2 provider.
#[derive(Debug, Clone)]
pub struct ProviderDefaults {
    /// Provider identifier used in API requests and stored in `_externalAuths`.
    pub name: &'static str,
    /// Human-readable name used by the admin UI.
    pub display_name: &'static str,
    /// Authorization endpoint (empty for OIDC/mailcow, supplied by config).
    pub auth_url: &'static str,
    /// Token endpoint (empty for OIDC/mailcow, supplied by config).
    pub token_url: &'static str,
    /// User-info endpoint (empty when the provider only returns an `id_token`).
    pub user_info_url: &'static str,
    /// Default scopes.
    pub scopes: &'static [&'static str],
    /// Whether the provider supports PKCE.
    pub pkce: bool,
    /// Sort order used by the admin UI.
    pub order: u16,
    /// `true` when upstream PocketBase v0.42.3 registers this provider.
    pub upstream: bool,
}

/// Providers registered by upstream PocketBase v0.42.3.
///
/// Transcribed from `tools/auth/*.go`; the order of entries is not significant
/// (use [`ProviderDefaults::order`] for UI sorting).
pub static PROVIDERS: &[ProviderDefaults] = &[
    ProviderDefaults {
        name: "apple",
        display_name: "Apple",
        auth_url: "https://appleid.apple.com/auth/authorize",
        token_url: "https://appleid.apple.com/auth/token",
        user_info_url: "",
        scopes: &["name", "email"],
        pkce: true,
        order: 1,
        upstream: true,
    },
    ProviderDefaults {
        name: "bitbucket",
        display_name: "Bitbucket",
        auth_url: "https://bitbucket.org/site/oauth2/authorize",
        token_url: "https://bitbucket.org/site/oauth2/access_token",
        user_info_url: "https://api.bitbucket.org/2.0/user",
        scopes: &["account"],
        pkce: false,
        order: 9,
        upstream: true,
    },
    ProviderDefaults {
        name: "box",
        display_name: "Box",
        auth_url: "https://account.box.com/api/oauth2/authorize",
        token_url: "https://api.box.com/oauth2/token",
        user_info_url: "https://api.box.com/2.0/users/me",
        scopes: &["root_readonly"],
        pkce: true,
        order: 20,
        upstream: true,
    },
    ProviderDefaults {
        name: "discord",
        display_name: "Discord",
        auth_url: "https://discord.com/api/oauth2/authorize",
        token_url: "https://discord.com/api/oauth2/token",
        user_info_url: "https://discord.com/api/users/@me",
        scopes: &["identify", "email"],
        pkce: true,
        order: 12,
        upstream: true,
    },
    ProviderDefaults {
        name: "facebook",
        display_name: "Facebook",
        auth_url: "https://www.facebook.com/v3.2/dialog/oauth",
        token_url: "https://graph.facebook.com/v3.2/oauth/access_token",
        user_info_url: "https://graph.facebook.com/me?fields=name,email,picture.type(large)",
        scopes: &["email"],
        pkce: true,
        order: 5,
        upstream: true,
    },
    ProviderDefaults {
        name: "gitea",
        display_name: "Gitea/Forgejo",
        auth_url: "https://gitea.com/login/oauth/authorize",
        token_url: "https://gitea.com/login/oauth/access_token",
        user_info_url: "https://gitea.com/api/v1/user",
        scopes: &["read:user", "user:email"],
        pkce: true,
        order: 11,
        upstream: true,
    },
    ProviderDefaults {
        name: "gitee",
        display_name: "Gitee",
        auth_url: "https://gitee.com/oauth/authorize",
        token_url: "https://gitee.com/oauth/token",
        user_info_url: "https://gitee.com/api/v5/user",
        scopes: &["user_info", "emails"],
        pkce: true,
        order: 10,
        upstream: true,
    },
    ProviderDefaults {
        name: "github",
        display_name: "GitHub",
        auth_url: "https://github.com/login/oauth/authorize",
        token_url: "https://github.com/login/oauth/access_token",
        user_info_url: "https://api.github.com/user",
        scopes: &["read:user", "user:email"],
        pkce: true,
        order: 7,
        upstream: true,
    },
    ProviderDefaults {
        name: "gitlab",
        display_name: "GitLab",
        auth_url: "https://gitlab.com/oauth/authorize",
        token_url: "https://gitlab.com/oauth/token",
        user_info_url: "https://gitlab.com/api/v4/user",
        scopes: &["read_user"],
        pkce: true,
        order: 8,
        upstream: true,
    },
    ProviderDefaults {
        name: "google",
        display_name: "Google",
        auth_url: "https://accounts.google.com/o/oauth2/v2/auth",
        token_url: "https://oauth2.googleapis.com/token",
        user_info_url: "https://www.googleapis.com/oauth2/v3/userinfo",
        scopes: &[
            "https://www.googleapis.com/auth/userinfo.profile",
            "https://www.googleapis.com/auth/userinfo.email",
        ],
        pkce: true,
        order: 2,
        upstream: true,
    },
    ProviderDefaults {
        name: "instagram2",
        display_name: "Instagram",
        auth_url: "https://www.instagram.com/oauth/authorize",
        token_url: "https://api.instagram.com/oauth/access_token",
        user_info_url: "https://graph.instagram.com/me?fields=id,username,account_type,user_id,name,profile_picture_url,followers_count,follows_count,media_count",
        scopes: &["instagram_business_basic"],
        pkce: true,
        order: 6,
        upstream: true,
    },
    ProviderDefaults {
        name: "kakao",
        display_name: "Kakao",
        auth_url: "https://kauth.kakao.com/oauth/authorize",
        token_url: "https://kauth.kakao.com/oauth/token",
        user_info_url: "https://kapi.kakao.com/v2/user/me",
        scopes: &["account_email", "profile_nickname", "profile_image"],
        pkce: true,
        order: 14,
        upstream: true,
    },
    ProviderDefaults {
        name: "lark",
        display_name: "Lark",
        auth_url: "https://accounts.feishu.cn/open-apis/authen/v1/authorize",
        token_url: "https://open.feishu.cn/open-apis/authen/v2/oauth/token",
        user_info_url: "https://open.feishu.cn/open-apis/authen/v1/user_info",
        scopes: &[],
        pkce: true,
        order: 19,
        upstream: true,
    },
    ProviderDefaults {
        name: "linear",
        display_name: "Linear",
        auth_url: "https://linear.app/oauth/authorize",
        token_url: "https://api.linear.app/oauth/token",
        user_info_url: "https://api.linear.app/graphql",
        scopes: &["read"],
        pkce: false,
        order: 16,
        upstream: true,
    },
    ProviderDefaults {
        name: "livechat",
        display_name: "LiveChat",
        auth_url: "https://accounts.livechat.com/",
        token_url: "https://accounts.livechat.com/token",
        user_info_url: "https://accounts.livechat.com/v2/accounts/me",
        scopes: &[],
        pkce: true,
        order: 27,
        upstream: true,
    },
    ProviderDefaults {
        name: "mailcow",
        display_name: "mailcow",
        auth_url: "",
        token_url: "",
        user_info_url: "",
        scopes: &["profile"],
        pkce: true,
        order: 28,
        upstream: true,
    },
    ProviderDefaults {
        name: "microsoft",
        display_name: "Microsoft",
        auth_url: "https://login.microsoftonline.com/common/oauth2/v2.0/authorize",
        token_url: "https://login.microsoftonline.com/common/oauth2/v2.0/token",
        user_info_url: "https://graph.microsoft.com/v1.0/me",
        scopes: &["User.Read"],
        pkce: true,
        order: 3,
        upstream: true,
    },
    ProviderDefaults {
        name: "monday",
        display_name: "monday.com",
        auth_url: "https://auth.monday.com/oauth2/authorize",
        token_url: "https://auth.monday.com/oauth2/token",
        user_info_url: "https://api.monday.com/v2",
        scopes: &["me:read"],
        pkce: true,
        order: 18,
        upstream: true,
    },
    ProviderDefaults {
        name: "notion",
        display_name: "Notion",
        auth_url: "https://api.notion.com/v1/oauth/authorize",
        token_url: "https://api.notion.com/v1/oauth/token",
        user_info_url: "https://api.notion.com/v1/users/me",
        scopes: &[],
        pkce: true,
        order: 17,
        upstream: true,
    },
    ProviderDefaults {
        name: "oidc",
        display_name: "OIDC",
        auth_url: "",
        token_url: "",
        user_info_url: "",
        scopes: &["openid", "email", "profile"],
        pkce: true,
        order: 99,
        upstream: true,
    },
    ProviderDefaults {
        name: "oidc2",
        display_name: "OIDC",
        auth_url: "",
        token_url: "",
        user_info_url: "",
        scopes: &["openid", "email", "profile"],
        pkce: true,
        order: 99,
        upstream: true,
    },
    ProviderDefaults {
        name: "oidc3",
        display_name: "OIDC",
        auth_url: "",
        token_url: "",
        user_info_url: "",
        scopes: &["openid", "email", "profile"],
        pkce: true,
        order: 99,
        upstream: true,
    },
    ProviderDefaults {
        name: "patreon",
        display_name: "Patreon",
        auth_url: "https://www.patreon.com/oauth2/authorize",
        token_url: "https://www.patreon.com/api/oauth2/token",
        user_info_url: "https://www.patreon.com/api/oauth2/v2/identity?fields%5Buser%5D=full_name,email,vanity,image_url,is_email_verified",
        scopes: &["identity", "identity[email]"],
        pkce: true,
        order: 24,
        upstream: true,
    },
    ProviderDefaults {
        name: "planningcenter",
        display_name: "Planning Center",
        auth_url: "https://api.planningcenteronline.com/oauth/authorize",
        token_url: "https://api.planningcenteronline.com/oauth/token",
        user_info_url: "https://api.planningcenteronline.com/people/v2/me",
        scopes: &["people"],
        pkce: true,
        order: 29,
        upstream: true,
    },
    ProviderDefaults {
        name: "spotify",
        display_name: "Spotify",
        auth_url: "https://accounts.spotify.com/authorize",
        token_url: "https://accounts.spotify.com/api/token",
        user_info_url: "https://api.spotify.com/v1/me",
        scopes: &["user-read-private"],
        pkce: true,
        order: 21,
        upstream: true,
    },
    ProviderDefaults {
        name: "strava",
        display_name: "Strava",
        auth_url: "https://www.strava.com/oauth/authorize",
        token_url: "https://www.strava.com/api/v3/oauth/token",
        user_info_url: "https://www.strava.com/api/v3/athlete",
        scopes: &["profile:read_all"],
        pkce: true,
        order: 25,
        upstream: true,
    },
    ProviderDefaults {
        name: "trakt",
        display_name: "Trakt",
        auth_url: "https://trakt.tv/oauth/authorize",
        token_url: "https://api.trakt.tv/oauth/token",
        user_info_url: "https://api.trakt.tv/users/settings",
        scopes: &[],
        pkce: true,
        order: 22,
        upstream: true,
    },
    ProviderDefaults {
        name: "twitch",
        display_name: "Twitch",
        auth_url: "https://id.twitch.tv/oauth2/authorize",
        token_url: "https://id.twitch.tv/oauth2/token",
        user_info_url: "https://api.twitch.tv/helix/users",
        scopes: &["user:read:email"],
        pkce: true,
        order: 23,
        upstream: true,
    },
    ProviderDefaults {
        name: "twitter",
        display_name: "X/Twitter",
        auth_url: "https://x.com/i/oauth2/authorize",
        token_url: "https://api.x.com/2/oauth2/token",
        user_info_url: "https://api.x.com/2/users/me?user.fields=id,name,username,profile_image_url,confirmed_email",
        scopes: &["users.read", "users.email", "tweet.read"],
        pkce: true,
        order: 13,
        upstream: true,
    },
    ProviderDefaults {
        name: "vk",
        display_name: "ВКонтакте",
        auth_url: "https://oauth.vk.com/authorize",
        token_url: "https://oauth.vk.com/access_token",
        user_info_url: "https://api.vk.com/method/users.get?fields=photo_max,screen_name&v=5.131",
        scopes: &["email"],
        pkce: false,
        order: 15,
        upstream: true,
    },
    ProviderDefaults {
        name: "wakatime",
        display_name: "WakaTime",
        auth_url: "https://wakatime.com/oauth/authorize",
        token_url: "https://wakatime.com/oauth/token",
        user_info_url: "https://wakatime.com/api/v1/users/current",
        scopes: &["email"],
        pkce: true,
        order: 26,
        upstream: true,
    },
    ProviderDefaults {
        name: "yandex",
        display_name: "Yandex",
        auth_url: "https://oauth.yandex.com/authorize",
        token_url: "https://oauth.yandex.com/token",
        user_info_url: "https://login.yandex.ru/info",
        scopes: &["login:email", "login:avatar", "login:info"],
        pkce: true,
        order: 4,
        upstream: true,
    },
];

/// Ferrobase extension providers that upstream PocketBase does not register.
///
/// Kept out of [`PROVIDERS`] so provider-name validation stays compatible.
/// Use [`get_with_extensions`] when an application explicitly enables them.
pub static EXTENSION_PROVIDERS: &[ProviderDefaults] = &[
    ProviderDefaults {
        name: "linkedin",
        display_name: "LinkedIn",
        auth_url: "https://www.linkedin.com/oauth/v2/authorization",
        token_url: "https://www.linkedin.com/oauth/v2/accessToken",
        user_info_url: "https://api.linkedin.com/v2/userinfo",
        scopes: &["openid", "profile", "email"],
        pkce: true,
        order: 100,
        upstream: false,
    },
    ProviderDefaults {
        name: "slack",
        display_name: "Slack",
        auth_url: "https://slack.com/oauth/v2/authorize",
        token_url: "https://slack.com/api/oauth.v2.access",
        user_info_url: "https://slack.com/api/openid.connect.userInfo",
        scopes: &["openid", "profile", "email"],
        pkce: false,
        order: 101,
        upstream: false,
    },
];

/// Looks up an upstream PocketBase provider by name.
#[must_use]
pub fn get(name: &str) -> Option<&'static ProviderDefaults> {
    PROVIDERS.iter().find(|provider| provider.name == name)
}

/// Looks up an upstream or Ferrobase extension provider by name.
#[must_use]
pub fn get_with_extensions(name: &str) -> Option<&'static ProviderDefaults> {
    get(name).or_else(|| {
        EXTENSION_PROVIDERS
            .iter()
            .find(|provider| provider.name == name)
    })
}

/// Iterator over upstream provider names.
pub fn names() -> impl Iterator<Item = &'static str> {
    PROVIDERS.iter().map(|provider| provider.name)
}

/// PKCE verifier/challenge pair (RFC 7636 S256).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pkce {
    /// Random `code_verifier` (43 `[A-Za-z0-9]` characters in PocketBase).
    pub verifier: String,
    /// `base64url(sha256(verifier))` without padding.
    pub challenge: String,
}

impl Pkce {
    /// Challenge method sent to the provider.
    pub const METHOD: &'static str = "S256";

    /// Generates a fresh verifier and challenge.
    #[must_use]
    pub fn generate() -> Self {
        Self::from_verifier(random_pkce_verifier())
    }

    /// Derives the challenge from an existing verifier.
    #[must_use]
    pub fn from_verifier(verifier: impl Into<String>) -> Self {
        let verifier = verifier.into();
        let challenge = s256_challenge(&verifier);
        Self {
            verifier,
            challenge,
        }
    }
}

/// Generates an OAuth2 `state` value (30 alphanumeric characters, PB default).
#[must_use]
pub fn generate_state() -> String {
    random_state()
}

/// Owned, configured OAuth2 provider.
#[derive(Debug, Clone)]
pub struct OAuth2Provider {
    /// Provider identifier.
    pub name: String,
    /// Display name returned by `/auth-methods`.
    pub display_name: String,
    /// OAuth2 client id.
    pub client_id: String,
    /// OAuth2 client secret.
    pub client_secret: String,
    /// Redirect URL used for the token exchange.
    pub redirect_url: String,
    /// Authorization endpoint.
    pub auth_url: String,
    /// Token endpoint.
    pub token_url: String,
    /// User-info endpoint.
    pub user_info_url: String,
    /// Requested scopes.
    pub scopes: Vec<String>,
    /// Whether PKCE parameters are sent.
    pub pkce: bool,
    /// Provider-specific configuration (`microsoft.idTokenEmailClaim`,
    /// `oidc.jwksURL`, `oidc.issuers`, ...).
    pub extra: Map<String, Value>,
}

impl OAuth2Provider {
    /// Builds a provider from a registry entry.
    #[must_use]
    pub fn from_defaults(defaults: &ProviderDefaults) -> Self {
        Self {
            name: defaults.name.to_owned(),
            display_name: defaults.display_name.to_owned(),
            client_id: String::new(),
            client_secret: String::new(),
            redirect_url: String::new(),
            auth_url: defaults.auth_url.to_owned(),
            token_url: defaults.token_url.to_owned(),
            user_info_url: defaults.user_info_url.to_owned(),
            scopes: defaults
                .scopes
                .iter()
                .map(|scope| (*scope).to_owned())
                .collect(),
            pkce: defaults.pkce,
            extra: Map::new(),
        }
    }

    /// Builds a provider by name.
    ///
    /// Resolution order matches PocketBase's `auth.NewProviderByName`: a
    /// provider registered at runtime in [`crate::providers::AuthProviders`]
    /// wins over the built-in [`PROVIDERS`] table, so a plugin can register or
    /// override a provider kind under a name.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::UnknownProvider`] when the name is registered
    /// neither at runtime nor by PocketBase v0.42.3. Use
    /// [`OAuth2Provider::from_extension`] for the Ferrobase extension
    /// providers.
    pub fn new(name: &str) -> Result<Self> {
        crate::providers::resolve(name).ok_or_else(|| AuthError::UnknownProvider(name.to_owned()))
    }

    /// Builds a provider by name, also accepting Ferrobase extension providers.
    ///
    /// As with [`OAuth2Provider::new`], a provider registered at runtime takes
    /// precedence over the static tables.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::UnknownProvider`] when the name is unknown.
    pub fn from_extension(name: &str) -> Result<Self> {
        crate::providers::resolve_with_extensions(name)
            .ok_or_else(|| AuthError::UnknownProvider(name.to_owned()))
    }

    /// Sets the client id.
    #[must_use]
    pub fn with_client_id(mut self, client_id: impl Into<String>) -> Self {
        self.client_id = client_id.into();
        self
    }

    /// Sets the client secret.
    #[must_use]
    pub fn with_client_secret(mut self, client_secret: impl Into<String>) -> Self {
        self.client_secret = client_secret.into();
        self
    }

    /// Sets the redirect URL.
    #[must_use]
    pub fn with_redirect_url(mut self, redirect_url: impl Into<String>) -> Self {
        self.redirect_url = redirect_url.into();
        self
    }

    /// Replaces the requested scopes.
    #[must_use]
    pub fn with_scopes<I, S>(mut self, scopes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.scopes = scopes.into_iter().map(Into::into).collect();
        self
    }

    /// Builds the authorization URL for the redirect flow.
    ///
    /// Parameters: `response_type`, `client_id`, `redirect_uri` (only when set),
    /// `scope`, `state`, PKCE parameters (when both the provider and `pkce`
    /// enable them) and — for Apple — `response_mode=form_post`.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::OAuth2`] when `auth_url` is not an absolute URL
    /// (OIDC/mailcow require the collection to override it).
    pub fn build_auth_url(&self, state: &str, pkce: Option<&Pkce>) -> Result<String> {
        self.build_auth_url_inner(state, pkce, true)
    }

    /// Builds the `/auth-methods` variant of the URL.
    ///
    /// PocketBase appends an empty `redirect_uri` so the client can concatenate
    /// its own redirect URL. The returned string therefore ends with
    /// `&redirect_uri=`.
    ///
    /// # Errors
    ///
    /// See [`OAuth2Provider::build_auth_url`].
    pub fn build_auth_methods_url(&self, state: &str, pkce: Option<&Pkce>) -> Result<String> {
        let mut url = self.build_auth_url_inner(state, pkce, false)?;
        url.push_str("&redirect_uri=");
        Ok(url)
    }

    fn build_auth_url_inner(
        &self,
        state: &str,
        pkce: Option<&Pkce>,
        include_redirect: bool,
    ) -> Result<String> {
        let mut url =
            Url::parse(&self.auth_url).map_err(|error| AuthError::OAuth2(error.to_string()))?;

        // `golang.org/x/oauth2` collects the parameters in a `url.Values` and
        // `Encode()` sorts them by key (only the values of a repeated key keep
        // their insertion order). PocketBase therefore emits, for example,
        // `client_id=...&code_challenge=...&code_challenge_method=...&
        // response_mode=...&response_type=code&scope=...&state=...` instead of
        // the insertion order used by a plain `append_pair` chain.
        let mut pairs: Vec<(&'static str, String)> = vec![
            ("response_type", "code".to_owned()),
            ("client_id", self.client_id.clone()),
            ("state", state.to_owned()),
        ];
        if include_redirect && !self.redirect_url.is_empty() {
            pairs.push(("redirect_uri", self.redirect_url.clone()));
        }
        if !self.scopes.is_empty() {
            pairs.push(("scope", self.scopes.join(" ")));
        }
        if self.pkce
            && let Some(pkce) = pkce
        {
            pairs.push(("code_challenge", pkce.challenge.clone()));
            pairs.push(("code_challenge_method", Pkce::METHOD.to_owned()));
        }
        if self.name == "apple" {
            // Required by Sign in with Apple when the response is posted to
            // the redirect endpoint (apis/record_auth_methods.go).
            pairs.push(("response_mode", "form_post".to_owned()));
        }
        // Stable sort: all keys are distinct here, matching Go's key sort.
        pairs.sort_by(|left, right| left.0.cmp(right.0));

        {
            let mut query = url.query_pairs_mut();
            for (key, value) in &pairs {
                query.append_pair(key, value);
            }
        }

        Ok(url.into())
    }
}

/// One entry of the `/auth-methods` `oauth2.providers` array.
///
/// Field names match PocketBase's `providerInfo` JSON, including the deprecated
/// `authUrl` alias kept for v0.22 clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderInfo {
    /// Provider name.
    pub name: String,
    /// Display name.
    #[serde(rename = "displayName")]
    pub display_name: String,
    /// Embedded logo (always empty in Ferrobase).
    pub logo: String,
    /// CSRF/state value the client must echo back.
    pub state: String,
    /// Authorization URL with an empty trailing `redirect_uri`.
    #[serde(rename = "authURL")]
    pub auth_url: String,
    /// Deprecated alias of [`ProviderInfo::auth_url`].
    #[serde(rename = "authUrl")]
    pub auth_url_legacy: String,
    /// PKCE verifier (empty when PKCE is disabled).
    #[serde(rename = "codeVerifier")]
    pub code_verifier: String,
    /// PKCE challenge (empty when PKCE is disabled).
    #[serde(rename = "codeChallenge")]
    pub code_challenge: String,
    /// PKCE method, `S256` (empty when PKCE is disabled).
    #[serde(rename = "codeChallengeMethod")]
    pub code_challenge_method: String,
}

/// Builds a `/auth-methods` provider entry, generating a PKCE pair when the
/// provider supports it and none was supplied.
///
/// # Errors
///
/// See [`OAuth2Provider::build_auth_methods_url`].
pub fn build_provider_info(
    provider: &OAuth2Provider,
    state: &str,
    pkce: Option<Pkce>,
) -> Result<ProviderInfo> {
    let pkce = if provider.pkce {
        Some(pkce.unwrap_or_else(Pkce::generate))
    } else {
        None
    };
    let auth_url = provider.build_auth_methods_url(state, pkce.as_ref())?;

    Ok(ProviderInfo {
        name: provider.name.clone(),
        display_name: if provider.display_name.is_empty() {
            provider.name.clone()
        } else {
            provider.display_name.clone()
        },
        logo: String::new(),
        state: state.to_owned(),
        auth_url: auth_url.clone(),
        auth_url_legacy: auth_url,
        code_verifier: pkce
            .as_ref()
            .map(|p| p.verifier.clone())
            .unwrap_or_default(),
        code_challenge: pkce
            .as_ref()
            .map(|p| p.challenge.clone())
            .unwrap_or_default(),
        code_challenge_method: pkce
            .as_ref()
            .map(|_| Pkce::METHOD.to_owned())
            .unwrap_or_default(),
    })
}

/// Deserializes a token endpoint `expires_in` value.
///
/// `golang.org/x/oauth2` accepts both a JSON number and a numeric string
/// (form-encoded token responses decode every value as a string), so the Rust
/// wire type must accept both to keep the token envelope compatible.
fn deserialize_expires_in<'de, D>(deserializer: D) -> std::result::Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;

    match Option::<Value>::deserialize(deserializer)? {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_i64()
            .map(Some)
            .ok_or_else(|| D::Error::custom("expires_in must be an integer")),
        Some(Value::String(text)) => text
            .trim()
            .parse::<i64>()
            .map(Some)
            .map_err(|_| D::Error::custom("expires_in must be an integer")),
        Some(_) => Err(D::Error::custom("expires_in must be an integer")),
    }
}

/// OAuth2 token endpoint response.
///
/// Covers the RFC 6749 fields PocketBase's `golang.org/x/oauth2` token exposes;
/// unknown provider fields are preserved in [`TokenResponse::extra`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TokenResponse {
    /// Access token.
    #[serde(default)]
    pub access_token: String,
    /// Token type (usually `Bearer`).
    #[serde(default)]
    pub token_type: Option<String>,
    /// Lifetime in seconds.
    ///
    /// `golang.org/x/oauth2` accepts both a JSON number and a numeric string
    /// here (some providers answer with form-encoded bodies whose values are all
    /// strings), so both shapes are accepted.
    #[serde(default, deserialize_with = "deserialize_expires_in")]
    pub expires_in: Option<i64>,
    /// Refresh token, when issued.
    #[serde(default)]
    pub refresh_token: Option<String>,
    /// Granted scopes.
    #[serde(default)]
    pub scope: Option<String>,
    /// OpenID Connect ID token, when issued.
    #[serde(default)]
    pub id_token: Option<String>,
    /// Provider-specific fields.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl TokenResponse {
    /// Parses a token endpoint JSON body.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::OAuth2`] when the body is not valid JSON.
    pub fn from_json(body: &str) -> Result<Self> {
        serde_json::from_str(body).map_err(|error| AuthError::OAuth2(error.to_string()))
    }

    /// Merges the response with the fields the caller already knows
    /// (the PKCE verifier is never part of the response).
    #[must_use]
    pub fn with_extra(mut self, extra: Map<String, Value>) -> Self {
        for (key, value) in extra {
            self.extra.insert(key, value);
        }
        self
    }
}

/// Normalized OAuth2 user, mirroring PocketBase's `auth.AuthUser` JSON.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OAuth2User {
    /// Token expiry as PocketBase's `YYYY-MM-DD HH:MM:SS.sssZ` string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiry: Option<String>,
    /// Raw provider response.
    #[serde(rename = "rawUser", default)]
    pub raw_user: Map<String, Value>,
    /// External account id (`providerId`).
    #[serde(default)]
    pub id: String,
    /// Display name.
    #[serde(default)]
    pub name: String,
    /// Username/login, when provided.
    #[serde(default)]
    pub username: String,
    /// Avatar URL.
    #[serde(rename = "avatarURL", default)]
    pub avatar_url: String,
    /// Access token.
    #[serde(rename = "accessToken", default)]
    pub access_token: String,
    /// Refresh token.
    #[serde(rename = "refreshToken", default)]
    pub refresh_token: String,
    /// Verified email (empty when the provider cannot prove ownership).
    #[serde(default)]
    pub email: String,
    /// Deprecated alias of [`OAuth2User::avatar_url`], populated on
    /// serialization by PocketBase.
    #[serde(rename = "avatarUrl", default)]
    pub avatar_url_legacy: String,
}

/// OAuth2 provider entry of a collection's `oauth2.providers` config.
///
/// Field names match `core.OAuth2ProviderConfig` JSON so a `_collections` row
/// can be deserialized directly.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OAuth2ProviderConfig {
    /// Overrides the provider's default PKCE support.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pkce: Option<bool>,
    /// Provider name.
    pub name: String,
    /// Client id.
    #[serde(rename = "clientId", default)]
    pub client_id: String,
    /// Client secret (omitted from API responses by PocketBase).
    #[serde(
        rename = "clientSecret",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub client_secret: String,
    /// Authorization endpoint override.
    #[serde(rename = "authURL", default)]
    pub auth_url: String,
    /// Token endpoint override.
    #[serde(rename = "tokenURL", default)]
    pub token_url: String,
    /// User-info endpoint override.
    #[serde(rename = "userInfoURL", default)]
    pub user_info_url: String,
    /// Display name override.
    #[serde(rename = "displayName", default)]
    pub display_name: String,
    /// Provider-specific config.
    #[serde(default)]
    pub extra: Map<String, Value>,
}

impl OAuth2ProviderConfig {
    /// Materializes a provider, applying the same overrides as Go's
    /// `OAuth2ProviderConfig.InitProvider` (empty override values are ignored).
    ///
    /// The provider kind is resolved exactly like PocketBase's
    /// `auth.NewProviderByName`: a provider registered at runtime in
    /// [`crate::providers::AuthProviders`] wins over the built-in
    /// [`PROVIDERS`] table.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::UnknownProvider`] when the name is registered
    /// neither at runtime nor by PocketBase v0.42.3.
    pub fn provider(&self) -> Result<OAuth2Provider> {
        let provider = crate::providers::resolve(&self.name)
            .ok_or_else(|| AuthError::UnknownProvider(self.name.clone()))?;
        Ok(self.materialize(provider))
    }

    /// Like [`OAuth2ProviderConfig::provider`] but also resolves the Ferrobase
    /// extension providers (`linkedin`, `slack`).
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::UnknownProvider`] when the name is unknown.
    pub fn provider_with_extensions(&self) -> Result<OAuth2Provider> {
        let provider = crate::providers::resolve_with_extensions(&self.name)
            .ok_or_else(|| AuthError::UnknownProvider(self.name.clone()))?;
        Ok(self.materialize(provider))
    }

    fn materialize(&self, provider: OAuth2Provider) -> OAuth2Provider {
        let mut provider = provider;
        // The config entry's name is authoritative: a runtime-registered
        // factory may return a template whose `name` is a placeholder, and
        // `/auth-methods`/`_externalAuths` must use the configured name.
        provider.name.clone_from(&self.name);

        if !self.client_id.is_empty() {
            provider.client_id.clone_from(&self.client_id);
        }
        if !self.client_secret.is_empty() {
            provider.client_secret.clone_from(&self.client_secret);
        }
        if !self.auth_url.is_empty() {
            provider.auth_url.clone_from(&self.auth_url);
        }
        if !self.token_url.is_empty() {
            provider.token_url.clone_from(&self.token_url);
        }
        if !self.user_info_url.is_empty() {
            provider.user_info_url.clone_from(&self.user_info_url);
        }
        if !self.display_name.is_empty() {
            provider.display_name.clone_from(&self.display_name);
        }
        if let Some(pkce) = self.pkce {
            provider.pkce = pkce;
        }
        if !self.extra.is_empty() {
            provider.extra = self.extra.clone();
        }
        apply_provider_extra_scopes(&mut provider);

        provider
    }
}

/// Go's provider-specific `SetExtra` side effects.
///
/// Microsoft's `SetExtra` adds `openid` to the default scopes whenever the
/// `idTokenEmailClaim` extra is set, because the email is read from the
/// `id_token` (`tools/auth/microsoft.go`). The other providers have no
/// `SetExtra` override.
///
/// The check is Go's `cast.ToString(extra["idTokenEmailClaim"]) != ""`: any
/// scalar (including a boolean `true` **or** `false`, whose string form is
/// non-empty) triggers it, while nil/slices/maps stringify to `""`
/// (third-round F9).
///
/// Public so the integration layer can apply the same override when it builds a
/// provider from a collection config itself.
pub fn apply_provider_extra_scopes(provider: &mut OAuth2Provider) {
    if provider.name != "microsoft" {
        return;
    }
    let claim_is_set = match provider.extra.get("idTokenEmailClaim") {
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Bool(_) | Value::Number(_)) => true,
        // `cast.ToString` yields "" for nil, slices and maps.
        None | Some(Value::Null | Value::Array(_) | Value::Object(_)) => false,
    };
    if claim_is_set && !provider.scopes.iter().any(|scope| scope == "openid") {
        provider.scopes.push("openid".to_owned());
    }
}

/// Parses a `application/x-www-form-urlencoded` token response
/// (providers such as GitHub may answer with that content type).
///
/// # Errors
///
/// Returns [`AuthError::OAuth2`] when a pair cannot be decoded.
pub fn parse_form_token_response(body: &str) -> Result<TokenResponse> {
    let mut fields = HashMap::new();
    for (key, value) in url::form_urlencoded::parse(body.as_bytes()) {
        fields.insert(key.into_owned(), value.into_owned());
    }

    // Re-serialize through JSON so the same serde defaults apply.
    let mut object = Map::new();
    for (key, value) in fields {
        object.insert(key, Value::String(value));
    }
    serde_json::from_value(Value::Object(object))
        .map_err(|error| AuthError::OAuth2(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn google() -> OAuth2Provider {
        OAuth2Provider::new("google")
            .unwrap()
            .with_client_id("client-id")
            .with_client_secret("client-secret")
            .with_redirect_url("https://app.example.com/api/oauth2-redirect")
    }

    #[test]
    fn provider_table_matches_pocketbase_names() {
        let expected = [
            "apple",
            "bitbucket",
            "box",
            "discord",
            "facebook",
            "gitea",
            "gitee",
            "github",
            "gitlab",
            "google",
            "instagram2",
            "kakao",
            "lark",
            "linear",
            "livechat",
            "mailcow",
            "microsoft",
            "monday",
            "notion",
            "oidc",
            "oidc2",
            "oidc3",
            "patreon",
            "planningcenter",
            "spotify",
            "strava",
            "trakt",
            "twitch",
            "twitter",
            "vk",
            "wakatime",
            "yandex",
        ];
        assert_eq!(PROVIDERS.len(), expected.len());
        for name in expected {
            let provider = get(name).unwrap_or_else(|| panic!("missing provider {name}"));
            assert!(provider.upstream, "{name} must be upstream");
        }
        assert_eq!(names().count(), expected.len());
    }

    #[test]
    fn google_defaults_match_go() {
        let provider = get("google").unwrap();
        assert_eq!(provider.display_name, "Google");
        assert_eq!(
            provider.auth_url,
            "https://accounts.google.com/o/oauth2/v2/auth"
        );
        assert_eq!(provider.token_url, "https://oauth2.googleapis.com/token");
        assert_eq!(
            provider.user_info_url,
            "https://www.googleapis.com/oauth2/v3/userinfo"
        );
        assert!(provider.pkce);
        assert_eq!(provider.order, 2);
        assert_eq!(provider.scopes.len(), 2);
    }

    #[test]
    fn pocketbase_quirks_are_preserved() {
        // Instagram is registered as "instagram2".
        assert!(get("instagram").is_none());
        assert_eq!(get("instagram2").unwrap().display_name, "Instagram");
        // VK and Linear opt out of PKCE.
        assert!(!get("vk").unwrap().pkce);
        assert!(!get("linear").unwrap().pkce);
        // OIDC endpoints come from the collection config.
        assert!(get("oidc").unwrap().auth_url.is_empty());
        assert!(get("oidc3").is_some());
    }

    #[test]
    fn extension_providers_are_not_part_of_the_upstream_set() {
        assert!(get("linkedin").is_none());
        assert!(get("slack").is_none());
        assert_eq!(
            get_with_extensions("linkedin").unwrap().display_name,
            "LinkedIn"
        );
        assert!(!get_with_extensions("slack").unwrap().upstream);
        let error = OAuth2Provider::new("linkedin").unwrap_err();
        assert_eq!(error, AuthError::UnknownProvider("linkedin".into()));
        assert!(OAuth2Provider::from_extension("linkedin").is_ok());

        let config = OAuth2ProviderConfig {
            name: "linkedin".into(),
            client_id: "id".into(),
            ..OAuth2ProviderConfig::default()
        };
        assert!(config.provider().is_err());
        assert_eq!(
            config.provider_with_extensions().unwrap().display_name,
            "LinkedIn"
        );
    }

    #[test]
    fn unknown_provider_is_a_typed_error() {
        assert_eq!(
            OAuth2Provider::new("myspace").unwrap_err(),
            AuthError::UnknownProvider("myspace".into())
        );
    }

    #[test]
    fn a_registered_provider_is_materialized_like_a_builtin() {
        let _guard = crate::providers::lock_registry();
        let config = OAuth2ProviderConfig {
            name: "telegram_registry_test".into(),
            client_id: "telegram-id".into(),
            client_secret: "telegram-secret".into(),
            ..OAuth2ProviderConfig::default()
        };

        // Without a registration the config is rejected exactly like
        // `auth.NewProviderByName` rejects an unknown name.
        assert_eq!(
            config.provider().unwrap_err(),
            AuthError::UnknownProvider("telegram_registry_test".into())
        );

        let mut registered = OAuth2Provider::from_defaults(&ProviderDefaults {
            name: "telegram_registry_test",
            display_name: "Telegram",
            auth_url: "https://oauth.telegram.org/auth",
            token_url: "https://oauth.telegram.org/token",
            user_info_url: "https://oauth.telegram.org/me",
            scopes: &["profile"],
            pkce: true,
            order: 200,
            upstream: false,
        });
        registered.display_name = "Telegram".to_owned();
        crate::providers::AuthProviders::register_provider("telegram_registry_test", registered);

        let provider = config.provider().expect("registered provider");
        // The registered kind supplies the endpoints ...
        assert_eq!(provider.auth_url, "https://oauth.telegram.org/auth");
        assert_eq!(provider.token_url, "https://oauth.telegram.org/token");
        // ... and the collection config still supplies the credentials.
        assert_eq!(provider.client_id, "telegram-id");
        assert_eq!(provider.client_secret, "telegram-secret");

        crate::providers::AuthProviders::unregister("telegram_registry_test");
        assert!(config.provider().is_err());
    }

    #[test]
    fn pkce_matches_rfc7636_vector() {
        let pkce = Pkce::from_verifier("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
        assert_eq!(
            pkce.challenge,
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        assert_eq!(Pkce::METHOD, "S256");
    }

    #[test]
    fn generated_pkce_has_pocketbase_lengths() {
        let pkce = Pkce::generate();
        assert_eq!(pkce.verifier.len(), 43);
        assert!(pkce.verifier.chars().all(|c| c.is_ascii_alphanumeric()));
        assert_eq!(pkce.challenge, s256_challenge(&pkce.verifier));
        assert_eq!(generate_state().len(), 30);
    }

    #[test]
    fn auth_url_contains_pocketbase_parameters() {
        let pkce = Pkce::from_verifier("verifier-value");
        let url = google().build_auth_url("state-value", Some(&pkce)).unwrap();
        let parsed = Url::parse(&url).unwrap();
        assert_eq!(parsed.scheme(), "https");
        assert_eq!(parsed.host_str(), Some("accounts.google.com"));
        assert_eq!(parsed.path(), "/o/oauth2/v2/auth");

        let params: HashMap<String, String> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(params.get("response_type").unwrap(), "code");
        assert_eq!(params.get("client_id").unwrap(), "client-id");
        assert_eq!(
            params.get("redirect_uri").unwrap(),
            "https://app.example.com/api/oauth2-redirect"
        );
        assert_eq!(params.get("state").unwrap(), "state-value");
        assert_eq!(params.get("code_challenge_method").unwrap(), "S256");
        assert_eq!(params.get("code_challenge").unwrap(), &pkce.challenge);
        assert_eq!(
            params.get("scope").unwrap(),
            "https://www.googleapis.com/auth/userinfo.profile https://www.googleapis.com/auth/userinfo.email"
        );
        assert!(!params.contains_key("response_mode"));
    }

    #[test]
    fn auth_methods_url_appends_empty_redirect_uri() {
        let pkce = Pkce::from_verifier("verifier-value");
        let url = google()
            .build_auth_methods_url("state-value", Some(&pkce))
            .unwrap();
        assert!(url.ends_with("&redirect_uri="), "unexpected URL: {url}");
        // No redirect URL was configured, so no other redirect_uri appears.
        assert_eq!(url.matches("redirect_uri").count(), 1);
    }

    #[test]
    fn auth_url_query_parameters_follow_go_key_order() {
        let pkce = Pkce::from_verifier("verifier-value");
        // `golang.org/x/oauth2` encodes a sorted `url.Values`, so the query
        // string is alphabetical regardless of how PocketBase builds it.
        let provider = google().with_redirect_url("https://app.example.com/cb");
        let url = provider.build_auth_url("state-value", Some(&pkce)).unwrap();
        let query = Url::parse(&url).unwrap().query().unwrap().to_owned();
        assert_eq!(
            query,
            format!(
                "client_id=client-id&code_challenge={}&code_challenge_method=S256\
                 &redirect_uri=https%3A%2F%2Fapp.example.com%2Fcb&response_type=code\
                 &scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fuserinfo.profile+https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fuserinfo.email\
                 &state=state-value",
                pkce.challenge
            )
        );

        // `/auth-methods` uses the same sorted prefix and appends the empty
        // redirect URI at the end (not in the sorted block).
        let methods_url = provider
            .build_auth_methods_url("state-value", Some(&pkce))
            .unwrap();
        assert!(
            methods_url.ends_with("&state=state-value&redirect_uri="),
            "unexpected URL: {methods_url}"
        );
    }

    #[test]
    fn apple_response_mode_is_sorted_like_go() {
        let provider = OAuth2Provider::new("apple")
            .unwrap()
            .with_client_id("apple-id");
        let url = provider
            .build_auth_methods_url("state", Some(&Pkce::from_verifier("v")))
            .unwrap();
        let query = Url::parse(&url).unwrap().query().unwrap().to_owned();
        assert!(
            query.starts_with("client_id=apple-id&code_challenge=")
                && query.contains("&response_mode=form_post&response_type=code")
                && query.ends_with("&state=state&redirect_uri="),
            "unexpected Apple URL: {query}"
        );
    }

    #[test]
    fn non_pkce_provider_omits_code_challenge() {
        let provider = OAuth2Provider::new("vk").unwrap().with_client_id("id");
        let pkce = Pkce::from_verifier("verifier");
        let url = provider.build_auth_url("state", Some(&pkce)).unwrap();
        assert!(!url.contains("code_challenge"));
    }

    #[test]
    fn apple_uses_form_post_response_mode() {
        let provider = OAuth2Provider::new("apple").unwrap().with_client_id("id");
        let url = provider.build_auth_url("state", None).unwrap();
        assert!(url.contains("response_mode=form_post"));
    }

    #[test]
    fn provider_info_matches_pocketbase_shape() {
        let provider = google();
        let info = build_provider_info(&provider, "state-value", None).unwrap();
        assert_eq!(info.name, "google");
        assert_eq!(info.display_name, "Google");
        assert_eq!(info.state, "state-value");
        assert_eq!(info.code_challenge_method, "S256");
        assert_eq!(info.code_verifier.len(), 43);
        assert_eq!(info.auth_url, info.auth_url_legacy);
        assert!(info.auth_url.ends_with("&redirect_uri="));
        assert_eq!(info.code_challenge, s256_challenge(&info.code_verifier));

        let json = serde_json::to_value(&info).unwrap();
        for key in [
            "name",
            "displayName",
            "logo",
            "state",
            "authURL",
            "authUrl",
            "codeVerifier",
            "codeChallenge",
            "codeChallengeMethod",
        ] {
            assert!(json.get(key).is_some(), "missing JSON key {key}");
        }

        // A non-PKCE provider returns empty PKCE fields, like PocketBase.
        let vk = OAuth2Provider::new("vk").unwrap();
        let info = build_provider_info(&vk, "s", None).unwrap();
        assert!(info.code_verifier.is_empty());
        assert!(info.code_challenge.is_empty());
        assert!(info.code_challenge_method.is_empty());
    }

    #[test]
    fn config_overrides_apply_only_when_non_empty() {
        let config = OAuth2ProviderConfig {
            name: "oidc".into(),
            client_id: "id".into(),
            client_secret: "secret".into(),
            auth_url: "https://idp.example.com/authorize".into(),
            token_url: "https://idp.example.com/token".into(),
            user_info_url: "https://idp.example.com/userinfo".into(),
            display_name: "My IDP".into(),
            pkce: Some(false),
            extra: Map::new(),
        };
        let provider = config.provider().unwrap();
        assert_eq!(provider.auth_url, "https://idp.example.com/authorize");
        assert_eq!(provider.token_url, "https://idp.example.com/token");
        assert_eq!(provider.user_info_url, "https://idp.example.com/userinfo");
        assert_eq!(provider.display_name, "My IDP");
        assert!(!provider.pkce);
        assert_eq!(provider.client_secret, "secret");

        let minimal = OAuth2ProviderConfig {
            name: "google".into(),
            ..OAuth2ProviderConfig::default()
        };
        let provider = minimal.provider().unwrap();
        assert_eq!(provider.display_name, "Google");
        assert_eq!(
            provider.auth_url,
            "https://accounts.google.com/o/oauth2/v2/auth"
        );
        assert!(provider.pkce);
    }

    #[test]
    fn config_json_matches_collection_field_names() {
        let json = serde_json::json!({
            "pkce": true,
            "name": "google",
            "clientId": "id",
            "clientSecret": "secret",
            "authURL": "https://a",
            "tokenURL": "https://t",
            "userInfoURL": "https://u",
            "displayName": "Google",
            "extra": {"key": "value"}
        });
        let config: OAuth2ProviderConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.client_id, "id");
        assert_eq!(config.client_secret, "secret");
        assert_eq!(config.auth_url, "https://a");
        assert_eq!(config.extra.get("key").unwrap(), "value");
        assert_eq!(config.pkce, Some(true));
    }

    #[test]
    fn token_response_parses_json_and_form_bodies() {
        let json = r#"{"access_token":"at","token_type":"Bearer","expires_in":3600,
            "refresh_token":"rt","scope":"email","id_token":"idt","custom":"x"}"#;
        let token = TokenResponse::from_json(json).unwrap();
        assert_eq!(token.access_token, "at");
        assert_eq!(token.token_type.as_deref(), Some("Bearer"));
        assert_eq!(token.expires_in, Some(3600));
        assert_eq!(token.refresh_token.as_deref(), Some("rt"));
        assert_eq!(token.id_token.as_deref(), Some("idt"));
        assert_eq!(token.extra.get("custom").unwrap(), "x");

        let form =
            parse_form_token_response("access_token=at&token_type=bearer&scope=email").unwrap();
        assert_eq!(form.access_token, "at");
        assert_eq!(form.token_type.as_deref(), Some("bearer"));
        assert_eq!(form.scope.as_deref(), Some("email"));

        assert!(TokenResponse::from_json("not json").is_err());
    }

    /// Go's `golang.org/x/oauth2` accepts a numeric `expires_in` in both JSON
    /// and form-encoded token responses. Before this test, the form path stored
    /// every value as a JSON string, so a form-encoded token response with
    /// `expires_in=3600` failed to deserialize and the login answered
    /// `400 Failed to fetch OAuth2 token.` (Go completes the login).
    #[test]
    fn token_response_accepts_numeric_string_expires_in() {
        let form = parse_form_token_response(
            "access_token=at&token_type=Bearer&expires_in=3600&refresh_token=rt",
        )
        .unwrap();
        assert_eq!(form.access_token, "at");
        assert_eq!(form.expires_in, Some(3600));
        assert_eq!(form.refresh_token.as_deref(), Some("rt"));

        let json =
            TokenResponse::from_json(r#"{"access_token":"at","expires_in":"3600"}"#).unwrap();
        assert_eq!(json.expires_in, Some(3600));

        // A missing/null lifetime stays None, and a non-numeric value is an
        // error like Go's token decoder.
        assert_eq!(
            TokenResponse::from_json(r#"{"access_token":"at","expires_in":null}"#)
                .unwrap()
                .expires_in,
            None
        );
        assert!(TokenResponse::from_json(r#"{"access_token":"at","expires_in":"soon"}"#).is_err());
        assert!(TokenResponse::from_json(r#"{"access_token":"at","expires_in":true}"#).is_err());
    }

    #[test]
    fn oauth2_user_json_matches_pocketbase() {
        let json = serde_json::json!({
            "expiry": "2026-01-01 00:00:00.000Z",
            "rawUser": {"sub": "123"},
            "id": "123",
            "name": "Test",
            "username": "test",
            "avatarURL": "https://avatar",
            "accessToken": "at",
            "refreshToken": "rt",
            "email": "test@example.com",
            "avatarUrl": "https://avatar"
        });
        let user: OAuth2User = serde_json::from_value(json).unwrap();
        assert_eq!(user.id, "123");
        assert_eq!(user.avatar_url, "https://avatar");
        assert_eq!(user.avatar_url_legacy, "https://avatar");
        assert_eq!(user.raw_user.get("sub").unwrap(), "123");
        assert_eq!(user.expiry.as_deref(), Some("2026-01-01 00:00:00.000Z"));
    }

    #[test]
    fn empty_auth_url_is_an_error() {
        let provider = OAuth2Provider::new("oidc").unwrap();
        let error = provider.build_auth_url("state", None).unwrap_err();
        assert!(matches!(error, AuthError::OAuth2(_)));
    }

    /// Go's `Microsoft.SetExtra` adds `openid` whenever `idTokenEmailClaim` is
    /// set, so the token response contains the id_token the hardened path reads.
    #[test]
    fn microsoft_id_token_email_claim_adds_openid_scope() {
        let config = OAuth2ProviderConfig {
            name: "microsoft".into(),
            client_id: "client-id".into(),
            extra: serde_json::from_value(serde_json::json!({
                "idTokenEmailClaim": "verified_primary_email",
            }))
            .unwrap(),
            ..OAuth2ProviderConfig::default()
        };
        let provider = config.provider().unwrap();
        assert!(provider.scopes.iter().any(|scope| scope == "openid"));
        assert!(provider.scopes.iter().any(|scope| scope == "User.Read"));
        let url = provider.build_auth_methods_url("state", None).unwrap();
        assert!(url.contains("openid"), "{url}");

        // `cast.ToString` stringifies any scalar, including booleans, so a
        // boolean extra (true *or* false) also adds the scope (F9).
        for value in [
            serde_json::json!(true),
            serde_json::json!(false),
            serde_json::json!(1),
        ] {
            let config = OAuth2ProviderConfig {
                name: "microsoft".into(),
                client_id: "client-id".into(),
                extra: serde_json::from_value(serde_json::json!({
                    "idTokenEmailClaim": value,
                }))
                .unwrap(),
                ..OAuth2ProviderConfig::default()
            };
            let provider = config.provider().unwrap();
            assert!(
                provider.scopes.iter().any(|scope| scope == "openid"),
                "{value} must add openid like Go's cast.ToString"
            );
        }

        // Unset/unknown/nil/slice values do not add the scope.
        for extra in [
            serde_json::json!({}),
            serde_json::json!({"idTokenEmailClaim": ""}),
            serde_json::json!({"idTokenEmailClaim": null}),
            serde_json::json!({"idTokenEmailClaim": ["email"]}),
        ] {
            let config = OAuth2ProviderConfig {
                name: "microsoft".into(),
                client_id: "client-id".into(),
                extra: serde_json::from_value(extra).unwrap(),
                ..OAuth2ProviderConfig::default()
            };
            let provider = config.provider().unwrap();
            assert!(!provider.scopes.iter().any(|scope| scope == "openid"));
        }
    }
}
