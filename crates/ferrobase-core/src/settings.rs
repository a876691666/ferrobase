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
/// AES key (16, 24 or 32 characters, like Go's `aes.NewCipher`) is read from
/// the environment on every load/save (matching Go's `os.Getenv` calls in
/// `core/settings_query.go` and `core/settings_model.go`). An unset or empty
/// variable means plain JSON.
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

    /// Whether save/load should use AES-GCM (AES-128/192/256, by key length).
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
    pub port: i64,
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
    pub cron_max_keep: i64,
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
pub use crate::settings_validate::SettingsValidationError;

/// Applies PocketBase's `inflector.Sentenize`: trim, capitalize the first
/// character and terminate with a period when there is no final punctuation.
pub(crate) fn sentenize(value: &str) -> String {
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
    pub max_requests: i64,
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
    pub max_days: i64,
    /// Minimum level.
    #[serde(rename = "minLevel")]
    pub min_level: i64,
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
            .with_conn_retry(|conn| {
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
    /// as a Go-compatible AES-GCM base64 string (AES-128, AES-192 or AES-256
    /// according to the key length); otherwise it is stored as plain JSON.
    ///
    /// The value is always bound as a BLOB, matching Go's `types.JSONRaw`
    /// (`[]byte`) column value: PocketBase v0.42 writes `typeof(value)='blob'`
    /// while Ferrobase previously wrote TEXT. Both storage classes are
    /// readable (see [`Settings::load`]); rewriting an old TEXT row normalizes
    /// it to BLOB without changing the JSON payload.
    pub async fn save(&self, db: &Database, encryption: &SettingsEncryption) -> Result<()> {
        let json = serde_json::to_vec(self)
            .map_err(|err| Error::Settings(format!("failed to serialize settings: {err}")))?;

        let value: Vec<u8> = match encryption.key() {
            Some(key) => crate::crypto::encrypt(&json, key)?.into_bytes(),
            None => json,
        };

        db.with_write_retry(|conn| {
            conn.execute(
                "INSERT INTO _params (id, value) VALUES ('settings', ?1)
                 ON CONFLICT(id) DO UPDATE SET
                    value = excluded.value,
                    updated = strftime('%Y-%m-%d %H:%M:%fZ')",
                rusqlite::params![value],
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

    async fn raw_value_type(db: &Database) -> String {
        db.with_conn(|conn| {
            conn.query_row(
                "SELECT typeof(value) FROM `_params` WHERE id = 'settings'",
                [],
                |row| row.get::<_, String>(0),
            )
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn save_stores_params_value_as_go_blob() {
        let (dir, db) = open_db("blob-save").await;

        let mut settings = Settings::default();
        settings.meta.app_name = "Blob App".to_owned();
        settings.s3.secret = "s3-secret".to_owned();
        settings
            .save(&db, &SettingsEncryption::default())
            .await
            .unwrap();

        // PocketBase's `types.JSONRaw` is a []byte, so the SQLite driver
        // stores it in the BLOB storage class.
        assert_eq!(raw_value_type(&db).await, "blob");
        assert!(raw_value(&db).await.starts_with('{'));

        let loaded = Settings::load(&db, &SettingsEncryption::default())
            .await
            .unwrap()
            .expect("settings row");
        assert_eq!(loaded.meta.app_name, "Blob App");
        assert_eq!(loaded.s3.secret, "s3-secret");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn encrypted_save_also_stores_a_blob() {
        let (dir, db) = open_db("blob-save-encrypted").await;
        let encryption = SettingsEncryption::new(Some("PB_TEST_SETTINGS_KEY"), Some(GO_KEY));

        Settings::default().save(&db, &encryption).await.unwrap();

        assert_eq!(raw_value_type(&db).await, "blob");
        let loaded = Settings::load(&db, &encryption)
            .await
            .unwrap()
            .expect("encrypted settings row");
        assert_eq!(loaded.meta.app_name, "Acme");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn legacy_text_params_row_is_readable_and_normalized_to_blob() {
        let (dir, db) = open_db("blob-legacy-text").await;

        // Older Ferrobase versions wrote TEXT; keep reading those rows.
        write_raw_value(&db, &serde_json::to_string(&Settings::default()).unwrap()).await;
        assert_eq!(raw_value_type(&db).await, "text");

        let loaded = Settings::load(&db, &SettingsEncryption::default())
            .await
            .unwrap()
            .expect("text settings row");
        loaded
            .save(&db, &SettingsEncryption::default())
            .await
            .unwrap();

        assert_eq!(raw_value_type(&db).await, "blob");
        assert_eq!(
            Settings::load(&db, &SettingsEncryption::default())
                .await
                .unwrap()
                .expect("rewritten settings row")
                .meta
                .app_name,
            "Acme"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    use crate::settings_validate::{
        MAX_SAFE_JSON_INT, VALIDATION_CONFLICTING_RATE_LIMIT_RULE, VALIDATION_IN_INVALID,
        VALIDATION_INVALID_IP_OR_SUBNET, VALIDATION_IS_EMAIL, VALIDATION_IS_HEX_COLOR,
        VALIDATION_IS_HOST, VALIDATION_IS_URL, VALIDATION_LENGTH_INVALID,
        VALIDATION_LENGTH_OUT_OF_RANGE, VALIDATION_MATCH_INVALID, VALIDATION_MAX, VALIDATION_MIN,
        VALIDATION_REQUIRED,
    };

    /// Runs `Settings::validate` and returns the errors (panics if valid).
    fn invalid(settings: &Settings) -> Vec<SettingsValidationError> {
        settings.validate().expect_err("settings must be invalid")
    }

    /// Finds one nested error by its dotted path.
    fn find<'a>(errors: &'a [SettingsValidationError], path: &str) -> &'a SettingsValidationError {
        errors
            .iter()
            .find(|error| error.path.join(".") == path)
            .unwrap_or_else(|| panic!("missing {path}: {errors:?}"))
    }

    /// Asserts a field error exactly like the Go oracle envelope.
    fn assert_field(errors: &[SettingsValidationError], path: &str, code: &str, message: &str) {
        let error = find(errors, path);
        assert_eq!(error.code, code, "{path}");
        assert_eq!(error.message, message, "{path}");
    }

    #[test]
    fn default_settings_are_valid() {
        assert!(Settings::default().validate().is_ok());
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
        let errors = invalid(&settings);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].path, vec!["backups", "cron"]);
        assert_eq!(errors[0].code, VALIDATION_INVALID_CRON);
        assert_eq!(
            errors[0].message,
            "Invalid cron expression - must be a valid macro or to have exactly 5 space separated segments."
        );

        // Go's segment text is sentenized by `safeErrorsData`.
        settings.backups.cron = "99 * * * *".to_owned();
        let errors = invalid(&settings);
        assert_eq!(
            errors[0].message,
            "Invalid segment value - must be between the min and max of the segment."
        );
    }

    #[test]
    fn meta_validation_matches_go_fixtures() {
        // `PATCH {"meta":{"appName":""}}` -> validation_required.
        let mut settings = Settings::default();
        settings.meta.app_name.clear();
        assert_field(
            &invalid(&settings),
            "meta.appName",
            VALIDATION_REQUIRED,
            "Cannot be blank.",
        );

        // 256 bytes -> validation_length_out_of_range with min/max params.
        let mut settings = Settings::default();
        settings.meta.app_name = "a".repeat(256);
        let errors = invalid(&settings);
        assert_field(
            &errors,
            "meta.appName",
            VALIDATION_LENGTH_OUT_OF_RANGE,
            "The length must be between 1 and 255.",
        );
        let params = find(&errors, "meta.appName").params.as_ref().unwrap();
        assert_eq!(params["min"], serde_json::json!(1));
        assert_eq!(params["max"], serde_json::json!(255));

        // 255 bytes is the upper bound and still valid.
        let mut settings = Settings::default();
        settings.meta.app_name = "a".repeat(255);
        assert!(settings.validate().is_ok());

        let mut settings = Settings::default();
        settings.meta.app_url.clear();
        assert_field(
            &invalid(&settings),
            "meta.appURL",
            VALIDATION_REQUIRED,
            "Cannot be blank.",
        );

        for url in ["foo/bar", "//foo", "http://", "http://a b"] {
            let mut settings = Settings::default();
            settings.meta.app_url = url.to_owned();
            assert_field(
                &invalid(&settings),
                "meta.appURL",
                VALIDATION_IS_URL,
                "Must be a valid URL.",
            );
        }
        // govalidator's `IsURL` accepts bare hosts, ports and mailto URLs.
        for url in [
            "https://example.com",
            "example.com",
            "localhost:8090",
            "1.2.3.4",
            "mailto:a@example.com",
            "http://localhost:8090/",
        ] {
            let mut settings = Settings::default();
            settings.meta.app_url = url.to_owned();
            assert!(settings.validate().is_ok(), "{url} must be a valid URL");
        }

        // `accentColor` is checked with Length(7,7) and then HexColor.
        let mut settings = Settings::default();
        settings.meta.accent_color = "red".to_owned();
        let errors = invalid(&settings);
        assert_field(
            &errors,
            "meta.accentColor",
            VALIDATION_LENGTH_INVALID,
            "The length must be exactly 7.",
        );
        let params = find(&errors, "meta.accentColor").params.as_ref().unwrap();
        assert_eq!(params["min"], serde_json::json!(7));
        assert_eq!(params["max"], serde_json::json!(7));

        let mut settings = Settings::default();
        settings.meta.accent_color = "#GGGGGG".to_owned();
        assert_field(
            &invalid(&settings),
            "meta.accentColor",
            VALIDATION_IS_HEX_COLOR,
            "Must be a valid hexadecimal color code.",
        );

        // A blank accent color is valid (Length skips empty values).
        let mut settings = Settings::default();
        settings.meta.accent_color.clear();
        assert!(settings.validate().is_ok());

        let mut settings = Settings::default();
        settings.meta.sender_address = "nope".to_owned();
        assert_field(
            &invalid(&settings),
            "meta.senderAddress",
            VALIDATION_IS_EMAIL,
            "Must be a valid email address.",
        );

        for address in ["a@b", "a b@c.d", "@example.com", "a@", "a@@b.c"] {
            let mut settings = Settings::default();
            settings.meta.sender_address = address.to_owned();
            assert_field(
                &invalid(&settings),
                "meta.senderAddress",
                VALIDATION_IS_EMAIL,
                "Must be a valid email address.",
            );
        }
        for address in ["a@b.c", "support@example.com", "a+b@example.co.uk"] {
            let mut settings = Settings::default();
            settings.meta.sender_address = address.to_owned();
            assert!(settings.validate().is_ok(), "{address} must be valid");
        }

        let mut settings = Settings::default();
        settings.meta.sender_name.clear();
        assert_field(
            &invalid(&settings),
            "meta.senderName",
            VALIDATION_REQUIRED,
            "Cannot be blank.",
        );

        let mut settings = Settings::default();
        settings.meta.sender_name = "b".repeat(256);
        assert_field(
            &invalid(&settings),
            "meta.senderName",
            VALIDATION_LENGTH_OUT_OF_RANGE,
            "The length must be between 1 and 255.",
        );
    }

    #[test]
    fn logs_validation_matches_go_fixtures() {
        for (field, code) in [("maxDataSize", VALIDATION_MIN), ("maxDays", VALIDATION_MIN)] {
            let mut settings = Settings::default();
            match field {
                "maxDataSize" => settings.logs.max_data_size = -1,
                _ => settings.logs.max_days = -1,
            }
            let errors = invalid(&settings);
            let error = find(&errors, &format!("logs.{field}"));
            assert_eq!(error.code, code, "{field}");
            assert_eq!(error.message, "Must be no less than 0.");
            let params = error.params.as_ref().unwrap();
            assert_eq!(params["threshold"], serde_json::json!(0));
        }

        // Above 2^53-1 -> validation_max_less_equal_than_required.
        for (field, setup) in [("maxDataSize", 0_u8), ("maxDays", 1), ("minLevel", 2)] {
            let mut settings = Settings::default();
            match setup {
                0 => settings.logs.max_data_size = MAX_SAFE_JSON_INT + 1,
                1 => settings.logs.max_days = MAX_SAFE_JSON_INT + 1,
                _ => settings.logs.min_level = MAX_SAFE_JSON_INT + 1,
            }
            let errors = invalid(&settings);
            let error = find(&errors, &format!("logs.{field}"));
            assert_eq!(error.code, VALIDATION_MAX);
            assert_eq!(
                error.message,
                format!("Must be no greater than {MAX_SAFE_JSON_INT}.")
            );
        }

        // `2^53-1` itself is accepted, and `minLevel` has no lower bound.
        let mut settings = Settings::default();
        settings.logs.max_data_size = MAX_SAFE_JSON_INT;
        settings.logs.max_days = MAX_SAFE_JSON_INT;
        settings.logs.min_level = -1;
        assert!(settings.validate().is_ok());
    }

    #[test]
    fn smtp_validation_matches_go_fixtures() {
        // Enabling without a host/port requires both.
        let mut settings = Settings::default();
        settings.smtp.enabled = true;
        settings.smtp.host.clear();
        settings.smtp.port = 0;
        let errors = invalid(&settings);
        assert_field(
            &errors,
            "smtp.host",
            VALIDATION_REQUIRED,
            "Cannot be blank.",
        );
        assert_field(
            &errors,
            "smtp.port",
            VALIDATION_REQUIRED,
            "Cannot be blank.",
        );

        for method in ["CRAM-MD5", "plain", "login"] {
            let mut settings = Settings::default();
            settings.smtp.auth_method = method.to_owned();
            assert_field(
                &invalid(&settings),
                "smtp.authMethod",
                VALIDATION_IN_INVALID,
                "Must be a valid value.",
            );
        }
        for method in ["", "LOGIN", "PLAIN"] {
            let mut settings = Settings::default();
            settings.smtp.auth_method = method.to_owned();
            assert!(settings.validate().is_ok(), "{method:?} must be valid");
        }

        for value in ["bad host", "-bad.example.com", "a..b", "[::1]"] {
            let mut settings = Settings::default();
            settings.smtp.host = value.to_owned();
            assert_field(
                &invalid(&settings),
                "smtp.host",
                VALIDATION_IS_HOST,
                "Must be a valid IP address or DNS name.",
            );
        }
        for value in [
            "smtp.example.com",
            "localhost",
            "127.0.0.1",
            "under_score.example.com",
        ] {
            let mut settings = Settings::default();
            settings.smtp.host = value.to_owned();
            assert!(settings.validate().is_ok(), "{value} must be a valid host");
        }

        let mut settings = Settings::default();
        settings.smtp.local_name = "bad host".to_owned();
        assert_field(
            &invalid(&settings),
            "smtp.localName",
            VALIDATION_IS_HOST,
            "Must be a valid IP address or DNS name.",
        );

        let mut settings = Settings::default();
        settings.smtp.port = -1;
        let errors = invalid(&settings);
        assert_field(
            &errors,
            "smtp.port",
            VALIDATION_MIN,
            "Must be no less than 0.",
        );
        assert_eq!(
            find(&errors, "smtp.port").params.as_ref().unwrap()["threshold"],
            0
        );

        // Go keeps the port as a plain `int`, so 70000 is accepted.
        let mut settings = Settings::default();
        settings.smtp.port = 70000;
        assert!(settings.validate().is_ok());
    }

    #[test]
    fn s3_validation_matches_go() {
        let mut settings = Settings::default();
        assert!(settings.validate().is_ok());

        // Endpoint format is checked even when the config is disabled.
        settings.s3.endpoint = "not a url".to_owned();
        let errors = invalid(&settings);
        assert_eq!(errors.len(), 1);
        assert_field(
            &errors,
            "s3.endpoint",
            VALIDATION_IS_URL,
            "Must be a valid URL.",
        );

        // Enabling requires every connection field.
        settings.s3.endpoint.clear();
        settings.s3.enabled = true;
        let errors = invalid(&settings);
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
        let errors = invalid(&settings);
        assert!(
            errors
                .iter()
                .all(|error| error.path.first().map(String::as_str) == Some("backups"))
        );
    }

    #[test]
    fn backups_validation_matches_go_fixtures() {
        // cronMaxKeep is required when cron is set ...
        let mut settings = Settings::default();
        settings.backups.cron = "* * * * *".to_owned();
        settings.backups.cron_max_keep = 0;
        assert_field(
            &invalid(&settings),
            "backups.cronMaxKeep",
            VALIDATION_REQUIRED,
            "Cannot be blank.",
        );

        // ... but a zero keep is fine when the scheduler is disabled.
        let mut settings = Settings::default();
        settings.backups.cron_max_keep = 0;
        assert!(settings.validate().is_ok());

        let mut settings = Settings::default();
        settings.backups.cron_max_keep = -1;
        let errors = invalid(&settings);
        assert_field(
            &errors,
            "backups.cronMaxKeep",
            VALIDATION_MIN,
            "Must be no less than 1.",
        );
        assert_eq!(
            find(&errors, "backups.cronMaxKeep")
                .params
                .as_ref()
                .unwrap()["threshold"],
            1
        );
    }

    #[test]
    fn batch_validation_matches_go_fixtures() {
        let mut settings = Settings::default();
        settings.batch.enabled = true;
        settings.batch.max_requests = 0;
        settings.batch.timeout = 0;
        let errors = invalid(&settings);
        assert_field(
            &errors,
            "batch.maxRequests",
            VALIDATION_REQUIRED,
            "Cannot be blank.",
        );
        assert_field(
            &errors,
            "batch.timeout",
            VALIDATION_REQUIRED,
            "Cannot be blank.",
        );

        for (field, expected_params) in [
            ("timeout", true),
            ("maxBodySize", true),
            ("maxRequests", true),
        ] {
            let mut settings = Settings::default();
            match field {
                "timeout" => settings.batch.timeout = -1,
                "maxBodySize" => settings.batch.max_body_size = -1,
                _ => settings.batch.max_requests = -1,
            }
            let errors = invalid(&settings);
            let error = find(&errors, &format!("batch.{field}"));
            assert_eq!(error.code, VALIDATION_MIN);
            assert_eq!(error.message, "Must be no less than 0.");
            if expected_params {
                assert_eq!(error.params.as_ref().unwrap()["threshold"], 0);
            }
        }
    }

    #[test]
    fn rate_limits_validation_matches_go_fixtures() {
        // Enabling without any rule requires the list.
        let mut settings = Settings::default();
        settings.rate_limits.enabled = true;
        settings.rate_limits.rules.clear();
        assert_field(
            &invalid(&settings),
            "rateLimits.rules",
            VALIDATION_REQUIRED,
            "Cannot be blank.",
        );

        // A bad label fails validation.Match.
        let mut settings = Settings::default();
        settings.rate_limits.rules = vec![RateLimitRule {
            label: "bad label!".to_owned(),
            duration: 1,
            max_requests: 1,
            ..RateLimitRule::default()
        }];
        assert_field(
            &invalid(&settings),
            "rateLimits.rules.0.label",
            VALIDATION_MATCH_INVALID,
            "Must be in a valid format.",
        );

        // Valid label shapes from Go's `rateLimitRuleLabelRegex`.
        for label in [
            "/api/",
            "/api/collections",
            "users:create",
            "*:create",
            "GET /api/collections/",
            "/",
            "a",
            "a:b",
            "/api/v1-x_y",
        ] {
            let mut settings = Settings::default();
            settings.rate_limits.rules = vec![RateLimitRule {
                label: label.to_owned(),
                duration: 1,
                max_requests: 1,
                ..RateLimitRule::default()
            }];
            assert!(settings.validate().is_ok(), "{label} must be valid");
        }

        // Duplicate labels conflict and are keyed by the offending index.
        let mut settings = Settings::default();
        settings.rate_limits.rules = vec![
            RateLimitRule {
                label: "/api/".to_owned(),
                duration: 1,
                max_requests: 1,
                ..RateLimitRule::default()
            },
            RateLimitRule {
                label: "/api/".to_owned(),
                duration: 2,
                max_requests: 2,
                ..RateLimitRule::default()
            },
        ];
        let errors = invalid(&settings);
        let error = find(&errors, "rateLimits.rules.1.label");
        assert_eq!(error.code, VALIDATION_CONFLICTING_RATE_LIMIT_RULE);
        assert_eq!(
            error.message,
            "Rate limit rule configuration with label /api/ already exists or conflicts with another rule."
        );
        assert_eq!(error.params.as_ref().unwrap()["label"], "/api/");

        // Zero duration/maxRequests are required errors.
        let mut settings = Settings::default();
        settings.rate_limits.rules = vec![RateLimitRule {
            label: "/api/".to_owned(),
            duration: 0,
            max_requests: 0,
            ..RateLimitRule::default()
        }];
        let errors = invalid(&settings);
        assert_field(
            &errors,
            "rateLimits.rules.0.duration",
            VALIDATION_REQUIRED,
            "Cannot be blank.",
        );
        assert_field(
            &errors,
            "rateLimits.rules.0.maxRequests",
            VALIDATION_REQUIRED,
            "Cannot be blank.",
        );

        // Audience must be "", "@guest" or "@auth".
        let mut settings = Settings::default();
        settings.rate_limits.rules = vec![RateLimitRule {
            label: "/api/".to_owned(),
            duration: 1,
            max_requests: 1,
            audience: "bad".to_owned(),
        }];
        assert_field(
            &invalid(&settings),
            "rateLimits.rules.0.audience",
            VALIDATION_IN_INVALID,
            "Must be a valid value.",
        );

        // Excluded IPs use the same IP/CIDR validator, keyed by index.
        for value in ["bad", "10.0.0.0/33"] {
            let mut settings = Settings::default();
            settings.rate_limits.excluded_ips = vec![value.to_owned()];
            let errors = invalid(&settings);
            assert_field(
                &errors,
                "rateLimits.excludedIPs.0",
                VALIDATION_INVALID_IP_OR_SUBNET,
                "Invalid IP or CIDR subnet.",
            );
        }

        // A `null` rules list is normalised to `[]` before validation.
        let mut settings = Settings::default();
        settings.rate_limits.rules.clear();
        assert!(settings.validate().is_ok());
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn superuser_ips_validation_matches_go_fixtures() {
        for value in ["bad", "10.0.0.0/33"] {
            let mut settings = Settings::default();
            settings.superuser_ips = vec![value.to_owned()];
            let errors = invalid(&settings);
            assert_field(
                &errors,
                "superuserIPs.0",
                VALIDATION_INVALID_IP_OR_SUBNET,
                "Invalid IP or CIDR subnet.",
            );
        }

        let mut settings = Settings::default();
        settings.superuser_ips = vec![String::new()];
        assert_field(
            &invalid(&settings),
            "superuserIPs.0",
            VALIDATION_REQUIRED,
            "Cannot be blank.",
        );

        let mut settings = Settings::default();
        settings.superuser_ips = vec![
            "1.2.3.4".to_owned(),
            "10.0.0.0/8".to_owned(),
            "::1".to_owned(),
            "fd00::/8".to_owned(),
        ];
        assert!(settings.validate().is_ok());
    }

    #[test]
    fn validation_collects_every_group_at_once() {
        let mut settings = Settings::default();
        settings.meta.app_name.clear();
        settings.logs.max_days = -1;
        settings.smtp.host = "bad host".to_owned();
        settings.batch.max_body_size = -1;
        settings.superuser_ips = vec!["bad".to_owned()];
        let errors = invalid(&settings);
        for path in [
            "superuserIPs.0",
            "meta.appName",
            "logs.maxDays",
            "smtp.host",
            "batch.maxBodySize",
        ] {
            find(&errors, path);
        }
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
