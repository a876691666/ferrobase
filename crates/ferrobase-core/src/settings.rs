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
    /// Top-level settings section (`"backups"`).
    pub section: &'static str,
    /// Field inside the section (`"cron"`).
    pub field: &'static str,
    /// PocketBase validation code (`"validation_invalid_cron"`).
    pub code: &'static str,
    /// Safe message, already sentenized (`"Invalid cron expression ..."`).
    pub message: String,
}

impl std::fmt::Display for SettingsValidationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{}.{}: {} ({})",
            self.section, self.field, self.message, self.code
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

impl Settings {
    /// Validates the settings the way PocketBase's `Settings.Validate` does.
    ///
    /// The only rule implemented so far is `backups.cron`; it is the one that
    /// a `PATCH /api/settings` can realistically break and the one that would
    /// otherwise silently disable `__pbAutoBackup__`.
    pub fn validate(&self) -> std::result::Result<(), SettingsValidationError> {
        if let Err(error) = self.backups.validate() {
            return Err(SettingsValidationError {
                section: "backups",
                field: "cron",
                code: VALIDATION_INVALID_CRON,
                message: sentenize(&error.message),
            });
        }

        Ok(())
    }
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
    pub async fn load(db: &Database) -> Result<Option<Self>> {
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

        match raw {
            Some(value) => {
                let value = String::from_utf8(value)
                    .map_err(|err| Error::Settings(format!("settings is not UTF-8: {err}")))?;
                serde_json::from_str(&value)
                    .map(Some)
                    .map_err(|err| Error::Settings(format!("invalid settings JSON: {err}")))
            }
            None => Ok(None),
        }
    }

    /// Loads settings, creating and persisting defaults when missing.
    pub async fn load_or_create(db: &Database) -> Result<Self> {
        if let Some(settings) = Self::load(db).await? {
            return Ok(settings);
        }

        let settings = Self::default();
        settings.save(db).await?;
        Ok(settings)
    }

    /// Persists the settings object into `_params`.
    pub async fn save(&self, db: &Database) -> Result<()> {
        let value = serde_json::to_string(self)
            .map_err(|err| Error::Settings(format!("failed to serialize settings: {err}")))?;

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

    fn temp_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ferrobase-settings-{name}-{}", std::process::id()))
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

    #[tokio::test]
    async fn save_and_load_roundtrip() {
        let dir = temp_dir("roundtrip");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let db = Database::open(dir.join("data.db")).await.unwrap();

        let mut settings = Settings::default();
        settings.meta.app_name = "Ferrobase".to_owned();
        settings.smtp.password = "secret".to_owned();
        settings.save(&db).await.unwrap();

        let loaded = Settings::load(&db).await.unwrap().expect("settings row");
        assert_eq!(loaded.meta.app_name, "Ferrobase");
        assert_eq!(loaded.smtp.password, "secret");

        // Second load_or_create must not overwrite existing data.
        let same = Settings::load_or_create(&db).await.unwrap();
        assert_eq!(same.meta.app_name, "Ferrobase");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn load_accepts_pocketbase_blob_value() {
        let dir = temp_dir("blob");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let db = Database::open(dir.join("data.db")).await.unwrap();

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

        let loaded = Settings::load(&db).await.unwrap().expect("blob settings");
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
        assert_eq!(error.section, "backups");
        assert_eq!(error.field, "cron");
        assert_eq!(error.code, VALIDATION_INVALID_CRON);
        assert_eq!(
            error.message,
            "Invalid cron expression - must be a valid macro or to have exactly 5 space separated segments."
        );

        // Go's segment text is sentenized by `safeErrorsData`.
        settings.backups.cron = "99 * * * *".to_owned();
        let error = settings.validate().expect_err("out of range");
        assert_eq!(
            error.message,
            "Invalid segment value - must be between the min and max of the segment."
        );
    }

    #[tokio::test]
    async fn load_or_create_inserts_default_row() {
        let dir = temp_dir("create");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let db = Database::open(dir.join("data.db")).await.unwrap();

        assert!(Settings::load(&db).await.unwrap().is_none());
        let settings = Settings::load_or_create(&db).await.unwrap();
        assert_eq!(settings.meta.app_name, "Acme");
        assert!(Settings::load(&db).await.unwrap().is_some());

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
