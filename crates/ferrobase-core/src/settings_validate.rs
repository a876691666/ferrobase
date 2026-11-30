//! PocketBase-compatible `Settings.Validate`.
//!
//! PocketBase validates the settings model with `ozzo-validation`: every
//! struct field collects at most one error (the first failing rule), nested
//! structs contribute a nested error map and slice elements are keyed by their
//! index. `router.safeErrorsData` then flattens that tree into
//! `{"code","message"[,"params"]}` leaves, which is exactly the `data` object
//! of the `400` envelope returned by `PATCH /api/settings`.
//!
//! The rules, codes, messages and `params` below were captured from the Go
//! oracle (`PocketBase v0.42.3`) with live probes; see
//! `crates/ferrobase-api/src/settings_test.rs` for the response fixtures.
//!
//! Three of PocketBase's validators are govalidator predicates
//! (`is.URL`, `is.EmailFormat`, `is.Host`); their regular expressions are
//! reproduced verbatim from `asaskevich/govalidator@v0.0.0-20230301143203`
//! (the version the oracle pins) so that edge inputs agree.

use std::net::IpAddr;
use std::sync::LazyLock;

use std::collections::BTreeMap;

use regex::Regex;
use serde_json::{Map, Value};

use crate::settings::{
    BackupsConfig, BatchConfig, LogsConfig, MetaConfig, RateLimitRule, RateLimitsConfig, S3Config,
    Settings, SmtpConfig, VALIDATION_INVALID_CRON, sentenize,
};

/// Largest integer that survives a `JSON -> float64 -> JSON` round trip,
/// PocketBase's `maxSafeJSONInt` (`2^53 - 1`).
pub const MAX_SAFE_JSON_INT: i64 = 9_007_199_254_740_991;

/// `validation_required` (`validation.Required`).
pub const VALIDATION_REQUIRED: &str = "validation_required";
/// `validation_is_url` (`is.URL`).
pub const VALIDATION_IS_URL: &str = "validation_is_url";
/// `validation_is_email` (`is.EmailFormat`).
pub const VALIDATION_IS_EMAIL: &str = "validation_is_email";
/// `validation_is_host` (`is.Host`).
pub const VALIDATION_IS_HOST: &str = "validation_is_host";
/// `validation_is_hex_color` (`is.HexColor`).
pub const VALIDATION_IS_HEX_COLOR: &str = "validation_is_hex_color";
/// `validation_match_invalid` (`validation.Match`).
pub const VALIDATION_MATCH_INVALID: &str = "validation_match_invalid";
/// `validation_in_invalid` (`validation.In`).
pub const VALIDATION_IN_INVALID: &str = "validation_in_invalid";
/// `validation_invlaid_ip_or_subnet` (`validators.IPOrSubnet`).
///
/// The typo is PocketBase's (and therefore part of the wire contract).
pub const VALIDATION_INVALID_IP_OR_SUBNET: &str = "validation_invlaid_ip_or_subnet";
/// `validation_min_greater_equal_than_required` (`validation.Min`).
pub const VALIDATION_MIN: &str = "validation_min_greater_equal_than_required";
/// `validation_max_less_equal_than_required` (`validation.Max`).
pub const VALIDATION_MAX: &str = "validation_max_less_equal_than_required";
/// `validation_length_out_of_range` (`validation.Length` with `min != max`).
pub const VALIDATION_LENGTH_OUT_OF_RANGE: &str = "validation_length_out_of_range";
/// `validation_length_invalid` (`validation.Length` with `min == max`).
pub const VALIDATION_LENGTH_INVALID: &str = "validation_length_invalid";
/// `validation_conflicting_rate_limit_rule` (`checkUniqueRuleLabel`).
pub const VALIDATION_CONFLICTING_RATE_LIMIT_RULE: &str = "validation_conflicting_rate_limit_rule";

/// One invalid settings field, in PocketBase's `validation.Errors` shape.
///
/// `message` is the sentenized (public envelope) text; `raw_message` is the
/// unsentenized text Go stores as a log `details` leaf.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsValidationError {
    /// Nested field path, e.g. `["backups", "s3", "bucket"]` or
    /// `["rateLimits", "rules", "0", "label"]`.
    pub path: Vec<String>,
    /// PocketBase validation code (`"validation_invalid_cron"`).
    pub code: &'static str,
    /// Safe message, already sentenized (`"Cannot be blank."`).
    pub message: String,
    /// Raw Go message (`"cannot be blank"`), used verbatim in log details.
    pub raw_message: String,
    /// Rule parameters (`{"min":1,"max":255}`), when the rule carries any.
    pub params: Option<Map<String, Value>>,
}

impl SettingsValidationError {
    /// Builds one field error from Go's raw (unsentenized) message.
    #[must_use]
    pub fn new(
        path: Vec<String>,
        code: &'static str,
        raw_message: impl Into<String>,
        params: Option<Map<String, Value>>,
    ) -> Self {
        let raw_message = raw_message.into();
        Self {
            path,
            code,
            message: sentenize(&raw_message),
            raw_message,
            params,
        }
    }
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

/// Formats validation errors exactly like Go's `validation.Errors.Error()`.
///
/// PocketBase's CLI prints the error returned by `App.Save` verbatim (via
/// `log.Fatal`), and that error is ozzo-validation's map rendering: keys are
/// sorted, slice indexes become keys, nested maps are wrapped in parentheses
/// and every map level appends a trailing dot. For example
/// `superuser ips 999.999.999.999 notanip` prints:
///
/// ```text
/// superuserIPs: (0: invalid IP or CIDR subnet; 1: invalid IP or CIDR subnet.).
/// ```
///
/// Ferrobase stores the same tree as a flat list of leaf paths, so this helper
/// rebuilds the map to keep CLI output byte-compatible with Go.
#[must_use]
pub fn format_go_validation_errors(errors: &[SettingsValidationError]) -> String {
    let mut root = BTreeMap::new();
    for error in errors {
        let Some((first, rest)) = error.path.split_first() else {
            continue;
        };
        insert_go_error(&mut root, first, rest, &error.raw_message);
    }
    render_go_errors(&root)
}

/// One node of the rebuilt ozzo-validation error tree.
enum GoErrorNode {
    Leaf(String),
    Nested(BTreeMap<String, GoErrorNode>),
}

fn insert_go_error(
    tree: &mut BTreeMap<String, GoErrorNode>,
    key: &str,
    rest: &[String],
    raw_message: &str,
) {
    if rest.is_empty() {
        tree.insert(key.to_owned(), GoErrorNode::Leaf(raw_message.to_owned()));
        return;
    }

    let node = tree
        .entry(key.to_owned())
        .or_insert_with(|| GoErrorNode::Nested(BTreeMap::new()));
    if let GoErrorNode::Nested(children) = node {
        insert_go_error(children, &rest[0], &rest[1..], raw_message);
    }
}

fn render_go_errors(tree: &BTreeMap<String, GoErrorNode>) -> String {
    let mut rendered = String::new();
    for (index, (key, node)) in tree.iter().enumerate() {
        if index > 0 {
            rendered.push_str("; ");
        }
        rendered.push_str(key);
        rendered.push_str(": ");
        match node {
            GoErrorNode::Leaf(raw_message) => rendered.push_str(raw_message),
            GoErrorNode::Nested(children) => {
                rendered.push('(');
                rendered.push_str(&render_go_errors(children));
                rendered.push(')');
            }
        }
    }
    rendered.push('.');
    rendered
}

/// Converts `["a", "b"]` into the owned path used by [`SettingsValidationError`].
fn field_path(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

/// One `ozzo-validation` rule (only the subset `Settings.Validate` uses).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rule {
    Required,
    IsUrl,
    IsEmail,
    IsHost,
    IsHexColor,
    IsIpOrSubnet,
    MatchRateLimitLabel,
    InRateLimitAudience,
    InSmtpAuthMethod,
    Min(i64),
    Max(i64),
    /// `validation.Length(min, max)`; `min == max` uses a different code.
    Length {
        min: i64,
        max: i64,
    },
}

impl Rule {
    fn error(self, path: Vec<String>) -> SettingsValidationError {
        let (code, raw, params) = match self {
            Self::Required => (VALIDATION_REQUIRED, "cannot be blank".to_owned(), None),
            Self::IsUrl => (VALIDATION_IS_URL, "must be a valid URL".to_owned(), None),
            Self::IsEmail => (
                VALIDATION_IS_EMAIL,
                "must be a valid email address".to_owned(),
                None,
            ),
            Self::IsHost => (
                VALIDATION_IS_HOST,
                "must be a valid IP address or DNS name".to_owned(),
                None,
            ),
            Self::IsHexColor => (
                VALIDATION_IS_HEX_COLOR,
                "must be a valid hexadecimal color code".to_owned(),
                None,
            ),
            Self::IsIpOrSubnet => (
                VALIDATION_INVALID_IP_OR_SUBNET,
                "invalid IP or CIDR subnet".to_owned(),
                None,
            ),
            Self::MatchRateLimitLabel => (
                VALIDATION_MATCH_INVALID,
                "must be in a valid format".to_owned(),
                None,
            ),
            Self::InRateLimitAudience | Self::InSmtpAuthMethod => (
                VALIDATION_IN_INVALID,
                "must be a valid value".to_owned(),
                None,
            ),
            Self::Min(threshold) => (
                VALIDATION_MIN,
                format!("must be no less than {threshold}"),
                Some(number_param("threshold", threshold)),
            ),
            Self::Max(threshold) => (
                VALIDATION_MAX,
                format!("must be no greater than {threshold}"),
                Some(number_param("threshold", threshold)),
            ),
            Self::Length { min, max } if min == max => (
                VALIDATION_LENGTH_INVALID,
                format!("the length must be exactly {min}"),
                Some(length_params(min, max)),
            ),
            Self::Length { min, max } => (
                VALIDATION_LENGTH_OUT_OF_RANGE,
                format!("the length must be between {min} and {max}"),
                Some(length_params(min, max)),
            ),
        };
        SettingsValidationError::new(path, code, raw, params)
    }
}

fn number_param(name: &str, value: i64) -> Map<String, Value> {
    let mut params = Map::new();
    params.insert(name.to_owned(), Value::from(value));
    params
}

fn string_param(name: &str, value: &str) -> Map<String, Value> {
    let mut params = Map::new();
    params.insert(name.to_owned(), Value::from(value));
    params
}

fn length_params(min: i64, max: i64) -> Map<String, Value> {
    let mut params = Map::new();
    params.insert("min".to_owned(), Value::from(min));
    params.insert("max".to_owned(), Value::from(max));
    params
}

/// Evaluates one string rule against a non-empty value.
fn string_rule_fails(rule: Rule, value: &str) -> bool {
    match rule {
        Rule::Required => value.is_empty(),
        Rule::IsUrl => !value.is_empty() && !is_url(value),
        Rule::IsEmail => !value.is_empty() && !is_email(value),
        Rule::IsHost => !value.is_empty() && !is_host(value),
        Rule::IsHexColor => !value.is_empty() && !is_hex_color(value),
        Rule::IsIpOrSubnet => !value.is_empty() && !is_ip_or_subnet(value),
        Rule::MatchRateLimitLabel => !value.is_empty() && !RATE_LIMIT_LABEL_RE.is_match(value),
        Rule::InRateLimitAudience => !value.is_empty() && !matches!(value, "@guest" | "@auth"),
        Rule::InSmtpAuthMethod => !value.is_empty() && !matches!(value, "LOGIN" | "PLAIN"),
        Rule::Length { min, max } => {
            if value.is_empty() {
                false
            } else {
                // Go's `validation.Length` compares `reflect.Value.Len()`,
                // which is the byte length for strings.
                let length = value.len() as i64;
                length < min || (max > 0 && length > max)
            }
        }
        Rule::Min(_) | Rule::Max(_) => false,
    }
}

/// Applies string rules in order and returns the first failure.
///
/// `ozzo-validation` skips every rule except `Required` for empty values, so
/// e.g. a blank `accentColor` is valid even though it is shorter than 7 bytes.
fn check_string(path: Vec<String>, value: &str, rules: &[Rule]) -> Option<SettingsValidationError> {
    rules
        .iter()
        .copied()
        .find(|rule| string_rule_fails(*rule, value))
        .map(|rule| rule.error(path))
}

/// Applies integer rules in order and returns the first failure.
///
/// `ozzo-validation` considers `0` an empty value, which `Min`/`Max` skip but
/// `Required` rejects.
fn check_int(path: Vec<String>, value: i64, rules: &[Rule]) -> Option<SettingsValidationError> {
    rules
        .iter()
        .copied()
        .find(|rule| match rule {
            Rule::Required => value == 0,
            Rule::Min(minimum) => value != 0 && value < *minimum,
            Rule::Max(maximum) => value != 0 && value > *maximum,
            _ => false,
        })
        .map(|rule| rule.error(path))
}

fn push(errors: &mut Vec<SettingsValidationError>, error: Option<SettingsValidationError>) {
    if let Some(error) = error {
        errors.push(error);
    }
}

/// `validation.Each(validation.Required, validation.By(IPOrSubnet))`.
fn push_ip_list(errors: &mut Vec<SettingsValidationError>, prefix: &[&str], values: &[String]) {
    for (index, value) in values.iter().enumerate() {
        let index = index.to_string();
        let mut path = prefix.to_vec();
        path.push(&index);
        if value.is_empty() {
            errors.push(Rule::Required.error(field_path(&path)));
        } else if !is_ip_or_subnet(value) {
            errors.push(Rule::IsIpOrSubnet.error(field_path(&path)));
        }
    }
}

impl Settings {
    /// Validates the settings exactly like PocketBase's `Settings.PostValidate`.
    ///
    /// Go collects every field error (returning the whole map), so the failure
    /// value is a list. Ordering follows the Go `PostValidate` field order.
    pub fn validate(&self) -> std::result::Result<(), Vec<SettingsValidationError>> {
        let mut errors = Vec::new();

        push_ip_list(&mut errors, &["superuserIPs"], &self.superuser_ips);
        self.meta.collect_errors(&mut errors);
        self.logs.collect_errors(&mut errors);
        self.smtp.collect_errors(&mut errors);
        self.s3.collect_errors(&["s3"], &mut errors);
        self.backups.collect_errors(&mut errors);
        self.batch.collect_errors(&mut errors);
        self.rate_limits.collect_errors(&mut errors);

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

impl MetaConfig {
    fn collect_errors(&self, errors: &mut Vec<SettingsValidationError>) {
        push(
            errors,
            check_string(
                field_path(&["meta", "accentColor"]),
                &self.accent_color,
                &[Rule::Length { min: 7, max: 7 }, Rule::IsHexColor],
            ),
        );
        push(
            errors,
            check_string(
                field_path(&["meta", "appName"]),
                &self.app_name,
                &[Rule::Required, Rule::Length { min: 1, max: 255 }],
            ),
        );
        push(
            errors,
            check_string(
                field_path(&["meta", "appURL"]),
                &self.app_url,
                &[Rule::Required, Rule::IsUrl],
            ),
        );
        push(
            errors,
            check_string(
                field_path(&["meta", "senderName"]),
                &self.sender_name,
                &[Rule::Required, Rule::Length { min: 1, max: 255 }],
            ),
        );
        push(
            errors,
            check_string(
                field_path(&["meta", "senderAddress"]),
                &self.sender_address,
                &[Rule::IsEmail, Rule::Required],
            ),
        );
    }
}

impl LogsConfig {
    fn collect_errors(&self, errors: &mut Vec<SettingsValidationError>) {
        push(
            errors,
            check_int(
                field_path(&["logs", "maxDataSize"]),
                self.max_data_size,
                &[Rule::Min(0), Rule::Max(MAX_SAFE_JSON_INT)],
            ),
        );
        push(
            errors,
            check_int(
                field_path(&["logs", "maxDays"]),
                self.max_days,
                &[Rule::Min(0), Rule::Max(MAX_SAFE_JSON_INT)],
            ),
        );
        push(
            errors,
            check_int(
                field_path(&["logs", "minLevel"]),
                self.min_level,
                &[Rule::Max(MAX_SAFE_JSON_INT)],
            ),
        );
    }
}

impl SmtpConfig {
    fn collect_errors(&self, errors: &mut Vec<SettingsValidationError>) {
        let mut host_rules = Vec::new();
        let mut port_rules = Vec::new();
        if self.enabled {
            host_rules.push(Rule::Required);
            port_rules.push(Rule::Required);
        }
        host_rules.push(Rule::IsHost);
        port_rules.push(Rule::Min(0));

        push(
            errors,
            check_string(field_path(&["smtp", "host"]), &self.host, &host_rules),
        );
        push(
            errors,
            check_int(field_path(&["smtp", "port"]), self.port, &port_rules),
        );
        push(
            errors,
            check_string(
                field_path(&["smtp", "authMethod"]),
                &self.auth_method,
                &[Rule::InSmtpAuthMethod],
            ),
        );
        push(
            errors,
            check_string(
                field_path(&["smtp", "localName"]),
                &self.local_name,
                &[Rule::IsHost],
            ),
        );
    }
}

impl S3Config {
    /// Ports `S3Config.Validate`: a non-empty endpoint must be a URL and, when
    /// enabled, every connection field is required.
    fn collect_errors(&self, prefix: &[&str], errors: &mut Vec<SettingsValidationError>) {
        let with = |field: &str| {
            let mut path = prefix.to_vec();
            path.push(field);
            field_path(&path)
        };

        let mut endpoint_rules = vec![Rule::IsUrl];
        if self.enabled {
            endpoint_rules.push(Rule::Required);
        }
        push(
            errors,
            check_string(with("endpoint"), &self.endpoint, &endpoint_rules),
        );

        if self.enabled {
            for (field, value) in [
                ("bucket", &self.bucket),
                ("region", &self.region),
                ("accessKey", &self.access_key),
                ("secret", &self.secret),
            ] {
                push(errors, check_string(with(field), value, &[Rule::Required]));
            }
        }
    }
}

impl BackupsConfig {
    fn collect_errors(&self, errors: &mut Vec<SettingsValidationError>) {
        self.s3.collect_errors(&["backups", "s3"], errors);

        if let Err(error) = self.validate() {
            errors.push(SettingsValidationError::new(
                field_path(&["backups", "cron"]),
                VALIDATION_INVALID_CRON,
                error.message,
                None,
            ));
        }

        let mut rules = Vec::new();
        if !self.cron.is_empty() {
            rules.push(Rule::Required);
        }
        rules.push(Rule::Min(1));
        push(
            errors,
            check_int(
                field_path(&["backups", "cronMaxKeep"]),
                self.cron_max_keep,
                &rules,
            ),
        );
    }
}

impl BatchConfig {
    fn collect_errors(&self, errors: &mut Vec<SettingsValidationError>) {
        let mut required = Vec::new();
        if self.enabled {
            required.push(Rule::Required);
        }
        let mut max_requests_rules = required.clone();
        max_requests_rules.push(Rule::Min(0));
        let mut timeout_rules = required;
        timeout_rules.push(Rule::Min(0));

        push(
            errors,
            check_int(
                field_path(&["batch", "maxRequests"]),
                self.max_requests,
                &max_requests_rules,
            ),
        );
        push(
            errors,
            check_int(
                field_path(&["batch", "timeout"]),
                self.timeout,
                &timeout_rules,
            ),
        );
        push(
            errors,
            check_int(
                field_path(&["batch", "maxBodySize"]),
                self.max_body_size,
                &[Rule::Min(0)],
            ),
        );
    }
}

impl RateLimitRule {
    fn collect_errors(&self, index: usize, errors: &mut Vec<SettingsValidationError>) {
        let index = index.to_string();
        let path = |field: &str| field_path(&["rateLimits", "rules", &index, field]);

        push(
            errors,
            check_string(
                path("label"),
                &self.label,
                &[Rule::Required, Rule::MatchRateLimitLabel],
            ),
        );
        push(
            errors,
            check_int(
                path("maxRequests"),
                self.max_requests,
                &[Rule::Required, Rule::Min(1)],
            ),
        );
        push(
            errors,
            check_int(
                path("duration"),
                self.duration,
                &[Rule::Required, Rule::Min(1)],
            ),
        );
        push(
            errors,
            check_string(
                path("audience"),
                &self.audience,
                &[Rule::InRateLimitAudience],
            ),
        );
    }
}

impl RateLimitsConfig {
    fn collect_errors(&self, errors: &mut Vec<SettingsValidationError>) {
        if self.enabled && self.rules.is_empty() {
            errors.push(Rule::Required.error(field_path(&["rateLimits", "rules"])));
        } else if let Some((index, label)) = conflicting_rule(self) {
            errors.push(SettingsValidationError::new(
                field_path(&["rateLimits", "rules", &index.to_string(), "label"]),
                VALIDATION_CONFLICTING_RATE_LIMIT_RULE,
                format!(
                    "Rate limit rule configuration with label {label} already exists or conflicts with another rule."
                ),
                Some(string_param("label", &label)),
            ));
        } else {
            for (index, rule) in self.rules.iter().enumerate() {
                rule.collect_errors(index, errors);
            }
        }

        push_ip_list(errors, &["rateLimits", "excludedIPs"], &self.excluded_ips);
    }
}

/// `checkUniqueRuleLabel`: the first rule whose `label@@audience` key is a
/// prefix of (or shares a prefix with) an earlier rule conflicts.
fn conflicting_rule(config: &RateLimitsConfig) -> Option<(usize, String)> {
    let mut existing: Vec<String> = Vec::with_capacity(config.rules.len());
    for (index, rule) in config.rules.iter().enumerate() {
        let key = format!("{}@@{}", rule.label, rule.audience);
        let conflict = existing
            .iter()
            .any(|seen| seen.starts_with(&key) || key.starts_with(seen));
        if conflict {
            return Some((index, rule.label.clone()));
        }
        existing.push(key);
    }
    None
}

/// `validators.IPOrSubnet`: an individual IPv4/IPv6 address or a CIDR subnet.
#[must_use]
pub fn is_ip_or_subnet(value: &str) -> bool {
    if let Some((address, bits)) = value.split_once('/') {
        let (Ok(address), Ok(bits)) = (address.parse::<IpAddr>(), bits.parse::<u8>()) else {
            return false;
        };
        let max_bits = if address.is_ipv4() { 32 } else { 128 };
        return bits <= max_bits;
    }
    value.parse::<IpAddr>().is_ok()
}

/// govalidator's `IsEmail` (`rxEmail`).
#[must_use]
pub fn is_email(value: &str) -> bool {
    EMAIL_RE.is_match(value)
}

/// govalidator's `IsHexcolor` (`rxHexcolor`).
#[must_use]
pub fn is_hex_color(value: &str) -> bool {
    HEX_COLOR_RE.is_match(value)
}

/// govalidator's `IsHost`: `IsIP(str) || IsDNSName(str)`.
#[must_use]
pub fn is_host(value: &str) -> bool {
    value.parse::<IpAddr>().is_ok() || is_dns_name(value)
}

/// govalidator's `IsDNSName` (`rxDNSName`).
#[must_use]
pub fn is_dns_name(value: &str) -> bool {
    if value.is_empty() || value.replace('.', "").len() > 255 {
        return false;
    }
    value.parse::<IpAddr>().is_err() && DNS_NAME_RE.is_match(value)
}

/// govalidator's `IsURL` (`rxURL` plus the `url.Parse` host checks).
#[must_use]
pub fn is_url(value: &str) -> bool {
    // Go mixes `utf8.RuneCountInString` (>= max) with `len` (<= min).
    if value.is_empty()
        || value.chars().count() >= 2083
        || value.len() <= 3
        || value.starts_with('.')
    {
        return false;
    }

    // URLs without a scheme but with a port are parsed with a fake scheme.
    let with_scheme;
    let parse_target = if value.contains(':') && !value.contains("://") {
        with_scheme = format!("http://{value}");
        with_scheme.as_str()
    } else {
        value
    };

    let Some((host, path)) = split_url(parse_target) else {
        return false;
    };
    if host.starts_with('.') {
        return false;
    }
    if host.is_empty() && !path.is_empty() && !path.contains('.') {
        return false;
    }

    URL_RE.is_match(value)
}

/// Approximates `net/url.Parse` enough for govalidator's host/path checks.
///
/// Returns the authority (userinfo stripped, port kept, like `url.URL.Host`)
/// and the remaining path.
fn split_url(value: &str) -> Option<(String, String)> {
    if value.chars().any(char::is_control) || !has_valid_percent_escapes(value) {
        return None;
    }

    let rest = if let Some((_, rest)) = value.split_once("://") {
        rest
    } else if let Some(rest) = value.strip_prefix("//") {
        rest
    } else {
        // Relative reference: no authority, the whole value is the path.
        return Some((String::new(), value.to_owned()));
    };

    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let host = authority.rsplit('@').next().unwrap_or_default();
    Some((host.to_owned(), path.to_owned()))
}

/// Go's `url.Parse` rejects `%` sequences that are not two hex digits.
fn has_valid_percent_escapes(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len()
                || !bytes[index + 1].is_ascii_hexdigit()
                || !bytes[index + 2].is_ascii_hexdigit()
            {
                return false;
            }
            index += 3;
            continue;
        }
        index += 1;
    }
    true
}

// ---------------------------------------------------------------------------
// govalidator patterns (verbatim from
// `asaskevich/govalidator@v0.0.0-20230301143203-a9d515a09cc2/patterns.go`).
// ---------------------------------------------------------------------------

static EMAIL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(EMAIL_PATTERN).expect("govalidator email pattern must compile"));

static URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(URL_PATTERN).expect("govalidator URL pattern must compile"));

static DNS_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(DNS_NAME_PATTERN).expect("govalidator DNS name pattern must compile")
});

static HEX_COLOR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(HEX_COLOR_PATTERN).expect("govalidator hex color pattern must compile")
});

/// `core/settings_model.go`: `rateLimitRuleLabelRegex`.
static RATE_LIMIT_LABEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^([0-9A-Za-z_]+ /[0-9A-Za-z_/-]*|/[0-9A-Za-z_/-]*|^[0-9A-Za-z_]+:[0-9A-Za-z_]+|\*:[0-9A-Za-z_]+|[0-9A-Za-z_]+)$",
    )
    .expect("rate limit label pattern must compile")
});

const EMAIL_PATTERN: &str = r#"^(((([a-zA-Z]|\d|[!#\$%&'\*\+\-\/=\?\^_`{\|}~]|[\x{00A0}-\x{D7FF}\x{F900}-\x{FDCF}\x{FDF0}-\x{FFEF}])+(\.([a-zA-Z]|\d|[!#\$%&'\*\+\-\/=\?\^_`{\|}~]|[\x{00A0}-\x{D7FF}\x{F900}-\x{FDCF}\x{FDF0}-\x{FFEF}])+)*)|((\x22)((((\x20|\x09)*(\x0d\x0a))?(\x20|\x09)+)?(([\x01-\x08\x0b\x0c\x0e-\x1f\x7f]|\x21|[\x23-\x5b]|[\x5d-\x7e]|[\x{00A0}-\x{D7FF}\x{F900}-\x{FDCF}\x{FDF0}-\x{FFEF}])|(\([\x01-\x09\x0b\x0c\x0d-\x7f]|[\x{00A0}-\x{D7FF}\x{F900}-\x{FDCF}\x{FDF0}-\x{FFEF}]))))*(((\x20|\x09)*(\x0d\x0a))?(\x20|\x09)+)?(\x22)))@((([a-zA-Z]|\d|[\x{00A0}-\x{D7FF}\x{F900}-\x{FDCF}\x{FDF0}-\x{FFEF}])|(([a-zA-Z]|\d|[\x{00A0}-\x{D7FF}\x{F900}-\x{FDCF}\x{FDF0}-\x{FFEF}])([a-zA-Z]|\d|-|\.|_|~|[\x{00A0}-\x{D7FF}\x{F900}-\x{FDCF}\x{FDF0}-\x{FFEF}])*([a-zA-Z]|\d|[\x{00A0}-\x{D7FF}\x{F900}-\x{FDCF}\x{FDF0}-\x{FFEF}])))\.)+(([a-zA-Z]|[\x{00A0}-\x{D7FF}\x{F900}-\x{FDCF}\x{FDF0}-\x{FFEF}])|(([a-zA-Z]|[\x{00A0}-\x{D7FF}\x{F900}-\x{FDCF}\x{FDF0}-\x{FFEF}])([a-zA-Z]|\d|-|_|~|[\x{00A0}-\x{D7FF}\x{F900}-\x{FDCF}\x{FDF0}-\x{FFEF}])*([a-zA-Z]|[\x{00A0}-\x{D7FF}\x{F900}-\x{FDCF}\x{FDF0}-\x{FFEF}])))\.?$"#;
const URL_PATTERN: &str = r#"^((ftp|tcp|udp|wss?|https?):\/\/)?(\S+(:\S*)?@)?((([1-9]\d?|1\d\d|2[01]\d|22[0-3]|24\d|25[0-5])(\.(\d{1,2}|1\d\d|2[0-4]\d|25[0-5])){2}(?:\.([0-9]\d?|1\d\d|2[0-4]\d|25[0-5]))|(\[(([0-9a-fA-F]{1,4}:){7,7}[0-9a-fA-F]{1,4}|([0-9a-fA-F]{1,4}:){1,7}:|([0-9a-fA-F]{1,4}:){1,6}:[0-9a-fA-F]{1,4}|([0-9a-fA-F]{1,4}:){1,5}(:[0-9a-fA-F]{1,4}){1,2}|([0-9a-fA-F]{1,4}:){1,4}(:[0-9a-fA-F]{1,4}){1,3}|([0-9a-fA-F]{1,4}:){1,3}(:[0-9a-fA-F]{1,4}){1,4}|([0-9a-fA-F]{1,4}:){1,2}(:[0-9a-fA-F]{1,4}){1,5}|[0-9a-fA-F]{1,4}:((:[0-9a-fA-F]{1,4}){1,6})|:((:[0-9a-fA-F]{1,4}){1,7}|:)|fe80:(:[0-9a-fA-F]{0,4}){0,4}%[0-9a-zA-Z]{1,}|::(ffff(:0{1,4}){0,1}:){0,1}((25[0-5]|(2[0-4]|1{0,1}[0-9]){0,1}[0-9])\.){3,3}(25[0-5]|(2[0-4]|1{0,1}[0-9]){0,1}[0-9])|([0-9a-fA-F]{1,4}:){1,4}:((25[0-5]|(2[0-4]|1{0,1}[0-9]){0,1}[0-9])\.){3,3}(25[0-5]|(2[0-4]|1{0,1}[0-9]){0,1}[0-9]))\])|(([a-zA-Z0-9]([a-zA-Z0-9-_]+)?[a-zA-Z0-9]([-\.][a-zA-Z0-9]+)*)|(((www\.)|([a-zA-Z0-9]+([-_\.]?[a-zA-Z0-9])*[a-zA-Z0-9]\.[a-zA-Z0-9]+))?))?(([a-zA-Z\x{00a1}-\x{ffff}0-9]+-?-?)*[a-zA-Z\x{00a1}-\x{ffff}0-9]+)(?:\.([a-zA-Z\x{00a1}-\x{ffff}]{1,}))?))\.?(:(\d{1,5}))?((\/|\?|#)[^\s]*)?$"#;
const DNS_NAME_PATTERN: &str =
    r#"^([a-zA-Z0-9_]{1}[a-zA-Z0-9_-]{0,62}){1}(\.[a-zA-Z0-9_]{1}[a-zA-Z0-9_-]{0,62})*[\._]?$"#;
const HEX_COLOR_PATTERN: &str = r#"^#?([0-9a-fA-F]{3}|[0-9a-fA-F]{6})$"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn error(path: &[&str], raw: &str) -> SettingsValidationError {
        SettingsValidationError::new(
            path.iter().map(|part| (*part).to_owned()).collect(),
            VALIDATION_INVALID_IP_OR_SUBNET,
            raw,
            None,
        )
    }

    #[test]
    fn go_error_format_renders_slice_indexes_like_ozzo() {
        // Exact output observed from the Go oracle:
        // `superuser ips 999.999.999.999 notanip`.
        let errors = [
            error(&["superuserIPs", "0"], "invalid IP or CIDR subnet"),
            error(&["superuserIPs", "1"], "invalid IP or CIDR subnet"),
        ];
        assert_eq!(
            format_go_validation_errors(&errors),
            "superuserIPs: (0: invalid IP or CIDR subnet; 1: invalid IP or CIDR subnet.)."
        );
    }

    #[test]
    fn go_error_format_renders_nested_structs_and_sorts_keys() {
        let errors = [
            error(&["backups", "s3", "bucket"], "cannot be blank"),
            error(&["meta", "appName"], "cannot be blank"),
        ];
        // Go sorts map keys and appends a dot at every nested level.
        assert_eq!(
            format_go_validation_errors(&errors),
            "backups: (s3: (bucket: cannot be blank.).); meta: (appName: cannot be blank.)."
        );
    }

    #[test]
    fn go_error_format_matches_the_real_settings_validation() {
        let settings = Settings {
            meta: MetaConfig {
                app_name: "Acme".to_owned(),
                ..Default::default()
            },
            superuser_ips: vec!["999.999.999.999".to_owned(), "notanip".to_owned()],
            ..Default::default()
        };
        let errors = settings.validate().expect_err("invalid IPs");
        assert_eq!(
            format_go_validation_errors(&errors),
            "superuserIPs: (0: invalid IP or CIDR subnet; 1: invalid IP or CIDR subnet.)."
        );
    }
}
