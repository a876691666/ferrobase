//! Type specific collection options (`base`, `auth`, `view`).
//!
//! PocketBase stores these under the `_collections.options` JSON column but
//! *flattens* them into the collection API JSON (`authRule`, `passwordAuth`,
//! `viewQuery`, ...). Both shapes are modeled here.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::util::random_secret;

/// Placeholder tokens available in the default email templates.
pub mod placeholders {
    /// Replaced with the application name.
    pub const APP_NAME: &str = "{APP_NAME}";
    /// Replaced with the application URL.
    pub const APP_URL: &str = "{APP_URL}";
    /// Replaced with an action token.
    pub const TOKEN: &str = "{TOKEN}";
    /// Replaced with an OTP code.
    pub const OTP: &str = "{OTP}";
    /// Replaced with the OTP id.
    pub const OTP_ID: &str = "{OTP_ID}";
    /// Replaced with the auth alert info.
    pub const ALERT_INFO: &str = "{ALERT_INFO}";
}

/// An email subject/body template.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct EmailTemplate {
    /// Email subject.
    pub subject: String,
    /// Email body (HTML).
    pub body: String,
}

impl EmailTemplate {
    /// Returns the default verification template.
    pub fn verification() -> Self {
        Self {
            subject: format!("Verify your {} email", placeholders::APP_NAME),
            body: r#"<p>Hello,</p>
<p>Thank you for joining us at {APP_NAME}.</p>
<p>Click on the button below to verify your email address.</p>
<p>
  <a class="btn" href="{APP_URL}/_/#/auth/confirm-verification/{TOKEN}" target="_blank" rel="noopener">Verify</a>
</p>
<p><i>If you didn't recently register, please ignore this email.</i></p>
<p>
  Thanks,<br/>
  {APP_NAME} team
</p>"#
                .to_owned(),
        }
    }

    /// Returns the default reset password template.
    pub fn reset_password() -> Self {
        Self {
            subject: format!("Reset your {} password", placeholders::APP_NAME),
            body: r#"<p>Hello,</p>
<p>Click on the button below to reset your password.</p>
<p>
  <a class="btn" href="{APP_URL}/_/#/auth/confirm-password-reset/{TOKEN}" target="_blank" rel="noopener">Reset password</a>
</p>
<p><i>If you didn't ask to reset your password, please ignore this email.</i></p>
<p>
  Thanks,<br/>
  {APP_NAME} team
</p>"#
                .to_owned(),
        }
    }

    /// Returns the default confirm email change template.
    pub fn confirm_email_change() -> Self {
        Self {
            subject: format!("Confirm your {} new email address", placeholders::APP_NAME),
            body: r#"<p>Hello,</p>
<p>Click on the button below to confirm your new email address.</p>
<p>
  <a class="btn" href="{APP_URL}/_/#/auth/confirm-email-change/{TOKEN}" target="_blank" rel="noopener">Confirm new email</a>
</p>
<p><i>If you didn't ask to change your email address, please ignore this email.</i></p>
<p>
  Thanks,<br/>
  {APP_NAME} team
</p>"#
                .to_owned(),
        }
    }

    /// Returns the default OTP template.
    pub fn otp() -> Self {
        Self {
            subject: format!("OTP for {}", placeholders::APP_NAME),
            body: r#"<p>Hello,</p>
<p>Your one-time password is: <strong>{OTP}</strong></p>
<p><i>If you didn't ask for the one-time password, you can ignore this email.</i></p>
<p>
  Thanks,<br/>
  {APP_NAME} team
</p>"#
                .to_owned(),
        }
    }

    /// Returns the default auth alert template.
    pub fn auth_alert() -> Self {
        Self {
            subject: "Login from a new location".to_owned(),
            body: r#"<p>Hello,</p>
<p>We noticed a login to your {APP_NAME} account from a new location:</p>
<p><em>{ALERT_INFO}</em></p>
<p><strong>If this wasn't you, you should immediately change your {APP_NAME} account password to revoke access from all other locations.</strong></p>
<p>If this was you, you may disregard this email.</p>
<p>
  Thanks,<br/>
  {APP_NAME} team
</p>"#
                .to_owned(),
        }
    }

    /// Returns `true` when both subject and body are non-empty.
    pub fn is_valid(&self) -> bool {
        !self.subject.is_empty() && !self.body.is_empty()
    }
}

/// Options for the "new device" auth alert email.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AuthAlertConfig {
    /// Whether auth alert emails are sent.
    pub enabled: bool,
    /// Alert email template.
    pub email_template: EmailTemplate,
}

/// A token secret/duration configuration.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TokenConfig {
    /// HMAC secret. Omitted from API responses when empty.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub secret: String,
    /// Token lifetime in seconds.
    pub duration: i64,
}

impl TokenConfig {
    /// Creates a token config with a fresh random secret of `len` characters.
    pub fn with_random_secret(duration: i64, len: usize) -> Self {
        Self {
            secret: random_secret(len),
            duration,
        }
    }
}

/// One-time password configuration.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OtpConfig {
    /// Whether OTP auth is enabled.
    pub enabled: bool,
    /// OTP lifetime in seconds.
    pub duration: i64,
    /// OTP length.
    pub length: i64,
    /// OTP email template.
    pub email_template: EmailTemplate,
}

/// Multi-factor authentication configuration.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MfaConfig {
    /// Whether MFA is enabled.
    pub enabled: bool,
    /// MFA session duration in seconds.
    pub duration: i64,
    /// Optional filter rule restricting MFA to matching records.
    pub rule: String,
}

/// Password authentication configuration.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PasswordAuthConfig {
    /// Whether password auth is enabled.
    pub enabled: bool,
    /// Field names usable as a login identity.
    pub identity_fields: Vec<String>,
}

/// The OAuth2 fields mapped to record fields.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OAuth2KnownFields {
    /// Record field receiving the provider id.
    pub id: String,
    /// Record field receiving the display name.
    pub name: String,
    /// Record field receiving the username.
    pub username: String,
    /// Record field receiving the avatar URL.
    #[serde(rename = "avatarURL")]
    pub avatar_url: String,
}

/// A single OAuth2 provider configuration.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OAuth2ProviderConfig {
    /// Overrides the provider default PKCE behavior.
    pub pkce: Option<bool>,
    /// Provider name (`google`, `github`, `gitlab`, ...).
    pub name: String,
    /// OAuth2 client id.
    pub client_id: String,
    /// OAuth2 client secret. Omitted from API responses when empty.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub client_secret: String,
    /// Authorization endpoint override.
    #[serde(rename = "authURL")]
    pub auth_url: String,
    /// Token endpoint override.
    #[serde(rename = "tokenURL")]
    pub token_url: String,
    /// User info endpoint override.
    #[serde(rename = "userInfoURL")]
    pub user_info_url: String,
    /// Provider display name.
    pub display_name: String,
    /// Provider extra configuration.
    ///
    /// Go's `map[string]any` is never rendered as `null` by
    /// `encoding/json/v2` (a nil map marshals to `{}`), so Ferrobase stores
    /// and returns `{}` as well. Legacy rows that hold `null` deserialize to
    /// the empty map and are rewritten as `{}` on the next save.
    #[serde(default, deserialize_with = "deserialize_extra")]
    pub extra: Map<String, Value>,
}

/// Deserializes an OAuth2 provider `extra` object, treating `null` (the old
/// Ferrobase representation) as the empty map Go would render as `{}`.
fn deserialize_extra<'de, D>(deserializer: D) -> Result<Map<String, Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(
        <Option<Map<String, Value>> as serde::Deserialize>::deserialize(deserializer)?
            .unwrap_or_default(),
    )
}

/// OAuth2 authentication configuration.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OAuth2Config {
    /// Configured providers (`null` in the DB when never configured).
    pub providers: Option<Vec<OAuth2ProviderConfig>>,
    /// Field mapping.
    pub mapped_fields: OAuth2KnownFields,
    /// Whether OAuth2 auth is enabled.
    pub enabled: bool,
}

/// Options of an `auth` collection.
///
/// All fields have PocketBase's new-auth-collection defaults, including random
/// token secrets (50 characters) generated by [`AuthOptions::default`].
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AuthOptions {
    /// Extra record constraint applied before returning an auth token.
    /// `Some("")` allows any auth record; `None` disables authentication.
    pub auth_rule: Option<String>,
    /// Rule granting admin-like permissions over the auth records.
    pub manage_rule: Option<String>,
    /// Auth alert configuration.
    pub auth_alert: AuthAlertConfig,
    /// OAuth2 configuration.
    pub oauth2: OAuth2Config,
    /// Password auth configuration.
    pub password_auth: PasswordAuthConfig,
    /// MFA configuration.
    pub mfa: MfaConfig,
    /// OTP configuration.
    pub otp: OtpConfig,
    /// Auth token configuration.
    pub auth_token: TokenConfig,
    /// Password reset token configuration.
    pub password_reset_token: TokenConfig,
    /// Email change token configuration.
    pub email_change_token: TokenConfig,
    /// Verification token configuration.
    pub verification_token: TokenConfig,
    /// File access token configuration.
    pub file_token: TokenConfig,
    /// Verification email template.
    pub verification_template: EmailTemplate,
    /// Reset password email template.
    pub reset_password_template: EmailTemplate,
    /// Confirm email change template.
    pub confirm_email_change_template: EmailTemplate,
    /// Unknown/future option keys preserved across round-trips.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for AuthOptions {
    fn default() -> Self {
        Self {
            auth_rule: Some(String::new()),
            manage_rule: None,
            auth_alert: AuthAlertConfig {
                enabled: true,
                email_template: EmailTemplate::auth_alert(),
            },
            oauth2: OAuth2Config::default(),
            password_auth: PasswordAuthConfig {
                enabled: true,
                identity_fields: vec!["email".to_owned()],
            },
            mfa: MfaConfig {
                enabled: false,
                duration: 600,
                rule: String::new(),
            },
            otp: OtpConfig {
                enabled: false,
                duration: 180,
                length: 8,
                email_template: EmailTemplate::otp(),
            },
            auth_token: TokenConfig::with_random_secret(432_000, 50),
            password_reset_token: TokenConfig::with_random_secret(1_800, 50),
            email_change_token: TokenConfig::with_random_secret(1_800, 50),
            verification_token: TokenConfig::with_random_secret(86_400, 50),
            file_token: TokenConfig::with_random_secret(180, 50),
            verification_template: EmailTemplate::verification(),
            reset_password_template: EmailTemplate::reset_password(),
            confirm_email_change_template: EmailTemplate::confirm_email_change(),
            extra: BTreeMap::new(),
        }
    }
}

impl AuthOptions {
    /// The Go zero value of the auth options struct: empty rules/templates,
    /// disabled providers and empty token secrets. Used when an import
    /// unmarshals an auth payload over an existing non-auth collection (Go
    /// keeps the leftover zero option fields instead of the factory defaults).
    pub fn zeroed() -> Self {
        Self {
            auth_rule: None,
            manage_rule: None,
            auth_alert: AuthAlertConfig::default(),
            oauth2: OAuth2Config::default(),
            password_auth: PasswordAuthConfig::default(),
            mfa: MfaConfig::default(),
            otp: OtpConfig::default(),
            auth_token: TokenConfig {
                secret: String::new(),
                duration: 0,
            },
            password_reset_token: TokenConfig {
                secret: String::new(),
                duration: 0,
            },
            email_change_token: TokenConfig {
                secret: String::new(),
                duration: 0,
            },
            verification_token: TokenConfig {
                secret: String::new(),
                duration: 0,
            },
            file_token: TokenConfig {
                secret: String::new(),
                duration: 0,
            },
            verification_template: EmailTemplate::default(),
            reset_password_template: EmailTemplate::default(),
            confirm_email_change_template: EmailTemplate::default(),
            extra: BTreeMap::new(),
        }
    }

    /// Regenerates all token secrets with random 50 character values.
    pub fn generate_secrets(&mut self) {
        self.auth_token.secret = random_secret(50);
        self.password_reset_token.secret = random_secret(50);
        self.email_change_token.secret = random_secret(50);
        self.verification_token.secret = random_secret(50);
        self.file_token.secret = random_secret(50);
    }

    /// Rotates only the auth-token secret.
    ///
    /// Go invalidates every previously issued auth token when the collection
    /// `authRule` changes (`onCollectionSaveExecute`); the JWT signature key is
    /// derived from this secret.
    pub fn rotate_auth_token_secret(&mut self) {
        self.auth_token.secret = random_secret(50);
    }

    /// Returns a copy safe to expose through the collections API: token and
    /// OAuth2 client secrets are cleared and empty providers are normalized to
    /// an empty array.
    pub fn redacted(&self) -> Self {
        let mut result = self.clone();
        result.auth_token.secret.clear();
        result.password_reset_token.secret.clear();
        result.email_change_token.secret.clear();
        result.verification_token.secret.clear();
        result.file_token.secret.clear();
        if let Some(providers) = result.oauth2.providers.as_mut() {
            for provider in providers {
                provider.client_secret.clear();
            }
        }
        result
    }

    /// Serializes the options to their flattened API JSON object.
    pub fn to_api_value(&self) -> Value {
        let mut value = serde_json::to_value(self.redacted()).unwrap_or(Value::Null);
        if let Value::Object(map) = &mut value
            && let Some(Value::Object(oauth2)) = map.get_mut("oauth2")
            && oauth2.get("providers").is_none_or(Value::is_null)
        {
            oauth2.insert("providers".to_owned(), Value::Array(Vec::new()));
        }
        value
    }
}

/// Options of a `base` collection (empty, but unknown keys are preserved).
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct BaseOptions {
    /// Unknown/future option keys preserved across round-trips.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Options of a `view` collection.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ViewOptions {
    /// The select query backing the view.
    pub view_query: String,
    /// Unknown/future option keys preserved across round-trips.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_defaults_match_go_new_auth_collection() {
        let options = AuthOptions::default();
        assert_eq!(options.auth_rule.as_deref(), Some(""));
        assert!(options.auth_alert.enabled);
        assert!(options.password_auth.enabled);
        assert_eq!(options.password_auth.identity_fields, ["email"]);
        assert_eq!(options.mfa.duration, 600);
        assert_eq!(options.otp.duration, 180);
        assert_eq!(options.otp.length, 8);
        assert_eq!(options.auth_token.duration, 432_000);
        assert_eq!(options.password_reset_token.duration, 1_800);
        assert_eq!(options.verification_token.duration, 86_400);
        assert_eq!(options.file_token.duration, 180);
        assert_eq!(options.auth_token.secret.len(), 50);
        assert!(options.verification_template.is_valid());
    }

    #[test]
    fn redaction_hides_secrets_but_keeps_shapes() {
        let mut options = AuthOptions::default();
        options.oauth2.enabled = true;
        options.oauth2.providers = Some(vec![OAuth2ProviderConfig {
            name: "github".to_owned(),
            client_id: "id".to_owned(),
            client_secret: "super-secret".to_owned(),
            ..OAuth2ProviderConfig::default()
        }]);

        let api = options.to_api_value();
        assert!(api["authToken"].get("secret").is_none());
        assert!(api["oauth2"]["providers"][0].get("clientSecret").is_none());
        assert_eq!(api["oauth2"]["providers"][0]["clientId"], "id");

        // the DB representation keeps the secrets
        let db = serde_json::to_value(&options).unwrap();
        assert_eq!(db["authToken"]["secret"].as_str().unwrap().len(), 50);
        assert_eq!(db["oauth2"]["providers"][0]["clientSecret"], "super-secret");
    }

    #[test]
    fn unknown_auth_option_keys_round_trip() {
        let mut options = AuthOptions::default();
        options
            .extra
            .insert("futureAuthOption".to_owned(), serde_json::json!({"a": 1}));
        let raw = serde_json::to_value(&options).unwrap();
        let parsed: AuthOptions = serde_json::from_value(raw).unwrap();
        assert_eq!(
            parsed.extra.get("futureAuthOption"),
            Some(&serde_json::json!({"a": 1}))
        );
    }

    #[test]
    fn oauth2_extra_is_an_empty_object_not_null() {
        let mut options = AuthOptions::default();
        options.oauth2.providers = Some(vec![OAuth2ProviderConfig {
            name: "github".to_owned(),
            ..OAuth2ProviderConfig::default()
        }]);

        // Both the DB row and the flattened API JSON match Go's
        // `encoding/json/v2` nil-map rendering.
        let db = serde_json::to_value(&options).unwrap();
        assert_eq!(db["oauth2"]["providers"][0]["extra"], serde_json::json!({}));
        assert_eq!(
            options.to_api_value()["oauth2"]["providers"][0]["extra"],
            serde_json::json!({})
        );
    }

    #[test]
    fn legacy_null_oauth2_extra_deserializes_to_empty_object() {
        let mut raw = serde_json::to_value(AuthOptions::default()).unwrap();
        raw["oauth2"]["providers"] = serde_json::json!([{
            "name": "github",
            "clientId": "id",
            "extra": null
        }]);

        let parsed: AuthOptions = serde_json::from_value(raw).unwrap();
        let provider = &parsed.oauth2.providers.as_ref().unwrap()[0];
        assert!(provider.extra.is_empty());
        assert_eq!(
            serde_json::to_value(&parsed).unwrap()["oauth2"]["providers"][0]["extra"],
            serde_json::json!({}),
            "the next save must rewrite null as {{}}"
        );
    }
}
