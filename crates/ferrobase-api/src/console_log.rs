//! PocketBase-compatible console log printer.
//!
//! PocketBase renders every accepted log through `core/log_printer.go`
//! (`printLog`). This module is the Rust equivalent: one pure formatting
//! function plus a small process-wide switch that the CLI configures at
//! startup. Handlers never build format strings themselves; they hand a
//! [`LogEntry`] to [`print_request_entry`].
//!
//! # Format (captured from PocketBase v0.42.3)
//!
//! ```text
//! INFO Server started
//! └─ map[address:127.0.0.1:8090]
//! WARN failed to bind
//! └─ map[address:127.0.0.1:8090 error:address already in use]
//! ERROR GET /api/collections/missing/records
//! └─ The requested resource wasn't found.
//!    └─ map[code:404 message:The requested resource wasn't found.]
//! ```
//!
//! - The level label is one of `DEBUG `, `INFO `, `WARN `, `ERROR ` (with a
//!   trailing space), exactly like `printLog`. Unknown (custom slog) levels use
//!   `[<level>] ` like PocketBase's default branch.
//! - The message follows on the same line. There is no timestamp and no
//!   `target` — PocketBase's printer has neither.
//! - A non-request entry with data appends one line: `└─ <Go %v of the data
//!   map>` (attributes sorted by key).
//! - A request entry (`data.type == "request"`) appends the `error`/`details`
//!   tree instead and never prints the remaining request data. This mirrors
//!   PocketBase byte for byte: `url`, `method`, `status`, `execTime`, `userIP`
//!   and friends are only persisted in `_logs`, not printed on the console.
//!   `details` is indented by three spaces under `error`, or starts at column
//!   zero when there is no `error`.
//!
//! Values are rendered like Go's `%v` (`map[a:b c:d]`, `[1 true <nil>]`, raw
//! strings without quotes, `1e+06` for float64 one million) so log-scraping
//! rules written against PocketBase keep working.
//!
//! # Colors and TTY behavior
//!
//! PocketBase uses `fatih/color`, which emits ANSI escapes only when the
//! writer is a TTY (`NO_COLOR`/`CLICOLOR_FORCE`/`TERM=dumb` respected). The
//! [`ConsoleStyle::auto`] default applies the same rule to **stderr**: colors
//! are disabled when stderr is not a terminal (pipes, files, CI, the test
//! harness), when `NO_COLOR` is set, or when `TERM=dumb`; `CLICOLOR_FORCE`
//! (non-empty, not `0`) forces them on.
//!
//! Colors (fatih/color attributes from `printLog`):
//!
//! | level  | prefix            | message   | details/map |
//! |--------|-------------------|-----------|-------------|
//! | DEBUG  | bold bright black | white     | bright black|
//! | INFO   | bold white        | white     | bright black|
//! | WARN   | bold yellow       | yellow    | bright black|
//! | ERROR  | bold red          | red       | bright red  |
//! | custom | bold cyan         | cyan      | —           |
//!
//! # stderr, not stdout
//!
//! PocketBase's `printLog` uses `fmt.Print` (stdout). Ferrobase deliberately
//! writes console diagnostics to **stderr** so command results (`superuser otp`
//! id/pass, settings trees) stay clean on stdout; this is the only observable
//! difference from the Go printer.
//!
//! # Structured/JSON output
//!
//! [`format_json`] renders the same level/message/data as one JSON object per
//! line for log shippers (`FERROBASE_LOG_FORMAT=json` in the CLI). The console
//! printer is only the *console* layer: `_logs` rows and their `data` payload
//! are unaffected.

use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicU8, Ordering};

use chrono::{SecondsFormat, Utc};
use ferrobase_jobs::logs::{LogEntry, LogLevel};
use serde_json::{Map, Value, json};

/// Rendering used for console diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LogFormat {
    /// PocketBase's colored `INFO `/`└─` printer (the default).
    #[default]
    Console,
    /// Newline-delimited JSON, one object per log record.
    Json,
}

impl LogFormat {
    /// Parses `FERROBASE_LOG_FORMAT` values (`console`, `text`, `pretty`,
    /// `json`); anything else returns `None` so the caller can keep the
    /// default.
    #[must_use]
    pub fn from_env_value(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "console" | "text" | "pretty" => Some(Self::Console),
            "json" => Some(Self::Json),
            _ => None,
        }
    }

    /// The environment variable that selects the format.
    pub const ENV_VAR: &'static str = "FERROBASE_LOG_FORMAT";

    /// The configured format (defaults to [`Self::Console`]).
    #[must_use]
    pub fn from_env() -> Self {
        std::env::var(Self::ENV_VAR)
            .ok()
            .and_then(|value| Self::from_env_value(&value))
            .unwrap_or_default()
    }
}

/// Whether ANSI colors are emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConsoleStyle {
    /// Emit ANSI SGR escapes.
    pub color: bool,
}

impl ConsoleStyle {
    /// Plain text (used by tests, pipes and redirected output).
    pub const PLAIN: Self = Self { color: false };
    /// Always-colored output (used when a caller knows it is a terminal).
    pub const COLOR: Self = Self { color: true };

    /// Detects the style PocketBase would use for stderr: color on a TTY,
    /// respecting `NO_COLOR`, `CLICOLOR_FORCE` and `TERM=dumb`.
    #[must_use]
    pub fn auto() -> Self {
        Self {
            color: stderr_supports_color(),
        }
    }

    /// Wraps `text` in the given SGR `codes` (`"1;37"`) when colors are on.
    #[must_use]
    fn paint(self, codes: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{codes}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    }
}

/// `fatih/color`'s no-color decision, applied to stderr.
fn stderr_supports_color() -> bool {
    // `NO_COLOR` wins over everything, like fatih/color's `NoColor` default.
    if std::env::var_os("NO_COLOR").is_some() {
        return false;
    }
    // Explicit force (fatih/color honors CLICOLOR_FORCE=1).
    if std::env::var("CLICOLOR_FORCE")
        .map(|value| !value.is_empty() && value != "0")
        .unwrap_or(false)
    {
        return true;
    }
    if std::env::var("TERM")
        .map(|term| term == "dumb")
        .unwrap_or(false)
    {
        return false;
    }
    io::stderr().is_terminal()
}

/// Renders one log entry in PocketBase's console format.
#[must_use]
pub fn format_entry(entry: &LogEntry, style: ConsoleStyle) -> String {
    format_log(entry.level, &entry.message, &entry.data, style)
}

/// Renders `level`/`message`/`data` in PocketBase's console format.
///
/// The returned string always ends with `\n`, matching `printLog`'s final
/// `fmt.Print`.
#[must_use]
pub fn format_log(
    level: i32,
    message: &str,
    data: &Map<String, Value>,
    style: ConsoleStyle,
) -> String {
    let mut out = String::new();

    // Level prefix + message colors, straight from `printLog`.
    let (label, prefix_codes, message_codes) = match LogLevel::from_i32(level) {
        Some(LogLevel::Debug) => ("DEBUG ".to_owned(), "1;90", "37"),
        Some(LogLevel::Info) => ("INFO ".to_owned(), "1;37", "37"),
        Some(LogLevel::Warn) => ("WARN ".to_owned(), "1;33", "33"),
        Some(LogLevel::Error) => ("ERROR ".to_owned(), "1;31", "31"),
        // Go's `default:` branch prints `[<slog.Level>] ` in bold cyan.
        None => (format!("[{level}] "), "1;36", "36"),
    };
    out.push_str(&style.paint(prefix_codes, &label));
    out.push_str(&style.paint(message_codes, message));
    out.push('\n');

    if data.get("type").and_then(Value::as_str) == Some("request") {
        // `printLog` prints only `error` and `details` for request logs; a
        // missing or JSON-null attribute is skipped (Go's `v != nil` check).
        let mut padding = 0usize;
        for key in ["error", "details"] {
            let Some(value) = data.get(key) else { continue };
            if value.is_null() {
                continue;
            }
            out.push_str(&style.paint(
                "91",
                &format!("{}└─ {}", " ".repeat(padding), format_value(value)),
            ));
            out.push('\n');
            padding += 3;
        }
    } else if !data.is_empty() {
        out.push_str(&style.paint("90", &format!("└─ {}", format_map(data))));
        out.push('\n');
    }

    out
}

/// Renders Go's `%v` for one JSON value (the format `printLog` uses).
#[must_use]
pub fn format_value(value: &Value) -> String {
    match value {
        Value::Null => "<nil>".to_owned(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => format_number(value),
        // Go's `%v` prints strings without quotes, including inside maps.
        Value::String(value) => value.clone(),
        Value::Array(values) => {
            let rendered: Vec<String> = values.iter().map(format_value).collect();
            format!("[{}]", rendered.join(" "))
        }
        Value::Object(map) => format_map(map),
    }
}

/// Renders Go's `%v` for a map: `map[key:value ...]` with sorted keys.
fn format_map(map: &Map<String, Value>) -> String {
    let mut keys: Vec<&String> = map.keys().collect();
    keys.sort();

    let mut out = String::from("map[");
    for (index, key) in keys.into_iter().enumerate() {
        if index > 0 {
            out.push(' ');
        }
        out.push_str(key);
        out.push(':');
        out.push_str(&format_value(&map[key]));
    }
    out.push(']');
    out
}

/// Renders a JSON number the way Go's `%v`/`%g` does.
///
/// Integers print as integers; floats use the shortest round-trip digits and
/// switch to exponent notation for exponents `>= 6` or `< -4` (`1e+06`,
/// `1e-07`), matching `fmt.Sprint(float64)`.
fn format_number(number: &serde_json::Number) -> String {
    if let Some(value) = number.as_i64() {
        return value.to_string();
    }
    if let Some(value) = number.as_u64() {
        return value.to_string();
    }
    number
        .as_f64()
        .map_or_else(|| number.to_string(), format_float)
}

/// Formats a finite float like Go's `%v`.
fn format_float(value: f64) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }
    if !value.is_finite() {
        return if value.is_nan() {
            "NaN".to_owned()
        } else if value.is_sign_negative() {
            "-Inf".to_owned()
        } else {
            "+Inf".to_owned()
        };
    }

    // Rust's LowerExp already emits the shortest round-trip mantissa
    // (`1.2345e-5`), which is the same digit string Go's %g picks.
    let scientific = format!("{value:e}");
    let (mantissa, exponent) = scientific
        .split_once('e')
        .map(|(mantissa, exponent)| (mantissa, exponent.parse::<i32>().unwrap_or_default()))
        .unwrap_or((scientific.as_str(), 0));

    if (-4..6).contains(&exponent) {
        // Shortest decimal (Rust's Display): 1200 -> "1200", 2.0 -> "2".
        return format!("{value}");
    }

    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{mantissa}e{sign}{:02}", exponent.abs())
}

/// Renders `level`/`message`/`data` as one newline-terminated JSON object.
///
/// Shape: `{"time","level","target","message","data"}`. `level` is the slog
/// name (`debug`/`info`/`warn`/`error`, or the numeric value for custom
/// levels); `data` is the same structured payload the console tree uses.
#[must_use]
pub fn format_json(level: i32, message: &str, data: &Map<String, Value>, target: &str) -> String {
    let level = LogLevel::from_i32(level)
        .map_or_else(|| Value::from(level), |level| Value::from(level.name()));
    let mut line = json!({
        "time": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        "level": level,
        "target": target,
        "message": message,
        "data": data,
    })
    .to_string();
    line.push('\n');
    line
}

// ---- process-wide console configuration (set once by the CLI) -------------

const COLOR_BIT: u8 = 0b0001;
const JSON_BIT: u8 = 0b0010;
const REQUEST_BIT: u8 = 0b0100;

/// Bitfield holding the console format, style and whether request activity
/// logs are printed. The default (`0`) is plain console formatting and no
/// request console output, so embedding the API never writes to a host's
/// stderr unless it explicitly configures the console layer.
static CONFIG: AtomicU8 = AtomicU8::new(0);

/// Configures the process-wide console layer.
///
/// Called once by the CLI after parsing `--dev`/`FERROBASE_LOG_FORMAT`.
/// Libraries embedding the API may leave it untouched.
pub fn configure(format: LogFormat, style: ConsoleStyle, request_console: bool) {
    let mut bits = 0;
    if style.color {
        bits |= COLOR_BIT;
    }
    if format == LogFormat::Json {
        bits |= JSON_BIT;
    }
    if request_console {
        bits |= REQUEST_BIT;
    }
    CONFIG.store(bits, Ordering::Relaxed);
}

/// Whether accepted request activity logs should be printed to stderr.
#[must_use]
pub fn request_console_enabled() -> bool {
    CONFIG.load(Ordering::Relaxed) & REQUEST_BIT != 0
}

/// The configured console format.
#[must_use]
pub fn configured_format() -> LogFormat {
    if CONFIG.load(Ordering::Relaxed) & JSON_BIT != 0 {
        LogFormat::Json
    } else {
        LogFormat::Console
    }
}

/// The configured console style.
#[must_use]
pub fn configured_style() -> ConsoleStyle {
    ConsoleStyle {
        color: CONFIG.load(Ordering::Relaxed) & COLOR_BIT != 0,
    }
}

/// Prints one accepted request log to stderr in the configured format.
///
/// This is the *console* layer only: callers persist the entry to `_logs`
/// independently, and neither the row nor its `data` payload is changed here.
/// A no-op unless [`configure`] enabled request console output.
pub fn print_request_entry(entry: &LogEntry) {
    if !request_console_enabled() {
        return;
    }

    let line = match configured_format() {
        LogFormat::Console => format_entry(entry, configured_style()),
        LogFormat::Json => format_json(
            entry.level,
            &entry.message,
            &entry.data,
            "ferrobase::request",
        ),
    };

    let mut stderr = io::stderr().lock();
    let _ = stderr.write_all(line.as_bytes());
    let _ = stderr.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(entries: &[(&str, Value)]) -> Map<String, Value> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect()
    }

    // ---- console snapshots -------------------------------------------------

    /// One info line: level label + message, no tree when there is no data.
    #[test]
    fn info_snapshot_matches_pocketbase() {
        let empty = Map::new();
        assert_eq!(
            format_log(
                LogLevel::Info.as_i32(),
                "Server started",
                &empty,
                ConsoleStyle::PLAIN
            ),
            "INFO Server started\n"
        );
    }

    /// One warning with data: the remaining data map gets a `└─` line.
    #[test]
    fn warn_snapshot_prints_data_map() {
        let data = map(&[("address", json!("127.0.0.1:8090"))]);
        assert_eq!(
            format_log(
                LogLevel::Warn.as_i32(),
                "failed to bind",
                &data,
                ConsoleStyle::PLAIN
            ),
            "WARN failed to bind\n└─ map[address:127.0.0.1:8090]\n"
        );
    }

    /// One error with Go-`%v`-rendered values (sorted keys, nested map).
    #[test]
    fn error_snapshot_renders_go_values() {
        let data = map(&[
            ("attempt", json!(2)),
            ("lastError", json!({"code": "timeout", "retryable": true})),
        ]);
        assert_eq!(
            format_log(
                LogLevel::Error.as_i32(),
                "backup failed",
                &data,
                ConsoleStyle::PLAIN
            ),
            "ERROR backup failed\n└─ map[attempt:2 lastError:map[code:timeout retryable:true]]\n"
        );
    }

    /// One request log with `error` + `details`: only the detail tree, never
    /// the remaining request data (`url`, `status`, ...).
    #[test]
    fn request_error_snapshot_matches_pocketbase_tree() {
        let data = map(&[
            ("type", json!("request")),
            ("method", json!("GET")),
            ("url", json!("/api/collections/missing/records")),
            ("status", json!(404)),
            ("error", json!("The requested resource wasn't found.")),
            (
                "details",
                json!({"email": {"code": "validation_invalid_email", "message": "Invalid email."}}),
            ),
        ]);
        assert_eq!(
            format_log(
                LogLevel::Error.as_i32(),
                "GET /api/collections/missing/records",
                &data,
                ConsoleStyle::PLAIN
            ),
            concat!(
                "ERROR GET /api/collections/missing/records\n",
                "└─ The requested resource wasn't found.\n",
                "   └─ map[email:map[code:validation_invalid_email ",
                "message:Invalid email.]]\n",
            )
        );
    }

    /// A successful request log prints just the header line (PB parity).
    #[test]
    fn request_success_snapshot_prints_no_tree() {
        let data = map(&[
            ("type", json!("request")),
            ("url", json!("/api/health")),
            ("status", json!(200)),
        ]);
        assert_eq!(
            format_log(
                LogLevel::Info.as_i32(),
                "GET /api/health",
                &data,
                ConsoleStyle::PLAIN
            ),
            "INFO GET /api/health\n"
        );
    }

    /// `details` without `error` starts at column zero (PB's padding rule).
    #[test]
    fn request_details_without_error_is_unindented() {
        let data = map(&[("type", json!("request")), ("details", json!({"a": "b"}))]);
        assert_eq!(
            format_log(
                LogLevel::Error.as_i32(),
                "GET /x",
                &data,
                ConsoleStyle::PLAIN
            ),
            "ERROR GET /x\n└─ map[a:b]\n"
        );
    }

    /// Colors match `printLog`'s fatih/color attributes.
    #[test]
    fn colored_snapshot_matches_pocketbase_attributes() {
        let empty = Map::new();
        assert_eq!(
            format_log(LogLevel::Info.as_i32(), "up", &empty, ConsoleStyle::COLOR),
            "\x1b[1;37mINFO \x1b[0m\x1b[37mup\x1b[0m\n"
        );
        assert_eq!(
            format_log(LogLevel::Warn.as_i32(), "slow", &empty, ConsoleStyle::COLOR),
            "\x1b[1;33mWARN \x1b[0m\x1b[33mslow\x1b[0m\n"
        );
        assert_eq!(
            format_log(
                LogLevel::Error.as_i32(),
                "down",
                &map(&[("type", json!("request")), ("error", json!("boom"))]),
                ConsoleStyle::COLOR
            ),
            "\x1b[1;31mERROR \x1b[0m\x1b[31mdown\x1b[0m\n\x1b[91m└─ boom\x1b[0m\n"
        );
        // Custom slog levels use the cyan `[<level>] ` branch.
        assert_eq!(
            format_log(2, "custom", &empty, ConsoleStyle::COLOR),
            "\x1b[1;36m[2] \x1b[0m\x1b[36mcustom\x1b[0m\n"
        );
    }

    // ---- Go `%v` value rendering ------------------------------------------

    #[test]
    fn go_value_formatting_matches_fmt_sprint() {
        assert_eq!(format_value(&json!("raw string")), "raw string");
        assert_eq!(format_value(&json!(true)), "true");
        assert_eq!(format_value(&Value::Null), "<nil>");
        assert_eq!(format_value(&json!([1, true, null])), "[1 true <nil>]");
        assert_eq!(
            format_value(&json!({"b": 1, "a": "x", "c": [1]})),
            "map[a:x b:1 c:[1]]"
        );
        // Floats: Go's %v uses exponent notation for exp >= 6 or < -4.
        assert_eq!(format_value(&json!(1200.0)), "1200");
        assert_eq!(format_value(&json!(0.35)), "0.35");
        assert_eq!(format_value(&json!(1_000_000.0)), "1e+06");
        assert_eq!(format_value(&json!(1.2345e-5)), "1.2345e-05");
        assert_eq!(format_value(&json!(1.0e21)), "1e+21");
    }

    // ---- JSON / config -----------------------------------------------------

    #[test]
    fn json_line_carries_level_message_and_data() {
        let data = map(&[("type", json!("request")), ("status", json!(200))]);
        let line = format_json(
            LogLevel::Info.as_i32(),
            "GET /api/health",
            &data,
            "ferrobase::request",
        );
        assert!(line.ends_with('\n'));
        let value: Value = serde_json::from_str(line.trim_end()).expect("json line");
        assert_eq!(value["level"], "info");
        assert_eq!(value["target"], "ferrobase::request");
        assert_eq!(value["message"], "GET /api/health");
        assert_eq!(value["data"]["status"], 200);
        assert!(value["time"].as_str().unwrap().ends_with('Z'));
    }

    #[test]
    fn format_env_values_are_parsed() {
        assert_eq!(LogFormat::from_env_value("json"), Some(LogFormat::Json));
        assert_eq!(LogFormat::from_env_value(" JSON "), Some(LogFormat::Json));
        assert_eq!(
            LogFormat::from_env_value("console"),
            Some(LogFormat::Console)
        );
        assert_eq!(LogFormat::from_env_value("yaml"), None);
    }

    /// The CLI configures the shared switch; the default is "off" so a host
    /// embedding the API is never written to unexpectedly.
    #[test]
    fn console_configuration_round_trips() {
        let previous = (
            configured_format(),
            configured_style(),
            request_console_enabled(),
        );

        configure(LogFormat::Json, ConsoleStyle::COLOR, true);
        assert_eq!(configured_format(), LogFormat::Json);
        assert_eq!(configured_style(), ConsoleStyle::COLOR);
        assert!(request_console_enabled());

        configure(LogFormat::Console, ConsoleStyle::PLAIN, false);
        assert_eq!(configured_format(), LogFormat::Console);
        assert_eq!(configured_style(), ConsoleStyle::PLAIN);
        assert!(!request_console_enabled());

        // Restore whatever another test/CLI run left behind.
        configure(previous.0, previous.1, previous.2);
    }
}
