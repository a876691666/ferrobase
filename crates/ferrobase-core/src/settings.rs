//! PocketBase-compatible application settings.
//!
//! Settings live in `_params` under the `settings` key as a single JSON object.
//! The field names and defaults below were captured from a freshly bootstrapped
//! PocketBase v0.42.3 instance, so the admin UI sees the same shape.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use ferrobase_db::Database;

/// Key used in `_params`.
pub const SETTINGS_KEY: &str = "settings";

/// Settings encryption configuration resolved from `--encryptionEnv`.
///
/// PocketBase's flag stores the *name* of an environment variable; the actual
/// 32-character key is read from the environment on every load/save (matching
/// Go's `os.Getenv` calls in `core/settings_query.go` and
/// `core/settings_model.go`). An unset or empty variable means plain JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SettingsEncryption {
    env_name: Option<String>,
    key: Option<String>,
}

impl SettingsEncryption {
    /// Resolves the key from the process environment.
    ///
    /// `env_name` is the raw `--encryptionEnv` value. An unset, non-Unicode or
    /// empty variable resolves to no key, like `os.Getenv` returning `""`.
    #[must_use]
    pub fn resolve(env_name: Option<&str>) -> Self {
        let key = env_name
            .and_then(|name| std::env::var(name).ok())
            .filter(|key| !key.is_empty());
        Self {
            env_name: env_name.map(str::to_owned),
            key,
        }
    }

    /// Builds an explicit configuration (useful for tests and embedders).
    #[must_use]
    pub fn new(env_name: Option<&str>, key: Option<&str>) -> Self {
        Self {
            env_name: env_name.map(str::to_owned),
            key: key.filter(|key| !key.is_empty()).map(str::to_owned),
        }
    }

    /// The `--encryptionEnv` variable name, if the flag was provided.
    #[must_use]
    pub fn env_name(&self) -> Option<&str> {
        self.env_name.as_deref()
    }

    /// The resolved encryption key, if present and non-empty.
    #[must_use]
    pub fn key(&self) -> Option<&str> {
        self.key.as_deref()
    }

    /// Whether save/load should use AES-256-GCM.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.key.is_some()
    }

    /// Variable name used verbatim in PocketBase's error message (`""` when the
    /// flag was not set).
    fn display_name(&self) -> &str {
        self.env_name.as_deref().unwrap_or("")
    }
}

/// Top-level settings object.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Optional superuser IP allowlist (CIDR or plain IP).
    #[serde(rename = "superuserIPs")]
    pub superuser_ips: Vec<String>,
    /// SMTP configuration.
    pub smtp: SmtpConfig,
    /// Backup configuration.
    pub backups: BackupsConfig,
    /// S3 settings used for record files.
    pub s3: S3Config,
    /// UI/branding metadata.
    pub meta: MetaConfig,
    /// Rate limit rules.
    #[serde(rename = "rateLimits")]
    pub rate_limits: RateLimitsConfig,
    /// Trusted proxy headers.
    #[serde(rename = "trustedProxy")]
    pub trusted_proxy: TrustedProxyConfig,
    /// Batch endpoint configuration.
    pub batch: BatchConfig,
    /// Logs configuration.
    pub logs: LogsConfig,
}

/// SMTP configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SmtpConfig {
    /// Enable outbound email.
    pub enabled: bool,
    /// SMTP port.
    pub port: u16,
    /// SMTP host.
    pub host: String,
    /// SMTP username.
    pub username: String,
    /// SMTP password.
    pub password: String,
    /// `PLAIN` (default) or `LOGIN`.
    #[serde(rename = "authMethod")]
    pub auth_method: String,
    /// Enforce implicit TLS.
    pub tls: bool,
    /// HELO/EHLO local name.
    #[serde(rename = "localName")]
    pub local_name: String,
}

impl Default for SmtpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: 587,
            host: "smtp.example.com".to_owned(),
            username: String::new(),
            password: String::new(),
            auth_method: String::new(),
            tls: false,
            local_name: String::new(),
        }
    }
}

/// S3 configuration.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct S3Config {
    /// Enable S3 storage.
    pub enabled: bool,
    /// Bucket name.
    pub bucket: String,
    /// Region.
    pub region: String,
    /// Custom endpoint (empty for AWS).
    pub endpoint: String,
    /// Access key id.
    #[serde(rename = "accessKey")]
    pub access_key: String,
    /// Secret key. Omitted from JSON when empty, matching Go's `omitempty`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub secret: String,
    /// Use path-style addressing.
    #[serde(rename = "forcePathStyle")]
    pub force_path_style: bool,
}

impl S3Config {
    /// Builds the S3 credentials consumed by the backups filesystem
    /// (`ferrobase_jobs::backup::BackupManager::with_s3`).
    ///
    /// Both `settings.s3` and `settings.backups.s3` use this type; the backup
    /// manager only reads the latter when `enabled` is set.
    #[must_use]
    pub fn to_backup_s3_config(&self) -> ferrobase_jobs::backup::S3BackupConfig {
        ferrobase_jobs::backup::S3BackupConfig {
            bucket: self.bucket.clone(),
            region: self.region.clone(),
            endpoint: self.endpoint.clone(),
            access_key: self.access_key.clone(),
            secret: self.secret.clone(),
            force_path_style: self.force_path_style,
        }
    }
}

/// Backup configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BackupsConfig {
    /// Cron expression for automatic backups; empty disables them.
    pub cron: String,
    /// Max automatic backups to keep.
    #[serde(rename = "cronMaxKeep")]
    pub cron_max_keep: u32,
    /// Optional S3 destination.
    pub s3: S3Config,
}

impl Default for BackupsConfig {
    fn default() -> Self {
        Self {
            cron: String::new(),
            cron_max_keep: 3,
            s3: S3Config::default(),
        }
    }
}

/// PocketBase's `validation_invalid_cron` error code.
pub const VALIDATION_INVALID_CRON: &str = "validation_invalid_cron";

/// Error message PocketBase's `cron.NewSchedule` produces for an expression
/// that does not have exactly five space separated segments.
const INVALID_CRON_SEGMENTS: &str =
    "invalid cron expression - must be a valid macro or to have exactly 5 space separated segments";

/// A cron expression rejected by [`BackupsConfig`] validation.
///
/// Mirrors Go's `checkCronExpression`: the raw parser error is wrapped in a
/// `validation.NewError("validation_invalid_cron", ...)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronValidationError {
    /// Raw parser message (before PocketBase's `Sentenize`).
    pub message: String,
}

impl std::fmt::Display for CronValidationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for CronValidationError {}

impl BackupsConfig {
    /// Validates `backups.cron` like PocketBase's `BackupsConfig.Validate`.
    ///
    /// An empty expression disables auto backups and is valid. A non-empty one
    /// must parse with the same 5-field grammar (and macros) as the cron
    /// scheduler.
    pub fn validate(&self) -> std::result::Result<(), CronValidationError> {
        if self.cron.is_empty() {
            return Ok(());
        }

        // Keep the exact Go parser message (`Schedule::parse` already mirrors
        // `tools/cron/schedule.go`); only the segment-count case needs the
        // legacy wording PocketBase's error text uses.
        match ferrobase_jobs::cron::Schedule::parse(&self.cron) {
            Ok(_) => Ok(()),
            Err(ferrobase_jobs::JobsError::Cron(message)) => Err(CronValidationError {
                message: if message.contains("must be a valid macro or to have exactly 5") {
                    INVALID_CRON_SEGMENTS.to_owned()
                } else {
                    message
                },
            }),
            Err(error) => Err(CronValidationError {
                message: error.to_string(),
            }),
        }
    }
}

/// One invalid settings field, in PocketBase's `validation.Errors` shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsValidationError {
    /// Nested field path, e.g. `["backups", "s3", "bucket"]`.
    pub path: Vec<&'static str>,
    /// PocketBase validation code (`"validation_invalid_cron"`).
    pub code: &'static str,
    /// Safe message, already sentenized (`"Invalid cron expression ..."`).
    pub message: String,
}

impl std::fmt::Display for SettingsValidationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{}: {} ({})",
            self.path.join("."),
            self.message,
            self.code
        )
    }
}

impl std::error::Error for SettingsValidationError {}

/// Applies PocketBase's `inflector.Sentenize`: trim, capitalize the first
/// character and terminate with a period when there is no final punctuation.
fn sentenize(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        return String::new();
    }

    let mut result = String::with_capacity(value.len() + 1);
    let mut chars = value.chars();
    if let Some(first) = chars.next() {
        result.extend(first.to_uppercase());
        result.push_str(chars.as_str());
    }

    if !matches!(result.chars().last(), Some('.' | '?' | '!')) {
        result.push('.');
    }
    result
}

/// Validation codes/messages shared with PocketBase's `ozzo-validation` rules.
const VALIDATION_REQUIRED: &str = "validation_required";
const VALIDATION_IS_URL: &str = "validation_is_url";
const VALIDATION_IS_EMAIL: &str = "validation_is_email";
const VALIDATION_IS_HEX_COLOR: &str = "validation_is_hex_color";
const VALIDATION_LENGTH_INVALID: &str = "validation_length_invalid";
const VALIDATION_LENGTH_OUT_OF_RANGE: &str = "validation_length_out_of_range";
const MESSAGE_REQUIRED: &str = "Cannot be blank.";
const MESSAGE_INVALID_URL: &str = "Must be a valid URL.";
const MESSAGE_INVALID_EMAIL: &str = "Must be a valid email address.";
const MESSAGE_INVALID_HEX_COLOR: &str = "Must be a valid hexadecimal color code.";
const MESSAGE_LENGTH_EXACT_SEVEN: &str = "The length must be exactly 7.";
const MESSAGE_LENGTH_ONE_TO_255: &str = "The length must be between 1 and 255.";

impl Settings {
    /// Validates the settings the way PocketBase's `Settings.Validate` does.
    ///
    /// Mirrors the rules that a `PATCH /api/settings` can realistically break:
    /// `meta` (the UI/branding/sender values), `backups.cron` and the two S3
    /// configs (`s3` and `backups.s3`). Go collects every field error, so the
    /// result is a list.
    pub fn validate(&self) -> std::result::Result<(), Vec<SettingsValidationError>> {
        let mut errors = Vec::new();

        if let Err(error) = self.backups.validate() {
            errors.push(SettingsValidationError {
                path: vec!["backups", "cron"],
                code: VALIDATION_INVALID_CRON,
                message: sentenize(&error.message),
            });
        }

        self.meta.validate(&mut errors);
        self.s3.validate("s3", &mut errors);
        self.backups.s3.validate("backups.s3", &mut errors);

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

impl MetaConfig {
    /// Ports `MetaConfig.Validate`.
    fn validate(&self, errors: &mut Vec<SettingsValidationError>) {
        if self.accent_color.chars().count() != 7 {
            errors.push(SettingsValidationError {
                path: vec!["meta", "accentColor"],
                code: VALIDATION_LENGTH_INVALID,
                message: MESSAGE_LENGTH_EXACT_SEVEN.to_owned(),
            });
        } else if !is_hex_color(&self.accent_color) {
            errors.push(SettingsValidationError {
                path: vec!["meta", "accentColor"],
                code: VALIDATION_IS_HEX_COLOR,
                message: MESSAGE_INVALID_HEX_COLOR.to_owned(),
            });
        }

        for (field, value) in [
            ("appName", &self.app_name),
            ("senderName", &self.sender_name),
        ] {
            if value.is_empty() {
                errors.push(SettingsValidationError {
                    path: vec!["meta", field],
                    code: VALIDATION_REQUIRED,
                    message: MESSAGE_REQUIRED.to_owned(),
                });
            } else if value.chars().count() > 255 {
                errors.push(SettingsValidationError {
                    path: vec!["meta", field],
                    code: VALIDATION_LENGTH_OUT_OF_RANGE,
                    message: MESSAGE_LENGTH_ONE_TO_255.to_owned(),
                });
            }
        }

        if self.app_url.is_empty() {
            errors.push(SettingsValidationError {
                path: vec!["meta", "appURL"],
                code: VALIDATION_REQUIRED,
                message: MESSAGE_REQUIRED.to_owned(),
            });
        } else if !is_absolute_url(&self.app_url) {
            errors.push(SettingsValidationError {
                path: vec!["meta", "appURL"],
                code: VALIDATION_IS_URL,
                message: MESSAGE_INVALID_URL.to_owned(),
            });
        }

        if self.sender_address.is_empty() {
            errors.push(SettingsValidationError {
                path: vec!["meta", "senderAddress"],
                code: VALIDATION_REQUIRED,
                message: MESSAGE_REQUIRED.to_owned(),
            });
        } else if !is_email(&self.sender_address) {
            errors.push(SettingsValidationError {
                path: vec!["meta", "senderAddress"],
                code: VALIDATION_IS_EMAIL,
                message: MESSAGE_INVALID_EMAIL.to_owned(),
            });
        }
    }
}

/// Approximates Go's `govalidator.IsHexcolor` (the length rule above already
/// pins the value to seven characters, so `#rrggbb` is the accepted shape).
fn is_hex_color(value: &str) -> bool {
    value
        .strip_prefix('#')
        .is_some_and(|digits| digits.len() == 6 && digits.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Approximates Go's `govalidator.IsEmail` for the sender address.
fn is_email(value: &str) -> bool {
    let Some((local, domain)) = value.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && domain.contains('.')
        && !value.chars().any(char::is_whitespace)
}

impl S3Config {
    /// Ports `S3Config.Validate`: a non-empty endpoint must be a URL and, when
    /// enabled, every connection field is required.
    fn validate(&self, prefix: &'static str, errors: &mut Vec<SettingsValidationError>) {
        let mut path = prefix.split('.').collect::<Vec<_>>();
        if !self.endpoint.is_empty() && !is_absolute_url(&self.endpoint) {
            let mut field_path = path.clone();
            field_path.push("endpoint");
            errors.push(SettingsValidationError {
                path: field_path,
                code: VALIDATION_IS_URL,
                message: MESSAGE_INVALID_URL.to_owned(),
            });
        }
        if !self.enabled {
            return;
        }
        for field in ["endpoint", "bucket", "region", "accessKey"] {
            let value = match field {
                "endpoint" => &self.endpoint,
                "bucket" => &self.bucket,
                "region" => &self.region,
                _ => &self.access_key,
            };
            if value.is_empty() {
                let mut field_path = path.clone();
                field_path.push(field);
                errors.push(SettingsValidationError {
                    path: field_path,
                    code: VALIDATION_REQUIRED,
                    message: MESSAGE_REQUIRED.to_owned(),
                });
            }
        }
        if self.secret.is_empty() {
            path.push("secret");
            errors.push(SettingsValidationError {
                path,
                code: VALIDATION_REQUIRED,
                message: MESSAGE_REQUIRED.to_owned(),
            });
        }
    }
}

/// Approximates Go's `is.URL`: an absolute URL with a scheme, a non-empty
/// authority and no whitespace.
fn is_absolute_url(value: &str) -> bool {
    let Some((scheme, rest)) = value.split_once("://") else {
        return false;
    };
    let mut chars = scheme.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    !authority.is_empty() && !value.chars().any(char::is_whitespace)
}

/// UI/branding metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MetaConfig {
    /// UI accent color (hex).
    #[serde(rename = "accentColor")]
    pub accent_color: String,
    /// Application name.
    #[serde(rename = "appName")]
    pub app_name: String,
    /// Public application URL.
    #[serde(rename = "appURL")]
    pub app_url: String,
    /// Default sender name.
    #[serde(rename = "senderName")]
    pub sender_name: String,
    /// Default sender address.
    #[serde(rename = "senderAddress")]
    pub sender_address: String,
    /// Hide the UI controls.
    #[serde(rename = "hideControls")]
    pub hide_controls: bool,
}

impl Default for MetaConfig {
    fn default() -> Self {
        Self {
            accent_color: "#1055c9".to_owned(),
            app_name: "Acme".to_owned(),
            app_url: "http://localhost:8090".to_owned(),
            sender_name: "Support".to_owned(),
            sender_address: "support@example.com".to_owned(),
            hide_controls: false,
        }
    }
}

/// One rate limit rule.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RateLimitRule {
    /// Label (tag, path, or path prefix).
    pub label: String,
    /// `""`, `@guest`, or `@auth`.
    pub audience: String,
    /// Window length in seconds.
    pub duration: i64,
    /// Max requests per window.
    #[serde(rename = "maxRequests")]
    pub max_requests: i64,
}

/// Rate limiting configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RateLimitsConfig {
    /// Rules, evaluated in order.
    pub rules: Vec<RateLimitRule>,
    /// IPs excluded from rate limiting.
    #[serde(rename = "excludedIPs")]
    pub excluded_ips: Vec<String>,
    /// Enable rate limiting.
    pub enabled: bool,
}

impl Default for RateLimitsConfig {
    fn default() -> Self {
        Self {
            rules: vec![
                RateLimitRule {
                    label: "*:auth".to_owned(),
                    audience: String::new(),
                    duration: 3,
                    max_requests: 2,
                },
                RateLimitRule {
                    label: "*:create".to_owned(),
                    audience: String::new(),
                    duration: 5,
                    max_requests: 20,
                },
                RateLimitRule {
                    label: "/api/batch".to_owned(),
                    audience: String::new(),
                    duration: 1,
                    max_requests: 3,
                },
                RateLimitRule {
                    label: "/api/".to_owned(),
                    audience: String::new(),
                    duration: 10,
                    max_requests: 300,
                },
            ],
            excluded_ips: Vec::new(),
            enabled: false,
        }
    }
}

/// Trusted proxy configuration.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrustedProxyConfig {
    /// Explicit trusted headers.
    pub headers: Vec<String>,
    /// Use the left-most IP from trusted headers.
    #[serde(rename = "useLeftmostIP")]
    pub use_leftmost_ip: bool,
}

/// Batch endpoint configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BatchConfig {
    /// Enable the batch endpoint.
    pub enabled: bool,
    /// Max sub-requests.
    #[serde(rename = "maxRequests")]
    pub max_requests: u32,
    /// Timeout in seconds.
    pub timeout: i64,
    /// Max body size in bytes (0 = default).
    #[serde(rename = "maxBodySize")]
    pub max_body_size: i64,
}

impl Default for BatchConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_requests: 50,
            timeout: 3,
            max_body_size: 0,
        }
    }
}

/// Logs configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LogsConfig {
    /// Max serialized log data size (0 = ~16KB).
    #[serde(rename = "maxDataSize")]
    pub max_data_size: i64,
    /// Retention in days.
    #[serde(rename = "maxDays")]
    pub max_days: i32,
    /// Minimum level.
    #[serde(rename = "minLevel")]
    pub min_level: i32,
    /// Store client IPs.
    #[serde(rename = "logIP")]
    pub log_ip: bool,
    /// Store auth record ids.
    #[serde(rename = "logAuthId")]
    pub log_auth_id: bool,
}

impl Default for LogsConfig {
    fn default() -> Self {
        Self {
            max_data_size: 0,
            max_days: 5,
            min_level: 0,
            log_ip: true,
            log_auth_id: false,
        }
    }
}

impl Settings {
    /// Loads settings from `_params`, returning `None` when the row is missing.
    ///
    /// Mirrors PocketBase's `loadParam`: the stored value is first decoded as
    /// plain JSON; only when that fails is it decrypted with the key from
    /// `--encryptionEnv`. If decryption is needed but no non-empty key is
    /// available, the exact Go error is returned.
    pub async fn load(db: &Database, encryption: &SettingsEncryption) -> Result<Option<Self>> {
        let raw: Option<Vec<u8>> = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT value FROM _params WHERE id = 'settings'",
                    [],
                    |row| {
                        // PocketBase's Go driver may store the JSON column as a
                        // BLOB (`[]byte`) even though the schema declares JSON;
                        // accept both TEXT and BLOB like the Go scanner does.
                        use rusqlite::types::ValueRef;
                        Ok(match row.get_ref(0)? {
                            ValueRef::Text(value) => Some(value.to_vec()),
                            ValueRef::Blob(value) => Some(value.to_vec()),
                            ValueRef::Null => None,
                            _ => None,
                        })
                    },
                )
                .or_else(|err| match err {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    other => Err(other),
                })
            })
            .await?;

        let Some(value) = raw else {
            return Ok(None);
        };

        // 1. Try plain JSON first, exactly like Go's `json.Unmarshal(param.Value, s)`.
        if let Ok(settings) = serde_json::from_slice::<Self>(&value) {
            return Ok(Some(settings));
        }

        // 2. Plain JSON failed: a missing key is a hard error with Go's message.
        let Some(key) = encryption.key() else {
            return Err(Error::SettingsEncryptionKeyMissing(
                encryption.display_name().to_owned(),
            ));
        };

        // 3. Decrypt, then decode the recovered JSON.
        let ciphertext = std::str::from_utf8(&value)
            .map_err(|err| Error::SettingsCrypto(format!("settings value is not UTF-8: {err}")))?;
        let decrypted = crate::crypto::decrypt(ciphertext, key)?;
        serde_json::from_slice(&decrypted)
            .map(Some)
            .map_err(|err| Error::Settings(format!("invalid decrypted settings JSON: {err}")))
    }

    /// Loads settings, creating and persisting defaults when missing.
    pub async fn load_or_create(db: &Database, encryption: &SettingsEncryption) -> Result<Self> {
        if let Some(settings) = Self::load(db, encryption).await? {
            return Ok(settings);
        }

        let settings = Self::default();
        settings.save(db, encryption).await?;
        Ok(settings)
    }

    /// Persists the settings object into `_params`.
    ///
    /// When [`SettingsEncryption`] carries a non-empty key the JSON is stored
    /// as a Go-compatible AES-256-GCM base64 string; otherwise it is stored as
    /// plain JSON.
    pub async fn save(&self, db: &Database, encryption: &SettingsEncryption) -> Result<()> {
        let json = serde_json::to_vec(self)
            .map_err(|err| Error::Settings(format!("failed to serialize settings: {err}")))?;

        let value = match encryption.key() {
            Some(key) => crate::crypto::encrypt(&json, key)?,
            None => String::from_utf8(json)
                .map_err(|err| Error::Settings(format!("settings JSON is not UTF-8: {err}")))?,
        };

        db.with_write(|conn| {
            conn.execute(
                "INSERT INTO _params (id, value) VALUES ('settings', ?1)
                 ON CONFLICT(id) DO UPDATE SET
                    value = excluded.value,
                    updated = strftime('%Y-%m-%d %H:%M:%fZ')",
                [value],
            )?;
            Ok(())
        })
        .await?;
        Ok(())
    }
}

/// Shared settings handle used by [`crate::App`].
pub type SharedSettings = Arc<Settings>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Key and ciphertext produced by PocketBase's actual Go implementation:
    ///
    /// ```text
    /// security.Encrypt([]byte(`{"meta":{"appName":"GoEncryptedSettings"}}`),
    ///                  "0123456789abcdef0123456789abcdef")
    /// ```
    ///
    /// The Go program was compiled from `tools/security/encrypt.go` at
    /// PocketBase v0.42.3 so the fixture exercises the real wire format
    /// (`base64.StdEncoding(nonce || ciphertext || tag)`).
    const GO_KEY: &str = "0123456789abcdef0123456789abcdef";
    const GO_SETTINGS_CIPHERTEXT: &str = "sAieLEssqwwTqsvJRrdRNb/3EiZA3n2BxW9Zyiy+Lf0eawSEFASEKWeJiok2Ga4r6oJ+F4o7l5AWSVw5S9iOQXTOzhZZsw==";

    fn temp_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ferrobase-settings-{name}-{}", std::process::id()))
    }

    async fn open_db(name: &str) -> (PathBuf, Database) {
        let dir = temp_dir(name);
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let db = Database::open(dir.join("data.db")).await.unwrap();
        (dir, db)
    }

    async fn raw_value(db: &Database) -> String {
        let raw: Vec<u8> = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT value FROM _params WHERE id = 'settings'",
                    [],
                    |row| {
                        use rusqlite::types::ValueRef;
                        Ok(match row.get_ref(0)? {
                            ValueRef::Text(value) | ValueRef::Blob(value) => value.to_vec(),
                            other => panic!("unexpected settings value type: {other:?}"),
                        })
                    },
                )
            })
            .await
            .unwrap();
        String::from_utf8(raw).unwrap()
    }

    async fn write_raw_value(db: &Database, value: &str) {
        let value = value.to_owned();
        db.with_write(move |conn| {
            conn.execute(
                "INSERT INTO `_params` (id, value) VALUES ('settings', ?1)
                 ON CONFLICT(id) DO UPDATE SET value = excluded.value",
                [value],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    }

    #[test]
    fn defaults_match_pocketbase_shape() {
        let value = serde_json::to_value(Settings::default()).unwrap();
        assert_eq!(value["superuserIPs"], serde_json::json!([]));
        assert_eq!(value["smtp"]["host"], "smtp.example.com");
        assert_eq!(value["smtp"]["port"], 587);
        assert_eq!(value["backups"]["cronMaxKeep"], 3);
        assert_eq!(value["meta"]["accentColor"], "#1055c9");
        assert_eq!(value["meta"]["appName"], "Acme");
        assert_eq!(value["logs"]["maxDays"], 5);
        assert_eq!(value["logs"]["logIP"], true);
        assert_eq!(value["rateLimits"]["enabled"], false);
        assert_eq!(value["rateLimits"]["rules"].as_array().unwrap().len(), 4);
        assert!(value["s3"].get("secret").is_none());
        assert!(value["backups"]["s3"].get("secret").is_none());
    }

    #[test]
    fn resolves_encryption_key_from_environment() {
        // `PATH` is guaranteed to be present in the test environment, so this
        // verifies the `--encryptionEnv` name -> value resolution without
        // mutating the process environment (which is unsafe in edition 2024).
        let resolved = SettingsEncryption::resolve(Some("PATH"));
        assert!(resolved.key().is_some());
        assert!(resolved.is_enabled());
        assert_eq!(resolved.env_name(), Some("PATH"));

        let missing = SettingsEncryption::resolve(Some("FERROBASE_TEST_UNSET_ENCRYPTION_ENV"));
        assert_eq!(missing.key(), None);
        assert!(!missing.is_enabled());
        assert_eq!(
            missing.env_name(),
            Some("FERROBASE_TEST_UNSET_ENCRYPTION_ENV")
        );

        // Empty keys are the same as an unset variable: plain JSON.
        assert_eq!(SettingsEncryption::new(Some("X"), Some("")).key(), None);
    }

    #[tokio::test]
    async fn plain_save_and_load_roundtrip_is_unchanged() {
        let (dir, db) = open_db("roundtrip").await;
        let plain = SettingsEncryption::default();

        let mut settings = Settings::default();
        settings.meta.app_name = "Ferrobase".to_owned();
        settings.smtp.password = "secret".to_owned();
        settings.save(&db, &plain).await.unwrap();

        let raw = raw_value(&db).await;
        assert!(raw.starts_with('{'), "plain settings must stay JSON: {raw}");

        let loaded = Settings::load(&db, &plain)
            .await
            .unwrap()
            .expect("settings row");
        assert_eq!(loaded.meta.app_name, "Ferrobase");
        assert_eq!(loaded.smtp.password, "secret");

        // Second load_or_create must not overwrite existing data.
        let same = Settings::load_or_create(&db, &plain).await.unwrap();
        assert_eq!(same.meta.app_name, "Ferrobase");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn encrypted_save_and_load_roundtrip() {
        let (dir, db) = open_db("encrypted-roundtrip").await;
        let encryption = SettingsEncryption::new(Some("PB_TEST_SETTINGS_KEY"), Some(GO_KEY));

        let mut settings = Settings::default();
        settings.meta.app_name = "Encrypted Ferrobase".to_owned();
        settings.smtp.password = "top-secret".to_owned();
        settings.save(&db, &encryption).await.unwrap();

        let raw = raw_value(&db).await;
        assert!(!raw.starts_with('{'), "encrypted settings must not be JSON");
        assert!(
            serde_json::from_str::<Settings>(&raw).is_err(),
            "encrypted value must not decode as plain JSON"
        );
        // Go writes standard padded base64.
        assert_eq!(raw.len() % 4, 0);

        let loaded = Settings::load(&db, &encryption)
            .await
            .unwrap()
            .expect("settings row");
        assert_eq!(loaded.meta.app_name, "Encrypted Ferrobase");
        assert_eq!(loaded.smtp.password, "top-secret");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn loads_go_encrypted_settings_fixture() {
        let (dir, db) = open_db("go-fixture").await;
        write_raw_value(&db, GO_SETTINGS_CIPHERTEXT).await;

        let encryption = SettingsEncryption::new(Some("PB_TEST_SETTINGS_KEY"), Some(GO_KEY));
        let loaded = Settings::load(&db, &encryption)
            .await
            .unwrap()
            .expect("Go encrypted settings");
        assert_eq!(loaded.meta.app_name, "GoEncryptedSettings");
        // Fields omitted by the Go fixture fall back to PocketBase defaults.
        assert_eq!(loaded.smtp.host, "smtp.example.com");
        assert_eq!(loaded.logs.max_days, 5);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn plain_value_loads_even_with_encryption_configured() {
        let (dir, db) = open_db("plain-with-key").await;
        let plain = SettingsEncryption::default();
        let encryption = SettingsEncryption::new(Some("PB_TEST_SETTINGS_KEY"), Some(GO_KEY));

        let mut settings = Settings::default();
        settings.meta.app_name = "Plain".to_owned();
        settings.save(&db, &plain).await.unwrap();

        // Go first tries plain JSON, so an existing unencrypted database keeps
        // working after `--encryptionEnv` is added.
        let loaded = Settings::load(&db, &encryption).await.unwrap().unwrap();
        assert_eq!(loaded.meta.app_name, "Plain");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn missing_key_reports_go_error_message() {
        let (dir, db) = open_db("missing-key").await;
        write_raw_value(&db, GO_SETTINGS_CIPHERTEXT).await;

        // Flag set, env var unset/empty.
        let err = Settings::load(&db, &SettingsEncryption::new(Some("PB_SETTINGS_KEY"), None))
            .await
            .unwrap_err();
        assert!(matches!(
            &err,
            Error::SettingsEncryptionKeyMissing(name) if name == "PB_SETTINGS_KEY"
        ));
        assert_eq!(
            err.to_string(),
            r#"invalid settings db data or missing encryption key "PB_SETTINGS_KEY""#
        );

        // Flag absent: Go's message still includes an empty quoted name.
        let err = Settings::load(&db, &SettingsEncryption::default())
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            r#"invalid settings db data or missing encryption key """#
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn wrong_key_fails_to_decrypt() {
        let (dir, db) = open_db("wrong-key").await;
        let encryption = SettingsEncryption::new(Some("PB_TEST_SETTINGS_KEY"), Some(GO_KEY));

        let settings = Settings::default();
        settings.save(&db, &encryption).await.unwrap();

        let wrong_key = SettingsEncryption::new(
            Some("PB_TEST_SETTINGS_KEY"),
            Some("0123456789abcdef0123456789abcdee"),
        );
        let err = Settings::load(&db, &wrong_key).await.unwrap_err();
        assert!(matches!(err, Error::SettingsCrypto(_)));
        assert!(err.to_string().contains("wrong encryption key"));

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn empty_key_saves_plain_json() {
        let (dir, db) = open_db("empty-key").await;
        let empty_key = SettingsEncryption::new(Some("PB_TEST_SETTINGS_KEY"), Some(""));

        let settings = Settings::default();
        settings.save(&db, &empty_key).await.unwrap();

        assert!(raw_value(&db).await.starts_with('{'));
        assert!(Settings::load(&db, &empty_key).await.unwrap().is_some());

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn load_or_create_with_encryption_writes_encrypted_defaults() {
        let (dir, db) = open_db("create-encrypted").await;
        let encryption = SettingsEncryption::new(Some("PB_TEST_SETTINGS_KEY"), Some(GO_KEY));

        assert!(Settings::load(&db, &encryption).await.unwrap().is_none());
        let settings = Settings::load_or_create(&db, &encryption).await.unwrap();
        assert_eq!(settings.meta.app_name, "Acme");
        assert!(!raw_value(&db).await.starts_with('{'));
        assert!(Settings::load(&db, &encryption).await.unwrap().is_some());

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn load_accepts_pocketbase_blob_value() {
        let (dir, db) = open_db("blob").await;

        let json = serde_json::to_vec(&Settings::default()).unwrap();
        db.with_write(move |conn| {
            conn.execute(
                "INSERT INTO `_params` (id, value) VALUES ('settings', ?1)",
                [json],
            )?;
            Ok(())
        })
        .await
        .unwrap();

        let loaded = Settings::load(&db, &SettingsEncryption::default())
            .await
            .unwrap()
            .expect("blob settings");
        assert_eq!(loaded.meta.app_name, "Acme");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn cron_validation_matches_go_errors() {
        let mut settings = Settings::default();
        assert!(
            settings.validate().is_ok(),
            "empty cron disables auto backups"
        );

        settings.backups.cron = "@daily".to_owned();
        assert!(settings.validate().is_ok(), "macros are valid");

        settings.backups.cron = "invalid".to_owned();
        let error = settings.validate().expect_err("invalid cron");
        assert_eq!(error.len(), 1);
        assert_eq!(error[0].path, vec!["backups", "cron"]);
        assert_eq!(error[0].code, VALIDATION_INVALID_CRON);
        assert_eq!(
            error[0].message,
            "Invalid cron expression - must be a valid macro or to have exactly 5 space separated segments."
        );

        // Go's segment text is sentenized by `safeErrorsData`.
        settings.backups.cron = "99 * * * *".to_owned();
        let error = settings.validate().expect_err("out of range");
        assert_eq!(
            error[0].message,
            "Invalid segment value - must be between the min and max of the segment."
        );
    }

    #[test]
    fn meta_validation_matches_go() {
        // Go-observed fixture: PATCH settings `{"meta":{"senderAddress":
        // "not-an-email"}}` -> data.meta.senderAddress
        // `{"code":"validation_is_email","message":"Must be a valid email address."}`.
        let mut settings = Settings::default();
        assert!(settings.validate().is_ok(), "default meta is valid");

        settings.meta.sender_address = "not-an-email".to_owned();
        let errors = settings.validate().expect_err("invalid sender address");
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].path, vec!["meta", "senderAddress"]);
        assert_eq!(errors[0].code, VALIDATION_IS_EMAIL);
        assert_eq!(errors[0].message, "Must be a valid email address.");

        settings.meta.sender_address = String::new();
        let errors = settings.validate().expect_err("blank sender address");
        assert_eq!(errors[0].code, VALIDATION_REQUIRED);
        assert_eq!(errors[0].message, "Cannot be blank.");

        settings = Settings::default();
        settings.meta.sender_address = "support@example.com".to_owned();
        settings.meta.app_url = "nope".to_owned();
        let errors = settings.validate().expect_err("invalid app url");
        assert_eq!(errors[0].path, vec!["meta", "appURL"]);
        assert_eq!(errors[0].code, VALIDATION_IS_URL);
        assert_eq!(errors[0].message, "Must be a valid URL.");

        settings = Settings::default();
        settings.meta.sender_address = "support@example.com".to_owned();
        settings.meta.app_name = String::new();
        let errors = settings.validate().expect_err("blank app name");
        assert_eq!(errors[0].path, vec!["meta", "appName"]);
        assert_eq!(errors[0].code, VALIDATION_REQUIRED);

        settings = Settings::default();
        settings.meta.sender_address = "support@example.com".to_owned();
        settings.meta.accent_color = "#12345".to_owned();
        let errors = settings.validate().expect_err("bad accent color length");
        assert_eq!(errors[0].path, vec!["meta", "accentColor"]);
        assert_eq!(errors[0].code, VALIDATION_LENGTH_INVALID);

        settings.meta.accent_color = "#12345g".to_owned();
        let errors = settings.validate().expect_err("bad accent color");
        assert_eq!(errors[0].code, VALIDATION_IS_HEX_COLOR);
    }

    #[test]
    fn s3_validation_matches_go() {
        let mut settings = Settings::default();
        assert!(settings.validate().is_ok());

        // Endpoint format is checked even when the config is disabled.
        settings.s3.endpoint = "not a url".to_owned();
        let errors = settings.validate().expect_err("invalid endpoint");
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].path, vec!["s3", "endpoint"]);
        assert_eq!(errors[0].code, VALIDATION_IS_URL);
        assert_eq!(errors[0].message, "Must be a valid URL.");

        // Enabling requires every connection field.
        settings.s3.endpoint.clear();
        settings.s3.enabled = true;
        let errors = settings.validate().expect_err("missing s3 fields");
        let mut fields: Vec<_> = errors.iter().map(|error| error.path.join(".")).collect();
        fields.sort();
        assert_eq!(
            fields,
            vec![
                "s3.accessKey",
                "s3.bucket",
                "s3.endpoint",
                "s3.region",
                "s3.secret",
            ]
        );
        assert!(
            errors
                .iter()
                .all(|error| error.code == VALIDATION_REQUIRED
                    && error.message == "Cannot be blank.")
        );

        // The same rules apply to the backups S3 config.
        settings.s3 = S3Config::default();
        settings.backups.s3.enabled = true;
        let errors = settings.validate().expect_err("missing backups s3 fields");
        assert!(
            errors
                .iter()
                .all(|error| error.path.first() == Some(&"backups"))
        );
    }

    #[tokio::test]
    async fn load_or_create_inserts_default_row() {
        let (dir, db) = open_db("create").await;
        let plain = SettingsEncryption::default();

        assert!(Settings::load(&db, &plain).await.unwrap().is_none());
        let settings = Settings::load_or_create(&db, &plain).await.unwrap();
        assert_eq!(settings.meta.app_name, "Acme");
        assert!(Settings::load(&db, &plain).await.unwrap().is_some());

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
