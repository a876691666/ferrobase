//! CLI logging setup: PocketBase-style console output plus optional JSON.
//!
//! PocketBase builds one `slog` logger (`core/base.go:initLogger`) whose
//! handler both persists to `auxiliary.db` and, in dev mode, prints through
//! `core/log_printer.go`. Ferrobase splits that in two:
//!
//! - [`ferrobase_api::request_log`] owns request activity persistence and
//!   hands accepted entries to [`ferrobase_api::console_log`] for the console;
//! - this module installs the `tracing` subscriber used by every other
//!   diagnostic (`serve` banner, shutdown, warnings, `--hooksDir` notes, ...)
//!   and renders it with the same [`PbFormat`] printer.
//!
//! Level policy is unchanged from the pre-T14 CLI:
//!
//! - default filter: `debug` with `--dev`, `warn` otherwise;
//! - `RUST_LOG` overrides the default filter (structured fields are preserved
//!   either way);
//! - all diagnostics go to **stderr** so stdout only carries command results.
//!
//! `FERROBASE_LOG_FORMAT=json` switches both the `tracing` layer and the
//! request-activity console layer to newline-delimited JSON, which keeps a
//! single machine-readable stream on stderr while `_logs` is unaffected.
//!
//! Request activity lines follow PocketBase's `initLogger`: they are printed
//! only with `--dev`, independently of `RUST_LOG` (upstream prints from
//! `BeforeAddFunc` before the settings min-level filter). `RUST_LOG` still
//! controls every `tracing` diagnostic.

use std::fmt;
use std::io;

#[cfg(test)]
use std::io::Write;
#[cfg(test)]
use std::sync::{Arc, Mutex};

use ferrobase_api::console_log::{self, ConsoleStyle, LogFormat};
use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;

/// `tracing` event formatter that renders PocketBase's console format (or
/// JSON when configured).
#[derive(Debug, Clone, Copy)]
pub struct PbFormat {
    format: LogFormat,
    style: ConsoleStyle,
}

impl PbFormat {
    /// Creates a formatter with an explicit format/style (tests pass
    /// [`ConsoleStyle::PLAIN`] to assert exact text).
    #[must_use]
    pub const fn new(format: LogFormat, style: ConsoleStyle) -> Self {
        Self { format, style }
    }
}

impl<S, N> FormatEvent<S, N> for PbFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _context: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let mut fields = CollectedFields::default();
        event.record(&mut fields);

        let level = level_value(*event.metadata().level());
        let line = match self.format {
            LogFormat::Console => {
                console_log::format_log(level, &fields.message, &fields.data, self.style)
            }
            LogFormat::Json => console_log::format_json(
                level,
                &fields.message,
                &fields.data,
                event.metadata().target(),
            ),
        };

        writer.write_str(&line)
    }
}

/// Installs the process-wide `tracing` subscriber.
///
/// Called by `serve`/`superuser` right after flag parsing. `try_init` keeps a
/// second call (e.g. in a long-lived embedding process) from panicking: the
/// first subscriber wins, like `tracing` itself.
pub fn init(dev: bool) {
    let format = LogFormat::from_env();
    let style = ConsoleStyle::auto();

    // The API request logger is a separate console call site; hand it the same
    // decision so `--dev` (and nothing else) prints request activity.
    console_log::configure(format, style, dev);

    // Keep the historical default levels: verbose in dev, warnings otherwise.
    // `RUST_LOG` still wins when set.
    let default_level = if dev { "debug" } else { "warn" };
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));

    let _ = tracing_subscriber::fmt()
        .event_format(PbFormat::new(format, style))
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .try_init();
}

/// Maps a `tracing` level to Go's `slog.Level` integer.
fn level_value(level: tracing::Level) -> i32 {
    match level {
        tracing::Level::ERROR => 8,
        tracing::Level::WARN => 4,
        tracing::Level::INFO => 0,
        tracing::Level::DEBUG => -4,
        // `tracing` has one level below debug; slog has no `trace`, so it falls
        // into `printLog`'s numeric default branch.
        tracing::Level::TRACE => -8,
    }
}

/// Event fields captured for the console/JSON printers.
#[derive(Debug, Default)]
struct CollectedFields {
    message: String,
    data: Map<String, Value>,
}

impl CollectedFields {
    fn insert(&mut self, field: &Field, value: Value) {
        if field.name() == "message" {
            self.message = match value {
                Value::String(message) => message,
                other => other.to_string(),
            };
        } else {
            self.data.insert(field.name().to_owned(), value);
        }
    }
}

impl Visit for CollectedFields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.insert(field, Value::String(value.to_owned()));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.insert(field, Value::from(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.insert(field, Value::from(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.insert(field, Value::from(value));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.insert(field, Value::from(value));
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.insert(field, Value::String(value.to_string()));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        // `%value` recording arrives here with `format_args!`, whose `Debug`
        // output is the displayed text (no extra quotes); `?value` keeps the
        // caller's debug representation.
        self.insert(field, Value::String(format!("{value:?}")));
    }
}

/// A `MakeWriter` that appends everything to a shared buffer, for tests.
#[cfg(test)]
#[derive(Clone, Default)]
struct CapturedWriter(Arc<Mutex<Vec<u8>>>);

#[cfg(test)]
impl Write for CapturedWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .expect("captured writer lock")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedWriter {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(format: LogFormat) -> String {
        let writer = CapturedWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .event_format(PbFormat::new(format, ConsoleStyle::PLAIN))
            .with_writer(writer.clone())
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(address = "127.0.0.1:8090", "Server started");
            tracing::warn!(error = "address already in use", "failed to bind");
            tracing::error!("shutting down");
        });

        let bytes = writer.0.lock().expect("captured output").clone();
        String::from_utf8(bytes).expect("utf-8 log output")
    }

    /// One info, one warn and one error through the real subscriber with a
    /// captured writer, rendered exactly like PocketBase's `printLog`.
    #[test]
    fn console_layer_snapshot_with_captured_writer() {
        assert_eq!(
            capture(LogFormat::Console),
            concat!(
                "INFO Server started\n",
                "└─ map[address:127.0.0.1:8090]\n",
                "WARN failed to bind\n",
                "└─ map[error:address already in use]\n",
                "ERROR shutting down\n",
            )
        );
    }

    /// `FERROBASE_LOG_FORMAT=json` emits one structured object per line with
    /// the same level/message/data.
    #[test]
    fn json_layer_is_machine_readable() {
        let output = capture(LogFormat::Json);
        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), 3, "one JSON object per event: {output}");

        let info: Value = serde_json::from_str(lines[0]).expect("info json");
        assert_eq!(info["level"], "info");
        assert_eq!(info["message"], "Server started");
        assert_eq!(info["data"]["address"], "127.0.0.1:8090");
        assert!(info["target"].as_str().is_some());

        let warn: Value = serde_json::from_str(lines[1]).expect("warn json");
        assert_eq!(warn["level"], "warn");
        assert_eq!(warn["data"]["error"], "address already in use");

        let error: Value = serde_json::from_str(lines[2]).expect("error json");
        assert_eq!(error["level"], "error");
        assert_eq!(error["message"], "shutting down");
    }

    #[test]
    fn levels_map_to_go_slog_values() {
        assert_eq!(level_value(tracing::Level::ERROR), 8);
        assert_eq!(level_value(tracing::Level::WARN), 4);
        assert_eq!(level_value(tracing::Level::INFO), 0);
        assert_eq!(level_value(tracing::Level::DEBUG), -4);
        assert_eq!(level_value(tracing::Level::TRACE), -8);
    }
}
