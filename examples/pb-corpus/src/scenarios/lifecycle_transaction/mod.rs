//! lifecycle-transaction scenarios: boot, serve, terminate, scoped transactions
//! and migrations.
//!
//! One file per manifest id (`life-001.rs` … `life-028.rs`, aligned rows only).
//! Each file is a `#[tokio::test]` that boots the real app, binds the Rust
//! equivalent of the Go extension and asserts the same observable outcome.
//!
//! Two patterns recur and live here:
//!
//! * [`start_server`] drives the host lifecycle the way `main.go` does:
//!   `ServerBuilder` binds an ephemeral loopback port, the `OnServe` hooks run
//!   after bind and before accept, and dropping the [`RunningServer`] sends the
//!   shutdown signal so the app terminates exactly once. Tests that need a real
//!   socket (a route mounted from `OnServe`) use [`ferrobase_testkit::request`]
//!   against [`RunningServer::base_url`]; tests that only need hook order can
//!   keep using `boot_with`/`TestApp::oneshot`.
//! * The migration scenarios use the real `ferrobase_db::MigrationsRunner`
//!   (`ferrobase-db` is a dev-dependency of this package). Each file runs in its
//!   own `BEGIN IMMEDIATE` transaction together with its `_migrations` row, so a
//!   failing migration leaves neither the schema change nor the history row —
//!   the contract PocketBase's `m.Register` / `RunInTransaction` pairs implement.
//!   The helper functions below only cover test-side observability
//!   (`execute_sql` for setup, `scalar`/`aux_scalar` for assertions).

use std::net::SocketAddr;
use std::sync::Arc;

use ferrobase_api::server::{ServeError, ServerBuilder};
use ferrobase_core::App;
use ferrobase_testkit::Reply;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

#[path = "life-001.rs"]
mod life_001;
#[path = "life-002.rs"]
mod life_002;
#[path = "life-004.rs"]
mod life_004;
#[path = "life-005.rs"]
mod life_005;
#[path = "life-007.rs"]
mod life_007;
#[path = "life-009.rs"]
mod life_009;
#[path = "life-010.rs"]
mod life_010;
#[path = "life-012.rs"]
mod life_012;
#[path = "life-013.rs"]
mod life_013;
#[path = "life-014.rs"]
mod life_014;
#[path = "life-016.rs"]
mod life_016;
#[path = "life-022.rs"]
mod life_022;
#[path = "life-023.rs"]
mod life_023;
#[path = "life-024.rs"]
mod life_024;
#[path = "life-025.rs"]
mod life_025;
#[path = "life-026.rs"]
mod life_026;
#[path = "life-027.rs"]
mod life_027;
#[path = "life-028.rs"]
mod life_028;

// Implemented-API scenarios (`spec_api_` prefix): rows whose Ferrobase API
// landed after the original corpus pass.
#[path = "spec_api_life_003.rs"]
mod spec_api_life_003;
#[path = "spec_api_life_006.rs"]
mod spec_api_life_006;
#[path = "spec_api_life_008.rs"]
mod spec_api_life_008;
#[path = "spec_api_life_015.rs"]
mod spec_api_life_015;
#[path = "spec_api_life_017.rs"]
mod spec_api_life_017;
#[path = "spec_api_life_018.rs"]
mod spec_api_life_018;
#[path = "spec_api_life_019.rs"]
mod spec_api_life_019;

#[path = "spec_life_001.rs"]
mod spec_life_001;
#[path = "spec_life_002.rs"]
mod spec_life_002;
#[path = "spec_life_003.rs"]
mod spec_life_003;
#[path = "spec_life_004.rs"]
mod spec_life_004;
#[path = "spec_life_005.rs"]
mod spec_life_005;
#[path = "spec_life_006.rs"]
mod spec_life_006;
#[path = "spec_life_007.rs"]
mod spec_life_007;
#[path = "spec_life_008.rs"]
mod spec_life_008;
#[path = "spec_life_009.rs"]
mod spec_life_009;

/// A real loopback server started by [`start_server`].
///
/// The server owns the app's terminate sequence: [`RunningServer::shutdown`]
/// resolves the shutdown future, waits for `serve_with_shutdown` to finish
/// (request-log flush + `App::terminate`) and only then returns, so a test can
/// assert post-terminate state.
pub(crate) struct RunningServer {
    addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    join: JoinHandle<Result<(), ServeError>>,
}

impl RunningServer {
    /// Bound loopback address (`127.0.0.1:<ephemeral>`).
    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Base URL for [`ferrobase_testkit::request`].
    pub(crate) fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Sends a body-less `GET` through a real socket.
    pub(crate) async fn get(&self, path: &str) -> Reply {
        self.get_with_headers(path, HeaderMap::new()).await
    }

    /// `GET` with explicit request headers (the backup-token scenario).
    pub(crate) async fn get_with_headers(&self, path: &str, headers: HeaderMap) -> Reply {
        ferrobase_testkit::request(&self.base_url(), Method::GET, path, None, headers).await
    }

    /// Stops accepting, drains the server task and terminates the app once.
    pub(crate) async fn shutdown(mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        self.join
            .await
            .expect("the server task must not panic")
            .expect("graceful shutdown must succeed");
    }
}

/// Starts the app on an ephemeral loopback port, then runs `configure`.
///
/// `configure` may replace [`ServerBuilder::bind_addr`] (returns the custom
/// address on [`RunningServer::addr`]) and registers the scenario's `OnServe`
/// hooks. The builder's own hook — registered first, at the lowest priority —
/// reports the bound port once the listener exists, so the returned server is
/// always addressable.
pub(crate) async fn start_server(
    app: Arc<App>,
    configure: impl FnOnce(&mut ServerBuilder) + Send + 'static,
) -> RunningServer {
    let (addr_tx, addr_rx) = oneshot::channel::<SocketAddr>();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    let mut builder = ServerBuilder::new(app);
    builder.bind_addr(SocketAddr::from(([127, 0, 0, 1], 0)));
    builder.on_serve_with_priority(i32::MIN, move |event| {
        let addr = event
            .local_addr()
            .expect("OnServe runs after the listener is bound");
        let _ = addr_tx.send(addr);
        Ok(())
    });
    configure(&mut builder);
    // Registered last and at the highest priority: it runs after every scenario
    // hook, so the returned server has finished its startup pipeline (the
    // router still freezes before the first request is accepted).
    let (ready_tx, ready_rx) = oneshot::channel::<()>();
    builder.on_serve_with_priority(i32::MAX, move |_event| {
        let _ = ready_tx.send(());
        Ok(())
    });

    let join = tokio::spawn(builder.serve_with_shutdown(async move {
        let _ = shutdown_rx.await;
    }));
    let addr = addr_rx
        .await
        .expect("OnServe must report the bound address");
    ready_rx
        .await
        .expect("OnServe hooks must finish during startup");

    RunningServer {
        addr,
        shutdown: Some(shutdown_tx),
        join,
    }
}

/// Builds a one-header request map (the token check in `life-009`).
pub(crate) fn header(name: &'static str, value: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static(name),
        HeaderValue::from_static(value),
    );
    headers
}

/// Runs one statement batch on the main database.
pub(crate) async fn execute_sql(app: &App, sql: &str) -> Result<(), String> {
    app.db()
        .with_write(|conn| conn.execute_batch(sql))
        .await
        .map_err(|error| error.to_string())
}

/// Runs one scalar query on the main database (test-side observability).
pub(crate) async fn scalar(app: &App, sql: &str) -> Result<i64, String> {
    app.db()
        .with_conn(|conn| conn.query_row(sql, [], |row| row.get(0)))
        .await
        .map_err(|error| error.to_string())
}

/// Runs one scalar query on the auxiliary database.
pub(crate) async fn aux_scalar(app: &App, sql: &str) -> Result<i64, String> {
    app.aux_db()
        .with_conn(|conn| conn.query_row(sql, [], |row| row.get(0)))
        .await
        .map_err(|error| error.to_string())
}

/// Runs the real `ferrobase` CLI with `args` and returns its output.
///
/// Two spec rows (`spec-platform-migrations-002` and `-004`) exercise a
/// binary-only surface: `ferrobase-cli` has no library target, and this
/// package's `Cargo.toml` is read-only for the ticket, so the shipped binary is
/// driven as a subprocess instead of re-implementing `migrate create` /
/// `reject_user_js_migrations` in the test. The binary is located (and, on a
/// cold tree, built once) by [`ferrobase_cli`].
pub(crate) fn run_cli(args: &[&str]) -> std::process::Output {
    std::process::Command::new(ferrobase_cli())
        .args(args)
        .output()
        .expect("run the ferrobase CLI")
}

/// Resolves the workspace's `ferrobase` binary, building it when missing.
///
/// `FERROBASE_BIN` overrides the path. Otherwise the binary is expected in
/// `<workspace>/target/debug` (honouring a `CARGO_TARGET_DIR` inherited from the
/// caller); if it is not there yet, one `cargo build -p ferrobase-cli --bin
/// ferrobase` runs from the workspace root. Cargo does not hold the build
/// directory lock while it executes test binaries, so the nested build is safe
/// (and it is skipped on every warm run).
pub(crate) fn ferrobase_cli() -> std::path::PathBuf {
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::OnceLock;

    static BINARY: OnceLock<PathBuf> = OnceLock::new();
    BINARY
        .get_or_init(|| {
            if let Some(path) = std::env::var_os("FERROBASE_BIN") {
                let path = PathBuf::from(path);
                assert!(
                    path.is_file(),
                    "FERROBASE_BIN must point to the ferrobase binary: {}",
                    path.display()
                );
                return path;
            }

            let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .and_then(|path| path.parent())
                .expect("examples/pb-corpus lives two levels below the workspace root")
                .to_path_buf();
            let target = std::env::var_os("CARGO_TARGET_DIR")
                .map(PathBuf::from)
                .map_or_else(
                    || workspace.join("target"),
                    |dir| {
                        if dir.is_absolute() {
                            dir
                        } else {
                            workspace.join(dir)
                        }
                    },
                );
            let binary = target
                .join("debug")
                .join(format!("ferrobase{}", std::env::consts::EXE_SUFFIX));

            if !binary.is_file() {
                let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
                let status = Command::new(cargo)
                    .current_dir(&workspace)
                    .args([
                        "build",
                        "-p",
                        "ferrobase-cli",
                        "--bin",
                        "ferrobase",
                        "--quiet",
                    ])
                    .status()
                    .expect("spawn `cargo build -p ferrobase-cli`");
                assert!(status.success(), "building the ferrobase CLI failed");
            }

            assert!(
                binary.is_file(),
                "the ferrobase CLI binary was not produced at {}",
                binary.display()
            );
            binary
        })
        .clone()
}
