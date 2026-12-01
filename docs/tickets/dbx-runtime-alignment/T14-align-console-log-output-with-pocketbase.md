# T14 — Align console log output with PocketBase

- **Status:** done
- **Blocked by:** none
- **Blocks:** T15

## Context

PB uses a colored slog printer with INFO/DEBUG prefixes and a request tree; Ferrobase uses tracing fmt with target disabled and warn default. Log-scraping differs.

## Scope

- Decide the exact console format to reproduce (level, timestamp, request tree).
- Keep structured logs available via env/config; change only the console layer.
- Add snapshot tests for one request and one error.

## Acceptance

- Console output matches the agreed PB format in snapshot tests.
- JSON/structured logging remains available.
- No log-level regression in normal startup.

## Tests

- Console snapshot tests.

## Files

- `crates/ferrobase-api/src/console_log.rs` (new formatter/layer)
- `crates/ferrobase-api/src/request_log.rs`
- `crates/ferrobase-cli/src/logging.rs` (new `tracing` format layer)
- `crates/ferrobase-cli/src/main.rs`
- `crates/ferrobase-cli/tests/console_log_cli.rs` (boot test)

## Decisions

- **Exact format.** Reproduces `core/log_printer.go` byte for byte: `DEBUG `/
  `INFO `/`WARN `/`ERROR ` (trailing space) + message, then for non-request
  entries one `└─ map[...]` line (keys sorted, Go `%v` values). Request logs
  print only the `error`/`details` tree and never the remaining request data,
  exactly like upstream (`details` indented three spaces under `error`, or at
  column zero without one). No timestamp and no `target`, because
  PocketBase's printer has neither. Custom slog levels keep the `[N] ` branch.
- **Colors.** fatih/color attributes from `printLog` (bold prefix, colored
  message, bright-red request tree, bright-black data map). Colors are only
  emitted when **stderr** is a TTY; `NO_COLOR` disables them, `TERM=dumb`
  disables them, `CLICOLOR_FORCE` forces them. Files/pipes/CI/test harnesses
  therefore get plain text, which is what the snapshot tests assert.
- **stderr, not stdout.** PocketBase's `printLog` uses `fmt.Print` (stdout);
  Ferrobase writes diagnostics to stderr so command results (OTP id/pass,
  settings trees) stay clean on stdout. This is the only observable difference.
- **Levels.** Unchanged defaults: `--dev` => `debug`, otherwise `warn`, with
  `RUST_LOG` still overriding. `--dev` now also prints accepted request
  activity lines (PocketBase parity); non-dev stays silent for request logs.
  Like upstream, those lines are emitted before `Settings.Logs.MinLevel` and
  are not affected by `RUST_LOG`.
- **Structured/JSON.** `FERROBASE_LOG_FORMAT=json` renders both `tracing`
  diagnostics and request activity as newline-delimited JSON
  (`{"time","level","target","message","data"}`). Env filter and structured
  fields are unchanged; `_logs` schema/data are untouched.

## Validation

Executed in `/tmp/ferrobase-t14` (branch `t14-console`, base `541d6b3`):

- `cargo fmt --all` — clean.
- `cargo test -p ferrobase-api --lib console_log::` — 11 passed
  (info/warn/error/request-with-error+details snapshots, color snapshot,
  Go `%v` value rendering, JSON shape).
- `cargo test -p ferrobase-api --lib request_log::` — 24 passed (no DB/data
  regression from moving the console hook before the min-level filter).
- `cargo test -p ferrobase-cli --bin ferrobase` — 46 passed.
- `cargo test -p ferrobase-cli --bin ferrobase logging` — 3 passed
  (captured-writer `tracing` snapshots for info/warn/error + JSON).
- `cargo test -p ferrobase-cli --test console_log_cli` — 1 passed: real
  `serve --dev` boot with stderr captured to a file asserts `INFO Server
  started` + `└─ map[address:...]`, an info request log without a data tree,
  and a 401 request as `ERROR GET /api/logs` with its `└─` error line.
- `cargo clippy -p ferrobase-api -p ferrobase-cli --all-targets` — exit 0;
  the remaining warnings are pre-existing and outside the touched files.
